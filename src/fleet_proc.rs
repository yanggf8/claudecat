//! The process tree of a pane, and the `claude` processes of this uid (design 4.2), behind a
//! trait. A pane is read from `#{pane_pid}` itself downward, never from
//! `#{pane_current_command}`; a process is Claude Code when its `comm` is `claude`
//! (`fleet::is_claude_comm`, the rule the fleet session scan uses too).
use crate::fleet::{
    has_exited, is_claude_comm, ppid_map, read_claude, stat_fields, ProcDir, ProcRead,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

/// One process, as far as ensure is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proc {
    /// `/proc/<pid>/comm`: the executable's name, 15 bytes at most. Not argv[0]: a login shell
    /// is `-zsh` in argv and `zsh` here.
    pub comm: String,
    pub pgid: u32,
    /// The foreground process group of the terminal the process is on; `None` when it has no
    /// terminal (`-1` in `/proc`): a daemon, or anything started from nowhere in particular.
    pub tpgid: Option<u32>,
    /// Only read for `claude`: where its conversation runs.
    pub cwd: Option<String>,
    /// `comm` is `tmux` and its command line has no `-L`/`-S`: a server of the default socket,
    /// or a client of one.
    pub default_socket_tmux: bool,
    /// `stat` field 22, the start time in clock ticks after boot: what tells this process from an
    /// earlier one that had its pid. Only read for `claude`, and for what is named by a version
    /// (`2.1.334`), as a background session of Claude Code is.
    pub start: Option<u64>,
}

/// Every process of this uid (`procs`, by pid) and every process's parent (`ppids`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcSnapshot {
    pub procs: BTreeMap<u32, Proc>,
    pub ppids: BTreeMap<u32, u32>,
}

/// How far down a tree is walked: deeper than any real one, and the end of a cycle in a
/// corrupt parent table.
const WALK_CAP: usize = 4096;

impl ProcSnapshot {
    pub fn new(procs: BTreeMap<u32, Proc>, ppids: BTreeMap<u32, u32>) -> ProcSnapshot {
        ProcSnapshot { procs, ppids }
    }

    pub fn comm(&self, pid: u32) -> Option<&str> {
        self.procs.get(&pid).map(|p| p.comm.as_str())
    }

    /// `pid` itself and everything below it. A cycle in a corrupt parent table cannot make the
    /// walk loop.
    pub fn below(&self, pid: u32) -> Vec<u32> {
        let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (&child, &parent) in &self.ppids {
            children.entry(parent).or_default().push(child);
        }
        let mut out = Vec::new();
        let mut stack = vec![pid];
        while let Some(p) = stack.pop() {
            if out.contains(&p) || out.len() >= WALK_CAP {
                continue;
            }
            out.push(p);
            if let Some(kids) = children.get(&p) {
                stack.extend(kids.iter().rev());
            }
        }
        out
    }

    /// Whether `pid` or anything below it is Claude Code: the whole tree, so a claude that is
    /// suspended behind its shell, or running under a wrapper, is seen too.
    pub fn has_claude_below(&self, pid: u32) -> bool {
        self.below(pid)
            .into_iter()
            .any(|p| self.comm(p).is_some_and(is_claude_comm))
    }

    pub fn is_below(&self, pid: u32, ancestor: u32) -> bool {
        pid == ancestor || self.below(ancestor).contains(&pid)
    }

    /// This uid's `claude` processes, each with its working directory (`?` where it cannot be
    /// read).
    pub fn claudes(&self) -> Vec<(u32, String)> {
        self.procs
            .iter()
            .filter(|(_, p)| is_claude_comm(&p.comm))
            .map(|(&pid, p)| (pid, p.cwd.clone().unwrap_or_else(|| "?".to_owned())))
            .collect()
    }

    /// This uid's `claude` processes whose working directory cannot be read: where they run
    /// cannot be told, so neither can that they are not in a given directory.
    pub fn claudes_unreadable(&self) -> Vec<u32> {
        self.procs
            .iter()
            .filter(|(_, p)| is_claude_comm(&p.comm) && p.cwd.is_none())
            .map(|(&pid, _)| pid)
            .collect()
    }

    /// The processes, other than `pid` itself, in the foreground group of `pid`'s terminal: a
    /// job started without job control stays in its shell's group, behind a prompt that looks
    /// idle. None when `pid` is gone or has no terminal.
    pub fn others_in_foreground(&self, pid: u32) -> Vec<u32> {
        let Some(tpgid) = self.procs.get(&pid).and_then(|p| p.tpgid) else {
            return Vec::new();
        };
        self.procs
            .iter()
            .filter(|(&other, p)| other != pid && p.pgid == tpgid)
            .map(|(&other, _)| other)
            .collect()
    }

    /// Whether `pid`'s process group is the foreground group of its terminal: the shell has
    /// nothing in front of it. A process without a terminal is in front of nobody, so it is not
    /// one. It does not say that the prompt is empty (4.2).
    pub fn is_foreground(&self, pid: u32) -> bool {
        self.procs
            .get(&pid)
            .is_some_and(|p| p.tpgid == Some(p.pgid))
    }

    /// The pid in the foreground of `pid`'s terminal when that is not `pid` itself:
    /// below `pid`, in the foreground process group of its terminal.
    pub fn foreground_pid(&self, pid: u32) -> Option<u32> {
        let tpgid = self.procs.get(&pid)?.tpgid?;
        self.below(pid)
            .into_iter()
            .skip(1)
            .find(|&p| self.procs.get(&p).is_some_and(|q| q.pgid == tpgid))
    }

    /// The program in the foreground of `pid`'s terminal when that is not `pid` itself.
    pub fn foreground_program(&self, pid: u32) -> Option<String> {
        self.foreground_pid(pid)
            .and_then(|p| self.comm(p).map(str::to_owned))
    }

    pub fn has_default_socket_tmux(&self) -> bool {
        self.procs.values().any(|p| p.default_socket_tmux)
    }
}

/// Which kind of login a claude process runs with, as its environment tells it: a subscription
/// (a real Claude account login, the only kind remote control works under) or a gateway
/// (API-key/`ANTHROPIC_AUTH_TOKEN` auth, e.g. a router wrapper: remote control is off by
/// design and is never a fault). Serialized as `"subscription"` / `"gateway"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeVariant {
    Subscription,
    Gateway,
}

impl ClaudeVariant {
    pub fn name(self) -> &'static str {
        match self {
            ClaudeVariant::Subscription => "subscription",
            ClaudeVariant::Gateway => "gateway",
        }
    }
}

/// The variant an environment tells: `Gateway` when the first `ANTHROPIC_AUTH_TOKEN` or
/// `ANTHROPIC_API_KEY` it carries is non-empty (first value wins, as glibc `getenv` gives it),
/// `Subscription` when the environment was read and neither is — only presence is ever looked
/// at, the values themselves are discarded. `None`: nothing to read (an empty environment is
/// cannot-tell, as `claude_aib_name` treats it).
fn variant_from_environ(environ: &[u8]) -> Option<ClaudeVariant> {
    if environ.is_empty() {
        return None;
    }
    let mut auth_token: Option<bool> = None;
    let mut api_key: Option<bool> = None;
    for entry in environ.split(|byte| *byte == 0) {
        if let Some(value) = entry.strip_prefix(b"ANTHROPIC_AUTH_TOKEN=".as_slice()) {
            if auth_token.is_none() {
                auth_token = Some(!value.is_empty());
            }
        } else if let Some(value) = entry.strip_prefix(b"ANTHROPIC_API_KEY=".as_slice()) {
            if api_key.is_none() {
                api_key = Some(!value.is_empty());
            }
        }
    }
    Some(if auth_token == Some(true) || api_key == Some(true) {
        ClaudeVariant::Gateway
    } else {
        ClaudeVariant::Subscription
    })
}

/// A model name worth recording: non-empty, at most 128 characters, no control characters.
/// Anything else is cannot-tell, never a guess at what was meant.
fn sanitized_model(value: &str) -> Option<String> {
    if value.is_empty() || value.chars().count() > 128 || value.chars().any(char::is_control) {
        None
    } else {
        Some(value.to_owned())
    }
}

/// The one model a claude's `--settings` argument names: its `availableModels` array, only
/// when it holds exactly one string. Several entries are ambiguous and told as none.
fn model_from_settings(cmdline: &[u8]) -> Option<String> {
    let mut words = cmdline.split(|byte| *byte == 0);
    let flag = b"--settings".as_slice();
    let settings = loop {
        let word = words.next()?;
        if word == flag {
            break words.next()?;
        }
        if let Some([b'=', json @ ..]) = word.strip_prefix(flag) {
            break json;
        }
    };
    if settings.is_empty() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(settings).ok()?;
    let models = json.get("availableModels")?.as_array()?;
    match models.as_slice() {
        [only] => only.as_str().and_then(sanitized_model),
        _ => None,
    }
}

/// The process tree, read each time it is asked for: a pane is judged again right before
/// anything is typed into it, and that judgement must not be an older one.
pub trait ProcTree {
    fn snapshot(&self) -> ProcSnapshot;

    /// A claude process's `CLAUDE_CONFIG_DIR`, from its environment where the machine lets that
    /// be read (`/proc/<pid>/environ`, this uid's own to open): only that one variable is ever
    /// looked for, and only an absolute path counts. `None` where it cannot be read — another
    /// OS, another user, unreadable — and the process's own file is then looked for under
    /// `~/.claude`, with the own-file check deciding whether what is found is that process's.
    fn claude_config_dir(&self, _pid: u32) -> Option<String> {
        None
    }

    /// The name a claude process was started with for its remote control (`--remote-control
    /// <name>` or `--remote-control=<name>` on its command line): only that one value is ever looked for. `None` where it
    /// cannot be told — no such flag with a value, or the command line cannot be read.
    fn remote_control_name(&self, _pid: u32) -> Option<String> {
        None
    }

    /// Which kind of login a claude process runs with (`ClaudeVariant`), from the presence of
    /// `ANTHROPIC_AUTH_TOKEN`/`ANTHROPIC_API_KEY` in its environment: only whether a value is
    /// there and non-empty is ever looked at — the values are never retained, logged or
    /// serialized. `None` where the environment cannot be read — another OS, another user,
    /// unreadable — and no variant is then invented from ignorance.
    fn claude_variant(&self, _pid: u32) -> Option<ClaudeVariant> {
        None
    }

    /// The model a claude process runs with, where it can be told without guessing: a non-empty
    /// `ANTHROPIC_MODEL` in its environment wins; failing that, the single entry of its
    /// `--settings` argument's `availableModels`. `None` where it cannot be told — unreadable,
    /// several entries, or a value that is not a sane model name. Model names are no secret;
    /// nothing else of the environment or the command line is looked for.
    fn claude_model(&self, _pid: u32) -> Option<String> {
        None
    }

    /// A marker string for classifying the program a process is: its executable
    /// path and its command line, as read here. Only ever used to tell a renamed
    /// launcher from its `comm` — an nvm codex runs as `node`, so its `comm`
    /// names the interpreter, not the program — and only the classification is
    /// kept by the caller, never this text. `None` where it cannot be read.
    fn program_hint(&self, _pid: u32) -> Option<String> {
        None
    }
}

/// `/proc` (or a directory laid out like it) of one uid. Reads `comm`, `stat`, the directory's
/// owner, `cwd` of `claude` processes only, and the command line of `tmux` processes (and, asked
/// for one by pid, of a `claude`'s). A
/// process that has exited (`stat` state `Z`, unreaped, or `X`) is left out: it runs nothing.
pub struct ProcFs {
    pub root: PathBuf,
    pub uid: u32,
}

/// One process as the snapshot keeps it; `None`: it is not one of the snapshot's.
fn read_process(p: &impl ProcRead, uid: u32) -> Option<Proc> {
    if p.uid() != Some(uid) {
        return None;
    }
    let comm = p.comm()?;
    let claude = is_claude_comm(&comm);
    // A process that has exited is left out. For a claude, `read_claude` also reads its
    // directory, and leaves out one that left while it was read: that must not pass for a claude
    // whose directory is unknown (which makes every row indeterminate).
    let (fields, cwd) = if claude {
        read_claude(p, uid)?
    } else {
        (p.stat().filter(|f| !has_exited(f))?, None)
    };
    // after `(comm)`: state ppid pgrp session tty_nr tpgid
    let pgid = fields.get(2)?.parse::<u32>().ok()?;
    // `-1`: no terminal. Not a reason not to see the process -- the tmux server is a
    // daemon, and a claude may be started from nowhere in particular.
    let tpgid = u32::try_from(fields.get(5)?.parse::<i64>().ok()?).ok();
    let default_socket_tmux = comm == "tmux" && p.cmdline().is_some_and(|c| !names_own_socket(&c));
    // field 22 is the 20th after `(comm)`
    let start = (claude || crate::fleet::named_like_a_version(&comm))
        .then(|| fields.get(19).and_then(|s| s.parse::<u64>().ok()))
        .flatten();
    Some(Proc {
        comm,
        pgid,
        tpgid,
        cwd,
        default_socket_tmux,
        start,
    })
}

impl ProcTree for ProcFs {
    fn snapshot(&self) -> ProcSnapshot {
        let ppids = ppid_map(&self.root);
        let procs = ppids
            .keys()
            .filter_map(|&pid| {
                let dir = self.root.join(pid.to_string());
                read_process(&ProcDir(&dir), self.uid).map(|p| (pid, p))
            })
            .collect();
        ProcSnapshot { procs, ppids }
    }

    fn remote_control_name(&self, pid: u32) -> Option<String> {
        let dir = self.root.join(pid.to_string());
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(self.uid) {
            return None;
        }
        let cmdline = fs::read(dir.join("cmdline")).ok()?;
        let mut words = cmdline.split(|byte| *byte == 0);
        let flag = crate::fleet_ensure::REMOTE_CONTROL_FLAG.as_bytes();
        let name = loop {
            match words.next()?.strip_prefix(flag) {
                Some([]) => break words.next()?,
                Some([b'=', name @ ..]) => break name,
                _ => {}
            }
        };
        let name = std::str::from_utf8(name).ok()?;
        (!name.is_empty() && !name.starts_with('-')).then(|| name.to_owned())
    }

    fn claude_config_dir(&self, pid: u32) -> Option<String> {
        let dir = self.root.join(pid.to_string());
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(self.uid) {
            return None;
        }
        let environ = fs::read(dir.join("environ")).ok()?;
        environ
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .find_map(|entry| {
                std::str::from_utf8(entry)
                    .ok()?
                    .strip_prefix("CLAUDE_CONFIG_DIR=")
                    .filter(|dir| dir.starts_with('/'))
                    .map(str::to_owned)
            })
    }

    fn claude_variant(&self, pid: u32) -> Option<ClaudeVariant> {
        let dir = self.root.join(pid.to_string());
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(self.uid) {
            return None;
        }
        let environ = fs::read(dir.join("environ")).ok()?;
        variant_from_environ(&environ)
    }

    fn claude_model(&self, pid: u32) -> Option<String> {
        let dir = self.root.join(pid.to_string());
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(self.uid) {
            return None;
        }
        if let Ok(environ) = fs::read(dir.join("environ")) {
            let key = b"ANTHROPIC_MODEL=".as_slice();
            if let Some(value) = environ
                .split(|byte| *byte == 0)
                .filter_map(|entry| entry.strip_prefix(key))
                .next()
                .filter(|value| !value.is_empty())
            {
                // the environment names the model, even when what it names is not sane: that
                // is cannot-tell, not a cue to guess from the command line instead
                return std::str::from_utf8(value).ok().and_then(sanitized_model);
            }
        }
        let cmdline = fs::read(dir.join("cmdline")).ok()?;
        model_from_settings(&cmdline)
    }

    fn program_hint(&self, pid: u32) -> Option<String> {
        let dir = self.root.join(pid.to_string());
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(self.uid) {
            return None;
        }
        let exe = fs::read_link(dir.join("exe"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cmdline = fs::read(dir.join("cmdline"))
            .map(|bytes| {
                bytes
                    .split(|b| *b == 0)
                    .filter(|word| !word.is_empty())
                    .map(|word| String::from_utf8_lossy(word).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let hint = format!("{exe} {cmdline}").trim().to_owned();
        (!hint.is_empty()).then_some(hint.chars().take(4096).collect())
    }
}

impl ProcFs {
    /// The `AIB_NAME` a running claude was started with, from its environment: only that one
    /// variable is looked for. `Some(None)`: the environment was read and has none. `None`:
    /// cannot be told — no process of this uid by that pid, not a claude (a pid told a while ago
    /// may be another program's now), a start time that is another process's or cannot be read
    /// (`expected_start` is the snapshot's recorded start for this pid; `None` there — a snapshot
    /// that told none — is cannot tell too), or an environment that cannot be read or is empty.
    ///
    /// A key given twice keeps its first value: that is what glibc `getenv` returns, so what the
    /// running claude sees. A first value that is not UTF-8 is cannot tell for that key, never a
    /// lossy reading of it and never the second value's.
    pub fn claude_aib_name(&self, pid: u32, expected_start: Option<u64>) -> Option<Option<String>> {
        let expected_start = expected_start?;
        let dir = self.root.join(pid.to_string());
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(self.uid) {
            return None;
        }
        if !is_claude_comm(fs::read_to_string(dir.join("comm")).ok()?.trim()) {
            return None;
        }
        // `stat` field 22, the start time: a pid reused since the snapshot was taken is another
        // process, its environment not this claude's.
        let start: u64 = stat_fields(&dir)?.get(19)?.parse().ok()?;
        if start != expected_start {
            return None;
        }
        let environ = fs::read(dir.join("environ")).ok()?;
        if environ.is_empty() {
            return None;
        }
        let key = format!("{}=", crate::fleet_sessions::AIB_NAME_KEY);
        let first = environ
            .split(|byte| *byte == 0)
            .filter_map(|entry| entry.strip_prefix(key.as_bytes()))
            .next();
        match first {
            None => Some(None),
            Some(value) => std::str::from_utf8(value).ok().map(|s| Some(s.to_owned())),
        }
    }
}

/// A snapshot that never changes, for tests.
pub struct Fixed(pub ProcSnapshot);

impl ProcTree for Fixed {
    fn snapshot(&self) -> ProcSnapshot {
        self.0.clone()
    }
}

/// Whether a tmux command line names its own socket (`-L x`, `-S p`, `-Lx`,
/// `--socket-name=x`, `--socket-path=p`): it is then no server of the default socket.
fn names_own_socket(cmdline: &[u8]) -> bool {
    cmdline
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .any(|a| {
            a.starts_with(b"-L")
                || a.starts_with(b"-S")
                || a.starts_with(b"--socket-name")
                || a.starts_with(b"--socket-path")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    #[test]
    fn the_aib_name_of_a_claude_is_its_environments_or_cannot_be_told() {
        let t = tempfile::tempdir().unwrap();
        let uid = fs::metadata(t.path()).unwrap().uid();
        // a `/proc/<pid>` with a `stat` whose field 22 (the 20th field after `(comm)`) is
        // `start`; pid 8 has none, so its start cannot be read
        let process = |pid: u32, comm: &str, environ: Option<&[u8]>, start: Option<u64>| {
            let dir = t.path().join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            if let Some(start) = start {
                let tail = format!("S 1 {pid} 0 0 0{}", " 0".repeat(13));
                fs::write(
                    dir.join("stat"),
                    format!("{pid} ({comm}) {tail} {start} 0\n"),
                )
                .unwrap();
            }
            if let Some(environ) = environ {
                fs::write(dir.join("environ"), environ).unwrap();
            }
        };
        let some = Some(1000);
        process(1, "claude", Some(b"HOME=/h\0AIB_NAME=bsr,NUC\0X=1\0"), some);
        // another variable that only starts alike is not it
        process(2, "claude", Some(b"AIB_NAMES=x\0XAIB_NAME=y\0"), some);
        process(3, "claude", None, some);
        process(4, "claude", Some(b""), some);
        process(5, "bash", Some(b"AIB_NAME=bsr\0"), some);
        // a pid the snapshot knew at another start: another process now, same comm or not
        process(7, "claude", Some(b"AIB_NAME=other\0"), Some(2000));
        // no `stat` to read a start from
        process(8, "claude", Some(b"AIB_NAME=bsr\0"), None);
        // a key given twice: the first wins, as glibc `getenv` returns it
        process(
            9,
            "claude",
            Some(b"AIB_NAME=first\0AIB_NAME=second\0"),
            some,
        );
        // an empty value is that value, compared as it is
        process(10, "claude", Some(b"AIB_NAME=\0"), some);
        // a first value that is not UTF-8: cannot tell for that key, not the second value's
        process(
            11,
            "claude",
            Some(b"AIB_NAME=\xff\xfe\0AIB_NAME=second\0"),
            some,
        );
        // a non-UTF-8 entry of another key is not this key's business
        process(12, "claude", Some(b"OTHER=\xff\0AIB_NAME=ok\0"), some);
        let procs = ProcFs {
            root: t.path().to_path_buf(),
            uid,
        };
        assert_eq!(
            procs.claude_aib_name(1, some),
            Some(Some("bsr,NUC".to_owned()))
        );
        assert_eq!(procs.claude_aib_name(2, some), Some(None));
        assert_eq!(
            procs.claude_aib_name(3, some),
            None,
            "no environment to read"
        );
        assert_eq!(procs.claude_aib_name(4, some), None, "an empty one");
        assert_eq!(procs.claude_aib_name(5, some), None, "not a claude");
        assert_eq!(procs.claude_aib_name(6, some), None, "no such process");
        assert_eq!(
            procs.claude_aib_name(7, some),
            None,
            "a pid reused since the snapshot: another process, whatever its environment says"
        );
        assert_eq!(
            procs.claude_aib_name(1, Some(2000)),
            None,
            "the snapshot's start is not this process's"
        );
        assert_eq!(
            procs.claude_aib_name(7, Some(2000)),
            Some(Some("other".to_owned())),
            "the same start: the same process"
        );
        assert_eq!(
            procs.claude_aib_name(8, some),
            None,
            "a start that cannot be read"
        );
        assert_eq!(
            procs.claude_aib_name(1, None),
            None,
            "a snapshot that recorded no start"
        );
        assert_eq!(
            procs.claude_aib_name(9, some),
            Some(Some("first".to_owned())),
            "the first of a duplicated key, as `getenv` gives it"
        );
        assert_eq!(
            procs.claude_aib_name(10, some),
            Some(Some(String::new())),
            "an empty `AIB_NAME=`"
        );
        assert_eq!(
            procs.claude_aib_name(11, some),
            None,
            "a non-UTF-8 first value"
        );
        assert_eq!(
            procs.claude_aib_name(12, some),
            Some(Some("ok".to_owned())),
            "another key's non-UTF-8 entry does not hide this one"
        );
        let other = ProcFs {
            root: t.path().to_path_buf(),
            uid: uid + 1,
        };
        assert_eq!(other.claude_aib_name(1, some), None, "another user's");
    }

    #[test]
    fn only_the_remote_control_name_is_read_from_a_command_line() {
        let t = tempfile::tempdir().unwrap();
        let uid = fs::metadata(t.path()).unwrap().uid();
        let named = |pid: u32, cmdline: &str| {
            let dir = t.path().join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cmdline"), cmdline).unwrap();
            ProcFs {
                root: t.path().to_path_buf(),
                uid,
            }
            .remote_control_name(pid)
        };
        assert_eq!(
            named(1, "claude\0--continue\0--remote-control\0fin\0"),
            Some("fin".to_owned())
        );
        assert_eq!(named(2, "claude\0--remote-control\0--continue\0"), None);
        assert_eq!(named(3, "claude\0--remote-control\0"), None);
        assert_eq!(named(4, "claude\0-n\0fin\0"), None);
        assert_eq!(
            named(5, "claude\0--remote-control=fin\0--continue\0"),
            Some("fin".to_owned())
        );
        assert_eq!(named(6, "claude\0--remote-control=\0fin\0"), None);
        assert_eq!(named(7, "claude\0--remote-control=--continue\0"), None);
        assert_eq!(named(8, "claude\0--remote-control-x=fin\0"), None);
    }

    #[test]
    fn the_program_hint_is_the_exe_and_command_line_of_one_uids_process() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        fs::create_dir_all(&root).unwrap();
        // a node running codex: the comm says node, the command line says codex
        entry(
            &root,
            20,
            "node",
            1,
            20,
            20,
            None,
            "/home/u/.nvm/versions/node/v22/bin/node /home/u/.nvm/versions/node/v22/lib/node_modules/@openai/codex/bin/codex.js",
        );
        entry(&root, 21, "claude", 1, 21, 21, None, "claude");
        // a process that left: no directory to read
        let uid = fs::metadata(&root).unwrap().uid();
        let procs = ProcFs {
            root: root.clone(),
            uid,
        };
        let hint = procs.program_hint(20).expect("its own process is read");
        assert!(hint.contains("@openai/codex"), "{hint}");
        assert_eq!(procs.program_hint(21).as_deref(), Some("claude"));
        assert_eq!(procs.program_hint(99), None, "no such process");
        let other = ProcFs { root, uid: uid + 1 };
        assert_eq!(other.program_hint(20), None, "another user's");
    }

    #[test]
    fn the_variant_and_model_are_read_from_a_claudes_environment_and_command_line() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        let work = t.path().join("work");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&work).unwrap();
        let procs = |pid: u32, environ: Option<&[u8]>, cmdline: &str| {
            entry(
                &root,
                pid,
                "claude",
                1,
                pid,
                i64::from(pid),
                Some(&work),
                cmdline,
            );
            if let Some(environ) = environ {
                fs::write(root.join(pid.to_string()).join("environ"), environ).unwrap();
            }
            ProcFs {
                root: root.clone(),
                uid: fs::metadata(&root).unwrap().uid(),
            }
        };
        // a token in the environment: gateway; its model there wins over `--settings`
        let p = procs(
            20,
            Some(b"ANTHROPIC_AUTH_TOKEN=x\0ANTHROPIC_MODEL=env-model\0"),
            "claude\0--settings\0{\"availableModels\":[\"settings-model\"]}\0",
        );
        assert_eq!(p.claude_variant(20), Some(ClaudeVariant::Gateway));
        assert_eq!(p.claude_model(20).as_deref(), Some("env-model"));
        // no token variable: subscription; the single `--settings` model is the fallback
        let p = procs(
            21,
            Some(b"HOME=/h\0"),
            "claude\0--settings\0{\"availableModels\":[\"meta/muse-ember-1.1:free\"]}\0",
        );
        assert_eq!(p.claude_variant(21), Some(ClaudeVariant::Subscription));
        assert_eq!(
            p.claude_model(21).as_deref(),
            Some("meta/muse-ember-1.1:free")
        );
        // an empty token value is no token; several `--settings` models are ambiguous: none
        let p = procs(
            22,
            Some(b"ANTHROPIC_API_KEY=\0"),
            "claude\0--settings={\"availableModels\":[\"a\",\"b\"]}\0",
        );
        assert_eq!(p.claude_variant(22), Some(ClaudeVariant::Subscription));
        assert_eq!(p.claude_model(22), None, "several models: never guess");
        // nothing to read in the environment: variant unknown, `--settings` still tells the model
        let p = procs(
            23,
            None,
            "claude\0--settings\0{\"availableModels\":[\"only\"]}\0",
        );
        assert_eq!(p.claude_variant(23), None);
        assert_eq!(p.claude_model(23).as_deref(), Some("only"));
        // a model the environment names but cannot be sane (a control character): none, and
        // the command line is not then guessed from instead
        let p = procs(
            24,
            Some(b"ANTHROPIC_MODEL=bad\x01model\0"),
            "claude\0--settings\0{\"availableModels\":[\"settings-model\"]}\0",
        );
        assert_eq!(p.claude_variant(24), Some(ClaudeVariant::Subscription));
        assert_eq!(p.claude_model(24), None);
        // an overlong model is none too
        let long = format!("ANTHROPIC_MODEL={}\0", "x".repeat(129));
        let p = procs(25, Some(long.as_bytes()), "claude");
        assert_eq!(p.claude_model(25), None, "longer than 128 characters");
        // a token variable given twice: the first (empty) value is what `getenv` returns
        let p = procs(
            26,
            Some(b"ANTHROPIC_AUTH_TOKEN=\0ANTHROPIC_AUTH_TOKEN=x\0"),
            "claude",
        );
        assert_eq!(
            p.claude_variant(26),
            Some(ClaudeVariant::Subscription),
            "the first value wins"
        );
        assert_eq!(
            variant_from_environ(b""),
            None,
            "an empty environment tells nothing"
        );
        // another user's process is not read at all
        let other = ProcFs {
            root: root.clone(),
            uid: fs::metadata(&root).unwrap().uid() + 1,
        };
        assert_eq!(other.claude_variant(20), None);
        assert_eq!(other.claude_model(20), None);
    }

    struct S {
        procs: BTreeMap<u32, Proc>,
        ppids: BTreeMap<u32, u32>,
    }

    impl S {
        fn new() -> S {
            S {
                procs: BTreeMap::new(),
                ppids: BTreeMap::new(),
            }
        }
        fn add(&mut self, pid: u32, ppid: u32, comm: &str, pgid: u32, tpgid: u32) -> &mut S {
            self.ppids.insert(pid, ppid);
            self.procs.insert(
                pid,
                Proc {
                    comm: comm.to_owned(),
                    pgid,
                    tpgid: Some(tpgid),
                    cwd: None,
                    default_socket_tmux: false,
                    start: None,
                },
            );
            self
        }
        /// A process alone in its group, the foreground group of its terminal.
        fn own(&mut self, pid: u32, ppid: u32, comm: &str) -> &mut S {
            self.add(pid, ppid, comm, pid, pid)
        }
        fn done(&mut self) -> ProcSnapshot {
            ProcSnapshot::new(self.procs.clone(), self.ppids.clone())
        }
    }

    #[test]
    fn claude_below_a_pane_is_found_from_the_pane_process_down_and_only_below() {
        let mut s = S::new();
        s.own(10, 1, "zsh"); // pane A
        s.own(11, 1, "bash"); // pane B
        s.own(20, 10, "zcode"); // a wrapper that exec'd claude... as a child here
        s.own(21, 20, "claude"); // the grandchild
        let s = s.done();
        assert!(s.has_claude_below(10), "a grandchild through the wrapper");
        assert!(!s.has_claude_below(11), "pane B has none");
        assert!(s.is_below(21, 10));
        assert!(!s.is_below(21, 11));
        assert_eq!(s.below(10), vec![10, 20, 21]);
        assert_eq!(s.comm(10), Some("zsh"));
        assert_eq!(s.comm(99), None);
        // the pane process itself, when the shell exec'd claude
        let mut t = S::new();
        t.own(30, 1, "claude");
        let t = t.done();
        assert!(t.has_claude_below(30));
        // a name that merely starts with `claude` is another program
        let mut u = S::new();
        u.own(40, 1, "bash");
        u.own(41, 40, "claude-code");
        let u = u.done();
        assert!(!u.has_claude_below(40));
    }

    #[test]
    fn a_shell_is_idle_when_it_owns_the_foreground_group_of_its_terminal() {
        let mut s = S::new();
        s.own(10, 1, "bash"); // idle: tpgid == pgid
        s.add(11, 1, "zsh", 11, 20); // vim (20) is in front of it
        s.add(20, 11, "vim", 20, 20);
        s.add(21, 11, "sleep", 21, 20); // a background job of the same pane
        let s = s.done();
        assert!(s.is_foreground(10));
        assert_eq!(s.foreground_program(10), None);
        assert!(!s.is_foreground(11));
        assert_eq!(s.foreground_program(11).as_deref(), Some("vim"));
        assert!(
            !s.is_foreground(99),
            "a process that is gone is no idle shell"
        );
        // in the foreground but by a process that is not below the pane: unnamed
        let mut t = S::new();
        t.add(10, 1, "zsh", 10, 77);
        let t = t.done();
        assert!(!t.is_foreground(10));
        assert_eq!(t.foreground_program(10), None);
    }

    #[test]
    fn every_claude_of_this_uid_is_listed_with_its_directory_and_default_socket_tmux_is_told() {
        let mut s = S::new();
        s.own(10, 1, "zsh");
        s.own(11, 1, "claude");
        s.own(12, 1, "claude");
        s.own(13, 1, "tmux");
        s.procs.get_mut(&11).unwrap().cwd = Some("/a".to_owned());
        s.procs.get_mut(&12).unwrap().cwd = Some("/b".to_owned());
        s.procs.get_mut(&13).unwrap().default_socket_tmux = true;
        let s = s.done();
        assert_eq!(
            s.claudes(),
            vec![(11, "/a".to_owned()), (12, "/b".to_owned())]
        );
        assert!(s.has_default_socket_tmux());
        let mut t = S::new();
        t.own(14, 1, "tmux");
        let t = t.done();
        assert!(
            !t.has_default_socket_tmux(),
            "a server on a named socket is not one"
        );
    }

    #[test]
    fn a_claude_whose_directory_cannot_be_read_is_told_apart_and_a_shared_foreground_group_is_seen()
    {
        let mut s = S::new();
        s.own(10, 1, "zsh");
        s.own(11, 1, "claude");
        s.own(12, 1, "claude");
        s.procs.get_mut(&12).unwrap().cwd = Some("/b".to_owned());
        let s = s.done();
        assert_eq!(s.claudes_unreadable(), vec![11], "only the unreadable one");
        assert_eq!(
            s.claudes(),
            vec![(11, "?".to_owned()), (12, "/b".to_owned())]
        );
        // a shell alone in the foreground group of its terminal
        let mut t = S::new();
        t.own(20, 1, "bash");
        // a job of a group of its own, as a shell with job control starts them: not in the shell's
        t.add(21, 20, "bash", 21, 20);
        let alone = t.done();
        assert!(alone.is_foreground(20));
        assert!(alone.others_in_foreground(20).is_empty(), "{alone:?}");
        // a job started without job control stays in the shell's group, behind an idle prompt
        t.add(22, 20, "sleep", 20, 20);
        let shared = t.done();
        assert!(shared.is_foreground(20), "the shell is still in front");
        assert_eq!(shared.others_in_foreground(20), vec![22]);
        // seen from the job of its own group: the shell's group is in front of its terminal
        assert_eq!(shared.others_in_foreground(21), vec![20, 22]);
        // gone, or with no terminal: no group to share
        assert!(shared.others_in_foreground(99).is_empty());
        let mut u = S::new();
        u.own(30, 1, "zsh");
        u.procs.get_mut(&30).unwrap().tpgid = None;
        assert!(u.done().others_in_foreground(30).is_empty());
    }

    #[test]
    fn a_cycle_in_the_parent_table_cannot_make_the_walk_loop() {
        let s = ProcSnapshot::new(BTreeMap::new(), [(2, 3), (3, 2)].into());
        let below = s.below(2);
        assert!(below.contains(&2) && below.contains(&3), "{below:?}");
        assert!(below.len() <= 2);
    }

    /// A `/proc/<pid>` of the fixture: comm, stat and (for `cwd`) a link.
    #[allow(clippy::too_many_arguments)]
    fn entry(
        root: &Path,
        pid: u32,
        comm: &str,
        ppid: u32,
        pgid: u32,
        tpgid: i64,
        cwd: Option<&Path>,
        cmdline: &str,
    ) {
        let dir = root.join(pid.to_string());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        // after `(comm)`: state ppid pgrp session tty_nr tpgid, then zeroes; tpgid -1 as of a
        // process without a terminal
        let tail = format!("S {ppid} {pgid} 0 0 {tpgid}");
        let zeroes = " 0".repeat(14);
        fs::write(dir.join("stat"), format!("{pid} ({comm}) {tail}{zeroes}\n")).unwrap();
        fs::write(dir.join("cmdline"), format!("{cmdline}\0")).unwrap();
        if let Some(cwd) = cwd {
            std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
        }
    }

    #[test]
    fn a_process_without_a_terminal_is_seen_as_well_as_any_other() {
        // `-1` is what /proc says of the foreground group of a process without a terminal: the
        // tmux server (a daemon), and anything started from nowhere in particular. Found by a
        // test on the real /proc, which could not see a claude it had started itself.
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        let work = t.path().join("work");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&work).unwrap();
        entry(&root, 10, "tmux", 1, 10, -1, None, "tmux");
        entry(&root, 11, "sh", 1, 11, -1, None, "sh");
        entry(&root, 12, "claude", 11, 11, -1, Some(&work), "claude");
        let uid = fs::metadata(&root).unwrap().uid();
        let s = ProcFs { root, uid }.snapshot();
        assert!(
            s.has_default_socket_tmux(),
            "the tmux server is a daemon: no terminal"
        );
        assert!(
            s.has_claude_below(11),
            "a claude started from nowhere in particular"
        );
        assert_eq!(s.claudes(), vec![(12, work.to_string_lossy().into_owned())]);
        // with no terminal there is nothing in front of it, and it is in front of nothing
        assert!(!s.is_foreground(11));
        assert_eq!(s.foreground_program(11), None);
    }

    /// `/proc/<pid>/stat` as the kernel writes it: every field, and the comm in parentheses
    /// whatever it holds (a space, a bracket, a quote).
    fn real_stat(
        pid: u32,
        comm: &str,
        ppid: u32,
        pgrp: u32,
        session: u32,
        tty: i64,
        tpgid: i64,
    ) -> String {
        format!(
            "{pid} ({comm}) S {ppid} {pgrp} {session} {tty} {tpgid} 4194304 150 0 0 0 0 0 0 0 20 0 1 0 11157403 2883584 436 18446744073709551615 107126466568192 107126466652189 140729476524480 0 0 0 0 0 65538 1 0 0 17 10 0 0 0 0 0 107126466678224 107126466683424 107126836609024 140729476477888 17 0 0 0\n"
        )
    }

    #[test]
    fn stat_lines_as_the_kernel_writes_them_are_read_with_no_terminal_and_an_odd_comm() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        let work = t.path().join("work");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&work).unwrap();
        // the daemon (no terminal: tpgid -1), its client (a comm with spaces, on a terminal),
        // a process whose comm holds `) (` and spaces, and a claude started from nowhere
        type Row<'a> = (
            u32,
            &'a str,
            u32,
            u32,
            u32,
            i64,
            i64,
            &'a str,
            Option<&'a Path>,
        );
        let rows: [Row; 4] = [
            (4100, "tmux", 1, 4100, 4100, 0, -1, "tmux", None),
            (
                4101,
                "tmux: client",
                4100,
                4101,
                4100,
                34815,
                4101,
                "tmux: client",
                None,
            ),
            (4102, "a) (b c", 4101, 4102, 4102, 0, -1, "a) (b c", None),
            (
                4103,
                "claude",
                4102,
                4103,
                4102,
                0,
                -1,
                "claude",
                Some(&work),
            ),
        ];
        for (pid, comm, ppid, pgrp, session, tty, tpgid, cmdline, cwd) in rows {
            let dir = root.join(pid.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(
                dir.join("stat"),
                real_stat(pid, comm, ppid, pgrp, session, tty, tpgid),
            )
            .unwrap();
            fs::write(dir.join("cmdline"), format!("{cmdline}\0")).unwrap();
            if let Some(cwd) = cwd {
                std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
            }
        }
        let uid = fs::metadata(&root).unwrap().uid();
        let s = ProcFs { root, uid }.snapshot();
        assert_eq!(s.procs.len(), 4, "every one of them is seen");
        // the odd comm is read whole, and the fields after it are where they are
        assert_eq!(s.comm(4102), Some("a) (b c"));
        assert_eq!(
            (s.ppids.get(&4102), s.procs[&4102].pgid),
            (Some(&4101), 4102)
        );
        assert_eq!(s.comm(4101), Some("tmux: client"));
        assert_eq!(
            (
                s.procs[&4100].tpgid,
                s.procs[&4101].tpgid,
                s.procs[&4103].tpgid
            ),
            (None, Some(4101), None)
        );
        // so the server of the default socket is seen, and a claude nobody typed into anything
        assert!(s.has_default_socket_tmux());
        assert!(s.has_claude_below(4101));
        assert_eq!(
            s.claudes(),
            vec![(4103, work.to_string_lossy().into_owned())]
        );
        // on its terminal the client is the foreground group; without one, nothing is
        assert!(s.is_foreground(4101));
        assert!(!s.is_foreground(4102) && !s.is_foreground(4103));
        assert_eq!(s.foreground_program(4102), None);
    }

    #[test]
    fn proc_fs_reads_comm_groups_claude_directories_and_tmux_command_lines_of_one_uid() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        let work = t.path().join("work");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&work).unwrap();
        entry(&root, 10, "zsh", 1, 10, 20, None, "tmux");
        entry(&root, 20, "zcode", 10, 20, 20, None, "zcode\0-n\0x");
        entry(&root, 21, "claude", 20, 20, 20, Some(&work), "claude");
        entry(
            &root,
            30,
            "tmux",
            1,
            30,
            30,
            None,
            "tmux\0new-session\0-d\0-s\0boot\0",
        );
        entry(
            &root,
            31,
            "tmux",
            1,
            31,
            31,
            None,
            "tmux\0-L\0private\0new\0",
        );
        entry(
            &root,
            32,
            "tmux",
            1,
            32,
            32,
            None,
            "tmux\0-S\0/tmp/s\0new\0",
        );
        entry(
            &root,
            33,
            "tmux",
            1,
            33,
            33,
            None,
            "tmux\0--socket-name=private\0new\0",
        );
        fs::create_dir(root.join("999")).unwrap(); // a process that left: nothing to read
        let uid = fs::metadata(&root).unwrap().uid();
        let s = ProcFs {
            root: root.clone(),
            uid,
        }
        .snapshot();
        assert_eq!(s.comm(10), Some("zsh"));
        assert!(
            s.has_claude_below(10),
            "claude below the pane, through a wrapper"
        );
        assert!(!s.is_foreground(10));
        assert_eq!(s.foreground_program(10).as_deref(), Some("zcode"));
        assert_eq!(s.claudes(), vec![(21, work.to_string_lossy().into_owned())]);
        assert_eq!(s.ppids.get(&21), Some(&20));
        assert!(s.claudes_unreadable().is_empty());
        // a claude whose directory cannot be read is not dropped from the scan: it is told apart
        entry(&root, 40, "claude", 10, 40, 20, None, "claude");
        entry(&root, 41, "sleep", 10, 41, 20, None, "sleep");
        let s = ProcFs {
            root: root.clone(),
            uid,
        }
        .snapshot();
        assert_eq!(
            s.claudes_unreadable(),
            vec![40],
            "a process of another name is no claude"
        );
        assert_eq!(s.claudes().len(), 2);
        // `-L x`, `-S p` and `--socket-name=` are a server of another socket
        assert!(s.procs[&30].default_socket_tmux);
        for pid in [31, 32, 33] {
            assert!(!s.procs[&pid].default_socket_tmux, "{pid}");
        }
        assert!(s.has_default_socket_tmux());
        assert!(!s.procs.contains_key(&999));
        // another uid's processes are not read
        assert!(ProcFs { root, uid: uid + 1 }.snapshot().procs.is_empty());
    }

    #[test]
    fn the_config_dir_is_read_from_the_claudes_environment_and_only_that() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        let own = t.path().join("own");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&own).unwrap();
        // an environment with more in it than the one variable looked for
        entry(&root, 20, "claude", 1, 20, 20, Some(&own), "claude");
        fs::write(
            root.join("20/environ"),
            format!(
                "ANTHROPIC_API_KEY=SECRET-ENV\0CLAUDE_CONFIG_DIR={}\0SHELL=/bin/zsh\0",
                own.display()
            ),
        )
        .unwrap();
        // no CLAUDE_CONFIG_DIR at all, and a relative one
        entry(&root, 21, "claude", 1, 21, 21, Some(&own), "claude");
        fs::write(root.join("21/environ"), "HOME=/h\0").unwrap();
        entry(&root, 22, "claude", 1, 22, 22, Some(&own), "claude");
        fs::write(root.join("22/environ"), "CLAUDE_CONFIG_DIR=relative\0").unwrap();
        // nothing to read
        entry(&root, 23, "claude", 1, 23, 23, Some(&own), "claude");
        let uid = fs::metadata(&root).unwrap().uid();
        let procs = ProcFs { root, uid };
        assert_eq!(
            procs.claude_config_dir(20).as_deref(),
            Some(own.to_string_lossy().as_ref()),
            "the one variable, and only it"
        );
        assert_eq!(
            procs.claude_config_dir(21),
            None,
            "the environment has none"
        );
        assert_eq!(procs.claude_config_dir(22), None, "a relative path is none");
        assert_eq!(procs.claude_config_dir(23), None, "nothing to read");
        // another user's process is not read at all
        assert_eq!(
            ProcFs {
                root: t.path().join("proc"),
                uid: uid + 1
            }
            .claude_config_dir(20),
            None
        );
    }

    #[test]
    fn the_same_rule_names_claude_for_the_fleet_scan_and_for_ensure() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("uptime"), "1000.00 500.00\n").unwrap();
        for (pid, comm) in [100, 101, 102, 103, 104].iter().zip([
            "claude",
            "claude-code",
            "node",
            "myclaude",
            "claude",
        ]) {
            entry(&root, *pid, comm, 1, *pid, i64::from(*pid), None, comm);
        }
        let uid = fs::metadata(&root).unwrap().uid();
        let scanned: Vec<u32> = crate::fleet::scan_sessions(&root, uid, 0)
            .into_iter()
            .map(|s| s.pid)
            .collect();
        let comms: Vec<String> = [100, 101, 102, 103, 104]
            .iter()
            .map(|&pid| fs::read_to_string(root.join(pid.to_string()).join("comm")).unwrap())
            .collect();
        let by_rule: Vec<u32> = [100, 101, 102, 103, 104]
            .into_iter()
            .zip(&comms)
            .filter(|(_, comm)| is_claude_comm(comm.trim()))
            .map(|(pid, _)| pid)
            .collect();
        assert_eq!(scanned, by_rule);
        assert_eq!(scanned, vec![100, 104]);
    }

    /// A child the test started: killed by its pid and reaped when the guard is dropped, panic
    /// or not, so that nothing of the test is left behind.
    #[cfg(target_os = "linux")]
    struct Reap(Option<std::process::Child>);

    #[cfg(target_os = "linux")]
    impl Drop for Reap {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn a_claude_that_exited_and_waits_to_be_reaped_is_no_running_claude() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        let work = t.path().join("work");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&work).unwrap();
        let entry_of = |pid: u32, comm: &str, state: &str, ppid: u32, cwd: Option<&Path>| {
            let dir = root.join(pid.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            // the stat line as the kernel writes it, in the state given
            fs::write(
                dir.join("stat"),
                real_stat(pid, comm, ppid, 21, 20, 34815, 20).replacen(
                    ") S ",
                    &format!(") {state} "),
                    1,
                ),
            )
            .unwrap();
            fs::write(dir.join("cmdline"), format!("{comm}\0")).unwrap();
            if let Some(cwd) = cwd {
                std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
            }
        };
        entry_of(20, "zsh", "S", 1, None); // the pane's shell
                                           // below it two `claude` that left: exited and not yet reaped (`Z`), and gone (`X`); a
                                           // process that exited has no cwd left to read
        entry_of(21, "claude", "Z", 20, None);
        entry_of(22, "claude", "X", 20, None);
        let uid = fs::metadata(&root).unwrap().uid();
        let s = ProcFs {
            root: root.clone(),
            uid,
        }
        .snapshot();
        assert!(
            !s.has_claude_below(20),
            "a claude that left is below no pane: {:?}",
            s.procs
        );
        assert!(
            s.claudes().is_empty() && s.claudes_unreadable().is_empty(),
            "a claude that exited must not be one whose directory cannot be read: {:?}",
            s.procs
        );
        // a live one is seen as before, in the same tree
        entry_of(23, "claude", "S", 20, Some(&work));
        // a background session's process is named by its version: no claude, but its start is told
        entry_of(24, "2.1.358", "S", 1, None);
        entry_of(25, "bash", "S", 1, None);
        let s = ProcFs { root, uid }.snapshot();
        assert!(s.procs[&24].start.is_some() && s.procs[&25].start.is_none());
        assert!(s.has_claude_below(20));
        assert_eq!(s.claudes(), vec![(23, work.to_string_lossy().into_owned())]);
        assert!(s.claudes_unreadable().is_empty());
    }

    /// A claude that leaves while the snapshot reads it is no running claude, not one whose
    /// directory cannot be told (which would make every row indeterminate); one that is still
    /// there, the same process, with a directory that cannot be read, is told apart as that.
    #[test]
    fn a_claude_that_left_while_it_was_read_is_neither_listed_nor_unreadable() {
        use crate::fleet::changing_proc::{alive, left, unreadable, Changing, UID};
        let snapshot = |p: Changing| {
            let procs = read_process(&p, UID).map(|p| (20, p)).into_iter().collect();
            ProcSnapshot::new(procs, [(20, 1)].into())
        };
        let none = |s: ProcSnapshot, what: &str| {
            assert!(
                s.claudes().is_empty() && s.claudes_unreadable().is_empty(),
                "{what}: {:?}",
                s.procs
            );
        };
        // it left, or its pid went to another, between the reading of its stat and the re-check
        for (what, then) in left() {
            none(snapshot(Changing::new(unreadable(), "stat", then)), what);
        }
        // it exited right after its directory was read: the stat read after that says so
        // the first four of `left()` are the exits (gone, Z, X, exiting); the rest are pid reuse
        for (what, then) in left().into_iter().take(4) {
            none(snapshot(Changing::new(alive(), "cwd", then)), what);
        }
        // the same start time and no directory to read: a claude whose directory is unknown
        let s = snapshot(Changing::new(unreadable(), "stat", unreadable()));
        assert_eq!(s.claudes_unreadable(), vec![20]);
        assert_eq!(s.procs[&20].start, Some(500));
    }

    #[cfg(target_os = "linux")] // the real /proc: macOS has none
    #[test]
    fn a_claude_of_this_uid_that_exited_unreaped_is_not_listed_on_the_real_proc() {
        let t = tempfile::tempdir().unwrap();
        // `comm` is the name a program is called by: this one is `claude`, and it exits at once
        let named = t.path().join("claude");
        std::os::unix::fs::symlink("/bin/true", &named).unwrap();
        // not waited for yet, so that it stays in the process table once it has exited
        let mut child = Reap(Some(std::process::Command::new(&named).spawn().unwrap()));
        let pid = child.0.as_ref().unwrap().id();
        let stat = || fs::read_to_string(format!("/proc/{pid}/stat")).ok();
        let exited = || {
            stat().is_some_and(|s| {
                s.rsplit_once(") ")
                    .is_some_and(|(_, rest)| rest.starts_with("Z"))
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !exited() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(exited(), "the child did not exit: {:?}", stat());
        assert_eq!(
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .unwrap()
                .trim(),
            "claude",
            "the premise: the child is a `claude` as /proc names them"
        );
        assert!(
            fs::read_link(format!("/proc/{pid}/cwd")).is_err(),
            "the premise: a process that exited has no directory to read"
        );
        let s = ProcFs {
            root: PathBuf::from("/proc"),
            uid: fs::metadata("/proc/self").unwrap().uid(),
        }
        .snapshot();
        assert!(
            s.ppids.contains_key(&pid),
            "the premise: it is still in the process table, waiting to be reaped"
        );
        assert!(
            !s.claudes().iter().any(|(p, _)| *p == pid) && !s.claudes_unreadable().contains(&pid),
            "a claude that exited is listed (as one whose directory cannot be read?): {:?}",
            s.claudes_unreadable()
        );
        // reaped
        assert!(child.0.take().unwrap().wait().unwrap().success());
    }
}
