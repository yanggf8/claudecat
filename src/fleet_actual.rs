//! The actual state of a fleet session's claude — what runs there now, as this machine can tell
//! from the process tree and Claude Code's own files — which `fleet push` reports next to the
//! desired state. Process level only: nothing here judges an account or a model.
//!
//! Claude Code keeps one file per running process, `<config>/sessions/<pid>.json` (`config` is
//! the process's `CLAUDE_CONFIG_DIR` when that is an absolute path, else `~/.claude`), and one
//! transcript per conversation, `<config>/projects/<slug>/<sessionId>.jsonl`. Both are Claude
//! Code's own internal format: anything unreadable or unknown means "cannot tell" — never a
//! guess. A file is a process's own only when its `pid` is that pid and, where both are known,
//! its `procStart` is the process's start (4.8's rule, reused here).
use crate::fleet::{rfc3339_utc, tmux_session_for};
use crate::fleet_ensure::{UndesiredSession, RUNNING_NOT_DESIRED};
use crate::fleet_proc::{ProcSnapshot, ProcTree};
use crate::fleet_tmux::Pane;
use crate::fleet_view::parse_rfc3339_utc;
use serde_json::Value;
use std::fs;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The env var that says how many minutes an idle claude whose last compaction has no assistant
/// line after it counts as stuck (`compact-stuck`). A value that is not a positive whole number
/// is ignored with one line on stderr and the default used: a push never fails for it.
pub const STUCK_COMPACT_MIN_ENV: &str = "CLAUDECAT_STUCK_COMPACT_MIN";
/// The default of `STUCK_COMPACT_MIN_ENV`, in minutes.
pub const STUCK_COMPACT_MIN_DEFAULT: u64 = 10;

/// How much of a transcript is read, at most: its last bytes, where the lines the health of an
/// idle claude is read from are.
pub const TRANSCRIPT_TAIL: u64 = 256 * 1024;

/// The health of a claude, as the report tells it.
pub const BUSY: &str = "busy";
/// A dialog or a menu is on screen (the pid file's `waiting`).
pub const DIALOG: &str = "dialog";
pub const IDLE: &str = "idle";
/// The pid file's `status` for a claude at work.
pub const STATUS_BUSY: &str = "busy";
/// The pid file's `status` while a dialog or a menu is on screen.
pub const STATUS_WAITING: &str = "waiting";
/// The pid file's `status` for a claude at its prompt.
pub const STATUS_IDLE: &str = "idle";
/// The pid file's `status` of a claude whose turn is over while shells it started in the
/// background still run: it is at its prompt, as `idle` is. Seen on Claude Code 2.1.341 (NUC
/// #8516: three sessions with `status: "shell"` each showed "done … N shells still running" at
/// the prompt; the two with no background shell were `idle`). It is read like `idle` -- the
/// transcript says idle, compact-stuck or api-error, and a board message or a stuck wake may
/// wake it -- but a plain idle one is told `IDLE_SHELLS`, so whoever restarts or closes a
/// session sees that doing so would kill the shells still running there.
pub const STATUS_SHELL: &str = "shell";
/// The health of a claude at its prompt with shells still running in the background
/// (`STATUS_SHELL`): woken as `IDLE` is, but not idle for a restart.
pub const IDLE_SHELLS: &str = "idle-shells";

/// Whether a pid-file `status` is a claude at its prompt: `idle`, or `shell` (idle, with shells
/// still running in the background). What the wake requires before it types.
pub fn at_prompt(status: Option<&str>) -> bool {
    matches!(status, Some(STATUS_IDLE | STATUS_SHELL))
}

/// Whether a health is a claude at its prompt with nothing stopping it, which a wake may type
/// into: `IDLE`, or `IDLE_SHELLS`. Not whether a restart is safe: `IDLE_SHELLS` would kill the
/// shells still running.
pub fn wakeable_idle(health: Option<&str>) -> bool {
    matches!(health, Some(IDLE | IDLE_SHELLS))
}
/// How many characters of a raw pid-file `status` this build does not know are carried along
/// (`unknown_status`): it is shown (`?<status>`, `health_unknown`) where the health cannot be
/// told, and a hostile file must not stretch a row — or a snapshot — past this.
pub const UNKNOWN_STATUS_MAX_CHARS: usize = 32;
/// Idle, and its last compaction has no assistant line after it and is older than
/// `CLAUDECAT_STUCK_COMPACT_MIN` minutes: the conversation stopped at the compaction.
pub const COMPACT_STUCK: &str = "compact-stuck";
/// Idle, and its last assistant line says the API call failed.
pub const API_ERROR: &str = "api-error";

/// How far ahead of now a quota's `resetsAt` is believed: 8 days. The longest quota window is a
/// week, so a time further off than that and a day of slack is no reset of it, and waiting for
/// it would keep a stopped session from being woken until then.
pub const QUOTA_RESET_MAX_AHEAD_SECS: u64 = 8 * 24 * 60 * 60;

/// The quota reset time of a failed API call, where it is a `rate_limit` with a usable
/// `quotaLimits.resetsAt` (a positive integer no more than `QUOTA_RESET_MAX_AHEAD_SECS` after
/// `now`; a time already past is usable): the one parser `health` and the boot wake's refusal
/// (`fleet_wake::api_refusal_line`) share, so the two never disagree on what is usable. `None`
/// for any other error, a missing `quotaLimits`, or an unusable time.
pub fn quota_resets_at(value: &Value, now: u64) -> Option<u64> {
    if value.get("error").and_then(Value::as_str) != Some("rate_limit") {
        return None;
    }
    value
        .get("quotaLimits")
        .and_then(|q| q.get("resetsAt"))
        .and_then(Value::as_u64)
        .filter(|at| *at > 0 && *at <= now.saturating_add(QUOTA_RESET_MAX_AHEAD_SECS))
}

/// `CLAUDECAT_STUCK_COMPACT_MIN` in minutes: the default where it is not set, and where it is
/// set to anything but a positive whole number, that value is ignored after `warn` says one
/// line and the default is used — the report never fails for it.
pub fn stuck_compact_minutes(get: &dyn Fn(&str) -> Option<String>, warn: &dyn Fn(&str)) -> u64 {
    let Some(said) = get(STUCK_COMPACT_MIN_ENV) else {
        return STUCK_COMPACT_MIN_DEFAULT;
    };
    match said.parse::<u64>() {
        Ok(minutes) if minutes > 0 => minutes,
        _ => {
            warn(&format!(
                "fleet push: {STUCK_COMPACT_MIN_ENV} is `{said}`, not a positive number of minutes: ignored, using {STUCK_COMPACT_MIN_DEFAULT}"
            ));
            STUCK_COMPACT_MIN_DEFAULT
        }
    }
}

/// The process's start as its pid file says it, on Linux.
fn said_start(file: &Value) -> Option<u64> {
    file.get("procStart").and_then(|v| match v {
        Value::String(s) => s.parse::<u64>().ok(),
        other => other.as_u64(),
    })
}

/// Whether `file` — the JSON of a `<pid>.json` — is really the claude `pid`'s own: its `pid` is
/// that pid and, where both its `procStart` and the process's start (the 22nd field of its
/// `/proc/<pid>/stat`) are known, they are equal. A file an earlier process of the same pid
/// left is no answer. 4.8's rule, told here of any such file.
pub fn is_own_pid_file(file: &Value, procs: &ProcSnapshot, pid: u32) -> bool {
    if file.get("pid").and_then(Value::as_u64) != Some(u64::from(pid)) {
        return false;
    }
    let said_start = said_start(file);
    let start = procs.procs.get(&pid).and_then(|p| p.start);
    !matches!((said_start, start), (Some(said), Some(start)) if said != start)
}

/// One claude's own pid file: its JSON, and the config directory it was found in (the
/// transcript is looked for under the same one). `None` when no file of that pid is there, it
/// cannot be read as JSON, or it is not that process's own. The config directory is the
/// process's own `CLAUDE_CONFIG_DIR` where that can be read and is absolute, else `~/.claude`.
pub(crate) fn own_pid_file(
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
    home: &str,
    pid: u32,
) -> Option<(PathBuf, Value)> {
    let config = tree
        .claude_config_dir(pid)
        .filter(|dir| dir.starts_with('/'))
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(home).join(".claude"));
    let file = fs::read_to_string(config.join("sessions").join(format!("{pid}.json")))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())?;
    is_own_pid_file(&file, procs, pid).then_some((config, file))
}

/// The pid file that tells of the claude whose own pid file is `own`. That is `own`, unless it
/// says the conversation moved to a background session (`parkedJobId`): the window's file then
/// keeps `busy` for ever, and the file in the same `sessions` directory with that `jobId` and
/// `kind` `bg` tells, of a process `alive` vouches for. `Err(own)` where no such file or more
/// than one is there.
fn told_by(config: &Path, own: Value, alive: &dyn Fn(&Value) -> bool) -> Result<Value, Value> {
    let Some(job) = own
        .get("parkedJobId")
        .and_then(Value::as_str)
        .filter(|job| !job.is_empty())
    else {
        return Ok(own);
    };
    let Ok(entries) = fs::read_dir(config.join("sessions")) else {
        return Err(own);
    };
    let mut found = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .filter_map(|path| fs::read_to_string(path).ok())
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|file| {
            file.get("kind").and_then(Value::as_str) == Some("bg")
                && file.get("jobId").and_then(Value::as_str) == Some(job)
                && file
                    .get("cwd")
                    .and_then(Value::as_str)
                    .is_some_and(|cwd| cwd.starts_with('/'))
                && alive(file)
        });
    match (found.next(), found.next()) {
        (Some(one), None) => Ok(one),
        _ => Err(own),
    }
}

/// The pid a pid file names.
fn file_pid(file: &Value) -> Option<u32> {
    let pid = file.get("pid").and_then(Value::as_u64)?;
    u32::try_from(pid).ok()
}

/// `told_by` of a claude's own pid file, the live process told by the process snapshot.
fn told_in(config: &Path, own: Value, procs: &ProcSnapshot) -> Result<Value, Value> {
    told_by(config, own, &|file| {
        // a pid used again is another program, or a claude of another start
        file_pid(file).is_some_and(|pid| {
            said_start(file)
                .is_some_and(|said| procs.procs.get(&pid).and_then(|p| p.start) == Some(said))
        })
    })
}

/// The pid file that tells of the claude `pid` (`own_pid_file`, a parked conversation followed)
/// with its config directory: the one reading of status and transcript. `None` also where the
/// conversation is parked and its background session cannot be told.
pub(crate) fn telling_pid_file(
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
    home: &str,
    pid: u32,
) -> Option<(PathBuf, Value)> {
    let (config, own) = own_pid_file(tree, procs, home, pid)?;
    let file = told_in(&config, own, procs).ok()?;
    Some((config, file))
}

/// The transcript of the conversation a claude runs:
/// `<config>/projects/<slug>/<sessionId>.jsonl`, where `slug` is its cwd with every character
/// that is not ASCII alphanumeric replaced by `-` (`/home/yanggf/a/claudecat` is
/// `-home-yanggf-a-claudecat`).
pub(crate) fn transcript_path(config: &Path, cwd: &str, session_id: &str) -> PathBuf {
    let slug: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    config
        .join("projects")
        .join(slug)
        .join(format!("{session_id}.jsonl"))
}

/// Where a claude runs: its own pid file's word, else the process tree's.
pub(crate) fn cwd_of(file: &Value, procs: &ProcSnapshot, pid: u32) -> Option<String> {
    file.get("cwd")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| procs.procs.get(&pid).and_then(|p| p.cwd.clone()))
}

#[cfg(test)]
thread_local! {
    /// How many times this thread has asked `transcript_tail` for a transcript: what a test
    /// counts to see that the key path of a wake asks for none.
    pub(crate) static TRANSCRIPT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The last `TRANSCRIPT_TAIL` bytes of a transcript, as lines. A transcript that is not there
/// is an empty tail (nothing has been written to read); one that is there and cannot be read
/// is `None` — cannot tell. Where the read starts past the beginning, the first line is
/// dropped: it may be half of one.
fn transcript_tail(path: &Path) -> Option<Vec<String>> {
    #[cfg(test)]
    TRANSCRIPT_READS.with(|n| n.set(n.get() + 1));
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TRANSCRIPT_TAIL);
    file.seek(std::io::SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(TRANSCRIPT_TAIL)
        .read_to_end(&mut bytes)
        .ok()?;
    let mut lines: Vec<String> = String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect();
    if start > 0 {
        // the first line may be half of one; a tail that is all one line (or was cut short by a
        // file truncated under us) tells nothing -- cannot tell, not "nothing written"
        if lines.len() < 2 {
            return None;
        }
        lines.remove(0);
    }
    Some(lines)
}

/// A moment as Claude Code writes it in its files — RFC 3339 UTC, maybe with a fraction of
/// seconds (`2026-12-09T01:02:03.456Z`) — as seconds since the epoch; `None` for anything else.
fn parse_iso_utc(s: &str) -> Option<u64> {
    match s.split_once('.') {
        Some((head, fraction)) => {
            let fraction = fraction.strip_suffix('Z')?;
            (!fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit()))
                .then(|| parse_rfc3339_utc(&format!("{head}Z")))
                .flatten()
        }
        None => parse_rfc3339_utc(s),
    }
}

/// When one claude was last active: the later of its pid file's `statusUpdatedAt` (epoch
/// milliseconds; `updatedAt` stands in where the file has only that) and its transcript's
/// modification time, as RFC 3339 UTC. `None` where neither can be told.
fn activity_at(file: &Value, transcript: Option<&Path>) -> Option<String> {
    let told = file
        .get("statusUpdatedAt")
        .and_then(Value::as_u64)
        .or_else(|| file.get("updatedAt").and_then(Value::as_u64))
        .map(|ms| ms / 1000);
    let written = transcript.and_then(|path| {
        fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_secs())
    });
    match (told, written) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (told, written) => told.or(written),
    }
    .map(rfc3339_utc)
}

/// The health of one claude, from its own pid file (`config` is where that file was found; its
/// transcript is under the same one, its cwd `cwd`): `busy` (the pid file's `busy`), `dialog`
/// (a dialog or menu on screen), `idle` (`idle-shells` where the pid file says `shell`: at the
/// prompt with background shells still running, read as `idle` is), `compact-stuck` (idle, the last compaction in its transcript has no assistant line
/// after it, and is older than `stuck_secs`), or `api-error` (idle, and the last assistant line
/// says the API call failed). `None` where it cannot be told: no own file, a status this build
/// does not know (`unknown_status` carries it, never a guess), a transcript that cannot be
/// read, or a moment in it that cannot be read where the rule needs it.
/// With it, for `compact-stuck` and `api-error`, the key of the episode (`Health::episode`); for
/// an `api-error` that is a `rate_limit` with a usable reset time, that time too
/// (`Health::quota_resets_at`).
fn health(
    cwd: Option<&str>,
    config: &Path,
    file: &Value,
    now: u64,
    stuck_secs: u64,
) -> Option<Health> {
    let shells = file.get("status").and_then(Value::as_str) == Some(STATUS_SHELL);
    // a plain idle is told `IDLE_SHELLS` where background shells still run
    let idle = if shells { IDLE_SHELLS } else { IDLE };
    let plain = |name: &str| Some(Health::of(name));
    match file.get("status").and_then(Value::as_str) {
        Some(STATUS_BUSY) => return plain(BUSY),
        Some(STATUS_WAITING) => return plain(DIALOG),
        Some(STATUS_IDLE) | Some(STATUS_SHELL) => {}
        // any other status is a format this build does not know: no guess, but the raw status
        // is carried (`unknown_status`), so it can be said instead of silently dropped
        _ => return None,
    }
    let session_id = file.get("sessionId").and_then(Value::as_str)?;
    let cwd = cwd?;
    let tail = transcript_tail(&transcript_path(config, cwd, session_id))?;
    // at its prompt with nothing wrong: what it asked, if it did
    let settled = || {
        Some(Health {
            question: asked(&tail),
            ..Health::of(idle)
        })
    };
    // the last compaction and the last assistant message of the tail, each by its place in it;
    // a line that is not JSON (half a line, or worse) is skipped, and so is a sidechain's
    let mut compact: Option<(usize, Option<u64>, bool, Option<String>)> = None;
    let mut assistant: Option<(usize, bool, Option<String>, Option<u64>)> = None;
    // a line's own id, else (for a compaction only) the moment it says: what tells one episode
    // from another
    let uuid = |value: &Value| {
        value
            .get("uuid")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
    };
    for (place, line) in tail.iter().enumerate() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("isSidechain") == Some(&Value::Bool(true)) {
            continue;
        }
        if value.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            let at = value
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_iso_utc);
            // a compaction a person asked for (`/compact`) leaves Claude at its prompt by
            // design: nobody is to be woken for it. Only an automatic one (or one whose trigger
            // is not told) can leave a session stopped.
            let manual = value
                .get("compactMetadata")
                .and_then(|m| m.get("trigger"))
                .and_then(Value::as_str)
                == Some("manual");
            let key = uuid(&value).or_else(|| {
                value
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
            });
            compact = Some((place, at, manual, key));
        } else if value.get("type").and_then(Value::as_str) == Some("assistant") {
            let failed = value.get("isApiErrorMessage") == Some(&Value::Bool(true));
            let quota = failed.then(|| quota_resets_at(&value, now)).flatten();
            assistant = Some((place, failed, uuid(&value), quota));
        }
    }
    if let Some((at, moment, manual, key)) = compact {
        if assistant.as_ref().is_none_or(|(place, ..)| *place < at) {
            if manual {
                return settled();
            }
            // a compaction whose moment cannot be read cannot be told old: nothing is said
            let told = moment?;
            if now.saturating_sub(told) > stuck_secs {
                return Some(Health {
                    name: COMPACT_STUCK.to_owned(),
                    episode: key,
                    quota_resets_at: None,
                    question: None,
                });
            }
            // a failed call before the compaction is behind it: not this session's state now
            return settled();
        }
    }
    match assistant {
        Some((_, true, key, quota_resets_at)) => Some(Health {
            name: API_ERROR.to_owned(),
            episode: key,
            quota_resets_at,
            question: None,
        }),
        _ => settled(),
    }
}

/// How many characters of a question are told.
const QUESTION_MAX_CHARS: usize = 120;

/// The question a claude stopped on: of the last main-chain assistant message of `tail` that has
/// text, where it is no API error and no person's prompt came after it, the last sentence of the
/// last of its 3 last non-empty lines that ends in a question mark. From the assistant's own
/// words alone.
fn asked(tail: &[String]) -> Option<String> {
    let mut said: Option<String> = None;
    for line in tail {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("isSidechain") == Some(&Value::Bool(true)) {
            continue;
        }
        let content = value.get("message").and_then(|m| m.get("content"));
        let texts: Vec<&str> = content
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect();
        match value.get("type").and_then(Value::as_str) {
            Some("assistant") if !texts.is_empty() => {
                let failed = value.get("isApiErrorMessage") == Some(&Value::Bool(true));
                said = (!failed).then(|| texts.join("\n"));
            }
            Some("user")
                if value.get("isMeta") != Some(&Value::Bool(true))
                    && (!texts.is_empty() || content.is_some_and(Value::is_string)) =>
            {
                said = None;
            }
            _ => {}
        }
    }
    question_in(&said?)
}

/// The question of one message, as it is told: see `asked`.
fn question_in(text: &str) -> Option<String> {
    let line = text
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(3)
        .find(|line| {
            line.trim_end_matches(|c: char| c.is_whitespace() || "*_`)）」".contains(c))
                .ends_with(['?', '？'])
        })?;
    let sentence: String = line
        .rsplit(['。', '！', '；'])
        .next()?
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '*' | '`'))
        .collect();
    let mut rest = sentence.trim();
    loop {
        let numbered = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let next = match numbered.strip_prefix('.') {
            Some(after) if numbered.len() < rest.len() && after.starts_with(' ') => after,
            _ => rest.trim_start_matches(['-', '#']),
        }
        .trim_start();
        if next == rest {
            break;
        }
        rest = next;
    }
    let mut out: String = rest.chars().take(QUESTION_MAX_CHARS).collect();
    if out.len() < rest.len() {
        out.push('…');
    }
    (!out.is_empty()).then_some(out)
}

/// The health of one claude, and which episode it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Health {
    pub name: String,
    /// For `compact-stuck`, the `uuid` of the compaction's line (its timestamp where it has no
    /// uuid); for `api-error`, the `uuid` of the failed assistant line. What a wake counts its
    /// tries under. `None` for any other health, and where the line has no key to give.
    pub episode: Option<String>,
    /// For an `api-error` whose failed line is a `rate_limit` with a usable
    /// `quotaLimits.resetsAt` (`quota_resets_at`): when the quota resets, so the stuck wake can
    /// wait for it instead of spending its tries. `None` for any other health or error, and
    /// where no usable time came.
    pub quota_resets_at: Option<u64>,
    /// For an idle health, the question it stopped on (`asked`).
    pub question: Option<String>,
}

impl Health {
    fn of(name: &str) -> Health {
        Health {
            name: name.to_owned(),
            episode: None,
            quota_resets_at: None,
            question: None,
        }
    }
}

/// What Claude Code's own files say of one running claude.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeFiles {
    pub activity_at: Option<String>,
    /// The id of its conversation (`conversation_id`).
    pub session_id: Option<String>,
    pub health: Option<String>,
    /// The episode of a `compact-stuck` or `api-error` health (`Health::episode`).
    pub episode: Option<String>,
    /// The quota reset of an `api-error` health (`Health::quota_resets_at`).
    pub quota_resets_at: Option<u64>,
    /// The claude's status in its own pid file, as it is written (`idle`, `busy`, `waiting`,
    /// `shell`, or whatever a future build writes).
    pub status: Option<String>,
    /// The question an idle claude stopped on (`Health::question`).
    pub question: Option<String>,
}

/// A raw pid-file `status` as it is carried where its health cannot be told: at most
/// `UNKNOWN_STATUS_MAX_CHARS` characters, as written. Whoever prints it goes through
/// `printable`, so a hostile status cannot act on the terminal that shows it.
pub fn cap_unknown_status(status: &str) -> String {
    status.chars().take(UNKNOWN_STATUS_MAX_CHARS).collect()
}

/// The raw status of `files` where its health cannot be told because the status is one this
/// build does not know (`STATUS_BUSY`, `STATUS_SHELL`, `STATUS_WAITING` and `STATUS_IDLE` are
/// known): the status as written, capped by `cap_unknown_status`, so a report can say
/// `?<status>` instead of dropping it in silence. `None` where the health is told, where no
/// status is told, and where the status is known but the health still cannot be told for
/// another reason (an `idle` whose transcript cannot be read says nothing of its status).
pub fn unknown_status(files: &ClaudeFiles) -> Option<String> {
    if files.health.is_some() {
        return None;
    }
    let status = files.status.as_deref()?;
    (!matches!(
        status,
        STATUS_BUSY | STATUS_SHELL | STATUS_WAITING | STATUS_IDLE
    ))
    .then(|| cap_unknown_status(status))
}

/// What Claude Code's own files say of one running claude: when it was last active, and its
/// health. Both `None` where nothing could be told of it (no file of its own, or none that can
/// be read).
pub fn claude_files(
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
    home: &str,
    pid: u32,
    now: u64,
    stuck_secs: u64,
) -> ClaudeFiles {
    let Some((config, own)) = own_pid_file(tree, procs, home, pid) else {
        return ClaudeFiles::default();
    };
    match told_in(&config, own, procs) {
        Ok(file) => {
            let cwd = cwd_of(&file, procs, file_pid(&file).unwrap_or(pid));
            files_say(&config, &file, cwd.as_deref(), now, stuck_secs)
        }
        Err(own) => parked_and_lost(&own),
    }
}

/// What is told of a claude whose conversation is parked and cannot be found: its own file's
/// last moment, and never its `busy`.
fn parked_and_lost(own: &Value) -> ClaudeFiles {
    ClaudeFiles {
        activity_at: activity_at(own, None),
        ..ClaudeFiles::default()
    }
}

/// Whether `file` is of the process `pid` that started at `start`, as macOS writes it.
fn is_own_by_date(file: &Value, pid: u32, start: u64) -> bool {
    let said = file.get("procStart").and_then(Value::as_str).unwrap_or("");
    file_pid(file) == Some(pid) && said.split_whitespace().eq(start_date(start).split(' '))
}

/// The start of a process as macOS writes it in a pid file's `procStart`: `ps`'s `lstart` in
/// UTC (`Thu Dec 24 09:42:03 2026`), with one space where that pads the day.
fn start_date(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = secs / 86400;
    let (year, month, day) = crate::dates::civil_from_days(i64::try_from(days).unwrap_or(0));
    let weekday = DAYS[usize::try_from(days % 7).unwrap_or(0)];
    let month = MONTHS[usize::try_from(month - 1).unwrap_or(0).min(11)];
    let (hh, mm, ss) = (secs % 86400 / 3600, secs % 3600 / 60, secs % 60);
    format!("{weekday} {month} {day} {hh:02}:{mm:02}:{ss:02} {year}")
}

/// `claude_files` on macOS, where no process tree is read: of the claude `pid` that started at
/// `start` (seconds since the epoch), from the files below `config`. A pid file whose
/// `procStart` is not that very second is an earlier process's, or is written in a way this
/// build does not know, and tells nothing. `start_of` is the start of another process: that of
/// the background session a parked conversation moved to.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn claude_files_by_date(
    config: &Path,
    pid: u32,
    start: u64,
    start_of: &dyn Fn(u32) -> Option<u64>,
    now: u64,
    stuck_secs: u64,
) -> ClaudeFiles {
    let file = fs::read_to_string(config.join("sessions").join(format!("{pid}.json")))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|file| is_own_by_date(file, pid, start));
    let Some(own) = file else {
        return ClaudeFiles::default();
    };
    let alive = |file: &Value| {
        file_pid(file)
            .is_some_and(|pid| start_of(pid).is_some_and(|start| is_own_by_date(file, pid, start)))
    };
    let file = match told_by(config, own, &alive) {
        Ok(file) => file,
        Err(own) => return parked_and_lost(&own),
    };
    let cwd = file.get("cwd").and_then(Value::as_str);
    files_say(config, &file, cwd, now, stuck_secs)
}

/// Whether `id` has the shape of a Claude Code conversation id: 36 characters, hex in groups of
/// 8-4-4-4-12 with dashes between. Asked again of an id another machine wrote, before it is given
/// to a command.
pub fn is_conversation_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// The conversation a pid file names, where it is an id.
fn conversation_id(file: &Value) -> Option<String> {
    let id = file.get("sessionId").and_then(Value::as_str)?;
    is_conversation_id(id).then(|| id.to_owned())
}

/// What a claude's own pid file, and the transcript it names, say of it.
fn files_say(
    config: &Path,
    file: &Value,
    cwd: Option<&str>,
    now: u64,
    stuck_secs: u64,
) -> ClaudeFiles {
    let transcript = file
        .get("sessionId")
        .and_then(Value::as_str)
        .map(|id| transcript_path(config, cwd.unwrap_or_default(), id));
    let told = health(cwd, config, file, now, stuck_secs);
    ClaudeFiles {
        activity_at: activity_at(file, transcript.as_deref()),
        session_id: conversation_id(file),
        episode: told.as_ref().and_then(|h| h.episode.clone()),
        quota_resets_at: told.as_ref().and_then(|h| h.quota_resets_at),
        question: told.as_ref().and_then(|h| h.question.clone()),
        health: told.map(|h| h.name),
        status: status_of(file),
    }
}

/// The `status` a claude's own pid file (`own_pid_file`) says, as it is written. The one
/// reading of it, shared by `claude_files` and by the key path of a wake
/// (`fleet_wake::same_claude_status`), which reads the pid file and nothing after it.
pub(crate) fn status_of(file: &Value) -> Option<String> {
    file.get("status")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The claudes below any of `pane_pids`, lowest pid first, each once: the same processes
/// `judge` counts as a row's Claude (claude below any pane of the session, however deep).
pub fn claudes_below(procs: &ProcSnapshot, pane_pids: &[u32]) -> Vec<u32> {
    let mut claudes: Vec<u32> = pane_pids
        .iter()
        .flat_map(|pid| procs.below(*pid))
        .filter(|p| procs.comm(*p).is_some_and(crate::fleet::is_claude_comm))
        .collect();
    claudes.sort_unstable();
    claudes.dedup();
    claudes
}

/// Of `claudes`, those no other of them runs below: the session's own Claude, not one it started
/// (a `claude -p` it runs as a tool) -- whose health is not the session's.
pub fn outermost(procs: &ProcSnapshot, claudes: &[u32]) -> Vec<u32> {
    claudes
        .iter()
        .copied()
        .filter(|pid| {
            !claudes
                .iter()
                .any(|other| other != pid && procs.is_below(*pid, *other))
        })
        .collect()
}

/// Whether `comm` names a shell a pane sits at when nothing runs in front of it.
pub fn is_shell_comm(comm: &str) -> bool {
    matches!(
        comm.strip_prefix('-').unwrap_or(comm),
        "sh" | "bash" | "zsh" | "fish"
    )
}

/// The program a process is, classified: `"claude"` or `"codex"` where the comm
/// or the `hint` (its executable path and command line, see
/// `ProcTree::program_hint`) names it — an nvm codex's comm is `node`, so only
/// its hint tells it — the comm itself for any other program, and `None` for a
/// shell (nothing in front of the pane but the shell) or a comm that cannot be
/// a program name. Only the classification is ever kept, never the hint.
pub fn classify_program(comm: &str, hint: Option<&str>) -> Option<String> {
    if let Some(hint) = hint {
        if hint.contains("@openai/codex")
            || hint.contains("/bin/codex")
            || hint.contains("/codex/")
            || hint.ends_with("/codex")
        {
            return Some("codex".to_owned());
        }
        if hint.contains("/claude/") || hint.ends_with("/claude") {
            return Some("claude".to_owned());
        }
    }
    let comm = comm.strip_prefix('-').unwrap_or(comm);
    if crate::fleet::is_claude_comm(comm) {
        return Some("claude".to_owned());
    }
    if comm == "codex" {
        return Some("codex".to_owned());
    }
    if comm.is_empty() || is_shell_comm(comm) || comm.chars().any(char::is_control) {
        return None;
    }
    Some(comm.to_owned())
}

/// The classified foreground program of the panes `pane_pids`: the process in
/// front of a pane's terminal where one runs below the pane, else the pane's
/// own process where that is no shell. `None` where every pane is a shell at
/// its prompt (or cannot be told). The hint is read through `tree`, so a fake
/// proc root classifies exactly as the real tree does.
pub fn pane_program(
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
    pane_pids: &[u32],
) -> Option<String> {
    for &pane_pid in pane_pids {
        if let Some(fg) = procs.foreground_pid(pane_pid) {
            if let Some(comm) = procs.comm(fg) {
                if let Some(program) = classify_program(comm, tree.program_hint(fg).as_deref()) {
                    return Some(program);
                }
            }
            // the foreground of this pane is its shell (a subshell): no program here
            continue;
        }
        if let Some(comm) = procs.comm(pane_pid) {
            if let Some(program) = classify_program(comm, tree.program_hint(pane_pid).as_deref()) {
                return Some(program);
            }
        }
    }
    None
}

/// What actually runs below one session's panes, as this machine can tell it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Actual {
    pub running: bool,
    /// The lowest pid of the claudes there; `None` when none runs.
    pub pid: Option<u32>,
    /// That pid's start time (`stat` field 22); `None` when none runs or it cannot be read.
    pub pid_start: Option<u64>,
    /// When the claude there was last active — the latest moment, where several run.
    pub activity_at: Option<String>,
    /// The conversation of the claude there; `None` where several run, as for `health`.
    pub session_id: Option<String>,
    /// The health of the claude there. `None` where none runs, where several run (which one's
    /// health is the session's cannot be told), or where it cannot be told.
    pub health: Option<String>,
    /// The claude's raw pid-file `status` where its health cannot be told because the status
    /// is one this build does not know (`unknown_status`), capped; `None` otherwise.
    pub health_unknown: Option<String>,
    /// The question the claude there stopped on (`ClaudeFiles::question`).
    pub question: Option<String>,
    /// The classified program in front of the panes (`pane_program`): `claude`,
    /// `codex`, another program's comm, or `None` where a shell is in front (or
    /// nothing can be told). Told whether or not a claude runs there: a codex in
    /// front of a pane whose row names claude is the fact this carries.
    pub program: Option<String>,
}

/// What actually runs below `pane_pids` — the panes of one row's session — and what Claude
/// Code's own files say of it, as of `now` (`stuck_secs` is the compact-stuck age).
pub fn actual(
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
    home: &str,
    pane_pids: &[u32],
    now: u64,
    stuck_secs: u64,
) -> Actual {
    let files = |pid: u32| claude_files(tree, procs, home, pid, now, stuck_secs);
    let program = pane_program(tree, procs, pane_pids);
    match outermost(procs, &claudes_below(procs, pane_pids)).as_slice() {
        [] => Actual {
            program,
            ..Actual::default()
        },
        [one] => {
            let files = files(*one);
            let health_unknown = unknown_status(&files);
            Actual {
                running: true,
                pid: Some(*one),
                pid_start: procs.procs.get(one).and_then(|p| p.start),
                activity_at: files.activity_at,
                session_id: files.session_id,
                health: files.health,
                health_unknown,
                question: files.question,
                program,
            }
        }
        // the latest activity of them all; their pids tell them apart, and no one health of
        // them is the session's
        many => {
            let mut activity_at: Option<String> = None;
            for pid in many {
                if let Some(at) = files(*pid).activity_at {
                    activity_at = Some(match activity_at {
                        // RFC 3339 UTC, whole seconds, compares by time as it does by text
                        Some(earlier) => earlier.max(at),
                        None => at,
                    });
                }
            }
            Actual {
                running: true,
                pid: Some(many[0]),
                pid_start: procs.procs.get(&many[0]).and_then(|p| p.start),
                activity_at,
                session_id: None,
                health: None,
                // which claude's unknown status would be the session's cannot be told either
                health_unknown: None,
                question: None,
                program,
            }
        }
    }
}

/// The claude processes of this uid that run inside tmux sessions no row of this host names
/// (`named`): what runs beyond the desired list. A claude below no pane — one in a plain
/// terminal — is no fleet session and never listed; a process whose pane cannot be told is
/// never listed either.
pub fn undesired(
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
    panes: &[Pane],
    named: &[String],
    home: &str,
    now: u64,
    stuck_secs: u64,
) -> Vec<UndesiredSession> {
    let pane_list: Vec<(u32, String)> = panes
        .iter()
        .map(|p| (p.pane_pid, p.session.clone()))
        .collect();
    let all: Vec<u32> = procs.claudes().iter().map(|(pid, _)| *pid).collect();
    let outer = outermost(procs, &all);
    procs
        .claudes()
        .into_iter()
        .filter(|(pid, _)| outer.contains(pid))
        .filter_map(|(pid, cwd)| {
            let tmux = tmux_session_for(pid, &procs.ppids, &pane_list)?;
            if named.contains(&tmux) {
                return None;
            }
            let files = claude_files(tree, procs, home, pid, now, stuck_secs);
            let health_unknown = unknown_status(&files);
            Some(UndesiredSession {
                tmux,
                pid,
                cwd: (cwd != "?").then_some(cwd),
                running: true,
                activity_at: files.activity_at,
                session_id: files.session_id,
                health: files.health,
                health_unknown,
                question: files.question,
                flag: RUNNING_NOT_DESIRED.to_owned(),
                // the same classification a desired row's claude gets, from the same tree
                // reading this snapshot is built on: cheap, and told by the reporting host
                variant: tree.claude_variant(pid).map(|v| v.name().to_owned()),
                model: tree
                    .claude_model(pid)
                    .map(|m| crate::fleet_sessions::printable(&m)),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mac_claude_is_told_by_its_own_file_and_by_no_other() {
        let start = 1_798_105_323; // Thu Dec 24 09:42:03 2026 UTC
        assert_eq!(start_date(start), "Thu Dec 24 09:42:03 2026");
        assert_eq!(start_date(1_796_808_065), "Wed Dec 9 09:21:05 2026");
        let config = tempfile::tempdir().unwrap();
        fs::create_dir_all(config.path().join("sessions")).unwrap();
        let written = |date: &str, status: &str| {
            let file = serde_json::json!({"pid": 7, "sessionId": "s", "cwd": "/w",
                "procStart": date, "status": status, "statusUpdatedAt": 1_798_600_000_000_u64});
            fs::write(config.path().join("sessions/7.json"), file.to_string()).unwrap();
            claude_files_by_date(config.path(), 7, start, &|_| None, 1_798_600_100, 600)
        };
        let own = "Thu Dec 24 09:42:03 2026";
        for (status, health) in [
            ("busy", BUSY),
            ("waiting", DIALOG),
            ("idle", IDLE),
            ("shell", IDLE_SHELLS),
        ] {
            let files = written(own, status);
            assert_eq!(files.health.as_deref(), Some(health));
            assert_eq!(files.activity_at, Some(rfc3339_utc(1_798_600_000)));
        }
        let new = written(own, "napping");
        assert_eq!(unknown_status(&new), Some("napping".to_owned()));
        // padded as `ps` pads it
        assert_ne!(written("Thu Dec 24  09:42:03 2026", "busy").health, None);
        // an earlier process of this pid, a start in another form, no file, half a file
        for other in ["Thu Dec 24 09:42:04 2026", "12345", ""] {
            assert_eq!(written(other, "busy"), ClaudeFiles::default());
        }
        let none = || claude_files_by_date(config.path(), 7, start, &|_| None, 0, 600);
        fs::write(config.path().join("sessions/7.json"), "{\"pid\":7,").unwrap();
        assert_eq!(none(), ClaudeFiles::default());
        fs::remove_file(config.path().join("sessions/7.json")).unwrap();
        assert_eq!(none(), ClaudeFiles::default());
    }
    use crate::fleet_proc::{Fixed, Proc};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    const NOW: u64 = 1_795_169_472; // 2026-11-20T10:11:12Z
    const STUCK: u64 = 10 * 60;

    /// A snapshot of one claude `pid` in `cwd`, started at `start` when that is told.
    fn one_claude(pid: u32, cwd: &str, start: Option<u64>) -> ProcSnapshot {
        ProcSnapshot {
            procs: BTreeMap::from([(
                pid,
                Proc {
                    comm: "claude".to_owned(),
                    pgid: pid,
                    tpgid: Some(pid),
                    cwd: Some(cwd.to_owned()),
                    default_socket_tmux: false,
                    start,
                },
            )]),
            ppids: BTreeMap::from([(pid, 1)]),
        }
    }

    /// A tree that says nothing of any config directory: the file is looked for under
    /// `~/.claude`, and the own-file check decides.
    fn plain(snapshot: ProcSnapshot) -> Fixed {
        Fixed(snapshot)
    }

    /// A tree that says each pid's `CLAUDE_CONFIG_DIR` besides the snapshot.
    struct WithConfig {
        snapshot: Fixed,
        dirs: BTreeMap<u32, String>,
    }

    impl ProcTree for WithConfig {
        fn snapshot(&self) -> ProcSnapshot {
            self.snapshot.snapshot()
        }

        fn claude_config_dir(&self, pid: u32) -> Option<String> {
            self.dirs.get(&pid).cloned()
        }
    }

    /// A home of its own, with `<home>/.claude/sessions` already there.
    fn home() -> (tempfile::TempDir, String) {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join(".claude/sessions")).unwrap();
        let home = t.path().to_string_lossy().into_owned();
        (t, home)
    }

    /// Claude Code's file of `pid` under `~/.claude`, as `fields` say (its `pid` filled in
    /// where the fields do not name one: a test may name another, to see it refused).
    fn pid_file(home: &str, pid: u32, fields: Value) {
        let mut body = fields;
        if body.get("pid").is_none() {
            body["pid"] = json!(pid);
        }
        fs::write(
            Path::new(home).join(format!(".claude/sessions/{pid}.json")),
            body.to_string(),
        )
        .unwrap();
    }

    /// One line of a transcript, as `fields` say.
    fn said(fields: Value) -> String {
        fields.to_string()
    }

    /// `<home>/.claude/projects/<slug>/<session_id>.jsonl` holding `lines`, its modification
    /// time set to `mtime` (epoch seconds).
    fn transcript(home: &str, cwd: &str, session_id: &str, lines: &[String], mtime: u64) {
        let slug: String = cwd
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = Path::new(home)
            .join(".claude/projects")
            .join(slug)
            .join(format!("{session_id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        fs::File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(mtime))
            .unwrap();
    }

    #[test]
    fn stuck_compact_minutes_is_the_default_a_number_or_a_warning() {
        let warnings = std::cell::RefCell::new(Vec::new());
        let warn = |line: &str| warnings.borrow_mut().push(line.to_owned());
        // not set: the default, silently
        assert_eq!(
            stuck_compact_minutes(&|_| None, &warn),
            STUCK_COMPACT_MIN_DEFAULT
        );
        assert!(warnings.borrow().is_empty());
        // a positive number of minutes
        assert_eq!(stuck_compact_minutes(&|_| Some("25".to_owned()), &warn), 25);
        assert!(warnings.borrow().is_empty());
        // anything else: one line each, and the default — the report never fails for it
        for bad in ["x", "0", "-3", "1.5", ""] {
            assert_eq!(
                stuck_compact_minutes(&|_| Some(bad.to_owned()), &warn),
                STUCK_COMPACT_MIN_DEFAULT,
                "{bad:?}"
            );
        }
        let lines = warnings.borrow().clone();
        assert_eq!(lines.len(), 5, "{lines:?}");
        for bad in ["x", "0", "-3", "1.5", ""] {
            assert!(
                lines.iter().any(|l| l.contains(&format!(
                    "{STUCK_COMPACT_MIN_ENV} is `{bad}`, not a positive number of minutes"
                ))),
                "{bad:?}: {lines:?}"
            );
        }
    }

    const ID: &str = "3925cdfc-68cf-44b7-ad23-77d0764802f7";

    #[test]
    fn only_a_conversation_id_is_told_as_one() {
        let told = |id: Value| conversation_id(&json!({"sessionId": id}));
        assert_eq!(told(json!(ID)).as_deref(), Some(ID));
        for bad in [
            json!("s1"),
            json!(7),
            json!("-".repeat(36)),
            json!(ID.replace('3', "g")),
            json!(format!("{ID}0")),
        ] {
            assert_eq!(told(bad.clone()), None, "{bad}");
        }
        assert_eq!(conversation_id(&json!({})), None);
    }

    #[test]
    fn the_pid_file_is_the_claudes_own_by_pid_and_proc_start() {
        let procs = one_claude(7, "/w", Some(1234));
        // its own pid, and a start that agrees — however the file writes it
        assert!(is_own_pid_file(
            &json!({"pid": 7, "procStart": 1234}),
            &procs,
            7
        ));
        assert!(is_own_pid_file(
            &json!({"pid": 7, "procStart": "1234"}),
            &procs,
            7
        ));
        // where either side tells no start, the pid alone decides
        assert!(is_own_pid_file(&json!({"pid": 7}), &procs, 7));
        assert!(is_own_pid_file(
            &json!({"pid": 7, "procStart": 1234}),
            &one_claude(7, "/w", None),
            7
        ));
        // another pid, or a file an earlier process of this pid left
        assert!(!is_own_pid_file(&json!({"pid": 8}), &procs, 7));
        assert!(!is_own_pid_file(
            &json!({"pid": 7, "procStart": 99}),
            &procs,
            7
        ));
        assert!(!is_own_pid_file(
            &json!({"pid": 7, "procStart": "99"}),
            &procs,
            7
        ));
    }

    #[test]
    fn the_episode_of_a_stuck_claude_is_the_uuid_of_the_line_that_stopped_it() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/home/yanggf/a/claudecat";
        let procs = plain(one_claude(pid, cwd, None));
        let of = |status: &str, lines: &[String]| {
            pid_file(
                &home,
                pid,
                json!({"status": status, "sessionId": "s1", "cwd": cwd}),
            );
            transcript(&home, cwd, "s1", lines, 0);
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
        };
        let compact = |fields: Value| {
            let mut line = json!({
                "type": "system", "subtype": "compact_boundary",
                "timestamp": "2026-11-20T09:00:00.000Z",
                "compactMetadata": {"trigger": "auto"}
            });
            for (k, v) in fields.as_object().unwrap() {
                line[k] = v.clone();
            }
            said(line)
        };
        // compact-stuck: the compaction's uuid; without one, its timestamp
        let told = of("idle", &[compact(json!({"uuid": "c-1"}))]);
        assert_eq!(
            (
                told.health.as_deref(),
                told.episode.as_deref(),
                told.status.as_deref()
            ),
            (Some(COMPACT_STUCK), Some("c-1"), Some("idle"))
        );
        let told = of("idle", &[compact(json!({}))]);
        assert_eq!(told.episode.as_deref(), Some("2026-11-20T09:00:00.000Z"));
        // a second compaction is another episode
        let told = of(
            "idle",
            &[
                compact(json!({"uuid": "c-1"})),
                compact(json!({"uuid": "c-2"})),
            ],
        );
        assert_eq!(told.episode.as_deref(), Some("c-2"));
        // api-error: the failed assistant line's uuid, and no timestamp stands in for it
        let failed = |fields: Value| {
            let mut line = json!({
                "type": "assistant", "timestamp": "2026-11-20T10:00:00.000Z",
                "isApiErrorMessage": true
            });
            for (k, v) in fields.as_object().unwrap() {
                line[k] = v.clone();
            }
            said(line)
        };
        let told = of("idle", &[failed(json!({"uuid": "a-9"}))]);
        assert_eq!(
            (told.health.as_deref(), told.episode.as_deref()),
            (Some(API_ERROR), Some("a-9"))
        );
        let told = of("idle", &[failed(json!({}))]);
        assert_eq!(
            (told.health.as_deref(), told.episode),
            (Some(API_ERROR), None)
        );
        // any other health has no episode, an assistant line after the compaction ends it
        let answered = said(json!({"type": "assistant", "uuid": "a-1"}));
        let told = of("idle", &[compact(json!({"uuid": "c-1"})), answered]);
        assert_eq!((told.health.as_deref(), told.episode), (Some(IDLE), None));
        let told = of("busy", &[compact(json!({"uuid": "c-1"}))]);
        assert_eq!((told.health.as_deref(), told.episode), (Some(BUSY), None));
        let told = of("waiting", &[]);
        assert_eq!((told.health.as_deref(), told.episode), (Some(DIALOG), None));
        drop(t);
    }

    #[test]
    fn a_rate_limit_api_error_carries_its_usable_quota_reset_and_no_other_health_does() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/home/yanggf/a/claudecat";
        let procs = plain(one_claude(pid, cwd, None));
        let of = |lines: &[String]| {
            pid_file(
                &home,
                pid,
                json!({"status": "idle", "sessionId": "s1", "cwd": cwd}),
            );
            transcript(&home, cwd, "s1", lines, 0);
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
        };
        let failed = |fields: Value| {
            let mut line = json!({
                "type": "assistant", "uuid": "a-9", "isApiErrorMessage": true
            });
            for (k, v) in fields.as_object().unwrap() {
                line[k] = v.clone();
            }
            said(line)
        };
        let at = NOW + 1800;
        // a `rate_limit` with a usable `resetsAt`: carried, with the api-error health
        let told = of(&[failed(json!({
            "error": "rate_limit", "quotaLimits": {"resetsAt": at}
        }))]);
        assert_eq!(
            (told.health.as_deref(), told.quota_resets_at),
            (Some(API_ERROR), Some(at))
        );
        // no usable reset -- missing, the wrong shape, or outside the sane range -- and
        // another error: an api-error still, but no reset time
        for fields in [
            json!({"error": "rate_limit"}),
            json!({"error": "rate_limit", "quotaLimits": {"resetsAt": "soon"}}),
            json!({"error": "rate_limit", "quotaLimits": {"resetsAt": 0}}),
            json!({"error": "rate_limit",
                   "quotaLimits": {"resetsAt": NOW + QUOTA_RESET_MAX_AHEAD_SECS + 1}}),
            json!({"error": "authentication_failed", "quotaLimits": {"resetsAt": at}}),
            json!({}),
        ] {
            let told = of(&[failed(fields.clone())]);
            assert_eq!(
                (told.health.as_deref(), told.quota_resets_at),
                (Some(API_ERROR), None),
                "{fields}"
            );
        }
        // the boundary: eight days ahead is believed, a second further is not
        let far = NOW + 8 * 24 * 3600;
        for (at, believed) in [(far, Some(far)), (far + 1, None)] {
            let told = of(&[failed(json!({
                "error": "rate_limit", "quotaLimits": {"resetsAt": at}
            }))]);
            assert_eq!(told.quota_resets_at, believed, "{at}");
        }
        // a real assistant line after it, and another health altogether: no reset time
        let told = of(&[
            failed(json!({"error": "rate_limit", "quotaLimits": {"resetsAt": at}})),
            said(json!({"type": "assistant", "uuid": "a-10"})),
        ]);
        assert_eq!(
            (told.health.as_deref(), told.quota_resets_at),
            (Some(IDLE), None)
        );
        drop(t);
    }

    #[test]
    fn health_comes_from_the_own_pid_file_and_the_transcript_tail() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/home/yanggf/a/claudecat";
        let procs = plain(one_claude(pid, cwd, None));
        let assistant = |at: &str, failed: bool| {
            said(json!({"type": "assistant", "timestamp": at, "isApiErrorMessage": failed}))
        };
        let compact = |at: &str| said(json!({"subtype": "compact_boundary", "timestamp": at}));
        let sidechain = |fields: Value| {
            let mut fields = fields;
            fields["isSidechain"] = json!(true);
            said(fields)
        };
        let of = |fields: Value, lines: &[String]| {
            pid_file(&home, pid, fields);
            transcript(&home, cwd, "s1", lines, 0);
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
        };
        let base = || json!({"status": "idle", "sessionId": "s1", "cwd": cwd});
        // busy and waiting need no transcript
        assert_eq!(
            of(json!({"status": "busy"}), &[]).health.as_deref(),
            Some(BUSY)
        );
        assert_eq!(
            of(json!({"status": "waiting"}), &[]).health.as_deref(),
            Some(DIALOG)
        );
        // `shell` (Claude Code 2.1.341: the turn is over, background shells still run) is read
        // as idle is: its transcript decides, and a plain idle one is `IDLE_SHELLS`
        let shell = || json!({"status": "shell", "sessionId": "s1", "cwd": cwd});
        let clean = of(shell(), &[assistant("2026-11-20T10:11:00.000Z", false)]);
        assert_eq!(clean.health.as_deref(), Some(IDLE_SHELLS));
        assert_eq!(clean.status.as_deref(), Some(STATUS_SHELL));
        assert_eq!(unknown_status(&clean), None);
        assert!(wakeable_idle(clean.health.as_deref()) && at_prompt(clean.status.as_deref()));
        let stuck = of(shell(), &[compact("2026-11-20T09:00:00.000Z")]);
        assert_eq!(stuck.health.as_deref(), Some(COMPACT_STUCK));
        assert!(
            stuck.episode.is_some(),
            "a stuck shell claude has its episode"
        );
        assert_eq!(
            of(
                shell(),
                &[
                    assistant("2026-11-20T10:10:00.000Z", false),
                    assistant("2026-11-20T10:11:00.000Z", true)
                ]
            )
            .health
            .as_deref(),
            Some(API_ERROR)
        );
        // a recent compaction and a manual one are a plain idle: with shells, `IDLE_SHELLS`
        assert_eq!(
            of(shell(), &[compact("2026-11-20T10:01:12.000Z")])
                .health
                .as_deref(),
            Some(IDLE_SHELLS)
        );
        // the other statuses are not at the prompt, and only idle healths are idle
        assert!(!at_prompt(Some(STATUS_BUSY)) && !at_prompt(Some(STATUS_WAITING)));
        assert!(!at_prompt(None) && !at_prompt(Some("frobnicate")));
        assert!(
            !wakeable_idle(Some(BUSY))
                && !wakeable_idle(Some(COMPACT_STUCK))
                && !wakeable_idle(None)
        );
        // idle, and nothing wrong in the transcript
        assert_eq!(
            of(base(), &[assistant("2026-11-20T10:11:00.000Z", false)])
                .health
                .as_deref(),
            Some(IDLE)
        );
        // the last compaction has no assistant line after it and is older than the minutes:
        // 11 minutes before NOW says stuck, exactly 10 does not
        assert_eq!(
            of(base(), &[compact("2026-11-20T09:00:00.000Z")])
                .health
                .as_deref(),
            Some(COMPACT_STUCK)
        );
        assert_eq!(
            of(base(), &[compact("2026-11-20T10:01:12.000Z")])
                .health
                .as_deref(),
            Some(IDLE),
            "exactly 10 minutes old is not older than 10 minutes"
        );
        // an assistant line after the compaction cancels it
        assert_eq!(
            of(
                base(),
                &[
                    compact("2026-11-20T09:00:00.000Z"),
                    assistant("2026-11-20T10:11:00.000Z", false)
                ]
            )
            .health
            .as_deref(),
            Some(IDLE)
        );
        // the last assistant line says the API call failed
        assert_eq!(
            of(
                base(),
                &[
                    assistant("2026-11-20T10:10:00.000Z", false),
                    assistant("2026-11-20T10:11:00.000Z", true)
                ]
            )
            .health
            .as_deref(),
            Some(API_ERROR)
        );
        // sidechain lines are not the conversation's
        assert_eq!(
            of(
                base(),
                &[
                    compact("2026-11-20T09:00:00.000Z"),
                    sidechain(
                        json!({"type": "assistant", "timestamp": "2026-11-20T10:11:00.000Z"})
                    ),
                ]
            )
            .health
            .as_deref(),
            Some(COMPACT_STUCK),
            "a sidechain assistant after the compaction is no answer"
        );
        assert_eq!(
            of(
                base(),
                &[sidechain(
                    json!({"type": "assistant", "timestamp": "2026-11-20T10:11:00.000Z",
                                   "isApiErrorMessage": true})
                )]
            )
            .health
            .as_deref(),
            Some(IDLE),
            "a sidechain API failure is not the conversation's"
        );
        // a compaction whose moment cannot be read: stuck cannot be told from not
        assert_eq!(
            of(base(), &[said(json!({"subtype": "compact_boundary"}))]).health,
            None
        );
        // a compaction a person asked for leaves Claude at its prompt by design: idle, however
        // old; an automatic one (or one that does not say) is judged by its age
        let compact_by = |at: &str, trigger: &str| {
            said(json!({"subtype": "compact_boundary", "timestamp": at,
                        "compactMetadata": {"trigger": trigger}}))
        };
        assert_eq!(
            of(base(), &[compact_by("2026-11-20T09:00:00.000Z", "manual")])
                .health
                .as_deref(),
            Some(IDLE)
        );
        assert_eq!(
            of(base(), &[compact_by("2026-11-20T09:00:00.000Z", "auto")])
                .health
                .as_deref(),
            Some(COMPACT_STUCK)
        );
        // a failed call before a compaction is behind it: a recent compaction is idle, not
        // api-error, and an old one is stuck
        assert_eq!(
            of(
                base(),
                &[
                    assistant("2026-11-20T10:00:00.000Z", true),
                    compact("2026-11-20T10:10:00.000Z")
                ]
            )
            .health
            .as_deref(),
            Some(IDLE)
        );
        assert_eq!(
            of(
                base(),
                &[
                    assistant("2026-11-20T08:00:00.000Z", true),
                    compact("2026-11-20T09:00:00.000Z")
                ]
            )
            .health
            .as_deref(),
            Some(COMPACT_STUCK)
        );
        // a line that is not JSON is skipped, not fatal
        assert_eq!(
            of(
                base(),
                &["nonsense".to_owned(), compact("2026-11-20T09:00:00.000Z")]
            )
            .health
            .as_deref(),
            Some(COMPACT_STUCK)
        );
        // no transcript at all: nothing has been written, so nothing is wrong
        pid_file(&home, pid, base());
        fs::remove_file(
            Path::new(&home)
                .join(".claude/projects/-home-yanggf-a-claudecat")
                .join("s1.jsonl"),
        )
        .unwrap();
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
                .health
                .as_deref(),
            Some(IDLE)
        );
        // no own file at all: nothing told
        fs::remove_file(Path::new(&home).join(format!(".claude/sessions/{pid}.json"))).unwrap();
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK),
            ClaudeFiles::default()
        );
        drop(t);
    }

    #[test]
    fn an_unknown_status_is_carried_capped_and_a_known_one_is_not_unknown() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/home/yanggf/a/claudecat";
        let procs = plain(one_claude(pid, cwd, None));
        let of = |status: &str, lines: &[String]| {
            pid_file(
                &home,
                pid,
                json!({"status": status, "sessionId": "s1", "cwd": cwd}),
            );
            transcript(&home, cwd, "s1", lines, 0);
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
        };
        // a status this build does not know: no health guessed, the raw status carried
        let told = of("frobnicate", &[]);
        assert_eq!(told.health, None);
        assert_eq!(told.status.as_deref(), Some("frobnicate"));
        assert_eq!(unknown_status(&told).as_deref(), Some("frobnicate"));
        // carried at most UNKNOWN_STATUS_MAX_CHARS characters, however long the file's word
        let long = "x".repeat(UNKNOWN_STATUS_MAX_CHARS + 40);
        let told = of(&long, &[]);
        assert_eq!(
            unknown_status(&told),
            Some("x".repeat(UNKNOWN_STATUS_MAX_CHARS))
        );
        // a hostile status is carried as written (printing escapes it, at the places that
        // print — checked in fleet_sessions and fleet_ensure), still capped
        let hostile = format!("\u{1b}[2J\u{202e}{}", "y".repeat(60));
        let told = of(&hostile, &[]);
        assert_eq!(
            unknown_status(&told),
            Some(
                hostile
                    .chars()
                    .take(UNKNOWN_STATUS_MAX_CHARS)
                    .collect::<String>()
            )
        );
        assert_eq!(told.health, None);
        // known statuses are never unknown, even where the health cannot be told for another
        // reason: an idle whose compaction's moment cannot be read
        let unreadable = of("idle", &[said(json!({"subtype": "compact_boundary"}))]);
        assert_eq!(unreadable.health, None);
        assert_eq!(unknown_status(&unreadable), None);
        assert_eq!(unknown_status(&of("busy", &[])), None);
        assert_eq!(unknown_status(&of("shell", &[])), None);
        // no own file: no status, so nothing unknown is carried either
        fs::remove_file(Path::new(&home).join(format!(".claude/sessions/{pid}.json"))).unwrap();
        let told = claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK);
        assert_eq!(told, ClaudeFiles::default());
        assert_eq!(unknown_status(&told), None);
        // and `actual` of the one claude below a pane carries it alongside the untold health
        let alone = world(&[(40, 1, "claude", Some("/c"))]);
        pid_file(
            &home,
            40,
            json!({"pid": 40, "status": "frobnicate", "cwd": "/c"}),
        );
        let told = actual(&plain(alone.clone()), &alone, &home, &[40], NOW, STUCK);
        assert_eq!(
            (told.health, told.health_unknown.as_deref()),
            (None, Some("frobnicate"))
        );
        drop(t);
    }

    #[test]
    fn the_own_file_rule_decides_whose_file_it_is() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/w";
        let procs = plain(one_claude(pid, cwd, Some(1234)));
        let busy = |extra: Value| {
            let mut fields = json!({"status": "busy", "statusUpdatedAt": 1_795_169_400_000_u64});
            if let Value::Object(more) = extra {
                for (k, v) in more {
                    fields[k] = v;
                }
            }
            fields
        };
        // a file that names another pid
        pid_file(&home, pid, busy(json!({"pid": 8})));
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK),
            ClaudeFiles::default(),
            "the file names another pid"
        );
        // a file an earlier process of this pid left
        pid_file(&home, pid, busy(json!({"procStart": 99})));
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK),
            ClaudeFiles::default(),
            "the file names an earlier start"
        );
        // this one's own
        pid_file(&home, pid, busy(json!({"procStart": 1234})));
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
                .activity_at
                .as_deref(),
            Some("2026-11-20T10:10:00Z")
        );
        drop(t);
    }

    #[test]
    fn activity_is_the_later_of_the_pid_files_word_and_the_transcripts_mtime() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/w";
        let procs = plain(one_claude(pid, cwd, None));
        let of = |status_at: Value, mtime: u64| {
            pid_file(
                &home,
                pid,
                json!({"status": "busy", "sessionId": "s1", "cwd": cwd, "statusUpdatedAt": status_at}),
            );
            transcript(&home, cwd, "s1", &[], mtime);
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK).activity_at
        };
        // the file's word is later
        assert_eq!(
            of(json!(1_795_169_400_000_u64), 1_795_160_000).as_deref(),
            Some("2026-11-20T10:10:00Z")
        );
        // the transcript's mtime is later
        assert_eq!(
            of(json!(1_795_160_000_000_u64), 1_795_169_400).as_deref(),
            Some("2026-11-20T10:10:00Z")
        );
        // `updatedAt` stands in where the file has only that
        pid_file(
            &home,
            pid,
            json!({"status": "busy", "sessionId": "s1", "cwd": cwd,
                   "updatedAt": 1_795_169_400_000_u64}),
        );
        transcript(&home, cwd, "s1", &[], 0);
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
                .activity_at
                .as_deref(),
            Some("2026-11-20T10:10:00Z"),
            "updatedAt alone is told"
        );
        // neither: nothing told (no timestamps in the file, no transcript written at all)
        pid_file(
            &home,
            pid,
            json!({"status": "busy", "sessionId": "s1", "cwd": cwd}),
        );
        fs::remove_file(
            Path::new(&home)
                .join(".claude/projects/-w")
                .join("s1.jsonl"),
        )
        .unwrap();
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK).activity_at,
            None
        );
        drop(t);
    }

    #[test]
    fn only_the_last_256k_of_a_transcript_is_read_and_a_partial_first_line_dropped() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/w";
        let procs = plain(one_claude(pid, cwd, None));
        // a transcript past 256 KiB: an assistant line whose API call failed at the head, a
        // compaction at the tail. Read whole it would say `api-error` (that assistant is the
        // last one); read as its tail it says `compact-stuck`.
        let padding = said(json!({"type": "user", "message": "x".repeat(600)}));
        let head = said(
            json!({"type": "assistant", "timestamp": "2026-11-20T09:00:00.000Z",
                               "isApiErrorMessage": true}),
        );
        let count = (usize::try_from(TRANSCRIPT_TAIL).unwrap() / (padding.len() + 1)) + 4;
        let mut lines = vec![head];
        lines.extend(std::iter::repeat_n(padding, count));
        lines.push(said(
            json!({"subtype": "compact_boundary", "timestamp": "2026-11-20T09:00:00.000Z"}),
        ));
        assert!(
            lines.iter().map(|l| l.len() + 1).sum::<usize>()
                > usize::try_from(TRANSCRIPT_TAIL).unwrap(),
            "the fixture is longer than the tail"
        );
        pid_file(
            &home,
            pid,
            json!({"status": "idle", "sessionId": "s1", "cwd": cwd}),
        );
        transcript(&home, cwd, "s1", &lines, 0);
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK)
                .health
                .as_deref(),
            Some(COMPACT_STUCK),
            "the assistant line at the head is outside the tail"
        );
        // a tail that is all one line (one message longer than the tail) tells nothing: cannot
        // tell, never `idle`
        let giant = said(json!({"type": "user", "message": "x".repeat(300 * 1024)}));
        transcript(&home, cwd, "s1", &[giant], 0);
        assert_eq!(
            claude_files(&procs, &procs.snapshot(), &home, pid, NOW, STUCK).health,
            None
        );
        drop(t);
    }

    #[test]
    fn the_config_dir_is_the_claudes_own_when_absolute_else_the_homes() {
        let (t, home) = home();
        let pid = 7;
        let cwd = "/w";
        // its own config directory, absolute: the file is found there
        let own = t.path().join("own-config");
        fs::create_dir_all(own.join("sessions")).unwrap();
        fs::write(
            own.join("sessions/7.json"),
            json!({"pid": 7, "status": "busy", "statusUpdatedAt": 1_795_169_400_000_u64})
                .to_string(),
        )
        .unwrap();
        let absolute = WithConfig {
            snapshot: Fixed(one_claude(pid, cwd, None)),
            dirs: BTreeMap::from([(pid, own.to_string_lossy().into_owned())]),
        };
        assert_eq!(
            claude_files(&absolute, &absolute.snapshot(), &home, pid, NOW, STUCK)
                .health
                .as_deref(),
            Some(BUSY)
        );
        // the same value but relative: `~/.claude` it is
        fs::write(
            Path::new(&home).join(".claude/sessions/7.json"),
            json!({"pid": 7, "status": "waiting"}).to_string(),
        )
        .unwrap();
        let relative = WithConfig {
            dirs: BTreeMap::from([(pid, "relative".to_owned())]),
            ..absolute
        };
        assert_eq!(
            claude_files(&relative, &relative.snapshot(), &home, pid, NOW, STUCK)
                .health
                .as_deref(),
            Some(DIALOG)
        );
        // nothing told of it: `~/.claude` again, and nothing is there
        fs::remove_file(Path::new(&home).join(".claude/sessions/7.json")).unwrap();
        let none = WithConfig {
            dirs: BTreeMap::new(),
            ..relative
        };
        assert_eq!(
            claude_files(&none, &none.snapshot(), &home, pid, NOW, STUCK),
            ClaudeFiles::default()
        );
        drop(t);
    }

    /// A snapshot with the given processes in it, ppids straight up to pid 1.
    fn world(rows: &[(u32, u32, &str, Option<&str>)]) -> ProcSnapshot {
        let mut procs = ProcSnapshot::default();
        for &(pid, ppid, comm, cwd) in rows {
            procs.ppids.insert(pid, ppid);
            procs.procs.insert(
                pid,
                Proc {
                    comm: comm.to_owned(),
                    pgid: pid,
                    tpgid: Some(pid),
                    cwd: cwd.map(str::to_owned),
                    default_socket_tmux: false,
                    start: None,
                },
            );
        }
        procs
    }

    #[test]
    fn actual_tells_what_runs_below_the_panes_and_of_several_only_their_activity() {
        let (t, home) = home();
        let procs = world(&[
            (10, 1, "zsh", None),
            (30, 10, "claude", Some("/a")),
            (31, 10, "claude", Some("/b")),
            (32, 10, "node", None),
        ]);
        let procs_told = plain(procs.clone());
        pid_file(
            &home,
            30,
            json!({"pid": 30, "status": "busy", "statusUpdatedAt": 1_795_169_400_000_u64,
                "sessionId": ID}),
        );
        pid_file(
            &home,
            31,
            json!({"pid": 31, "status": "waiting", "statusUpdatedAt": 1_795_160_000_000_u64,
                "sessionId": ID}),
        );
        // a claude the session's Claude started (a `claude -p` it runs as a tool) is not the
        // session's: the outer one's health is told
        let nested = world(&[
            (10, 1, "zsh", None),
            (30, 10, "claude", Some("/a")),
            (35, 30, "claude", Some("/a")),
        ]);
        let told = actual(&plain(nested.clone()), &nested, &home, &[10], NOW, STUCK);
        assert_eq!(
            (told.pid, told.health.as_deref(), told.session_id.as_deref()),
            (Some(30), Some(BUSY), Some(ID)),
            "the outer claude is the session's"
        );
        // two claudes below one pane: running, the lowest pid, the latest activity, no health
        let told = actual(&procs_told, &procs, &home, &[10], NOW, STUCK);
        assert!(told.running);
        assert_eq!(told.pid, Some(30));
        assert_eq!(told.activity_at.as_deref(), Some("2026-11-20T10:10:00Z"));
        assert!(
            told.health.is_none(),
            "which claude's health is the session's cannot be told"
        );
        assert_eq!(told.session_id, None, "nor which conversation");
        // the pane's own process is the claude: still found, and alone its health is told
        let alone = world(&[(40, 1, "claude", Some("/c"))]);
        pid_file(
            &home,
            40,
            json!({"pid": 40, "status": "idle", "sessionId": "s", "cwd": "/c"}),
        );
        let told = actual(&plain(alone.clone()), &alone, &home, &[40], NOW, STUCK);
        assert_eq!(
            (told.running, told.pid, told.health.as_deref()),
            (true, Some(40), Some(IDLE)),
            "no transcript written: nothing is wrong"
        );
        // nothing below but a shell
        let empty = world(&[(50, 1, "bash", None)]);
        assert_eq!(
            actual(&plain(empty.clone()), &empty, &home, &[50], NOW, STUCK),
            Actual::default()
        );
        drop(t);
    }

    /// A pane whose process is `pane_pid`, in tmux session `session`.
    fn pane_of(session: &str, pane_pid: u32) -> Pane {
        Pane {
            session: session.to_owned(),
            session_id: format!("${pane_pid}"),
            window_id: format!("@{pane_pid}"),
            pane_id: format!("%{pane_pid}"),
            pane_pid,
            in_mode: false,
            dead: false,
            attached: 0,
            held: false,
            window_index: 0,
            active: true,
            window: "0".to_owned(),
        }
    }

    #[test]
    fn undesired_are_the_claudes_of_tmux_sessions_no_row_names() {
        let (t, home) = home();
        let procs = world(&[
            (10, 1, "zsh", None), // the pane of session `stray`
            (11, 10, "claude", Some("/stray")),
            (12, 1, "zsh", None), // the pane of session `bsr`: a row names it
            (13, 12, "claude", Some("/bsr")),
            (14, 1, "claude", Some("/plain")), // below no pane at all
            (15, 1, "zsh", None),              // the pane of session `dark`
            (16, 15, "claude", None),          // its directory cannot be read
        ]);
        let panes = [
            pane_of("stray", 10),
            pane_of("bsr", 12),
            pane_of("dark", 15),
        ];
        pid_file(
            &home,
            11,
            json!({"pid": 11, "status": "busy", "statusUpdatedAt": 1_795_169_400_000_u64}),
        );
        // the claude of `dark` runs a status this build does not know: its health is not told,
        // but the raw status is carried on the undesired session, not dropped
        pid_file(&home, 16, json!({"pid": 16, "status": "frobnicate"}));
        let named = vec!["bsr".to_owned()];
        let found = undesired(
            &plain(procs.clone()),
            &procs,
            &panes,
            &named,
            &home,
            NOW,
            STUCK,
        );
        assert_eq!(
            found,
            vec![
                UndesiredSession {
                    question: None,
                    tmux: "stray".to_owned(),
                    pid: 11,
                    cwd: Some("/stray".to_owned()),
                    running: true,
                    activity_at: Some("2026-11-20T10:10:00Z".to_owned()),
                    session_id: None,
                    health: Some(BUSY.to_owned()),
                    health_unknown: None,
                    flag: RUNNING_NOT_DESIRED.to_owned(),
                    variant: None,
                    model: None,
                },
                UndesiredSession {
                    question: None,
                    tmux: "dark".to_owned(),
                    pid: 16,
                    cwd: None,
                    running: true,
                    activity_at: None,
                    session_id: None,
                    health: None,
                    health_unknown: Some("frobnicate".to_owned()),
                    flag: RUNNING_NOT_DESIRED.to_owned(),
                    variant: None,
                    model: None,
                },
            ],
            "the claude of the named session and the one below no pane are not findings"
        );
        drop(t);
    }

    /// A tree whose `program_hint` names exe/cmdline markers by pid, as `ProcFs`
    /// reads them: what tells a `node` running codex from a plain `node`.
    struct WithHints {
        snapshot: Fixed,
        hints: BTreeMap<u32, String>,
    }

    impl ProcTree for WithHints {
        fn snapshot(&self) -> ProcSnapshot {
            self.snapshot.snapshot()
        }

        fn program_hint(&self, pid: u32) -> Option<String> {
            self.hints.get(&pid).cloned()
        }
    }

    #[test]
    fn pane_program_is_the_foreground_programs_classification() {
        let (t, home) = home();
        // a shell pane with codex in its foreground group
        let mut procs = world(&[(10, 1, "zsh", None), (20, 10, "codex", None)]);
        procs.procs.get_mut(&20).unwrap().pgid = 20;
        procs.procs.get_mut(&10).unwrap().tpgid = Some(20);
        let told = actual(&plain(procs.clone()), &procs, &home, &[10], NOW, STUCK);
        assert_eq!(told.program.as_deref(), Some("codex"));
        assert!(
            !told.running,
            "no claude runs there, and that changes nothing"
        );
        // a pane whose own process exec'd codex: no foreground process below it
        let execd = world(&[(30, 1, "codex", None)]);
        let told = actual(&plain(execd.clone()), &execd, &home, &[30], NOW, STUCK);
        assert_eq!(told.program.as_deref(), Some("codex"));
        // an idle shell at its prompt: the shell itself is no program
        let idle = world(&[(40, 1, "zsh", None)]);
        let told = actual(&plain(idle.clone()), &idle, &home, &[40], NOW, STUCK);
        assert_eq!(told.program, None);
        // an nvm codex: its comm is `node`, its hint names the codex binary
        let mut nodecx = world(&[(50, 1, "bash", None), (51, 50, "node", None)]);
        nodecx.procs.get_mut(&51).unwrap().pgid = 51;
        nodecx.procs.get_mut(&50).unwrap().tpgid = Some(51);
        let with_hints = WithHints {
            snapshot: Fixed(nodecx.clone()),
            hints: BTreeMap::from([(
                51,
                "/home/u/.nvm/versions/node/v22/bin/node /home/u/.nvm/versions/node/v22/lib/node_modules/@openai/codex/bin/codex.js"
                    .to_owned(),
            )]),
        };
        let told = actual(&with_hints, &nodecx, &home, &[50], NOW, STUCK);
        assert_eq!(
            told.program.as_deref(),
            Some("codex"),
            "claimed by its hint"
        );
        // the same node with no hint is told as the other program it is
        let told = actual(&plain(nodecx.clone()), &nodecx, &home, &[50], NOW, STUCK);
        assert_eq!(told.program.as_deref(), Some("node"));
        // claude in front is "claude", whatever else runs below the pane
        let mut front = world(&[(60, 1, "zsh", None), (61, 60, "claude", Some("/c"))]);
        front.procs.get_mut(&61).unwrap().pgid = 61;
        front.procs.get_mut(&60).unwrap().tpgid = Some(61);
        let told = actual(&plain(front.clone()), &front, &home, &[60], NOW, STUCK);
        assert_eq!(told.program.as_deref(), Some("claude"));
        drop(t);
    }

    const BG_ID: &str = "7d1f0c52-1111-4222-8333-944445555666";

    /// A window's claude 7 whose conversation is parked, and the processes `pids` beside it.
    fn parked(pids: &[u32]) -> (tempfile::TempDir, String, ProcSnapshot) {
        let (t, home) = home();
        let mut procs = one_claude(7, "/w", Some(100));
        for pid in pids {
            let mut bg = one_claude(*pid, "/w", Some(u64::from(*pid) * 10));
            procs.procs.append(&mut bg.procs);
        }
        pid_file(
            &home,
            7,
            json!({"procStart": 100, "sessionId": ID, "cwd": "/w", "status": "busy",
                "parkedJobId": "e39795b1", "statusUpdatedAt": (NOW - 9000) * 1000}),
        );
        (t, home, procs)
    }

    fn bg_file(home: &str, pid: u32, start: u64) {
        pid_file(
            home,
            pid,
            json!({"procStart": start, "kind": "bg", "jobId": "e39795b1", "sessionId": BG_ID,
                "cwd": "/w", "status": "idle", "statusUpdatedAt": (NOW - 60) * 1000}),
        );
    }

    fn files_of_7(home: &str, procs: &ProcSnapshot) -> ClaudeFiles {
        claude_files(&plain(procs.clone()), procs, home, 7, NOW, STUCK)
    }

    #[test]
    fn a_parked_conversation_is_told_by_its_background_session() {
        let (_t, home, procs) = parked(&[8]);
        bg_file(&home, 8, 80);
        let told = actual(&plain(procs.clone()), &procs, &home, &[7], NOW, STUCK);
        assert_eq!(told.health.as_deref(), Some(IDLE));
        assert_eq!(told.activity_at, Some(rfc3339_utc(NOW - 60)));
        assert_eq!(told.session_id.as_deref(), Some(BG_ID));
        assert_eq!((told.pid, told.pid_start), (Some(7), Some(100)));
    }

    #[test]
    fn a_parked_conversation_that_cannot_be_found_is_never_told_busy() {
        let lost = ClaudeFiles {
            activity_at: Some(rfc3339_utc(NOW - 9000)),
            ..ClaudeFiles::default()
        };
        // its process is gone
        let (_t, home, procs) = parked(&[]);
        bg_file(&home, 8, 80);
        assert_eq!(files_of_7(&home, &procs), lost);
        // the pid is another process's now
        let (_t, home, procs) = parked(&[8]);
        bg_file(&home, 8, 81);
        assert_eq!(files_of_7(&home, &procs), lost);
        // a start or a directory it does not say
        for (start, cwd) in [(json!(null), "/w"), (json!("abc"), "/w"), (json!(80), "")] {
            pid_file(
                &home,
                8,
                json!({"procStart": start, "kind": "bg", "jobId": "e39795b1",
                    "sessionId": BG_ID, "cwd": cwd, "status": "idle"}),
            );
            assert_eq!(files_of_7(&home, &procs), lost);
        }
        // or another program's, of which no start is told
        let (_t, home, mut procs) = parked(&[8]);
        bg_file(&home, 8, 80);
        let other = procs.procs.get_mut(&8).unwrap();
        (other.comm, other.start) = ("bash".to_owned(), None);
        assert_eq!(files_of_7(&home, &procs), lost);
        // two say they are it
        let (_t, home, procs) = parked(&[8, 9]);
        bg_file(&home, 8, 80);
        bg_file(&home, 9, 90);
        assert_eq!(files_of_7(&home, &procs), lost);
    }

    #[test]
    fn a_mac_parked_conversation_is_told_as_on_linux() {
        let (t, home, _) = parked(&[]);
        let config = t.path().join(".claude");
        let start = 1_798_105_323;
        let date = "Thu Dec 24 09:42:03 2026";
        let window = json!({"procStart": date, "cwd": "/w", "status": "busy",
            "parkedJobId": "e39795b1", "statusUpdatedAt": (NOW - 9000) * 1000});
        pid_file(&home, 7, window);
        let bg = |pid: u32| {
            pid_file(
                &home,
                pid,
                json!({"procStart": date, "kind": "bg", "jobId": "e39795b1",
                    "sessionId": BG_ID, "cwd": "/w", "status": "idle",
                    "statusUpdatedAt": (NOW - 60) * 1000}),
            )
        };
        bg(8);
        let told = |start_of: &dyn Fn(u32) -> Option<u64>| {
            claude_files_by_date(&config, 7, start, start_of, NOW, STUCK)
        };
        let found = told(&|_| Some(start));
        assert_eq!(found.health.as_deref(), Some(IDLE));
        assert_eq!(found.session_id.as_deref(), Some(BG_ID));
        assert_eq!(found.activity_at, Some(rfc3339_utc(NOW - 60)));
        assert_eq!(told(&|_| None).health, None);
        assert_eq!(told(&|_| Some(start + 1)).health, None);
        bg(9);
        assert_eq!(told(&|_| Some(start)).health, None);
    }

    fn assistant(text: &str) -> String {
        said(json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}))
    }

    fn asked_of(status: &str, lines: &[String]) -> Option<String> {
        let (_t, home) = home();
        let procs = one_claude(7, "/w", None);
        pid_file(
            &home,
            7,
            json!({"sessionId": ID, "cwd": "/w", "status": status}),
        );
        transcript(&home, "/w", ID, lines, NOW - 60);
        files_of_7(&home, &procs).question
    }

    #[test]
    fn the_question_an_idle_claude_stopped_on_is_told() {
        let ask = assistant("做完了。\n\n1. 測試都過；**要現在部署嗎？**\n\n我等你回覆。");
        for status in ["idle", "shell"] {
            assert_eq!(
                asked_of(status, std::slice::from_ref(&ask)).as_deref(),
                Some("要現在部署嗎？")
            );
        }
        // a tool's result, a meta line and a later turn with no text change nothing
        let after = [
            ask.clone(),
            said(json!({"type": "assistant", "message": {"content": [{"type": "tool_use"}]}})),
            said(json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}})),
            said(json!({"type": "user", "isMeta": true, "message": {"content": "meta"}})),
        ];
        assert_eq!(asked_of("idle", &after).as_deref(), Some("要現在部署嗎？"));
        assert_eq!(
            asked_of("idle", &[assistant("- ## Ship `it` (now?)")]).as_deref(),
            Some("Ship it (now?)")
        );
    }

    #[test]
    fn no_question_is_told_where_none_waits() {
        let ask = assistant("要部署嗎？");
        let one = std::slice::from_ref(&ask);
        assert_eq!(asked_of("busy", one), None);
        for content in [json!("好"), json!([{"type": "text", "text": "好"}])] {
            let prompt = said(json!({"type": "user", "message": {"content": content}}));
            assert_eq!(asked_of("idle", &[ask.clone(), prompt]), None);
        }
        let error = said(json!({"type": "assistant", "isApiErrorMessage": true,
            "message": {"content": [{"type": "text", "text": "retry?"}]}}));
        assert_eq!(asked_of("idle", &[ask.clone(), error]), None);
        let side = said(json!({"type": "assistant", "isSidechain": true,
            "message": {"content": [{"type": "text", "text": "要部署嗎？"}]}}));
        assert_eq!(asked_of("idle", &[side]), None);
        assert_eq!(asked_of("idle", &[assistant("做完了。")]), None);
        // a question further up than the 3 last lines
        assert_eq!(asked_of("idle", &[assistant("好嗎？\na\nb\nc")]), None);
    }

    #[test]
    fn a_long_question_is_cut() {
        let long = format!("{}？", "問".repeat(200));
        let told = asked_of("idle", &[assistant(&long)]).unwrap();
        assert_eq!(told, format!("{}…", "問".repeat(120)));
    }
}
