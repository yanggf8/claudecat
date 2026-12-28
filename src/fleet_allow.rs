//! The local allowlist of 4.6: `~/.config/claudecat/fleet-allow.toml`, kept by each machine and
//! never in Turso. A row of the desired state names a launcher, flags and environment
//! variables; which launchers, which flags, what shape their values have, which env keys with
//! what shape of value, and (optionally) under which directories a session may start is decided
//! here, on the machine that would type the line. A machine that holds a Turso token can write
//! any row it likes; it can only pick from this file.
//!
//! A file that is malformed, or that someone else could have written (another owner, or writable
//! by group or others), is an error and never falls back to the defaults: the caller gets no
//! allowlist, so it has nothing to check a row against and can type no line. The same goes for
//! anything that is not a plain file in its place, a link above all.
use crate::fleet_sessions::{
    dir_key, dir_rule, is_bare_name, is_env_key, printable, SessionRow, ENV_KEY_RULE,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The one launcher, and the one flag with the shape of its value, allowed without a file (4.6).
pub const DEFAULT_LAUNCHER: &str = "claude";
pub const DEFAULT_FLAG: &str = "--remote-control";
pub const DEFAULT_FLAG_VALUE: &str = "[A-Za-z0-9._-]{1,64}";

/// A flag's value pattern as the allowlist file writes it, matched against the whole value
/// (`^(?:…)$`) whatever anchors its own text has. It is a pattern of the `regex` crate, which
/// takes time linear in the length of the value: no value can hold the machine by the shape of
/// its match. What that crate does not read is an error here, never an approximation.
#[derive(Clone, Debug)]
pub struct Pattern {
    regex: regex::Regex,
    /// As the file wrote it: what two patterns are equal by.
    text: String,
}

impl Pattern {
    /// Compile `pattern`. What the `regex` crate cannot read is an error, never an approximation.
    pub fn new(pattern: &str) -> Result<Pattern, String> {
        regex::Regex::new(&format!("^(?:{pattern})$"))
            .map(|regex| Pattern {
                regex,
                text: pattern.to_owned(),
            })
            .map_err(|e| {
                format!(
                    "`{}`: {}",
                    printable(pattern),
                    printable(&one_line(&e.to_string()))
                )
            })
    }

    /// Whether all of `text` is one match: the pattern is held to the whole value, whatever
    /// anchors its own text has, as if it were written `^(?:…)$`.
    pub fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text)
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Pattern) -> bool {
        self.text == other.text
    }
}

impl Eq for Pattern {}

/// What one machine allows: launchers, flags with the shape of their one value, the env keys
/// with the shape of their values, and (when given) the directories a session may start under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allow {
    launchers: Vec<String>,
    flags: BTreeMap<String, Pattern>,
    /// The env keys a row may set, with the shape of each value. Empty -- the default, with no
    /// file or no `[env]` in it -- allows no env key at all: unlike a launcher or a flag, no
    /// environment variable is so much a part of running Claude that a machine allows it
    /// unheard of.
    env: BTreeMap<String, Pattern>,
    /// `None`: any directory. `Some`: only these, each written like a row's `dir`.
    dirs: Option<Vec<String>>,
}

impl Default for Allow {
    fn default() -> Self {
        Allow {
            launchers: vec![DEFAULT_LAUNCHER.to_owned()],
            flags: BTreeMap::from([(
                DEFAULT_FLAG.to_owned(),
                Pattern::new(DEFAULT_FLAG_VALUE).expect("the default pattern compiles"),
            )]),
            env: BTreeMap::new(),
            dirs: None,
        }
    }
}

impl Allow {
    /// §4.6 for one row whose form already passed `check_row`: `Err` says why it cannot run
    /// here. Nothing is read from anywhere but `self` and `home` (`~` of the `dirs`).
    pub fn check(&self, row: &SessionRow, home: &str) -> Result<(), String> {
        let here = "this machine's allowlist";
        if !self.launchers.contains(&row.launcher) {
            return Err(format!(
                "launcher `{}` is not in {here}",
                printable(&row.launcher)
            ));
        }
        for pair in row.args.chunks(2) {
            let (Some(flag), Some(value)) = (pair.first(), pair.get(1)) else {
                return Err("args must be flag and value pairs".to_owned());
            };
            match self.flags.get(flag) {
                None => {
                    return Err(format!("flag `{}` is not in {here}", printable(flag)));
                }
                Some(shape) if !shape.is_match(value) => {
                    return Err(format!(
                        "the value of `{}` does not match {here}",
                        printable(flag)
                    ));
                }
                Some(_) => {}
            }
        }
        // the value is matched as written: a `~/…` the machine might expand is not expanded
        // here, so what the file allows is what was decided, not where this machine keeps it
        for (key, value) in &row.env {
            match self.env.get(key) {
                None => {
                    return Err(format!("env key `{}` is not in {here}", printable(key)));
                }
                Some(shape) if !shape.is_match(value) => {
                    return Err(format!(
                        "the value of env `{}` does not match {here}",
                        printable(key)
                    ));
                }
                Some(_) => {}
            }
        }
        if let Some(dirs) = &self.dirs {
            // By whole path components: `/a` holds `/a/x` and not `/ab`, and `/` holds every
            // directory there is.
            let key = dir_key(&row.dir, home);
            let key = Path::new(&key);
            let under = dirs.iter().any(|d| key.starts_with(dir_key(d, home)));
            if !under {
                return Err("dir is under none of this machine's allowed directories".to_owned());
            }
        }
        Ok(())
    }
}

/// The message on one line, whatever its line breaks and indentation: an error of this program
/// is one line.
fn one_line(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where this machine keeps its allowlist.
pub fn allow_path(home: &str) -> PathBuf {
    PathBuf::from(home).join(".config/claudecat/fleet-allow.toml")
}

/// The env keys no allowlist may hold, however it is written: each of them says how a program
/// on this machine runs before the program starts (`ENV` and `BASH_ENV` name a file any shell
/// runs, `PROMPT_COMMAND` a line bash runs, `IFS` and `PS4` how it splits what it reads,
/// `LD_*` and `DYLD_*` a library the loader injects, `TMUX` the server a pane talks to, and
/// `PATH`, `HOME`, `SHELL`, `USER` and `LOGNAME` who and where it runs as), so allowing one
/// hands whoever picks the row the machine, not a session (4.5).
const REFUSED_ENV_KEYS: [&str; 12] = [
    "PATH",
    "HOME",
    "SHELL",
    "USER",
    "LOGNAME",
    "IFS",
    "ENV",
    "BASH_ENV",
    "PROMPT_COMMAND",
    "PS4",
    "TMUX",
    // zsh reads its startup files from here: a row would choose what the shell runs
    "ZDOTDIR",
];

/// Whether `key` is one of the env keys no allowlist may hold.
fn is_refused_env_key(key: &str) -> bool {
    REFUSED_ENV_KEYS.contains(&key) || key.starts_with("LD_") || key.starts_with("DYLD_")
}

/// The allowlist a file holds. Anything this cannot read exactly as meant is an error. A key
/// the file does not have keeps the default of its kind; one it has replaces it (a `[flags]`
/// with nothing in it allows no flag, `dirs = []` no directory). `[env]` has no default of its
/// own to keep: without it no env key is allowed, and with it only those it names.
pub fn parse_allow(text: &str) -> Result<Allow, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        launchers: Option<Vec<String>>,
        flags: Option<BTreeMap<String, toml::Value>>,
        dirs: Option<Vec<String>>,
        env: Option<BTreeMap<String, toml::Value>>,
    }
    let malformed = |what: &str| format!("the allowlist is malformed ({what})");
    let file: File = toml::from_str(text).map_err(|e| {
        malformed(&format!(
            "not the expected TOML: {}",
            one_line(&e.to_string())
        ))
    })?;
    let mut allow = Allow::default();
    if let Some(launchers) = file.launchers {
        if launchers.is_empty() {
            return Err(malformed("`launchers` names no launcher"));
        }
        allow.launchers = launchers;
    }
    for launcher in &allow.launchers {
        if !is_bare_name(launcher) {
            return Err(malformed(&format!(
                "launcher `{}` is not a bare name of A-Z a-z 0-9 _ -",
                printable(launcher)
            )));
        }
    }
    if let Some(flags) = file.flags {
        allow.flags.clear();
        for (flag, value) in flags {
            if !(flag.starts_with("--") && is_bare_name(&flag[2..])) {
                return Err(malformed(&format!(
                    "flag `{}` must start with `--` and be one word of A-Z a-z 0-9 _ -",
                    printable(&flag)
                )));
            }
            // after `[flags]` TOML reads `dirs = […]` as a flag of that name
            let pattern = match value {
                toml::Value::String(pattern) => pattern,
                toml::Value::Array(_) if flag == "dirs" => {
                    return Err(malformed(
                        "`dirs` is written after `[flags]`, which makes it a flag: it belongs before",
                    ));
                }
                _ => {
                    return Err(malformed(&format!(
                        "the value of flag `{flag}` must be a string (the pattern of its value)"
                    )));
                }
            };
            allow
                .flags
                .insert(flag, Pattern::new(&pattern).map_err(|e| malformed(&e))?);
        }
    }
    if let Some(dirs) = file.dirs {
        for dir in &dirs {
            dir_rule(dir).map_err(|e| malformed(&format!("a directory of `dirs`: {e}")))?;
        }
        allow.dirs = Some(dirs);
    }
    if let Some(env) = file.env {
        for (key, value) in env {
            // after `[env]` TOML reads `dirs = […]` as a key of the table
            if key == "dirs" {
                if let toml::Value::Array(_) = value {
                    return Err(malformed(
                        "`dirs` is written after `[env]`, which makes it an env key: it belongs before",
                    ));
                }
            }
            if !is_env_key(&key) {
                return Err(malformed(&format!(
                    "env key `{}` {}",
                    printable(&key),
                    ENV_KEY_RULE
                )));
            }
            if is_refused_env_key(&key) {
                return Err(malformed(&format!(
                    "env key `{}` is never allowed: no allowlist may hold PATH, HOME, SHELL, USER, LOGNAME, IFS, ENV, BASH_ENV, PROMPT_COMMAND, PS4, TMUX or an LD_/DYLD_ key, for each says how this machine runs programs",
                    printable(&key)
                )));
            }
            let pattern = match value {
                toml::Value::String(pattern) => pattern,
                _ => {
                    return Err(malformed(&format!(
                        "the value of env `{key}` must be a string (the pattern of its value)"
                    )));
                }
            };
            allow
                .env
                .insert(key, Pattern::new(&pattern).map_err(|e| malformed(&e))?);
        }
    }
    Ok(allow)
}

/// This machine's allowlist: the file at `path` when it exists, the defaults (4.6) when it does
/// not. Nothing else will do in its place: a link there (to a good file or to nothing), a
/// directory, a pipe or a device is an error, never the defaults.
///
/// The file is opened once, without following a link in its place, and everything checked and
/// read after that is the open file's own, so nothing can be swapped in between: a regular
/// file, owned by `uid`, not writable by group or others. Whoever could have written it could
/// put a launcher there, which is the one thing Turso is not allowed to pick. The directory
/// that holds it must be this user's and not writable by group or others either: whoever can
/// put a file there can replace the allowlist with theirs.
pub fn load_allow(path: &Path, uid: u32) -> Result<Allow, String> {
    let said = |what: &str| {
        format!(
            "{}: {what}; no session will be started until it is fixed (the defaults are not used then)",
            path.display()
        )
    };
    // `O_NOFOLLOW`: a link in the file's place is refused by the open itself, so there is no
    // look-then-read to race. `O_NONBLOCK`: opening a pipe to read waits for someone to write
    // into it, before anything could find out what it is.
    let mut file: File = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Allow::default()),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(said(
                "is a symbolic link, not a file; put a regular file there (owned by this user, not writable by group or others)",
            ));
        }
        Err(e) => return Err(said(&format!("cannot read the allowlist ({e})"))),
    };
    let meta = file
        .metadata()
        .map_err(|e| said(&format!("cannot read the allowlist ({e})")))?;
    if !meta.is_file() {
        return Err(said(&format!(
            "is not a regular file (it is {}); move it away and put a regular file there",
            kind_of(&meta)
        )));
    }
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(said(&format!(
            "the allowlist must be owned by this user and not writable by group or others (owner uid {}, mode {:o}; this is uid {uid})",
            meta.uid(),
            meta.mode() & 0o777
        )));
    }
    let held = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let dir = std::fs::metadata(held).map_err(|e| {
        said(&format!(
            "cannot read the directory that holds the allowlist, {} ({e})",
            held.display()
        ))
    })?;
    if !dir.is_dir() || dir.uid() != uid || dir.mode() & 0o022 != 0 {
        return Err(said(&format!(
            "the directory that holds the allowlist ({}) must be owned by this user and not writable by group or others (owner uid {}, mode {:o}; this is uid {uid})",
            held.display(),
            dir.uid(),
            dir.mode() & 0o777
        )));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| said(&format!("cannot read the allowlist ({e})")))?;
    parse_allow(&text).map_err(|e| said(&e))
}

/// What a file is, for a message: everything but a regular file.
fn kind_of(meta: &std::fs::Metadata) -> &'static str {
    let kind = meta.file_type();
    if kind.is_dir() {
        "a directory"
    } else if kind.is_symlink() {
        "a symbolic link"
    } else if kind.is_fifo() {
        "a pipe"
    } else if kind.is_socket() {
        "a socket"
    } else if kind.is_char_device() || kind.is_block_device() {
        "a device"
    } else {
        "of no known kind"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_sessions::{check_row, validate, SessionRow, Start};
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    const HOME: &str = "/home/u";
    /// A file that allows a wrapper and a second flag.
    const FILE: &str = "launchers = [\"claude\", \"zcode_2\"]\n[flags]\n\"--remote-control\" = \"[A-Za-z0-9._-]{1,64}\"\n\"--model\" = \"^[a-z0-9-]+$\"\n";

    /// A row that breaks no rule of 3.1.
    fn row(launcher: &str, args: &[&str], dir: &str) -> SessionRow {
        SessionRow {
            host: "gpu".into(),
            session: "bsrgpu".into(),
            window: None,
            dir: dir.into(),
            name: "Bsr gpu".into(),
            start: Start::Continue,
            launcher: launcher.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: BTreeMap::new(),
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: Vec::new(),
            on_demand: false,
            enabled: true,
            updated_at: "2026-11-28T00:00:00Z".into(),
            squad: None,
        }
    }

    fn held(allow: &Allow, row: &SessionRow) -> Result<(), String> {
        check_row(row).and_then(|()| allow.check(row, HOME))
    }

    #[test]
    fn without_a_file_only_claude_and_remote_control_are_allowed() {
        let allow = Allow::default();
        assert_eq!(
            held(
                &allow,
                &row(
                    "claude",
                    &["--remote-control", "finance-engineering"],
                    "~/c/x"
                )
            ),
            Ok(())
        );
        assert_eq!(held(&allow, &row("claude", &[], "~/c/x")), Ok(()));
        let long = "a".repeat(65);
        let not_launcher = "is not in this machine's allowlist";
        let not_flag = "is not in this machine's allowlist";
        for (launcher, args, why) in [
            (
                "zcode",
                vec!["--remote-control", "finance-engineering"],
                format!("launcher `zcode` {not_launcher}"),
            ),
            (
                "./claude",
                vec![],
                "launcher must be a bare name of A-Z a-z 0-9 _ -".to_owned(),
            ),
            (
                "/bin/sh",
                vec![],
                "launcher must be a bare name of A-Z a-z 0-9 _ -".to_owned(),
            ),
            (
                "claude",
                vec!["--model", "opus"],
                format!("flag `--model` {not_flag}"),
            ),
            (
                "claude",
                vec!["-p", "x"],
                "args: every flag must start with -- and be one word of A-Z a-z 0-9 _ -".to_owned(),
            ),
            (
                "claude",
                vec!["--remote-control", "two words"],
                "the value of `--remote-control` does not match this machine's allowlist"
                    .to_owned(),
            ),
            (
                "claude",
                vec!["--remote-control", "ok;rm -rf /"],
                "the value of `--remote-control` does not match this machine's allowlist"
                    .to_owned(),
            ),
            (
                "claude",
                vec!["--remote-control", ""],
                "the value of `--remote-control` does not match this machine's allowlist"
                    .to_owned(),
            ),
            (
                "claude",
                vec!["--remote-control", "--dangerously-skip-permissions"],
                "args value must not start with - (the launcher would read it as a flag)"
                    .to_owned(),
            ),
            (
                "claude",
                vec!["--remote-control", long.as_str()],
                "the value of `--remote-control` does not match this machine's allowlist"
                    .to_owned(),
            ),
        ] {
            let got = match held(&allow, &row(launcher, &args, "~/c/x")) {
                Err(e) => e,
                Ok(()) => panic!("{launcher} {args:?} was allowed"),
            };
            assert_eq!(got, why, "{launcher} {args:?}");
        }
    }

    #[test]
    fn a_file_adds_launchers_and_flags() {
        let allow = parse_allow(FILE).unwrap();
        assert_eq!(
            held(
                &allow,
                &row(
                    "zcode_2",
                    &["--model", "opus-4", "--remote-control", "fin"],
                    "~/c/x"
                )
            ),
            Ok(())
        );
        for (args, why) in [
            (
                vec!["--bad", "x"],
                "flag `--bad` is not in this machine's allowlist".to_owned(),
            ),
            (
                vec!["--model", "Opus"],
                "the value of `--model` does not match this machine's allowlist".to_owned(),
            ),
            (
                vec!["--model", "a b"],
                "the value of `--model` does not match this machine's allowlist".to_owned(),
            ),
            (
                vec!["--model", "opus", "--resume", "x"],
                "flag `--resume` is not in this machine's allowlist".to_owned(),
            ),
        ] {
            assert_eq!(
                held(&allow, &row("claude", &args, "~/c/x")).unwrap_err(),
                why,
                "{args:?}"
            );
        }
        assert!(held(&allow, &row("zcode", &[], "~/c/x")).is_err());
    }

    #[test]
    fn a_file_that_cannot_be_read_exactly_as_meant_is_an_error_never_the_defaults() {
        let launchers = "launchers = [\"claude\", \"zcode\"]\n";
        let flag =
            |pattern: &str| format!("{launchers}[flags]\n\"--remote-control\" = \"{pattern}\"\n");
        for bad in [
            // not TOML, or not the shape of this file
            "launchers = [",
            "launchers = \"claude\"\n",
            "launchers = [1]\n",
            "launcher = [\"claude\"]\n",
            "[flags]\n\"--remote-control\" = \"x\"\ndirs = [\"~/a\"]\n", // after `[flags]` it is a flag
            "flags = []\n",
            // a launcher that is not a bare name (4.6: no path, nothing that splits into words)
            "launchers = [\"./claude\"]\n",
            "launchers = [\"/bin/sh\"]\n",
            "launchers = [\"claude --x\"]\n",
            "launchers = [\"a'b\"]\n",
            "launchers = [\"claude\u{3}\"]\n",
            "launchers = [\"\"]\n",
            "launchers = []\n",
            // a flag that is not a flag
            &format!("{launchers}[flags]\n\"remote-control\" = \"x\"\n"),
            &format!("{launchers}[flags]\n\"-p\" = \"x\"\n"),
            &format!("{launchers}[flags]\n\"--re mote\" = \"x\"\n"),
            &format!("{launchers}[flags]\n\"--x\" = 5\n"),
            // a pattern that is not one
            &flag("("),
            &flag("[z-a]"),
            &flag("(?=x)"),
            &flag("a{2,1}"),
            &flag("*"),
            &flag("x{1000000}"), // compiles to more than the regex crate allows
            // a directory that a row could not have
            &format!("{launchers}dirs = [\"relative\"]\n"),
            &format!("{launchers}dirs = [\"~other/x\"]\n"),
            &format!("{launchers}dirs = [\"~/a\u{1b}\"]\n"),
        ] {
            let err = parse_allow(bad).unwrap_err();
            assert!(err.contains("malformed"), "{bad:?}: {err}");
        }
        // what is allowed: nothing, launchers alone, flags alone, directories alone. A key the
        // file does not have keeps the default of its kind.
        assert_eq!(parse_allow("").unwrap(), Allow::default());
        let wrappers = parse_allow("launchers = [\"zcode\"]\n").unwrap();
        assert_eq!(wrappers.launchers, ["zcode"]);
        assert_eq!(wrappers.check(&row("zcode", &[], "~/c/x"), HOME), Ok(()));
        assert_eq!(wrappers.flags, Allow::default().flags);
        // a `[flags]` with nothing in it allows no flag; `launchers = []` names nothing to run
        assert!(parse_allow("[flags]\n")
            .unwrap()
            .check(&row("claude", &["--remote-control", "x"], "~/c/x"), HOME)
            .is_err());
        assert!(parse_allow("launchers = []\n").is_err());
        assert_eq!(
            parse_allow("dirs = [\"~/a\"]\n").unwrap(),
            Allow {
                dirs: Some(vec!["~/a".into()]),
                ..Allow::default()
            }
        );
    }

    #[test]
    fn dirs_keeps_every_row_under_one_of_the_prefixes() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap();
        fs::create_dir_all(t.path().join("a/x")).unwrap();
        std::os::unix::fs::symlink("a", t.path().join("alias")).unwrap();
        let allow = parse_allow("launchers = [\"claude\"]\ndirs = [\"~/a\", \"~/b\"]\n").unwrap();
        let why = "dir is under none of this machine's allowed directories";
        for dir in ["~", "/elsewhere", "~/ab/x", "~/a/../c", "/srv/a/x"] {
            let r = row("claude", &[], dir);
            assert_eq!(allow.check(&r, home).unwrap_err(), why, "{dir}");
        }
        for dir in [
            "~/a",
            "~/a/x",
            "~/a/x/y",
            "~/b",
            "~/b/x",
            &format!("{home}/a/x"),
        ] {
            assert_eq!(allow.check(&row("claude", &[], dir), home), Ok(()), "{dir}");
        }
        // compared by where the directory really is: a link into `~/a` is under `~/a`
        assert_eq!(allow.check(&row("claude", &[], "~/alias/x"), home), Ok(()));
        // and a directory that is not made yet is under an allowed one by where that one really
        // is: through the link that is allowed, or through the directory it leads to. (Refused
        // on a Mac before, where the temporary home is `/var/…`, a link: one was compared by
        // where it really is and the other by its text.)
        let linked = parse_allow("launchers = [\"claude\"]\ndirs = [\"~/alias\"]\n").unwrap();
        assert_eq!(
            linked.check(&row("claude", &[], "~/alias/x/new"), home),
            Ok(())
        );
        assert_eq!(
            linked.check(&row("claude", &[], "~/a/new"), home),
            Ok(()),
            "by the name of the directory the link leads to"
        );
        assert_eq!(
            linked
                .check(&row("claude", &[], "~/ab/new"), home)
                .unwrap_err(),
            why
        );
        // an empty list allows none; no list allows all
        assert_eq!(
            parse_allow("dirs = []\n")
                .unwrap()
                .check(&row("claude", &[], "/etc"), home)
                .unwrap_err(),
            why
        );
        assert_eq!(
            Allow::default().check(&row("claude", &[], "/etc"), home),
            Ok(())
        );
        assert_eq!(
            validate(&row("zcode", &[], "/etc"), &allow, home).unwrap_err(),
            "launcher `zcode` is not in this machine's allowlist"
        );
    }

    #[test]
    fn the_allowlist_is_read_only_from_a_file_this_user_owns_and_no_one_else_can_write() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".config/claudecat");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let path = allow_path(t.path().to_str().unwrap());
        assert_eq!(path, t.path().join(".config/claudecat/fleet-allow.toml"));
        let me = unsafe { libc::geteuid() };
        let refused = |how: &str| {
            let err = load_allow(&path, me).unwrap_err();
            assert!(err.contains(&path.display().to_string()), "{err}");
            assert!(err.contains(how), "{err}");
            assert!(err.contains("no session will be started"), "{err}");
        };
        // no file: the defaults
        assert_eq!(load_allow(&path, me).unwrap(), Allow::default());
        fs::write(&path, "launchers = [\"claude\", \"zcode\"]\n").unwrap();
        for mode in [0o600, 0o400, 0o640] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(
                load_allow(&path, me)
                    .unwrap()
                    .check(&row("zcode", &[], "~/x"), HOME)
                    .is_ok(),
                "{mode:o}"
            );
        }
        // writable by the group, by others, or both
        for mode in [0o660, 0o606, 0o666, 0o620, 0o777] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            refused("writable by group or others");
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // owned by someone else (read as that someone's uid, since only root can chown)
        assert!(load_allow(&path, me + 1)
            .unwrap_err()
            .contains("owned by this user"));
        // malformed: an error, not the defaults
        fs::write(&path, "launchers = [\n").unwrap();
        refused("malformed");
        fs::write(&path, "launchers = [\"./claude\"]\n").unwrap();
        refused("malformed");
    }

    #[test]
    fn a_pattern_is_matched_against_the_whole_value_however_it_is_anchored() {
        let anchorless = Pattern::new("[A-Za-z0-9._-]{1,64}").unwrap();
        let anchored = Pattern::new("^[A-Za-z0-9._-]{1,64}$").unwrap();
        for p in [&anchorless, &anchored] {
            assert!(p.is_match("finance-engineering"));
            assert!(p.is_match("a"));
            assert!(p.is_match(&"a".repeat(64)));
            for no in [
                "ok; rm -rf /",
                "two words",
                "",
                &"a".repeat(65),
                "a\nb",
                "é",
            ] {
                assert!(!p.is_match(no), "{no:?}");
            }
        }
        let word = |p: &str| Pattern::new(p).unwrap();
        assert!(word("cat|dog").is_match("cat"));
        assert!(word("cat|dog").is_match("dog"));
        assert!(!word("cat|dog").is_match("catdog"));
        assert!(!word("cat|dog").is_match("a cat"));
        assert!(word("^(ab|cd)+$").is_match("abcdab"));
        assert!(!word("^(ab|cd)+$").is_match("abcda"));
        assert!(word("a{2,3}").is_match("aaa"));
        assert!(word("a{2,3}").is_match("aa"));
        assert!(!word("a{2,3}").is_match("a"));
        assert!(!word("a{2,3}").is_match("aaaa"));
        assert!(word("a{3}").is_match("aaa"));
        assert!(!word("a{3}").is_match("aa"));
        assert!(word("ab?c").is_match("ac"));
        assert!(word("ab?c").is_match("abc"));
        assert!(!word("ab?c").is_match("abbc"));
        assert!(word("[^a-c]").is_match("d"));
        assert!(!word("[^a-c]").is_match("b"));
        assert!(word("[]-]").is_match("]"));
        assert!(word(r"\d{3}-\w+").is_match("123-ab_1"));
        assert!(!word(r"\d{3}-\w+").is_match("12a-ab_1"));
        assert!(!word(r"\D").is_match("5"));
        assert!(!word(r"\s").is_match("x"));
        assert!(word(r"\S").is_match("x"));
        assert!(word("a.c").is_match("a.c"));
        assert!(word("a.c").is_match("abc"));
        assert!(word("a.c").is_match("aéc"));
        assert!(!word("a.c").is_match("ac"));
        assert!(!word("a.c").is_match("a\nc"));
        assert!(word(r"\.").is_match("."));
        assert!(!word(r"\.").is_match("a"));
        assert!(word("").is_match(""));
        assert!(!word("").is_match("a"));
        assert!(word("(a*)*b").is_match("aaab"));
        assert!(word("(a*)*b").is_match("b"));
        for bad in [
            "(", ")", "a)", "[", "[a", "*", "+a", "?", "a{2,1}", "(?=x)", "(?<=x)", "[a-\\d]",
            "a{,2}",
        ] {
            assert!(Pattern::new(bad).is_err(), "{bad:?}");
        }
    }
    // ---- the fixes of the review ------------------------------------------------------

    #[test]
    fn a_link_a_fifo_a_directory_or_a_directory_others_can_write_is_an_error_never_the_defaults() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".config/claudecat");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let path = allow_path(t.path().to_str().unwrap());
        let me = unsafe { libc::geteuid() };
        let refused = |how: &str| {
            let err = load_allow(&path, me).unwrap_err();
            assert!(err.contains(&path.display().to_string()), "{how}: {err}");
            assert!(err.contains(how), "{how}: {err}");
            assert!(err.contains("no session will be started"), "{how}: {err}");
        };
        // a file that would be fine by itself
        let good = "launchers = [\"claude\", \"zcode\"]\n";
        // a link to it: refused, whatever it points at
        let elsewhere = t.path().join("elsewhere.toml");
        fs::write(&elsewhere, good).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        refused("symbolic link");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(t.path().join("nowhere.toml"), &path).unwrap();
        refused("symbolic link");
        fs::remove_file(&path).unwrap();
        // a directory where the file should be
        fs::create_dir(&path).unwrap();
        refused("not a regular file");
        fs::remove_dir(&path).unwrap();
        // a FIFO: opening one to read waits for a writer, so this must not wait
        let named = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(named.as_ptr(), 0o600) }, 0);
        let (said, heard) = std::sync::mpsc::channel();
        let at = path.clone();
        std::thread::spawn(move || {
            let _ = said.send(load_allow(&at, me).map(|a| a.launchers));
        });
        let got = heard
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("load_allow did not return while a FIFO was at the path");
        let err = got.unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        fs::remove_file(&path).unwrap();
        // the file itself is fine now
        fs::write(&path, good).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            load_allow(&path, me).unwrap().launchers,
            ["claude", "zcode"]
        );
        // in a directory that the group or others can write, it is not: whoever can put a file
        // there can replace the allowlist
        for mode in [0o777, 0o775, 0o733, 0o722] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            refused("directory that holds the allowlist");
        }
        // the directory as it should be again: the file is read
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            load_allow(&path, me).unwrap().launchers,
            ["claude", "zcode"]
        );
        // no file and no directory: the defaults
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert_eq!(load_allow(&path, me).unwrap(), Allow::default());
    }

    #[test]
    fn dirs_compares_whole_path_components() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap();
        fs::create_dir_all(t.path().join("a")).unwrap();
        fs::create_dir_all(t.path().join("ab")).unwrap();
        let allow = |dirs: &str| parse_allow(&format!("dirs = [{dirs}]\n")).unwrap();
        let why = "dir is under none of this machine's allowed directories";
        // `/` holds every directory there is
        let root = allow("\"/\"");
        for dir in ["/", "/work", "/work/x", "~", "~/x"] {
            assert_eq!(root.check(&row("claude", &[], dir), home), Ok(()), "{dir}");
        }
        // `/a` is a prefix of `/ab` as text, not as a path
        let a = allow("\"/a\"");
        for dir in ["/a", "/a/x", "/a/b/c"] {
            assert_eq!(a.check(&row("claude", &[], dir), home), Ok(()), "{dir}");
        }
        // the same with `~`, which is this machine's home
        let tilde = allow("\"~/a\"");
        for dir in ["~/a", "~/a/x", &format!("{home}/ab/../a/y")] {
            assert_eq!(tilde.check(&row("claude", &[], dir), home), Ok(()), "{dir}");
        }
        for dir in ["~", "~/ab", "~/a/../b"] {
            assert_eq!(
                tilde.check(&row("claude", &[], dir), home).unwrap_err(),
                why,
                "{dir}"
            );
        }
        for dir in ["/ab", "/ab/x", "/", "/b", "~", "~/ab", "/a/../ab"] {
            assert_eq!(
                a.check(&row("claude", &[], dir), home).unwrap_err(),
                why,
                "{dir}"
            );
        }
        // one of several, each by whole components
        let both = allow("\"/a\", \"/ab\"");
        assert_eq!(both.check(&row("claude", &[], "/ab/x"), home), Ok(()));
        assert_eq!(
            both.check(&row("claude", &[], "/abc"), home).unwrap_err(),
            why
        );
    }

    #[test]
    fn env_keys_come_from_the_env_table_and_none_is_allowed_without_it() {
        let mut r = row("claude", &[], "~/c/x");
        r.env = BTreeMap::from([("CLAUDE_CONFIG_DIR".to_owned(), "~/.claude-work".to_owned())]);
        // no file, and a file with no [env] or an empty one: no env key is allowed at all
        for allow in [
            Allow::default(),
            parse_allow("launchers = [\"claude\"]\n").unwrap(),
            parse_allow("launchers = [\"claude\"]\n[env]\n").unwrap(),
        ] {
            assert_eq!(
                held(&allow, &r).unwrap_err(),
                "env key `CLAUDE_CONFIG_DIR` is not in this machine's allowlist",
                "a row's env is refused unless the machine allows the key"
            );
        }
        // the file allows the key, and the value is matched as written (`~` not expanded)
        let allow = parse_allow(
            "launchers = [\"claude\"]\n[env]\nCLAUDE_CONFIG_DIR = \"~/\\\\.claude-[a-z]+\"\n",
        )
        .unwrap();
        assert_eq!(held(&allow, &r), Ok(()));
        r.env.insert(
            "CLAUDE_CONFIG_DIR".to_owned(),
            "/home/u/.claude-work".to_owned(),
        );
        assert_eq!(
            held(&allow, &r).unwrap_err(),
            "the value of env `CLAUDE_CONFIG_DIR` does not match this machine's allowlist"
        );
        // a key the file does not name, whatever its value
        r.env = BTreeMap::from([("NO_COLOR".to_owned(), "1".to_owned())]);
        assert_eq!(
            held(&allow, &r).unwrap_err(),
            "env key `NO_COLOR` is not in this machine's allowlist"
        );
    }

    #[test]
    fn an_env_key_that_decides_how_programs_run_may_never_be_in_the_allowlist() {
        let file = |key: &str| format!("launchers = [\"claude\"]\n[env]\n\"{key}\" = \".*\"\n");
        for key in [
            "PATH",
            "HOME",
            "SHELL",
            "USER",
            "LOGNAME",
            "IFS",
            "ENV",
            "BASH_ENV",
            "PROMPT_COMMAND",
            "PS4",
            "TMUX",
            "ZDOTDIR",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
        ] {
            let err = parse_allow(&file(key)).unwrap_err();
            assert!(err.contains("malformed"), "{key}: {err}");
            assert!(err.contains(key), "{key}: {err}");
        }
        // a key no row could name, a value that is not a string or not a pattern, and `dirs`
        // written after `[env]`, which TOML makes a key of the table
        for bad in [
            "launchers = [\"claude\"]\n[env]\n\"lower\" = \".*\"\n",
            "launchers = [\"claude\"]\n[env]\n\"1A\" = \".*\"\n",
            "launchers = [\"claude\"]\n[env]\n\"A\" = 5\n",
            "launchers = [\"claude\"]\n[env]\n\"A\" = \"(\"\n",
        ] {
            let err = parse_allow(bad).unwrap_err();
            assert!(err.contains("malformed"), "{bad}: {err}");
        }
        let err = parse_allow("launchers = [\"claude\"]\n[env]\ndirs = [\"~/a\"]\n").unwrap_err();
        assert!(err.contains("`dirs` is written after `[env]`"), "{err}");
    }

    #[test]
    fn a_pattern_is_the_regex_crate_s() {
        let p = |pattern: &str| Pattern::new(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"));
        // what the hand-written engine of the first attempt could not read
        assert!(p(r"\bfoo\b").is_match("foo"));
        assert!(!p(r"\bfoo\b").is_match("foobar"));
        assert!(p("ab+?").is_match("abbb"));
        assert!(p("(?i)abc").is_match("ABC"));
        assert!(!p("(?i)abc").is_match("abd"));
        assert!(p(r"\p{L}+").is_match("claude"));
        assert!(!p(r"\p{L}+").is_match("c1"));
        assert!(p("[[:digit:]]{3}").is_match("123"));
        assert!(!p("[[:digit:]]{3}").is_match("12a"));
        // what it has no room for is an error like any other
        assert!(Pattern::new("x{1000000}").is_err());
        assert!(Pattern::new(r"\Qa.b\E").is_err());
        // its classes are Unicode: whoever wants ASCII writes `(?-u)` or the range out
        assert!(p(r"\d+").is_match("\u{663}\u{664}"));
        assert!(!p(r"(?-u)\d+").is_match("\u{663}"));
        assert!(p(r"(?-u)\d+").is_match("12"));
        assert!(!p("[0-9]+").is_match("\u{663}"));
        assert!(p(".").is_match("é"));
    }
}
