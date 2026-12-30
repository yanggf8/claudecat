use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// Fallbacks for a proc root that lacks cpuinfo or MemTotal; a real /proc always has both, and
// then the limits come from the machine (see `Limits`).
const DEFAULT_LOAD: f64 = 6.0;
// Memory is judged by current pressure, not swap used: on WSL2 idle pages of long-lived
// processes stay in swap forever, so swap used never drops even on an idle machine.
const DEFAULT_MEM_PRESSURE: f64 = 10.0;
const DEFAULT_AVAILABLE_MB: u64 = 1536;
// Load average allowed per CPU: the fleet's long-standing 6 was tuned on the NUC, whose WSL
// exposes 6 CPUs, so 1.0 per CPU keeps it there.
const LOAD_PER_CPU: f64 = 1.0;
// Estimated peak memory of a fresh build, reserved only while its holder is still warming up.
// The Gradle figure is per test fork: a Gradle test run with N forks reserves N times this,
// because backend tests with 2 parallel forks peaked at ~5.4 GB on mgpu (2026-11-23), so one
// flat figure under-reserved them.
const DEFAULT_RESERVE_GRADLE_MB: u64 = 3072;
const DEFAULT_RESERVE_CARGO_MB: u64 = 1536;
/// Public for `fleet_view`, which reads a row older than this without its reservations.
pub const DEFAULT_RESERVE_WARMUP_SECS: u64 = 60;
// Estimated load (busy cores) reserved over the same window, and decaying with it. Cargo's scales
// with the machine: 2.0 on a 6-CPU NUC, 4.0 on 16 cores. A Gradle test run takes the Gradle figure
// per fork. Provisional: `gate usage` measured CPU seconds per run, not cores.
const DEFAULT_RESERVE_CARGO_LOAD: f64 = 2.0;
const CARGO_LOAD_PER_CPU: f64 = 0.25;
const DEFAULT_RESERVE_GRADLE_LOAD: f64 = 1.0;
// Memory reserved for a run of kind `other` that names no toolchain. Dispatch sends many at once
// and their RSS reaches several GB, so each holds this back while it warms up.
const DEFAULT_RESERVE_OTHER_MB: u64 = 1024;
// Share of max_load a timed run (e2e, vitest, playwright, jest) is judged on: their own timeouts
// (jsdom's 5s, Playwright's) fail falsely on a machine near its limit well before a compiler's
// throughput suffers. Taken from CLAUDECAT_TIMED_LOAD_FACTOR in (0, 1].
const DEFAULT_TIMED_LOAD_FACTOR: f64 = 0.7;
// The pids of the `gate run` holders a command runs under, colon-separated: each sets it for its
// child, so a gate inside that child does not count the holder's own `--hold-load`.
const HOLDER_PIDS_ENV: &str = "CLAUDECAT_HOLDER_PIDS";
// How long `gate run` waits for `admission.lock`; a hook waits ADMISSION_LOCK_BUDGET.
const RUN_LOCK_BUDGET: Duration = Duration::from_secs(2);
// How often `gate run --wait` asks again. The load it mostly waits for is a one-minute average.
const WAIT_POLL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    Build,
    Test,
    E2e,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Classification {
    Heavy(Kind),
    NotHeavy,
    Unparsed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub argv: Vec<String>,
    pub dir: PathBuf,
    pub target: Option<PathBuf>,
}

#[derive(Debug)]
enum ShellToken {
    Word(String),
    Separator,
}

fn lex(command: &str) -> Option<Vec<ShellToken>> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    // Pending heredoc delimiters, and whether each was `<<-` (which strips leading tabs).
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    word.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => word.push(chars.next()?),
                _ => word.push(ch),
            },
            _ => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                '\\' => {
                    word.push(chars.next()?);
                    started = true;
                }
                ' ' | '\t' | '\r' => {
                    if started {
                        tokens.push(ShellToken::Word(std::mem::take(&mut word)));
                        started = false;
                    }
                }
                // A heredoc body is data, not commands: `cat > f <<'EOF'` followed by a line that
                // starts with `cargo test` must not read as a build. Record the delimiter here and
                // skip the body at the end of the line. `<<<` is a here-string, not a heredoc.
                '<' if chars.peek() == Some(&'<') => {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        word.push_str("<<<");
                        started = true;
                        continue;
                    }
                    if started {
                        tokens.push(ShellToken::Word(std::mem::take(&mut word)));
                        started = false;
                    }
                    let strip_tabs = chars.peek() == Some(&'-');
                    if strip_tabs {
                        chars.next();
                    }
                    while matches!(chars.peek(), Some(' ' | '\t')) {
                        chars.next();
                    }
                    let mut delimiter = String::new();
                    while let Some(&c) = chars.peek() {
                        if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>') {
                            break;
                        }
                        chars.next();
                        if !matches!(c, '\'' | '"' | '\\') {
                            delimiter.push(c);
                        }
                    }
                    if delimiter.is_empty() {
                        return None;
                    }
                    heredocs.push((delimiter, strip_tabs));
                }
                '\n' if !heredocs.is_empty() => {
                    if started {
                        tokens.push(ShellToken::Word(std::mem::take(&mut word)));
                        started = false;
                    }
                    tokens.push(ShellToken::Separator);
                    for (delimiter, strip_tabs) in std::mem::take(&mut heredocs) {
                        let mut closed = false;
                        while chars.peek().is_some() {
                            let line: String = chars.by_ref().take_while(|&c| c != '\n').collect();
                            let line = if strip_tabs {
                                line.trim_start_matches('\t')
                            } else {
                                line.as_str()
                            };
                            if line == delimiter {
                                closed = true;
                                break;
                            }
                        }
                        if !closed {
                            // An unterminated body is still a body; nothing after it is a command.
                            return Some(tokens);
                        }
                    }
                }
                // A comment runs to the end of the line; `echo ok # && cargo test` runs no cargo.
                // `#` inside a word (`a#b`) is an ordinary character, as in the shell.
                '#' if !started => {
                    while chars.peek().is_some_and(|&c| c != '\n') {
                        chars.next();
                    }
                }
                // `2>&1` and `>&2` duplicate a descriptor; that `&` does not end a command.
                '&' if started && (word.ends_with('>') || word.ends_with('<')) => word.push(ch),
                '\n' | ';' | '|' | '&' => {
                    if started {
                        tokens.push(ShellToken::Word(std::mem::take(&mut word)));
                        started = false;
                    }
                    // A doubled operator still separates the same two segments.
                    if (ch == '|' || ch == '&') && chars.peek() == Some(&ch) {
                        chars.next();
                    }
                    tokens.push(ShellToken::Separator);
                }
                _ => {
                    word.push(ch);
                    started = true;
                }
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        tokens.push(ShellToken::Word(word));
    }
    Some(tokens)
}

fn assignment(s: &str) -> bool {
    s.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.chars().enumerate().all(|(i, c)| {
                c == '_' || (c.is_ascii_alphabetic()) || (i > 0 && c.is_ascii_digit())
            })
    })
}

fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// How many words a redirection at the front of a command occupies: `2>/tmp/x` is one, `2> /tmp/x`
/// and `<<< text` are two. `None` when the word is not a redirection.
fn redirection(word: &str) -> Option<usize> {
    let rest = word.trim_start_matches(|c: char| c.is_ascii_digit());
    if !rest.starts_with(['<', '>']) {
        return None;
    }
    let target = rest.trim_start_matches(['<', '>', '&', '|']);
    Some(if target.is_empty() { 2 } else { 1 })
}

/// Index of the word a segment executes, past redirections, assignments and the
/// wrappers (`exec`, `command`, `nice`, `timeout`, `env`) together with their options.
fn command_index(words: &[String]) -> usize {
    let mut i = 0;
    while i < words.len() {
        let name = basename(&words[i]);
        if let Some(n) = redirection(&words[i]) {
            i += n;
        } else if assignment(&words[i]) || name == "exec" || name == "command" {
            i += 1;
        } else if name == "nice" {
            i += 1;
            if i < words.len() && words[i] == "-n" {
                i += 2;
            } else if i < words.len()
                && (words[i].starts_with("-n")
                    || (words[i].starts_with('-')
                        && words[i][1..].chars().all(|c| c.is_ascii_digit())))
            {
                i += 1;
            }
        } else if name == "timeout" {
            i += 1;
            while i < words.len() && words[i].starts_with('-') {
                if matches!(words[i].as_str(), "-s" | "--signal" | "-k" | "--kill-after") {
                    i += 1;
                }
                i += 1;
            }
            i += 1; // duration
        } else if name == "env" {
            i += 1;
            while i < words.len() {
                if assignment(&words[i]) {
                    i += 1;
                } else if matches!(words[i].as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    i += 2;
                } else if words[i].starts_with("--chdir=") || words[i].starts_with('-') {
                    i += 1;
                } else {
                    break;
                }
            }
        } else {
            break;
        }
    }
    i
}

fn segment_kind(words: &[String]) -> Option<Kind> {
    let mut i = command_index(words);
    let cmd = words.get(i)?;
    match basename(cmd) {
        "cargo" => {
            i += 1;
            while let Some(arg) = words.get(i) {
                if arg.starts_with('+') || arg.starts_with('-') {
                    let takes_value = matches!(
                        arg.as_str(),
                        "-C" | "--config" | "--manifest-path" | "--target-dir" | "-Z" | "--color"
                    );
                    i += 1 + usize::from(takes_value);
                } else {
                    break;
                }
            }
            match words.get(i).map(String::as_str) {
                Some("test" | "bench" | "nextest") => Some(Kind::Test),
                Some("build" | "clippy" | "check" | "run" | "doc") => Some(Kind::Build),
                _ => None,
            }
        }
        "gradle" | "gradlew" => Some(Kind::Build),
        _ => None,
    }
}

/// Classify a shell command conservatively; malformed quotes allow the command through.
pub fn classify(command: &str) -> Classification {
    let Some(tokens) = lex(command) else {
        return Classification::Unparsed;
    };
    let mut segment = Vec::new();
    let mut result = Classification::NotHeavy;
    for token in tokens.iter().chain(std::iter::once(&ShellToken::Separator)) {
        match token {
            ShellToken::Word(word) => segment.push(word.clone()),
            ShellToken::Separator => {
                if let Some(kind) = segment_kind(&segment) {
                    if kind == Kind::Test {
                        result = Classification::Heavy(Kind::Test);
                    } else if result == Classification::NotHeavy {
                        result = Classification::Heavy(kind);
                    }
                }
                segment.clear();
            }
        }
    }
    result
}

/// The compiler family a command drives: what is estimated and reserved for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Toolchain {
    Cargo,
    Gradle,
}

impl Toolchain {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Gradle => "gradle",
        }
    }

    /// Estimated peak memory of one run, in MB. A Gradle test run multiplies this by its forks.
    fn estimate_mb(self, cfg: &Config) -> u64 {
        match self {
            Self::Cargo => cfg.reserve_cargo_mb,
            Self::Gradle => cfg.reserve_gradle_mb,
        }
    }
}

fn segment_toolchain(words: &[String]) -> Option<Toolchain> {
    segment_kind(words)?;
    Some(match basename(&words[command_index(words)]) {
        "cargo" => Toolchain::Cargo,
        _ => Toolchain::Gradle,
    })
}

/// The forks a Gradle invocation states: the last of its `-PtestForks=N` and `-P testForks=N`
/// arguments, when it parses as an integer of at least 1. Anything else is left to the default.
fn stated_test_forks(args: &[String]) -> Option<u64> {
    args.iter()
        .enumerate()
        .filter_map(|(i, arg)| {
            if arg == "-P" {
                return args
                    .get(i + 1)
                    .and_then(|next| next.strip_prefix("testForks="));
            }
            arg.strip_prefix("-PtestForks=")
        })
        .next_back()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|forks| *forks >= 1)
}

/// The build's own default when a Gradle test run states no fork count: 2 on a machine with at
/// least 8192 MB and 4 CPUs, else 1 (also when either figure is unknown).
fn default_test_forks(cfg: &Config) -> u64 {
    match (cfg.limits.mem_total_mb, cfg.limits.cpus) {
        (Some(mb), Some(cpus)) if mb >= 8192 && cpus >= 4 => 2,
        _ => 1,
    }
}

/// Forks of a Gradle segment's test run: what it states, else the build's default. A segment
/// that names no test task (`test`, `:backend:test`) is no test run and keeps 1.
fn gradle_forks(words: &[String], cfg: &Config) -> u64 {
    let args = &words[command_index(words) + 1..];
    if !names_test_task(args) {
        return 1;
    }
    stated_test_forks(args).unwrap_or_else(|| default_test_forks(cfg))
}

/// Gradle options whose value is the next word. That word is never a task: `-x test` excludes
/// the test task, and a `--tests test` filter or a `-p test` directory names none.
const GRADLE_VALUE_OPTIONS: [&str; 22] = [
    "-x",
    "--exclude-task",
    "--tests",
    "-p",
    "--project-dir",
    "-P",
    "--project-prop",
    "-D",
    "--system-prop",
    "-g",
    "--gradle-user-home",
    "-I",
    "--init-script",
    "-b",
    "--build-file",
    "-c",
    "--settings-file",
    "--console",
    "--warning-mode",
    "--max-workers",
    "--include-build",
    "--project-cache-dir",
];

/// Whether a Gradle argument list runs a test task (`test`, `:backend:test`), skipping option
/// values so `./gradlew build -x test` is not taken for a test run.
fn names_test_task(args: &[String]) -> bool {
    let mut skip_value = false;
    for arg in args {
        if std::mem::take(&mut skip_value) {
            continue;
        }
        if GRADLE_VALUE_OPTIONS.contains(&arg.as_str()) {
            skip_value = true;
            continue;
        }
        if arg == "test" || arg.ends_with(":test") {
            return true;
        }
    }
    false
}

/// What one heavy segment drives: its toolchain and, for Gradle, its test forks.
fn segment_estimate(words: &[String], cfg: &Config) -> Option<(Toolchain, u64)> {
    let toolchain = segment_toolchain(words)?;
    let forks = if toolchain == Toolchain::Gradle {
        gradle_forks(words, cfg)
    } else {
        1
    };
    Some((toolchain, forks))
}

/// What a command drives and the memory reserved for it. `toolchains` is sorted and without
/// repeats; `gradle_forks` is the forks of its Gradle test runs, each taking the full Gradle
/// estimate. Cargo is never scaled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Estimate {
    toolchains: Vec<Toolchain>,
    gradle_forks: u64,
}

impl Estimate {
    /// Adds a segment: its toolchain once, and its forks when they are the command's most. The
    /// segments of one command run one after another, so the largest run sets the peak.
    fn add(&mut self, toolchain: Toolchain, forks: u64) {
        if !self.toolchains.contains(&toolchain) {
            self.toolchains.push(toolchain);
        }
        self.gradle_forks = self.gradle_forks.max(forks);
    }

    /// Estimated peak memory, in MB, of the command's run of `toolchain`.
    fn mb(&self, toolchain: Toolchain, cfg: &Config) -> u64 {
        let forks = if toolchain == Toolchain::Gradle {
            self.gradle_forks
        } else {
            1
        };
        toolchain.estimate_mb(cfg).saturating_mul(forks)
    }

    /// Estimated peak memory, in MB, of the whole command.
    fn total_mb(&self, cfg: &Config) -> u64 {
        self.toolchains
            .iter()
            .fold(0u64, |sum, t| sum.saturating_add(self.mb(*t, cfg)))
    }

    /// Adds the estimate of one run to `table`, as `reserved` sums up holders and admissions.
    fn reserve_into(&self, table: &mut BTreeMap<Toolchain, u64>, cfg: &Config) {
        for toolchain in &self.toolchains {
            let slot = table.entry(*toolchain).or_insert(0u64);
            *slot = slot.saturating_add(self.mb(*toolchain, cfg));
        }
    }

    /// Estimated load (busy cores) of the command's run of `toolchain`.
    fn toolchain_load(&self, toolchain: Toolchain, cfg: &Config) -> f64 {
        match toolchain {
            Toolchain::Cargo => cfg.reserve_cargo_load,
            #[allow(clippy::cast_precision_loss)]
            Toolchain::Gradle => cfg.reserve_gradle_load * self.gradle_forks as f64,
        }
    }

    /// Estimated peak load of the whole command. Its segments run one after another, so the
    /// largest sets it.
    fn load(&self, cfg: &Config) -> f64 {
        self.toolchains
            .iter()
            .fold(0.0, |peak, t| peak.max(self.toolchain_load(*t, cfg)))
    }
}

/// Estimate of a shell command: every heavy segment, sorted; empty when none is recognised.
fn command_estimate(command: &str, cfg: &Config) -> Estimate {
    let mut estimate = Estimate::default();
    let Some(tokens) = lex(command) else {
        return estimate;
    };
    let mut segment = Vec::new();
    for token in tokens.iter().chain(std::iter::once(&ShellToken::Separator)) {
        match token {
            ShellToken::Word(word) => segment.push(word.clone()),
            ShellToken::Separator => {
                if let Some((toolchain, forks)) = segment_estimate(&segment, cfg) {
                    estimate.add(toolchain, forks);
                }
                segment.clear();
            }
        }
    }
    estimate.toolchains.sort();
    estimate
}

/// Whether a word carries a command or process substitution: what could take any time before the
/// Gradle run, wherever the shell runs it. The markers survive `lex`'s quoting (only the quote
/// characters themselves are dropped), so the words are enough here; the one text `lex` drops --
/// a heredoc body -- is refused outright in `gradle_starts_at_once`.
fn substitution(word: &str) -> bool {
    word.contains("$(") || word.contains('`') || word.contains("<(") || word.contains(">(")
}

/// Whether a word names `gradle` or a `gradlew*` script: `(gradle`, `./gradlew`, `gradlew.sh` and
/// the script `cd app && ./gradlew test` do, `gradle.log` does not.
fn names_gradle(word: &str) -> bool {
    word.split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .any(|name| name == "gradle" || name.starts_with("gradlew"))
}

/// Whether the command a segment runs is known only to the shell: a variable or a glob in the
/// place of its name, also behind a keyword or an opening parenthesis (`do $g test`, `./gradl*`).
/// Elsewhere in the segment they are only arguments, as in `echo $?`.
fn unknown_command(words: &[String]) -> bool {
    let mut words = words;
    while let Some((first, rest)) = words.split_first() {
        let keyword = matches!(
            first.as_str(),
            "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "time" | "!" | "{" | "("
        );
        if !keyword {
            break;
        }
        words = rest;
    }
    words.get(command_index(words)).is_some_and(|command| {
        command.contains(['$', '*', '?']) || (command.contains('[') && !command.starts_with('['))
    })
}

/// Commands that take no time to speak of, so the Gradle run after them starts with the command
/// the hook allowed. Anything else -- `sleep`, `git pull`, `source` -- may hold it up.
const INSTANT_COMMANDS: [&str; 13] = [
    "cd", "pushd", "popd", "export", "unset", "set", "umask", "ulimit", "true", ":", "echo",
    "printf", "pwd",
];

/// Whether a segment cannot put off what follows it: empty, only assignments and redirections, or
/// an instant command. `command_index` looks through the wrappers, so `timeout 600 …` reaches its
/// command at once (a timeout caps, it does not wait); anything unrecognised is not instant.
fn instant_segment(words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let mut i = 0;
    while i < words.len() {
        if assignment(&words[i]) {
            i += 1;
        } else if let Some(n) = redirection(&words[i]) {
            i += n;
        } else {
            break;
        }
    }
    i >= words.len()
        || words
            .get(command_index(words))
            .is_some_and(|c| INSTANT_COMMANDS.contains(&basename(c)))
}

/// Whether the command text shows its one Gradle run starting the moment the hook allows the whole
/// command: what `reserved` needs, beside the start-up grace and the client JVMs, before it
/// releases a Gradle-only admission early. The row's `ts` is stamped when the whole command is
/// allowed, so with no client JVM in sight "finished" and "not started yet" look the same; a run
/// reached only after a sleep, a pull, a second Gradle run or a substitution is held for the whole
/// warm-up window, as a cargo row is. What follows the Gradle segment does not matter. When
/// unsure, false.
fn gradle_starts_at_once(command: &str) -> bool {
    // A heredoc's body is dropped by `lex`, so a substitution (or a second Gradle run) inside one
    // is invisible to the checks below: any `<<` in the text is held.
    if command.contains("<<") {
        return false;
    }
    // The shell deletes a backslash-newline, `lex` keeps the newline: joined first, or it would
    // split a `$(` in two.
    let Some(tokens) = lex(&command.replace("\\\n", "")) else {
        return false;
    };
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut segment: Vec<String> = Vec::new();
    for token in tokens.iter().chain(std::iter::once(&ShellToken::Separator)) {
        match token {
            ShellToken::Word(word) => segment.push(word.clone()),
            ShellToken::Separator => segments.push(std::mem::take(&mut segment)),
        }
    }
    let mut gradle = None;
    for (i, segment) in segments.iter().enumerate() {
        if segment_toolchain(segment) == Some(Toolchain::Gradle) {
            if gradle.is_some() {
                return false; // a second Gradle run can still be ahead
            }
            gradle = Some(i);
        }
    }
    let Some(gradle) = gradle else {
        return false;
    };
    // A later run `segment_toolchain` does not see: behind a keyword, a parenthesis or `bash -c`,
    // or under a name only the shell knows. A script of another name that runs Gradle is not seen.
    if segments[gradle + 1..]
        .iter()
        .any(|segment| unknown_command(segment) || segment.iter().any(|word| names_gradle(word)))
    {
        return false;
    }
    // Every segment before the Gradle one is instant, and no word up to and including it carries
    // a substitution; the words after it are that run's own tail.
    segments[..gradle]
        .iter()
        .all(|segment| instant_segment(segment))
        && segments[..=gradle]
            .iter()
            .flatten()
            .all(|word| !substitution(word))
}

/// Estimate of an argv (a `gate run` command or a holder's), looking through `sh -c "..."`.
fn argv_estimate(argv: &[String], cfg: &Config) -> Estimate {
    let mut estimate = Estimate::default();
    if let Some((toolchain, forks)) = segment_estimate(argv, cfg) {
        estimate.add(toolchain, forks);
        return estimate;
    }
    if let Some(script) = shell_script(argv) {
        return command_estimate(script, cfg);
    }
    estimate
}

/// Test runners with timeouts of their own (vitest under jsdom: 5s; Playwright): on a machine near
/// its load limit they fail falsely, so they are judged on the timed limit.
const TIMED_RUNNERS: [&str; 3] = ["vitest", "playwright", "jest"];
/// What runs JavaScript packages, and so drives no compiler.
const JS_LAUNCHERS: [&str; 7] = ["npx", "npm", "pnpm", "yarn", "node", "bunx", "bun"];

/// Test runners that are known not to drive cargo or Gradle: they are checked on the `other`
/// row. Anything else unrecognised (`make`, `just`, a shell script) may drive one.
fn runs_no_compiler(argv: &[String]) -> bool {
    argv.get(command_index(argv)).is_some_and(|c| {
        let name = basename(c);
        JS_LAUNCHERS.contains(&name)
            || TIMED_RUNNERS.contains(&name)
            || matches!(name, "pytest" | "python" | "python3")
    })
}

/// The program a segment runs, looked for through its wrappers (`env`, `nice`, `timeout` ...) and
/// the JavaScript launchers: `npx`/`bunx` X, `pnpm`/`yarn` [exec|dlx] X, `npm exec`/`npm x` X,
/// `bun x` X. None for a launcher's own verb (`npm test`): what that runs is in package.json.
fn launched(words: &[String]) -> Option<&str> {
    let i = command_index(words);
    let name = basename(words.get(i)?);
    let rest = &words[i + 1..];
    // Its first word that is neither an option (`--yes`, `--`) nor the value of one that takes a
    // value (`--dir web`; `--dir=web` is one word).
    let first = |words: &'_ [String]| -> Option<usize> {
        let mut at = 0;
        while let Some(word) = words.get(at) {
            if !word.starts_with('-') {
                return Some(at);
            }
            at += if takes_value(name, word) { 2 } else { 1 };
        }
        None
    };
    let after = |at: usize| first(&rest[at + 1..]).map(|next| basename(&rest[at + 1 + next]));
    match name {
        "npx" | "bunx" => first(rest).map(|at| basename(&rest[at])),
        "pnpm" | "yarn" => match first(rest)? {
            at if matches!(rest[at].as_str(), "exec" | "dlx") => after(at),
            at => Some(basename(&rest[at])),
        },
        "npm" | "bun" => match first(rest)? {
            at if matches!(rest[at].as_str(), "exec" | "x") => after(at),
            _ => None,
        },
        other => Some(other),
    }
}

/// The options of the JavaScript launchers that take the next word as their value: the
/// directory (`pnpm --dir`/`-C`, `npm --prefix`, `yarn`/`bun --cwd`), the workspace package
/// (`pnpm --filter`/`-F`, `npm --workspace`/`-w`) or the package to install (`npx`/`bunx`
/// `--package`/`-p`).
const VALUE_OPTIONS: [&str; 10] = [
    "--dir",
    "-C",
    "--filter",
    "-F",
    "--prefix",
    "--package",
    "-p",
    "--workspace",
    "-w",
    "--cwd",
];

/// Whether `option`, given to `launcher` as a word of its own, takes the next word as its value.
/// pnpm's `-w` is `--workspace-root`, which takes none.
fn takes_value(launcher: &str, option: &str) -> bool {
    VALUE_OPTIONS.contains(&option) && !(launcher == "pnpm" && option == "-w")
}

/// The script of `sh -c "..."` (or bash, zsh) when that is what an argv runs.
fn shell_script(argv: &[String]) -> Option<&str> {
    let i = command_index(argv);
    if argv
        .get(i)
        .is_some_and(|c| matches!(basename(c), "sh" | "bash" | "zsh"))
    {
        return argv[i + 1..]
            .iter()
            .skip_while(|a| *a != "-c")
            .nth(1)
            .map(String::as_str);
    }
    None
}

/// Whether an argv runs vitest, playwright or jest: itself, through a launcher, or in any segment
/// of the script of `sh -c`.
fn runs_timed_runner(argv: &[String]) -> bool {
    launched(argv).is_some_and(|w| TIMED_RUNNERS.contains(&w))
        || shell_script(argv).is_some_and(script_runs_timed_runner)
}

/// Whether any segment of a shell script runs vitest, playwright or jest (a segment that is
/// itself `sh -c "..."` is looked into in turn).
fn script_runs_timed_runner(script: &str) -> bool {
    let Some(tokens) = lex(script) else {
        return false;
    };
    let mut segment = Vec::new();
    for token in tokens.iter().chain(std::iter::once(&ShellToken::Separator)) {
        match token {
            ShellToken::Word(word) => segment.push(word.clone()),
            ShellToken::Separator => {
                if runs_timed_runner(&segment) {
                    return true;
                }
                segment.clear();
            }
        }
    }
    false
}

/// Whether a run is timed, and so judged on the timed load limit: kind `e2e`, or a command that
/// runs vitest, playwright or jest.
fn is_timed(kind: Kind, argv: &[String]) -> bool {
    kind == Kind::E2e || runs_timed_runner(argv)
}

/// The same for the shell command the hook is given: timed when any of its segments is.
fn script_is_timed(kind: Kind, script: &str) -> bool {
    kind == Kind::E2e || script_runs_timed_runner(script)
}

/// The load limit a run is judged on: the timed one for a timed run.
fn load_limit(cfg: &Config, timed: bool) -> f64 {
    if timed {
        cfg.max_load * cfg.limits.timed_load_factor
    } else {
        cfg.max_load
    }
}

fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolved(base: &Path, value: &str) -> PathBuf {
    let expanded = if value == "~" || value.starts_with("~/") {
        env::var("HOME")
            .map(|home| format!("{home}{}", &value[1..]))
            .unwrap_or_else(|_| value.to_owned())
    } else {
        value.to_owned()
    };
    let path = Path::new(&expanded);
    normalized(&if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    })
}

/// The Cargo subcommand of an identity's argv, skipping global flags and their values
/// the way `segment_kind` does, so a flag value (a path) never stands in for it.
fn cargo_subcommand(argv: &[String]) -> String {
    let mut i = 0;
    while let Some(arg) = argv.get(i) {
        if arg.starts_with('-') {
            let takes_value = matches!(
                arg.as_str(),
                "-C" | "--config" | "--manifest-path" | "--target-dir" | "-Z" | "--color"
            );
            i += 1 + usize::from(takes_value);
        } else {
            return arg.clone();
        }
    }
    "cargo".into()
}

fn option_value<'a>(words: &'a [String], key: &str) -> Option<&'a str> {
    words.iter().enumerate().find_map(|(i, word)| {
        if word == key {
            words.get(i + 1).map(String::as_str)
        } else {
            word.strip_prefix(key).and_then(|v| v.strip_prefix('='))
        }
    })
}

fn identity(words: &[String], base: &Path, inherited_target: Option<&str>) -> Option<Identity> {
    let cargo = command_index(words);
    if basename(words.get(cargo)?) != "cargo" {
        return None;
    }
    let prefix = &words[..cargo];
    let env_dir = option_value(prefix, "-C").or_else(|| option_value(prefix, "--chdir"));
    let cargo_words = &words[cargo + 1..];
    let dir = normalized(base);
    let dir = env_dir.map(|v| resolved(&dir, v)).unwrap_or(dir);
    let dir = option_value(cargo_words, "-C")
        .map(|v| resolved(&dir, v))
        .unwrap_or(dir);
    let dir = option_value(cargo_words, "--manifest-path")
        .map(|v| resolved(&dir, v).parent().unwrap_or(&dir).to_path_buf())
        .unwrap_or(dir);
    let mut argv = Vec::new();
    let mut i = 0;
    while i < cargo_words.len() {
        let word = &cargo_words[i];
        if let Some(n) = redirection(word) {
            i += n;
            continue;
        }
        if i == 0 && word.starts_with('+') {
            i += 1;
            continue;
        }
        argv.push(word.clone());
        i += 1;
    }
    let prefix_target = prefix
        .iter()
        .find_map(|word| word.strip_prefix("CARGO_TARGET_DIR="));
    let target_value = option_value(cargo_words, "--target-dir")
        .or(prefix_target)
        .or(inherited_target);
    let target = Some(
        target_value
            .map(|v| resolved(&dir, v))
            .unwrap_or_else(|| dir.join("target")),
    );
    Some(Identity { argv, dir, target })
}

/// Classify a command and identify its selected heavy Cargo segment using the payload cwd.
pub fn classify_with_cwd(command: &str, cwd: &Path) -> (Classification, Option<Identity>) {
    let Some(tokens) = lex(command) else {
        return (Classification::Unparsed, None);
    };
    let mut segment = Vec::new();
    let mut selected = None;
    let mut current_dir = if cwd.is_absolute() {
        normalized(cwd)
    } else {
        env::current_dir()
            .map(|base| normalized(&base.join(cwd)))
            .unwrap_or_else(|_| normalized(cwd))
    };
    for token in tokens.iter().chain(std::iter::once(&ShellToken::Separator)) {
        match token {
            ShellToken::Word(word) => segment.push(word.clone()),
            ShellToken::Separator => {
                if let Some(kind) = segment_kind(&segment) {
                    if selected
                        .as_ref()
                        .is_none_or(|(old, _)| *old != Kind::Test && kind == Kind::Test)
                    {
                        selected = Some((
                            kind,
                            identity(
                                &segment,
                                &current_dir,
                                env::var("CARGO_TARGET_DIR").ok().as_deref(),
                            ),
                        ));
                    }
                }
                if segment.first().is_some_and(|w| w == "cd") {
                    if let Some(path) = segment.get(1) {
                        current_dir = resolved(&current_dir, path);
                    }
                }
                segment.clear();
            }
        }
    }
    selected.map_or((Classification::NotHeavy, None), |(kind, id)| {
        (Classification::Heavy(kind), id)
    })
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Test => "test",
            Self::E2e => "e2e",
            Self::Other => "other",
        }
    }

    /// Whether `compiling` is listed for this kind. Information only: a compiler decides nothing.
    fn checks_compilers(self) -> bool {
        matches!(self, Self::Build | Self::Test)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Holder {
    pub pid: u32,
    pub kind: String,
    pub command: Vec<String>,
    pub started_at: u64,
    #[serde(default, skip_serializing)]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing)]
    pub target: Option<String>,
    /// `gate run --hold-load N`: cores held for the whole life of the run, not only its warm-up.
    /// A lock file written before the field existed holds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_load: Option<f64>,
}

#[derive(Serialize, Clone)]
pub struct Process {
    pub pid: u32,
    pub name: String,
    pub cwd: String,
}

#[derive(Serialize)]
pub struct Broker {
    pub pid: u32,
    pub cwd_arg: Option<String>,
    pub cwd_exists: bool,
    pub children: Vec<Process>,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub load_1m: f64,
    /// macOS only (see `host_macos::metrics`): there `load_1m` is not the load average but the
    /// busy cores, averaged over a minute, and this says which of the two it is:
    /// `cpu_busy_ewma60`, or `loadavg_saturated` where nine CPUs in ten are busy and the load
    /// average is the larger.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_source: Option<&'static str>,
    /// macOS only, with `load_source`: the 1-minute load average itself, to compare the figure
    /// by.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loadavg_1m: Option<f64>,
    pub swap_used_mb: u64,
    pub mem_available_mb: u64,
    /// PSI `some avg10` from `pressure/memory`; None when the kernel has no PSI.
    pub mem_pressure_some_avg10: Option<f64>,
    /// The `gate run` runs holding a lock file in the gate directory, the new registrations and
    /// the slot and compiler locks of runs started before the upgrade alike.
    pub holders: Vec<Holder>,
    pub limits: Limits,
    /// Compilers of our own uid, for information: they decide nothing.
    pub compiling: Vec<Process>,
    pub orphan_brokers: Vec<Broker>,
    /// Recent hook admissions (see `Admission`); counted by `reserved` like warming-up holders.
    #[serde(skip)]
    admissions: Vec<Admission>,
    /// Gradle client JVMs of our own uid (`gradlew`/`gradle` while a build runs; see
    /// `is_gradle_client`). None where processes were not read: then nothing is released early.
    #[serde(skip)]
    gradle_clients: Option<usize>,
    /// Whose lock files count, and where they are: for `refresh`.
    #[serde(skip)]
    uid: u32,
    #[serde(skip)]
    gate_dir: PathBuf,
    /// Holders whose `--hold-load` this process's decisions leave out, by (pid, started_at): those
    /// of the `gate run` it runs under (`CLAUDECAT_HOLDER_PIDS`). Only decisions: the capacity
    /// reported counts every hold.
    #[serde(skip)]
    exempt: BTreeSet<(u32, u64)>,
}

/// The machine's resources and the limits derived from them, with where each limit came from.
#[derive(Serialize, Clone, Debug)]
pub struct Limits {
    pub cpus: Option<usize>,
    pub mem_total_mb: Option<u64>,
    pub max_load: f64,
    pub max_load_basis: String,
    /// `CLAUDECAT_TIMED_LOAD_FACTOR`: timed runs are judged on `max_load` times this.
    pub timed_load_factor: f64,
    /// `max_load * timed_load_factor`: the load limit of an e2e run or a vitest, playwright or jest
    /// run.
    pub timed_max_load: f64,
}

struct Config {
    proc_root: PathBuf,
    gate_dir: PathBuf,
    max_load: f64,
    max_mem_pressure: f64,
    min_available_mb: u64,
    limits: Limits,
    reserve_gradle_mb: u64,
    reserve_cargo_mb: u64,
    reserve_warmup_secs: u64,
    /// `CLAUDECAT_GRADLE_CLIENT_GRACE_SECS`, else `GRADLE_CLIENT_GRACE_SECS`.
    gradle_client_grace_secs: u64,
    reserve_cargo_load: f64,
    reserve_gradle_load: f64,
    reserve_other_mb: u64,
}

fn positive_f64(key: &str, default: f64) -> f64 {
    env::var(key)
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(default)
}

fn positive_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

/// Our own uid. Linux reads the real /proc/self (CLAUDECAT_PROC_ROOT may be a fixture); macOS has no
/// /proc, so it asks the kernel.
pub fn own_uid() -> io::Result<u32> {
    #[cfg(target_os = "macos")]
    {
        Ok(crate::host_macos::uid())
    }
    #[cfg(not(target_os = "macos"))]
    {
        fs::metadata("/proc/self").map(|m| m.uid())
    }
}

/// Prefix of the error `metrics` returns when load or memory cannot be read. The gate denies on it
/// instead of allowing: with no figures it cannot tell an idle machine from one that is swapping.
const UNREADABLE: &str = "machine resources unreadable";

pub(crate) fn own_uid_for_stats() -> Option<u32> {
    own_uid().ok()
}

fn unreadable(e: &io::Error) -> bool {
    e.to_string().starts_with(UNREADABLE)
}

fn unreadable_reason(e: &io::Error) -> String {
    format!("gate denied (resources) {e}; refusing heavy work until load and memory can be read")
}

/// Logical CPUs listed in `cpuinfo`; None when the proc root has no such file.
fn cpus(root: &Path) -> Option<usize> {
    #[cfg(target_os = "macos")]
    if crate::host_macos::native(root) {
        return crate::host_macos::cpus();
    }
    let n = fs::read_to_string(root.join("cpuinfo"))
        .ok()?
        .lines()
        .filter(|line| {
            line.split(':')
                .next()
                .is_some_and(|key| key.trim() == "processor")
        })
        .count();
    (n > 0).then_some(n)
}

fn mem_total_mb(root: &Path) -> Option<u64> {
    #[cfg(target_os = "macos")]
    if crate::host_macos::native(root) {
        return crate::host_macos::mem_total_mb();
    }
    fs::read_to_string(root.join("meminfo"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()
        .map(|kb| kb / 1024)
}

/// Load limit: `LOAD_PER_CPU` per CPU. Environment variables win. There is no slot limit: the
/// gate judges load (with what is reserved for warming-up runs) and memory.
fn limits(root: &Path) -> Limits {
    let cpus = cpus(root);
    let mem_total_mb = mem_total_mb(root);
    let env_load = env::var("CLAUDECAT_MAX_LOAD")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0);
    #[allow(clippy::cast_precision_loss)]
    let (max_load, max_load_basis) = if let Some(n) = env_load {
        (n, "CLAUDECAT_MAX_LOAD".to_owned())
    } else if let Some(c) = cpus {
        (c as f64 * LOAD_PER_CPU, format!("cpus {c}x{LOAD_PER_CPU}"))
    } else {
        (DEFAULT_LOAD, "default (cpus unknown)".to_owned())
    };
    let timed_load_factor = timed_factor(env::var("CLAUDECAT_TIMED_LOAD_FACTOR").ok().as_deref());
    Limits {
        cpus,
        mem_total_mb,
        max_load,
        max_load_basis,
        timed_load_factor,
        timed_max_load: two_decimals(max_load * timed_load_factor),
    }
}

/// The timed share of max_load as `CLAUDECAT_TIMED_LOAD_FACTOR` states it: a number in (0, 1],
/// else the default. Above 1 it would raise the limit, which is no lower limit at all.
fn timed_factor(value: Option<&str>) -> f64 {
    value
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0 && *n <= 1.0)
        .unwrap_or(DEFAULT_TIMED_LOAD_FACTOR)
}

/// Load reserved for a cargo run: `CLAUDECAT_RESERVE_CARGO_LOAD`, else at least 2.0 and a quarter
/// of the CPUs.
fn reserve_cargo_load(cpus: Option<usize>) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let default = cpus.map_or(DEFAULT_RESERVE_CARGO_LOAD, |c| {
        DEFAULT_RESERVE_CARGO_LOAD.max(c as f64 * CARGO_LOAD_PER_CPU)
    });
    positive_f64("CLAUDECAT_RESERVE_CARGO_LOAD", default)
}

pub(crate) fn rollout_memory_limits() -> (u64, u64, f64) {
    (
        positive_u64("CLAUDECAT_MIN_AVAILABLE_MB", DEFAULT_AVAILABLE_MB),
        positive_u64("CLAUDECAT_RESERVE_CARGO_MB", DEFAULT_RESERVE_CARGO_MB),
        positive_f64("CLAUDECAT_MAX_MEM_PRESSURE", DEFAULT_MEM_PRESSURE),
    )
}

pub(crate) fn proc_root() -> PathBuf {
    env::var_os("CLAUDECAT_PROC_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc"))
}

fn config() -> io::Result<Config> {
    let proc_root = proc_root();
    let reserve_gradle_mb = positive_u64("CLAUDECAT_RESERVE_GRADLE_MB", DEFAULT_RESERVE_GRADLE_MB);
    let (min_available_mb, reserve_cargo_mb, max_mem_pressure) = rollout_memory_limits();
    let limits = limits(&proc_root);
    let gate_dir = gate_dir()?;
    let reserve_cargo_load = reserve_cargo_load(limits.cpus);
    Ok(Config {
        proc_root,
        gate_dir,
        max_load: limits.max_load,
        max_mem_pressure,
        min_available_mb,
        limits,
        reserve_gradle_mb,
        reserve_cargo_mb,
        reserve_warmup_secs: positive_u64(
            "CLAUDECAT_RESERVE_WARMUP_SECS",
            DEFAULT_RESERVE_WARMUP_SECS,
        ),
        gradle_client_grace_secs: positive_u64(
            "CLAUDECAT_GRADLE_CLIENT_GRACE_SECS",
            GRADLE_CLIENT_GRACE_SECS,
        ),
        reserve_cargo_load,
        reserve_gradle_load: positive_f64(
            "CLAUDECAT_RESERVE_GRADLE_LOAD",
            DEFAULT_RESERVE_GRADLE_LOAD,
        ),
        reserve_other_mb: positive_u64("CLAUDECAT_RESERVE_OTHER_MB", DEFAULT_RESERVE_OTHER_MB),
    })
}

/// The gate directory, where the gate keeps its state: `CLAUDECAT_GATE_DIR`, else
/// `$XDG_RUNTIME_DIR/claudecat/gate`, else `/tmp/claudecat-<uid>/gate`.
fn gate_dir() -> io::Result<PathBuf> {
    if let Some(dir) = env::var_os("CLAUDECAT_GATE_DIR") {
        Ok(PathBuf::from(dir))
    } else if let Some(dir) = env::var_os("XDG_RUNTIME_DIR") {
        Ok(PathBuf::from(dir).join("claudecat/gate"))
    } else {
        // Use the real proc mount, as snapshot() does: CLAUDECAT_PROC_ROOT may be a fixture.
        let uid = own_uid()?;
        Ok(PathBuf::from(format!("/tmp/claudecat-{uid}/gate")))
    }
}

/// What one reading of the machine gives. `load_1m` is the 1-minute load average, on Linux and
/// wherever there is a proc tree to read. On macOS it is the busy cores, averaged over a minute,
/// instead -- or, from nine CPUs in ten busy, the larger of those and the load average (see
/// `host_macos::metrics`) -- and the two fields after it say so there: None everywhere else,
/// and so in no other document.
#[derive(Clone, Copy, Debug)]
struct Reading {
    load_1m: f64,
    swap_used_mb: u64,
    mem_available_mb: u64,
    /// What `load_1m` is on macOS: `cpu_busy_ewma60` or `loadavg_saturated`.
    load_source: Option<&'static str>,
    /// On macOS, the 1-minute load average itself.
    loadavg_1m: Option<f64>,
}

/// The error of a reading of the machine, marked `UNREADABLE`.
fn as_unreadable(e: io::Error) -> io::Error {
    io::Error::other(format!("{UNREADABLE}: {e}"))
}

pub(crate) fn metrics(root: &Path) -> io::Result<(f64, u64, u64)> {
    read_metrics(root)
        .map(|r| (r.load_1m, r.swap_used_mb, r.mem_available_mb))
        .map_err(as_unreadable)
}

fn read_metrics(root: &Path) -> io::Result<Reading> {
    #[cfg(target_os = "macos")]
    if crate::host_macos::native(root) {
        // The busy-cores figure keeps its state in the gate directory; with none to keep it in,
        // the load is the load average.
        let (load, swap_used_mb, mem_available_mb) =
            crate::host_macos::metrics(gate_dir().ok().as_deref())?;
        return Ok(Reading {
            load_1m: load.figure,
            swap_used_mb,
            mem_available_mb,
            load_source: load.source,
            loadavg_1m: load.source.map(|_| load.loadavg_1m),
        });
    }
    let load = fs::read_to_string(root.join("loadavg"))?
        .split_whitespace()
        .next()
        .ok_or_else(|| io::Error::other("missing load average"))?
        .parse::<f64>()
        .map_err(|_| io::Error::other("invalid load average"))?;
    let mem = fs::read_to_string(root.join("meminfo"))?;
    let field = |name: &str| -> io::Result<u64> {
        mem.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| io::Error::other(format!("missing {name}")))
    };
    let swap = field("SwapTotal:")?.saturating_sub(field("SwapFree:")?) / 1024;
    let available = field("MemAvailable:")? / 1024;
    Ok(Reading {
        load_1m: load,
        swap_used_mb: swap,
        mem_available_mb: available,
        load_source: None,
        loadavg_1m: None,
    })
}

/// PSI is optional: a kernel without CONFIG_PSI has no file, and one booted with psi=0 fails the
/// read. Either way the gate falls back to MemAvailable alone instead of failing open.
pub(crate) fn mem_pressure(root: &Path) -> Option<f64> {
    fs::read_to_string(root.join("pressure/memory"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
}

/// What the runs still warming up hold back for the ones that follow.
#[derive(Debug, Default, Clone)]
struct Reservation {
    /// Memory per toolchain, in MB.
    memory: BTreeMap<Toolchain, u64>,
    /// Memory of `other` runs that name no toolchain, in MB.
    other_mb: u64,
    /// Load, decaying linearly over the warm-up window.
    load: f64,
    /// Seconds until the last of these runs is past the window.
    warmup_left: u64,
    /// Runs still inside the window, holders and admissions alike, whether they reserve anything
    /// or not.
    warming: usize,
    /// Load held by `gate run --hold-load` holders for as long as they live: no window, no decay.
    held_load: f64,
    /// Who holds it, in the order listed.
    holds: Vec<Hold>,
}

/// One holder's `--hold-load`.
#[derive(Debug, Clone)]
struct Hold {
    pid: u32,
    /// Its lock file's `started_at`: with the pid, what an exemption names it by.
    started_at: u64,
    /// The first 60 characters of its command, to name it by.
    command: String,
    load: f64,
}

impl Reservation {
    /// Memory held back in all.
    fn mb(&self) -> u64 {
        self.memory
            .values()
            .fold(self.other_mb, |sum, mb| sum.saturating_add(*mb))
    }

    /// The same without the holds of `holders` (pid, started_at): a holder's own gate does not
    /// wait for itself.
    fn exempting(mut self, holders: &BTreeSet<(u32, u64)>) -> Self {
        self.holds
            .retain(|h| !holders.contains(&(h.pid, h.started_at)));
        self.held_load = self.holds.iter().map(|h| h.load).sum();
        self
    }

    /// What a denial the holds cause waits for.
    fn holders_end(&self) -> &'static str {
        if self.holds.len() == 1 {
            "that holder ends"
        } else {
            "those holders end"
        }
    }
}

/// Adds what one run holds back `elapsed` seconds into the warm-up window: the estimate of its
/// command, and `reserve_other_mb` for a run of the `other` row that names no toolchain. The
/// memory is held in full for the whole window; the load decays linearly, roughly as load_1m picks
/// up the real load, so the two neither double count at the end of the window nor leave a gap
/// after it. Every run that reserves anything, memory or load, also lengthens `warmup_left`: a
/// denial it causes is over no sooner than that.
fn reserve_into(
    estimate: &Estimate,
    other_row: bool,
    elapsed: u64,
    cfg: &Config,
    out: &mut Reservation,
) {
    estimate.reserve_into(&mut out.memory, cfg);
    if other_row {
        out.other_mb = out.other_mb.saturating_add(cfg.reserve_other_mb);
    }
    if estimate.toolchains.is_empty() && !other_row {
        return;
    }
    #[allow(clippy::cast_precision_loss)]
    let left = (cfg.reserve_warmup_secs - elapsed) as f64 / cfg.reserve_warmup_secs as f64;
    out.load += estimate.load(cfg) * left;
    out.warmup_left = out.warmup_left.max(cfg.reserve_warmup_secs - elapsed);
}

/// What the holders and admissions still inside the warm-up window reserve. A run older than the
/// window is already inside MemAvailable and load_1m, so reserving it again would count it twice.
/// One stamped in the future (clock step, hand edit) reserves nothing until the clock catches up.
fn reserved(s: &Snapshot, cfg: &Config, now: u64) -> Reservation {
    let warming = |started_at: u64| {
        started_at <= now.saturating_add(ADMISSION_CLOCK_SLACK_SECS)
            && now.saturating_sub(started_at) < cfg.reserve_warmup_secs
    };
    let mut out = Reservation::default();
    for holder in &s.holders {
        // A hold lasts as long as its holder: a holder is listed only while its lock is held.
        if let Some(load) = holder.hold_load.filter(|n| n.is_finite() && *n > 0.0) {
            out.held_load += load;
            out.holds.push(Hold {
                pid: holder.pid,
                started_at: holder.started_at,
                command: holder.command.join(" ").chars().take(60).collect(),
                load,
            });
        }
        if warming(holder.started_at) {
            out.warming += 1;
            // The run was checked on the `other` row -- declared `other`, or a test runner that
            // drives no compiler whatever kind it declared (`gate run --kind test -- python3 …`) --
            // so it is memory it holds back, like any other run of that row.
            let other_row = holder.kind == "other" || runs_no_compiler(&holder.command);
            let estimate = argv_estimate(&holder.command, cfg);
            reserve_into(
                &estimate,
                other_row,
                now.saturating_sub(holder.started_at),
                cfg,
                &mut out,
            );
        }
    }
    let finished = |a: &Admission| {
        s.gradle_clients == Some(0)
            && a.toolchains == [Toolchain::Gradle]
            && a.starts_at_once
            && now.saturating_sub(a.ts) >= cfg.gradle_client_grace_secs
    };
    for admission in &s.admissions {
        if warming(admission.ts) && !finished(admission) {
            out.warming += 1;
            // Only a command that names a toolchain is admitted, so a row never needs `other_mb`.
            reserve_into(
                &admission.estimate(),
                false,
                now.saturating_sub(admission.ts),
                cfg,
                &mut out,
            );
        }
    }
    out
}

fn one() -> u64 {
    1
}

fn is_one(n: &u64) -> bool {
    *n == 1
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// A denial of `gate check` or `gate run` goes into the deny log like a hook's, so that the log
/// shows every path that was refused. The row names neither a session nor a command, and nothing
/// a dispatch sends is recorded: only the path, its kind and the figures.
fn record_path_deny(path: &str, kind: Kind, reasons: &str, ctx: crate::gate_stats::DenyContext) {
    let _ = record_deny(
        unix_now(),
        None,
        None,
        &format!("{path}:{}", kind.as_str()),
        reasons,
        ctx,
    );
}

/// A command the PreToolUse hook allowed. Claude runs it directly, so it registers no holder;
/// until the warm-up window passes the row stands in for one. No command text is stored.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Admission {
    ts: u64,
    session: Option<String>,
    toolchains: Vec<Toolchain>,
    /// Forks of a Gradle test run. A row without the field (written before it existed) is one
    /// fork, and it is written only when it differs, so such rows stay in the old shape.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    gradle_forks: u64,
    /// Whether the command text shows the row's single Gradle run starting the moment the hook
    /// allowed the whole command (see `gradle_starts_at_once`): only such a row may be released
    /// early on the start-up grace and the client JVMs alone. A row without the field (written
    /// before it existed) reads false, so it is held: the safe direction.
    #[serde(default, skip_serializing_if = "is_false")]
    starts_at_once: bool,
}

impl Admission {
    fn estimate(&self) -> Estimate {
        Estimate {
            toolchains: self.toolchains.clone(),
            gradle_forks: self.gradle_forks,
        }
    }
}

const ADMISSION_FILE: &str = "admitted.jsonl";
const ADMISSION_LOCK: &str = "admission.lock";
const ADMISSION_MAX_ROWS: usize = 64;
const ADMISSION_LOCK_BUDGET: Duration = Duration::from_millis(50);
const ADMISSION_CLOCK_SLACK_SECS: u64 = 5;

/// How long a Gradle-only admission is held whatever the processes say: the time `./gradlew` takes
/// to start its client JVM. Past it, an admission whose command shows its Gradle run starting with
/// the whole command (`starts_at_once`) and with no Gradle client left has finished, and its memory
/// is MemAvailable's again -- holding it to the end of the warm-up window refused the next build
/// for up to a minute after a short one. A row that cannot show it (one written by an older build,
/// or a command like `sleep 30 && ./gradlew test`) is held for the whole warm-up window, as a cargo
/// row is: with no client in sight, "finished" and "not started yet" look the same.
const GRADLE_CLIENT_GRACE_SECS: u64 = 10;

/// Admissions younger than the warm-up window; unparsable lines are skipped.
fn read_admissions(dir: &Path, now: u64, warmup: u64) -> io::Result<Vec<Admission>> {
    let text = match fs::read_to_string(dir.join(ADMISSION_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str::<Admission>(line).ok())
        // A row stamped in the future (clock step, hand edit) would otherwise stay "fresh"
        // until the clock catches up.
        .filter(|a| a.ts <= now.saturating_add(ADMISSION_CLOCK_SLACK_SECS))
        .filter(|a| now.saturating_sub(a.ts) < warmup)
        .map(|mut a| {
            a.toolchains.sort();
            a.toolchains.dedup();
            // A hand-edited 0 would reserve nothing where one fork is the least a run takes.
            a.gradle_forks = a.gradle_forks.max(1);
            a
        })
        .collect())
}

/// Exclusive hold on `admission.lock`: the one critical section of the hook and of `gate run`,
/// where each re-reads the registry, decides and records.
struct AdmissionGuard {
    dir: PathBuf,
    _lock: File,
}

impl AdmissionGuard {
    /// None on timeout or any I/O error: a broken cache must never decide an outcome, so callers
    /// fail open and just skip recording. (Fresh rows read without the lock are still real
    /// reservations and keep counting; only the atomic check-then-record is lost.)
    fn acquire(dir: &Path, budget: Duration) -> Option<Self> {
        let lock = lock_file(&dir.join(ADMISSION_LOCK)).ok()?;
        let start = std::time::Instant::now();
        loop {
            match lock.try_lock() {
                Ok(()) => {
                    return Some(Self {
                        dir: dir.to_owned(),
                        _lock: lock,
                    })
                }
                Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < budget => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => return None,
            }
        }
    }

    /// What `critical` returns, with the lock held while it runs and released before this
    /// returns: nothing the caller does afterwards -- starting a child, printing -- is under it.
    fn under<T>(self, critical: impl FnOnce() -> T) -> T {
        critical()
    }

    /// Append `row` after pruning rows older than the warm-up window, keeping the newest 64.
    fn admit(&self, row: Admission, now: u64, warmup: u64) -> io::Result<()> {
        let mut rows = read_admissions(&self.dir, now, warmup)?;
        // Commands of one session normally run one after another, so a new admission replaces
        // that session's earlier one for the same toolchain: the earlier command has most likely
        // finished and its memory is already inside MemAvailable. Without this, a few quick
        // `cargo check` runs would add up to a reservation that denies on an idle machine.
        for old in rows.iter_mut().filter(|old| old.session == row.session) {
            old.toolchains.retain(|t| !row.toolchains.contains(t));
        }
        rows.retain(|old| !old.toolchains.is_empty());
        rows.push(row);
        let skip = rows.len().saturating_sub(ADMISSION_MAX_ROWS);
        let mut data = Vec::new();
        for row in &rows[skip..] {
            serde_json::to_writer(&mut data, row)?;
            data.push(b'\n');
        }
        let tmp = self.dir.join(format!("{ADMISSION_FILE}.tmp"));
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&data)?;
        fs::rename(&tmp, self.dir.join(ADMISSION_FILE))
    }
}

fn reserved_figure(table: &Reservation) -> String {
    let mut rows: Vec<_> = table
        .memory
        .iter()
        .map(|(toolchain, mb)| format!("{}:{mb}MB", toolchain.as_str()))
        .collect();
    if table.other_mb > 0 {
        rows.push(format!("other:{}MB", table.other_mb));
    }
    if rows.is_empty() {
        return "reserved=none".into();
    }
    format!("reserved={}", rows.join(","))
}

/// Memory figures shared by every deny message, as key=value/limit.
fn memory_figures(s: &Snapshot, cfg: &Config, table: &Reservation) -> String {
    let psi = match s.mem_pressure_some_avg10 {
        Some(psi) => format!("{psi:.2}/{:.2}", cfg.max_mem_pressure),
        None => "n/a".into(),
    };
    format!(
        "psi_some_avg10={psi} avail={}MB/{}MB swap={}MB {}",
        s.mem_available_mb,
        cfg.min_available_mb,
        s.swap_used_mb,
        reserved_figure(table)
    )
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// The registration of a `gate run`: its lock file, held until dropped.
struct Registration {
    /// The lock. Never read: it is kept for the lock it holds, released when dropped.
    _file: File,
    path: PathBuf,
}

impl Drop for Registration {
    /// Unlinks the file while its lock is still held (`_file` is dropped after this returns), so
    /// nobody finds a listed file unlocked and mistakes it for a stale one to clean up, or for a
    /// holder.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Sixteen hex digits for a registration's name: eight bytes of `/dev/urandom` or, without it, a
/// hash of the clock, our pid and thread. The pid alone could be reused by the next run.
fn random_hex() -> String {
    let mut bytes = [0u8; 8];
    if File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .is_err()
    {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let digest = Sha256::digest(format!(
            "{} {nanos} {:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        bytes.copy_from_slice(&digest[..8]);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Create the gate directory, private (0700) like every parent it has to create: its default path
/// under `/tmp` is predictable, and it holds lock files only our own uid may count.
fn ensure_gate_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)
}

/// Register a `gate run` for `holder` by the protocol of the load-only design: the file is created
/// under a name no enumerator lists and locked at once, the holder JSON is written and synced, and
/// only then does the file get its listed name. Whatever carries a listed name is therefore locked
/// and complete.
fn register(cfg: &Config, holder: &Holder) -> io::Result<Registration> {
    let random = random_hex();
    let temporary = cfg.gate_dir.join(format!(".reg-{random}"));
    let path = cfg
        .gate_dir
        .join(format!("run-{}-{random}.lock", holder.pid));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.lock()?;
    let written = write_holder(&mut file, holder).and_then(|()| file.sync_all());
    match written {
        Ok(()) => fs::rename(&temporary, &path).map(|()| Registration { _file: file, path }),
        Err(e) => {
            let _ = fs::remove_file(&temporary);
            Err(e)
        }
    }
}

/// Whether `path` still names the file `file` is open on: same device and inode.
fn same_file(file: &File, path: &Path) -> bool {
    match (file.metadata(), fs::symlink_metadata(path)) {
        (Ok(opened), Ok(listed)) => opened.dev() == listed.dev() && opened.ino() == listed.ino(),
        _ => false,
    }
}

fn is_run_lock(name: &str) -> bool {
    name.starts_with("run-") && name.ends_with(".lock")
}

/// The `gate run` runs registered in `dir`: this build's `run-<pid>-<random>.lock`, and the
/// `slot-*.lock`, `other-*.lock` and `compiler-*.lock` of a run started before the upgrade (a pid
/// holding several of those counts once). Only files owned by `uid` count, and they are opened
/// read-only: enumerating must not create anything.
///
/// A listed file is locked for its whole life, so one that is not locked is stale: a `gate run`
/// killed by a signal runs no cleanup. Whoever finds it removes it -- under the lock just taken,
/// and only while the path still names that very file. A path naming another file was replaced
/// meanwhile and is not ours to remove.
///
/// What counts is the file that was opened, never the path: it is opened through no symlink, and
/// its owner and type are read from the open file itself.
fn holders(dir: &Path, uid: u32) -> io::Result<Vec<Holder>> {
    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            is_run_lock(name)
                || (name.ends_with(".lock")
                    && ["slot-", "other-", "compiler-"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix)))
        })
        .collect();
    names.sort_by_key(|name| (!is_run_lock(name), name.clone()));
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for name in names {
        let path = dir.join(&name);
        // A look, not a check: the file opened is checked below. It only keeps the gate from
        // opening -- and blocking on -- whatever is no regular file (the open of a FIFO waits for
        // its other end).
        let Ok(looked) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !looked.is_file() {
            continue;
        }
        // Through no symlink: in a directory that is not private, a planted link must not make
        // the gate lock some other file. And the owner is read from the file just opened, not
        // from the path before: the path could have named something else by then.
        let Ok(mut file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        else {
            continue;
        };
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        if !metadata.is_file() || metadata.uid() != uid {
            continue;
        }
        match file.try_lock() {
            Ok(()) => {
                if is_run_lock(&name) && same_file(&file, &path) {
                    let _ = fs::remove_file(&path);
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let mut data = String::new();
                let holder = file
                    .read_to_string(&mut data)
                    .ok()
                    .and_then(|_| serde_json::from_str(&data).ok())
                    .unwrap_or(Holder {
                        pid: 0,
                        kind: "unknown".into(),
                        command: Vec::new(),
                        started_at: 0,
                        cwd: None,
                        target: None,
                        hold_load: None,
                    });
                if seen.insert(holder.pid) {
                    found.push(holder);
                }
            }
            Err(_) => continue,
        }
    }
    Ok(found)
}

struct ProcEntry {
    uid: u32,
    pid: u32,
    name: String,
    cmdline: Vec<String>,
    cwd: String,
    ppid: Option<u32>,
    environ_target: Option<String>,
    environ_readable: bool,
}

fn processes(root: &Path, own_uid: u32, read_environ: bool) -> io::Result<Vec<ProcEntry>> {
    #[cfg(target_os = "macos")]
    if crate::host_macos::native(root) {
        return Ok(native_processes(own_uid, read_environ));
    }
    let mut found = Vec::new();
    for item in fs::read_dir(root)? {
        let item = item?;
        let Some(pid) = item
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = item.path();
        let Ok(uid) = fs::metadata(&dir).map(|m| m.uid()) else {
            continue;
        };
        let Ok(name) = fs::read_to_string(dir.join("comm")) else {
            continue;
        };
        let cmd = fs::read(dir.join("cmdline")).unwrap_or_default();
        let cmdline: Vec<String> = cmd
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let cwd = fs::read_link(dir.join("cwd"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".into());
        let ppid = fs::read_to_string(dir.join("stat")).ok().and_then(|s| {
            s.rsplit_once(") ")
                .and_then(|(_, tail)| tail.split_whitespace().nth(1))
                .and_then(|s| s.parse().ok())
        });
        let environ = if read_environ
            && uid == own_uid
            && cmdline.first().is_some_and(|s| basename(s) == "cargo")
        {
            fs::read(dir.join("environ")).ok()
        } else {
            None
        };
        let environ_target = environ.as_ref().and_then(|bytes| {
            bytes.split(|b| *b == 0).find_map(|item| {
                item.strip_prefix(b"CARGO_TARGET_DIR=")
                    .map(|v| String::from_utf8_lossy(v).into_owned())
            })
        });
        found.push(ProcEntry {
            uid,
            pid,
            name: name.trim().into(),
            cmdline,
            cwd,
            ppid,
            environ_target,
            environ_readable: environ.is_some(),
        });
    }
    found.sort_by_key(|p| p.pid);
    Ok(found)
}

/// macOS: the same entries from libproc. Other users' argv, cwd and environment are not readable;
/// those fields stay empty, as an unreadable /proc entry leaves them on Linux.
#[cfg(target_os = "macos")]
fn native_processes(own_uid: u32, read_environ: bool) -> Vec<ProcEntry> {
    use crate::host_macos as mac;
    let mut found: Vec<ProcEntry> = mac::all_pids()
        .into_iter()
        .filter_map(|pid| {
            let info = mac::proc_info(pid)?;
            let (cmdline, env) = mac::args_env(pid).unwrap_or_default();
            let environ = (read_environ
                && info.uid == own_uid
                && !env.is_empty()
                && cmdline.first().is_some_and(|s| basename(s) == "cargo"))
            .then_some(env);
            let environ_target = environ.as_ref().and_then(|bytes| {
                bytes.split(|b| *b == 0).find_map(|item| {
                    item.strip_prefix(b"CARGO_TARGET_DIR=")
                        .map(|v| String::from_utf8_lossy(v).into_owned())
                })
            });
            Some(ProcEntry {
                uid: info.uid,
                pid,
                name: info.name,
                cmdline,
                cwd: mac::cwd(pid).unwrap_or_else(|| "?".into()),
                ppid: (info.ppid > 0).then_some(info.ppid),
                environ_target,
                environ_readable: environ.is_some(),
            })
        })
        .collect();
    found.sort_by_key(|p| p.pid);
    found
}

/// A Gradle client JVM: what `./gradlew` (`GradleWrapperMain`) or `gradle` (`GradleMain`) runs for
/// exactly as long as the build. Unlike the daemon and the workers it does not outlive the command,
/// so none of them left means every admitted Gradle command has finished.
fn is_gradle_client(p: &ProcEntry) -> bool {
    p.name == "java"
        && p.cmdline
            .iter()
            .any(|a| a.ends_with(".GradleWrapperMain") || a.ends_with(".GradleMain"))
}

/// Gradle clients of `uid` among `procs`; None where no process was read at all -- a listing that
/// failed (macOS's comes back empty rather than as an error), since a successful one always has
/// this process in it -- so that a failed reading never releases an admission early.
fn gradle_clients(procs: &[ProcEntry], uid: u32) -> Option<usize> {
    (!procs.is_empty()).then(|| {
        procs
            .iter()
            .filter(|p| p.uid == uid && is_gradle_client(p))
            .count()
    })
}

/// Gradle only counts while a test or compile worker JVM is running: its main class is an argument
/// ending in `.GradleWorkerMain`. The daemon is deliberately not counted -- it stays resident for
/// hours after a build (three by default) and is idle most of that time, so counting it refused
/// every build/test until it timed out. A gated Gradle build is covered by what its holder reserves instead.
/// The JVM requirement and the dotted suffix keep `rg …GradleWorkerMain` and `tail -f` on a log --
/// mentions, not compilers -- from blocking the gate. Workers outlive the build too (issue #1: an
/// idle one denied every compile for three hours), so a worker is only a candidate; `compiling`
/// counts it only if its CPU ticks grew across a short sample.
fn is_gradle(p: &ProcEntry) -> bool {
    p.name == "java" && p.cmdline.iter().any(|a| a.ends_with(".GradleWorkerMain"))
}

fn cpu_sample(root: &Path, pid: u32) -> Option<(u64, u64)> {
    #[cfg(target_os = "macos")]
    if crate::host_macos::native(root) {
        return crate::host_macos::cpu_sample(pid);
    }
    let stat = fs::read_to_string(root.join(pid.to_string()).join("stat")).ok()?;
    let (_, tail) = stat.rsplit_once(") ")?;
    let fields: Vec<_> = tail.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let starttime = fields.get(19)?.parse().ok()?;
    Some((utime.checked_add(stime)?, starttime))
}

fn compiling(processes: &[ProcEntry], uid: u32, root: &Path) -> Vec<Process> {
    let workers: Vec<_> = processes
        .iter()
        .filter(|p| p.uid == uid && is_gradle(p))
        .map(|p| (p.pid, cpu_sample(root, p.pid)))
        .collect();
    if !workers.is_empty() {
        // The sample has to fit inside cort hook-gate's timeout (200 ms by default), which allows
        // the command when it expires: a longer sleep would turn every deny reason into an allow
        // whenever a worker exists. The cap is hook-gate's own maximum timeout. At 100 Hz ticks,
        // 100 ms is ~10 ticks for one busy thread.
        let millis = env::var("CLAUDECAT_GRADLE_SAMPLE_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(100)
            .min(1000);
        std::thread::sleep(Duration::from_millis(millis));
    }
    processes
        .iter()
        .filter(|p| {
            p.uid == uid
                && (p.name == "rustc"
                    || workers.iter().any(|(pid, first)| {
                        *pid == p.pid
                            && first.zip(cpu_sample(root, *pid)).is_some_and(
                                |((ticks, start), (later_ticks, later_start))| {
                                    start == later_start && later_ticks > ticks
                                },
                            )
                    }))
        })
        .map(|p| Process {
            pid: p.pid,
            name: p.name.clone(),
            cwd: p.cwd.clone(),
        })
        .collect()
}

/// A node process runs the script when its argv[0] is node and a later argument is that file.
/// Not `comm`: node 24 renames its main thread, so every node process on the machine reads
/// `MainThread` there. Comparing file names, not substrings, keeps `vim app-server-broker.mjs`
/// from counting as a broker.
fn runs_script(p: &ProcEntry, script: &str) -> bool {
    let file_name = |a: &String| {
        Path::new(a)
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
    };
    let mut args = p.cmdline.iter();
    args.next()
        .and_then(file_name)
        .is_some_and(|argv0| argv0 == "node" || argv0 == "nodejs")
        && args.any(|a| file_name(a).as_deref() == Some(script))
}

/// A broker is orphaned once the codex-companion that started it is gone. Its new parent is not
/// always pid 1: on WSL a detached process is reparented to the session's `/init`, which has its
/// own pid, so the test is "the parent is not a companion", never "the parent is pid 1".
fn is_companion(processes: &[ProcEntry], pid: Option<u32>) -> bool {
    pid.and_then(|pid| processes.iter().find(|p| p.pid == pid))
        .is_some_and(|p| runs_script(p, "codex-companion.mjs"))
}

fn brokers(processes: &[ProcEntry]) -> Vec<Broker> {
    processes
        .iter()
        .filter(|p| runs_script(p, "app-server-broker.mjs") && !is_companion(processes, p.ppid))
        .map(|p| {
            let cwd_arg = p
                .cmdline
                .windows(2)
                .find(|w| w[0] == "--cwd")
                .map(|w| w[1].clone())
                .or_else(|| {
                    p.cmdline
                        .iter()
                        .find_map(|a| a.strip_prefix("--cwd=").map(str::to_owned))
                });
            let cwd_exists = cwd_arg.as_ref().is_some_and(|s| Path::new(s).exists());
            let children = processes
                .iter()
                .filter(|child| child.ppid == Some(p.pid))
                .map(|child| Process {
                    pid: child.pid,
                    name: child.name.clone(),
                    cwd: child.cwd.clone(),
                })
                .collect();
            Broker {
                pid: p.pid,
                cwd_arg,
                cwd_exists,
                children,
            }
        })
        .collect()
}

fn snapshot(cfg: &Config, check_compilers: bool) -> io::Result<Snapshot> {
    snapshot_with_processes(cfg, false, check_compilers).map(|(snap, _)| snap)
}

fn snapshot_with_processes(
    cfg: &Config,
    read_environ: bool,
    check_compilers: bool,
) -> io::Result<(Snapshot, Vec<ProcEntry>)> {
    ensure_gate_dir(&cfg.gate_dir)?;
    // Our own uid, not the gate directory's owner: the directory can be shared with a group and
    // must not decide whose compilers count. CLAUDECAT_PROC_ROOT is the fixtures' fake proc, so
    // read the real /proc/self; fall back to the directory owner only if it is unreadable.
    let uid = own_uid().or_else(|_| fs::metadata(&cfg.gate_dir).map(|m| m.uid()))?;
    let procs = processes(&cfg.proc_root, uid, read_environ)?;
    let reading = read_metrics(&cfg.proc_root).map_err(as_unreadable)?;
    let snap = Snapshot {
        load_1m: reading.load_1m,
        load_source: reading.load_source,
        loadavg_1m: reading.loadavg_1m,
        swap_used_mb: reading.swap_used_mb,
        mem_available_mb: reading.mem_available_mb,
        mem_pressure_some_avg10: mem_pressure(&cfg.proc_root),
        holders: holders(&cfg.gate_dir, uid)?,
        limits: cfg.limits.clone(),
        compiling: if check_compilers {
            compiling(&procs, uid, &cfg.proc_root)
        } else {
            Vec::new()
        },
        orphan_brokers: brokers(&procs),
        admissions: read_admissions(&cfg.gate_dir, unix_now(), cfg.reserve_warmup_secs)
            .unwrap_or_default(),
        gradle_clients: gradle_clients(&procs, uid),
        uid,
        gate_dir: cfg.gate_dir.clone(),
        exempt: exempt_holders(),
    };
    Ok((snap, procs))
}

/// The `gate run` holders we run under, each by its pid and the start time in its lock file: a
/// pid alone could, once that holder has ended, be another holder's, whose hold a child left
/// behind must still count. A gate's own process is never a holder at the time it decides.
fn exempt_holders() -> BTreeSet<(u32, u64)> {
    parse_exempt(&env::var(HOLDER_PIDS_ENV).unwrap_or_default())
}

/// `CLAUDECAT_HOLDER_PIDS`: `pid@started_at` entries joined by `:`. An entry in any other form --
/// the bare pid a build before this one wrote, say -- exempts nothing.
fn parse_exempt(value: &str) -> BTreeSet<(u32, u64)> {
    value
        .split(':')
        .filter_map(|entry| {
            let (pid, started_at) = entry.split_once('@')?;
            Some((pid.parse().ok()?, started_at.parse().ok()?))
        })
        .collect()
}

/// `CLAUDECAT_HOLDER_PIDS` for the child of a holder: the holders it runs under, and itself.
fn exempt_value(outer: &BTreeSet<(u32, u64)>, pid: u32, started_at: u64) -> String {
    outer
        .iter()
        .chain(std::iter::once(&(pid, started_at)))
        .map(|(pid, started_at)| format!("{pid}@{started_at}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn duplicate(wanted: &Identity, snap: &Snapshot, procs: &[ProcEntry], uid: u32) -> Option<String> {
    let mut canonical_dir = None;
    let holders = snap.holders.iter();
    let candidates = holders.filter_map(|holder| {
        let cwd = holder.cwd.as_ref()?;
        let id = identity(&holder.command, Path::new(cwd), holder.target.as_deref())?;
        Some((holder.pid, Some(holder.started_at), id))
    });
    let running = procs
        .iter()
        .filter(|p| p.uid == uid && p.cmdline.first().is_some_and(|s| basename(s) == "cargo"))
        .filter_map(|p| {
            if !p.environ_readable && option_value(&p.cmdline, "--target-dir").is_none() {
                return None;
            }
            let words = &p.cmdline;
            let id = identity(words, Path::new(&p.cwd), p.environ_target.as_deref())?;
            Some((p.pid, None, id))
        });
    for (pid, since, candidate) in candidates.chain(running) {
        if wanted.argv != candidate.argv {
            continue;
        }
        let same_dir = wanted.dir == candidate.dir || {
            let canonical = canonical_dir.get_or_insert_with(|| fs::canonicalize(&wanted.dir).ok());
            canonical.as_ref() == Some(&candidate.dir)
        };
        if !same_dir {
            continue;
        }
        // A target under the command's dir (the default, or a relative --target-dir or
        // CARGO_TARGET_DIR) follows the dir when only the canonical form matched.
        let target = match (
            &wanted.target,
            canonical_dir.as_ref().and_then(|p| p.as_ref()),
        ) {
            (Some(target), Some(canonical)) if wanted.dir != candidate.dir => Some(
                target
                    .strip_prefix(&wanted.dir)
                    .map(|rest| canonical.join(rest))
                    .unwrap_or_else(|_| target.clone()),
            ),
            _ => wanted.target.clone(),
        };
        if target != candidate.target {
            continue;
        }
        let since = since
            .map(|started| {
                format!(
                    " since={}s",
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs().saturating_sub(started))
                        .unwrap_or(0)
                )
            })
            .unwrap_or_default();
        return Some(format!("gate denied (duplicate) the same command is already running: pid={pid}{since} dir={} cmd=cargo {}. Its output is not visible to you; wait for it to finish, then run this once (the build will be warm). Do not poll with sleep in the foreground.", candidate.dir.display(), wanted.argv.join(" ")));
    }
    None
}

impl Snapshot {
    /// Re-read decision inputs under the admission lock, after the unlocked snapshot.
    fn refresh(&mut self, cfg: &Config) -> io::Result<()> {
        self.holders = holders(&self.gate_dir, self.uid)?;
        self.admissions = read_admissions(&self.gate_dir, unix_now(), cfg.reserve_warmup_secs)?;
        if self
            .admissions
            .iter()
            .any(|a| a.toolchains == [Toolchain::Gradle])
        {
            self.gradle_clients = processes(&cfg.proc_root, self.uid, false)
                .ok()
                .and_then(|procs| gradle_clients(&procs, self.uid));
        }
        Ok(())
    }
}

/// Why a command may not start: its message, the reasons in it, and the figures it was decided on.
struct Denial {
    /// The message, one line, for whoever asked.
    message: String,
    /// The reasons in the message, in its order.
    reasons: Vec<&'static str>,
    /// What the runs still warming up held back, and for how much longer.
    table: Reservation,
    /// The load the command asks for on the row that decided: none on the `other` row.
    need_load: f64,
}

impl Denial {
    /// The system figures of this denial, for the deny log.
    fn context(&self, s: &Snapshot) -> crate::gate_stats::DenyContext {
        crate::gate_stats::DenyContext::new(
            s.mem_available_mb,
            s.mem_pressure_some_avg10,
            s.load_1m,
        )
        // The figures of the message: the load reserved on the machine, and what this command
        // asked for on its row.
        .with_loads(self.table.load, self.need_load)
    }
}

/// Why a command of `kind`, estimated as `wanted`, may not start, on the reservations of this
/// moment, its own holds and those of the holders it runs under left out. A `timed` run is judged
/// on the timed load limit.
fn deny_reason(
    s: &Snapshot,
    cfg: &Config,
    kind: Kind,
    wanted: &Estimate,
    timed: bool,
) -> Option<Denial> {
    let table = reserved(s, cfg, unix_now()).exempting(&s.exempt);
    deny_on(s, cfg, kind, wanted, table, timed)
}

/// The same on reservations already summed up, so that figures reported beside the reasons come
/// from the very table the reasons were read off. The build row counts the measured load together
/// with the load reserved for runs still warming up, the load held by `--hold-load` holders and
/// the command's own. `other` keeps to the measured load and the holds -- a warm-up reservation
/// is not its to wait for -- and instead must find `reserve_other_mb` beyond the reserved memory.
/// A `timed` run's limit is `max_load * timed_load_factor`.
fn deny_on(
    s: &Snapshot,
    cfg: &Config,
    kind: Kind,
    wanted: &Estimate,
    table: Reservation,
    timed: bool,
) -> Option<Denial> {
    let other = kind == Kind::Other;
    let (need_mb, need_load, reserved_load) = if other {
        (cfg.reserve_other_mb, 0.0, 0.0)
    } else {
        (wanted.total_mb(cfg), wanted.load(cfg), table.load)
    };
    let limit = load_limit(cfg, timed);
    let held = table.held_load;
    let reasons = [
        (s.load_1m + reserved_load + held + need_load > limit, "load"),
        (
            s.mem_pressure_some_avg10
                .is_some_and(|psi| psi > cfg.max_mem_pressure)
                || s.mem_available_mb < cfg.min_available_mb,
            "memory",
        ),
        (
            need_mb > 0 && s.mem_available_mb.saturating_sub(table.mb()) < need_mb,
            "reserved",
        ),
    ];
    let failed: Vec<_> = reasons
        .iter()
        .filter(|(yes, _)| *yes)
        .map(|(_, why)| *why)
        .collect();
    if failed.is_empty() {
        return None;
    }
    let holders: Vec<_> = s
        .holders
        .iter()
        .map(|h| match h.pid {
            0 => "unknown".to_owned(),
            pid => format!(
                "pid={pid} kind={} cmd={} since={}",
                h.kind,
                h.command.join(" "),
                h.started_at
            ),
        })
        .collect();
    let compilers: Vec<_> = s
        .compiling
        .iter()
        .map(|p| format!("pid={} name={} cwd={}", p.pid, p.name, p.cwd))
        .collect();
    // In words, for a load denial: what adds up, against which limit, and -- where the holds
    // alone put it over -- that it is their holders' end to wait for, not a warm-up.
    let load_words = if failed.contains(&"load") {
        let mut sum = format!("{:.1}", s.load_1m);
        if reserved_load > 0.0 || held > 0.0 || need_load > 0.0 {
            sum.push_str(" measured");
        }
        if reserved_load > 0.0 {
            sum.push_str(&format!(" + {reserved_load:.1} warming up"));
        }
        for hold in &table.holds {
            sum.push_str(&format!(
                " + {:.1} held by gate run pid {} ({})",
                hold.load, hold.pid, hold.command
            ));
        }
        if need_load > 0.0 {
            sum.push_str(&format!(" + {need_load:.1} needed"));
        }
        let against = if timed {
            format!(
                "timed limit {limit:.2} ({} × {})",
                cfg.limits.timed_load_factor, cfg.max_load
            )
        } else {
            format!("limit {limit:.2}")
        };
        let wait = if held > 0.0 && s.load_1m + reserved_load + need_load <= limit {
            format!(", wait until {}", table.holders_end())
        } else {
            String::new()
        };
        format!("load: {sum} > {against}{wait}; ")
    } else {
        String::new()
    };
    let message = format!(
        "gate denied ({}) {load_words}load={:.2}/{:.2} reserved_load={:.2} need_load={:.2} held_load={:.2} {} holders=[{}] compiling=[{}]",
        failed.join(","),
        s.load_1m,
        limit,
        table.load,
        need_load,
        held,
        memory_figures(s, cfg, &table),
        holders.join("; "),
        compilers.join("; ")
    );
    Some(Denial {
        message,
        reasons: failed,
        table,
        need_load,
    })
}

fn two_decimals(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

/// Headroom is how much can still be added, so it stops at 0, at a positive zero: a value a hair
/// below zero rounds to a negative one, and `-0.00` reads as a negative figure. Written out
/// rather than as `max(0.0)`, which for a negative zero is not bound to give a positive one.
pub(crate) fn at_least_zero(n: f64) -> f64 {
    if n > 0.0 {
        n
    } else {
        0.0
    }
}

/// What the machine has left, in figures every machine reports the same way so that a coordinator
/// can compare them. All of it is read off one snapshot and one sum of the reservations, so the
/// figures agree with each other and with what the gate would decide.
#[derive(Serialize)]
struct Capacity {
    cpus: Option<usize>,
    mem_total_mb: Option<u64>,
    max_load: f64,
    load_1m: f64,
    /// Estimated load of the runs still warming up, decayed to now.
    reserved_load: f64,
    /// Load held by `gate run --hold-load` holders for as long as they live.
    held_load: f64,
    /// `max(0, max_load - load_1m - reserved_load - held_load)`: what can still be added, so never negative
    /// (the owner: it cannot be). How far over the limit a machine is shows in `load_1m` and
    /// `blocked`.
    load_headroom: f64,
    /// macOS only, as at the top of the document: which of two numbers `load_1m` is there
    /// (`cpu_busy_ewma60` or `loadavg_saturated`), and the load average beside it. A coordinator
    /// comparing machines reads it to know which kind of figure it is comparing.
    #[serde(skip_serializing_if = "Option::is_none")]
    load_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loadavg_1m: Option<f64>,
    mem_available_mb: u64,
    /// All the memory reserved, the `other` row's included.
    reserved_mb: u64,
    /// `mem_available_mb - reserved_mb`, never below 0.
    mem_headroom_mb: u64,
    /// PSI `some avg10`; None where the kernel has no PSI.
    mem_pressure: Option<f64>,
    /// Why a build or test run that needs nothing of its own would be denied right now. Empty when
    /// it would start: a coordinator that sees headroom here need not be told otherwise.
    blocked: Vec<&'static str>,
    /// Runs still warming up, holders and admissions alike.
    warming: usize,
    /// The warm-up window in effect on this machine: `CLAUDECAT_RESERVE_WARMUP_SECS` where it is a
    /// positive number, 60 otherwise. It is how long `reserved_load` and `reserved_mb` are to be
    /// believed: a reader holding this document is to keep subtracting them until this many seconds
    /// have passed, and no longer.
    warmup_secs: u64,
}

fn capacity(s: &Snapshot, cfg: &Config, table: Reservation) -> Capacity {
    let (reserved_mb, reserved_load, warming) = (table.mb(), table.load, table.warming);
    // The gate's own reasons, for a run that asks for nothing: with nothing needed, memory already
    // reserved denies nobody, so only load and memory pressure can be in it.
    let held_load = table.held_load;
    let blocked = deny_on(s, cfg, Kind::Build, &Estimate::default(), table, false)
        .map_or_else(Vec::new, |denial| denial.reasons);
    Capacity {
        cpus: cfg.limits.cpus,
        mem_total_mb: cfg.limits.mem_total_mb,
        max_load: cfg.max_load,
        load_1m: s.load_1m,
        reserved_load: two_decimals(reserved_load),
        held_load: two_decimals(held_load),
        load_headroom: at_least_zero(two_decimals(
            cfg.max_load - s.load_1m - reserved_load - held_load,
        )),
        load_source: s.load_source,
        loadavg_1m: s.loadavg_1m,
        mem_available_mb: s.mem_available_mb,
        reserved_mb,
        mem_headroom_mb: s.mem_available_mb.saturating_sub(reserved_mb),
        mem_pressure: s.mem_pressure_some_avg10,
        blocked,
        warming,
        warmup_secs: cfg.reserve_warmup_secs,
    }
}

/// The `status --json` document, which `fleet push` uploads as well: the snapshot, and the
/// capacity read from it.
#[derive(Serialize)]
struct StatusDocument {
    #[serde(flatten)]
    snapshot: Snapshot,
    capacity: Capacity,
}

fn warning(error: &io::Error) {
    let _ = writeln!(io::stderr(), "gate warning: {error}; allowing work");
}

#[derive(Clone, Serialize, Deserialize)]
struct GateLogRow {
    ts: u64,
    session: Option<String>,
    id: Option<String>,
    sub: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed: Option<bool>,
    #[serde(flatten)]
    ctx: crate::gate_stats::DenyContext,
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn short_hash(bytes: impl AsRef<[u8]>) -> String {
    let digest = Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn gate_log_path() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("CLAUDECAT_GATE_LOG") {
        return Ok(PathBuf::from(path));
    }
    if let Some(root) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(root).join("claudecat/gate-denies.jsonl"));
    }
    env::var_os("HOME")
        .map(|root| PathBuf::from(root).join(".local/state/claudecat/gate-denies.jsonl"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no gate log directory"))
}

fn read_log(path: &Path) -> io::Result<Vec<GateLogRow>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<GateLogRow>(line).ok())
        .collect())
}

/// Most bytes of recent rows compaction keeps; see `compact_kept_lines`.
const COMPACT_KEEP_BYTES: usize = 128 * 1024;
/// How much `compact_kept_lines` reads at a time, backwards from the end of the log.
const COMPACT_CHUNK_BYTES: u64 = 64 * 1024;

/// The lines compaction keeps, newest first: a recent (last 7 days, not future) JSON row, taken
/// from the end of `reader` until the kept bytes would pass `COMPACT_KEEP_BYTES`. Lines that are
/// not JSON rows with a `ts`, or whose `ts` is older or in the future, are skipped and the scan
/// goes on past them; the first kept-eligible line that would pass the limit stops it. That is
/// exactly the selection the old whole-file `split_inclusive(...).rev()` loop made, line for
/// line. The reader is read backwards in `COMPACT_CHUNK_BYTES` chunks, so the bytes read are
/// bounded by what is kept, what is skipped, the line it stops at and about two chunks, whatever
/// the size of the log: the scan stops at the same line the old loop broke on, and no chunk before that line is
/// touched. A line's bytes are held whole while it is judged, as they were when the whole file
/// was in memory, multi-byte characters split across chunks included.
fn compact_kept_lines<R: io::Read + io::Seek>(
    reader: &mut R,
    now: u64,
) -> io::Result<Vec<Vec<u8>>> {
    let len = reader.seek(SeekFrom::End(0))?;
    let mut buf: VecDeque<u8> = VecDeque::new();
    let mut pos = len;
    let mut kept = Vec::new();
    let mut size = 0usize;
    let mut searched = 0;
    while pos > 0 || !buf.is_empty() {
        let Some(line) = take_tail_line(&mut buf, pos == 0, &mut searched) else {
            let chunk_len = pos.min(COMPACT_CHUNK_BYTES) as usize;
            let chunk_start = pos - chunk_len as u64;
            reader.seek(SeekFrom::Start(chunk_start))?;
            let mut chunk = vec![0u8; chunk_len];
            reader.read_exact(&mut chunk)?;
            pos = chunk_start;
            // Prepending a chunk is what a deque is for; a Vec would move the whole
            // buffered tail on every chunk.
            for byte in chunk.iter().rev() {
                buf.push_front(*byte);
            }
            continue;
        };
        let Ok(row) = serde_json::from_slice::<crate::gate_stats::LogTs>(&line) else {
            continue;
        };
        if row.ts < now.saturating_sub(7 * 86400) || row.ts > now {
            continue;
        }
        if size + line.len() > COMPACT_KEEP_BYTES {
            break;
        }
        size += line.len();
        kept.push(line);
    }
    Ok(kept)
}

/// Removes and returns the last line in `buf`, `split_inclusive(b'\n')` style: it keeps its
/// trailing newline when it has one, and a final line without one is returned as-is. The end of
/// the returned line is known (it is the end of `buf`, which always reaches the end of the
/// buffered region), but its start is only known once the newline before it is buffered, or at
/// the start of the file (`at_start`); `None` means more bytes must be read first. `searched` is
/// how many bytes at the end of `buf` earlier calls have looked through for that newline in vain:
/// only what was prepended since is looked at, so each byte of a line over many chunks is looked
/// at once.
fn take_tail_line(buf: &mut VecDeque<u8>, at_start: bool, searched: &mut usize) -> Option<Vec<u8>> {
    if buf.is_empty() {
        return None;
    }
    let end = buf.len();
    // The trailing newline, if any, ends this line; the newline that starts it is the last
    // one before it. Without a trailing newline this is the file's last line, whose start
    // is after the last newline in the buffer.
    let own_newline = usize::from(buf[end - 1] == b'\n');
    let search_end = end - own_newline.max(*searched);
    let newline = (0..search_end).rev().find(|&i| buf[i] == b'\n');
    let Some(start) = newline.map(|i| i + 1).or_else(|| at_start.then_some(0)) else {
        *searched = end;
        return None;
    };
    *searched = 0;
    let line = (start..end).map(|i| buf[i]).collect();
    for _ in start..end {
        let _ = buf.pop_back();
    }
    Some(line)
}

/// Compacts the gate log at `path` to its recent tail (see `compact_kept_lines`), by writing a
/// temp file beside it and renaming it over `path`.
///
/// The log is opened once, for the size check, the first line and the backward scan; the scan
/// begins at the end the file has then. Where the file changes underneath a compaction: rows
/// appended after the scan began are lost to the rename, as they were after the old read; a
/// path replaced since the open is read through the old handle and overwritten; a file that
/// shrinks during the scan is a read error where bytes still to be read are gone.
pub(crate) fn compact_log(path: &Path, now: u64) -> io::Result<()> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let old_first = {
        use std::io::BufRead;
        file.seek(SeekFrom::Start(0))?;
        let mut line = Vec::new();
        io::BufReader::new(&mut file).read_until(b'\n', &mut line)?;
        serde_json::from_slice::<crate::gate_stats::LogTs>(&line)
            .ok()
            .is_some_and(|row| row.ts < now.saturating_sub(7 * 86400))
    };
    if len <= 256 * 1024 && !old_first {
        return Ok(());
    }
    let kept = compact_kept_lines(&mut file, now)?;
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no log parent"))?;
    for serial in 0..8 {
        let temp = dir.join(format!(
            ".gate-denies-{}-{now}-{serial}.tmp",
            std::process::id()
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp);
        let Ok(mut file) = file else {
            if file
                .err()
                .is_some_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
            {
                continue;
            }
            return Err(io::Error::other("cannot create gate log temp file"));
        };
        let result = (|| -> io::Result<()> {
            for line in kept.iter().rev() {
                file.write_all(line)?;
            }
            file.flush()?;
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "gate log temp files exist",
    ))
}

pub(crate) fn append_log<T: Serialize>(path: &Path, row: &T) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no log parent"))?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir)?;
    let mut line = serde_json::to_vec(row)?;
    line.push(b'\n');
    if line.len() > 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gate log row too long",
        ));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&line)
}

fn active_denies(rows: &[GateLogRow], now: u64, session: &str, id: &str) -> Vec<u64> {
    let mut denies = Vec::new();
    for row in rows {
        if row.session.as_deref() != Some(session) || row.id.as_deref() != Some(id) {
            continue;
        }
        if row.allowed == Some(true) {
            denies.clear();
        } else if row.reason.is_some() && row.ts <= now && row.ts >= now.saturating_sub(1800) {
            denies.push(row.ts);
        }
    }
    denies
}

fn record_deny(
    now: u64,
    session: Option<&str>,
    id: Option<&str>,
    sub: &str,
    reason: &str,
    ctx: crate::gate_stats::DenyContext,
) -> Option<(usize, u64)> {
    let path = gate_log_path().ok()?;
    compact_log(&path, now).ok()?;
    let rows = read_log(&path).ok()?;
    let prior = session
        .zip(id)
        .map(|(session, id)| active_denies(&rows, now, session, id));
    append_log(
        &path,
        &GateLogRow {
            ts: now,
            session: session.map(str::to_owned),
            id: id.map(str::to_owned),
            sub: sub.to_owned(),
            reason: Some(reason.to_owned()),
            allowed: None,
            ctx,
        },
    )
    .ok()?;
    prior.map(|denies| (denies.len() + 1, denies.first().copied().unwrap_or(now)))
}

fn record_allow(now: u64, session: Option<&str>, id: Option<&str>, sub: &str) -> io::Result<()> {
    let (Some(session), Some(id)) = (session, id) else {
        return Ok(());
    };
    let path = gate_log_path()?;
    compact_log(&path, now)?;
    let rows = read_log(&path)?;
    if active_denies(&rows, now, session, id).is_empty() {
        return Ok(());
    }
    append_log(
        &path,
        &GateLogRow {
            ts: now,
            session: Some(session.to_owned()),
            id: Some(id.to_owned()),
            sub: sub.to_owned(),
            reason: None,
            allowed: Some(true),
            ctx: Default::default(),
        },
    )
}

pub fn log(json: bool, days: u32) -> i32 {
    let result = (|| -> io::Result<serde_json::Value> {
        let path = gate_log_path()?;
        let now = unix_now();
        compact_log(&path, now)?;
        let rows = read_log(&path)?;
        let mut reasons = BTreeMap::<String, u64>::new();
        let mut subs = BTreeMap::<String, u64>::new();
        let mut runs = BTreeMap::<(String, String), (u64, u64)>::new();
        let mut distribution = [0_u64; 3];
        let mut durations = Vec::<u64>::new();
        for row in rows
            .into_iter()
            .filter(|row| row.ts >= now.saturating_sub(u64::from(days) * 86400) && row.ts <= now)
        {
            let key = row.session.zip(row.id);
            if row.allowed == Some(true) {
                if let Some((count, first)) = key.and_then(|key| runs.remove(&key)) {
                    distribution[(count.saturating_sub(1).min(2)) as usize] += 1;
                    durations.push(row.ts.saturating_sub(first));
                }
            } else if let Some(reason) = row.reason {
                *subs.entry(row.sub).or_default() += 1;
                for reason in reason.split(',').filter(|s| !s.is_empty()) {
                    *reasons.entry(reason.to_owned()).or_default() += 1;
                }
                if let Some(key) = key {
                    let run = runs.entry(key).or_insert((0, row.ts));
                    run.0 += 1;
                }
            }
        }
        for (count, _) in runs.values() {
            distribution[(count.saturating_sub(1).min(2)) as usize] += 1;
        }
        durations.sort_unstable();
        let percentile = |p: usize| -> Option<u64> {
            durations
                .get(((durations.len() * p).div_ceil(100)).saturating_sub(1))
                .copied()
        };
        Ok(
            serde_json::json!({"reasons": reasons, "subs": subs, "retries": {"1":distribution[0],"2":distribution[1],"3+":distribution[2]}, "seconds_to_allow": {"p50":percentile(50),"p95":percentile(95)}}),
        )
    })();
    match result {
        Ok(value) => {
            if json {
                println!("{value}");
            } else {
                println!("Deny reasons:");
                if let Some(map) = value["reasons"].as_object() {
                    for (key, count) in map {
                        println!("  {key}: {count}");
                    }
                }
                println!("Deny subcommands:");
                if let Some(map) = value["subs"].as_object() {
                    for (key, count) in map {
                        println!("  {key}: {count}");
                    }
                }
                println!(
                    "Retry runs: 1={} 2={} 3+={}",
                    value["retries"]["1"], value["retries"]["2"], value["retries"]["3+"]
                );
                println!(
                    "Seconds from first deny to allow: p50={} p95={}",
                    value["seconds_to_allow"]["p50"], value["seconds_to_allow"]["p95"]
                );
            }
            0
        }
        Err(e) => {
            eprintln!("gate log: {e}");
            1
        }
    }
}

fn write_holder(file: &mut File, holder: &Holder) -> io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    serde_json::to_writer(
        &mut *file,
        &serde_json::json!({
            "pid": holder.pid,
            "kind": holder.kind,
            "command": holder.command,
            "started_at": holder.started_at,
            "cwd": holder.cwd,
            "target": holder.target,
            "hold_load": holder.hold_load,
        }),
    )?;
    file.write_all(b"\n")?;
    file.flush()
}

pub fn check(kind: Kind) -> i32 {
    crate::fleet_cmd::maybe_push_background();
    match config().and_then(|cfg| snapshot(&cfg, kind.checks_compilers()).map(|s| (cfg, s))) {
        Ok((cfg, s)) => {
            match deny_reason(&s, &cfg, kind, &Estimate::default(), is_timed(kind, &[])) {
                Some(denial) => {
                    let _ = writeln!(io::stderr(), "{}", denial.message);
                    say_what_next(kind, true);
                    record_path_deny("check", kind, &denial.reasons.join(","), denial.context(&s));
                    75
                }
                None => 0,
            }
        }
        Err(e) if unreadable(&e) => {
            let _ = writeln!(io::stderr(), "{}", unreadable_reason(&e));
            record_path_deny("check", kind, "resources", Default::default());
            75
        }
        Err(e) => {
            warning(&e);
            0
        }
    }
}

/// After a denial: how to queue here (`queue`), and which other machines have room.
fn say_what_next(kind: Kind, queue: bool) {
    if queue {
        let _ = writeln!(
            io::stderr(),
            "gate: to queue it here, run it in the background as `claudecat gate run --kind {} --wait 10m -- <command>`; do not poll `gate check`",
            kind.as_str()
        );
    }
    if let Some(line) = crate::fleet_elsewhere::line(kind.checks_compilers()) {
        let _ = writeln!(io::stderr(), "{line}");
    }
}

pub fn hook() -> i32 {
    let mut payload = String::new();
    if io::stdin().read_to_string(&mut payload).is_err() {
        return 0;
    }
    let Some((command, cwd, session_id)) = serde_json::from_str::<serde_json::Value>(&payload)
        .ok()
        .and_then(|v| {
            let command = v.pointer("/tool_input/command")?.as_str()?.to_owned();
            let cwd = v
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .or_else(|| env::current_dir().ok())?;
            let session_id = v
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            Some((command, cwd, session_id))
        })
    else {
        return 0;
    };
    let (classification, identity) = classify_with_cwd(&command, &cwd);
    let Classification::Heavy(kind) = classification else {
        return 0;
    };
    let (cfg, mut snap, procs) = match config().and_then(|cfg| {
        snapshot_with_processes(&cfg, true, kind.checks_compilers())
            .map(|(snap, procs)| (cfg, snap, procs))
    }) {
        Ok(t) => t,
        Err(e) if unreadable(&e) => {
            let _ = writeln!(
                io::stdout(),
                "{}",
                unreadable_reason(&e).replace(['\n', '\r'], " ")
            );
            return 75;
        }
        Err(_) => return 0,
    };
    // After `config`: a Gradle test run that states no fork count takes the build's default,
    // which depends on this machine's memory and CPUs.
    let wanted = command_estimate(&command, &cfg);
    // Any segment that runs a timed runner (`cargo test && npx vitest run`) makes it timed.
    let timed = script_is_timed(kind, &command);
    let uid = own_uid().unwrap_or(u32::MAX);
    let duplicate_reason = identity
        .as_ref()
        .and_then(|id| duplicate(id, &snap, &procs, uid));
    let session = session_id.as_deref().map(short_hash);
    // The snapshot above was taken without any lock (the Gradle CPU sample sleeps). Only the
    // check-then-record step is serialized, under the lock `gate run` shares, so whatever is
    // registered or admitted meanwhile is read here and this hook's admission is read next.
    let record_admission = duplicate_reason.is_none() && !wanted.toolchains.is_empty();
    let guard = if record_admission {
        AdmissionGuard::acquire(&cfg.gate_dir, ADMISSION_LOCK_BUDGET)
            .and_then(|guard| snap.refresh(&cfg).ok().map(|()| guard))
    } else {
        None
    };
    // The load figures of a denial by resources, for its deny log row. A duplicate is not one:
    // the resources are fine, the same command is already running.
    let mut loads = None;
    let (decision, keys) = if let Some(reason) = duplicate_reason {
        (Some(reason), vec!["duplicate"])
    } else if let Some(denial) = deny_reason(&snap, &cfg, kind, &wanted, timed) {
        // A denial the reservations cause is over once they are, at most when the longest warm-up
        // left has passed; one the holds cause, when their holders end. Otherwise -- load or
        // memory pressure alone, or a need that MemAvailable alone cannot meet -- the wait is for
        // load and memory pressure.
        let table = &denial.table;
        let load = denial.reasons.contains(&"load");
        let base = snap.load_1m + wanted.load(&cfg);
        let limit = load_limit(&cfg, timed);
        let by_reservation = (denial.reasons.contains(&"reserved") && table.mb() > 0)
            || (load && table.load > 0.0 && base + table.held_load <= limit);
        let by_hold = load && table.held_load > 0.0 && base + table.load <= limit;
        let wait = if by_reservation {
            format!("the warm-up passes (at most {}s)", table.warmup_left)
        } else if by_hold {
            table.holders_end().to_owned()
        } else if load && table.held_load > 0.0 && base <= limit {
            format!(
                "the warm-up passes (at most {}s) and {}",
                table.warmup_left,
                table.holders_end()
            )
        } else {
            "load and memory pressure drop (figures above)".to_owned()
        };
        loads = Some((denial.table.load, denial.need_load));
        let message = format!("{} Denied, not queued: nothing will run this command later. Retry it after {wait}; do not poll with sleep in the foreground. To queue it instead, run it in the background as `claudecat gate run --kind {} --wait 10m -- <command>`.", denial.message, kind.as_str());
        (Some(message), denial.reasons)
    } else {
        (None, Vec::new())
    };
    if let (None, Some(guard)) = (&decision, &guard) {
        let _ = guard.admit(
            Admission {
                ts: unix_now(),
                session: session.clone(),
                toolchains: wanted.toolchains.clone(),
                gradle_forks: wanted.gradle_forks,
                starts_at_once: gradle_starts_at_once(&command),
            },
            unix_now(),
            cfg.reserve_warmup_secs,
        );
    }
    drop(guard);
    let id = identity
        .as_ref()
        .and_then(|id| serde_json::to_vec(&(&id.argv, &id.dir, &id.target)).ok())
        .map(|bytes| short_hash(&bytes));
    let sub = identity
        .as_ref()
        .map(|id| cargo_subcommand(&id.argv))
        .unwrap_or_else(|| "gradle".into());
    let now = unix_now();
    if let Some(reason) = decision {
        let mut ctx = crate::gate_stats::DenyContext::new(
            snap.mem_available_mb,
            snap.mem_pressure_some_avg10,
            snap.load_1m,
        );
        if let Some((reserved_load, need_load)) = loads {
            ctx = ctx.with_loads(reserved_load, need_load);
        }
        let retry = record_deny(
            now,
            session.as_deref(),
            id.as_deref(),
            &sub,
            &keys.join(","),
            ctx,
        );
        let reason = if let Some((count, first)) = retry.filter(|(count, _)| *count >= 2) {
            let suffix = if count >= 3 {
                " Stop retrying it: do other work or tell the user what is blocking it."
            } else {
                ""
            };
            format!("retry {count} of this command in this session; first denied {}s ago, still blocked. {reason}{suffix}", now.saturating_sub(first))
        } else {
            reason
        };
        // One line, always: holder commands and compiler cwds are arbitrary bytes and may hold newlines.
        let reason = reason.replace(['\n', '\r'], " ");
        let _ = writeln!(io::stdout(), "{reason}");
        75
    } else {
        if identity.is_some() && session.is_some() {
            let _ = record_allow(now, session.as_deref(), id.as_deref(), &sub);
        }
        0
    }
}

pub(crate) fn cort_path() -> Option<PathBuf> {
    cort_path_in(env::var_os("PATH"), env::var_os("HOME"))
}

/// The program claudecat's memory forwarding and its AFK read run as cort: `$CORT_BIN` where set
/// and not empty, else `cort_path`, else the bare name for the PATH to answer. `gate install` /
/// `uninstall` use `cort_path` alone, as they always have (they configure the cort that is
/// installed, and their tests rely on the PATH): not this.
pub fn cort_program() -> OsString {
    cort_program_in(
        env::var_os("CORT_BIN"),
        env::var_os("PATH"),
        env::var_os("HOME"),
    )
}

fn cort_program_in(
    cort_bin: Option<OsString>,
    path: Option<OsString>,
    home: Option<OsString>,
) -> OsString {
    if let Some(bin) = cort_bin.filter(|b| !b.is_empty()) {
        return bin;
    }
    cort_path_in(path, home).map_or_else(|| "cort".into(), PathBuf::into_os_string)
}

/// Where cort is found, given `PATH` and `HOME`: the first executable file named `cort` on
/// `PATH`, else the places cort installs itself, newest first -- `~/.cargo/bin/cort` (cort's
/// entry point now: a script that names its pack) and `~/.local/share/cortexyoung/cort` (an
/// older install; now a directory, so never taken). A unit run by systemd or launchd has no
/// `~/.cargo/bin` on its PATH, so without the first of them cort was "not found" there
/// (catred #8701: the boot ensure read the supervisor as unknown).
fn cort_path_in(path: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    if let Some(found) = find_executable_on_path("cort", path.as_deref()) {
        return Some(found);
    }
    let home = PathBuf::from(home?);
    find_under_home(
        &home,
        &[".cargo/bin/cort", ".local/share/cortexyoung/cort"],
        true,
    )
}

/// Whether `path` is a file any execute bit is set on.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && fs::metadata(path)
            .ok()
            .is_some_and(|m| m.permissions().mode() & 0o111 != 0)
}

/// The first executable file named `name` on `path` (a `PATH` value): a program a unit run by
/// systemd or launchd, or a command run over ssh, is looked for this way, where bare-name
/// execution would search only that same `PATH`. Shared by the cort lookup above and by the
/// `agy` probe of `fleet_tools`, whose `PATH` likewise has no `~/.local/bin` there.
pub(crate) fn find_executable_on_path(
    name: &str,
    path: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let path = path?;
    env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// The first of `rels` under `home` that is a file -- an executable one where
/// `executable_only`, any file otherwise (the `agy` probe: a file that is there but cannot be
/// run is a probe that failed, not a binary that is absent). `None` where `home` has none of
/// them, as where a named place is a directory.
pub(crate) fn find_under_home(
    home: &Path,
    rels: &[&str],
    executable_only: bool,
) -> Option<PathBuf> {
    rels.iter().map(|rel| home.join(rel)).find(|candidate| {
        if executable_only {
            is_executable(candidate)
        } else {
            candidate.is_file()
        }
    })
}

pub fn install(install: bool) -> i32 {
    let Some(cort) = cort_path() else {
        eprintln!(
            "gate: cort not found on PATH, in ~/.cargo/bin/cort or in ~/.local/share/cortexyoung/cort"
        );
        return 1;
    };
    let mut cmd = Command::new(cort);
    cmd.arg("hook-gate");
    if install {
        let exe = match env::current_exe() {
            Ok(path) => path,
            Err(e) => {
                eprintln!("gate install: {e}");
                return 1;
            }
        };
        cmd.args(["set", "--"]).arg(exe).args(["gate", "hook"]);
    } else {
        cmd.arg("clear");
    }
    match cmd.status() {
        Ok(status) => status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .unwrap_or(1),
        Err(e) => {
            eprintln!("gate: cannot run cort: {e}");
            1
        }
    }
}

/// How a `gate run` may start, as decided under `admission.lock`.
enum Start {
    /// Denied: the message for stderr, with its reasons and figures.
    Denied(Refusal),
    /// Registered: the lock file is held until this is dropped; and the `started_at` written in it.
    Registered(Registration, u64),
    /// Nothing could be written to the registry: warn and run without a registration.
    Unregistered(io::Error),
}

/// Why a `gate run` did not start, once the lock is released: what stderr and the deny log get.
struct Refusal {
    message: String,
    reasons: String,
    ctx: crate::gate_stats::DenyContext,
}

/// A `--wait` time: a whole number above 0 with its unit, `90s`, `10m` or `1h`.
pub fn parse_wait(text: &str) -> Result<Duration, String> {
    let bad = || format!("{text}: a whole number above 0 and its unit, as in 90s, 10m or 1h");
    let (number, unit) = match text.char_indices().last() {
        Some((at, 's')) => (&text[..at], 1),
        Some((at, 'm')) => (&text[..at], 60),
        Some((at, 'h')) => (&text[..at], 3600),
        _ => return Err(bad()),
    };
    if !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .ok_or_else(bad)
}

/// The machine's max_load, for checking `--hold-load` before anything else is read.
fn max_load_here() -> f64 {
    config().map_or_else(|_| limits(&proc_root()).max_load, |cfg| cfg.max_load)
}

/// Run `command` once the machine has room for it. Denied, it exits 75 at once, or with `wait`
/// asks again until it may start or that long has passed. A waiting run holds and reserves
/// nothing, so waiting runs have no order among them: whichever asks first when there is room
/// starts, and each start is decided and registered under the lock like any other.
pub fn run(kind: Kind, hold_load: Option<f64>, wait: Option<Duration>, command: &[String]) -> i32 {
    if let Some(n) = hold_load {
        let max = max_load_here();
        if !(n.is_finite() && n > 0.0 && n <= max) {
            let _ = writeln!(
                io::stderr(),
                "gate run: --hold-load must be a number of cores greater than 0 and at most max_load ({max}) on this machine; got {n}"
            );
            return 2;
        }
    }
    crate::fleet_cmd::maybe_push_background();
    let began = std::time::Instant::now();
    let mut denied_before = false;
    loop {
        let say_started = || {
            if denied_before {
                let _ = writeln!(
                    io::stderr(),
                    "gate wait: starting after {}s",
                    began.elapsed().as_secs()
                );
            }
        };
        let refusal = match attempt(kind, hold_load, command) {
            Start::Denied(refusal) => refusal,
            Start::Unregistered(e) => {
                warning(&e);
                say_started();
                return execute(command);
            }
            Start::Registered(registration, started_at) => {
                say_started();
                return run_registered(kind, registration, started_at, command);
            }
        };
        // One row for the whole wait: its later refusals are this one still standing.
        if !denied_before {
            record_path_deny("run", kind, &refusal.reasons, refusal.ctx);
        }
        let left = wait.map_or(Duration::ZERO, |w| w.saturating_sub(began.elapsed()));
        if left.is_zero() {
            let _ = writeln!(io::stderr(), "{}", refusal.message);
            if let Some(wait) = wait {
                let _ = writeln!(
                    io::stderr(),
                    "gate wait: gave up after {}s; the command did not run",
                    wait.as_secs()
                );
            }
            say_what_next(kind, wait.is_none());
            return 75;
        }
        if !denied_before {
            // Not the `gate denied` prefix: callers read that as the final answer.
            let _ = writeln!(
                io::stderr(),
                "gate wait: ({}) no room yet, waiting up to {}s",
                refusal.reasons,
                wait.map_or(0, |w| w.as_secs())
            );
        }
        denied_before = true;
        std::thread::sleep(left.min(WAIT_POLL));
    }
}

/// One go at starting `command`: read the machine, decide, and register under the lock.
fn attempt(kind: Kind, hold_load: Option<f64>, command: &[String]) -> Start {
    let (cfg, mut snap) =
        match config().and_then(|cfg| snapshot(&cfg, kind.checks_compilers()).map(|s| (cfg, s))) {
            Ok(pair) => pair,
            Err(e) if unreadable(&e) => {
                return Start::Denied(Refusal {
                    message: unreadable_reason(&e),
                    reasons: "resources".into(),
                    ctx: Default::default(),
                });
            }
            Err(e) => return Start::Unregistered(e),
        };
    let wanted = argv_estimate(command, &cfg);
    let timed = is_timed(kind, command);
    // A JS or Python test runner is no compiler: it is checked on the `other` row.
    let check_kind = if runs_no_compiler(command) {
        Kind::Other
    } else {
        kind
    };
    // The snapshot above was taken without any lock (the Gradle CPU sample sleeps). Check and
    // register in the one critical section the hook shares, so two runs starting together cannot
    // both find nothing reserved. Without the lock -- it stays busy, or the registry is unreadable
    // -- warn and run, as for any other gate failure.
    let guarded = AdmissionGuard::acquire(&cfg.gate_dir, RUN_LOCK_BUDGET)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{ADMISSION_LOCK} stayed locked for over {}ms",
                    RUN_LOCK_BUDGET.as_millis()
                ),
            )
        })
        .and_then(|guard| snap.refresh(&cfg).map(|()| guard));
    let guard = match guarded {
        Ok(guard) => guard,
        Err(e) => return Start::Unregistered(e),
    };
    // Decide and register under the lock, and under it only: it is released before anything is
    // done with the outcome. A child started under it -- on the way out after a failed
    // registration, say -- would hold it for its whole runtime, and every other run and hook
    // would wait out its budget until then.
    guard.under(|| {
        if let Some(denial) = deny_reason(&snap, &cfg, check_kind, &wanted, timed) {
            return Start::Denied(Refusal {
                reasons: denial.reasons.join(","),
                ctx: denial.context(&snap),
                message: denial.message,
            });
        }
        let holder = Holder {
            pid: std::process::id(),
            kind: kind.as_str().into(),
            command: command.to_vec(),
            started_at: unix_now(),
            cwd: env::current_dir()
                .ok()
                .and_then(|p| fs::canonicalize(p).ok())
                .map(|p| p.to_string_lossy().into_owned()),
            target: env::var("CARGO_TARGET_DIR").ok(),
            hold_load,
        };
        match register(&cfg, &holder) {
            Ok(registration) => Start::Registered(registration, holder.started_at),
            Err(e) => Start::Unregistered(e),
        }
    })
}

/// Run a registered `command` and take its registration away when it ends.
fn run_registered(
    kind: Kind,
    registration: Registration,
    started_at: u64,
    command: &[String],
) -> i32 {
    // The child and every gate under it leave this run's hold out of their decisions:
    // the hold is for this work, not against it. Set before the child starts, while this
    // process runs no other thread.
    // Named by pid and start time, as in the lock file: once this run has ended its pid
    // may be another holder's, and a child left behind must not exempt that one.
    let pids = exempt_value(&exempt_holders(), std::process::id(), started_at);
    env::set_var(HOLDER_PIDS_ENV, pids);
    let exit = crate::gate_stats::run_measured(kind.as_str(), command, &proc_root());
    drop(registration);
    exit
}

fn execute(command: &[String]) -> i32 {
    let status = Command::new("nice")
        .arg("-n")
        .arg("15")
        // Without this, a child whose name starts with `-` is parsed by nice as its own option
        // and never runs (`gate run -- --version` printed nice's version instead).
        .arg("--")
        .args(command)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    match status {
        Ok(s) => s
            .code()
            .or_else(|| s.signal().map(|sig| 128 + sig))
            .unwrap_or(1),
        Err(e) => {
            let _ = writeln!(io::stderr(), "gate run: {e}");
            1
        }
    }
}

/// The `status --json` document as a value, for the fleet snapshot.
pub fn status_value() -> io::Result<serde_json::Value> {
    document()
        .map(|(document, _)| document)
        .and_then(|document| serde_json::to_value(&document).map_err(io::Error::other))
}

/// The snapshot of this moment with the capacity read from it -- what `status` prints, as JSON or
/// as text, and what `fleet push` uploads -- and the sum of reservations both were taken from, so
/// that no figure of one report is a second older than another.
fn document() -> io::Result<(StatusDocument, Reservation)> {
    let cfg = config()?;
    let snap = snapshot(&cfg, true)?;
    let table = reserved(&snap, &cfg, unix_now());
    let capacity = capacity(&snap, &cfg, table.clone());
    Ok((
        StatusDocument {
            snapshot: snap,
            capacity,
        },
        table,
    ))
}

/// `CLAUDECAT_SLOTS` and `CLAUDECAT_OTHER_SLOTS` used to cap the runs. They do nothing now.
fn obsolete_slot_variables() -> Vec<&'static str> {
    ["CLAUDECAT_SLOTS", "CLAUDECAT_OTHER_SLOTS"]
        .into_iter()
        .filter(|key| env::var_os(key).is_some())
        .collect()
}

/// The gate directory is private to our uid. One that group or others can get into -- made before
/// it was 0700 -- is worth a notice, with its fix.
fn open_gate_dir(path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path).ok()?.permissions().mode() & 0o777;
    (mode & 0o077 != 0).then(|| {
        format!(
            "gate directory {} is open to other users (mode {mode:o}); run chmod 700 on it",
            path.display()
        )
    })
}

pub fn status(json: bool) -> i32 {
    crate::fleet_cmd::maybe_push_background();
    let (snap, capacity, table) = match document() {
        Ok((
            StatusDocument {
                snapshot: snap,
                capacity,
            },
            table,
        )) => (snap, capacity, table),
        Err(e) => {
            let _ = writeln!(io::stderr(), "status warning: {e}");
            return 0;
        }
    };
    let open_dir = open_gate_dir(&snap.gate_dir);
    if json {
        match serde_json::to_string_pretty(&StatusDocument {
            snapshot: snap,
            capacity,
        }) {
            Ok(s) => {
                let _ = writeln!(io::stdout(), "{s}");
            }
            Err(e) => {
                let _ = writeln!(io::stderr(), "status warning: {e}");
            }
        }
    } else {
        let _ = writeln!(
            io::stdout(),
            "load 1m: {:.2}; PSI memory some avg10: {}; MemAvailable: {} MB; swap used: {} MB",
            snap.load_1m,
            snap.mem_pressure_some_avg10
                .map_or_else(|| "n/a".into(), |psi| format!("{psi:.2}")),
            snap.mem_available_mb,
            snap.swap_used_mb
        );
        let l = &snap.limits;
        let _ = writeln!(
            io::stdout(),
            "limits: cpus={} MemTotal={}; max_load={:.2} [{}]; timed_max_load={:.2} [{} × max_load]",
            l.cpus.map_or_else(|| "?".into(), |c| c.to_string()),
            l.mem_total_mb
                .map_or_else(|| "?".into(), |m| format!("{m}MB")),
            l.max_load,
            l.max_load_basis,
            l.timed_max_load,
            l.timed_load_factor
        );
        let total = |figure: Option<String>| figure.unwrap_or_else(|| "?".to_owned());
        let load = load_shown(capacity.load_1m, capacity.load_source, capacity.loadavg_1m);
        let _ = writeln!(
            io::stdout(),
            "capacity: cpus={} mem_total={} max_load={:.2} load_1m={load} reserved_load={:.2} load_headroom={:.2}",
            total(capacity.cpus.map(|c| c.to_string())),
            total(capacity.mem_total_mb.map(|mb| format!("{mb}MB"))),
            capacity.max_load,
            capacity.reserved_load,
            capacity.load_headroom
        );
        if capacity.held_load > 0.0 {
            let _ = writeln!(
                io::stdout(),
                "capacity: held_load={:.2} (gate run --hold-load, until each holder ends)",
                capacity.held_load
            );
        }
        let _ = writeln!(
            io::stdout(),
            "capacity: mem_available={}MB reserved={}MB mem_headroom={}MB psi={} blocked={} warming={}",
            capacity.mem_available_mb,
            capacity.reserved_mb,
            capacity.mem_headroom_mb,
            capacity
                .mem_pressure
                .map_or_else(|| "n/a".into(), |psi| format!("{psi:.2}")),
            if capacity.blocked.is_empty() {
                "none".to_owned()
            } else {
                capacity.blocked.join(",")
            },
            capacity.warming
        );
        for h in &snap.holders {
            let _ = writeln!(
                io::stdout(),
                "holder: pid={} kind={} cmd={} since={}{}",
                h.pid,
                h.kind,
                h.command.join(" "),
                h.started_at,
                h.hold_load
                    .map_or_else(String::new, |n| format!(" hold_load={n:.2}"))
            );
        }
        let _ = writeln!(
            io::stdout(),
            "{} reserved_load={:.2}",
            reserved_figure(&table),
            table.load
        );
        for p in &snap.compiling {
            let _ = writeln!(
                io::stdout(),
                "compiler: pid={} name={} cwd={}",
                p.pid,
                p.name,
                p.cwd
            );
        }
        for b in &snap.orphan_brokers {
            let _ = writeln!(
                io::stdout(),
                "orphan broker: pid={} --cwd={} exists={}",
                b.pid,
                b.cwd_arg.as_deref().unwrap_or("?"),
                b.cwd_exists
            );
            for child in &b.children {
                let _ = writeln!(
                    io::stdout(),
                    "  child: pid={} name={} cwd={}",
                    child.pid,
                    child.name,
                    child.cwd
                );
            }
        }
    }
    // Notices go to stderr, so `--json` stays a document.
    if !json {
        let obsolete = obsolete_slot_variables();
        if !obsolete.is_empty() {
            let _ = writeln!(
                io::stderr(),
                "status warning: {} set, but the gate no longer counts slots: it judges load and memory",
                obsolete.join(" and ")
            );
        }
    }
    if let Some(notice) = open_dir {
        let _ = writeln!(io::stderr(), "status warning: {notice}");
    }
    0
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    /// Only lock files owned by our own uid are holders. Seeing that takes a foreign owner, which
    /// needs root, so this calls the enumeration with another uid instead of going through the CLI.
    #[test]
    fn only_lock_files_of_our_own_uid_are_holders() {
        let dir = tempfile::tempdir().unwrap();
        let own = own_uid().unwrap();
        let path = dir.path().join("run-7-0000000000000001.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.try_lock().unwrap();
        serde_json::to_writer(
            &file,
            &serde_json::json!({"pid":7,"kind":"build","command":["cargo","test"],"started_at":1}),
        )
        .unwrap();
        let foreign = own
            .checked_add(1)
            .filter(|uid| *uid != 0)
            .unwrap_or(own - 1);
        assert_eq!(holders(dir.path(), own).unwrap().len(), 1);
        assert!(holders(dir.path(), foreign).unwrap().is_empty());
        assert!(path.exists(), "a file of another uid is not ours to remove");
    }
}

#[cfg(test)]
mod cort_path_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn program(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn cort_is_found_in_cargo_bin_when_the_path_has_none_and_the_old_place_is_a_directory() {
        // as a systemd unit runs claudecat: no ~/.cargo/bin on PATH, and cort's new install
        // made ~/.local/share/cortexyoung a link to a directory (catred #8701)
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let empty = t.path().join("bin");
        fs::create_dir_all(&empty).unwrap();
        fs::create_dir_all(home.join(".local/share/cortexyoung/cort")).unwrap();
        program(&home.join(".cargo/bin/cort"));
        assert_eq!(
            cort_path_in(Some(empty.clone().into()), Some(home.clone().into())),
            Some(home.join(".cargo/bin/cort"))
        );
        // a cort on the PATH comes first
        program(&empty.join("cort"));
        assert_eq!(
            cort_path_in(Some(empty.clone().into()), Some(home.clone().into())),
            Some(empty.join("cort"))
        );
    }

    #[test]
    fn the_old_place_is_still_found_where_it_is_a_program_and_nothing_is_not_found() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        fs::create_dir_all(&home).unwrap();
        assert_eq!(cort_path_in(None, Some(home.clone().into())), None);
        assert_eq!(cort_path_in(None, None), None);
        program(&home.join(".local/share/cortexyoung/cort"));
        assert_eq!(
            cort_path_in(None, Some(home.clone().into())),
            Some(home.join(".local/share/cortexyoung/cort"))
        );
        // CORT_BIN wins; an empty one is unset; with nothing found, the bare name
        assert_eq!(
            cort_program_in(Some("/x/cort".into()), None, Some(home.clone().into())),
            OsString::from("/x/cort")
        );
        assert_eq!(
            cort_program_in(Some("".into()), None, Some(home.clone().into())),
            home.join(".local/share/cortexyoung/cort").into_os_string()
        );
        assert_eq!(cort_program_in(None, None, None), OsString::from("cort"));
        // a cort that is not executable is not taken
        let plain = home.join(".cargo/bin/cort");
        fs::create_dir_all(plain.parent().unwrap()).unwrap();
        fs::write(&plain, "").unwrap();
        assert_eq!(
            cort_path_in(None, Some(home.clone().into())),
            Some(home.join(".local/share/cortexyoung/cort"))
        );
    }

    #[test]
    fn a_program_under_home_may_be_a_mere_file_where_executability_is_not_required() {
        // the `agy` probe's fallback: a file that is there but cannot be run is found (and then
        // fails to run, which is a failed probe), where cort's places are taken only executable
        let t = tempfile::tempdir().unwrap();
        let plain = t.path().join(".local/bin/agy");
        fs::create_dir_all(plain.parent().unwrap()).unwrap();
        fs::write(&plain, "").unwrap();
        assert_eq!(find_under_home(t.path(), &[".local/bin/agy"], true), None);
        assert_eq!(
            find_under_home(t.path(), &[".local/bin/agy"], false),
            Some(plain.clone())
        );
        program(&plain);
        assert_eq!(
            find_under_home(t.path(), &[".local/bin/agy"], true),
            Some(plain)
        );
        // and on a PATH the executable named there comes first, as for cort
        let bin = t.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        program(&bin.join("agy"));
        assert_eq!(
            find_executable_on_path("agy", Some(bin.clone().into_os_string().as_os_str())),
            Some(bin.join("agy"))
        );
        assert_eq!(find_executable_on_path("agy", None), None);
        assert_eq!(find_under_home(t.path(), &[".local/bin/nope"], false), None);
    }
}

#[cfg(test)]
mod duplicate_tests {
    use super::*;

    #[test]
    fn foreign_uid_cargo_is_not_a_duplicate() {
        let id = Identity {
            argv: vec!["test".into()],
            dir: PathBuf::from("/tmp/g4-uid"),
            target: Some(PathBuf::from("/tmp/g4-uid/target")),
        };
        let snap = Snapshot {
            load_1m: 0.0,
            load_source: None,
            loadavg_1m: None,
            swap_used_mb: 0,
            mem_available_mb: 0,
            mem_pressure_some_avg10: None,
            holders: Vec::new(),
            limits: Limits {
                cpus: None,
                mem_total_mb: None,
                max_load: 0.0,
                max_load_basis: String::new(),
                timed_load_factor: 0.7,
                timed_max_load: 0.0,
            },
            compiling: Vec::new(),
            orphan_brokers: Vec::new(),
            admissions: Vec::new(),
            gradle_clients: None,
            uid: 5002,
            gate_dir: PathBuf::new(),
            exempt: BTreeSet::new(),
        };
        let process = ProcEntry {
            uid: 5001,
            pid: 123,
            name: "cargo".into(),
            cmdline: vec!["cargo".into(), "test".into()],
            cwd: "/tmp/g4-uid".into(),
            ppid: None,
            environ_target: None,
            environ_readable: true,
        };
        assert!(duplicate(&id, &snap, &[process], 5002).is_none());
    }
}

/// What the text's `capacity:` line prints for `load_1m`. On macOS the figure is not always a
/// load average, and the line says which of the two it is: the busy cores, with the load average
/// beside them; or the load average itself, where nine CPUs in ten are busy. Anywhere else, and
/// on every fake proc, the figure alone.
fn load_shown(load_1m: f64, load_source: Option<&'static str>, loadavg_1m: Option<f64>) -> String {
    use crate::gate_cpu_busy::{SATURATED_SHARE, SOURCE, SOURCE_SATURATED};
    match load_source {
        Some(SOURCE) => format!(
            "{load_1m:.2} (cpu busy, 1-min avg; loadavg {:.2})",
            loadavg_1m.unwrap_or(load_1m)
        ),
        Some(SOURCE_SATURATED) => format!(
            "{load_1m:.2} (loadavg; cpu ≥ {:.0}% busy, 1-min avg)",
            SATURATED_SHARE * 100.0
        ),
        _ => format!("{load_1m:.2}"),
    }
}

#[cfg(test)]
mod load_shown_tests {
    use super::load_shown;
    use crate::gate_cpu_busy::{SOURCE, SOURCE_SATURATED};

    /// On macOS the capacity line says which of the two the figure is: the busy cores, the load
    /// average beside them; or the load average itself, where the machine is saturated. The
    /// share it names is the rule's.
    #[test]
    fn the_line_says_which_of_the_two_the_figure_is_on_macos() {
        assert_eq!(
            load_shown(1.234, Some(SOURCE), Some(3.396)),
            "1.23 (cpu busy, 1-min avg; loadavg 3.40)"
        );
        assert_eq!(
            load_shown(9.5678, Some(SOURCE_SATURATED), Some(9.5678)),
            "9.57 (loadavg; cpu ≥ 90% busy, 1-min avg)"
        );
    }

    /// Anywhere else, and on every fixture, the figure alone.
    #[test]
    fn the_line_is_the_figure_alone_anywhere_else() {
        assert_eq!(load_shown(3.456, None, None), "3.46");
        assert_eq!(load_shown(12.0, None, None), "12.00");
    }
}

#[cfg(test)]
mod estimate_tests {
    use super::*;

    const GRADLE: Toolchain = Toolchain::Gradle;
    const CARGO: Toolchain = Toolchain::Cargo;

    /// The default estimates, on a machine with `cpus` CPUs and `mem_total_mb`.
    fn config(cpus: usize, mem_total_mb: u64) -> Config {
        let limits = Limits {
            cpus: Some(cpus),
            mem_total_mb: Some(mem_total_mb),
            max_load: 6.0,
            max_load_basis: String::new(),
            timed_load_factor: 0.7,
            timed_max_load: 4.2,
        };
        Config {
            proc_root: PathBuf::new(),
            gate_dir: PathBuf::new(),
            max_load: 6.0,
            max_mem_pressure: 10.0,
            min_available_mb: 1536,
            limits,
            reserve_gradle_mb: 3072,
            reserve_cargo_mb: 1536,
            reserve_warmup_secs: 60,
            gradle_client_grace_secs: GRADLE_CLIENT_GRACE_SECS,
            reserve_cargo_load: 2.0,
            reserve_gradle_load: 1.0,
            reserve_other_mb: 1024,
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            load_1m: 0.0,
            load_source: None,
            loadavg_1m: None,
            swap_used_mb: 0,
            mem_available_mb: 0,
            mem_pressure_some_avg10: None,
            holders: Vec::new(),
            limits: config(16, 32_000).limits,
            compiling: Vec::new(),
            orphan_brokers: Vec::new(),
            admissions: Vec::new(),
            gradle_clients: None,
            uid: 0,
            gate_dir: PathBuf::new(),
            exempt: BTreeSet::new(),
        }
    }

    fn holder(pid: u32, command: &[&str], started_at: u64) -> Holder {
        Holder {
            pid,
            kind: "build".into(),
            command: command.iter().map(|w| w.to_string()).collect(),
            started_at,
            cwd: None,
            target: None,
            hold_load: None,
        }
    }

    fn words(argv: &[&str]) -> Vec<String> {
        argv.iter().map(|w| w.to_string()).collect()
    }

    fn row(session: Option<&str>, toolchains: &[Toolchain], gradle_forks: u64) -> Admission {
        Admission {
            ts: 1000,
            session: session.map(str::to_owned),
            toolchains: toolchains.to_vec(),
            gradle_forks,
            starts_at_once: false,
        }
    }

    /// The reservation table of `rows` alone, after a round trip through a fresh admission file.
    fn reserved_rows(rows: &[Admission]) -> BTreeMap<Toolchain, u64> {
        let dir = tempfile::tempdir().unwrap();
        let mut text = Vec::new();
        for row in rows {
            serde_json::to_writer(&mut text, row).unwrap();
            text.push(b'\n');
        }
        fs::write(dir.path().join(ADMISSION_FILE), text).unwrap();
        let mut snap = snapshot();
        snap.admissions = read_admissions(dir.path(), 1000, 60).unwrap();
        assert_eq!(snap.admissions.len(), rows.len(), "every row stays fresh");
        reserved(&snap, &config(16, 32_000), 1000).memory
    }

    #[test]
    fn gradle_test_forks_follow_the_command() {
        // 16 CPUs and 32 GB: the build's default is 2 forks.
        let cfg = config(16, 32_000);
        let forks = |command: &str| command_estimate(command, &cfg).gradle_forks;
        assert_eq!(forks("./gradlew test -PtestForks=3"), 3);
        assert_eq!(forks("gradlew :backend:test -P testForks=4"), 4);
        // Invalid values are no statement: the build's default applies.
        assert_eq!(forks("./gradlew test -PtestForks=0"), 2);
        assert_eq!(forks("./gradlew test -PtestForks=x"), 2);
        assert_eq!(forks("./gradlew test -P testForks="), 2);
        assert_eq!(forks("./gradlew test -P"), 2);
        assert_eq!(forks("./gradlew :backend:test"), 2);
        assert_eq!(forks("./gradlew test -PtestForks=3 -P testForks=x"), 2);
        // Flags change nothing, and wrappers are skipped on the way to the arguments.
        assert_eq!(
            forks("./gradlew test --rerun-tasks --no-daemon -PtestForks=3"),
            3
        );
        assert_eq!(
            forks("timeout -s TERM 30s env A=b ./gradlew test -PtestForks=3"),
            3
        );
        assert_eq!(
            forks("/opt/gradle/bin/gradle :backend:test -PtestForks=3"),
            3
        );
        // No test task is no test run, whatever the command says about forks.
        assert_eq!(forks("./gradlew build"), 1);
        assert_eq!(forks("./gradlew build -PtestForks=3"), 1);
        assert_eq!(
            forks("./gradlew testClasses :backend:assemble -PtestForks=3"),
            1
        );
        // Only the arguments after the command name are tasks.
        assert_eq!(forks("X=:test ./gradlew build"), 1);
        assert_eq!(forks("env test=./gradlew ./gradlew build"), 1);
    }

    #[test]
    fn default_gradle_test_forks_follow_the_machine() {
        let forks = |cpus, mem_total_mb| default_test_forks(&config(cpus, mem_total_mb));
        assert_eq!(forks(16, 32_000), 2);
        assert_eq!(forks(4, 8192), 2);
        assert_eq!(forks(2, 32_000), 1);
        assert_eq!(forks(3, 32_000), 1);
        assert_eq!(forks(16, 6000), 1);
        assert_eq!(forks(16, 8191), 1);
        let mut cfg = config(16, 32_000);
        cfg.limits.cpus = None;
        assert_eq!(default_test_forks(&cfg), 1);
        cfg = config(16, 32_000);
        cfg.limits.mem_total_mb = None;
        assert_eq!(default_test_forks(&cfg), 1);
    }

    #[test]
    fn only_gradle_test_runs_are_scaled() {
        // 16 CPUs and 32 GB: a test run without a statement takes 2 forks.
        let cfg = config(16, 32_000);
        let total = |command: &str| command_estimate(command, &cfg).total_mb(&cfg);
        assert_eq!(total("./gradlew test"), 2 * 3072);
        assert_eq!(total("./gradlew test -PtestForks=3"), 3 * 3072);
        assert_eq!(total("./gradlew build"), 3072);
        // An option's value is no task: `-x test` excludes the tests, `--tests test` filters them
        // in a run that names no test task, `-p test` is a directory.
        assert_eq!(total("./gradlew build -x test"), 3072);
        assert_eq!(total("./gradlew build --exclude-task test"), 3072);
        assert_eq!(total("./gradlew -p test build"), 3072);
        assert_eq!(total("./gradlew build -x test test"), 2 * 3072);
        assert_eq!(total("./gradlew -x :lint:check :backend:test"), 2 * 3072);
        // Cargo keeps its own estimate, whatever its arguments say.
        assert_eq!(command_estimate("cargo test", &cfg).toolchains, vec![CARGO]);
        assert_eq!(total("cargo test"), 1536);
        assert_eq!(total("cargo test -PtestForks=8"), 1536);
        assert_eq!(
            total("cargo build && ./gradlew test -PtestForks=2"),
            1536 + 2 * 3072
        );
        // The segments of one command run one after another: the largest sets the peak, and a
        // toolchain is counted once.
        assert_eq!(
            total("./gradlew test -PtestForks=5 && ./gradlew test -PtestForks=2"),
            5 * 3072
        );
        assert_eq!(total("./gradlew test && ./gradlew build"), 2 * 3072);
        let both = command_estimate("./gradlew test -PtestForks=2 && cargo build", &cfg);
        assert_eq!(both.toolchains, vec![CARGO, GRADLE], "sorted");
        assert_eq!(both.total_mb(&cfg), 2 * 3072 + 1536);
        // Nothing recognised: nothing to reserve.
        assert_eq!(command_estimate("echo hi", &cfg), Estimate::default());
        assert_eq!(
            command_estimate("echo \"unterminated", &cfg),
            Estimate::default()
        );
        // Saturation, not wrapping.
        let mut huge = config(16, 32_000);
        huge.reserve_gradle_mb = u64::MAX;
        assert_eq!(
            command_estimate("./gradlew test -PtestForks=2", &huge).total_mb(&huge),
            u64::MAX
        );
    }

    #[test]
    fn argv_estimates_look_through_sh_c() {
        let cfg = config(2, 6000);
        let total = |argv: &[&str]| argv_estimate(&words(argv), &cfg).total_mb(&cfg);
        assert_eq!(total(&["./gradlew", "test", "-PtestForks=3"]), 3 * 3072);
        assert_eq!(
            total(&["sh", "-c", "./gradlew test -PtestForks=3"]),
            3 * 3072
        );
        assert_eq!(
            total(&["bash", "-l", "-c", "cd x && ./gradlew test -PtestForks=3"]),
            3 * 3072
        );
        // 2 CPUs: the build's default is one fork.
        assert_eq!(total(&["sh", "-c", "./gradlew test"]), 3072);
        assert_eq!(total(&["cargo", "test"]), 1536);
        assert_eq!(
            argv_estimate(&words(&["make", "all"]), &cfg),
            Estimate::default()
        );
        assert_eq!(
            argv_estimate(&words(&["sh", "-c", "echo hi"]), &cfg),
            Estimate::default()
        );
    }

    #[test]
    fn gradle_runs_start_at_once_only_when_the_text_shows_it() {
        let at_once = gradle_starts_at_once;
        // The single Gradle run starts the moment the hook allows the whole command...
        for command in [
            "./gradlew test",
            "cd app && ./gradlew test 2>&1 | tail -40",
            "JAVA_HOME=/x ./gradlew build",
            "timeout 600 ./gradlew test",
            "export A=b; ./gradlew check",
            "./gradlew test | tee gradle.log",
            "./gradlew test; [ -f build.log ] && cat build.log",
            "./gradlew test > build.log 2>&1; echo \"exit $?\"",
            "./gradlew test \\\n  --info",
        ] {
            assert!(at_once(command), "{command}");
        }
        // ...and anything that may reach its Gradle run later -- or leave it unclear -- is held.
        for command in [
            "sleep 30 && ./gradlew test",
            "git pull && ./gradlew test",
            "./gradlew build && ./gradlew test",
            "cd $(sleep 30; pwd) && ./gradlew test",
            "cd `pwd` && ./gradlew test",
            "for i in 1 2; do ./gradlew test; sleep 30; done",
            "source x.sh && ./gradlew test",
            "./gradlew build; for m in a b; do ./gradlew $m:test; done",
            "./gradlew build && (gradle test)",
            "./gradlew build && ./gradlew.sh test",
            "./gradlew build && ./gradl* test",
            "./gradlew build && ./[g]radlew test",
            "g=./gradlew; ./gradlew build; sleep 30; \"$g\" test",
            "./gradlew build; for m in a b; do $g $m:test; done",
            "cd $(sleep 30) && ./gradlew test",
            "cd $\\\n(sleep 30) && ./gradlew test",
            "./gradlew build && bash -c 'cd app && ./gradlew test'",
            "./gradlew test \"unterminated",
            "cargo test",
        ] {
            assert!(!at_once(command), "{command}");
        }
    }

    #[test]
    fn a_gradle_admission_is_released_once_no_gradle_client_is_left() {
        let cfg = config(16, 32_000);
        let mut snap = snapshot();
        // A row whose command shows its Gradle run starting with the whole command.
        let mut admitted = row(None, &[GRADLE], 2);
        admitted.starts_at_once = true;
        snap.admissions = vec![admitted];
        let held = BTreeMap::from([(GRADLE, 2 * 3072)]);
        // Processes not read: held for the whole window, as before.
        assert_eq!(reserved(&snap, &cfg, 1030).memory, held);
        // A client still running holds it.
        snap.gradle_clients = Some(1);
        assert_eq!(reserved(&snap, &cfg, 1030).memory, held);
        // None left, but inside the start-up grace: the client may not be up yet.
        snap.gradle_clients = Some(0);
        assert_eq!(reserved(&snap, &cfg, 1009).memory, held);
        assert_eq!(reserved(&snap, &cfg, 1009).warming, 1);
        // None left past the grace: finished, nothing held and nothing warming.
        let after = reserved(&snap, &cfg, 1010);
        assert_eq!(after.memory, BTreeMap::new());
        assert_eq!((after.load, after.warming), (0.0, 0));
        // The same listing and age, but the row cannot show its Gradle run starting with the
        // command (an older build's, or `sleep 30 && ./gradlew test`): held for the whole
        // warm-up window, since with no client in sight "finished" and "not started yet" look
        // the same.
        snap.admissions = vec![row(None, &[GRADLE], 2)];
        assert_eq!(reserved(&snap, &cfg, 1030).memory, held);
        assert_eq!(reserved(&snap, &cfg, 1030).warming, 1);
        // A row naming another toolchain too is not judged by Gradle clients alone.
        snap.admissions = vec![row(None, &[Toolchain::Cargo, GRADLE], 1)];
        assert_eq!(
            reserved(&snap, &cfg, 1030).memory,
            BTreeMap::from([(CARGO, 1536), (GRADLE, 3072)])
        );
    }

    #[test]
    fn refresh_rechecks_gradle_clients_before_deciding_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let gate_dir = dir.path().join("gate");
        fs::create_dir_all(proc_root.join("1")).unwrap();
        fs::create_dir(&gate_dir).unwrap();
        fs::write(proc_root.join("1/comm"), "other").unwrap();
        let mut cfg = config(16, 32_000);
        cfg.proc_root = proc_root.clone();
        cfg.gate_dir = gate_dir.clone();
        let mut snap = snapshot();
        snap.uid = own_uid().unwrap();
        snap.gate_dir = gate_dir.clone();
        snap.gradle_clients =
            gradle_clients(&processes(&proc_root, snap.uid, false).unwrap(), snap.uid);
        assert_eq!(snap.gradle_clients, Some(0));
        let mut admission = row(None, &[GRADLE], 1);
        admission.ts = unix_now() - cfg.gradle_client_grace_secs;
        fs::write(
            gate_dir.join(ADMISSION_FILE),
            format!("{}\n", serde_json::to_string(&admission).unwrap()),
        )
        .unwrap();

        // The client starts after the initial process listing and before the locked decision.
        fs::create_dir(proc_root.join("2")).unwrap();
        fs::write(proc_root.join("2/comm"), "java").unwrap();
        fs::write(
            proc_root.join("2/cmdline"),
            b"java\0org.gradle.wrapper.GradleWrapperMain\0",
        )
        .unwrap();
        let _guard = AdmissionGuard::acquire(&gate_dir, ADMISSION_LOCK_BUDGET).unwrap();
        snap.refresh(&cfg).unwrap();
        assert_eq!(snap.gradle_clients, Some(1));
        assert_eq!(
            reserved(&snap, &cfg, unix_now()).memory,
            BTreeMap::from([(GRADLE, 3072)])
        );

        // Empty and failed listings must never be interpreted as zero clients.
        // The failed listing points proc_root at an existing regular file: a
        // missing root would take macOS's native-process path (see
        // `host_macos::native`) and read this machine's real processes instead.
        let not_a_dir = dir.path().join("not-a-dir");
        fs::write(&not_a_dir, "x").unwrap();
        cfg.proc_root = not_a_dir;
        snap.refresh(&cfg).unwrap();
        assert_eq!(snap.gradle_clients, None);
        assert_eq!(
            reserved(&snap, &cfg, unix_now()).memory,
            BTreeMap::from([(GRADLE, 3072)])
        );
        cfg.proc_root = proc_root.clone();
        fs::remove_dir_all(&proc_root).unwrap();
        fs::create_dir(&proc_root).unwrap();
        snap.refresh(&cfg).unwrap();
        assert_eq!(snap.gradle_clients, None);
    }

    #[test]
    fn gradle_clients_are_the_wrapper_and_launcher_jvms_only() {
        let p = |name: &str, argv: &[&str]| ProcEntry {
            uid: 1,
            pid: 1,
            name: name.into(),
            cmdline: argv.iter().map(|a| a.to_string()).collect(),
            cwd: String::new(),
            ppid: None,
            environ_target: None,
            environ_readable: true,
        };
        assert!(is_gradle_client(&p(
            "java",
            &[
                "java",
                "-cp",
                "w.jar",
                "org.gradle.wrapper.GradleWrapperMain",
                "test"
            ]
        )));
        assert!(is_gradle_client(&p(
            "java",
            &["java", "org.gradle.launcher.GradleMain"]
        )));
        assert!(!is_gradle_client(&p(
            "java",
            &["java", "org.gradle.launcher.daemon.bootstrap.GradleDaemon"]
        )));
        assert!(!is_gradle_client(&p(
            "java",
            &[
                "java",
                "worker.org.gradle.process.internal.worker.GradleWorkerMain"
            ]
        )));
        assert!(!is_gradle_client(&p(
            "rg",
            &["rg", "org.gradle.wrapper.GradleWrapperMain"]
        )));
    }

    #[test]
    fn no_process_read_is_no_count_of_gradle_clients_rather_than_none_left() {
        let p = |uid: u32, argv: &[&str]| ProcEntry {
            uid,
            pid: 1,
            name: "java".into(),
            cmdline: argv.iter().map(|a| a.to_string()).collect(),
            cwd: String::new(),
            ppid: None,
            environ_target: None,
            environ_readable: true,
        };
        // a listing that failed: not "none left", which would release every Gradle admission
        assert_eq!(gradle_clients(&[], 1), None);
        let client = |uid| p(uid, &["java", "org.gradle.wrapper.GradleWrapperMain"]);
        let other = || p(1, &["java", "-jar", "x.jar"]);
        assert_eq!(gradle_clients(&[other()], 1), Some(0));
        assert_eq!(gradle_clients(&[other(), client(1)], 1), Some(1));
        // another user's build is not ours to wait for
        assert_eq!(gradle_clients(&[other(), client(2)], 1), Some(0));
    }

    #[test]
    fn warming_up_holders_reserve_gradle_per_fork() {
        let cfg = config(16, 32_000);
        let run = &["./gradlew", "test", "-PtestForks=2"];
        let mut snap = snapshot();
        snap.holders.push(holder(77, run, 1000));
        // A second holder adds its own forks, and looks through `sh -c`.
        snap.holders.push(holder(
            78,
            &["sh", "-c", "./gradlew test -PtestForks=3"],
            1000,
        ));
        let table = BTreeMap::from([(GRADLE, 5 * 3072)]);
        assert_eq!(reserved(&snap, &cfg, 1010).memory, table);
        // Past the warm-up window its memory is inside MemAvailable already.
        assert_eq!(reserved(&snap, &cfg, 1060).memory, BTreeMap::new());
        // The load is 1.0 per fork and decays linearly: ten seconds in 5/6 is left, halfway 1/2.
        assert!((reserved(&snap, &cfg, 1010).load - 5.0 * 50.0 / 60.0).abs() < 1e-9);
        assert!((reserved(&snap, &cfg, 1030).load - 2.5).abs() < 1e-9);
        assert_eq!(reserved(&snap, &cfg, 1060).load, 0.0);
        // A holder stamped in the future reserves nothing until the clock catches up (5s slack).
        snap.holders[0].started_at = 1012;
        assert_eq!(
            reserved(&snap, &cfg, 1010).memory,
            BTreeMap::from([(GRADLE, 5 * 3072)])
        );
        snap.holders[0].started_at = 1016;
        assert_eq!(
            reserved(&snap, &cfg, 1010).memory,
            BTreeMap::from([(GRADLE, 3 * 3072)])
        );
        snap.holders[0].started_at = 1015;
        assert_eq!(
            reserved(&snap, &cfg, 1010).memory,
            BTreeMap::from([(GRADLE, 5 * 3072)])
        );
    }

    #[test]
    fn admission_rows_reserve_gradle_per_fork() {
        // A row written before the field existed is one fork, on a machine whose default is 2.
        let old = r#"{"ts":1000,"session":null,"toolchains":["gradle"]}"#;
        let admission: Admission = serde_json::from_str(old).unwrap();
        assert_eq!(admission.gradle_forks, 1);
        let table = BTreeMap::from([(GRADLE, 3072)]);
        assert_eq!(reserved_rows(&[admission]), table);
        // One fork is not written, so such rows keep the old shape.
        assert_eq!(
            serde_json::to_string(&row(None, &[GRADLE], 1)).unwrap(),
            old
        );
        // A hand-edited zero is one fork too.
        let zero: Admission = serde_json::from_str(
            r#"{"ts":1000,"session":null,"toolchains":["gradle"],"gradle_forks":0}"#,
        )
        .unwrap();
        assert_eq!(reserved_rows(&[zero]), table);
        // The field scales Gradle only.
        let table = BTreeMap::from([(GRADLE, 2 * 3072), (CARGO, 1536)]);
        assert_eq!(reserved_rows(&[row(None, &[CARGO, GRADLE], 2)]), table);
    }

    #[test]
    fn starts_at_once_is_written_only_when_true() {
        // A row from before the field existed reads as held: the safe direction.
        let old: Admission =
            serde_json::from_str(r#"{"ts":1000,"session":null,"toolchains":["gradle"]}"#).unwrap();
        assert!(!old.starts_at_once);
        // False is not written, so such rows keep the old shape.
        assert!(!serde_json::to_string(&row(None, &[GRADLE], 1))
            .unwrap()
            .contains("starts_at_once"));
        // True round-trips.
        let mut flagged = row(None, &[GRADLE], 1);
        flagged.starts_at_once = true;
        let text = serde_json::to_string(&flagged).unwrap();
        assert!(text.contains(r#""starts_at_once":true"#), "{text}");
        assert!(
            serde_json::from_str::<Admission>(&text)
                .unwrap()
                .starts_at_once
        );
    }

    #[test]
    fn a_sessions_new_run_replaces_the_old_one_forks_included() {
        let dir = tempfile::tempdir().unwrap();
        let guard = AdmissionGuard::acquire(dir.path(), ADMISSION_LOCK_BUDGET).unwrap();
        let table = |rows: Vec<Admission>| {
            let mut snap = snapshot();
            snap.admissions = rows;
            reserved(&snap, &config(16, 32_000), 1000).memory
        };
        // The same session runs its commands one after another: the later Gradle run replaces the
        // earlier one, with its own forks.
        guard.admit(row(Some("a"), &[GRADLE], 4), 1000, 60).unwrap();
        guard.admit(row(Some("a"), &[GRADLE], 2), 1000, 60).unwrap();
        let rows = read_admissions(dir.path(), 1000, 60).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].gradle_forks, 2);
        assert_eq!(table(rows), BTreeMap::from([(GRADLE, 2 * 3072)]));
        // Another session's run, or the same session's run of another toolchain, keeps its own.
        guard.admit(row(Some("b"), &[GRADLE], 3), 1000, 60).unwrap();
        guard.admit(row(Some("a"), &[CARGO], 1), 1000, 60).unwrap();
        let rows = read_admissions(dir.path(), 1000, 60).unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        let expected = BTreeMap::from([(GRADLE, 5 * 3072), (CARGO, 1536)]);
        assert_eq!(table(rows), expected);
    }

    /// A holder of `hold` cores, started long before the warm-up window.
    fn holding(pid: u32, command: &[&str], hold: f64) -> Holder {
        let mut h = holder(pid, command, 1);
        h.hold_load = Some(hold);
        h
    }

    /// `--hold-load` lasts as long as the holder lives, past the warm-up window and without
    /// decaying; the warm-up reservation of a young one is counted beside it, not instead of it.
    #[test]
    fn a_live_holders_hold_counts_whatever_its_age() {
        let cfg = config(16, 32_000);
        let mut snap = snapshot();
        snap.holders
            .push(holding(1234, &["sit-ready", "--all"], 8.0));
        let table = reserved(&snap, &cfg, 100_000);
        assert_eq!(table.held_load, 8.0);
        assert_eq!(table.load, 0.0, "long past its warm-up");
        // A young cargo holder holding 2: its warm-up load decays, its hold does not.
        snap.holders.push({
            let mut h = holder(99, &["cargo", "test"], 1000);
            h.hold_load = Some(2.0);
            h
        });
        let young = reserved(&snap, &cfg, 1030);
        assert_eq!(young.held_load, 10.0);
        assert!((young.load - 1.0).abs() < 1e-9, "{}", young.load);
        // A lock file written before the field existed holds nothing.
        let old: Holder = serde_json::from_str(
            r#"{"pid":7,"kind":"build","command":["cargo","build"],"started_at":1}"#,
        )
        .unwrap();
        assert_eq!(old.hold_load, None);
        let mut only_old = snapshot();
        only_old.holders.push(old);
        assert_eq!(reserved(&only_old, &cfg, 100_000).held_load, 0.0);
    }

    /// The hold is counted on every row, `other` included, and the denial names its holder and
    /// tells to wait for that holder to end, not for a warm-up.
    #[test]
    fn a_hold_denies_build_and_other_and_names_its_holder() {
        let cfg = config(16, 32_000); // max_load 6
        let mut snap = snapshot();
        snap.load_1m = 3.2;
        snap.mem_available_mb = 20_000;
        let long = "sit-ready --project /home/me/a/some/very/long/path/that/goes/on --and-on --x";
        snap.holders.push(holding(1234, &["sh", "-c", long], 3.0));
        for kind in [Kind::Build, Kind::Test, Kind::E2e, Kind::Other] {
            let denial = deny_reason(&snap, &cfg, kind, &Estimate::default(), false)
                .unwrap_or_else(|| panic!("{kind:?} passed a hold of 3 on 3.2 of 6"));
            assert_eq!(denial.reasons, vec!["load"], "{kind:?}");
            let text = &denial.message;
            assert!(
                text.contains("load: 3.2 measured + 3.0 held by gate run pid 1234 (sh -c sit-ready --project /home/me/a/some/very/long/path/tha)"),
                "{text}"
            );
            assert!(text.contains("until that holder ends"), "{text}");
            assert!(!text.contains("warm-up"), "{text}");
            assert!(text.contains("held_load=3.00"), "{text}");
        }
        // Without the hold the same machine takes them all.
        snap.holders[0].hold_load = None;
        for kind in [Kind::Build, Kind::Other] {
            assert!(deny_reason(&snap, &cfg, kind, &Estimate::default(), false).is_none());
        }
    }

    /// The holder's own gate -- and any gate run under it, which inherits the exemption -- does
    /// not count its own hold; everyone else's still counts.
    #[test]
    fn a_holders_own_gate_does_not_count_its_hold() {
        let cfg = config(16, 32_000);
        let mut snap = snapshot();
        snap.load_1m = 1.0;
        snap.mem_available_mb = 20_000;
        snap.holders.push(holding(1234, &["sit-ready"], 5.5));
        snap.exempt.insert((1234, 1));
        assert!(deny_reason(&snap, &cfg, Kind::Build, &Estimate::default(), false).is_none());
        snap.holders.push(holding(4321, &["other-job"], 5.5));
        let denial = deny_reason(&snap, &cfg, Kind::Build, &Estimate::default(), false).unwrap();
        assert!(denial.message.contains("pid 4321"), "{}", denial.message);
        assert!(!denial.message.contains("pid 1234"), "{}", denial.message);
        // The exemption is a decision's only: the machine's capacity still subtracts every hold.
        let cap = capacity(&snap, &cfg, reserved(&snap, &cfg, 100_000));
        assert_eq!(cap.held_load, 11.0);
        assert_eq!(cap.load_headroom, 0.0);
    }

    /// The exemption names a holder by pid and start time: a pid reused by another holder after
    /// the one a child was started under has ended exempts nothing, and neither does the
    /// pid-only form of a build before this one.
    #[test]
    fn an_exemption_names_its_holder_by_pid_and_start() {
        assert_eq!(
            parse_exempt("1234@100:5678@200"),
            BTreeSet::from([(1234, 100), (5678, 200)])
        );
        assert_eq!(parse_exempt("1234:junk:@5:7@:1@x"), BTreeSet::new());
        assert_eq!(parse_exempt(""), BTreeSet::new());
        assert_eq!(
            exempt_value(&BTreeSet::from([(1234, 100)]), 77, 300),
            "1234@100:77@300"
        );
        assert_eq!(exempt_value(&BTreeSet::new(), 77, 300), "77@300");
        let cfg = config(16, 32_000);
        let mut snap = snapshot();
        snap.load_1m = 1.0;
        snap.mem_available_mb = 20_000;
        let mut reused = holding(1234, &["new-job"], 15.5);
        reused.started_at = 200;
        snap.holders.push(reused);
        // Exempted for the holder that started at 100; this one started at 200.
        snap.exempt = parse_exempt("1234@100");
        let denial = deny_reason(&snap, &cfg, Kind::Build, &Estimate::default(), false).unwrap();
        assert!(denial.message.contains("pid 1234"), "{}", denial.message);
        // The pid alone, as a build before this one wrote it, exempts nothing either.
        snap.exempt = parse_exempt("1234");
        assert!(deny_reason(&snap, &cfg, Kind::Build, &Estimate::default(), false).is_some());
        // Pid and start both: exempt.
        snap.exempt = parse_exempt("1234@200");
        assert!(deny_reason(&snap, &cfg, Kind::Build, &Estimate::default(), false).is_none());
    }

    /// `capacity` reports the holds and takes them out of the headroom.
    #[test]
    fn capacity_reports_held_load_and_subtracts_it() {
        let cfg = config(16, 32_000);
        let mut snap = snapshot();
        snap.load_1m = 0.5;
        snap.mem_available_mb = 20_000;
        snap.holders.push(holding(1234, &["sit-ready"], 2.0));
        let cap = capacity(&snap, &cfg, reserved(&snap, &cfg, 100_000));
        assert_eq!(cap.held_load, 2.0);
        assert_eq!(cap.load_headroom, 3.5);
        assert!(cap.blocked.is_empty());
        snap.holders[0].hold_load = Some(5.8);
        let cap = capacity(&snap, &cfg, reserved(&snap, &cfg, 100_000));
        assert_eq!(cap.load_headroom, 0.0);
        assert_eq!(cap.blocked, vec!["load"]);
    }

    /// What a command runs, looked for through env, nice, npx, pnpm/yarn/npm exec, bunx.
    #[test]
    fn timed_runners_are_recognised_through_their_launchers() {
        let timed = |argv: &[&str]| runs_timed_runner(&words(argv));
        for argv in [
            &["npx", "vitest", "run"][..],
            &["npx", "--yes", "vitest"],
            &["pnpm", "exec", "playwright", "test"],
            &["pnpm", "playwright", "test"],
            &["pnpm", "dlx", "jest"],
            &["yarn", "jest", "--ci"],
            &["yarn", "exec", "vitest"],
            &["npm", "exec", "--", "vitest"],
            &["npm", "exec", "vitest"],
            &["npm", "x", "playwright", "test"],
            &["bunx", "playwright", "test"],
            &["bun", "x", "vitest"],
            &["env", "CI=1", "npx", "vitest"],
            &[
                "nice",
                "-n",
                "5",
                "timeout",
                "600",
                "pnpm",
                "exec",
                "playwright",
                "test",
            ],
            &["./node_modules/.bin/vitest", "run"],
            &["playwright", "test"],
            &["jest"],
            &["sh", "-c", "cd web && npx vitest run"],
        ] {
            assert!(timed(argv), "{argv:?} runs a timed runner");
        }
        for argv in [
            &["cargo", "test"][..],
            &["./gradlew", "test"],
            &["npx", "eslint", "."],
            &["pnpm", "build"],
            &["npm", "test"],
            &["npm", "run", "test"],
            &["python3", "-m", "pytest"],
            &["echo", "vitest"],
            &["sh", "-c", "echo vitest"],
        ] {
            assert!(!timed(argv), "{argv:?} runs no timed runner");
        }
        // e2e is timed by its kind, whatever it runs.
        assert!(is_timed(Kind::E2e, &words(&["./run-e2e.sh"])));
        assert!(is_timed(Kind::Test, &words(&["npx", "vitest"])));
        assert!(!is_timed(Kind::Test, &words(&["./gradlew", "test"])));
        // The runners the gate checks on the `other` row are still checked there.
        assert!(runs_no_compiler(&words(&["npx", "vitest"])));
        assert!(runs_no_compiler(&words(&["playwright", "test"])));
        assert!(!runs_no_compiler(&words(&["cargo", "test"])));
    }

    /// A launcher's options that take a value (`--dir web`, `-p vitest`, `--filter=web`) are
    /// skipped with their value: the value is not what the launcher runs.
    #[test]
    fn launcher_options_are_skipped_with_their_values() {
        let launched = |argv: &[&str]| launched(&words(argv)).map(str::to_owned);
        for (argv, runs) in [
            (
                &["pnpm", "--dir", "web", "exec", "playwright", "test"][..],
                "playwright",
            ),
            (
                &["pnpm", "--dir=web", "exec", "playwright", "test"],
                "playwright",
            ),
            (&["pnpm", "-C", "web", "exec", "vitest"], "vitest"),
            (&["pnpm", "--filter", "web", "exec", "vitest"], "vitest"),
            (&["pnpm", "--filter=web", "exec", "vitest"], "vitest"),
            (&["pnpm", "-F", "web", "exec", "vitest"], "vitest"),
            (&["pnpm", "--filter", "web", "vitest"], "vitest"),
            // pnpm's -w is --workspace-root, which takes no value.
            (&["pnpm", "-w", "vitest"], "vitest"),
            (&["npx", "--package", "vitest", "vitest", "run"], "vitest"),
            (&["npx", "--package=vitest", "vitest", "run"], "vitest"),
            (&["npx", "-p", "vitest", "vitest"], "vitest"),
            (&["npm", "--prefix", "web", "exec", "vitest"], "vitest"),
            (&["npm", "--prefix=web", "exec", "vitest"], "vitest"),
            (&["npm", "--workspace", "web", "exec", "vitest"], "vitest"),
            (&["npm", "-w", "web", "exec", "vitest"], "vitest"),
            (&["yarn", "--cwd", "web", "jest"], "jest"),
            (&["yarn", "--cwd", "web", "exec", "jest"], "jest"),
            (&["bun", "--cwd", "web", "x", "vitest"], "vitest"),
            (&["bunx", "-p", "@vitest/browser", "vitest"], "vitest"),
        ] {
            assert_eq!(launched(argv).as_deref(), Some(runs), "{argv:?}");
            assert!(runs_timed_runner(&words(argv)), "{argv:?}");
        }
        // A value that names a runner is still only a value.
        assert_eq!(
            launched(&["npm", "--prefix", "vitest", "exec", "eslint"]).as_deref(),
            Some("eslint")
        );
        assert!(!runs_timed_runner(&words(&[
            "pnpm", "--filter", "vitest", "build"
        ])));
    }

    /// The hook judges the script it is given, every segment of it: one that runs vitest makes the
    /// whole command timed.
    #[test]
    fn a_hook_script_is_timed_by_any_segment() {
        assert!(script_is_timed(Kind::Test, "cargo test && npx vitest run"));
        assert!(script_is_timed(
            Kind::Test,
            "cd web; pnpm --dir web exec playwright test"
        ));
        assert!(script_is_timed(Kind::Test, "sh -c 'npx vitest run' | tail"));
        assert!(script_is_timed(Kind::E2e, "./run-e2e.sh"));
        assert!(!script_is_timed(Kind::Test, "cargo test && echo vitest"));
        assert!(!script_is_timed(Kind::Test, "./gradlew test"));
    }

    /// At one load, 12.1 on 16, an e2e run is denied on the timed limit, 0.7 x 16 = 11.2, and a
    /// Gradle test run, on the full limit, starts.
    #[test]
    fn timed_runs_are_judged_on_the_lower_limit() {
        let mut cfg = config(16, 32_000);
        cfg.max_load = 16.0;
        cfg.limits.max_load = 16.0;
        let mut snap = snapshot();
        snap.load_1m = 12.1;
        snap.mem_available_mb = 20_000;
        let e2e = words(&["pnpm", "exec", "playwright", "test"]);
        let denial = deny_reason(
            &snap,
            &cfg,
            Kind::E2e,
            &argv_estimate(&e2e, &cfg),
            is_timed(Kind::E2e, &e2e),
        )
        .expect("e2e over the timed limit");
        assert_eq!(denial.reasons, vec!["load"]);
        assert!(
            denial
                .message
                .contains("load: 12.1 > timed limit 11.20 (0.7 × 16)"),
            "{}",
            denial.message
        );
        assert!(
            denial.message.contains("load=12.10/11.20"),
            "{}",
            denial.message
        );
        let gradle = words(&["./gradlew", "test", "-PtestForks=2"]);
        assert!(deny_reason(
            &snap,
            &cfg,
            Kind::Test,
            &argv_estimate(&gradle, &cfg),
            is_timed(Kind::Test, &gradle),
        )
        .is_none());
        // vitest under `--kind test` is checked on the `other` row, on the timed limit.
        let vitest = words(&["npx", "vitest", "run"]);
        assert!(deny_reason(
            &snap,
            &cfg,
            Kind::Other,
            &argv_estimate(&vitest, &cfg),
            is_timed(Kind::Test, &vitest),
        )
        .is_some());
    }

    /// `CLAUDECAT_TIMED_LOAD_FACTOR` is taken in (0, 1]; anything else is the default 0.7.
    #[test]
    fn the_timed_factor_falls_back_on_invalid_values() {
        assert_eq!(timed_factor(None), 0.7);
        assert_eq!(timed_factor(Some("0.5")), 0.5);
        assert_eq!(timed_factor(Some("1")), 1.0);
        for bad in ["0", "-0.5", "1.01", "2", "x", "", "NaN", "inf"] {
            assert_eq!(timed_factor(Some(bad)), 0.7, "{bad:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const NOW: u64 = 1_800_000_000;
    const WEEK: u64 = 7 * 86400;

    /// The selection compaction made when it read the whole log: newest first, skipping lines
    /// that are not JSON rows with a `ts`, older than a week or in the future, and stopping at
    /// the first eligible line that would take the kept bytes past 128 KiB. The limit is a
    /// literal here, not `COMPACT_KEEP_BYTES`, so the reference stays the old rule even if the
    /// constant moves.
    fn reference_kept(bytes: &[u8], now: u64) -> Vec<Vec<u8>> {
        let mut kept = Vec::new();
        let mut size = 0;
        for line in bytes.split_inclusive(|b| *b == b'\n').rev() {
            let Ok(row) = serde_json::from_slice::<crate::gate_stats::LogTs>(line) else {
                continue;
            };
            if row.ts < now.saturating_sub(7 * 86400) || row.ts > now {
                continue;
            }
            if size + line.len() > 128 * 1024 {
                break;
            }
            kept.push(line.to_vec());
            size += line.len();
        }
        kept
    }

    fn new_kept(bytes: &[u8]) -> Vec<Vec<u8>> {
        compact_kept_lines(&mut Cursor::new(bytes), NOW).unwrap()
    }

    fn check(label: &str, bytes: &[u8]) {
        assert_eq!(new_kept(bytes), reference_kept(bytes, NOW), "{label}");
    }

    /// A JSON row with `ts` padded with `x` in a string field to exactly `total_len` bytes,
    /// newline included.
    fn row(ts: u64, total_len: usize) -> Vec<u8> {
        let prefix = format!("{{\"ts\":{ts},\"p\":\"");
        let suffix = "\"}\n";
        assert!(total_len >= prefix.len() + suffix.len(), "row length");
        let prefix_len = prefix.len();
        let mut line = prefix.into_bytes();
        line.resize(line.len() + total_len - prefix_len - suffix.len(), b'x');
        line.extend(suffix.as_bytes());
        assert_eq!(line.len(), total_len);
        line
    }

    fn rows(ts: u64, len: usize, count: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for _ in 0..count {
            bytes.extend(row(ts, len));
        }
        bytes
    }

    fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for part in parts {
            bytes.extend(part);
        }
        bytes
    }

    #[test]
    fn tail_selection_matches_whole_file_selection() {
        let old = NOW - WEEK - 1;
        let boundary = NOW - WEEK;
        // A multi-byte character split by a chunk boundary read backwards from the end: the
        // 64 KiB chunk boundary lands between the two bytes of `é`, which sits in a valid
        // row behind a long invalid row. The invalid row after it is sized so that the split
        // falls exactly there.
        let mut split = b"x\n".repeat(50);
        let mut split_row = format!("{{\"ts\":{NOW},\"p\":\"").into_bytes();
        split_row.extend(vec![b'a'; 100]);
        split_row.extend("é".as_bytes());
        split_row.extend(b"\"}\n");
        split.extend(&split_row);
        split.extend(vec![b'y'; 65531]);
        split.push(b'\n');
        let chunk_boundary = split.len() - 64 * 1024;
        assert_eq!(
            &split[chunk_boundary - 1..chunk_boundary + 1],
            "é".as_bytes()
        );

        let mut no_trailing_newline = row(NOW, 48);
        no_trailing_newline.pop();
        let mut old_no_trailing_newline = concat(&[row(NOW, 48), b"not a row".to_vec()]);
        old_no_trailing_newline.truncate(old_no_trailing_newline.len() - 1);

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("one newline", b"\n".to_vec()),
            ("invalid, no newline", b"abc".to_vec()),
            ("valid, no trailing newline", no_trailing_newline),
            (
                "valid then invalid, no trailing newline",
                old_no_trailing_newline,
            ),
            (
                "valid then a blank line",
                concat(&[row(NOW, 48), b"\n".to_vec()]),
            ),
            ("CRLF row", {
                let mut crlf = row(NOW, 48);
                crlf.insert(crlf.len() - 1, b'\r');
                crlf
            }),
            (
                "skipped lines among kept ones",
                concat(&[
                    row(boundary, 48),
                    b"not json\n".to_vec(),
                    b"{\"ts\":\"soon\"}\n".to_vec(),
                    b"{\"other\":1}\n".to_vec(),
                    vec![0xff, 0xfe, b'\n'],
                    row(old, 48),
                    row(NOW + 1, 48),
                    row(NOW, 48),
                    b"\n".to_vec(),
                    row(NOW - 60, 48),
                ]),
            ),
            (
                "a line longer than a chunk, valid",
                concat(&[row(NOW, 48), row(NOW, 70_000), row(NOW, 48)]),
            ),
            (
                "a line longer than a chunk, invalid",
                concat(&[
                    row(NOW, 48),
                    {
                        let mut long = vec![b'y'; 70_000];
                        long.push(b'\n');
                        long
                    },
                    row(NOW, 48),
                ]),
            ),
            (
                "a valid line longer than the kept size, first from the end",
                concat(&[row(NOW, 200_000), row(NOW, 48)]),
            ),
            (
                "a valid line longer than the kept size, behind kept lines",
                concat(&[row(NOW, 48), row(NOW, 132_000), row(NOW, 48)]),
            ),
            (
                "an invalid line longer than the kept size",
                concat(&[row(NOW, 48), {
                    let mut long = vec![b'y'; 200_000];
                    long.push(b'\n');
                    long
                }]),
            ),
            ("around the chunk size", rows(NOW, 1024, 65)),
            ("around the kept size", rows(NOW, 1024, 129)),
            ("past the compaction trigger size", rows(NOW, 1024, 300)),
            (
                "kept size filled exactly",
                concat(&[row(NOW, 48), row(NOW, 72), rows(NOW, 100, 1310)]),
            ),
            (
                "kept size exceeded by one byte",
                concat(&[row(NOW, 48), row(NOW, 73), rows(NOW, 100, 1310)]),
            ),
            ("multi-byte character across two chunks", split),
            (
                "multi-byte character in a row",
                concat(&[
                    row(NOW, 48),
                    format!("{{\"ts\":{NOW},\"p\":\"héllo\"}}\n").into_bytes(),
                    row(NOW, 48),
                ]),
            ),
        ];
        for (label, bytes) in &cases {
            check(label, bytes);
        }

        // Sizes around both the chunk and the kept limits, and just either side of the exact
        // fill, with the boundary rows in different positions.
        for len in [
            63 * 1024,
            64 * 1024 - 1,
            64 * 1024,
            64 * 1024 + 1,
            128 * 1024 - 48,
        ] {
            check("valid rows filling the length", &rows(NOW, 48, len / 48));
        }
    }

    /// The same comparison over generated logs mixing every line kind, at sizes that cross
    /// chunk and kept boundaries in varying places.
    #[test]
    fn tail_selection_matches_on_generated_logs() {
        let mut state = 0x1234_5678_9abc_def0_u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for case in 0..40 {
            let mut bytes = Vec::new();
            for _ in 0..150 + next() % 150 {
                match next() % 10 {
                    0 => bytes.extend(row(NOW, 48 + next() % 200)),
                    1 => bytes.extend(row(NOW - next() as u64 % WEEK, 48 + next() % 200)),
                    2 => bytes.extend(row(NOW - WEEK - 1 - next() as u64 % 1000, 48)),
                    3 => bytes.extend(row(NOW + 1 + next() as u64 % 1000, 48)),
                    4 => bytes.extend(b"not json\n"),
                    5 => bytes.extend([0xff, 0xfe, b'\n']),
                    6 => bytes.extend(b"\n"),
                    7 => bytes.extend(row(NOW, 65_000 + next() % 5_000)),
                    8 => bytes.extend(row(boundary_ts(), 48 + next() % 100)),
                    _ => bytes.extend(row(NOW, 1024)),
                }
            }
            if case % 3 == 0 && bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            check("generated log", &bytes);
        }
    }

    /// A line over many chunks is searched once, not again from its end with every chunk.
    #[test]
    fn what_was_searched_for_a_newline_is_not_searched_again() {
        let mut buf: VecDeque<u8> = b"yyyy\n".iter().copied().collect();
        let mut searched = 0;
        assert_eq!(take_tail_line(&mut buf, false, &mut searched), None);
        assert_eq!(searched, 5);
        // a newline put into the searched part is not looked at: the line goes on past it
        buf[2] = b'\n';
        buf.push_front(b'x');
        assert_eq!(take_tail_line(&mut buf, false, &mut searched), None);
        assert_eq!(searched, 6);
        buf.push_front(b'\n');
        let line = take_tail_line(&mut buf, false, &mut searched);
        assert_eq!(line.as_deref(), Some(&b"xyy\ny\n"[..]));
        // the next line is searched from its own end
        assert_eq!((searched, buf.len()), (0, 1));
        let line = take_tail_line(&mut buf, true, &mut searched);
        assert_eq!(line.as_deref(), Some(&b"\n"[..]));
    }

    fn boundary_ts() -> u64 {
        NOW - WEEK
    }

    /// A log of `len` bytes that is never materialised: `x\n` lines up to `suffix`, then
    /// `suffix` itself. Seeking and short reads behave like a file's.
    struct VirtualLog {
        len: u64,
        suffix: Vec<u8>,
        pos: u64,
    }

    impl VirtualLog {
        fn suffix_start(&self) -> u64 {
            self.len - self.suffix.len() as u64
        }

        fn byte_at(&self, pos: u64) -> u8 {
            if pos >= self.suffix_start() {
                self.suffix[(pos - self.suffix_start()) as usize]
            } else if pos.is_multiple_of(2) {
                b'x'
            } else {
                b'\n'
            }
        }
    }

    impl io::Read for VirtualLog {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.len {
                return Ok(0);
            }
            let n = buf.len().min((self.len - self.pos) as usize);
            for (i, byte) in buf[..n].iter_mut().enumerate() {
                *byte = self.byte_at(self.pos + i as u64);
            }
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl io::Seek for VirtualLog {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            let new = match position {
                SeekFrom::Start(n) => n as i128,
                SeekFrom::End(off) => self.len as i128 + off as i128,
                SeekFrom::Current(off) => self.pos as i128 + off as i128,
            };
            if new < 0 || new > self.len as i128 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "seek outside the virtual log",
                ));
            }
            self.pos = new as u64;
            Ok(self.pos)
        }
    }

    /// Counts the bytes actually read through it.
    struct CountingReader<R> {
        inner: R,
        bytes_read: u64,
    }

    impl<R: io::Read> io::Read for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes_read += n as u64;
            Ok(n)
        }
    }

    impl<R: io::Seek> io::Seek for CountingReader<R> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    /// The bound the old whole-file read could not give: on a 64 MiB log whose kept tail
    /// fills the 128 KiB limit, compaction reads only that tail plus the chunk it stops in,
    /// never the 64 MiB in front of it. Reading the whole log (the old behaviour) reads
    /// 64 MiB here and fails.
    #[test]
    fn tail_reads_are_bounded_however_large_the_log_is() {
        let suffix = rows(NOW, 1024, 200);
        let mut reader = CountingReader {
            inner: VirtualLog {
                len: 64 * 1024 * 1024,
                suffix: suffix.clone(),
                pos: 0,
            },
            bytes_read: 0,
        };
        let kept = compact_kept_lines(&mut reader, NOW).unwrap();
        assert_eq!(kept, reference_kept(&suffix, NOW));
        assert_eq!(
            kept.iter().map(Vec::len).sum::<usize>(),
            128 * 1024,
            "the kept tail fills the limit, so the scan stops inside the suffix"
        );
        assert!(
            reader.bytes_read <= 128 * 1024 + 2 * 64 * 1024,
            "read {} bytes of a 64 MiB log",
            reader.bytes_read
        );
        assert!(reader.bytes_read < 64 * 1024 * 1024 / 16);
    }
}
