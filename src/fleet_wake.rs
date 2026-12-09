//! `fleet ensure` wakes a session whose claude stopped after a compaction or an API error, and
//! says when it cannot. Process level only: the pane's claude is judged by Claude Code's own
//! files (`fleet_actual`), a wake is one line typed into its pane and the Enter after it, and
//! nothing here reads a transcript's text, a pane's screen or a board.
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
use crate::fleet_tmux::{Guard, Pane, Sent};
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
    /// `woken` (a wake was typed and the episode is not over), or none.
    pub fn label(&self) -> Option<&'static str> {
        if self.dialog.as_ref().is_some_and(|d| d.stuck) {
            Some(DIALOG_STUCK)
        } else if self.episode.as_ref().is_some_and(|e| e.gave_up) {
            Some(CANNOT_WAKE)
        } else if self.episode.as_ref().is_some_and(|e| e.wakes > 0) {
            Some(WOKEN)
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
    let action = match type_nudge(
        env,
        state,
        key,
        row,
        files,
        session_panes,
        pid,
        &episode_key,
    ) {
        Ok(()) => WOKEN.to_owned(),
        Err(why) => why,
    };
    log.line(Some(&episode_key), &action);
    action
}

/// Type the nudge into the pane of the claude `pid` and press Enter: the count and the moment
/// written down first (a run that stops between the keys and its end does not lose them), the
/// machine read once more after that, and tmux's own guard at the instant of the keys. `Err`:
/// the reason nothing was typed (a skip, and no count) or that it is not known whether the keys
/// went (counted).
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
) -> Result<(), String> {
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
    match env.tmux.send(&pane.pane_id, nudge, &guard) {
        Ok(Sent::Typed) => Ok(()),
        Ok(Sent::Refused) => {
            revert(state);
            Err("skip:guard".to_owned())
        }
        // whether the keys went is not known: it stays counted
        Err(e) => Err(format!("skip:send-failed ({e})")),
    }
}

/// The program `Llm4cc` runs where no test says otherwise.
pub const LLM4CC: &str = "llm4cc";

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;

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
        });
        assert_eq!(
            w.label(),
            None,
            "an episode nobody was woken for says nothing"
        );
        w.episode.as_mut().unwrap().wakes = 1;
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
