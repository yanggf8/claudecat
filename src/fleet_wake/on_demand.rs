//! A row that is started only when there is something for it (`on_demand`, #48), and closed once
//! its session said it is done. Every other row is kept running as before.
//!
//! How its claude ended is told by hooks of its own: ensure starts it with a `--settings` file
//! (`launch`) that adds them to that one claude, beside the person's own hooks. `/exit` leaves a
//! mark; a kill, a closed pane or a reboot leaves none. So a claude that was seen running and is
//! gone without the mark did not end properly, and is started again as any row is.
//!
//! It is started for one of three things (`stays_closed`): it did not end properly; a reminder
//! that names it came due (`remind`); a dispatch for it on its `wake_on` board is unread. A
//! dispatch is a message `fleet_dispatch::explicit` takes for one, or one marked with `dispatch
//! mark`: copies and notices start nothing.
//!
//! It is closed (`close`) only where all of it can be told: idle, nothing in its box, nobody at
//! it, no background shell, nothing waiting that would start it again. The mark of `done` is
//! dropped by the hook as soon as anything is submitted to it.
use super::{
    attended, board_receipt_names, files_of, guard_of, is_for_row, parse_screen, save_outcome,
    submit_over_boot_text, typeable, wake_text, BoardState, ClaudeId, Log, Look, BOARD_PAGE,
    BOARD_WAKE_MAX, NOT_SUBMITTED, WOKEN,
};
use crate::fleet_ensure::{
    exit_idle_claude, read_cache, restart_plan, with_environment, write_private, EnsureArgs, Env,
    RestartPlan, RowOutcome, StateFile, CLOSED,
};
use crate::fleet_proc::{ProcFs, ProcTree};
use crate::fleet_sessions::{parse_wake_on, printable, quote, read_cells, SessionRow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Under the data directory: the settings file and the marks of each on-demand session.
const DIR: &str = "on-demand";
/// What is known of each on-demand row, by session name; kept over a boot.
const MEMORY: &str = "fleet-on-demand.json";
const SETTINGS_FLAG: &str = "--settings";
/// The wake after a claude did not end properly, in the log of what was typed.
const SEND_RESUME: &str = "resume";
/// A mark of `/exit` this old while a claude runs is of one before it.
const STALE_MARK_SECS: u64 = 60;
/// The most pages of a board read in one round; the next round goes on.
const PAGES: usize = 5;

/// What an on-demand row must be besides the rules of every row: its session names files, and
/// its claude is started with a settings file of claudecat's.
pub fn check(row: &SessionRow) -> Result<(), String> {
    let name_ok = row.session.len() <= 64
        && !row.session.starts_with('.')
        && row
            .session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !name_ok {
        return Err(
            "on-demand: the session must be 1-64 of A-Z a-z 0-9 . _ - and not start with .".into(),
        );
    }
    if row.launcher == "codex" {
        return Err("on-demand: only a claude can be started on demand".into());
    }
    if row
        .args
        .iter()
        .any(|a| a == SETTINGS_FLAG || a.starts_with("--settings="))
    {
        return Err("on-demand: the row has a --settings of its own, which claudecat needs for the hooks that tell how the claude ended".into());
    }
    Ok(())
}

/// The files of one on-demand session.
struct Files {
    dir: PathBuf,
    session: String,
}

/// The claude that said it is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Done {
    pid: u32,
    #[serde(default)]
    start: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Exited {
    at: u64,
    /// Its claude, where the hook could tell.
    pid: Option<u32>,
}

impl Files {
    fn of(data_dir: &Path, session: &str) -> Files {
        Files {
            dir: data_dir.join(DIR),
            session: session.to_owned(),
        }
    }

    fn at(&self, what: &str) -> PathBuf {
        self.dir.join(format!("{}.{what}", self.session))
    }

    fn settings(&self) -> PathBuf {
        self.at("settings.json")
    }

    /// The mark a claude left as it was ended with `/exit`.
    fn exited(&self) -> Option<Exited> {
        serde_json::from_slice(&std::fs::read(self.at("exit")).ok()?).ok()
    }

    /// Whether that mark is of `ran`, last seen at `seen_at`. One that does not say whose it is
    /// counts when it is not older than that.
    fn exited_by(&self, ran: Done, seen_at: u64) -> bool {
        self.exited().is_some_and(|e| match e.pid {
            Some(pid) => pid == ran.pid,
            None => e.at >= seen_at,
        })
    }

    fn done(&self) -> Option<Done> {
        serde_json::from_slice(&std::fs::read(self.at("done")).ok()?).ok()
    }

    /// Taken away; one that is not there is as good.
    fn remove(&self, what: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.at(what)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// The hooks' command, `claudecat fleet sessions hook <dir> <session>`: the event on stdin. It
/// writes a file and nothing else -- no network, no output (Claude Code would show it to the
/// model) and never an error (it must not stop a prompt).
pub fn hook(dir: &Path, session: &str) -> i32 {
    let mut event = String::new();
    let _ = std::io::stdin()
        .take(16 * 1024 * 1024)
        .read_to_string(&mut event);
    let files = Files {
        dir: dir.to_owned(),
        session: session.to_owned(),
    };
    on_event(&files, &event, crate::gate::unix_now(), &claude_above);
    0
}

/// The one claude this process runs below.
fn claude_above() -> Option<u32> {
    let procs = ProcFs {
        root: PathBuf::from("/proc"),
        // SAFETY: `geteuid` has no preconditions.
        uid: unsafe { libc::geteuid() },
    }
    .snapshot();
    let me = std::process::id();
    let mut above = procs
        .claudes()
        .into_iter()
        .map(|(pid, _)| pid)
        .filter(|pid| procs.is_below(me, *pid));
    above.next().filter(|_| above.next().is_none())
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn event_for_test(
    data_dir: &Path,
    session: &str,
    event: &serde_json::Value,
    now: u64,
    pid: Option<u32>,
) {
    let files = Files::of(data_dir, session);
    on_event(&files, &event.to_string(), now, &|| pid);
}

fn on_event(files: &Files, event: &str, now: u64, claude: &dyn Fn() -> Option<u32>) {
    let event: serde_json::Value = serde_json::from_str(event).unwrap_or_default();
    match event["hook_event_name"].as_str() {
        Some("UserPromptSubmit") => {
            let _ = files.remove("done");
        }
        // `clear` and `resume` end a conversation, not the claude; `other` is a signal or a
        // closed terminal
        Some("SessionEnd")
            if matches!(
                event["reason"].as_str(),
                Some("prompt_input_exit" | "logout")
            ) =>
        {
            let mark = Exited {
                at: now,
                pid: claude(),
            };
            if let Ok(bytes) = serde_json::to_vec(&mark) {
                let _ = write_private(&files.at("exit"), &bytes);
            }
        }
        _ => {}
    }
}

/// What is known of one on-demand row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    /// The claude last seen running, until it is known to have ended properly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    running: Option<Done>,
    /// When one was last seen.
    #[serde(default)]
    seen_at: u64,
    #[serde(default)]
    board: String,
    /// How far its messages were dealt with while it ran.
    #[serde(default)]
    dealt: u64,
    /// How far the board was looked through; `None` before the first look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scan: Option<u64>,
    /// The unread dispatches found since it closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    found: Vec<u64>,
    /// It did not end properly and has not been told so yet: the tries, and the text of one that
    /// may still be in its box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume: Option<Resume>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Resume {
    tries: u32,
    /// The boot wake was typed before it ended, so it told nothing of this.
    #[serde(default)]
    boot_woken: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nudge: Option<String>,
}

type Memory = BTreeMap<String, Entry>;

fn load(env: &Env) -> Result<Memory, String> {
    match std::fs::read(env.paths.data_dir.join(MEMORY)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| format!("{MEMORY} is not readable JSON; remove it to start afresh")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Memory::new()),
        Err(e) => Err(format!("{MEMORY} cannot be read: {}", e.kind())),
    }
}

fn save(env: &Env, session: &str, entry: Entry) -> Result<(), String> {
    let mut memory = load(env)?;
    memory.insert(session.to_owned(), entry);
    let bytes = serde_json::to_vec(&memory).map_err(|e| e.to_string())?;
    write_private(&env.paths.data_dir.join(MEMORY), &bytes)
        .map_err(|e| format!("{MEMORY} cannot be written: {}", e.kind()))
}

fn log<'a, 'e>(env: &'a Env<'e>, row: &'a SessionRow) -> Log<'a, 'e> {
    Log {
        env,
        session: &row.session,
        health: "-",
    }
}

/// Whether the row, without its claude, is closed and meant to be, for the report of `fleet push`:
/// by what the last ensure made of it, or a `/exit` since.
pub(crate) fn rests(data_dir: &Path, row: &SessionRow, last_result: Option<&str>) -> bool {
    row.on_demand
        && (last_result.is_none_or(|r| r == CLOSED)
            || Files::of(data_dir, &row.session).exited().is_some())
}

/// The row has no claude: `Ok(None)` where it is to be started now, `Ok(Some(why))` where it
/// stays closed. `Err`: that cannot be told, so nothing is started. A dry run writes nothing.
pub(crate) fn stays_closed(
    env: &Env,
    state: &mut StateFile,
    row: &SessionRow,
) -> Result<Option<String>, String> {
    let files = Files::of(&env.paths.data_dir, &row.session);
    let log = log(env, row);
    let loaded = load(env).map(|mut memory| memory.remove(&row.session).unwrap_or_default());
    // `None`: it ended properly, or none was seen. Killed after it said it is done: there was
    // nothing left to do
    let crashed = |entry: &Entry| {
        entry
            .running
            .filter(|ran| !files.exited_by(*ran, entry.seen_at) && files.done() != Some(*ran))
    };
    if loaded.as_ref().is_ok_and(|entry| crashed(entry).is_none()) {
        // starts that ended as they should are no sign of a claude that keeps dying
        let key = StateFile::key(&row.session, row.window.as_deref(), &row.updated_at);
        if let Some(kept) = state.rows.get_mut(&key) {
            kept.started.clear();
        }
    }
    // a person asked for it by name
    if env
        .restart
        .as_ref()
        .is_some_and(|(_, session)| *session == row.session)
    {
        return Ok(None);
    }
    let mut entry = loaded?;
    let keep = |entry: &Entry| match env.dry_run {
        true => Ok(()),
        false => save(env, &row.session, entry.clone()),
    };
    if entry.running.is_some() {
        if crashed(&entry).is_some() {
            entry.resume.get_or_insert(Resume {
                boot_woken: state.boot_woken.contains(&row.session),
                ..Resume::default()
            });
            keep(&entry)?;
            log.line(None, "on-demand-open:did-not-end-properly");
            return Ok(None);
        }
        entry.running = None;
        entry.resume = None;
        keep(&entry)?;
        if !env.dry_run {
            let _ = files.remove("done");
        }
    }
    match super::remind::unheard(env, row) {
        Ok(Some(id)) => {
            log.line(None, &format!("on-demand-open:reminder {id}"));
            return Ok(None);
        }
        Ok(None) => {}
        Err(why) => log.line(None, &format!("remind-read-failed: {why}")),
    }
    let looked = look_for_dispatch(env, &mut entry, row);
    keep(&entry)?;
    match looked {
        Ok(Some(id)) => {
            // the board wake starts its look just before it, once the claude is idle
            let at = id.saturating_sub(1);
            let kept = state.boards.get(&row.session);
            if kept.is_none_or(|b| b.board != entry.board || b.cursor > at || b.told.is_some()) {
                let board = BoardState {
                    board: entry.board.clone(),
                    cursor: at,
                    pending: None,
                    told: None,
                    notify_at: None,
                    first_sight: Some(at),
                };
                state.boards.insert(row.session.clone(), board);
                // before anything starts: once the claude is seen, what was found is forgotten
                if !env.dry_run {
                    state.save(&env.paths.state()).map_err(|e| e.to_string())?;
                }
            }
            log.line(None, &format!("on-demand-open:dispatch #{id}"));
            Ok(None)
        }
        Ok(None) => Ok(Some("started on demand: nothing waits for it".to_owned())),
        Err(why) => {
            log.line(None, &format!("on-demand-board-failed: {why}"));
            Ok(Some(format!(
                "started on demand: its board could not be read ({why})"
            )))
        }
    }
}

/// The lowest dispatch for the row it has not read. What was found is kept in `entry` also where
/// a later question fails.
fn look_for_dispatch(
    env: &Env,
    entry: &mut Entry,
    row: &SessionRow,
) -> Result<Option<u64>, String> {
    let Some(target) = row.wake_on.as_deref() else {
        return Ok(None);
    };
    let (board, to) = parse_wake_on(target)?;
    if entry.board != board {
        entry.board.clone_from(&board);
        (entry.dealt, entry.scan) = (0, None);
        entry.found.clear();
    }
    let highest = |page: &[super::BoardMessage]| page.iter().map(|m| m.0).max();
    let reader = board_receipt_names(row, &to, &env.home).map(|(reader, _)| reader);
    let mut since = match entry.scan {
        Some(since) => since,
        // the first look goes from what the session has read; where that cannot be told, all that
        // is there is history
        None => {
            let read_to = match &reader {
                Some(reader) => env.board.pending(&board, reader)?,
                None => None,
            };
            let from = match read_to {
                Some(id) => id,
                None => highest(&env.board.read(&board, None)?).unwrap_or(0),
            };
            entry.dealt = from;
            from
        }
    };
    let mut to_the_end = false;
    for _ in 0..PAGES {
        let page = env.board.read(&board, Some(since))?;
        entry.found.extend(
            page.iter()
                .filter(|m| {
                    is_for_row(m, &to, &row.session) && crate::fleet_dispatch::explicit(&m.2)
                })
                .map(|m| m.0),
        );
        since = highest(&page).unwrap_or(since).max(since);
        entry.scan = Some(since);
        if page.len() < BOARD_PAGE {
            to_the_end = true;
            break;
        }
    }
    if let (Some(reader), false) = (&reader, entry.found.is_empty()) {
        if let Some(read_to) = env.board.pending(&board, reader)? {
            entry.found.retain(|id| *id > read_to);
        }
    }
    // a mark may come long after its message; one that was there while the claude ran and dealt
    // with the message is no news
    let marked = env.board.dispatches(&board, &to, reader.as_deref())?;
    let new =
        |d: &&super::MarkedDispatch| !d.read && (d.id > entry.dealt || d.marked_at > entry.seen_at);
    let marked = marked.iter().filter(new).map(|d| d.id);
    match entry.found.iter().copied().chain(marked).min() {
        None if !to_the_end => Err("there is more of it than one round reads".to_owned()),
        found => Ok(found),
    }
}

/// The row as it is started: with the settings file that has the hooks, written here, and the
/// marks of the claude before it taken away.
pub(crate) fn launch(env: &Env, row: &SessionRow) -> Result<SessionRow, String> {
    let files = Files::of(&env.paths.data_dir, &row.session);
    let settings = files.settings();
    let row = with_settings(&env.paths.data_dir, row);
    if env.dry_run {
        return Ok(row);
    }
    let failed = |e: std::io::Error| format!("the files of its hooks cannot be written: {e}");
    let program = std::env::current_exe().map_err(failed)?;
    let program = program.to_string_lossy();
    // as Linux names a binary that was replaced while it runs
    let program = program.strip_suffix(" (deleted)").unwrap_or(&program);
    let command = format!(
        "{} fleet sessions hook {} {}",
        quote(program),
        quote(&files.dir.to_string_lossy()),
        quote(&files.session)
    );
    let hooks =
        serde_json::json!([{"hooks": [{"type": "command", "command": command, "timeout": 5}]}]);
    let content = serde_json::json!({"hooks": {"SessionEnd": hooks, "UserPromptSubmit": hooks}});
    write_private(&settings, content.to_string().as_bytes()).map_err(failed)?;
    files.remove("exit").map_err(failed)?;
    files.remove("done").map_err(failed)?;
    Ok(row)
}

fn with_settings(data_dir: &Path, row: &SessionRow) -> SessionRow {
    let settings = Files::of(data_dir, &row.session).settings();
    let mut row = row.clone();
    row.args.extend([
        SETTINGS_FLAG.to_owned(),
        settings.to_string_lossy().into_owned(),
    ]);
    row
}

/// The row's one claude, from a reading made now.
fn claude_of(env: &Env, row: &SessionRow) -> Option<ClaudeId> {
    let look = Look::now(env, &row.session).in_row(row);
    let [pid] = look.claudes[..] else {
        return None;
    };
    let start = look.procs.procs.get(&pid).and_then(|p| p.start);
    Some(ClaudeId { pid, start })
}

/// The row's claude runs, its wakes of this round done: what is needed once it is gone.
pub(crate) fn runs(env: &Env, state: &StateFile, row: &SessionRow) {
    let Some(claude) = claude_of(env, row) else {
        return;
    };
    let log = log(env, row);
    let now = env.clock.now();
    let files = Files::of(&env.paths.data_dir, &row.session);
    // of a claude before this one; one that does not say whose it is may be this one's, on its
    // way out
    let stale = |e: Exited| match e.pid {
        Some(pid) => pid != claude.pid,
        None => e.at + STALE_MARK_SECS < now,
    };
    if files.exited().is_some_and(stale) {
        let _ = files.remove("exit");
    }
    let mut entry = match load(env) {
        Ok(mut memory) => memory.remove(&row.session).unwrap_or_default(),
        Err(why) => return log.line(None, &why),
    };
    entry.running = Some(Done {
        pid: claude.pid,
        start: claude.start,
    });
    entry.seen_at = now;
    if let Some(board) = state.boards.get(&row.session) {
        let told = board.told.as_ref().map_or(0, |t| t.highest);
        entry.board.clone_from(&board.board);
        entry.dealt = board.cursor.max(told);
        entry.scan = Some(entry.dealt);
        entry.found.clear();
    }
    if let Err(why) = save(env, &row.session, entry) {
        log.line(None, &why);
    }
}

/// The idle claude of a row that did not end properly before it is told so, once.
pub(super) fn resume(
    env: &Env,
    state: &mut StateFile,
    row: &SessionRow,
    claude: &ClaudeId,
    log: &Log,
) -> Option<String> {
    let session = row.session.as_str();
    let mut entry = load(env).ok()?.remove(session)?;
    let before = entry.resume.clone()?;
    let keep = |entry: &Entry| {
        let saved = save(env, session, entry.clone());
        if let Err(why) = &saved {
            log.line(None, why);
        }
        saved.is_ok()
    };
    // the boot wake told it already, or it was tried often enough
    let told_by_boot = state.boot_woken.contains(session) && !before.boot_woken;
    if told_by_boot || before.tries >= BOARD_WAKE_MAX {
        entry.resume = None;
        keep(&entry);
        return None;
    }
    let target = || {
        let look = Look::now(env, session).in_row(row);
        let files = files_of(env, &look.procs, claude.pid);
        typeable(env, &look, &files, claude, "skip:changed-since-resume-read")
    };
    let skip = |why: String| {
        log.line(None, &why);
        Some(why)
    };
    if let Err(why) = target() {
        return skip(why);
    }
    let nudge = before.nudge.clone().unwrap_or_else(|| {
        wake_text(
            "上次沒有正常結束就停了，剛重新開啟。有沒做完的工作請接著做，全部做完後執行 claudecat fleet sessions done",
            &env.supervisor,
        )
    });
    // the try and the text are written down first, as a reminder's are
    entry.resume = Some(Resume {
        tries: before.tries + 1,
        nudge: Some(nudge.clone()),
        boot_woken: before.boot_woken,
    });
    let left = state.remind_left.entry(session.to_owned()).or_default();
    if !left.contains(&nudge) {
        left.push(nudge.clone());
    }
    if !keep(&entry) || state.save(&env.paths.state()).is_err() {
        entry.resume = Some(before);
        keep(&entry);
        return skip("skip:state-unwritable".to_owned());
    }
    let (pane_id, pane_pid, comm) = match target() {
        Ok(found) => found,
        Err(why) => {
            entry.resume = Some(before);
            keep(&entry);
            return skip(why);
        }
    };
    let guard = guard_of(env, pane_pid, comm);
    let sent = submit_over_boot_text(
        env,
        state,
        session,
        &pane_id,
        claude,
        &nudge,
        None,
        SEND_RESUME,
        &guard,
    );
    let action = match sent {
        Ok(WOKEN) => {
            entry.resume = None;
            log.line(None, "on-demand-resumed");
            WOKEN.to_owned()
        }
        Ok(_) => {
            state
                .remind_left
                .insert(session.to_owned(), vec![nudge.clone()]);
            log.line(None, NOT_SUBMITTED);
            NOT_SUBMITTED.to_owned()
        }
        Err(stop) => {
            if stop.revert {
                entry.resume = Some(before);
            }
            log.line(None, &stop.action);
            stop.action
        }
    };
    keep(&entry);
    save_outcome(env, state, log);
    Some(action)
}

/// The row's claude said it is done: `/exit` is typed where everything is as it has to be, and
/// the outcome is then `CLOSED`. Anything else, or anything that cannot be told, leaves it for
/// the next round and says why.
pub(crate) fn close(env: &Env, row: &SessionRow, outcome: &mut RowOutcome) {
    let files = Files::of(&env.paths.data_dir, &row.session);
    let Some(done) = files.done() else {
        return;
    };
    let log = log(env, row);
    match close_now(env, row, &files, done) {
        Ok(()) => {
            log.line(None, "on-demand-closed");
            outcome.state = CLOSED;
            outcome.detail = format!("claude pid {} said it is done and was closed", done.pid);
        }
        Err(why) => {
            log.line(None, &format!("on-demand-not-closed: {why}"));
            outcome
                .detail
                .push_str(&printable(&format!("; done, not closed: {why}")));
        }
    }
}

fn close_now(env: &Env, row: &SessionRow, files: &Files, done: Done) -> Result<(), String> {
    let RestartPlan::Exit { pid, pane, comm } = restart_plan(env, row)? else {
        return Err("no claude runs in the row's window".to_owned());
    };
    let running = claude_of(env, row).ok_or("its claude cannot be told")?;
    if (Done {
        pid,
        start: running.start,
    }) != done
        || running.pid != pid
    {
        let _ = files.remove("done");
        return Err("another claude said so, not the one that runs now".to_owned());
    }
    if attended(env, &pane)? {
        return Err("somebody used it within the last 15 minutes".to_owned());
    }
    if let Some(id) = super::remind::unheard(env, row)? {
        return Err(format!("the reminder {id} is due"));
    }
    let mut entry = load(env)?.remove(&row.session).unwrap_or_default();
    if let Some(id) = look_for_dispatch(env, &mut entry, row)? {
        return Err(format!("the dispatch #{id} is unread"));
    }
    // last, after the slow questions: the box, and whether anything was submitted meanwhile
    let capture = env.tmux.capture(&pane.pane_id)?;
    if super::asks_to_run(&capture) {
        return Err("it asks whether to run a blocked command".to_owned());
    }
    let screen = parse_screen(&capture);
    let typed = match screen.input.as_deref() {
        Some([]) => false,
        // left by a try whose Enter was refused
        Some([one]) if one == "/exit" => true,
        Some(_) => return Err("there is a draft in its input box".to_owned()),
        None => return Err("its input box cannot be read".to_owned()),
    };
    if screen.working || screen.dialog {
        return Err("it is not at its prompt".to_owned());
    }
    let status = files_of(env, &env.procs.snapshot(), pid);
    if !super::at_prompt(status.status.as_deref()) || files.done() != Some(done) {
        return Err("it got something new to do".to_owned());
    }
    let still = || files.done() == Some(done);
    exit_idle_claude(env, &pane, pid, comm, typed, &still)
        .map_err(|e| e.said(&pane.pane_id, pid))?;
    entry.running = None;
    entry.resume = None;
    // where this cannot be written the mark of `/exit` says the same in the next round
    if save(env, &row.session, entry).is_ok() {
        let _ = files.remove("done");
    }
    Ok(())
}

/// `fleet sessions done`: run by the claude itself, or by a person in its window.
pub fn done_cmd(cancel: bool) -> i32 {
    with_environment(EnsureArgs::default(), |env| {
        match say_done(
            env,
            std::env::var("TMUX_PANE").ok(),
            std::process::id(),
            cancel,
        ) {
            Ok(said) => {
                (env.say)(&said);
                0
            }
            Err(why) => {
                eprintln!("fleet sessions done: {why}");
                1
            }
        }
    })
}

fn say_done(env: &Env, pane: Option<String>, me: u32, cancel: bool) -> Result<String, String> {
    let pane = pane.ok_or("run it inside the tmux session it is about ($TMUX_PANE is not set)")?;
    let panes = env.tmux.panes()?;
    let session = panes
        .iter()
        .find(|p| p.pane_id == pane)
        .map(|p| p.session.clone())
        .ok_or("this tmux pane cannot be found")?;
    let shown = printable(&session);
    let cache = read_cache(&env.paths.cache()).ok_or(
        "this machine has no copy of its sessions yet (`claudecat fleet ensure` writes one)",
    )?;
    let cells: Vec<_> = cache
        .rows
        .into_iter()
        .map(serde_json::Value::Array)
        .collect();
    let row = read_cells(&cells, env.allow, &env.home, env.self_host.as_deref())
        .iter()
        .filter_map(|l| l.row())
        .find(|r| r.session == session)
        .ok_or_else(|| format!("session `{shown}` has no usable row on this machine"))?;
    if !row.on_demand || !row.enabled {
        return Err(format!(
            "session `{shown}` is kept running, not started on demand: nothing to close (`claudecat fleet sessions edit . {shown} --on-demand --apply` changes that)"
        ));
    }
    let files = Files::of(&env.paths.data_dir, &session);
    if cancel {
        files.remove("done").map_err(|e| e.to_string())?;
        return Ok(format!(
            "session `{shown}`: not done any more; it stays open"
        ));
    }
    let procs = env.procs.snapshot();
    let claude = claude_of(env, &row)
        .filter(|c| procs.is_below(me, c.pid))
        .ok_or("this was not run by the row's own claude")?;
    let settings = files.settings();
    let has_hooks = env
        .procs
        .program_hint(claude.pid)
        .is_some_and(|line| line.contains(&*settings.to_string_lossy()));
    if !has_hooks {
        return Err(format!(
            "this claude was not started by `fleet ensure` as an on-demand one, so new input could not take the mark back; `claudecat fleet sessions restart . {shown}` starts it so"
        ));
    }
    let done = Done {
        pid: claude.pid,
        start: claude.start,
    };
    let bytes = serde_json::to_vec(&done).map_err(|e| e.to_string())?;
    write_private(&files.at("done"), &bytes).map_err(|e| e.to_string())?;
    Ok(format!(
        "session `{shown}` is done: the patrol closes it once it is idle and nobody uses it; any new input takes this back"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_that_cannot_be_started_on_demand_is_refused() {
        let row = |session: &str, launcher: &str, args: &[&str]| SessionRow {
            host: "nuc".into(),
            session: session.into(),
            window: None,
            dir: "~/w".into(),
            name: "W".into(),
            start: crate::fleet_sessions::Start::Continue,
            launcher: launcher.into(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            env: BTreeMap::new(),
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: Vec::new(),
            on_demand: true,
            enabled: true,
            updated_at: "2026-12-28T00:00:00Z".into(),
            squad: None,
        };
        assert_eq!(check(&row("persona", "claude", &["--model", "x"])), Ok(()));
        for (bad, why) in [
            (row("../x", "claude", &[]), "session"),
            (row("a/b", "claude", &[]), "session"),
            (row("persona", "codex", &[]), "claude"),
            (row("persona", "claude", &["--settings", "x"]), "--settings"),
        ] {
            assert!(check(&bad).unwrap_err().contains(why), "{why}");
            assert!(crate::fleet_sessions::check_row(&bad).is_err());
        }
    }

    #[test]
    fn an_odd_event_leaves_no_mark() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::of(dir.path(), "s");
        for event in ["", "{", "[]", r#"{"hook_event_name":"SessionEnd"}"#] {
            on_event(&files, event, 5, &|| Some(7));
        }
        assert_eq!(files.exited(), None);
        let event = r#"{"hook_event_name":"SessionEnd","reason":"logout"}"#;
        on_event(&files, event, 5, &|| Some(7));
        let ran = |pid| Done { pid, start: None };
        assert!(files.exited_by(ran(7), 9) && !files.exited_by(ran(8), 0));
        // one that cannot tell its claude
        on_event(&files, event, 5, &|| None);
        assert!(files.exited_by(ran(8), 5) && !files.exited_by(ran(8), 6));
    }
}
