//! Per-machine tool reporting: the version first line of `codex`, `turso`, `wrangler`, `claude`
//! (Claude Code) and `agy`, and whether the first three are logged in. Report-only: drift and login problems are detected
//! and shown, never repaired from here. `agy` has no login probe at all -- there is no known one
//! that costs no quota (`agy -p` runs a model), so its `logged_in` is never told. `claude` is not
//! asked either: the machine's sessions tell that sooner. Its version is that of the installed
//! program; a session started before an update goes on with the older one. It is read from where
//! the program is installed, and `claude` is never run for it: `fleet ensure` tells a session's
//! claude by its process, and one run here could be taken for it.
//!
//! The triple state is the point. At the snapshot level `tools: None` is a row of a build that told
//! nothing. At the tool level `codex: None` is the binary not being found on that host. Below that,
//! `Some(ToolInfo { version: None, .. })` is the binary being there but its probe failing or timing
//! out, and `logged_in: None` is the login state being unknown. Nothing here is guessed into a
//! value the probe did not produce.
//!
//! `agy` has one state more: `agy: None` at the `Tools` level is a row of a build before `agy`
//! was told, which is not the same as `agy: Some(None)`, the binary not being found. The key is
//! absent for the first and `null` for the second, so a row of either kind reads back the same
//! through `fleet --json` and `fleet tools --json`; a build before `agy` ignores the key.
//! `claude`, told later still (#58), has the same three states.
//!
//! Nothing secret leaves this module: the version probes keep a first line of stdout only, the
//! codex login probe discards all output and keeps only whether it succeeded, and the turso and
//! wrangler probes read a credential file only to take a bool and an expiry date out of it. No
//! token value is ever stored in a `ToolInfo`, let alone serialized.
//!
//! One probe does more than read: wrangler's `expiration_time` is its access token's, about an
//! hour, renewed by itself on the next use, so a past date says nothing of an idle machine.
//! There `fleet push` runs `wrangler whoami`, at most once a day (`probe_wrangler_login`), and
//! keeps only valid, invalid or unknown and when -- the output, with its email, is dropped.
//!
//! For turso the bool tracks token presence, not the JWT `exp`: 2026-12-08 ssh probes found four
//! machines whose token `exp` was up to a month past yet `turso db list` still exited 0, so
//! acceptance does not follow JWT exp and the decoded date is informational only.
#[path = "fleet_tools_cort.rs"]
pub mod cort;
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded, run_bounded_with_path, BoundedOutcome};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One tool as its machine reports it. A field that is `None` is not written: what could not be
/// told is absent from the JSON, not null, so an unknown login is never read as a logged-out one.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolInfo {
    /// The first line of `<tool> --version`, trimmed, as the tool prints it (rendering strips the
    /// known prefixes); `None` where the probe failed, timed out, or printed nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The absolute path the tool was resolved from (`tool_program`/`agy_program`), where one was
    /// resolved; `None` where it ran under its bare name and was not found there. Recorded so an
    /// `absent` can be told apart after the fact from a tool that is on no PATH this collector
    /// searches; the table does not show it, `--json` carries it. A row of a build before this
    /// field has no such key and reads as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Whether the tool is logged in, where that could be told. `None` is unknown, not logged out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged_in: Option<bool>,
    /// When the login expires (RFC 3339 UTC), where the tool's own files tell it. Never a token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_expires_at: Option<String>,
    /// What running the tool itself last said of the login (`wrangler whoami`, and only for
    /// wrangler): `None` where it was not asked, or what it said no longer counts. A row of a
    /// build before this field has no such key and reads as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_probe: Option<LoginProbe>,
}

/// One answer of the tool about its login and when it was asked (RFC 3339 UTC). The answer
/// alone: nothing of what the tool printed is kept.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LoginProbe {
    pub at: String,
    pub result: ProbeResult,
}

/// `unknown` is "cannot tell", never "invalid"; a word of a later build reads as it too.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ProbeResult {
    Valid,
    Invalid,
    #[serde(other)]
    Unknown,
}

/// Which platform's default config directory wrangler uses, a value so both are tested on one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Platform {
    Linux,
    MacOs,
}

impl Platform {
    fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }

    /// The default config directory, below home.
    fn config_dir(self) -> &'static str {
        match self {
            Self::Linux => ".config",
            Self::MacOs => "Library/Preferences",
        }
    }
}

/// The tools every machine depends on, as one machine reports them. A tool that is `None` here is
/// the binary not being found on that host, which is not the same as a probe that failed.
///
/// `agy` is one level deeper: the outer `None` is a row of a build before `agy` was told (the
/// key is absent), `Some(None)` the binary not being found (the key is `null`), and
/// `Some(Some(..))` what its version probe told. A row of a build before this one has no `agy`
/// key at all, and reading one back writes none. `claude` is told the same way.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Tools {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cort: Option<cort::Cort>,
    pub codex: Option<ToolInfo>,
    pub turso: Option<ToolInfo>,
    pub wrangler: Option<ToolInfo>,
    #[serde(
        default,
        deserialize_with = "deserialize_told_field",
        serialize_with = "serialize_told_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub agy: Option<Option<ToolInfo>>,
    #[serde(
        default,
        deserialize_with = "deserialize_told_field",
        serialize_with = "serialize_told_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub claude: Option<Option<ToolInfo>>,
}

/// Writes the `agy` or `claude` field as its three states are told: an untold one is skipped by the field's
/// `skip_serializing_if`, an absent one is `null`, and a present one is its `ToolInfo` object.
fn serialize_told_field<S>(
    field: &Option<Option<ToolInfo>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match field {
        Some(Some(info)) => info.serialize(serializer),
        // untold never reaches here (the field is skipped); absent is null
        _ => serializer.serialize_none(),
    }
}

/// Reads the `agy` or `claude` field as its three states are told. A plain `Option<Option<ToolInfo>>` cannot:
/// serde_json answers both a missing key (the field's default) and an explicit `null` with the
/// outer `None`, so absent would read back as untold. Here a missing key still defaults to the
/// outer `None`, an explicit `null` is `Some(None)`, and an object is `Some(Some(..))`.
fn deserialize_told_field<'de, D>(deserializer: D) -> Result<Option<Option<ToolInfo>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ToldField;
    impl<'de> serde::de::Visitor<'de> for ToldField {
        type Value = Option<Option<ToolInfo>>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("null, or a tool report object")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Some(None))
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Some(None))
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            Ok(Some(Some(ToolInfo::deserialize(deserializer)?)))
        }
    }
    deserializer.deserialize_option(ToldField)
}

/// The whole of the subprocess probes together: the codex, turso and wrangler version probes,
/// then the codex login probe, and the `agy` version probe last, each with what of the four
/// seconds is left. `agy` goes last so a probe of it that hangs eats only its own remaining
/// share, never the codex login probe's. This is these probes' own bound: a caller with a
/// deadline of its own (`fleet::collect_within`) lowers it to what is left, never raises it.
pub(crate) const TOTAL_BUDGET: Duration = Duration::from_secs(4);
/// How much of a version's first line is kept, in characters, as `short_build` in `fleet_view`
/// keeps a stray value from stretching a row. A longer line is truncated, never wrapped.
const MAX_VERSION_CHARS: usize = 48;

/// Collect this machine's tool report now. Always `Some`: the fixture guard that makes a snapshot
/// describe a fixture tell nothing of tools lives in `fleet::collect`, beside the desired-sessions
/// guard it follows.
pub fn collect_tools() -> Option<Tools> {
    collect_tools_within(TOTAL_BUDGET)
}

/// `collect_tools` under a caller's deadline: the probes together get at most
/// `min(TOTAL_BUDGET, budget)`, each probe what of that is left when it starts. A probe that
/// gets no time (or times out) is unknown -- `Some(ToolInfo { version: None, .. })`, never the
/// outer `None` that means the binary is not there: out of time cannot tell either way.
pub(crate) fn collect_tools_within(budget: Duration) -> Option<Tools> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    // `XDG_CONFIG_HOME` as given; `wrangler_config_path` takes it only where it is absolute.
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let base_path = std::env::var_os("PATH");
    let begin = Instant::now();
    let cort = cort::collect(home.as_deref(), base_path.as_deref(), budget);
    let mut tools = collect_tools_with_program_path(
        &|program, args, budget| {
            // A resolved absolute program in a bin directory this process's PATH does not name
            // (an nvm `env node` shim) runs with its own directory first on its child's PATH,
            // or it cannot start and the probe reads unknown on a host that has the tool.
            let child_path = path_for_program(program, base_path.as_deref());
            if child_path.is_empty() {
                run_bounded(program, args, budget)
            } else {
                run_bounded_with_path(program, args, budget, &child_path)
            }
        },
        home.as_deref(),
        std::env::var_os("PATH"),
        xdg_config_home.as_deref(),
        crate::gate::unix_now(),
        budget.min(TOTAL_BUDGET).saturating_sub(begin.elapsed()),
    );
    tools.cort = Some(cort);
    // What the last `whoami` said, from the data directory: collecting never runs it.
    if let Some(wrangler) = tools.wrangler.as_mut() {
        if wrangler.logged_in == Some(true) {
            wrangler.login_probe = wrangler_config_path(
                home.as_deref(),
                xdg_config_home.as_deref(),
                Platform::current(),
            )
            .and_then(|login| {
                cached_wrangler_probe(&probe_state_path(), &login, crate::gate::unix_now())
            });
        }
    }
    Some(tools)
}

/// The `PATH` a probe of `program` runs its child with: an absolute program's own directory
/// first (the bin directory of the nvm shim that needs its sibling `node`), then the PATH in
/// effect `base`. A bare name, or a relative one, has no directory to add, so `base` stands;
/// no base and nothing to add is the empty PATH, which the caller runs without an override.
pub(crate) fn path_for_program(
    program: &str,
    base: Option<&std::ffi::OsStr>,
) -> std::ffi::OsString {
    let path = Path::new(program);
    if path.is_absolute() {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut out = parent.as_os_str().to_owned();
            if let Some(base) = base.filter(|b| !b.is_empty()) {
                out.push(":");
                out.push(base);
            }
            return out;
        }
    }
    base.map(|b| b.to_owned()).unwrap_or_default()
}

/// Where `agy` is run from, given the `PATH` in effect and this machine's home: the executable
/// named `agy` on that `PATH` first, else a file at `~/.local/bin/agy` -- the place it installs
/// itself, which a systemd service's or an ssh command's `PATH` has not (the trap `gate`'s cort
/// lookup, `find_executable_on_path`/`find_under_home`, already answers). The fallback file is
/// taken as it stands, executable or not: one that is there but cannot run is a probe that
/// failed, where a file in neither place is absent. Nowhere at all, the bare name is run, and
/// the runner's not-found is the absent above.
fn agy_program(path: Option<&std::ffi::OsStr>, home: Option<&Path>) -> String {
    if let Some(found) = crate::gate::find_executable_on_path("agy", path) {
        return found.to_string_lossy().into_owned();
    }
    if let Some(home) = home {
        if let Some(found) = crate::gate::find_under_home(home, &[".local/bin/agy"], false) {
            return found.to_string_lossy().into_owned();
        }
    }
    "agy".to_owned()
}

/// Where one of `codex`, `turso`, `wrangler` or `claude` is run from, given the `PATH` in effect and this
/// machine's home: the executable named `name` on that `PATH` first, else a file under home in
/// this order -- `~/.local/bin/<name>`, `~/.cargo/bin/<name>`, `~/.turso/turso` (turso's own
/// installer, for turso only), an nvm install's
/// `~/.nvm/versions/node/*/bin/<name>` (newest version first), and, for `codex` only, the
/// standalone install's `~/.codex/packages/standalone/current/bin/codex` (else the newest
/// `releases/<version>/bin/codex`). This is `agy_program`'s pattern generalized: collectors run
/// under ssh in a non-login shell whose `PATH` has none of those directories (issue #11), so the
/// bare name found nothing and every host was told `absent` for a tool it had. The home files are
/// taken as they stand, executable or not, as `agy`'s is: one that is there but cannot run is a
/// probe that failed, where a file in none of the places is absent. Nowhere at all, the bare name
/// is run, and the runner's not-found is the absent above. The result is resolved once per tool
/// and shared by its version and login probes, so the two can never disagree about the binary.
pub(crate) fn tool_program(
    name: &str,
    path: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> String {
    if let Some(found) = crate::gate::find_executable_on_path(name, path) {
        return found.to_string_lossy().into_owned();
    }
    if let Some(home) = home {
        let rels = [format!(".local/bin/{name}"), format!(".cargo/bin/{name}")];
        let refs: Vec<&str> = rels.iter().map(String::as_str).collect();
        if let Some(found) = crate::gate::find_under_home(home, &refs, false) {
            return found.to_string_lossy().into_owned();
        }
        if name == "turso" {
            if let Some(found) = crate::gate::find_under_home(home, &[".turso/turso"], false) {
                return found.to_string_lossy().into_owned();
            }
        }
        if let Some(found) = find_in_nvm_bins(home, name) {
            return found.to_string_lossy().into_owned();
        }
        if name == "codex" {
            if let Some(found) = find_codex_standalone(home) {
                return found.to_string_lossy().into_owned();
            }
        }
    }
    // launchd and non-login ssh on Apple Silicon can omit the npm
    // global bin directory even when interactive shells see Wrangler.
    #[cfg(target_os = "macos")]
    if name == "wrangler" && path.is_some() {
        if let Some(found) = crate::gate::find_executable_on_path(
            name,
            Some(std::ffi::OsStr::new("/opt/homebrew/bin")),
        ) {
            return found.to_string_lossy().into_owned();
        }
    }
    name.to_owned()
}

/// The path a resolved program is recorded at on its `ToolInfo`: the program itself where it was
/// resolved to an absolute path, `None` where resolution fell through to the bare name (the tool
/// was found in none of the places searched, which is what `absent` is told from).
fn resolved_path(program: &str) -> Option<String> {
    Path::new(program).is_absolute().then(|| program.to_owned())
}

/// The `<rel>` file under the newest version directory in `base` (`bin/<name>` under an nvm
/// version directory, `bin/codex` under a standalone release): versions are compared as dotted
/// numbers (`version_key`), not as strings, so `0.177.4-…` beats `0.99.0-…` as `v24` beats `v9`.
/// `None` where `base` cannot be read or no version directory holds the file.
fn newest_version_bin(base: &Path, rel: &str) -> Option<PathBuf> {
    let mut found: Vec<(Vec<u64>, String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(base).ok()? {
        let Ok(entry) = entry else { continue };
        let candidate = entry.path().join(rel);
        if candidate.is_file() {
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            found.push((version_key(&dir_name), dir_name, candidate));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    found.into_iter().next().map(|(_, _, candidate)| candidate)
}

/// The dotted-number version a version directory is named for: `v24.3.0` is `[24, 3, 0]`,
/// `0.177.4-x86_64-unknown-linux-musl` is `[0, 177, 4]`. A component that does not start with a
/// digit counts 0, so a stray name sorts below every real version.
fn version_key(dir_name: &str) -> Vec<u64> {
    let rest = dir_name.strip_prefix('v').unwrap_or(dir_name);
    let version = rest.split('-').next().unwrap_or(rest);
    version
        .split('.')
        .map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().unwrap_or(0)
        })
        .collect()
}

/// `<name>` under an nvm install in `home`: `~/.nvm/versions/node/*/bin/<name>`, newest first.
fn find_in_nvm_bins(home: &Path, name: &str) -> Option<PathBuf> {
    newest_version_bin(&home.join(".nvm/versions/node"), &format!("bin/{name}"))
}

/// The standalone `codex` in `home`: `~/.codex/packages/standalone/current/bin/codex` where that
/// file is there (the `current` symlink to the release in use), else the newest release's
/// `bin/codex` under `releases/`.
fn find_codex_standalone(home: &Path) -> Option<PathBuf> {
    let current = home.join(".codex/packages/standalone/current/bin/codex");
    if current.is_file() {
        return Some(current);
    }
    newest_version_bin(
        &home.join(".codex/packages/standalone/releases"),
        "bin/codex",
    )
}

/// Where `tmux` is run from, given the `PATH` in effect and the directories to fall back on: an
/// executable named `tmux` on that `PATH` first, else an executable in one of `fallback_dirs` in
/// their order. The lookup is `gate::find_executable_on_path` -- the one `agy_program` above and
/// the cort lookup (`gate::cort_program`, as `fleet_afk` runs it) already share -- asked a second
/// time with the fallback directories as its `PATH`, so no second lookup is invented here. A
/// push, an ssh command or a launchd service on macOS often has no Homebrew directory on its
/// `PATH` (where a terminal does), so there the fallback directories are the Homebrew ones and
/// tmux is still found; on Linux the caller names `/usr/local/bin`. Nowhere at all, the bare
/// name is run, and the
/// runner's not-found is told as not told by its caller. No socket is named anywhere here: the
/// program, found wherever it is, asks tmux's default server (in `$TMUX_TMPDIR` where the
/// collecting process has one) exactly as the bare name on the `PATH` did.
pub(crate) fn tmux_program(path: Option<&std::ffi::OsStr>, fallback_dirs: &[&Path]) -> String {
    if let Some(found) = crate::gate::find_executable_on_path("tmux", path) {
        return found.to_string_lossy().into_owned();
    }
    if let Ok(fallback) = std::env::join_paths(fallback_dirs.iter().map(|d| d.to_path_buf())) {
        if let Some(found) =
            crate::gate::find_executable_on_path("tmux", Some(fallback.as_os_str()))
        {
            return found.to_string_lossy().into_owned();
        }
    }
    "tmux".to_owned()
}

/// The tools report, with the runner and the home injected so a test decides what the probes see
/// without touching the PATH, the developer's real binaries, or its real config files.
///
/// Every subprocess takes at most what is left of `budget`, shared over all of them together: the
/// codex, turso and wrangler version probes in order, then the codex login probe, and `agy`'s
/// version probe last of all -- so a hung `agy` cannot use up the budget the codex login probe
/// needs and turn a codex cell that is right today into `?`. A probe
/// past its share fails as `None` where it stands; no probe's failure stops the rest. A login probe
/// runs only where that tool's version probe produced a version: a binary whose version could not
/// be read is not asked about its login either. No `PATH` is consulted here: every tool is looked
/// for under `home` only (`tool_program` for codex/turso/wrangler, `agy_program` for `agy`), else
/// the bare name -- the runner decides what that finds.
pub fn collect_tools_with(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    home: Option<&Path>,
    now: u64,
    budget: Duration,
) -> Tools {
    collect_tools_with_program_path(runner, home, None, None, now, budget)
}

/// `collect_tools_with` with the `PATH` in effect given, searched first for every tool
/// (`tool_program`; `agy` keeps its own `agy_program`): where that `PATH` names an executable,
/// it is the program run, ahead of every directory under `home`. `xdg_config_home` is the
/// `XDG_CONFIG_HOME` in effect, given as it stands: wrangler's login probe takes it only where
/// it is absolute (see `wrangler_config_path`); `collect_tools_with` gives none, so its
/// wrangler probe reads under `home` alone, as its tests are written.
pub(crate) fn collect_tools_with_program_path(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    home: Option<&Path>,
    path: Option<std::ffi::OsString>,
    xdg_config_home: Option<&Path>,
    now: u64,
    budget: Duration,
) -> Tools {
    let began = Instant::now();
    let remaining = || budget.saturating_sub(began.elapsed());
    // Resolved once per tool and shared by its version and login probes (see `tool_program`):
    // a bare name under an ssh collector's PATH is the false `absent` of issue #11.
    let codex_program = tool_program("codex", path.as_deref(), home);
    let turso_program = tool_program("turso", path.as_deref(), home);
    let wrangler_program = tool_program("wrangler", path.as_deref(), home);
    let codex_version = version_of(runner, &codex_program, remaining());
    let turso_version = version_of(runner, &turso_program, remaining());
    let wrangler_version = version_of(runner, &wrangler_program, remaining());
    // The codex login probe runs before `agy`'s version probe: `agy` is last, so a probe of it
    // that hangs eats only what is left after every other tool's answer is already told.
    let codex_logged_in = if codex_version.as_ref().is_some_and(Option::is_some) {
        codex_logged_in(runner, &codex_program, remaining())
    } else {
        None
    };
    let claude_program = tool_program("claude", path.as_deref(), home);
    let claude_path = resolved_path(&claude_program);
    let agy_program = agy_program(path.as_deref(), home);
    let agy_version = version_of(runner, &agy_program, remaining());

    let codex = codex_version.map(|version| ToolInfo {
        version,
        path: resolved_path(&codex_program),
        logged_in: codex_logged_in,
        login_expires_at: None,
        login_probe: None,
    });
    let turso = turso_version.map(|version| {
        let (logged_in, login_expires_at) = if version.is_some() {
            turso_login(home, now)
        } else {
            (None, None)
        };
        ToolInfo {
            version,
            path: resolved_path(&turso_program),
            logged_in,
            login_expires_at,
            login_probe: None,
        }
    });
    let wrangler = wrangler_version.map(|version| {
        let (logged_in, login_expires_at) = if version.is_some() {
            wrangler_login(home, xdg_config_home)
        } else {
            (None, None)
        };
        ToolInfo {
            version,
            path: resolved_path(&wrangler_program),
            logged_in,
            login_expires_at,
            login_probe: None,
        }
    });
    let claude = claude_path.map(|path| ToolInfo {
        version: installed_claude_version(Path::new(&path)),
        path: Some(path),
        logged_in: None,
        login_expires_at: None,
        login_probe: None,
    });
    // `agy` has no login probe to ask after its version: `logged_in` stays untold, never a guess.
    let agy = agy_version.map(|version| ToolInfo {
        version,
        path: resolved_path(&agy_program),
        logged_in: None,
        login_expires_at: None,
        login_probe: None,
    });
    Tools {
        codex,
        turso,
        wrangler,
        cort: None,
        agy: Some(agy),
        claude: Some(claude),
    }
}

/// The version of the Claude Code installed at `path`, a link its installer points at
/// `claude/versions/<version>`. That is a file, or on a Mac a link on into an app bundle, so the
/// links are followed one at a time. Another kind of install is unknown.
fn installed_claude_version(path: &Path) -> Option<String> {
    const MAX_LINKS: usize = 8;
    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let dir = path.parent()?;
        let name = path.file_name()?.to_str()?;
        if dir.ends_with("claude/versions") && name.starts_with(|c: char| c.is_ascii_digit()) {
            // a link to a version that is gone tells of none
            return path
                .exists()
                .then(|| printable(name).chars().take(MAX_VERSION_CHARS).collect());
        }
        path = dir.join(std::fs::read_link(&path).ok()?);
    }
    None
}

/// `<program> --version`, bounded: the outer `None` is the binary not being found, `Some(None)` a
/// probe that failed, timed out, exited nonzero, or printed no first line, and `Some(Some(line))`
/// the first line as printed. Stderr is never kept (`run_bounded` drops it).
fn version_of(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    program: &str,
    budget: Duration,
) -> Option<Option<String>> {
    if budget.is_zero() {
        return Some(None);
    }
    match runner(program, &["--version"], budget) {
        BoundedOutcome::NotFound => None,
        BoundedOutcome::Failed => Some(None),
        BoundedOutcome::Ran(status, out) => {
            if !status.success() {
                return Some(None);
            }
            Some(first_line_version(&out))
        }
    }
}

/// The first line of a version probe's stdout: trimmed, made printable, truncated to
/// `MAX_VERSION_CHARS` characters; `None` for an empty first line.
fn first_line_version(out: &str) -> Option<String> {
    let line = out.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    Some(printable(line).chars().take(MAX_VERSION_CHARS).collect())
}

/// The whole of one `--check-ssh` probe: one non-interactive ssh to one host, which asks for
/// each tool the same `--version` its own probe asks (`version_of`). Past it the ssh child and
/// its process group are killed (`run_bounded`): the probe is `timeout`, never a partial answer.
pub(crate) const SSH_CHECK_BUDGET: Duration = Duration::from_secs(20);

/// The tools an ssh check looks for over there, each with the version argument its own probe
/// already uses (`version_of` asks every tool `--version`). A fixed list: nothing from outside
/// this module is ever named in the remote script.
pub(crate) const SSH_CHECK_TOOLS: [(&str, &str); 4] = [
    ("codex", "--version"),
    ("turso", "--version"),
    ("wrangler", "--version"),
    ("agy", "--version"),
];

/// One tool as a host's non-interactive ssh environment reports it: `ok` with the version's
/// first line, `missing` where `command -v` found nothing there, `failed` where it was found
/// but its version command exited nonzero (or told no first line). A path is never kept: the
/// check answers whether the tool can be run over ssh, not where it lives.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SshToolCheck {
    pub status: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// The result of one `--check-ssh` probe of one host, carried in that host's `fleet tools`
/// row under `ssh_check`: `ok` when ssh ran the script to its end (each tool then tells its
/// own status), `unreachable` when ssh itself failed (exit 255, or no ssh to run), and
/// `timeout` when the probe was cut at `SSH_CHECK_BUDGET`. The last two tell no tool at all:
/// an empty `tools`, never a row of guessed `missing`s.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SshCheck {
    pub host: String,
    pub status: &'static str,
    pub tools: std::collections::BTreeMap<String, SshToolCheck>,
}

impl SshCheck {
    /// Whether this probe makes `fleet tools --check-ssh` exit nonzero: the ssh side did not
    /// complete, or some tool over ssh is missing or failed. The row's own red rules
    /// (`tools_row_is_red`) apply on top of this, unchanged.
    pub fn is_red(&self) -> bool {
        self.status != "ok" || self.tools.values().any(|tool| tool.status != "ok")
    }
}

/// What runs on the far side of one `--check-ssh`, as the single command the ssh program is
/// given: a constant script over `SSH_CHECK_TOOLS` alone -- no value from the hosts table, no
/// rc sourced, no login probe, no model asked. It is wrapped `sh -c '…'`, the patrol's own
/// shape (`READY_COMMAND`): the login shells are zsh, which reads the script in single quotes,
/// and the `sh` inside reads its expressions in double quotes, so the script itself holds no
/// single quote. For each tool it prints one `SSH_TOOLS <name> …` line: the first line of
/// `<tool> --version` where `command -v` found it and the command succeeded, `failed` where
/// it exited nonzero, `off-path` for an executable in a known fallback directory, and `missing` otherwise.
/// Wrangler's own log file is off, as in a local probe.
pub fn ssh_check_command() -> String {
    let mut script = String::from(
        "WRANGLER_WRITE_LOGS=false; export WRANGLER_WRITE_LOGS; ssh_tools() { n=$1; v=$2; if command -v \"$n\" >/dev/null 2>&1; then \
         if o=$(\"$n\" \"$v\" 2>/dev/null); then \
         printf \"SSH_TOOLS %s ok %s\\n\" \"$n\" \"$(printf %s \"$o\" | head -n 1)\"; \
         else printf \"SSH_TOOLS %s failed\\n\" \"$n\"; fi; \
         else state=missing; for p in \"$HOME/.local/bin/$n\" \"$HOME/.cargo/bin/$n\" \"$HOME/.turso/$n\" \"$HOME/.nvm/versions/node/\"*/bin/\"$n\" \"$HOME/.codex/packages/standalone/current/bin/$n\" \"/opt/homebrew/bin/$n\"; do \
         if test -f \"$p\" && test -x \"$p\"; then state=off-path; break; fi; done; \
         printf \"SSH_TOOLS %s %s\\n\" \"$n\" \"$state\"; fi; };",
    );
    for (name, version_arg) in SSH_CHECK_TOOLS {
        script.push_str(&format!(" ssh_tools {name} {version_arg};"));
    }
    // the calls above end in `;` like a finished script's; the last one needs none
    script.pop();
    format!("sh -c '{script}'")
}

/// Read one ssh check's output: its `SSH_TOOLS <name> …` lines, one per tool of
/// `SSH_CHECK_TOOLS`. A tool with no well-formed line is `missing` -- the script prints a
/// line for every tool it ran, so none there means the tool was not found or the line was
/// not the script's. Anything else on a line is ignored, and a version is kept the way a
/// local probe keeps one (`first_line_version`: trimmed, printable, capped). An `ok` that
/// told no version is a `failed`: found, but its version command told nothing usable.
pub fn parse_ssh_check_output(out: &str) -> std::collections::BTreeMap<String, SshToolCheck> {
    let mut tools: std::collections::BTreeMap<String, SshToolCheck> = SSH_CHECK_TOOLS
        .iter()
        .map(|(name, _)| {
            (
                (*name).to_owned(),
                SshToolCheck {
                    status: "missing",
                    version: None,
                },
            )
        })
        .collect();
    for line in out.lines() {
        let Some(rest) = line.trim_end().strip_prefix("SSH_TOOLS ") else {
            continue;
        };
        let Some((name, told)) = rest.split_once(' ') else {
            continue;
        };
        if !SSH_CHECK_TOOLS.iter().any(|(known, _)| *known == name) {
            continue;
        }
        let check = match told {
            "off-path" => SshToolCheck {
                status: "off-path",
                version: None,
            },
            "missing" => SshToolCheck {
                status: "missing",
                version: None,
            },
            "failed" => SshToolCheck {
                status: "failed",
                version: None,
            },
            "ok" => SshToolCheck {
                status: "failed",
                version: None,
            },
            _ => match told.strip_prefix("ok ") {
                Some(version) => match first_line_version(version) {
                    Some(version) => SshToolCheck {
                        status: "ok",
                        version: Some(version),
                    },
                    None => SshToolCheck {
                        status: "failed",
                        version: None,
                    },
                },
                None => continue,
            },
        };
        tools.insert(name.to_owned(), check);
    }
    tools
}

/// One `--check-ssh` probe of `host` at its hosts-table address `ssh`, through `runner` (the
/// bounded runner `collect_tools_with` takes, here asked to run `program`): the patrol's own
/// ssh argv (`fleet_patrol::ssh_argv`, the destination and port as the table tells them) with
/// `ssh_check_command` as its one command, taking at most `budget` for the whole probe. An
/// address the patrol's rule refuses never reaches a runner: it is `unreachable`, as is ssh
/// exiting nonzero for its own reasons (255: cannot connect, cannot authenticate) -- the
/// script ends in a `printf`, so a completed run is exit 0 and its output is read line by
/// line. `Failed` from the runner is the probe cut at its bound: `timeout`.
pub fn ssh_check_with_runner(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    program: &str,
    host: &str,
    ssh: &str,
    budget: Duration,
) -> SshCheck {
    let unreachable = SshCheck {
        host: host.to_owned(),
        status: "unreachable",
        tools: std::collections::BTreeMap::new(),
    };
    let Ok(argv) = crate::fleet_patrol::ssh_argv(ssh, &ssh_check_command()) else {
        return unreachable;
    };
    let arg_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    match runner(program, &arg_refs, budget) {
        BoundedOutcome::Ran(status, out) if status.success() => SshCheck {
            host: host.to_owned(),
            status: "ok",
            tools: parse_ssh_check_output(&out),
        },
        BoundedOutcome::Ran(_, _) | BoundedOutcome::NotFound => unreachable,
        BoundedOutcome::Failed => SshCheck {
            status: "timeout",
            ..unreachable
        },
    }
}

/// The ssh program a check runs: the tests' seam (`CLAUDECAT_SSH_PROGRAM`, the patrol's own,
/// only under the tests' gate), else the `ssh` on this process's PATH.
pub(crate) fn ssh_program() -> String {
    if std::env::var("CLAUDECAT_TEST_SEAMS").as_deref() == Ok("1") {
        if let Ok(program) = std::env::var("CLAUDECAT_SSH_PROGRAM") {
            if !program.is_empty() {
                return program;
            }
        }
    }
    "ssh".to_owned()
}

/// `ssh_check_with_runner` on the real bounded runner, within `budget`: the one ssh a
/// `fleet tools --check-ssh` of one host makes.
pub fn check_ssh(host: &str, ssh: &str, budget: Duration) -> SshCheck {
    ssh_check_with_runner(
        &|program, args, budget| run_bounded(program, args, budget),
        &ssh_program(),
        host,
        ssh,
        budget,
    )
}

/// `codex login status` on the resolved `program` (the same one its version probe ran), bounded,
/// its output discarded whole: logged in is exiting successfully. Anything else -- not there any
/// more, failed to start, out of budget -- is unknown.
fn codex_logged_in(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    program: &str,
    budget: Duration,
) -> Option<bool> {
    if budget.is_zero() {
        return None;
    }
    match runner(program, &["login", "status"], budget) {
        BoundedOutcome::Ran(status, _) => Some(status.success()),
        BoundedOutcome::NotFound | BoundedOutcome::Failed => None,
    }
}

/// Turso's login, from its settings file alone: no subprocess, no network. Presence decides the
/// bool: a readable file with a non-empty string `token` is `Some(true)` logged in, regardless
/// of `exp`. Only the `token` string is taken, and only to read the `exp` of its JWT payload as an
/// informational date (kept even when past, `None` when undecodable); the token itself never
/// leaves this function. Acceptance does not follow JWT exp: 2026-12-08 ssh probes found four
/// machines whose token `exp` was up to a month past yet `turso db list` still exited 0, so the
/// bool tracks presence and the date is informational only. The choices where the file cannot
/// answer are deliberate, and they lean to unknown: a missing or unreadable file, invalid JSON,
/// or a non-string `token` are all `None` (unknown). `Some(false)` is said only where the file
/// was read and there is no token in it to be logged in with (absent, empty, or whitespace).
fn turso_login(home: Option<&Path>, _now: u64) -> (Option<bool>, Option<String>) {
    let Some(home) = home else {
        return (None, None);
    };
    let path = home.join(".config/turso/settings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (None, None);
    };
    let Ok(settings) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (None, None);
    };
    let token = match settings.get("token") {
        None => return (Some(false), None),
        Some(serde_json::Value::String(s)) if s.trim().is_empty() => return (Some(false), None),
        Some(serde_json::Value::String(s)) => s,
        Some(_) => return (None, None),
    };
    let login_expires_at = jwt_exp(token).map(crate::fleet::rfc3339_utc);
    (Some(true), login_expires_at)
}

/// The `exp` claim of a JWT, decoded by hand: base64url-decode the middle segment (no signature
/// check -- this reads a date out of the machine's own token, it does not authenticate anyone),
/// parse it as JSON, and take a numeric `exp`. Anything else is `None`.
fn jwt_exp(token: &str) -> Option<u64> {
    let payload = token.trim().split('.').nth(1)?;
    let bytes = base64url_decode(payload)?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let exp = claims.get("exp")?;
    if let Some(n) = exp.as_u64() {
        return Some(n);
    }
    let n = exp.as_f64()?;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let valid = n.is_finite() && n >= 0.0 && n <= u64::MAX as f64;
    valid.then_some(n as u64)
}

/// Base64url (`-` and `_`, padding optional), decoded by hand so this crate gains no dependency for
/// one token. `None` for anything outside the alphabet, a `=` that is not trailing padding, or a
/// length that cannot be whole bytes.
fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let stripped = input.trim_end_matches('=');
    if stripped.len() % 4 == 1 {
        return None;
    }
    let value = |c: char| -> Option<u32> {
        match c {
            'A'..='Z' => Some(u32::from(c) - u32::from('A')),
            'a'..='z' => Some(u32::from(c) - u32::from('a') + 26),
            '0'..='9' => Some(u32::from(c) - u32::from('0') + 52),
            '-' => Some(62),
            '_' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(stripped.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for c in stripped.chars() {
        acc = (acc << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            #[allow(clippy::cast_possible_truncation)]
            out.push((acc >> bits) as u8);
            if bits > 0 {
                acc &= (1u32 << bits) - 1;
            } else {
                acc = 0;
            }
        }
    }
    Some(out)
}

/// Where wrangler's config file is read from, in wrangler's own order (`getGlobalConfigPath`):
/// `~/.wrangler` where that is a directory -- then there alone, a login file or not -- else
/// `.wrangler` under an absolute `xdg_config_home`, else under the platform's config directory
/// (`~/.config` on Linux, `~/Library/Preferences` on macOS; wrangler's xdg-app-paths takes
/// `XDG_CONFIG_HOME` on both). A relative `xdg_config_home` is ignored -- it names no place
/// this collector can tell a config from. `None` where no place can be named.
fn wrangler_config_path(
    home: Option<&Path>,
    xdg_config_home: Option<&Path>,
    platform: Platform,
) -> Option<PathBuf> {
    let legacy = home.map(|h| h.join(".wrangler")).filter(|dir| dir.is_dir());
    let dir = match (legacy, xdg_config_home.filter(|p| p.is_absolute())) {
        (Some(dir), _) => dir,
        (None, Some(xdg)) => xdg.join(".wrangler"),
        (None, None) => home?.join(platform.config_dir()).join(".wrangler"),
    };
    Some(dir.join("config/default.toml"))
}

/// Wrangler's login, from its config file alone: no subprocess, no network. Logged in is a
/// `refresh_token` key holding a nonempty value; only that bool and the `expiration_time` string
/// (quotes trimmed) are kept -- the token's value itself is read, checked for emptiness, and
/// dropped. A present file with no `refresh_token` (or an empty one) is `Some(false)`. A file
/// that is missing or cannot be read -- as UTF-8 or at all -- is unknown, as turso's probe tells
/// a missing file: wrangler being installed says nothing of where its config lives, so a missing
/// file at the one place looked cannot tell logged-out from configured elsewhere.
fn wrangler_login(
    home: Option<&Path>,
    xdg_config_home: Option<&Path>,
) -> (Option<bool>, Option<String>) {
    match wrangler_config_path(home, xdg_config_home, Platform::current()) {
        Some(path) => read_wrangler_login(&path),
        None => (None, None),
    }
}

/// `wrangler_login` of the one file.
fn read_wrangler_login(path: &Path) -> (Option<bool>, Option<String>) {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return (None, None),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return (None, None);
    };
    let mut refresh: Option<String> = None;
    let mut expires: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches(['"', '\'']);
        let value = unquote(value.trim());
        match key {
            "refresh_token" => refresh = Some(value.to_owned()),
            "expiration_time" => expires = Some(printable(value)),
            _ => {}
        }
    }
    let logged_in = Some(refresh.is_some_and(|v| !v.trim().is_empty()));
    (logged_in, expires.filter(|v| !v.trim().is_empty()))
}

/// A TOML string value with its surrounding quotes (single or double) trimmed; anything else as it
/// stands.
fn unquote(value: &str) -> &str {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = value.strip_prefix(quote) {
            if let Some(inner) = rest.strip_suffix(quote) {
                return inner;
            }
        }
    }
    value
}

/// What one `wrangler whoami` may take, apart from every other probe's budget. Long on
/// purpose: killed midway, the refresh token it has just been issued can be lost. Wrangler gives
/// its own token request up after 30 s (`TOKEN_REQUEST_TIMEOUT_MS`), so past that, and its
/// start, the new token is written or there is none.
pub(crate) const LOGIN_PROBE_BUDGET: Duration = Duration::from_secs(45);
/// How long one answer -- valid, invalid or cannot tell -- stands before wrangler is asked again.
const LOGIN_PROBE_EVERY_SECS: u64 = 24 * 60 * 60;
const PROBE_SHELL: &str = "/bin/sh";
/// The script of one `whoami`: in home (`$1`), with the `PATH` wrangler's own directory leads
/// (`$2`), without the variables that would answer for another login than the file's (API
/// credentials, another profile, another API), stderr with stdout as wrangler says its
/// failures there. Its debug lines are asked for, as they alone tell the HTTP status of a failed
/// refresh, and its own log file is off: that would keep the email on disk. Nothing from a file
/// or Turso is in the script itself.
const PROBE_SCRIPT: &str = "cd \"$1\" || exit 1; PATH=\"$2\"; export PATH; \
    unset CLOUDFLARE_API_TOKEN CLOUDFLARE_API_KEY CLOUDFLARE_EMAIL CF_API_TOKEN CF_API_KEY \
    CF_EMAIL CLOUDFLARE_AUTH_PROFILE CLOUDFLARE_API_BASE_URL CF_API_BASE_URL; \
    WRANGLER_WRITE_LOGS=false; WRANGLER_LOG=debug; export WRANGLER_WRITE_LOGS WRANGLER_LOG; \
    exec \"$3\" whoami 2>&1";

fn wrangler_probe_args(home: &Path, path: &std::ffi::OsStr, program: &str) -> Vec<String> {
    [
        "-c",
        PROBE_SCRIPT,
        "sh",
        &home.to_string_lossy(),
        &path.to_string_lossy(),
        program,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// What a `whoami` run says of the login, from wrangler 4.173.1's own words alone (compared
/// with every run of whitespace as one space, as wrangler wraps its errors). Invalid only
/// where it says there is no login, or the auth server itself refused the refresh token (HTTP
/// 400 or 401): wrangler has the same words for a refresh that met a 5xx or a challenge page,
/// which says nothing of the login. An auth server that could not be reached, a timeout, a
/// start that failed and any other words are unknown too.
/// The output holds the account's email: it is read here and dropped.
fn whoami_result(outcome: &BoundedOutcome) -> ProbeResult {
    let BoundedOutcome::Ran(status, out) = outcome else {
        return ProbeResult::Unknown;
    };
    let said = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let says = |words: &str| said.contains(words);
    let refresh_failed = says("Your auth token has expired and could not be refreshed, and the environment is non-interactive.");
    let no_login = says("You are not authenticated. Please run `wrangler login`.")
        || says("Could not authenticate because no credentials were found");
    // the debug line of a token request that was answered, but not with success
    let answered = said.split("Failed to fetch auth token: ").nth(1);
    let refused = answered.map(|rest| rest.starts_with("400") || rest.starts_with("401"));
    if refresh_failed || no_login {
        match refused {
            Some(true) => ProbeResult::Invalid,
            None if !refresh_failed => ProbeResult::Invalid,
            _ => ProbeResult::Unknown,
        }
    } else if status.success() && says("You are logged in with ") {
        ProbeResult::Valid
    } else {
        ProbeResult::Unknown
    }
}

/// The last answer as kept in the data directory: when (unix seconds) and what, and the login
/// file it was about, with that file's modification time before wrangler was started.
#[derive(Serialize, Deserialize)]
struct KeptProbe {
    at: u64,
    result: ProbeResult,
    login: PathBuf,
    written: Option<u64>,
}

/// When a file was last written, in unix nanoseconds: a login in the same second as a probe is
/// still another one.
fn written_nanos(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

/// The kept answer, where it still counts: about this very login file, asked within the last day
/// (one from the future is a changed clock and does not count), and not an `invalid` of a file
/// written since wrangler was started -- the owner has logged in. A `valid` outlives a newer
/// file, as asking renews the file.
fn cached_wrangler_probe(state: &Path, login: &Path, now: u64) -> Option<LoginProbe> {
    let kept: KeptProbe = serde_json::from_slice(&std::fs::read(state).ok()?).ok()?;
    if kept.login != login || now.checked_sub(kept.at)? >= LOGIN_PROBE_EVERY_SECS {
        return None;
    }
    if kept.result == ProbeResult::Invalid && written_nanos(login) != kept.written {
        return None;
    }
    Some(LoginProbe {
        at: crate::fleet::rfc3339_utc(kept.at),
        result: kept.result,
    })
}

/// What the probe is run from, so a test decides every one of them.
struct ProbeSetup<'a> {
    home: &'a Path,
    xdg_config_home: Option<&'a Path>,
    path: Option<&'a std::ffi::OsStr>,
    state: &'a Path,
    platform: Platform,
}

/// Ask wrangler about its login where the file cannot say: it holds a refresh token, its
/// access token's time is past, and no answer of the last day stands. The attempt is written
/// down (as unknown) before wrangler is started and nothing is started where it cannot be, so
/// no failure makes it run twice a day.
fn probe_wrangler_login_with(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    setup: &ProbeSetup,
    now: u64,
) {
    let Some(login) = wrangler_config_path(Some(setup.home), setup.xdg_config_home, setup.platform)
    else {
        return;
    };
    let (Some(true), Some(expires)) = read_wrangler_login(&login) else {
        return;
    };
    if !crate::fleet_wrangler::expires_at(&expires).is_some_and(|at| at <= now)
        || cached_wrangler_probe(setup.state, &login, now).is_some()
    {
        return;
    }
    let program = tool_program("wrangler", setup.path, Some(setup.home));
    if !Path::new(&program).is_absolute() {
        return;
    }
    // Two pushes at once ask once. The data directory may not be there yet.
    if let Some(dir) = setup.state.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
    }
    let Ok(Some(_lock)) = crate::fleet_ensure::take_lock(&setup.state.with_extension("lock"))
    else {
        return;
    };
    if cached_wrangler_probe(setup.state, &login, now).is_some() {
        return;
    }
    let written = written_nanos(&login);
    let keep = |result: ProbeResult| {
        let kept = KeptProbe {
            at: now,
            result,
            login: login.clone(),
            written,
        };
        serde_json::to_string(&kept)
            .ok()
            .and_then(|text| crate::data_dir::write_atomic(setup.state, &text).ok())
    };
    if keep(ProbeResult::Unknown).is_none() {
        return;
    }
    let path = path_for_program(&program, setup.path);
    let args = wrangler_probe_args(setup.home, &path, &program);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let _ = keep(whoami_result(&runner(
        PROBE_SHELL,
        &args,
        LOGIN_PROBE_BUDGET,
    )));
}

fn probe_state_path() -> PathBuf {
    crate::data_dir::data_dir().join("wrangler-login-probe.json")
}

/// This process's home, where it is absolute.
fn absolute_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// `probe_wrangler_login_with` on this machine, for `fleet push` to run before it collects:
/// outside collecting's deadline, so it takes nothing from any other probe. It goes to the
/// network and may rewrite wrangler's login file (the refreshed token).
pub(crate) fn probe_wrangler_login() {
    // a fixture's `/proc`: the collector tells no tools, so none are asked
    if std::env::var_os("CLAUDECAT_PROC_ROOT").is_some() {
        return;
    }
    let Some(home) = absolute_home() else {
        return;
    };
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let path = std::env::var_os("PATH");
    probe_wrangler_login_with(
        &|program, args, budget| run_bounded(program, args, budget),
        &ProbeSetup {
            home: &home,
            xdg_config_home: xdg.as_deref(),
            path: path.as_deref(),
            state: &probe_state_path(),
            platform: Platform::current(),
        },
        crate::gate::unix_now(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::process::Command;

    const NOW: u64 = 1_700_000_000;

    /// What a fake probe answers: there, ran (exit success and its stdout), or failed to run.
    #[derive(Clone)]
    enum Fake {
        Ran(bool, String),
        Failed,
    }

    fn status_of(success: bool) -> std::process::ExitStatus {
        Command::new(if success { "true" } else { "false" })
            .status()
            .unwrap()
    }

    /// A runner that answers `"<program> <args…>"` from `map`, and `NotFound` for anything the map
    /// does not name: the binary is absent unless the test put it there.
    fn fake_runner(
        map: HashMap<&'static str, Fake>,
    ) -> impl Fn(&str, &[&str], Duration) -> BoundedOutcome {
        move |program, args, _budget| {
            let key = format!("{program} {}", args.join(" "));
            match map.get(key.as_str()) {
                Some(Fake::Ran(success, out)) => {
                    BoundedOutcome::Ran(status_of(*success), out.clone())
                }
                Some(Fake::Failed) => BoundedOutcome::Failed,
                None => BoundedOutcome::NotFound,
            }
        }
    }

    fn tools_with(map: HashMap<&'static str, Fake>, home: Option<&Path>) -> Tools {
        collect_tools_with(&fake_runner(map), home, NOW, Duration::from_secs(4))
    }

    fn b64url_encode(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            #[allow(clippy::cast_possible_truncation)]
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[(n >> 6) as usize & 63] as char);
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[n as usize & 63] as char);
            }
        }
        out
    }

    /// A JWT-shaped token whose payload claims `exp`, with a signature segment no real token would
    /// hide: the string a leak would be caught by.
    fn fake_jwt(exp: u64) -> String {
        let header = b64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = b64url_encode(format!(r#"{{"sub":"fleet-test","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.supersecrettokenvalue")
    }

    fn turso_home(settings: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".config/turso");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.json"), settings).unwrap();
        home
    }

    fn wrangler_home(toml: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        if let Some(toml) = toml {
            let dir = home
                .path()
                .join(Platform::current().config_dir())
                .join(".wrangler/config");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("default.toml"), toml).unwrap();
        }
        home
    }

    #[test]
    fn a_missing_binary_is_absent_and_a_failed_probe_is_unknown() {
        let tools = tools_with(HashMap::new(), None);
        assert_eq!(
            tools.codex, None,
            "not found is absent, in the outer Option"
        );
        assert_eq!(tools.turso, None);
        assert_eq!(tools.wrangler, None);
        assert_eq!(
            tools.agy,
            Some(None),
            "agy told, and not there: the inner None, where a build before it told nothing"
        );
        assert_eq!(tools.claude, Some(None), "claude too");

        let mut map = HashMap::new();
        map.insert("codex --version", Fake::Failed);
        map.insert(
            "turso --version",
            Fake::Ran(false, "turso version v9\n".into()),
        );
        map.insert("wrangler --version", Fake::Ran(true, "\n".into()));
        map.insert("agy --version", Fake::Failed);
        let tools = tools_with(map, None);
        for tool in [&tools.codex, &tools.turso, &tools.wrangler] {
            let info = tool.as_ref().expect("present");
            assert_eq!(info.version, None, "the probe failed, which is not absent");
            assert_eq!(info.logged_in, None, "and no login is asked of it");
            assert_eq!(info.login_expires_at, None);
        }
        let agy = tools
            .agy
            .clone()
            .expect("agy told by this build")
            .expect("present");
        assert_eq!(agy.version, None, "a failed agy probe is not absent");
        assert_eq!(agy.logged_in, None);
        assert_eq!(agy.login_expires_at, None);
    }

    #[test]
    fn the_version_is_the_first_line_trimmed_printable_and_truncated() {
        assert_eq!(
            first_line_version("codex-cli 0.174.0\nextra SECRET\n").as_deref(),
            Some("codex-cli 0.174.0")
        );
        assert_eq!(
            first_line_version("  4.131.2  \n").as_deref(),
            Some("4.131.2")
        );
        assert_eq!(
            first_line_version("\n4.131.2\n"),
            None,
            "the first line, only"
        );
        assert_eq!(first_line_version(""), None);
        let long = format!("{}tail", "v".repeat(60));
        let kept = first_line_version(&long).unwrap();
        assert_eq!(kept.chars().count(), MAX_VERSION_CHARS);
        assert!(!kept.contains("tail"));
        // a control character cannot act on the terminal that shows the row
        assert_eq!(first_line_version("a\tb").as_deref(), Some("a\\u{9}b"));
    }

    #[test]
    fn codex_login_is_its_exit_status_and_its_output_is_discarded() {
        for (success, expected) in [(true, Some(true)), (false, Some(false))] {
            let mut map = HashMap::new();
            map.insert(
                "codex --version",
                Fake::Ran(true, "codex-cli 0.174.0\n".into()),
            );
            map.insert(
                "codex login status",
                Fake::Ran(success, "Logged in with SECRET-OUTPUT\n".into()),
            );
            let tools = tools_with(map, None);
            let codex = tools.codex.clone().unwrap();
            assert_eq!(codex.version.as_deref(), Some("codex-cli 0.174.0"));
            assert_eq!(codex.logged_in, expected);
            assert_eq!(codex.login_expires_at, None);
            let json = serde_json::to_string(&tools).unwrap();
            assert!(!json.contains("SECRET-OUTPUT"), "{json}");
        }
        // a version that could not be read asks nothing of the login probe
        let mut map = HashMap::new();
        map.insert(
            "codex --version",
            Fake::Ran(false, "codex-cli 0.174.0\n".into()),
        );
        map.insert("codex login status", Fake::Ran(true, String::new()));
        let tools = tools_with(map, None);
        assert_eq!(tools.codex.unwrap().logged_in, None);
    }

    #[test]
    fn a_timed_out_version_probe_is_unknown_and_returns_promptly() {
        let began = Instant::now();
        match run_bounded("sleep", &["30"], Duration::from_millis(50)) {
            BoundedOutcome::Failed => {}
            other => panic!("a timeout is Failed: {other:?}"),
        }
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        // through the collector too: a failed probe is a present tool that told no version
        let mut map = HashMap::new();
        map.insert("turso --version", Fake::Failed);
        let tools = tools_with(map, None);
        assert_eq!(tools.turso.unwrap().version, None);
    }

    #[test]
    fn an_exhausted_budget_starts_no_probe_at_all() {
        let tools = collect_tools_with(
            &|_, _, _| panic!("no probe may run without budget"),
            None,
            NOW,
            Duration::ZERO,
        );
        for tool in [tools.codex, tools.turso, tools.wrangler] {
            assert_eq!(
                tool,
                Some(ToolInfo {
                    version: None,
                    path: None,
                    logged_in: None,
                    login_expires_at: None,
                    login_probe: None,
                }),
                "not probed is unknown, not absent"
            );
        }
        assert_eq!(
            tools.agy,
            Some(Some(ToolInfo {
                version: None,
                path: None,
                logged_in: None,
                login_expires_at: None,
                login_probe: None,
            })),
            "agy too is told, and unknown rather than absent"
        );
    }

    #[test]
    fn a_collect_with_no_time_left_tells_no_tool_absent() {
        // `collect_within(0)` is what a caller whose deadline is spent hands the probes:
        // nothing was asked, so nothing can be told absent -- every tool is present with
        // everything unknown, exactly as a timed-out probe is told.
        let tools = collect_tools_within(Duration::ZERO).unwrap();
        // Resolution still happens with no budget left, so a tool this machine has may carry
        // its resolved path; what no time cannot tell is its version or login, and nothing
        // here is absent. The path, where told, is the absolute resolved one.
        for info in [
            tools.agy.clone().unwrap().expect("agy present"),
            tools.codex.clone().expect("codex present"),
            tools.turso.clone().expect("turso present"),
            tools.wrangler.clone().expect("wrangler present"),
        ] {
            assert_eq!(info.version, None, "{info:?}");
            assert_eq!(info.logged_in, None, "{info:?}");
            assert_eq!(info.login_expires_at, None, "{info:?}");
            assert!(
                info.path
                    .as_deref()
                    .is_none_or(|p| Path::new(p).is_absolute()),
                "out of time is cannot-be-told, never not installed: {info:?}"
            );
        }
    }

    #[test]
    fn turso_login_tracks_presence_not_its_exp() {
        let mut map = HashMap::new();
        map.insert(
            "turso --version",
            Fake::Ran(true, "turso version v1.0.32\n".into()),
        );

        // presence decides the bool, whatever the exp: a future exp and one already past
        // (before NOW) are both logged in, and the date is told either way
        for (exp, logged_in) in [
            (1_800_000_000u64, Some(true)),
            (1_600_000_000u64, Some(true)),
        ] {
            let token = fake_jwt(exp);
            let home = turso_home(&format!(r#"{{"token":"{token}"}}"#));
            let tools = tools_with(map.clone(), Some(home.path()));
            let turso = tools.turso.clone().unwrap();
            assert_eq!(turso.version.as_deref(), Some("turso version v1.0.32"));
            assert_eq!(turso.logged_in, logged_in, "exp {exp}");
            assert_eq!(
                turso.login_expires_at.as_deref(),
                Some(crate::fleet::rfc3339_utc(exp).as_str())
            );
            let json = serde_json::to_string(&tools).unwrap();
            assert!(
                !json.contains("supersecrettokenvalue"),
                "the token never leaves: {json}"
            );
            assert!(!json.contains(&token), "{json}");
        }

        // read, but no token in it: logged out, which is a thing the file does tell;
        // an empty or whitespace-only token is no token either
        for settings in [r#"{"other":1}"#, r#"{"token":""}"#, r#"{"token":"   "}"#] {
            let home = turso_home(settings);
            let turso = tools_with(map.clone(), Some(home.path())).turso.unwrap();
            assert_eq!(turso.logged_in, Some(false), "{settings}");
            assert_eq!(turso.login_expires_at, None, "{settings}");
        }

        // a token present but undecodable, or not JWT-shaped at all: present, so logged in,
        // with no date to tell
        for settings in [
            r#"{"token":"not-a-jwt"}"#.to_owned(),
            format!(
                r#"{{"token":"{}.{}.sig"}}"#,
                b64url_encode(b"{}"),
                b64url_encode(b"not json")
            ),
            format!(
                r#"{{"token":"{}.not*base64url.sig"}}"#,
                b64url_encode(b"{}")
            ),
        ] {
            let home = turso_home(&settings);
            let tools = tools_with(map.clone(), Some(home.path()));
            let turso = tools.turso.clone().unwrap();
            assert_eq!(turso.logged_in, Some(true), "{settings}");
            assert_eq!(turso.login_expires_at, None, "{settings}");
            let json = serde_json::to_string(&tools).unwrap();
            assert!(!json.contains("not-a-jwt"), "{json}");
        }

        // the file itself unreadable as JSON, or the token not a string: unknown
        for settings in ["{not json", r#"{"token":123}"#] {
            let home = turso_home(settings);
            let turso = tools_with(map.clone(), Some(home.path())).turso.unwrap();
            assert_eq!(turso.logged_in, None, "{settings}");
            assert_eq!(turso.login_expires_at, None, "{settings}");
        }

        // no file at all: unknown (the documented choice above), and no home: unknown
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            tools_with(map.clone(), Some(home.path()))
                .turso
                .unwrap()
                .logged_in,
            None
        );
        assert_eq!(tools_with(map, None).turso.unwrap().logged_in, None);
    }

    #[test]
    fn the_jwt_decoder_takes_an_exp_and_nothing_else() {
        assert_eq!(jwt_exp(&fake_jwt(1_800_000_000)), Some(1_800_000_000));
        assert_eq!(jwt_exp("one.two"), None);
        assert_eq!(jwt_exp("a.b.c"), None);
        let no_exp = format!(
            "{}.{}.sig",
            b64url_encode(b"{}"),
            b64url_encode(br#"{"sub":"x"}"#)
        );
        assert_eq!(jwt_exp(&no_exp), None);
        assert_eq!(base64url_decode(""), Some(Vec::new()));
        assert_eq!(base64url_decode("YQ=="), Some(vec![b'a']));
        assert_eq!(base64url_decode("YWI"), Some(vec![b'a', b'b']));
        assert_eq!(base64url_decode("YQ!"), None);
        assert_eq!(base64url_decode("Y"), None);
    }

    #[test]
    fn wrangler_login_is_a_refresh_token_key_and_its_expiration() {
        let mut map = HashMap::new();
        map.insert("wrangler --version", Fake::Ran(true, "4.131.2\n".into()));

        let home = wrangler_home(Some(
            "# OAuth config\nrefresh_token = \"wranglersecretvalue\"\nexpiration_time = \"2027-01-02T03:04:05Z\"\n",
        ));
        let tools = tools_with(map.clone(), Some(home.path()));
        let wrangler = tools.wrangler.clone().unwrap();
        assert_eq!(wrangler.version.as_deref(), Some("4.131.2"));
        assert_eq!(wrangler.logged_in, Some(true));
        assert_eq!(
            wrangler.login_expires_at.as_deref(),
            Some("2027-01-02T03:04:05Z")
        );
        let json = serde_json::to_string(&tools).unwrap();
        assert!(
            !json.contains("wranglersecretvalue"),
            "only the bool and the date leave: {json}"
        );

        // present, but no refresh token: logged out, and the expiry it does tell is kept
        let home = wrangler_home(Some("expiration_time = '2027-01-02T03:04:05Z'\n"));
        let wrangler = tools_with(map.clone(), Some(home.path())).wrangler.unwrap();
        assert_eq!(wrangler.logged_in, Some(false));
        assert_eq!(
            wrangler.login_expires_at.as_deref(),
            Some("2027-01-02T03:04:05Z")
        );

        // an empty refresh token is no login either
        let home = wrangler_home(Some("refresh_token = \"\"\n"));
        assert_eq!(
            tools_with(map.clone(), Some(home.path()))
                .wrangler
                .unwrap()
                .logged_in,
            Some(false)
        );

        // no file at all: unknown, as turso's probe tells it -- a missing config file cannot
        // tell a logged-out wrangler from one whose config lives elsewhere (XDG_CONFIG_HOME)
        let home = wrangler_home(None);
        let wrangler = tools_with(map.clone(), Some(home.path())).wrangler.unwrap();
        assert_eq!(wrangler.logged_in, None);
        assert_eq!(wrangler.login_expires_at, None);

        // no home to read under: unknown
        assert_eq!(tools_with(map, None).wrangler.unwrap().logged_in, None);
    }

    #[test]
    fn unknown_fields_are_absent_from_the_json_absent_tools_are_null() {
        let tools = Tools {
            codex: Some(ToolInfo {
                version: None,
                path: None,
                logged_in: None,
                login_expires_at: None,
                login_probe: None,
            }),
            turso: None,
            wrangler: Some(ToolInfo {
                version: Some("4.131.2".into()),
                path: None,
                logged_in: Some(true),
                login_expires_at: Some("2027-01-02T03:04:05Z".into()),
                login_probe: None,
            }),
            cort: None,
            agy: Some(None),
            claude: Some(None),
        };
        let v = serde_json::to_value(&tools).unwrap();
        assert!(v["claude"].is_null() && v.get("claude").is_some(), "{v}");
        assert_eq!(v["codex"], serde_json::json!({}));
        assert!(v["turso"].is_null(), "{v}");
        assert_eq!(v["wrangler"]["version"], "4.131.2");
        assert_eq!(v["wrangler"]["logged_in"], true);
        assert!(v["agy"].is_null(), "agy told and absent is null: {v}");
        // and it all reads back
        assert_eq!(serde_json::from_value::<Tools>(v).unwrap(), tools);

        // agy not told at all (a build before it): no key here, and none read back
        let untold = Tools {
            cort: None,
            agy: None,
            claude: None,
            ..tools.clone()
        };
        let v = serde_json::to_value(&untold).unwrap();
        assert!(v.get("agy").is_none(), "{v}");
        assert!(v.get("claude").is_none(), "{v}");
        assert_eq!(serde_json::from_value::<Tools>(v.clone()).unwrap(), untold);
        // a row a build before `agy` wrote reads with agy untold, and writes back untold
        let old: Tools =
            serde_json::from_str(r#"{"codex":null,"turso":null,"wrangler":{"version":"4.131.2"}}"#)
                .unwrap();
        assert_eq!(old.agy, None);
        assert!(serde_json::to_value(&old).unwrap().get("agy").is_none());

        // a build before `agy` reads a row of this build: the key is simply not its field
        #[derive(Deserialize)]
        struct ToolsBeforeAgy {
            #[allow(dead_code)]
            codex: Option<ToolInfo>,
            #[allow(dead_code)]
            turso: Option<ToolInfo>,
            wrangler: Option<ToolInfo>,
        }
        let told = Tools {
            cort: None,
            agy: Some(Some(ToolInfo {
                version: Some("1.5.28".into()),
                path: None,
                logged_in: None,
                login_expires_at: None,
                login_probe: None,
            })),
            ..tools
        };
        let v = serde_json::to_value(&told).unwrap();
        assert_eq!(v["agy"], serde_json::json!({"version": "1.5.28"}));
        let before: ToolsBeforeAgy = serde_json::from_value(v).unwrap();
        assert_eq!(before.wrangler.unwrap().version.as_deref(), Some("4.131.2"));
    }

    /// A runner that records every call as `"<program> <args…>"` and answers from `map` by that
    /// string: what a probe ran is what the test decides, without a real binary.
    fn recording_runner(
        map: HashMap<String, Fake>,
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    ) -> impl Fn(&str, &[&str], Duration) -> BoundedOutcome {
        move |program, args, _budget| {
            let key = format!("{program} {}", args.join(" "));
            calls.borrow_mut().push(key.clone());
            match map.get(&key) {
                Some(Fake::Ran(success, out)) => {
                    BoundedOutcome::Ran(status_of(*success), out.clone())
                }
                Some(Fake::Failed) => BoundedOutcome::Failed,
                None => BoundedOutcome::NotFound,
            }
        }
    }

    fn executable(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn agy_is_probed_last_after_the_codex_login_probe_and_no_login_probe_runs_for_it() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut map: HashMap<String, Fake> = HashMap::new();
        for (key, out) in [
            ("codex --version", "codex-cli 0.174.0\n"),
            ("turso --version", "turso version v1.0.32\n"),
            ("wrangler --version", "4.131.2\n"),
            ("agy --version", "1.5.28\nSECRET-OUTPUT\n"),
            ("codex login status", ""),
        ] {
            let success = key != "codex login status";
            map.insert(key.to_owned(), Fake::Ran(success, out.into()));
        }
        let tools = collect_tools_with(
            &recording_runner(map, std::rc::Rc::clone(&calls)),
            None,
            NOW,
            Duration::from_secs(4),
        );
        assert_eq!(
            *calls.borrow(),
            [
                "codex --version",
                "turso --version",
                "wrangler --version",
                "codex login status",
                "agy --version",
            ],
            "agy's version probe is last of all, after the codex login probe, and the only agy \
             call there is: no login probe is ever run for it (agy -p runs a model)"
        );
        let agy = tools.agy.clone().unwrap().unwrap();
        assert_eq!(agy.version.as_deref(), Some("1.5.28"));
        assert_eq!(
            agy.logged_in, None,
            "agy's login is left out, never guessed"
        );
        let v = serde_json::to_value(&tools).unwrap();
        assert_eq!(v["agy"], serde_json::json!({"version": "1.5.28"}), "{v}");
        assert!(!serde_json::to_string(&tools)
            .unwrap()
            .contains("SECRET-OUTPUT"));
    }

    #[test]
    fn the_claude_version_is_read_from_its_install_and_claude_is_never_run() {
        let home = tempfile::tempdir().unwrap();
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let collect = || {
            collect_tools_with(
                &recording_runner(HashMap::new(), std::rc::Rc::clone(&calls)),
                Some(home.path()),
                NOW,
                Duration::from_secs(4),
            )
            .claude
            .expect("told by this build")
        };
        assert_eq!(collect(), None, "not installed");

        let installed = home.path().join(".local/share/claude/versions/2.1.358");
        executable(&installed, "#!/bin/sh\n");
        let link = home.path().join(".local/bin/claude");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&installed, &link).unwrap();
        let claude = collect().expect("installed");
        assert_eq!(claude.version.as_deref(), Some("2.1.358"));
        assert_eq!(claude.path.as_deref(), link.to_str());
        assert_eq!(claude.logged_in, None);

        // a Mac's: the version is itself a relative link into an app bundle
        let app = "bundles/2.1.358@2e91/claude.app/Contents/MacOS/claude";
        fs::remove_file(&installed).unwrap();
        std::os::unix::fs::symlink(app, &installed).unwrap();
        assert_eq!(collect().and_then(|c| c.version), None, "its app is gone");
        executable(&installed.parent().unwrap().join(app), "#!/bin/sh\n");
        let version = collect().and_then(|c| c.version);
        assert_eq!(version.as_deref(), Some("2.1.358"));

        // another kind of install is there, its version unknown
        fs::remove_file(&link).unwrap();
        executable(&link, "#!/bin/sh\n");
        assert_eq!(collect().expect("installed").version, None);
        assert!(!calls.borrow().iter().any(|c| c.contains("claude")));
    }

    #[test]
    fn an_agy_found_in_the_local_bin_is_run_from_there() {
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin/agy");
        executable(&local, "#!/bin/sh\necho 1.5.28\n");
        // Answered by the recording fake, as the PATH-first test below: no real binary is
        // run, so no other test forking meanwhile can make the script `Text file busy`.
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut map: HashMap<String, Fake> = HashMap::new();
        map.insert(
            format!("{} --version", local.to_string_lossy()),
            Fake::Ran(true, "1.5.28\n".into()),
        );
        let tools = collect_tools_with(
            &recording_runner(map, std::rc::Rc::clone(&calls)),
            Some(home.path()),
            NOW,
            Duration::from_secs(4),
        );
        assert_eq!(
            *calls.borrow(),
            [
                "codex --version".to_owned(),
                "turso --version".to_owned(),
                "wrangler --version".to_owned(),
                format!("{} --version", local.to_string_lossy()),
            ],
            "no PATH at all here, so ~/.local/bin/agy is the program run, last"
        );
        assert_eq!(
            tools.agy.unwrap().unwrap().version.as_deref(),
            Some("1.5.28")
        );
    }

    #[test]
    fn codex_in_the_local_bin_is_probed_there_for_both_version_and_login() {
        // The ssh-collector shape of issue #11: no `codex` on the PATH in effect, one in
        // `~/.local/bin`. Both probes must run that resolved path, never the bare name --
        // the bare name is what reported every fleet host `absent`.
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin/codex");
        executable(&local, "#!/bin/sh\necho codex-cli 0.177.3\n");
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut map: HashMap<String, Fake> = HashMap::new();
        map.insert(
            format!("{} --version", local.to_string_lossy()),
            Fake::Ran(true, "codex-cli 0.177.3\n".into()),
        );
        map.insert(
            format!("{} login status", local.to_string_lossy()),
            Fake::Ran(true, String::new()),
        );
        let tools = collect_tools_with(
            &recording_runner(map, std::rc::Rc::clone(&calls)),
            Some(home.path()),
            NOW,
            Duration::from_secs(4),
        );
        assert!(
            calls
                .borrow()
                .iter()
                .any(|c| c == &format!("{} --version", local.to_string_lossy())),
            "the version probe runs the resolved path: {:?}",
            calls.borrow()
        );
        assert!(
            calls
                .borrow()
                .iter()
                .any(|c| c == &format!("{} login status", local.to_string_lossy())),
            "the login probe runs the same resolved path: {:?}",
            calls.borrow()
        );
        assert!(
            !calls.borrow().iter().any(|c| c.starts_with("codex ")),
            "no bare-name probe: {:?}",
            calls.borrow()
        );
        let codex = tools.codex.clone().expect("codex present, not absent");
        assert_eq!(codex.version.as_deref(), Some("codex-cli 0.177.3"));
        assert_eq!(codex.logged_in, Some(true));
    }

    #[test]
    fn tool_program_prefers_path_then_local_then_cargo_then_nvm_then_standalone() {
        let home = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let no_path_hit = Some(empty.path().as_os_str());
        let at = |rel: &str| home.path().join(rel);
        // nowhere at all: the bare name, whose not-found the runner tells as absent
        assert_eq!(
            tool_program("codex", no_path_hit, Some(home.path())),
            "codex"
        );
        assert_eq!(
            tool_program("turso", no_path_hit, Some(home.path())),
            "turso"
        );
        assert_eq!(tool_program("codex", None, None), "codex");

        // codex's standalone install, reached only for codex
        let current = at(".codex/packages/standalone/current/bin/codex");
        executable(&current, "#!/bin/sh\necho standalone\n");
        assert_eq!(
            tool_program("codex", no_path_hit, Some(home.path())),
            current.to_string_lossy().into_owned()
        );
        assert_eq!(
            tool_program("turso", no_path_hit, Some(home.path())),
            "turso",
            "the standalone directory is codex's alone"
        );

        // an nvm install beats the standalone one; the newest node version first
        let nvm_old = at(".nvm/versions/node/v20.11.0/bin/codex");
        let nvm_new = at(".nvm/versions/node/v24.3.0/bin/codex");
        executable(&nvm_old, "#!/bin/sh\necho old\n");
        executable(&nvm_new, "#!/bin/sh\necho new\n");
        assert_eq!(
            tool_program("codex", no_path_hit, Some(home.path())),
            nvm_new.to_string_lossy().into_owned()
        );
        // wrangler likewise lives only under nvm on the machines that have it
        let wrangler_nvm = at(".nvm/versions/node/v22.23.1/bin/wrangler");
        executable(&wrangler_nvm, "#!/bin/sh\necho 4.131.2\n");
        assert_eq!(
            tool_program("wrangler", no_path_hit, Some(home.path())),
            wrangler_nvm.to_string_lossy().into_owned()
        );

        // ~/.cargo/bin beats nvm, ~/.local/bin beats ~/.cargo/bin, the PATH beats them all
        let cargo = at(".cargo/bin/codex");
        executable(&cargo, "#!/bin/sh\necho cargo\n");
        assert_eq!(
            tool_program("codex", no_path_hit, Some(home.path())),
            cargo.to_string_lossy().into_owned()
        );
        let local = at(".local/bin/codex");
        executable(&local, "#!/bin/sh\necho local\n");
        assert_eq!(
            tool_program("codex", no_path_hit, Some(home.path())),
            local.to_string_lossy().into_owned(),
            "~/.local/bin ahead of ~/.cargo/bin and nvm"
        );
        assert_eq!(
            tool_program("codex", None, Some(home.path())),
            local.to_string_lossy().into_owned(),
            "with no PATH in effect the home fallbacks still answer"
        );
        let on_path = empty.path().join("codex");
        executable(&on_path, "#!/bin/sh\necho path\n");
        assert_eq!(
            tool_program("codex", no_path_hit, Some(home.path())),
            on_path.to_string_lossy().into_owned(),
            "the executable on the PATH ahead of every home directory"
        );
        // turso in ~/.cargo/bin alone is found there, for turso's own name
        let turso_cargo = at(".cargo/bin/turso");
        executable(&turso_cargo, "#!/bin/sh\necho turso\n");
        assert_eq!(
            tool_program("turso", None, Some(home.path())),
            turso_cargo.to_string_lossy().into_owned()
        );
    }

    #[test]
    fn codex_standalone_without_current_falls_back_to_the_newest_release() {
        let home = tempfile::tempdir().unwrap();
        // as strings "0.99.0-…" sorts after "0.177.4-…": the newest release is the numeric
        // greatest version, 0.177.4, not the lexicographic one
        let older = home
            .path()
            .join(".codex/packages/standalone/releases/0.99.0-x86_64-unknown-linux-musl/bin/codex");
        let newest = home.path().join(
            ".codex/packages/standalone/releases/0.177.4-x86_64-unknown-linux-musl/bin/codex",
        );
        executable(&older, "#!/bin/sh\necho old\n");
        executable(&newest, "#!/bin/sh\necho new\n");
        assert_eq!(
            tool_program("codex", None, Some(home.path())),
            newest.to_string_lossy().into_owned()
        );
        // with `current` there, it is the one run, ahead of every release
        let current = home
            .path()
            .join(".codex/packages/standalone/current/bin/codex");
        executable(&current, "#!/bin/sh\necho current\n");
        assert_eq!(
            tool_program("codex", None, Some(home.path())),
            current.to_string_lossy().into_owned()
        );
    }

    #[test]
    fn turso_in_the_turso_dir_is_found() {
        // turso's own installer puts the binary at ~/.turso/turso and the PATH export in a
        // shell rc file -- under an ssh collector neither is in effect (the same trap as nvm).
        let home = tempfile::tempdir().unwrap();
        let installed = home.path().join(".turso/turso");
        executable(&installed, "#!/bin/sh\necho turso\n");
        assert_eq!(
            tool_program("turso", None, Some(home.path())),
            installed.to_string_lossy().into_owned()
        );
        assert_eq!(
            tool_program("codex", None, Some(home.path())),
            "codex",
            "the .turso directory is turso's alone"
        );
    }

    #[test]
    fn path_for_program_puts_an_absolute_programs_dir_first() {
        // An nvm-installed codex is an `env node` shim: its bin directory (which holds node)
        // must lead the child's PATH or the shim cannot start. A bare name has no directory to
        // add, so the PATH in effect stands unchanged.
        let base = "PATH".to_owned();
        assert_eq!(
            path_for_program(
                "/home/x/.nvm/versions/node/v24.15.0/bin/codex",
                Some(std::ffi::OsStr::new(&base))
            )
            .to_string_lossy(),
            "/home/x/.nvm/versions/node/v24.15.0/bin:PATH"
        );
        assert_eq!(
            path_for_program("codex", Some(std::ffi::OsStr::new(&base))).to_string_lossy(),
            "PATH"
        );
        assert_eq!(
            path_for_program("/home/x/.local/bin/codex", None).to_string_lossy(),
            "/home/x/.local/bin"
        );
    }

    #[test]
    fn an_agy_on_the_path_wins_over_the_one_in_the_local_bin() {
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin/agy");
        executable(&local, "#!/bin/sh\necho 0.0.0-local\n");
        let bin = tempfile::tempdir().unwrap();
        let on_path = bin.path().join("agy");
        executable(&on_path, "#!/bin/sh\necho 1.5.28\n");
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut map: HashMap<String, Fake> = HashMap::new();
        map.insert(
            format!("{} --version", on_path.to_string_lossy()),
            Fake::Ran(true, "1.5.28\n".into()),
        );
        map.insert(
            format!("{} --version", local.to_string_lossy()),
            Fake::Ran(true, "0.0.0-local\n".into()),
        );
        let tools = collect_tools_with_program_path(
            &recording_runner(map, std::rc::Rc::clone(&calls)),
            Some(home.path()),
            Some(bin.path().as_os_str().to_owned()),
            None,
            NOW,
            Duration::from_secs(4),
        );
        assert!(
            calls
                .borrow()
                .iter()
                .any(|c| c == &format!("{} --version", on_path.to_string_lossy())),
            "the PATH agy is probed: {:?}",
            calls.borrow()
        );
        assert!(
            !calls
                .borrow()
                .iter()
                .any(|c| c.starts_with(local.to_string_lossy().as_ref())),
            "the ~/.local/bin agy is not reached: {:?}",
            calls.borrow()
        );
        assert_eq!(
            tools.agy.unwrap().unwrap().version.as_deref(),
            Some("1.5.28"),
            "the PATH version, not the local bin's"
        );
    }

    #[test]
    fn the_local_bin_agy_is_the_fallback_when_the_path_has_none() {
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin/agy");
        executable(&local, "#!/bin/sh\necho 1.5.28\n");
        // a PATH that is there, and holds no `agy`: the fallback under home is still the one run
        let bin = tempfile::tempdir().unwrap();
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut map: HashMap<String, Fake> = HashMap::new();
        map.insert(
            format!("{} --version", local.to_string_lossy()),
            Fake::Ran(true, "1.5.28\n".into()),
        );
        let tools = collect_tools_with_program_path(
            &recording_runner(map, std::rc::Rc::clone(&calls)),
            Some(home.path()),
            Some(bin.path().as_os_str().to_owned()),
            None,
            NOW,
            Duration::from_secs(4),
        );
        assert!(
            calls
                .borrow()
                .iter()
                .any(|c| c == &format!("{} --version", local.to_string_lossy())),
            "the ~/.local/bin agy is probed: {:?}",
            calls.borrow()
        );
        assert_eq!(
            tools.agy.unwrap().unwrap().version.as_deref(),
            Some("1.5.28")
        );
    }

    #[test]
    fn tmux_is_found_on_the_path_first_then_in_the_fallback_directories() {
        let on_path = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();
        let later = tempfile::tempdir().unwrap();
        let path_tmux = on_path.path().join("tmux");
        let fallback_tmux = fallback.path().join("tmux");
        executable(&path_tmux, "#!/bin/sh\nexit 0\n");
        executable(&fallback_tmux, "#!/bin/sh\nexit 0\n");
        executable(&later.path().join("tmux"), "#!/bin/sh\nexit 0\n");
        let dirs: [&Path; 2] = [fallback.path(), later.path()];
        // PATH first, ahead of every fallback directory
        assert_eq!(
            tmux_program(Some(on_path.path().as_os_str()), &dirs),
            path_tmux.to_string_lossy().into_owned()
        );
        // a PATH with no tmux: the fallback directories in their order
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            tmux_program(Some(empty.path().as_os_str()), &dirs),
            fallback_tmux.to_string_lossy().into_owned()
        );
        assert_eq!(
            tmux_program(
                Some(empty.path().as_os_str()),
                &[later.path(), fallback.path()]
            ),
            later.path().join("tmux").to_string_lossy().into_owned()
        );
        // nowhere: the bare name, whose not-found the caller tells as not told
        assert_eq!(
            tmux_program(Some(empty.path().as_os_str()), &[empty.path()]),
            "tmux"
        );
        assert_eq!(tmux_program(None, &[]), "tmux");
        // a file that is there but cannot run is not found in any of the places
        let unrun = tempfile::tempdir().unwrap();
        let dead = unrun.path().join("tmux");
        fs::create_dir_all(dead.parent().unwrap()).unwrap();
        fs::write(&dead, "#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(
            tmux_program(Some(unrun.path().as_os_str()), &[unrun.path()]),
            "tmux"
        );
    }

    const WITHIN_PATH_HELPER_ENV: &str = "CLAUDECAT_FLEET_TOOLS_WITHIN_PATH_HELPER";
    const WITHIN_PATH_REPORT_PREFIX: &str = "fleet-tools-within-path-helper:";

    /// The `collect_tools_within` half of `collect_tools_within_really_passes_the_path_on`,
    /// run in a process of its own: it does nothing unless the outer test re-executes this
    /// test binary with the helper env var set (see there for why), and then reports the
    /// `agy` version `collect_tools_within` told.
    #[test]
    fn collect_tools_within_passes_the_path_on_helper() {
        if std::env::var_os(WITHIN_PATH_HELPER_ENV).is_none() {
            return;
        }
        let tools = collect_tools_within(Duration::from_secs(4)).expect("tools are told");
        let version = match &tools.agy {
            Some(Some(info)) => info.version.clone().unwrap_or_default(),
            Some(None) => "absent".to_owned(),
            None => "untold".to_owned(),
        };
        println!("{WITHIN_PATH_REPORT_PREFIX}agy_version={version}");
    }

    #[test]
    fn collect_tools_within_really_passes_the_path_on() {
        // `collect_tools_within` reads this process's PATH and HOME, which a parallel test
        // must not be asked to share, so re-execute this test binary with --exact on the
        // helper above (single-threaded, by env var told to measure): that process's PATH
        // names an `agy` of its own ahead of the `~/.local/bin` one under its HOME, so the
        // version it reports is the PATH one's only if the PATH really was passed on --
        // passing none would fall back to the local bin's version instead.
        let home = tempfile::tempdir().unwrap();
        executable(
            &home.path().join(".local/bin/agy"),
            "#!/bin/sh\necho 0.0.0-local\n",
        );
        let bin = tempfile::tempdir().unwrap();
        crate::fleet_tmux::write_program(&bin.path().join("agy"), "#!/bin/sh\necho 9.9.9-path\n");
        // the system directories alone after it: the host's real codex, turso and wrangler would
        // be run too and share the four seconds with `agy`, which a loaded Mac used up before
        // `agy`'s turn (2026-12-20/21, twice, each the first run after a build)
        let path =
            std::env::join_paths([bin.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        let exe = std::env::current_exe().expect("current_exe");
        let output = Command::new(exe)
            .args([
                "--exact",
                "fleet_tools::tests::collect_tools_within_passes_the_path_on_helper",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(WITHIN_PATH_HELPER_ENV, "1")
            .env("PATH", path)
            .env("HOME", home.path())
            .output()
            .expect("run the helper test binary");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "the helper failed:\n{text}");
        let version = text
            .lines()
            .find_map(|line| {
                line.split_once(WITHIN_PATH_REPORT_PREFIX)
                    .and_then(|(_, rest)| rest.strip_prefix("agy_version="))
            })
            .unwrap_or_else(|| panic!("no helper report in:\n{text}"));
        assert_eq!(
            version, "9.9.9-path",
            "the PATH agy, not the ~/.local/bin one under HOME: {text}"
        );
    }

    /// Collect with a sleeping `agy` really run, up to five tries: a start that fails at once
    /// -- `Text file busy` when another test forks meanwhile, however the script was written --
    /// leaves `elapsed` far below `budget`, which proves neither that the bound was used up
    /// nor that it was not. Only a try that really spent the bound counts; the caller asserts
    /// on the `elapsed` that comes back, so such a start can neither pass nor fail the test.
    fn collect_with_a_sleeping_agy(
        runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
        home: &Path,
        budget: Duration,
    ) -> (Tools, Duration) {
        let mut last = None;
        for _ in 0..5 {
            let began = Instant::now();
            let tools = collect_tools_with(runner, Some(home), NOW, budget);
            let elapsed = began.elapsed();
            if elapsed >= budget.saturating_sub(Duration::from_millis(100)) {
                return (tools, elapsed);
            }
            last = Some((tools, elapsed));
            std::thread::sleep(Duration::from_millis(20));
        }
        last.expect("at least one try")
    }

    #[test]
    fn an_agy_that_times_out_is_probe_failed_not_absent() {
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin/agy");
        // Written by a child process, never by this one: see `fleet_tmux::write_program`
        // (`Text file busy` when a parallel test forks a writer).
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        crate::fleet_tmux::write_program(&local, "#!/bin/sh\nexec sleep 30\n");
        // the other tools are answered absent at once; agy really runs, and really times out
        // inside the shared budget, its child killed and reaped by `run_bounded`
        let budget = Duration::from_millis(300);
        let (tools, elapsed) = collect_with_a_sleeping_agy(
            &|program, args, budget| {
                if program == local.to_string_lossy() {
                    run_bounded(program, args, budget)
                } else {
                    BoundedOutcome::NotFound
                }
            },
            home.path(),
            budget,
        );
        assert!(
            elapsed >= budget.saturating_sub(Duration::from_millis(100)),
            "the bound was really used up, not a start that failed at once: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the timeout ended the probe: {elapsed:?}"
        );
        let agy = tools.agy.clone().unwrap().expect("present, not absent");
        assert_eq!(agy.version, None, "timed out is told as a failed probe");
        let v = serde_json::to_value(&tools).unwrap();
        assert_eq!(
            v["agy"],
            serde_json::json!({"path": local.to_string_lossy()}),
            "probe failed, in the JSON: its resolved path is told, its version is not: {v}"
        );
    }

    #[test]
    fn a_hung_agy_leaves_every_other_tools_answer_as_without_it() {
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin/agy");
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        crate::fleet_tmux::write_program(&local, "#!/bin/sh\nexec sleep 30\n");
        let mut map = HashMap::new();
        map.insert(
            "codex --version",
            Fake::Ran(true, "codex-cli 0.174.0\n".into()),
        );
        map.insert("codex login status", Fake::Ran(true, String::new()));
        map.insert(
            "turso --version",
            Fake::Ran(true, "turso version v1.0.32\n".into()),
        );
        map.insert("wrangler --version", Fake::Ran(true, "4.131.2\n".into()));
        // without `agy` at all: the other three as they are told at once
        let without = collect_tools_with(
            &fake_runner(map.clone()),
            Some(home.path()),
            NOW,
            Duration::from_secs(4),
        );
        assert_eq!(
            without.agy,
            Some(None),
            "the baseline has no agy: {without:?}"
        );
        // with `agy` hung: it really runs and really eats the whole shared budget
        let others = fake_runner(map);
        let budget = Duration::from_millis(500);
        let (hung, elapsed) = collect_with_a_sleeping_agy(
            &|program, args, budget| {
                if program == local.to_string_lossy() {
                    run_bounded(program, args, budget)
                } else {
                    others(program, args, budget)
                }
            },
            home.path(),
            budget,
        );
        assert!(
            elapsed >= budget.saturating_sub(Duration::from_millis(100)),
            "agy really hung on the budget, not a start that failed at once: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert_eq!(
            hung.agy,
            Some(Some(ToolInfo {
                version: None,
                path: Some(local.to_string_lossy().into_owned()),
                logged_in: None,
                login_expires_at: None,
                login_probe: None,
            })),
            "the hung agy itself is a probe that failed, not absent"
        );
        // every other tool's answer is exactly as without it, codex's `logged_in` included:
        // probed before `agy`, it cannot be turned to `?` by the budget `agy` ate
        assert_eq!(hung.codex, without.codex);
        assert_eq!(
            hung.codex.clone().unwrap().logged_in,
            Some(true),
            "codex logged in is told, not lost to the hung agy"
        );
        assert_eq!(hung.turso, without.turso);
        assert_eq!(hung.wrangler, without.wrangler);
    }

    #[test]
    fn an_agy_in_the_local_bin_that_cannot_run_is_probe_failed_not_absent() {
        let home = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin/agy");
        // a file that is there, with no execute bit: running it fails, which is not absent
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, "#!/bin/sh\necho 1.5.28\n").unwrap();
        let tools = collect_tools_with(
            &|program, args, budget| {
                if program == local.to_string_lossy() {
                    run_bounded(program, args, budget)
                } else {
                    BoundedOutcome::NotFound
                }
            },
            Some(home.path()),
            NOW,
            Duration::from_secs(4),
        );
        assert_eq!(
            tools.agy.unwrap().expect("present, not absent").version,
            None
        );
    }

    #[test]
    fn wrangler_config_path_honors_an_absolute_xdg_config_home_and_ignores_a_relative_one() {
        let home = tempfile::tempdir().unwrap();
        let xdg = tempfile::tempdir().unwrap();
        // an absolute XDG_CONFIG_HOME is the base, ahead of `~/.config`
        assert_eq!(
            wrangler_config_path(Some(home.path()), Some(xdg.path()), Platform::Linux),
            Some(xdg.path().join(".wrangler/config/default.toml"))
        );
        // a relative one is not a place a config can be told from: it is ignored
        assert_eq!(
            wrangler_config_path(
                Some(home.path()),
                Some(Path::new("relative/xdg")),
                Platform::Linux
            ),
            Some(home.path().join(".config/.wrangler/config/default.toml"))
        );
        // unset: `~/.config`, as before
        assert_eq!(
            wrangler_config_path(Some(home.path()), None, Platform::Linux),
            Some(home.path().join(".config/.wrangler/config/default.toml"))
        );
        // no home and an absolute XDG: the XDG place still answers; neither: nothing to read
        assert_eq!(
            wrangler_config_path(None, Some(xdg.path()), Platform::Linux),
            Some(xdg.path().join(".wrangler/config/default.toml"))
        );
        assert_eq!(wrangler_config_path(None, None, Platform::Linux), None);
        assert_eq!(
            wrangler_config_path(None, Some(Path::new("relative/xdg")), Platform::Linux),
            None
        );
    }

    #[test]
    fn wrangler_login_reads_the_xdg_config_and_a_missing_file_there_is_unknown() {
        let mut map = HashMap::new();
        map.insert("wrangler --version", Fake::Ran(true, "4.131.2\n".into()));
        let home = wrangler_home(Some(
            "refresh_token = \"home-token\"\nexpiration_time = \"2027-01-02T03:04:05Z\"\n",
        ));
        let xdg = tempfile::tempdir().unwrap();
        let xdg_config = xdg.path().join(".wrangler/config");
        fs::create_dir_all(&xdg_config).unwrap();
        fs::write(
            xdg_config.join("default.toml"),
            "refresh_token = \"\"\nexpiration_time = \"2028-03-04T05:06:07Z\"\n",
        )
        .unwrap();
        let collect = |xdg_home: Option<&Path>| {
            collect_tools_with_program_path(
                &fake_runner(map.clone()),
                Some(home.path()),
                None,
                xdg_home,
                NOW,
                Duration::from_secs(4),
            )
            .wrangler
            .unwrap()
        };
        // the XDG file is the one read: no refresh token there, its expiry -- not home's login
        let wrangler = collect(Some(xdg.path()));
        assert_eq!(wrangler.logged_in, Some(false), "the XDG file, read whole");
        assert_eq!(
            wrangler.login_expires_at.as_deref(),
            Some("2028-03-04T05:06:07Z")
        );
        // a relative XDG_CONFIG_HOME is ignored: home's file answers
        let wrangler = collect(Some(Path::new("relative/xdg")));
        assert_eq!(wrangler.logged_in, Some(true));
        assert_eq!(
            wrangler.login_expires_at.as_deref(),
            Some("2027-01-02T03:04:05Z")
        );
        // an absolute XDG with no file in it: unknown -- home's file is not fallen back to
        let empty_xdg = tempfile::tempdir().unwrap();
        let wrangler = collect(Some(empty_xdg.path()));
        assert_eq!(wrangler.logged_in, None);
        assert_eq!(wrangler.login_expires_at, None);
    }

    #[test]
    fn a_resolved_program_path_is_recorded_on_its_toolinfo() {
        // one resolved place per tool: codex on the PATH, turso in ~/.local/bin, wrangler in an
        // nvm bin, agy in ~/.local/bin -- each path is told on its own ToolInfo, in the JSON too
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let codex_on_path = bin.path().join("codex");
        let turso_local = home.path().join(".local/bin/turso");
        let wrangler_nvm = home.path().join(".nvm/versions/node/v24.3.0/bin/wrangler");
        let agy_local = home.path().join(".local/bin/agy");
        for path in [&codex_on_path, &turso_local, &wrangler_nvm, &agy_local] {
            executable(path, "#!/bin/sh\necho x\n");
        }
        let mut map: HashMap<String, Fake> = HashMap::new();
        for (path, version) in [
            (&codex_on_path, "codex-cli 0.177.3\n"),
            (&turso_local, "turso version v1.0.32\n"),
            (&wrangler_nvm, "4.131.2\n"),
            (&agy_local, "1.5.28\n"),
        ] {
            map.insert(
                format!("{} --version", path.to_string_lossy()),
                Fake::Ran(true, version.into()),
            );
        }
        map.insert(
            format!("{} login status", codex_on_path.to_string_lossy()),
            Fake::Ran(true, String::new()),
        );
        let tools = collect_tools_with_program_path(
            &recording_runner(map, std::rc::Rc::new(std::cell::RefCell::new(Vec::new()))),
            Some(home.path()),
            Some(bin.path().as_os_str().to_owned()),
            None,
            NOW,
            Duration::from_secs(4),
        );
        let told = |path: &Path| Some(path.to_string_lossy().into_owned());
        assert_eq!(tools.codex.as_ref().unwrap().path, told(&codex_on_path));
        assert_eq!(tools.turso.as_ref().unwrap().path, told(&turso_local));
        assert_eq!(tools.wrangler.as_ref().unwrap().path, told(&wrangler_nvm));
        assert_eq!(tools.agy.clone().unwrap().unwrap().path, told(&agy_local));
        let json = serde_json::to_string(&tools).unwrap();
        assert!(
            json.contains(&format!("\"path\":\"{}\"", codex_on_path.to_string_lossy())),
            "{json}"
        );
    }

    #[test]
    fn a_codex_from_the_standalone_install_records_its_path() {
        // the fourth resolved place: codex only, from `current` under the standalone install,
        // ahead of the newest release -- its path is the one recorded
        let home = tempfile::tempdir().unwrap();
        let current = home
            .path()
            .join(".codex/packages/standalone/current/bin/codex");
        let release = home.path().join(
            ".codex/packages/standalone/releases/0.177.4-x86_64-unknown-linux-musl/bin/codex",
        );
        executable(&current, "#!/bin/sh\necho current\n");
        executable(&release, "#!/bin/sh\necho release\n");
        let mut map: HashMap<String, Fake> = HashMap::new();
        map.insert(
            format!("{} --version", current.to_string_lossy()),
            Fake::Ran(true, "codex-cli 0.177.4\n".into()),
        );
        map.insert(
            format!("{} login status", current.to_string_lossy()),
            Fake::Ran(true, String::new()),
        );
        let tools = collect_tools_with(
            &recording_runner(map, std::rc::Rc::new(std::cell::RefCell::new(Vec::new()))),
            Some(home.path()),
            NOW,
            Duration::from_secs(4),
        );
        assert_eq!(
            tools.codex.clone().unwrap().path,
            Some(current.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn an_unresolved_tool_records_no_path() {
        // nowhere resolved: the bare name runs, its probe fails (present, not absent), and no
        // path is told -- `None`, absent from the JSON, never the bare name dressed as a path
        let tools = collect_tools_with_program_path(
            &|_, _, _| BoundedOutcome::Failed,
            None,
            None,
            None,
            NOW,
            Duration::from_secs(4),
        );
        for info in [
            tools.codex.clone().unwrap(),
            tools.turso.clone().unwrap(),
            tools.wrangler.clone().unwrap(),
            tools.agy.clone().unwrap().unwrap(),
        ] {
            assert_eq!(info.path, None, "{info:?}");
        }
        let json = serde_json::to_string(&tools).unwrap();
        assert!(!json.contains("\"path\""), "{json}");
    }

    #[test]
    fn a_toolinfo_without_a_path_reads_as_none_and_a_path_round_trips() {
        // a row of a build before `path` was told has no such key: it reads as None, and
        // writing it back writes none, so the row is unchanged
        let old: ToolInfo = serde_json::from_str(r#"{"version":"1.2.3"}"#).unwrap();
        assert_eq!(old.path, None);
        assert!(serde_json::to_value(&old).unwrap().get("path").is_none());
        let told: ToolInfo =
            serde_json::from_str(r#"{"version":"1.2.3","path":"/opt/x/bin/codex"}"#).unwrap();
        assert_eq!(told.path.as_deref(), Some("/opt/x/bin/codex"));
        assert_eq!(
            serde_json::from_value::<ToolInfo>(serde_json::to_value(&told).unwrap()).unwrap(),
            told
        );
    }

    fn exit_status(code: i32) -> std::process::ExitStatus {
        Command::new("sh")
            .args(["-c", &format!("exit {code}")])
            .status()
            .unwrap()
    }

    #[test]
    fn ssh_check_output_parses_ok_missing_and_failed_per_tool() {
        let out = "SSH_TOOLS codex ok codex-cli 0.177.4\n\
                   SSH_TOOLS turso missing\n\
                   SSH_TOOLS wrangler failed\n\
                   SSH_TOOLS agy ok agy 1.2.3 extra words\n";
        let parsed = parse_ssh_check_output(out);
        assert_eq!(parsed["codex"].status, "ok");
        assert_eq!(
            parsed["codex"].version.as_deref(),
            Some("codex-cli 0.177.4")
        );
        assert_eq!(parsed["turso"].status, "missing");
        assert_eq!(parsed["turso"].version, None);
        assert_eq!(parsed["wrangler"].status, "failed");
        assert_eq!(parsed["agy"].status, "ok");
        assert_eq!(
            parsed["agy"].version.as_deref(),
            Some("agy 1.2.3 extra words")
        );
        assert_eq!(parsed.len(), 4);
    }

    #[test]
    fn ssh_check_output_of_nothing_or_garbage_tells_every_tool_missing() {
        for out in [
            "",
            "hello\nSSH_TOOLS nobody ok x\nSSH_TOOLS codex sideways\n",
        ] {
            let parsed = parse_ssh_check_output(out);
            assert_eq!(parsed.len(), 4, "{out:?}");
            for (name, _) in SSH_CHECK_TOOLS {
                assert_eq!(parsed[name].status, "missing", "{out:?} {name}");
            }
        }
        // found, version command exited 0 but printed nothing: not an `ok` with a version
        let parsed = parse_ssh_check_output("SSH_TOOLS codex ok\n");
        assert_eq!(parsed["codex"].status, "failed");
    }

    #[test]
    fn ssh_check_classifies_the_ssh_run_ok_unreachable_and_timeout() {
        let budget = Duration::from_secs(5);
        let ok = ssh_check_with_runner(
            &|_, _, _| {
                BoundedOutcome::Ran(
                    exit_status(0),
                    "SSH_TOOLS codex ok codex-cli 0.177.4\n\
                     SSH_TOOLS turso ok turso version v1\n\
                     SSH_TOOLS wrangler ok wrangler 4\n\
                     SSH_TOOLS agy ok agy 1\n"
                        .to_owned(),
                )
            },
            "ssh",
            "aaa",
            "u@aaa.example",
            budget,
        );
        assert_eq!(ok.status, "ok");
        assert_eq!(ok.tools["codex"].status, "ok");
        assert!(!ok.is_red());

        let unreachable = ssh_check_with_runner(
            &|_, _, _| BoundedOutcome::Ran(exit_status(255), String::new()),
            "ssh",
            "aaa",
            "u@aaa.example",
            budget,
        );
        assert_eq!(unreachable.status, "unreachable");
        assert!(unreachable.tools.is_empty());
        assert!(unreachable.is_red());

        let not_found = ssh_check_with_runner(
            &|_, _, _| BoundedOutcome::NotFound,
            "ssh",
            "aaa",
            "u@aaa.example",
            budget,
        );
        assert_eq!(not_found.status, "unreachable");

        let timed_out = ssh_check_with_runner(
            &|_, _, _| BoundedOutcome::Failed,
            "ssh",
            "aaa",
            "u@aaa.example",
            budget,
        );
        assert_eq!(timed_out.status, "timeout");
        assert!(timed_out.tools.is_empty());
        assert!(timed_out.is_red());
    }

    #[test]
    fn ssh_check_command_is_one_fixed_script_over_the_four_tools() {
        let command = ssh_check_command();
        for (name, version_arg) in SSH_CHECK_TOOLS {
            assert!(
                command.contains(&format!("ssh_tools {name} {version_arg}")),
                "{command}"
            );
        }
        // report-only: the far side sources nothing and runs no login probe
        assert!(!command.contains("source"), "{command}");
        assert!(!command.contains("login"), "{command}");
        assert!(command.starts_with("sh -c '"), "{command}");
        assert!(command.ends_with('\''), "{command}");
        assert_eq!(SSH_CHECK_BUDGET, Duration::from_secs(20));
    }

    #[test]
    fn ssh_check_runs_ssh_through_the_patrol_argv() {
        use std::cell::RefCell;
        let seen: RefCell<(String, Vec<String>)> = RefCell::new((String::new(), Vec::new()));
        let check = ssh_check_with_runner(
            &|program, args, _| {
                *seen.borrow_mut() = (
                    program.to_owned(),
                    args.iter().map(|a| a.to_string()).collect(),
                );
                BoundedOutcome::Ran(exit_status(0), String::new())
            },
            "ssh",
            "aaa",
            "yang@aaa.example:2222",
            Duration::from_secs(5),
        );
        assert_eq!(check.status, "ok");
        let (program, args) = seen.into_inner();
        assert_eq!(program, "ssh");
        assert_eq!(
            args,
            vec![
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=4",
                "-p",
                "2222",
                "--",
                "yang@aaa.example",
                ssh_check_command().as_str(),
            ]
        );
    }

    #[test]
    fn wrangler_home_dir_wins_over_the_platform_config_even_without_a_login_file() {
        let home = tempfile::tempdir().unwrap();
        let xdg = tempfile::tempdir().unwrap();
        let file = |dir: &str| home.path().join(dir).join("config/default.toml");
        fs::create_dir_all(home.path().join(".wrangler")).unwrap();
        for platform in [Platform::Linux, Platform::MacOs] {
            assert_eq!(
                wrangler_config_path(Some(home.path()), Some(xdg.path()), platform),
                Some(file(".wrangler"))
            );
        }
        // both places hold a login, the old one long expired: `~/.wrangler` is the one read
        for (dir, expires) in [
            (".wrangler", "2027-01-02T03:04:05Z"),
            (".config/.wrangler", "2020-01-02T03:04:05Z"),
        ] {
            fs::create_dir_all(home.path().join(dir).join("config")).unwrap();
            fs::write(
                file(dir),
                format!("refresh_token = \"t\"\nexpiration_time = \"{expires}\"\n"),
            )
            .unwrap();
        }
        assert_eq!(
            wrangler_login(Some(home.path()), None).1.as_deref(),
            Some("2027-01-02T03:04:05Z")
        );
    }

    #[test]
    fn a_wrangler_home_that_is_a_file_is_not_used_and_each_platform_has_its_default() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".wrangler"), "").unwrap();
        assert_eq!(
            wrangler_config_path(Some(home.path()), None, Platform::Linux),
            Some(home.path().join(".config/.wrangler/config/default.toml"))
        );
        assert_eq!(
            wrangler_config_path(Some(home.path()), None, Platform::MacOs),
            Some(
                home.path()
                    .join("Library/Preferences/.wrangler/config/default.toml")
            )
        );
        let xdg = Path::new("/xdg");
        assert_eq!(
            wrangler_config_path(Some(home.path()), Some(xdg), Platform::MacOs),
            Some(xdg.join(".wrangler/config/default.toml"))
        );
    }

    const NOT_AUTHENTICATED: &str =
        "Getting User settings...\nYou are not authenticated. Please run `wrangler login`.\n";
    const LOGGED_IN: &str =
        "👋 You are logged in with an OAuth Token, associated with the email owner@example.com.\n";

    fn ran(success: bool, out: &str) -> BoundedOutcome {
        BoundedOutcome::Ran(status_of(success), out.to_owned())
    }

    #[test]
    fn only_wranglers_own_words_say_valid_or_invalid() {
        assert_eq!(whoami_result(&ran(true, LOGGED_IN)), ProbeResult::Valid);
        let refused = |status: &str| {
            format!("Failed to fetch auth token: {status}\nNot logged in. Your auth token has expired and could not be refreshed, and the\n  environment is non-interactive. Run `wrangler login`")
        };
        for said in [
            NOT_AUTHENTICATED,
            &refused("400 Bad Request"),
            &refused("401 Unauthorized"),
            "Not logged in. Could not authenticate because no credentials were found and the environment is non-interactive.",
        ] {
            for success in [true, false] {
                assert_eq!(whoami_result(&ran(success, said)), ProbeResult::Invalid, "{said}");
            }
        }
        for outcome in [
            // the same words for an auth server in trouble, and where no status was told
            ran(false, &refused("503 Service Unavailable")),
            ran(false, &refused("403 Forbidden")),
            ran(false, &refused("")),
            ran(false, refused("").split_once('\n').unwrap().1),
            ran(true, &format!("Failed to fetch auth token: 502 Bad Gateway\n{NOT_AUTHENTICATED}")),
            ran(false, "Not logged in. Your auth token has expired and could not be refreshed because the Cloudflare auth server could not be reached."),
            ran(false, "TypeError: fetch failed"),
            ran(false, LOGGED_IN),
            ran(true, "something new"),
            ran(false, ""),
            BoundedOutcome::Failed,
            BoundedOutcome::NotFound,
        ] {
            assert_eq!(whoami_result(&outcome), ProbeResult::Unknown, "{outcome:?}");
        }
    }

    #[test]
    fn the_probe_child_gets_no_overriding_credentials_and_runs_in_home() {
        let home = tempfile::tempdir().unwrap();
        let program = home.path().join("wrangler");
        crate::fleet_tmux::write_program(
            &program,
            "#!/bin/sh\npwd -P\necho \"args=$*\"\necho \"PATH=$PATH\"\nenv\necho on-stderr >&2\ncat\n",
        );
        let names = [
            "CLOUDFLARE_API_TOKEN",
            "CLOUDFLARE_API_KEY",
            "CLOUDFLARE_EMAIL",
            "CF_API_TOKEN",
            "CF_API_KEY",
            "CF_EMAIL",
            "CLOUDFLARE_AUTH_PROFILE",
            "CLOUDFLARE_API_BASE_URL",
            "CF_API_BASE_URL",
        ];
        let args = wrangler_probe_args(
            home.path(),
            std::ffi::OsStr::new("/usr/bin:/bin"),
            &program.to_string_lossy(),
        );
        let mut command = Command::new(PROBE_SHELL);
        command.args(&args).stdin(std::process::Stdio::null());
        for name in names {
            command.env(name, "leaked-value");
        }
        command.env("WRANGLER_WRITE_LOGS", "true");
        let out = String::from_utf8(command.output().unwrap().stdout).unwrap();
        let cwd = home.path().canonicalize().unwrap();
        assert_eq!(out.lines().next(), cwd.to_str(), "{out}");
        assert!(out.contains("args=whoami\n"), "{out}");
        assert!(out.contains("PATH=/usr/bin:/bin\n"), "{out}");
        assert!(out.contains("on-stderr"), "stderr is read too: {out}");
        assert!(!out.contains("leaked-value"), "{out}");
        // wrangler's own log file would keep the email
        assert!(out.contains("WRANGLER_WRITE_LOGS=false\n"), "{out}");
        assert!(out.contains("WRANGLER_LOG=debug\n"), "{out}");
    }

    struct ProbeRig {
        home: tempfile::TempDir,
        clock: std::cell::Cell<u64>,
        calls: std::cell::Cell<u32>,
        /// The owner logs in while wrangler runs: the file's new modification time.
        login_meanwhile: std::cell::Cell<Option<u64>>,
    }

    impl ProbeRig {
        /// A login whose access token expired long before `NOW`, its file older than that.
        fn new(toml: &str) -> Self {
            let home = tempfile::tempdir().unwrap();
            let program = home.path().join(".local/bin/wrangler");
            fs::create_dir_all(program.parent().unwrap()).unwrap();
            fs::write(&program, "never run: the runner is a fake").unwrap();
            let rig = Self {
                home,
                clock: std::cell::Cell::new(NOW),
                calls: std::cell::Cell::new(0),
                login_meanwhile: std::cell::Cell::new(None),
            };
            rig.login(toml, NOW - 100);
            rig
        }
        fn login_path(&self) -> PathBuf {
            self.home.path().join(".wrangler/config/default.toml")
        }
        fn state(&self) -> PathBuf {
            self.home.path().join("data/wrangler-login-probe.json")
        }
        fn login(&self, toml: &str, mtime: u64) {
            fs::create_dir_all(self.login_path().parent().unwrap()).unwrap();
            fs::write(self.login_path(), toml).unwrap();
            fs::File::options()
                .write(true)
                .open(self.login_path())
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(mtime))
                .unwrap();
        }
        fn probe(&self, answer: &BoundedOutcome) {
            probe_wrangler_login_with(
                &|program, args, budget| {
                    self.calls.set(self.calls.get() + 1);
                    // written down before wrangler is started: a run cut short counts too
                    assert_eq!(self.cached(), Some(ProbeResult::Unknown));
                    assert_eq!(program, PROBE_SHELL);
                    assert!(args.last().is_some_and(|p| p.ends_with("/wrangler")));
                    // wrangler's own 30 s for the token request ends first
                    assert!(budget >= Duration::from_secs(40));
                    if let Some(mtime) = self.login_meanwhile.take() {
                        self.login(EXPIRED_LOGIN, mtime);
                    }
                    answer.clone()
                },
                &ProbeSetup {
                    home: self.home.path(),
                    xdg_config_home: None,
                    path: None,
                    state: &self.state(),
                    platform: Platform::Linux,
                },
                self.clock.get(),
            );
        }
        fn cached(&self) -> Option<ProbeResult> {
            cached_wrangler_probe(&self.state(), &self.login_path(), self.clock.get())
                .map(|p| p.result)
        }
    }

    const EXPIRED_LOGIN: &str =
        "refresh_token = \"secret-refresh\"\nexpiration_time = \"2020-01-02T03:04:05.000Z\"\n";

    #[test]
    fn the_probe_runs_only_for_an_expired_login_with_a_refresh_token() {
        for toml in [
            "refresh_token = \"t\"\nexpiration_time = \"2099-01-02T03:04:05Z\"\n",
            "refresh_token = \"\"\nexpiration_time = \"2020-01-02T03:04:05Z\"\n",
            "expiration_time = \"2020-01-02T03:04:05Z\"\n",
            "refresh_token = \"t\"\n",
            "refresh_token = \"t\"\nexpiration_time = \"soon\"\n",
        ] {
            let rig = ProbeRig::new(toml);
            rig.probe(&ran(true, LOGGED_IN));
            assert_eq!(rig.calls.get(), 0, "{toml}");
            assert_eq!(rig.cached(), None, "{toml}");
        }
        let rig = ProbeRig::new(EXPIRED_LOGIN);
        rig.probe(&ran(true, LOGGED_IN));
        assert_eq!(rig.calls.get(), 1);
        assert_eq!(rig.cached(), Some(ProbeResult::Valid));
        let kept = fs::read_to_string(rig.state()).unwrap();
        assert!(
            !kept.contains("example.com") && !kept.contains("secret"),
            "{kept}"
        );
    }

    #[test]
    fn every_answer_counts_once_a_day_and_is_reused_until_then() {
        for (answer, result) in [
            (ran(true, LOGGED_IN), ProbeResult::Valid),
            (ran(true, NOT_AUTHENTICATED), ProbeResult::Invalid),
            (BoundedOutcome::Failed, ProbeResult::Unknown),
        ] {
            let rig = ProbeRig::new(EXPIRED_LOGIN);
            rig.probe(&answer);
            rig.clock.set(NOW + 86_399);
            rig.probe(&answer);
            assert_eq!(rig.calls.get(), 1, "{result:?}");
            assert_eq!(rig.cached(), Some(result));
            rig.clock.set(NOW + 86_400);
            assert_eq!(rig.cached(), None, "a day old says nothing");
            rig.probe(&answer);
            assert_eq!(rig.calls.get(), 2);
        }
    }

    #[test]
    fn a_new_login_drops_an_old_invalid_and_keeps_an_old_valid() {
        for (answer, after) in [
            (ran(true, NOT_AUTHENTICATED), None),
            (ran(true, LOGGED_IN), Some(ProbeResult::Valid)),
        ] {
            let rig = ProbeRig::new(EXPIRED_LOGIN);
            rig.probe(&answer);
            rig.clock.set(NOW + 60);
            rig.login(EXPIRED_LOGIN, NOW + 30);
            assert_eq!(rig.cached(), after);
            rig.probe(&answer);
            assert_eq!(rig.calls.get(), if after.is_none() { 2 } else { 1 });
        }
    }

    #[test]
    fn an_invalid_is_dropped_by_a_login_in_the_same_second_or_while_wrangler_ran() {
        let refused = ran(true, NOT_AUTHENTICATED);
        let rig = ProbeRig::new(EXPIRED_LOGIN);
        rig.probe(&refused);
        assert_eq!(rig.cached(), Some(ProbeResult::Invalid));
        fs::File::options()
            .write(true)
            .open(rig.login_path())
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::new(NOW - 100, 1_000))
            .unwrap();
        assert_eq!(rig.cached(), None, "the same second, another write");

        let rig = ProbeRig::new(EXPIRED_LOGIN);
        rig.login_meanwhile.set(Some(NOW - 1));
        rig.probe(&refused);
        assert_eq!(rig.cached(), None, "the refusal was of the login before");
    }

    #[test]
    fn an_answer_is_about_the_one_login_file() {
        for answer in [ran(true, NOT_AUTHENTICATED), ran(true, LOGGED_IN)] {
            let rig = ProbeRig::new(EXPIRED_LOGIN);
            rig.probe(&answer);
            assert!(rig.cached().is_some());
            let other = rig.home.path().join("other.toml");
            fs::copy(rig.login_path(), &other).unwrap();
            let written = fs::metadata(rig.login_path()).unwrap().modified().unwrap();
            let file = fs::File::options().write(true).open(&other).unwrap();
            file.set_modified(written).unwrap();
            assert_eq!(cached_wrangler_probe(&rig.state(), &other, NOW), None);
        }
    }

    #[test]
    fn the_ssh_check_asks_wranglers_version_with_its_log_file_off() {
        let dir = tempfile::tempdir().unwrap();
        crate::fleet_tmux::write_program(
            &dir.path().join("wrangler"),
            "#!/bin/sh\necho \"logs=${WRANGLER_WRITE_LOGS-unset}\"\n",
        );
        let out = Command::new("/bin/sh")
            .args(["-c", &ssh_check_command()])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .env("HOME", dir.path())
            .env_remove("WRANGLER_WRITE_LOGS")
            .output()
            .unwrap();
        let tools = parse_ssh_check_output(&String::from_utf8(out.stdout).unwrap());
        assert_eq!(tools["wrangler"].version.as_deref(), Some("logs=false"));
    }

    #[test]
    fn a_cached_answer_is_told_on_the_row_with_its_time_and_an_old_row_reads_without_one() {
        let rig = ProbeRig::new(EXPIRED_LOGIN);
        rig.probe(&ran(true, NOT_AUTHENTICATED));
        let probe = cached_wrangler_probe(&rig.state(), &rig.login_path(), NOW).unwrap();
        assert_eq!(probe.at, crate::fleet::rfc3339_utc(NOW));
        let info: ToolInfo = serde_json::from_str(r#"{"logged_in":true}"#).unwrap();
        assert_eq!(info.login_probe, None);
        let told = ToolInfo {
            login_probe: Some(probe),
            ..info
        };
        let json = serde_json::to_string(&told).unwrap();
        assert!(json.contains("\"result\":\"invalid\""), "{json}");
        assert_eq!(serde_json::from_str::<ToolInfo>(&json).unwrap(), told);
        // a later build's word is "cannot tell", not a row that cannot be read
        let later = serde_json::from_str::<ToolInfo>(&json.replace("invalid", "revoked")).unwrap();
        assert_eq!(later.login_probe.unwrap().result, ProbeResult::Unknown);
    }
}
