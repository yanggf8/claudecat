//! `fleet ensure` wakes a session whose claude stopped after a compaction or an API error, and
//! says when it cannot. Process level only: the pane's claude is judged by Claude Code's own
//! files (`fleet_actual`), a wake is one line typed into its pane and then, as a press of its
//! own, the Enter after it (`submit_nudge`: Claude Code takes text and Enter in one burst for a
//! paste and swallows the Enter). The only screen read is the input box and the words `esc to
//! interrupt`, to see what is typed there and whether it was submitted; nothing here reads a
//! transcript's text or a board.
//!
//! Per row, per episode — one stop of one conversation, told by the `uuid` of the line that
//! stopped it — the wake is tried at most `CLAUDECAT_WAKE_MAX` times, `CLAUDECAT_WAKE_RETRY_MIN`
//! minutes apart; a claude still stopped after the last try and the interval is `cannot-wake`.
//! A dialog on its screen is never typed into: one that lasts `CLAUDECAT_DIALOG_STUCK_MIN`
//! minutes is `dialog-stuck`. Both are told once per episode, and again every hour while they
//! last, to the board the row names (`notify`), through `llm4cc`; a post that fails is tried
//! again by the next round and never fails ensure.
use crate::fleet::rfc3339_utc;
use crate::fleet_actual::{
    claude_files, claudes_below, outermost, stuck_compact_minutes, ClaudeFiles, API_ERROR, BUSY,
    COMPACT_STUCK, DIALOG, IDLE,
};
use crate::fleet_ensure::{append_log, Env, RowOutcome, StateFile};
use crate::fleet_proc::ProcSnapshot;
use crate::fleet_sessions::{parse_notify, printable, SessionRow, DEFAULT_NUDGE};
use crate::fleet_tmux::{Guard, Keys, Pane, Sent};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// At most this many wakes of one episode.
pub const WAKE_MAX_ENV: &str = "CLAUDECAT_WAKE_MAX";
pub const WAKE_MAX_DEFAULT: u64 = 3;
/// At least this many minutes between two wakes of one episode, and after the last one before it
/// is `cannot-wake`.
pub const WAKE_RETRY_MIN_ENV: &str = "CLAUDECAT_WAKE_RETRY_MIN";
pub const WAKE_RETRY_MIN_DEFAULT: u64 = 15;
/// A dialog on the screen this many minutes in a row is `dialog-stuck`.
pub const DIALOG_STUCK_MIN_ENV: &str = "CLAUDECAT_DIALOG_STUCK_MIN";
pub const DIALOG_STUCK_MIN_DEFAULT: u64 = 10;
/// A notice that is still true is told again after this many minutes, not before.
pub const NOTIFY_REPEAT_MIN: u64 = 60;

/// What `wake` reports of a row.
pub const WOKEN: &str = "woken";
pub const CANNOT_WAKE: &str = "cannot-wake";
pub const DIALOG_STUCK: &str = "dialog-stuck";
/// The nudge was typed and Enter pressed 1 + `ENTER_RETRIES` times, and it is still in the input
/// box. It counts as a wake; the next round finds one copy there and presses Enter only.
pub const NOT_SUBMITTED: &str = "not-submitted";
/// Between two presses of one wake the claude was no longer idle (a dialog), or the box was not
/// what the step expects.
const CHANGED_MID_WAKE: &str = "skip:changed-mid-wake";

/// The waits of the wake: after typing, before the box is read (Claude Code has to have taken the
/// keys in); between two readings of the screen after an Enter; how many readings that is
/// (`CONFIRM_POLLS` x `POLL` = 10 s); and how many more Enters, and never a retyping, after the
/// first when the box does not empty.
const SETTLE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_secs(1);
const CONFIRM_POLLS: u32 = 10;
/// After a `C-u`, before the box is read: Claude Code has to have redrawn it.
const SETTLE_KEY: Duration = Duration::from_millis(300);
const ENTER_RETRIES: u32 = 2;
/// What Claude Code shows while it works; its presence in the footer just below the input box
/// means the nudge was taken.
const WORKING: &str = "esc to interrupt";

/// How long an `llm4cc` post may take before it is given up (and tried again next round).
const POST_TIMEOUT: Duration = Duration::from_secs(30);

/// The numbers of the wake, from the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakeConfig {
    pub max_wakes: u32,
    pub retry_secs: u64,
    pub dialog_secs: u64,
    /// `CLAUDECAT_STUCK_COMPACT_MIN` in seconds: how old a compaction is to be stuck.
    pub stuck_secs: u64,
}

impl Default for WakeConfig {
    fn default() -> WakeConfig {
        WakeConfig {
            max_wakes: WAKE_MAX_DEFAULT as u32,
            retry_secs: WAKE_RETRY_MIN_DEFAULT * 60,
            dialog_secs: DIALOG_STUCK_MIN_DEFAULT * 60,
            stuck_secs: crate::fleet_actual::STUCK_COMPACT_MIN_DEFAULT * 60,
        }
    }
}

/// A positive whole number in the variable `name`, `default` where it is not set; where it is
/// set to anything else that value is ignored after `warn` says one line: ensure never fails
/// for it.
fn positive(
    get: &dyn Fn(&str) -> Option<String>,
    warn: &dyn Fn(&str),
    name: &str,
    default: u64,
) -> u64 {
    let Some(said) = get(name) else {
        return default;
    };
    match said.parse::<u64>() {
        Ok(n) if n > 0 => n,
        _ => {
            warn(&format!(
                "fleet ensure: {name} is `{}`, not a positive whole number: ignored, using {default}",
                printable(&said)
            ));
            default
        }
    }
}

impl WakeConfig {
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>, warn: &dyn Fn(&str)) -> WakeConfig {
        WakeConfig {
            max_wakes: u32::try_from(positive(get, warn, WAKE_MAX_ENV, WAKE_MAX_DEFAULT))
                .unwrap_or(u32::MAX),
            retry_secs: positive(get, warn, WAKE_RETRY_MIN_ENV, WAKE_RETRY_MIN_DEFAULT)
                .saturating_mul(60),
            dialog_secs: positive(get, warn, DIALOG_STUCK_MIN_ENV, DIALOG_STUCK_MIN_DEFAULT)
                .saturating_mul(60),
            stuck_secs: stuck_compact_minutes(get, warn).saturating_mul(60),
        }
    }
}

/// One running claude: its pid and the process's start (`Proc::start`, the 22nd field of
/// `/proc/<pid>/stat`; `None` where it cannot be read). A pid alone is reused; the same pair
/// is the same process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeId {
    pub pid: u32,
    pub start: Option<u64>,
}

/// One stop of one conversation, and what was done about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    /// The `uuid` of the line that stopped it (`fleet_actual::Health::episode`).
    pub key: String,
    /// `compact-stuck` or `api-error`.
    pub health: String,
    /// Wakes typed, counted before the keys go.
    pub wakes: u32,
    pub last_wake_at: Option<u64>,
    /// The max was used and it was still stopped after the interval: kept until it is over.
    #[serde(default)]
    pub gave_up: bool,
    /// When the board was last told of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_at: Option<u64>,
    /// The claude it belongs to: an episode ends when that process is replaced. A state file
    /// from before this has none, which is a different claude.
    #[serde(default)]
    pub claude: Option<ClaudeId>,
    /// How the last wake that was counted ended, when it ended in one of `woken` or
    /// `not-submitted` (a wake that stopped half way says nothing): what the WAKE column shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
}

/// A dialog on the screen, since when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dialog {
    pub since: u64,
    /// The claude it is on the screen of (as `Episode::claude`).
    #[serde(default)]
    pub claude: Option<ClaudeId>,
    /// It lasted `CLAUDECAT_DIALOG_STUCK_MIN` minutes.
    #[serde(default)]
    pub stuck: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_at: Option<u64>,
}

/// What the wake keeps of one row in the ensure state file. A file written before the wake has
/// none of it and reads as empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode: Option<Episode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog: Option<Dialog>,
}

impl WakeState {
    pub fn is_empty(&self) -> bool {
        self.episode.is_none() && self.dialog.is_none()
    }

    /// What the row's wake is as of now, while an episode lasts: `dialog-stuck`, `cannot-wake`,
    /// `not-submitted` (the last wake was typed and not taken), `woken` (a wake was typed and the
    /// episode is not over), or none.
    pub fn label(&self) -> Option<&'static str> {
        if self.dialog.as_ref().is_some_and(|d| d.stuck) {
            Some(DIALOG_STUCK)
        } else if self.episode.as_ref().is_some_and(|e| e.gave_up) {
            Some(CANNOT_WAKE)
        } else if self.episode.as_ref().is_some_and(|e| e.wakes > 0) {
            let not_submitted = self
                .episode
                .as_ref()
                .is_some_and(|e| e.last.as_deref() == Some(NOT_SUBMITTED));
            Some(if not_submitted { NOT_SUBMITTED } else { WOKEN })
        } else {
            None
        }
    }
}

/// The board a notice is posted to. A seam: the tests' is a fake that touches no network.
pub trait Board {
    /// `llm4cc board post <board> --to <to> --author <author> --body <body>`.
    fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String>;
}

/// `llm4cc`, the program that posts (under the PATH of a systemd user unit it is not on, so
/// `search` is put in front of the PATH: `~/.local/bin` and `~/.cargo/bin`).
pub struct Llm4cc {
    pub program: PathBuf,
    pub search: Vec<PathBuf>,
}

impl Board for Llm4cc {
    fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String> {
        let mut path: Vec<PathBuf> = self.search.clone();
        if let Some(rest) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&rest));
        }
        let mut command = Command::new(&self.program);
        command
            .args([
                "board", "post", board, "--to", to, "--author", author, "--body", body,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(joined) = std::env::join_paths(path) {
            command.env("PATH", joined);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("llm4cc cannot be run: {e}"))?;
        let deadline = Instant::now() + POST_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    return Err(match status.code() {
                        Some(code) => format!("llm4cc exited {code}"),
                        None => "llm4cc was killed by a signal".to_owned(),
                    })
                }
                Ok(None) => {}
                Err(e) => return Err(format!("llm4cc cannot be waited for: {e}")),
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "llm4cc did not end within {} s",
                    POST_TIMEOUT.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// One decision of a row's wake as it is written down: a line of the ensure log, with the row,
/// the health, the episode key and the action. Nothing of a transcript or a pane.
struct Log<'a, 'e> {
    env: &'a Env<'e>,
    session: &'a str,
    health: &'a str,
}

impl Log<'_, '_> {
    fn line(&self, episode: Option<&str>, action: &str) {
        let line = json!({
            "ts": rfc3339_utc(self.env.clock.now()),
            "kind": "wake",
            "session": self.session,
            "health": self.health,
            "episode": episode,
            "action": printable(action),
        });
        if let Err(e) = append_log(&self.env.paths.log(), &line.to_string()) {
            (self.env.say)(&format!(
                "fleet ensure: a line could not be appended to {} ({e}).",
                self.env.paths.log().display()
            ));
        }
    }
}

/// Tell the board of `row` — when the row names one — that `text` is so, unless it was told less
/// than `NOTIFY_REPEAT_MIN` minutes ago (`notified_at`). A post that fails is logged and
/// `notified_at` is left as it was, so the next round tries again.
fn notify(
    env: &Env,
    log: &Log,
    row: &SessionRow,
    episode: Option<&str>,
    text: &str,
    notified_at: &mut Option<u64>,
) {
    let Some(target) = row.notify.as_deref() else {
        return;
    };
    let now = env.clock.now();
    if notified_at.is_some_and(|at| now.saturating_sub(at) < NOTIFY_REPEAT_MIN * 60) {
        return;
    }
    let Ok((board, to)) = parse_notify(target) else {
        log.line(
            episode,
            "notify-failed: the row's notify is not aib:<board>:<to>",
        );
        return;
    };
    let host = env.self_host.as_deref().unwrap_or("?");
    let author = format!("claudecat@{}", printable(host));
    let body = format!("{}/{}: {text}", printable(host), row.session);
    match env.board.post(&board, &to, &author, &body) {
        Ok(()) => {
            *notified_at = Some(now);
            log.line(episode, "notified");
        }
        Err(e) => log.line(episode, &format!("notify-failed: {e}")),
    }
}

/// The pane of `session` the claude `pid` runs below: exactly one, or `None`.
fn pane_of<'p>(procs: &ProcSnapshot, panes: &[&'p Pane], pid: u32) -> Option<&'p Pane> {
    match panes
        .iter()
        .copied()
        .filter(|p| procs.is_below(pid, p.pane_pid))
        .collect::<Vec<_>>()
        .as_slice()
    {
        [one] => Some(one),
        _ => None,
    }
}

/// What stands in the way of typing into `pid`'s pane, from one reading of the machine: `Ok` the
/// pane and the claude's own name for tmux's guard, `Err` the reason to skip, as it is logged.
/// Claude is idle at its prompt (its pid file's status), the session is not held, no client typed
/// in it within `attended_window`, the pane is not in a mode and not dead, and the claude is the
/// foreground process of the pane's terminal, so the keys land in its prompt and in nothing else.
fn can_type<'p>(
    env: &Env,
    panes: &[&'p Pane],
    procs: &ProcSnapshot,
    pid: u32,
    files: &ClaudeFiles,
) -> Result<(&'p Pane, String), String> {
    if files.status.as_deref() != Some(IDLE) {
        return Err("skip:not-idle".to_owned());
    }
    if panes.iter().any(|p| p.held) {
        return Err("skip:held".to_owned());
    }
    let clients = env
        .tmux
        .clients()
        .map_err(|_| "skip:clients-unreadable".to_owned())?;
    let now = env.clock.now();
    let session = panes
        .first()
        .map(|p| p.session.as_str())
        .unwrap_or_default();
    if clients.iter().any(|c| {
        c.session == session && now.saturating_sub(c.activity) < env.timing.attended_window
    }) {
        return Err("skip:attended".to_owned());
    }
    let Some(pane) = pane_of(procs, panes, pid) else {
        return Err("skip:no-single-pane".to_owned());
    };
    if pane.in_mode || pane.dead {
        return Err("skip:pane-busy".to_owned());
    }
    let comm = procs.comm(pid).unwrap_or_default();
    if !crate::fleet::is_claude_comm(comm) || !procs.is_foreground(pid) {
        return Err("skip:claude-not-in-foreground".to_owned());
    }
    Ok((pane, comm.to_owned()))
}

/// The wake of one row whose claude runs in its session (`Judged::ClaudeHere`), once, as ensure
/// goes over its rows: the state of the row's episode and dialog updated, what was decided
/// written to the log, the board told where the row says so, and `outcome.wake` set. Never on a
/// dry run, which types nothing and writes nothing.
pub fn wake_row(env: &Env, state: &mut StateFile, row: &SessionRow, outcome: &mut RowOutcome) {
    let panes = match env.tmux.panes() {
        Ok(panes) => panes,
        Err(_) => return,
    };
    let session_panes: Vec<&Pane> = panes.iter().filter(|p| p.session == row.session).collect();
    let procs = env.procs.snapshot();
    let pane_pids: Vec<u32> = session_panes.iter().map(|p| p.pane_pid).collect();
    // the session's own claude: the outermost; where several run, whose health is the session's
    // cannot be told, and nothing is done
    let pid = match outermost(&procs, &claudes_below(&procs, &pane_pids)).as_slice() {
        [one] => *one,
        _ => return,
    };
    let now = env.clock.now();
    let files = claude_files(env.procs, &procs, &env.home, pid, now, env.wake.stuck_secs);
    let key = StateFile::key(&row.session, row.window.as_deref(), &row.updated_at);
    let health = files.health.clone();
    let name = health.as_deref().unwrap_or("-");
    let log = Log {
        env,
        session: &row.session,
        health: name,
    };
    let claude = ClaudeId {
        pid,
        start: procs.procs.get(&pid).and_then(|p| p.start),
    };
    // an episode and a dialog belong to one claude process: another one in the session (it was
    // restarted) starts afresh
    if let Some(entry) = state.rows.get_mut(&key) {
        let wake = &mut entry.wake;
        let other = wake
            .episode
            .as_ref()
            .is_some_and(|e| e.claude != Some(claude))
            || wake
                .dialog
                .as_ref()
                .is_some_and(|d| d.claude != Some(claude));
        if other {
            let dropped = wake.episode.take();
            wake.dialog = None;
            log.line(dropped.as_ref().map(|e| e.key.as_str()), "claude-restarted");
        }
    }
    let mut said: Option<String> = None;
    match health.as_deref() {
        Some(h @ (COMPACT_STUCK | API_ERROR)) => {
            let action = stuck(
                env,
                state,
                &key,
                row,
                h,
                &files,
                &session_panes,
                &claude,
                &log,
            );
            said = Some(action);
        }
        Some(DIALOG) => {
            let wake = &mut state.rows.entry(key.clone()).or_default().wake;
            let dialog = wake.dialog.get_or_insert(Dialog {
                since: now,
                claude: Some(claude),
                stuck: false,
                notified_at: None,
            });
            let minutes = now.saturating_sub(dialog.since) / 60;
            let action = if now.saturating_sub(dialog.since) >= env.wake.dialog_secs {
                dialog.stuck = true;
                let text = format!("dialog for {minutes} min");
                let mut at = dialog.notified_at;
                log.line(None, DIALOG_STUCK);
                notify(env, &log, row, None, &text, &mut at);
                if let Some(d) = state
                    .rows
                    .entry(key.clone())
                    .or_default()
                    .wake
                    .dialog
                    .as_mut()
                {
                    d.notified_at = at;
                }
                DIALOG_STUCK.to_owned()
            } else {
                let action = format!("dialog-waiting:{minutes}-min");
                log.line(None, &action);
                action
            };
            said = Some(action);
        }
        Some(IDLE) => {
            let wake = &mut state.rows.entry(key.clone()).or_default().wake;
            // an episode is over once the claude is idle with no stop left in its transcript
            if let Some(over) = wake.episode.take() {
                log.line(Some(&over.key), "recovered");
            }
            wake.dialog = None;
        }
        // a claude at work: any dialog is gone; the episode stays, for it may stop again at the
        // same line
        Some(BUSY) => {
            state.rows.entry(key.clone()).or_default().wake.dialog = None;
        }
        // cannot be told: nothing is changed
        _ => {}
    }
    outcome.wake = state.rows.get(&key).and_then(|e| e.wake.label());
    if let Some(action) = said {
        outcome
            .detail
            .push_str(&printable(&format!("; wake {name}: {action}")));
    }
}

/// An idle claude that stopped (`health` is `compact-stuck` or `api-error`): the episode it is
/// in, and the wake of it, or why not. The action as it is logged.
#[allow(clippy::too_many_arguments)]
fn stuck(
    env: &Env,
    state: &mut StateFile,
    key: &str,
    row: &SessionRow,
    health: &str,
    files: &ClaudeFiles,
    session_panes: &[&Pane],
    claude: &ClaudeId,
    log: &Log,
) -> String {
    let pid = claude.pid;
    let now = env.clock.now();
    let Some(episode_key) = files.episode.clone() else {
        log.line(None, "skip:no-episode-key");
        return "skip:no-episode-key".to_owned();
    };
    let config = env.wake;
    let wake = &mut state.rows.entry(key.to_owned()).or_default().wake;
    wake.dialog = None;
    // A compaction is a new episode when a new one comes (the claude went on and stopped again).
    // A failed call is not: a wake makes the claude call again, and while the API is down each
    // try writes a new failed line under a new uuid -- the episode is the same outage, counted
    // on, until the claude is idle with nothing wrong (`recovered`).
    let same = |e: &Episode| e.health == health && (health == API_ERROR || e.key == episode_key);
    if wake.episode.as_ref().is_none_or(|e| !same(e)) {
        wake.episode = Some(Episode {
            key: episode_key.clone(),
            health: health.to_owned(),
            wakes: 0,
            last_wake_at: None,
            gave_up: false,
            notified_at: None,
            claude: Some(*claude),
            last: None,
        });
    }
    let episode = wake.episode.as_mut().expect("set above");
    let since_last = episode.last_wake_at.map(|t| now.saturating_sub(t));
    let waited = since_last.is_none_or(|s| s >= config.retry_secs);
    // the max is used: still stopped after the interval is the end of trying
    if episode.gave_up || (episode.wakes >= config.max_wakes && waited) {
        episode.gave_up = true;
        let tries = episode.wakes;
        let mut at = episode.notified_at;
        log.line(Some(&episode_key), CANNOT_WAKE);
        notify(
            env,
            log,
            row,
            Some(&episode_key),
            &format!("{health} not woken after {tries} tries"),
            &mut at,
        );
        if let Some(e) = state
            .rows
            .entry(key.to_owned())
            .or_default()
            .wake
            .episode
            .as_mut()
        {
            e.notified_at = at;
        }
        return CANNOT_WAKE.to_owned();
    }
    if episode.wakes >= config.max_wakes || !waited {
        let action = format!(
            "skip:retry-in-{}-min",
            config
                .retry_secs
                .saturating_sub(since_last.unwrap_or(0))
                .div_ceil(60)
        );
        log.line(Some(&episode_key), &action);
        return action;
    }
    let counted = |state: &StateFile| {
        state
            .rows
            .get(key)
            .and_then(|e| e.wake.episode.as_ref())
            .map_or(0, |e| e.wakes)
    };
    let before = counted(state);
    let done = type_nudge(
        env,
        state,
        key,
        row,
        files,
        session_panes,
        pid,
        &episode_key,
    );
    // how a wake that was counted ended; one that was not leaves what the last one said
    if counted(state) != before {
        if let Some(e) = state
            .rows
            .get_mut(key)
            .and_then(|e| e.wake.episode.as_mut())
        {
            e.last = done.as_ref().ok().map(|d| (*d).to_owned());
        }
    }
    let action = match done {
        Ok(done) => done.to_owned(),
        Err(why) => why,
    };
    log.line(Some(&episode_key), &action);
    action
}

/// Type the nudge into the pane of the claude `pid` and submit it: the count and the moment
/// written down first (a run that stops between the keys and its end does not lose them), the
/// machine read once more after that, and tmux's own guard at the instant of the keys. `Err`:
/// the reason nothing was typed (a skip, and no count) or that it is not known whether the keys
/// went (counted). `Ok`: `woken`, or `not-submitted` (counted).
#[allow(clippy::too_many_arguments)]
fn type_nudge(
    env: &Env,
    state: &mut StateFile,
    key: &str,
    row: &SessionRow,
    files: &ClaudeFiles,
    session_panes: &[&Pane],
    pid: u32,
    episode_key: &str,
) -> Result<&'static str, String> {
    let now = env.clock.now();
    let procs = env.procs.snapshot();
    can_type(env, session_panes, &procs, pid, files)?;
    // counted before the keys; a file that cannot be written means no keys
    let before = {
        let episode = state
            .rows
            .get_mut(key)
            .and_then(|e| e.wake.episode.as_mut())
            .expect("the episode is there");
        let before = (episode.wakes, episode.last_wake_at);
        episode.wakes = episode.wakes.saturating_add(1);
        episode.last_wake_at = Some(now);
        before
    };
    let revert = |state: &mut StateFile| {
        if let Some(episode) = state
            .rows
            .get_mut(key)
            .and_then(|e| e.wake.episode.as_mut())
        {
            (episode.wakes, episode.last_wake_at) = before;
        }
    };
    if state.save(&env.paths.state()).is_err() {
        revert(state);
        return Err("skip:state-unwritable".to_owned());
    }
    // the last reading before the keys, after the file was synced (which is slow): the same
    // claude, in the same state, at the same stop, in a pane that is its own
    let procs = env.procs.snapshot();
    let session = &row.session;
    let fresh_panes = env.tmux.panes().unwrap_or_default();
    let fresh: Vec<&Pane> = fresh_panes
        .iter()
        .filter(|p| &p.session == session)
        .collect();
    let again = claude_files(
        env.procs,
        &procs,
        &env.home,
        pid,
        env.clock.now(),
        env.wake.stuck_secs,
    );
    let same = outermost(
        &procs,
        &claudes_below(
            &procs,
            &fresh.iter().map(|p| p.pane_pid).collect::<Vec<_>>(),
        ),
    ) == [pid]
        && again.health == files.health
        && again.episode.as_deref() == Some(episode_key);
    let target = if same {
        can_type(env, &fresh, &procs, pid, &again)
    } else {
        Err("skip:changed-before-keys".to_owned())
    };
    let (pane, comm) = match target {
        Ok(found) => found,
        Err(why) => {
            revert(state);
            return Err(why);
        }
    };
    let guard = Guard {
        pane_pid: pane.pane_pid,
        idle_since: env.clock.now().saturating_sub(env.timing.attended_window),
        comm,
    };
    let nudge = row.nudge.as_deref().unwrap_or(DEFAULT_NUDGE);
    match submit_nudge(env, &pane.pane_id, pid, nudge, &guard) {
        Ok(done) => Ok(done),
        Err(stop) => {
            if stop.revert {
                revert(state);
            }
            Err(stop.action)
        }
    }
}

/// Why `submit_nudge` stopped: the action to log, and whether the wake is not counted (no key
/// had gone, and nothing is not known about that).
struct Stop {
    action: String,
    revert: bool,
}

/// What the input box of Claude Code and the screen around it show, read from a capture with its
/// escape sequences (`Tmux::capture`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Screen {
    /// The box's input, one trimmed line each with the empty ones left out; `None` where no box
    /// can be found (no two rules, `─` at the start of a line and no `❯` in it, with a `❯` line between them) -- not an empty one.
    pub(crate) input: Option<Vec<String>>,
    /// `esc to interrupt` is in the footer just below the box: Claude is working on something.
    pub(crate) working: bool,
}

/// What an input box holds, against the nudge of the row.
#[derive(Debug, PartialEq, Eq)]
enum Held {
    Empty,
    /// This many copies of the nudge and nothing else.
    Nudges(usize),
    /// Anything else: a person's text.
    Draft,
}

impl Screen {
    fn held(&self, nudge: &str) -> Option<Held> {
        let input = self.input.as_ref()?;
        if input.is_empty() {
            return Some(Held::Empty);
        }
        // a nudge longer than the box is wide is wrapped on screen, so lines are compared with
        // their whitespace left out
        let flat = |s: &str| s.split_whitespace().collect::<String>();
        let (had, one) = (flat(&input.join(" ")), flat(nudge));
        Some(match had.len().checked_div(one.len()) {
            Some(n) if n > 0 && had == one.repeat(n) => Held::Nudges(n),
            _ => Held::Draft,
        })
    }
}

/// The text of `line` that is plain input, and the whole of it: what an escape sequence says is
/// not input is the grey placeholder (dim, or a colour of its own) and the cursor (inverse video).
/// Claude Code draws what is typed in the default colour, so a character is input only while no
/// SGR of those is on. Each pair is a character and whether it is input. Escape sequences are
/// skipped as ECMA-48 has them: a CSI up to its final byte (0x40-0x7E), an OSC up to BEL or
/// `ESC \`, any other escape with its intermediate bytes (0x20-0x2F) and one final one; the
/// arguments of an extended colour (`38;5;n`, `38;2;r;g;b`, and the `48` ones) are no SGR codes.
fn styled(line: &str) -> Vec<(char, bool)> {
    let (mut dim, mut colour, mut inverse) = (false, false, false);
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push((c, !dim && !colour && !inverse));
            continue;
        }
        match chars.peek() {
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        // `ESC \` ends it; an escape of anything else is left to be read
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
                continue;
            }
            Some('[') => {}
            _ => {
                while chars
                    .next_if(|c| ('\u{20}'..='\u{2f}').contains(c))
                    .is_some()
                {}
                chars.next();
                continue;
            }
        }
        chars.next();
        let mut params = String::new();
        let mut last = None;
        for c in chars.by_ref() {
            if ('\u{40}'..='\u{7e}').contains(&c) {
                last = Some(c);
                break;
            }
            params.push(c);
        }
        if last != Some('m') {
            continue;
        }
        let mut codes = params.split(';');
        while let Some(code) = codes.next() {
            let n = code.split(':').next().unwrap_or("");
            match n.parse::<u32>().unwrap_or(0) {
                0 => (dim, colour, inverse) = (false, false, false),
                2 => dim = true,
                22 => dim = false,
                7 => inverse = true,
                27 => inverse = false,
                39 => colour = false,
                30..=37 | 90..=97 => colour = true,
                extended @ (38 | 48) => {
                    colour |= extended == 38;
                    // `38;5;n` and `38;2;r;g;b` carry their numbers in the next parameters
                    // (the colon form carries them in this one)
                    if !code.contains(':') {
                        let skip = match codes.next() {
                            Some("5") => 1,
                            Some("2") => 3,
                            _ => 0,
                        };
                        for _ in 0..skip {
                            codes.next();
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// How many `─` a line starts with to be a rule of the input box.
const RULE_MIN: usize = 6;
/// The lines just below the box's bottom rule: a dialog's footer is there, and so is the
/// footer line a working Claude Code says `esc to interrupt` in.
const FOOTER_LINES: usize = 3;
/// The prompt of the input box at the start of its first line: `❯` and a no-break space. The
/// selection lists of Claude Code's dialogs are indented and have `❯` and a plain space.
const PROMPT: [char; 2] = ['\u{276f}', '\u{a0}'];

/// Whether `line` is a line of a menu, which an input box has none of: a numbered choice, or
/// the footer that says how to answer a dialog.
fn menu_line(line: &str) -> bool {
    let t = line.trim();
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    (digits > 0 && t[digits..].starts_with('.'))
        || t.contains("Enter to confirm")
        || t.contains("Esc to cancel")
}

/// The screen as `Screen`: the input box is between the last two rules of `─` of the capture,
/// its first line at column 0 (after the escape sequences) `❯` and a no-break space and the
/// others as they are. A screen with a menu in the box or just below it is a dialog, not a box:
/// unreadable, whatever its active item's colour makes of it.
pub(crate) fn parse_screen(capture: &str) -> Screen {
    let lines: Vec<Vec<(char, bool)>> = capture.lines().map(styled).collect();
    let text = |l: &[(char, bool)]| l.iter().map(|(c, _)| *c).collect::<String>();
    let plain: Vec<String> = lines.iter().map(|l| text(l)).collect();
    // a rule may carry a label (the session's name) in it, so it is a run of `─` at its start
    let is_rule = |l: &String| {
        let t = l.trim();
        !t.contains('\u{276f}') && t.chars().take_while(|&c| c == '\u{2500}').count() >= RULE_MIN
    };
    let rules: Vec<usize> = (0..plain.len()).filter(|&i| is_rule(&plain[i])).collect();
    let none = Screen {
        input: None,
        working: false,
    };
    let [.., top, bottom] = rules.as_slice() else {
        return none;
    };
    let (top, bottom) = (*top, *bottom);
    let inside = &lines[top + 1..bottom];
    // `bottom` is a rule after `top`, so the box may have no line at all
    let prompt_at_column_0 = inside
        .first()
        .is_some_and(|l| l.iter().map(|(c, _)| *c).take(2).eq(PROMPT));
    let below = bottom + 1..plain.len().min(bottom + 1 + FOOTER_LINES);
    // the first line is looked at as it is and without its prompt: `❯ 1. Yes` is a choice
    let unprompted: String = plain[top + 1].chars().skip(PROMPT.len()).collect();
    let menu =
        menu_line(&unprompted) || (top + 1..bottom).chain(below).any(|i| menu_line(&plain[i]));
    if !prompt_at_column_0 || menu {
        return none;
    }
    let mut input = Vec::new();
    for (i, l) in (top + 1..bottom).zip(inside) {
        let from = if i == top + 1 { PROMPT.len() } else { 0 };
        let typed: String = l[from..]
            .iter()
            .filter(|(_, p)| *p)
            .map(|(c, _)| *c)
            .collect();
        if !typed.trim().is_empty() {
            input.push(typed.trim().to_owned());
        }
    }
    // `esc to interrupt` is in the footer just below the box's bottom rule; above the top rule
    // the same words are transcript text
    let working = plain[bottom + 1..plain.len().min(bottom + 1 + FOOTER_LINES)]
        .iter()
        .any(|l| l.contains(WORKING));
    Screen {
        input: Some(input),
        working,
    }
}

/// The nudge into the input box of the claude's pane, and submitted (the ticket's steps):
/// 1. the box is read, with the claude's status: unreadable, a person's draft, or a claude no
///    longer idle is a skip, with no key pressed; one copy of the nudge is what an earlier wake
///    typed and did not submit (Enter only); several copies are cleared with `C-u`, which takes
///    the text of the line the cursor is on, and on an empty line joins it to the one above: `n`
///    lines take `2n - 1` presses, so at most `2n + 1` are pressed, `SETTLE_KEY` waited and the
///    box read after each, and the clearing stopped once it is empty; an empty box is typed into;
/// 2. the nudge is typed alone, `SETTLE` is waited and the box must hold it;
/// 3. Enter is pressed as a press of its own, and the screen is read every `POLL`, up to
///    `CONFIRM_POLLS` times, for the box empty or `esc to interrupt`; if not, Enter again, up to
///    `ENTER_RETRIES` times more, and never a retyping.
///
/// Every press is its own tmux run under tmux's own guard, and the reading before it -- the
/// first one for the first press, the one after the press before for the rest -- is of the
/// claude's pid file as well as of the box: the claude is still idle (a dialog is `waiting`) and
/// the box is as the step expects -- copies of the nudge before a `C-u`, empty before the
/// typing, exactly one copy before an Enter. A draft at any point stops the wake and is never
/// touched; anything else that changed is `skip:changed-mid-wake`, counted when a key had gone.
/// `Ok`: `woken`, or `not-submitted`.
fn submit_nudge(
    env: &Env,
    pane_id: &str,
    pid: u32,
    nudge: &str,
    guard: &Guard,
) -> Result<&'static str, Stop> {
    let mut went = false;
    let press = |keys: Keys, went: &mut bool| match env.tmux.send_keys(pane_id, keys, guard) {
        Ok(Sent::Typed) => {
            *went = true;
            Ok(())
        }
        Ok(Sent::Refused) => Err(Stop {
            action: "skip:guard".to_owned(),
            revert: !*went,
        }),
        // whether the keys went is not known: it stays counted
        Err(e) => Err(Stop {
            action: format!("skip:send-failed ({e})"),
            revert: false,
        }),
    };
    // the box, and the claude's status in its pid file read at the same moment
    let read = || {
        let screen = env
            .tmux
            .capture(pane_id)
            .map(|c| parse_screen(&c))
            .map_err(|e| Stop {
                action: format!("skip:send-failed ({e})"),
                revert: false,
            })?;
        let procs = env.procs.snapshot();
        let files = claude_files(
            env.procs,
            &procs,
            &env.home,
            pid,
            env.clock.now(),
            env.wake.stuck_secs,
        );
        Ok((screen, files.status))
    };
    let stop = |action: &str, went: bool| Stop {
        action: action.to_owned(),
        revert: !went,
    };
    // nothing has gone yet: a capture that fails here is not a wake that was tried
    let first = match env.tmux.capture(pane_id) {
        Ok(c) => parse_screen(&c),
        Err(_) => return Err(stop("skip:input-unreadable", went)),
    };
    // the claude's status at the same moment, the same reader `can_type` uses: this reading is
    // the one before the first press, as every later reading is the one before the press after it
    let first_status = {
        let procs = env.procs.snapshot();
        claude_files(
            env.procs,
            &procs,
            &env.home,
            pid,
            env.clock.now(),
            env.wake.stuck_secs,
        )
        .status
    };
    match first.held(nudge) {
        None => return Err(stop("skip:input-unreadable", went)),
        Some(Held::Draft) => return Err(stop("skip:input-has-draft", went)),
        // a dialog came up between the reading before the keys and this one: no key has gone
        _ if first_status.as_deref() != Some(IDLE) => return Err(stop(CHANGED_MID_WAKE, went)),
        Some(Held::Nudges(1)) => {}
        held => {
            if let Some(Held::Nudges(_)) = held {
                let lines = first.input.as_ref().map_or(0, Vec::len);
                let mut cleared = false;
                for _ in 0..2 * lines + 1 {
                    press(Keys::ClearLine, &mut went)?;
                    env.clock.sleep(SETTLE_KEY);
                    let (screen, status) = read()?;
                    match screen.held(nudge) {
                        None => return Err(stop("skip:input-unreadable", went)),
                        Some(Held::Draft) => return Err(stop("skip:input-has-draft", went)),
                        Some(Held::Empty) if status.as_deref() == Some(IDLE) => {
                            cleared = true;
                            break;
                        }
                        Some(Held::Nudges(_)) if status.as_deref() == Some(IDLE) => {}
                        Some(_) => return Err(stop(CHANGED_MID_WAKE, went)),
                    }
                }
                if !cleared {
                    return Err(stop("skip:input-not-cleared", went));
                }
            }
            press(Keys::Literal(nudge), &mut went)?;
            env.clock.sleep(SETTLE);
            let (screen, status) = read()?;
            match screen.held(nudge) {
                Some(Held::Draft) => return Err(stop("skip:input-has-draft", went)),
                _ if status.as_deref() != Some(IDLE) => return Err(stop(CHANGED_MID_WAKE, went)),
                Some(Held::Nudges(1)) => {}
                _ => return Err(stop("skip:typed-not-seen", went)),
            }
        }
    }
    for retry in 0..=ENTER_RETRIES {
        press(Keys::Enter, &mut went)?;
        let mut last = None;
        for _ in 0..CONFIRM_POLLS {
            env.clock.sleep(POLL);
            let (screen, status) = read()?;
            if screen.held(nudge) == Some(Held::Draft) {
                return Err(stop("skip:input-has-draft", went));
            }
            // a dialog (`waiting`) is not a nudge taken, whatever the box looks like
            if !matches!(status.as_deref(), Some(IDLE | BUSY)) {
                return Err(stop(CHANGED_MID_WAKE, went));
            }
            if screen.working || screen.input.as_ref().is_some_and(Vec::is_empty) {
                return Ok(WOKEN);
            }
            last = Some((screen, status));
        }
        if retry == ENTER_RETRIES {
            break;
        }
        // the next Enter only into the box and the claude the last Enter went into
        let again = last.expect("CONFIRM_POLLS is not 0");
        if again.1.as_deref() != Some(IDLE) || again.0.held(nudge) != Some(Held::Nudges(1)) {
            return Err(stop(CHANGED_MID_WAKE, went));
        }
    }
    Ok(NOT_SUBMITTED)
}

/// The program `Llm4cc` runs where no test says otherwise.
pub const LLM4CC: &str = "llm4cc";

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;

    fn boxed(inside: &str) -> String {
        let rule = "\u{2500}".repeat(40);
        format!(
            "\u{273b} Worked for 4s \u{b7} done 3:54 PM\n\n{rule}\n{inside}\n{rule}\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n"
        )
    }

    /// A box with the footer of a working Claude just below its bottom rule.
    fn boxed_working(inside: &str) -> String {
        let rule = "\u{2500}".repeat(40);
        format!(
            "{rule}\n{inside}\n{rule}\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} esc to interrupt \u{b7} \u{2026}\n"
        )
    }

    fn input_of(screen: &str) -> Option<Vec<String>> {
        parse_screen(screen).input
    }

    #[test]
    fn the_input_box_is_read_between_the_last_two_rules() {
        // the ticket's example: a line and a continuation line, indent and prompt not input
        assert_eq!(
            input_of(&boxed("\u{276f}\u{a0}some text\n  second line")),
            Some(vec!["some text".to_owned(), "second line".to_owned()])
        );
        // no `❯` line, one rule, no rule at all: no box, which is not an empty box
        assert_eq!(input_of(&boxed("  1. Yes")), None);
        assert_eq!(
            input_of("\u{2500}\u{2500}\u{2500}\n\u{276f}\u{a0}x\n"),
            None
        );
        assert_eq!(input_of(""), None);
        // an earlier box higher up the screen is not the one
        let two = format!(
            "{}{}",
            boxed("\u{276f}\u{a0}old"),
            boxed("\u{276f}\u{a0}new")
        );
        assert_eq!(input_of(&two), Some(vec!["new".to_owned()]));
        assert!(!parse_screen(&two).working);
        // `esc to interrupt` is read where the box is, and only in the footer below it
        assert!(parse_screen(&boxed_working("\u{276f}\u{a0}")).working);
    }

    #[test]
    fn the_grey_placeholder_and_the_cursor_are_not_input_but_default_coloured_text_is() {
        let empty = [
            "\u{276f}\u{a0}".to_owned(),
            // dim, its first character under the cursor
            "\u{276f}\u{a0}\u{1b}[7mT\u{1b}[0m\u{1b}[2mry \"fix lint errors\"\u{1b}[0m".to_owned(),
            "\u{276f}\u{a0}\u{1b}[2mTry something\u{1b}[22m".to_owned(),
            // a colour of its own: 256-colour, true colour, the 16 and the bright ones
            "\u{276f}\u{a0}\u{1b}[38;5;244mTry something\u{1b}[39m".to_owned(),
            "\u{276f}\u{a0}\u{1b}[38;2;136;136;136mTry something\u{1b}[0m".to_owned(),
            "\u{276f}\u{a0}\u{1b}[90mTry something\u{1b}[0m".to_owned(),
            "\u{1b}[35m\u{276f}\u{1b}[0m\u{a0}\u{1b}[2mTry something\u{1b}[0m".to_owned(),
        ];
        for inside in &empty {
            assert_eq!(input_of(&boxed(inside)), Some(vec![]), "{inside:?}");
        }
        // typed text, the cursor after it, the prompt coloured
        assert_eq!(
            input_of(&boxed(
                "\u{1b}[35m\u{276f}\u{1b}[0m\u{a0}hello \u{1b}[7m \u{1b}[0m"
            )),
            Some(vec!["hello".to_owned()])
        );
        // the 38;5 parameters are not read as colours on their own: 7 after them is inverse
        assert_eq!(
            input_of(&boxed("\u{276f}\u{a0}\u{1b}[38;5;7mx\u{1b}[0my")),
            Some(vec!["y".to_owned()])
        );
    }

    #[test]
    fn a_dialog_is_not_a_box_even_when_its_active_item_is_coloured() {
        let rule = "\u{2500}".repeat(40);
        let screens = [
            // a selection list between the rules, the active item coloured: its `❯` is not at
            // column 0 followed by a no-break space, and it is a numbered choice
            format!("{rule}\n\u{1b}[36m\u{276f} 1. Yes\u{1b}[0m\n  2. No\n{rule}\n"),
            format!(
                "{rule}\n \u{276f} No, exit\n{rule}\n  Enter to confirm \u{b7} Esc to cancel\n"
            ),
            // the prompt alone is not enough: a numbered choice inside the rules, a footer below
            format!("{rule}\n\u{276f}\u{a0}1. Yes\n  2. No\n{rule}\n"),
            format!("{rule}\n\u{276f}\u{a0}\n  2. No\n{rule}\n"),
            format!("{rule}\n\u{276f}\u{a0}\n{rule}\n  Enter to confirm\n"),
            format!("{rule}\n\u{276f}\u{a0}\n{rule}\n\n\n  Esc to cancel\n"),
        ];
        for screen in &screens {
            assert_eq!(input_of(screen), None, "{screen:?}");
        }
        // the same prompt with a plain space is no box; with a no-break space it is one, and so
        // is one with a footer more than three lines below
        assert_eq!(input_of(&format!("{rule}\n\u{276f} \n{rule}\n")), None);
        assert_eq!(
            input_of(&format!(
                "{rule}\n\u{276f}\u{a0}\n{rule}\n\n\n\nEnter to confirm\n"
            )),
            Some(vec![])
        );
        // an indented `❯` is not at column 0, whatever escapes come before it
        assert_eq!(
            input_of(&format!("{rule}\n\u{1b}[39m  \u{276f}\u{a0}x\n{rule}\n")),
            None
        );
    }

    #[test]
    fn escape_sequences_are_skipped_whole_and_a_cursor_is_not_input() {
        let read = |line: &str| input_of(&boxed(line));
        // the 48 series carry numbers that are no SGR codes: 7 in them is not the cursor
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[48;5;7mx\u{1b}[0my"),
            Some(vec!["xy".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[48;2;7;7;7mx\u{1b}[0my"),
            Some(vec!["xy".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[38;2;7;2;2mx\u{1b}[39my"),
            Some(vec!["y".to_owned()])
        );
        // a 48 one does not make the text after it grey
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[48;5;244;2mx"),
            Some(vec![]),
            "the 2 after it is dim"
        );
        // an OSC, up to BEL or to `ESC \`, is not text; another escape is its final byte long
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}]0;a title\u{7}abc"),
            Some(vec!["abc".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}]8;;http://x\u{1b}\\abc\u{1b}]8;;\u{1b}\\"),
            Some(vec!["abc".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}(Babc\u{1b}[2Kd"),
            Some(vec!["abcd".to_owned()])
        );
        // the cursor after typed text is not input (and its space is no text), a cursor over a
        // character of the text is that character left out
        assert_eq!(
            read("\u{276f}\u{a0}abc\u{1b}[7m \u{1b}[0m"),
            Some(vec!["abc".to_owned()])
        );
        assert_eq!(read("\u{276f}\u{a0}\u{1b}[7m \u{1b}[0m"), Some(vec![]));
        assert_eq!(
            read("\u{276f}\u{a0}abc\u{1b}[7md\u{1b}[27m"),
            Some(vec!["abc".to_owned()])
        );
    }

    #[test]
    fn esc_to_interrupt_counts_in_the_footer_below_the_box_only() {
        let rule = "\u{2500}".repeat(40);
        let box_ = format!("{rule}\n\u{276f}\u{a0}\n{rule}\n");
        // up to three lines below the bottom rule
        for gap in 0..3 {
            let screen = format!("{box_}{}esc to interrupt\n", "\n".repeat(gap));
            assert!(parse_screen(&screen).working, "gap {gap}");
        }
        // four lines below the bottom rule: not
        let far = format!("{box_}{}esc to interrupt\n", "\n".repeat(3));
        assert!(!parse_screen(&far).working);
        // above the top rule is transcript text, at any distance
        for gap in 0..5 {
            let screen = format!("esc to interrupt\n{}{box_}", "\n".repeat(gap));
            assert!(!parse_screen(&screen).working, "gap {gap}");
        }
        let said = format!("said: esc to interrupt\n{}{box_}", "\n".repeat(4));
        assert!(!parse_screen(&said).working);
        // where no box can be found there is nothing to say it of
        assert!(!parse_screen("\u{273b} Working (esc to interrupt)\n").working);
    }

    /// A capture as Claude Code draws it (`capture-pane -p -e`): the top rule is labelled with
    /// the session's name in grey, its colour reset at the start of the next line, the prompt is
    /// `❯` and a no-break space; below the bottom rule the footer, which says `esc to interrupt`
    /// while Claude works.
    fn real_shape(prompt_line: &str, working: bool) -> String {
        let bar = "\u{2500}".repeat(30);
        let footer = if working {
            "  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} esc to interrupt \u{b7} \u{2026}"
        } else {
            "  \u{23f5}\u{23f5} auto mode on"
        };
        format!(
            "\u{273b} Worked for 4s\n\u{1b}[38;5;244m{bar} catgpu \u{2500}\u{2500}\n\u{1b}[39m{prompt_line}\n{bar}\n{footer}\n"
        )
    }

    #[test]
    fn a_labelled_top_rule_and_a_no_break_space_after_the_prompt_are_read() {
        let nudge = "continue the work in progress, please";
        // a dim suggestion is empty
        let dim = real_shape(
            "\u{276f}\u{a0}\u{1b}[2mTry \"fix lint errors\"\u{1b}[22m",
            false,
        );
        assert_eq!(input_of(&dim), Some(vec![]));
        // default-colour text is a draft
        let draft = real_shape("\u{276f}\u{a0}my own words", false);
        assert_eq!(input_of(&draft), Some(vec!["my own words".to_owned()]));
        assert_eq!(parse_screen(&draft).held(nudge), Some(Held::Draft));
        // the nudge, one copy
        let one = real_shape(&format!("\u{276f}\u{a0}{nudge}"), false);
        assert_eq!(parse_screen(&one).held(nudge), Some(Held::Nudges(1)));
        // working: the footer below the box says so
        let busy = real_shape("\u{276f}\u{a0}", true);
        assert!(parse_screen(&busy).working);
        assert_eq!(input_of(&busy), Some(vec![]));
        assert!(!parse_screen(&dim).working);
        // a `❯` line with a run of `─` at its start is not a rule; a short run is not either
        let fake = format!(
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} \u{276f}\u{a0}x\n\u{276f}\u{a0}y\n{}\n",
            "\u{2500}".repeat(9)
        );
        assert_eq!(input_of(&fake), None);
        let short = format!(
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} x\n\u{276f}\u{a0}y\n{}\n",
            "\u{2500}".repeat(9)
        );
        assert_eq!(input_of(&short), None);
    }

    #[test]
    fn a_box_holds_the_nudge_a_number_of_times_or_a_draft() {
        let nudge = "continue the work in progress, please";
        let held = |inside: &str| parse_screen(&boxed(inside)).held(nudge);
        assert_eq!(held("\u{276f}\u{a0}"), Some(Held::Empty));
        assert_eq!(
            held("\u{276f}\u{a0}  continue the work in progress, please "),
            Some(Held::Nudges(1))
        );
        assert_eq!(
            held("\u{276f}\u{a0}continue the work in progress, please\n  continue the work in progress, please"),
            Some(Held::Nudges(2))
        );
        // wrapped by the box's width: still one copy
        assert_eq!(
            held("\u{276f}\u{a0}continue the work in\n  progress, please"),
            Some(Held::Nudges(1))
        );
        assert_eq!(held("\u{276f}\u{a0}continue"), Some(Held::Draft));
        assert_eq!(held("\u{276f}\u{a0}hello"), Some(Held::Draft));
        assert_eq!(
            held("\u{276f}\u{a0}continue the work in progress, please and more"),
            Some(Held::Draft)
        );
        assert_eq!(parse_screen("nothing").held(nudge), None);
        // a row whose nudge is nothing holds no copies of it
        assert_eq!(
            parse_screen(&boxed("\u{276f}\u{a0}hello")).held(""),
            Some(Held::Draft)
        );
    }

    #[test]
    fn the_config_is_three_wakes_fifteen_minutes_apart_and_ten_minutes_of_dialog() {
        let none = |_: &str| None;
        let said = RefCell::new(Vec::new());
        let config = WakeConfig::from_env(&none, &|l| said.borrow_mut().push(l.to_owned()));
        assert_eq!(config, WakeConfig::default());
        assert_eq!(
            (
                config.max_wakes,
                config.retry_secs,
                config.dialog_secs,
                config.stuck_secs
            ),
            (3, 15 * 60, 10 * 60, 10 * 60)
        );
        assert!(said.borrow().is_empty());
        let env: BTreeMap<&str, &str> = BTreeMap::from([
            (WAKE_MAX_ENV, "5"),
            (WAKE_RETRY_MIN_ENV, "20"),
            (DIALOG_STUCK_MIN_ENV, "3"),
            ("CLAUDECAT_STUCK_COMPACT_MIN", "7"),
        ]);
        let get = |k: &str| env.get(k).map(|v| (*v).to_owned());
        let config = WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
        assert_eq!(
            (
                config.max_wakes,
                config.retry_secs,
                config.dialog_secs,
                config.stuck_secs
            ),
            (5, 20 * 60, 3 * 60, 7 * 60)
        );
        assert!(said.borrow().is_empty());
    }

    #[test]
    fn a_value_that_is_not_a_positive_whole_number_is_ignored_with_one_line() {
        for bad in ["0", "-1", "abc", "", "1.5", "3 "] {
            let said = RefCell::new(Vec::new());
            let get = |k: &str| (k == WAKE_MAX_ENV).then(|| bad.to_owned());
            let config = WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
            assert_eq!(config.max_wakes, 3, "{bad:?}");
            let said = said.into_inner();
            assert_eq!(said.len(), 1, "{bad:?}: {said:?}");
            assert!(
                said[0].contains(WAKE_MAX_ENV) && said[0].contains("using 3"),
                "{said:?}"
            );
        }
        // a control character in the value does not reach the terminal
        let said = RefCell::new(Vec::new());
        let get = |k: &str| (k == DIALOG_STUCK_MIN_ENV).then(|| "\u{1b}[2J".to_owned());
        WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
        assert!(!said.borrow()[0].contains('\u{1b}'));
    }

    #[test]
    fn the_wake_state_is_labelled_dialog_then_cannot_wake_then_woken() {
        let mut w = WakeState::default();
        assert_eq!((w.is_empty(), w.label()), (true, None));
        w.episode = Some(Episode {
            key: "k".into(),
            health: "api-error".into(),
            wakes: 0,
            last_wake_at: None,
            gave_up: false,
            notified_at: None,
            claude: None,
            last: None,
        });
        assert_eq!(
            w.label(),
            None,
            "an episode nobody was woken for says nothing"
        );
        w.episode.as_mut().unwrap().wakes = 1;
        assert_eq!(w.label(), Some(WOKEN));
        // the last wake was typed and not taken
        w.episode.as_mut().unwrap().last = Some(NOT_SUBMITTED.to_owned());
        assert_eq!(w.label(), Some(NOT_SUBMITTED));
        w.episode.as_mut().unwrap().last = Some(WOKEN.to_owned());
        assert_eq!(w.label(), Some(WOKEN));
        w.episode.as_mut().unwrap().gave_up = true;
        assert_eq!(w.label(), Some(CANNOT_WAKE));
        w.dialog = Some(Dialog {
            since: 1,
            claude: None,
            stuck: false,
            notified_at: None,
        });
        assert_eq!(
            w.label(),
            Some(CANNOT_WAKE),
            "a dialog not yet stuck says nothing"
        );
        w.dialog.as_mut().unwrap().stuck = true;
        assert_eq!(w.label(), Some(DIALOG_STUCK));
    }

    fn board(dir: &std::path::Path, script: &str) -> Llm4cc {
        let program = dir.join("llm4cc");
        crate::fleet_tmux::write_program(&program, script);
        Llm4cc {
            program,
            search: vec![],
        }
    }

    #[test]
    fn llm4cc_is_run_with_the_board_post_arguments_and_nothing_else() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("argv");
        let program = crate::fleet_tmux::write_program_to(&record);
        let llm4cc = Llm4cc {
            program,
            search: vec![],
        };
        llm4cc
            .post(
                "claude-code",
                "NUC,mgpu",
                "claudecat@gpu",
                "gpu/bsr: api-error not woken after 3 tries",
            )
            .unwrap();
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "board\npost\nclaude-code\n--to\nNUC,mgpu\n--author\nclaudecat@gpu\n--body\ngpu/bsr: api-error not woken after 3 tries\n---\n"
        );
    }

    #[test]
    fn llm4cc_failing_or_missing_is_an_error_not_a_panic() {
        let t = tempfile::tempdir().unwrap();
        let failing = board(t.path(), "#!/bin/sh\nexit 3\n");
        assert_eq!(
            failing.post("b", "t", "a", "x"),
            Err("llm4cc exited 3".to_owned())
        );
        let missing = Llm4cc {
            program: t.path().join("nothing-here"),
            search: vec![],
        };
        let e = missing.post("b", "t", "a", "x").unwrap_err();
        assert!(e.starts_with("llm4cc cannot be run:"), "{e}");
        // the search path is put in front of the PATH: a program named by its bare name is found
        // there
        let found = board(t.path(), "#!/bin/sh\nexit 0\n");
        let by_name = Llm4cc {
            program: PathBuf::from("llm4cc"),
            search: vec![t.path().to_owned()],
        };
        assert_eq!(by_name.post("b", "t", "a", "x"), Ok(()));
        let _ = found;
    }
}
