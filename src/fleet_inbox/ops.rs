use super::{names, route, safe_name, Llm4cc, LLM4CC};
use crate::{
    data_dir, fleet_cmd as cmd,
    fleet_sessions::{exported_aib_name, parse_wake_on, Listed},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use work::Work;

pub(crate) mod work;

#[derive(clap::Subcommand)]
pub(super) enum Action {
    /// Diagnose delivery without changing receipts, configuration or panes
    Doctor {
        #[arg(long, default_value = ".")]
        host: String,
        #[arg(long)]
        session: String,
        #[arg(long)]
        board: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Preview or bind a local delivery pane without changing autostart
    Target {
        #[arg(long)]
        session: String,
        #[arg(long, conflicts_with = "clear")]
        pane: Option<String>,
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
    /// Poll pending in the foreground or manage a user service. Default is read-only
    Watch(Watch),
    /// Fleet inventory and known inbox observations, without SSH
    Status {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        squad: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

// Avoid table initialization/migration on the diagnostic path.
fn select(sql: &str) -> Result<Vec<serde_json::Value>, String> {
    cmd::with_store("inbox", |s| {
        let results = s.pipeline(vec![crate::fleet_store::execute(sql)])?;
        results[0]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .ok_or_else(|| "missing rows".into())
    })
}
fn rows() -> Result<Vec<Listed>, String> {
    let home = cmd::home()?;
    Ok(crate::fleet_sessions::read_cells(
        &select(crate::fleet_sessions::LIST_SESSIONS_SQL)?,
        &cmd::allow(&home)?,
        &home,
        crate::host::resolve_host().as_deref(),
    ))
}
fn lookup<'a>(rows: &'a [Listed], host: &str, session: &str) -> Result<&'a Listed, String> {
    if !safe_name(session) {
        return Err("invalid session".into());
    }
    rows.iter()
        .find(|r| r.host == host && r.session == session)
        .ok_or_else(|| "unconfigured: no registered session on this host".into())
}
fn output<T: Serialize>(v: &T) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(v).map_err(|e| e.to_string())?
    );
    Ok(())
}
impl Action {
    pub(super) fn run(self) -> Result<(), String> {
        let me = cmd::host_arg(".")?;
        match self {
            Self::Doctor {
                host,
                session,
                board,
                json,
            } => {
                let host = cmd::host_arg(&host)?;
                if !safe_name(&session) || board.as_deref().is_some_and(|b| !safe_name(b)) {
                    return Err("invalid session or board".into());
                }
                let report = if host == me {
                    diagnose(&rows()?, &me, &session, board)?
                } else {
                    let flag = board
                        .as_ref()
                        .map(|b| format!(" --board {b}"))
                        .unwrap_or_default();
                    let script=format!(
                        "exec \"$HOME/.cargo/bin/claudecat\" fleet inbox doctor --session {session}{flag} --json"
                    );
                    let raw = crate::fleet_ops::query(&host, &script)?;
                    let report = remote_report(&raw)?;
                    if report.host != host || report.session != session {
                        return Err("remote identity mismatch".into());
                    }
                    report
                };
                if json {
                    return output(&report);
                }
                report.show();
                Ok(())
            }
            Self::Target {
                session,
                pane,
                clear,
                apply,
                json,
            } => {
                let rows = rows()?;
                let row = lookup(&rows, &me, &session)?
                    .row()
                    .ok_or("invalid registration")?;
                let mode = match pane.as_deref() {
                    Some(id) => route::Mode::Pin(id),
                    None if clear => route::Mode::Clear,
                    None if apply => return Err("apply requires --pane %ID or --clear".into()),
                    None => route::Mode::Inspect,
                };
                let r = route::local(&row, mode, apply)?;
                if json {
                    return output(&r);
                }
                println!(
                    "{me}/{session} {} · {}",
                    if apply { "applied" } else { "preview" },
                    r.reason
                );
                show_route(&r);
                Ok(())
            }
            Self::Watch(args) => args.run(&me),
            Self::Status { host, squad, json } => status(
                &me,
                host.as_deref().map(cmd::host_arg).transpose()?,
                squad,
                json,
            ),
        }
    }
}

fn show_route(r: &route::Route) {
    for p in &r.candidates {
        println!(
            "{} {} {} {} {}",
            if r.target.as_ref() == Some(p) {
                "*"
            } else {
                " "
            },
            p.window,
            p.pane,
            p.program,
            p.cwd.display()
        );
    }
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Item {
    id: u64,
    created_at: Option<u64>,
    /// Brought by the stream, which does not look at the receipt, and by no poll that succeeded
    /// since: it may have been read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unconfirmed: bool,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Board {
    #[serde(default)]
    receipt: Option<u64>,
    board: String,
    no_receipt: bool,
    truncated: bool,
    pending: Vec<Item>,
}
#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    failed: Vec<serde::de::IgnoredAny>,
    reader: String,
    to: Vec<String>,
    boards: Vec<Board>,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Scope {
    host: String,
    session: String,
    reader: String,
    to: Vec<String>,
    board: Option<String>,
}
impl Scope {
    /// The reader and every name a row receives under: `names` with its exported `AIB_NAME`.
    fn addresses(row: &Listed) -> Result<(String, Vec<String>), String> {
        let r = row.row().ok_or("invalid session registration")?;
        let mut to = names(row)?;
        let mut exported = vec![];
        super::merge(
            &mut exported,
            &exported_aib_name(&r, &cmd::home()?).ok_or("unknown reader")?,
        )?;
        let reader = exported.first().ok_or("empty reader")?.clone();
        super::merge(&mut to, &exported.join(","))?;
        Ok((reader, to))
    }
    fn new(row: &Listed, board: Option<String>) -> Result<Self, String> {
        let r = row.row().ok_or("invalid session registration")?;
        let (reader, to) = Self::addresses(row)?;
        let board = board.or_else(|| {
            r.wake_on
                .as_deref()
                .and_then(|w| parse_wake_on(w).ok())
                .map(|v| v.0)
        });
        if board.as_deref().is_some_and(|b| !safe_name(b)) {
            return Err("invalid board".into());
        }
        Ok(Self {
            host: r.host,
            session: r.session,
            reader,
            to,
            board,
        })
    }
    fn llm() -> Result<Llm4cc, String> {
        let home = PathBuf::from(cmd::home()?);
        Ok(Llm4cc {
            program: std::env::var_os("CLAUDECAT_LLM4CC")
                .filter(|_| std::env::var("CLAUDECAT_TEST_SEAMS").as_deref() == Ok("1"))
                .map(PathBuf::from)
                .unwrap_or_else(|| LLM4CC.into()),
            search: vec![home.join(".local/bin"), home.join(".cargo/bin")],
        })
    }
    fn pending(&self) -> Result<Vec<Board>, String> {
        let llm = Self::llm()?;
        let mut query = llm.command(&[
            "board",
            "pending",
            self.board.as_deref().unwrap_or("--all-boards"),
            "--to",
            &self.to.join(","),
            "--reader",
            &self.reader,
            "--json",
        ]);
        query.stdout(Stdio::piped()).stderr(Stdio::piped());
        let bytes = crate::fleet_wake::run(query).map_err(|e| {
            if e.contains("Permission denied") || e.contains("permission-denied") {
                "permission-denied"
            } else {
                "pending-unavailable"
            }
        })?;
        self.decode(&bytes)
    }
    /// A reply of llm4cc without the broadcasts the session sent itself.
    fn without_own_broadcasts(&self, bytes: &[u8]) -> serde_json::Result<serde_json::Value> {
        let mut reply: serde_json::Value = serde_json::from_slice(bytes)?;
        let to = self.to.join(",");
        let keep = |list: Option<&mut serde_json::Value>| {
            if let Some(list) = list.and_then(serde_json::Value::as_array_mut) {
                list.retain(|m| {
                    let (author, body) = (m["author"].as_str(), m["body"].as_str());
                    !author.zip(body).is_some_and(|(author, body)| {
                        crate::fleet_wake::is_own_broadcast(&self.session, author, body, &to)
                    })
                });
            }
        };
        keep(reply.get_mut("messages"));
        keep(reply.get_mut("hits"));
        let boards = reply.get_mut("boards").and_then(|b| b.as_array_mut());
        for board in boards.into_iter().flatten() {
            keep(board.get_mut("pending"));
        }
        Ok(reply)
    }
    fn decode(&self, bytes: &[u8]) -> Result<Vec<Board>, String> {
        let reply: Reply = self
            .without_own_broadcasts(bytes)
            .and_then(serde_json::from_value)
            .map_err(|_| "unsupported-pending")?;
        if !reply.failed.is_empty() {
            return Err("pending-unavailable".into());
        }
        if reply.reader != self.reader
            || self.to != reply.to
            || self.board.is_some() && reply.boards.len() != 1
        {
            return Err("scope-mismatch".into());
        }
        let mut boards = reply.boards;
        let mut seen = std::collections::BTreeSet::new();
        for b in &mut boards {
            if !safe_name(&b.board)
                || !seen.insert(b.board.clone())
                || self.board.as_ref().is_some_and(|name| name != &b.board)
            {
                return Err("board-mismatch".into());
            }
            if b.receipt.is_none() {
                b.no_receipt = true
            }
            if b.pending
                .iter()
                .any(|p| p.id == 0 || b.receipt.is_some_and(|r| p.id <= r))
            {
                return Err("unsupported-pending".into());
            }
            b.pending.sort_by_key(|p| p.id);
            b.pending.dedup_by_key(|p| p.id);
        }
        Ok(boards)
    }
    /// One `board wait --no-receipt` call. It never carries a reader and so
    /// never moves a receipt; of its messages only ids and times are kept.
    /// Exit 2 is an llm4cc without the flag (`Unsupported`), 124 a normal
    /// timeout with its JSON still parsed, anything else `Unavailable`.
    fn wait(&self, cursor: &Path, timeout_secs: u64, every: u64) -> WaitOutcome {
        let owned: Vec<String> = vec![
            "board".into(),
            "wait".into(),
            self.board.as_deref().unwrap_or("--all-boards").into(),
            "--to".into(),
            self.to.join(","),
            "--no-receipt".into(),
            "--include-self".into(),
            "--cursor-file".into(),
            cursor.to_string_lossy().into_owned(),
            "--timeout".into(),
            timeout_secs.to_string(),
            "--interval".into(),
            every.to_string(),
            "--json".into(),
        ];
        let Ok(llm) = Self::llm() else {
            return WaitOutcome::Unavailable;
        };
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let mut query = llm.command(&refs);
        query.stdout(Stdio::piped()).stderr(Stdio::piped());
        // llm4cc keeps its own `--timeout` clock; this bounds only a hung child.
        let bounded = Duration::from_secs(timeout_secs) + Duration::from_secs(10);
        match crate::fleet_wake::run_with_timeout(query, bounded) {
            Err(_) => WaitOutcome::Unavailable,
            Ok((Some(2), _)) => WaitOutcome::Unsupported,
            Ok((Some(0) | Some(124), bytes)) => match self.decode_wait(&bytes) {
                Ok(page) => WaitOutcome::Page(page),
                Err(_) => WaitOutcome::Unavailable,
            },
            Ok(_) => WaitOutcome::Unavailable,
        }
    }
    fn decode_wait(&self, bytes: &[u8]) -> Result<WaitPage, String> {
        let told = self.without_own_broadcasts(bytes).map_err(|_| "bad wait")?;
        #[derive(Deserialize)]
        struct WaitMessage {
            id: u64,
            #[serde(default)]
            created_at: Option<u64>,
        }
        if let Some(board) = &self.board {
            #[derive(Deserialize)]
            struct Single {
                board: String,
                #[serde(default)]
                cursor: Option<u64>,
                messages: Vec<WaitMessage>,
                #[serde(default)]
                truncated: bool,
                #[serde(default)]
                failed: Vec<serde::de::IgnoredAny>,
            }
            let reply: Single = serde_json::from_value(told).map_err(|_| "bad wait")?;
            if reply.board != *board || !safe_name(&reply.board) || !reply.failed.is_empty() {
                return Err("bad wait".into());
            }
            if reply.messages.iter().any(|m| m.id == 0) {
                return Err("bad wait".into());
            }
            let mut cursors = BTreeMap::new();
            if let Some(c) = reply.cursor {
                cursors.insert(board.clone(), c);
            }
            let hits = reply
                .messages
                .into_iter()
                .map(|m| WaitHit {
                    board: board.clone(),
                    id: m.id,
                    created_at: m.created_at,
                })
                .collect();
            return Ok(WaitPage {
                hits,
                cursors,
                truncated_more: reply.truncated,
            });
        }
        #[derive(Deserialize)]
        struct AllHit {
            board: String,
            id: u64,
            #[serde(default)]
            created_at: Option<u64>,
        }
        #[derive(Deserialize)]
        struct All {
            cursors: BTreeMap<String, u64>,
            hits: Vec<AllHit>,
            #[serde(default)]
            truncated_boards: Vec<String>,
            #[serde(default)]
            failed: Vec<serde::de::IgnoredAny>,
        }
        let reply: All = serde_json::from_value(told).map_err(|_| "bad wait")?;
        if !reply.failed.is_empty()
            || reply.cursors.keys().any(|b| !safe_name(b))
            || reply.truncated_boards.iter().any(|b| !safe_name(b))
            || reply.hits.iter().any(|h| h.id == 0 || !safe_name(&h.board))
        {
            return Err("bad wait".into());
        }
        Ok(WaitPage {
            truncated_more: !reply.truncated_boards.is_empty(),
            hits: reply
                .hits
                .into_iter()
                .map(|h| WaitHit {
                    board: h.board,
                    id: h.id,
                    created_at: h.created_at,
                })
                .collect(),
            cursors: reply.cursors,
        })
    }
}

/// One page of a `board wait`: hits to merge first, the cursors llm4cc printed
/// for the caller to commit only after persisting, and whether unscanned
/// backlog may remain past this page.
struct WaitPage {
    hits: Vec<WaitHit>,
    cursors: BTreeMap<String, u64>,
    truncated_more: bool,
}
struct WaitHit {
    board: String,
    id: u64,
    created_at: Option<u64>,
}
enum WaitOutcome {
    Page(WaitPage),
    Unsupported,
    Unavailable,
}
#[derive(Serialize, Deserialize, Clone)]
struct Observation {
    #[serde(default)]
    deliver: bool,
    registration: String,
    target: Option<String>,
    scope: Scope,
    checked: u64,
    success: Option<u64>,
    deadline: u64,
    once: bool,
    error: Option<String>,
    boards: Option<Vec<Board>>,
    /// The `board wait --no-receipt` stream this round: `ok`, `unsupported`
    /// (an llm4cc without the flag) or `unavailable`. Absent in files written
    /// before the stream existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream: Option<String>,
    /// The unread messages from before the cursor was made are stored, or the cursor is put back
    /// to where the stream will bring them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    backfilled: bool,
}
fn cache(session: &str) -> PathBuf {
    data_dir::data_dir().join(format!("inbox-watch-{session}.json"))
}
fn cached(scope: &Scope) -> Option<Observation> {
    let obs: Observation = read_file(&cache(&scope.session))?;
    (obs.scope == *scope).then_some(obs)
}
fn health(obs: Option<&Observation>, now: u64) -> &'static str {
    obs.map_or("unknown", |o| {
        state(o.checked, o.deadline, o.once, o.error.is_some(), now)
    })
}
fn state(checked: u64, deadline: u64, once: bool, error: bool, now: u64) -> &'static str {
    if checked > now || deadline < now {
        if once {
            "stale"
        } else {
            "lost"
        }
    } else if error {
        "degraded"
    } else if once {
        "once"
    } else {
        "polling"
    }
}
// A partial reply is never evidence that the unseen tail was read. A board left out of a reply
// is: `pending --all-boards` leaves out exactly the boards whose receipt is at their latest
// message, and names one it could not read in `failed`, which `decode` refuses whole.
fn retain_incomplete(boards: &mut [Board], prior: &[Board]) {
    for b in boards.iter_mut().filter(|b| b.no_receipt || b.truncated) {
        if let Some(old) = prior.iter().find(|old| old.board == b.board) {
            b.pending.extend(
                old.pending
                    .iter()
                    .filter(|p| b.receipt.is_none_or(|r| p.id > r))
                    .map(|p| Item {
                        // this reply has told the receipt, or that there is none
                        unconfirmed: false,
                        ..p.clone()
                    }),
            );
            b.pending.sort_by_key(|p| p.id);
            b.pending.dedup_by_key(|p| p.id);
        }
    }
}
/// How many `board wait` pages one round catches up on before pending; the
/// rest continues next round. A page scans at most 200 messages.
const CATCHUP_PAGES: usize = 10;
/// Seconds between two looks at the board while listening (llm4cc's own default), or the
/// `--interval` where that is shorter.
const LISTEN_EVERY: u64 = 20;
/// Lower bound between two watch rounds, so a busy board cannot hot-loop.
const MIN_ROUND: Duration = Duration::from_secs(5);

fn scope_hash(scope: &Scope) -> String {
    // FNV-1a over the canonical scope JSON: stable across runs and versions
    // of this binary, unlike a randomized hasher.
    let text = serde_json::to_string(scope).unwrap_or_default();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}
fn cursor_path(scope: &Scope) -> PathBuf {
    data_dir::data_dir().join(format!(
        "inbox-watch-{}-{}.cursor",
        scope.session,
        scope_hash(scope)
    ))
}
/// A cursor file of another scope is never reused: drop this session's files
/// that are not the current scope's (best effort; the one-process lock keeps
/// a second watcher from racing the sweep).
fn cleanup_stale_cursors(session: &str, keep: &Path) {
    let prefix = format!("inbox-watch-{session}-");
    let Ok(entries) = fs::read_dir(data_dir::data_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // The hash is matched whole: `a-` also begins the files of a session `a-b`.
        let ours = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".cursor"))
            .is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if path.as_path() != keep && ours {
            let _ = fs::remove_file(&path);
        }
    }
}
/// The text llm4cc expects back in the cursor file for a page's hits: the
/// printed single-board cursor, or one `<board> <id>` line per board. Every
/// board with a hit must have a printed cursor, or nothing is committed.
fn cursor_content(page: &WaitPage, scope: &Scope) -> Result<String, String> {
    if let Some(board) = &scope.board {
        return page
            .cursors
            .get(board)
            .map(|id| format!("{id}\n"))
            .ok_or_else(|| "no printed cursor".to_string());
    }
    for hit in &page.hits {
        if !page.cursors.contains_key(&hit.board) {
            return Err("no printed cursor".into());
        }
    }
    Ok(page
        .cursors
        .iter()
        .map(|(board, id)| format!("{board} {id}\n"))
        .collect())
}
/// Commit a cursor the way llm4cc advanced it: a `0600` temporary file in the
/// same directory, synced and renamed over the cursor file.
fn commit_cursor(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path.parent().ok_or("cursor has no directory")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(
        "inbox-watch-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let written = (|| -> Result<(), String> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e.to_string())
        }
    }
}
/// llm4cc itself writes or advances the cursor file when a page has no hits
/// (and the first baseline); tighten whatever it left to `0600`.
fn tighten_cursor(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_file() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
}
/// Merge stream hits into stored boards by (board, id): delivery is at least
/// once, so a hit seen again after a crash between persist and commit is
/// stored once. Only ids and times are ever kept.
fn merge_hits(boards: &mut Vec<Board>, hits: &[WaitHit]) {
    for hit in hits {
        let board = match boards.iter_mut().find(|b| b.board == hit.board) {
            Some(b) => b,
            None => {
                boards.push(Board {
                    receipt: None,
                    board: hit.board.clone(),
                    no_receipt: true,
                    truncated: false,
                    pending: vec![],
                });
                boards.last_mut().unwrap()
            }
        };
        if !board.pending.iter().any(|p| p.id == hit.id) {
            board.pending.push(Item {
                id: hit.id,
                created_at: hit.created_at,
                unconfirmed: true,
            });
        }
    }
    for b in boards.iter_mut() {
        b.pending.sort_by_key(|p| p.id);
        b.pending.dedup_by_key(|p| p.id);
    }
}
/// The first poll that succeeds sets where the stream starts; `polled` is its reply before any
/// merge. A cursor made by the wait before it is at the latest message: where the reply shows
/// only part of what came before, it goes back to the receipt, or without one to just before the
/// oldest id shown. With no cursor, because that wait failed, one is made here, so that a later
/// wait cannot start past what came in between; a board the reply leaves out then starts from its
/// first message. Too far back is always safe: an id that comes again is stored once.
fn start_cursor(cursor: &Path, scope: &Scope, polled: &[Board]) -> Result<(), String> {
    let oldest = |b: &Board| b.pending.iter().map(|p| p.id.saturating_sub(1)).min();
    let mut at: BTreeMap<String, u64> = BTreeMap::new();
    if let Ok(meta) = fs::symlink_metadata(cursor) {
        if !meta.is_file() {
            return Err("cursor is not a file".into());
        }
        let text = fs::read_to_string(cursor).map_err(|e| e.to_string())?;
        for line in text.lines() {
            let (board, id) = match &scope.board {
                Some(board) => (board.as_str(), line),
                None => line.split_once(' ').ok_or("bad cursor")?,
            };
            let id = id.trim().parse().map_err(|_| "bad cursor")?;
            at.insert(board.into(), id);
        }
        for b in polled.iter().filter(|b| b.truncated || b.no_receipt) {
            if let (Some(id), Some(back)) = (at.get_mut(&b.board), b.receipt.or_else(|| oldest(b)))
            {
                *id = back.min(*id);
            }
        }
    } else {
        for b in polled {
            let id = b.receipt.or_else(|| oldest(b)).unwrap_or(0);
            at.insert(b.board.clone(), id);
        }
    }
    let content: String = match &scope.board {
        Some(board) => format!("{}\n", at.get(board).ok_or("bad cursor")?),
        None => at.iter().map(|(b, id)| format!("{b} {id}\n")).collect(),
    };
    commit_cursor(cursor, &content)
}
fn persist_observation(path: &Path, obs: &Observation) -> Result<(), String> {
    let text = serde_json::to_string(obs).map_err(|e| e.to_string())?;
    if text.len() as u64 > FILE_MAX {
        // it would read as no observation at all, with the cursor past its ids
        return Err("observation too large to read back, nothing stored".into());
    }
    data_dir::write_atomic(path, &text).map_err(|e| e.to_string())
}

#[derive(clap::Args)]
pub(super) struct Watch {
    #[arg(long)]
    session: String,
    #[arg(long)]
    board: Option<String>,
    /// Poll once, save metadata and print JSON
    #[arg(long, group = "operation")]
    once: bool,
    /// Start a transient systemd user service until stopped or logged out
    #[arg(long, group = "operation")]
    start: bool,
    /// Stop the managed user service, leaving patrol and its cursor alone
    #[arg(long,group="operation",conflicts_with_all=["deliver","board"])]
    stop: bool,
    /// Show the managed user service state and local watcher lock
    #[arg(long,group="operation",conflicts_with_all=["deliver","board"])]
    status: bool,
    /// Allow guarded board wakes only for the registered wake_on on Linux
    #[arg(long)]
    deliver: bool,
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(5..=3600))]
    interval: u64,
    #[arg(long,default_value_t=600,value_parser=clap::value_parser!(u64).range(5..=86400))]
    max_backoff: u64,
}
impl Watch {
    fn unit(&self) -> String {
        use std::fmt::Write;
        let mut name = String::from("claudecat-inbox-");
        for b in self.session.bytes() {
            write!(name, "{b:02x}").unwrap()
        }
        format!("{name}.service")
    }
    fn check(&self, row: &Listed) -> Result<Scope, String> {
        if row.enabled != Some(true) {
            return Err("session disabled".into());
        }
        let scope = Scope::new(row, self.board.clone())?;
        if self.deliver {
            if !cfg!(target_os = "linux") {
                return Err("--deliver requires Linux".into());
            }
            let (board, to) =
                parse_wake_on(row.wake_on.as_deref().ok_or("--deliver requires wake_on")?)?;
            let names = exported_aib_name(&row.row().ok_or("invalid registration")?, &cmd::home()?)
                .ok_or("unknown launch aliases")?;
            if scope
                .reader
                .eq_ignore_ascii_case(crate::fleet_wake::ENSURE_READER)
                || to.split(',').any(|a| {
                    !names
                        .split(',')
                        .any(|name| a.eq_ignore_ascii_case(name.trim()))
                })
            {
                return Err(
                    "delivery requires the registered reader and all wake_on names in AIB_NAME"
                        .into(),
                );
            }
            if scope.board.as_ref() != Some(&board) {
                return Err("--board must match wake_on for delivery".into());
            }
        }
        Ok(scope)
    }
    fn service(&self, host: &str) -> Result<(), String> {
        let unit = self.unit();
        // a Mac has none, nor has every Linux; not the same as a service that cannot be told
        let supported = std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|d| d.join("systemctl").is_file())
        });
        if !supported {
            let why = "not supported on this machine: it has no systemd (a Mac never has); run `fleet inbox watch` in the foreground";
            if !self.status {
                return Err(format!("--start and --stop are {why}"));
            }
            eprintln!("fleet inbox watch: the background service is {why}");
        }
        let lock = cache(&self.session).with_extension("lock");
        let busy = match crate::fleet_ensure::take_lock_that_is(&lock) {
            Ok(guard) => guard.is_none(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.to_string()),
        };
        if self.status {
            let service = std::process::Command::new("systemctl")
                .args(["--user", "is-active", &unit])
                .output()
                .ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| {
                    matches!(
                        s.as_str(),
                        "active" | "inactive" | "failed" | "activating" | "deactivating"
                    )
                })
                .unwrap_or_else(|| if supported { "unknown" } else { "unsupported" }.into());
            return output(
                &serde_json::json!({"unit":unit,"running":busy,"service":service,"last":observed(host,&self.session)}),
            );
        }
        let mut command = if self.stop {
            let mut c = std::process::Command::new("systemctl");
            c.args(["--user", "stop", &unit]);
            c
        } else {
            if busy {
                return Err("watch already running for session".into());
            }
            self.check(lookup(&rows()?, host, &self.session)?)?;
            let mut c = std::process::Command::new("systemd-run");
            c.args([
                "--user",
                "--collect",
                "--service-type=exec",
                "--property=Restart=on-failure",
                "--property=RestartSec=30s",
                "--unit",
                &unit,
            ])
            .arg(std::env::current_exe().map_err(|e| e.to_string())?)
            .args([
                "fleet",
                "inbox",
                "watch",
                "--session",
                &self.session,
                "--interval",
                &self.interval.to_string(),
                "--max-backoff",
                &self.max_backoff.to_string(),
            ]);
            if let Some(b) = &self.board {
                c.args(["--board", b]);
            }
            if self.deliver {
                c.arg("--deliver");
            }
            c
        };
        if command.status().is_ok_and(|s| s.success()) {
            Ok(())
        } else {
            Err("systemd user service unavailable or command failed. Use foreground watch and existing patrol without systemd".into())
        }
    }
    fn run(self, host: &str) -> Result<(), String> {
        if !safe_name(&self.session) {
            return Err("invalid session".into());
        }
        if self.start || self.stop || self.status {
            return self.service(host);
        }
        watch(host, &self)
    }
}

/// The program file this process was started from. An install puts another file in its place,
/// while a process that runs goes on with the old one.
struct Program {
    path: PathBuf,
    file: (u64, u64),
}
impl Program {
    fn running() -> Option<Self> {
        let path = std::env::current_exe().ok()?;
        let file = Self::file(&path)?;
        Some(Self { path, file })
    }
    fn file(path: &Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    /// Goes on as the program that was installed since, with the same arguments and pid. Returns
    /// where there is none, or where it cannot be run: the next round tries again.
    fn renew(&self) {
        use std::os::unix::process::CommandExt;
        if Self::file(&self.path).is_none_or(|now| now == self.file) {
            return;
        }
        eprintln!("claudecat was replaced, going on as the installed one");
        let e = std::process::Command::new(&self.path)
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!("cannot run the installed claudecat, going on as before: {e}");
    }
}

fn watch(host: &str, args: &Watch) -> Result<(), String> {
    let program = Program::running();
    let session = args.session.as_str();
    let (once, interval, max_backoff) = (args.once, args.interval, args.max_backoff);
    let path = cache(session);
    fs::create_dir_all(data_dir::data_dir()).map_err(|e| e.to_string())?;
    let _lock = crate::fleet_ensure::take_lock(&path.with_extension("lock"))
        .map_err(|e| e.to_string())?
        .ok_or("watch already running for session")?;
    let mut delay = interval;
    let listen_every = interval.min(LISTEN_EVERY);
    let mut last_start: Option<Instant> = None;
    loop {
        if let Some(prev) = last_start {
            if let Some(left) = MIN_ROUND.checked_sub(prev.elapsed()) {
                std::thread::sleep(left);
            }
        }
        last_start = Some(Instant::now());
        // between two rounds all is stored and nothing is being typed; the lock is given up by
        // the exec and taken again
        if let Some(program) = &program {
            program.renew();
        }
        let rows = match rows() {
            Ok(v) => v,
            Err(_) if !once => {
                delay = delay.saturating_mul(2).min(max_backoff.max(interval));
                eprintln!("registration unavailable, retry in {delay}s");
                std::thread::sleep(Duration::from_secs(delay));
                continue;
            }
            Err(e) => return Err(e),
        };
        let row = lookup(&rows, host, session)?;
        let scope = args.check(row)?;
        let registration = row.updated_at.clone().ok_or("unknown registration")?;
        let target = row.row().and_then(|r| {
            route::local(&r, route::Mode::Inspect, false)
                .ok()?
                .target
                .as_ref()
                .map(label)
        });
        // The stored ids belong to the scope, not to the registration: the cursor has passed
        // them, so a `sessions set` that leaves the names alone must not drop them.
        let prior = cached(&scope);
        let prior_boards = prior.as_ref().and_then(|o| o.boards.clone());
        let mut backfilled = prior.as_ref().is_some_and(|o| o.backfilled);
        let prior = prior.filter(|o| o.registration == registration);
        let prior_success = prior.as_ref().and_then(|o| o.success);
        let prior_error = prior.as_ref().and_then(|o| o.error.clone());
        let mut working: Vec<Board> = prior_boards.clone().unwrap_or_default();
        // Catch up on the receipt-free stream before polling pending: the
        // first wait also writes the cursor baseline before anything is read.
        // A page's hits are persisted before its cursor is committed, so a
        // stop in between replays them at least once (merged by id above).
        // A stream failure never stops the pending poll below.
        let cursor = cursor_path(&scope);
        cleanup_stale_cursors(session, &cursor);
        let mut stream: Option<String> = None;
        let mut stream_failed = false;
        if fs::symlink_metadata(&cursor).is_ok_and(|m| !m.is_file()) {
            stream = Some("unavailable".into());
            stream_failed = true;
        }
        // a cursor that is about to be made starts at the latest message
        backfilled &= cursor.exists();
        for _ in 0..CATCHUP_PAGES {
            if stream_failed {
                break;
            }
            match scope.wait(&cursor, 1, listen_every) {
                WaitOutcome::Unsupported => {
                    stream = Some("unsupported".into());
                    stream_failed = true;
                }
                WaitOutcome::Unavailable => {
                    stream = Some("unavailable".into());
                    stream_failed = true;
                }
                WaitOutcome::Page(page) => {
                    stream = Some("ok".into());
                    tighten_cursor(&cursor);
                    if page.hits.is_empty() {
                        if !page.truncated_more {
                            break;
                        }
                        continue;
                    }
                    merge_hits(&mut working, &page.hits);
                    let checked = crate::gate::unix_now();
                    let intermediate = Observation {
                        deliver: args.deliver,
                        registration: registration.clone(),
                        target: target.clone(),
                        scope: scope.clone(),
                        checked,
                        success: prior_success,
                        deadline: checked + delay * 2 + 60,
                        once,
                        error: prior_error.clone(),
                        boards: Some(working.clone()),
                        stream: Some("ok".into()),
                        backfilled,
                    };
                    persist_observation(&path, &intermediate)?;
                    if cursor_content(&page, &scope)
                        .and_then(|c| commit_cursor(&cursor, &c))
                        .is_err()
                    {
                        stream = Some("unavailable".into());
                        stream_failed = true;
                        break;
                    }
                }
            }
        }
        let result = scope.pending();
        let now = crate::gate::unix_now();
        let (success, boards, error) = match result {
            Ok(mut boards) => {
                // before the marker is stored: a stop in between does it again
                if !backfilled {
                    backfilled = start_cursor(&cursor, &scope, &boards).is_ok();
                    if !backfilled {
                        stream = Some("unavailable".into());
                        stream_failed = true;
                        let _ = fs::remove_file(&cursor);
                    }
                }
                retain_incomplete(&mut boards, &working);
                delay = interval;
                (Some(now), Some(boards), None)
            }
            Err(e) => {
                delay = delay.saturating_mul(2).min(max_backoff.max(interval));
                (
                    prior_success,
                    if working.is_empty() {
                        prior_boards
                    } else {
                        Some(working)
                    },
                    Some(e),
                )
            }
        };
        let mut obs = Observation {
            deliver: args.deliver,
            registration,
            target,
            scope,
            checked: now,
            success,
            deadline: now + delay * 2 + 60,
            once,
            error,
            boards,
            stream: stream.clone(),
            backfilled,
        };
        persist_observation(&path, &obs)?;
        // A failed poll can retain old IDs for diagnosis, never for input.
        // The observation must be durable before touching ensure's cursor.
        if obs.deliver && obs.error.is_none() {
            if let Some(b) = obs.boards.as_deref().and_then(|v| v.first()) {
                let oldest = b.pending.iter().map(|p| p.id).min();
                if let (Some(r), Some(oldest)) = (row.row(), oldest) {
                    if !crate::fleet_ensure::deliver_inbox(&r, b.receipt, oldest) {
                        eprintln!("delivery deferred to a later poll or patrol");
                    }
                }
            }
        }
        if once {
            output(&obs)?;
            return obs.error.map_or(Ok(()), Err);
        }
        if let Some(e) = &obs.error {
            eprintln!("{session} {e}, retry in {delay}s")
        }
        if stream_failed {
            std::thread::sleep(Duration::from_secs(delay));
            continue;
        }
        // Listen instead of sleeping: a hit is persisted and its cursor
        // committed at once, then the next round catches up and polls. A
        // stream failure here is recorded, then the rest is slept plainly.
        let listen_deadline = Instant::now() + Duration::from_secs(delay);
        let mut listen_boards: Vec<Board> = obs.boards.clone().unwrap_or_default();
        while Instant::now() < listen_deadline {
            let remaining = listen_deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.as_secs().clamp(1, 300);
            let outcome = obs.scope.wait(&cursor, call_timeout, listen_every);
            let failed_label = match &outcome {
                WaitOutcome::Unsupported => Some("unsupported"),
                WaitOutcome::Unavailable => Some("unavailable"),
                WaitOutcome::Page(_) => None,
            };
            match outcome {
                WaitOutcome::Page(page) => {
                    obs.stream = Some("ok".into());
                    tighten_cursor(&cursor);
                    if page.hits.is_empty() {
                        if page.truncated_more {
                            break;
                        }
                        continue;
                    }
                    merge_hits(&mut listen_boards, &page.hits);
                    obs.boards = Some(listen_boards.clone());
                    obs.checked = crate::gate::unix_now();
                    obs.deadline = obs.checked + delay * 2 + 60;
                    persist_observation(&path, &obs)?;
                    if cursor_content(&page, &obs.scope)
                        .and_then(|c| commit_cursor(&cursor, &c))
                        .is_err()
                    {
                        obs.stream = Some("unavailable".into());
                        let _ = persist_observation(&path, &obs);
                    }
                    break;
                }
                WaitOutcome::Unsupported | WaitOutcome::Unavailable => {
                    obs.stream = Some(failed_label.unwrap_or("unavailable").into());
                    obs.checked = crate::gate::unix_now();
                    obs.deadline = obs.checked + delay * 2 + 60;
                    let _ = persist_observation(&path, &obs);
                    let left = listen_deadline.saturating_duration_since(Instant::now());
                    if !left.is_zero() {
                        std::thread::sleep(left);
                    }
                    break;
                }
            }
        }
    }
}

/// Where the patrol's cursor stands to the unread mail known of a session: `no-ensure` (it has not
/// run in this boot), `unseen` (it has not seen the board), `history` (its first sight took all of
/// it for history), `history-part` (only the older part, and some is still to be woken for),
/// `passed` (all dealt with, and nobody can say how), `passed-part` (the same, the older part as
/// history), `ahead` (some is still to be woken for, and none is history), `unconfirmed` (there
/// are only ids no poll has confirmed) or `unknown`.
fn patrol_cursor(session: &str, boards: &[Board]) -> &'static str {
    if !confirmed(boards) {
        return "unconfirmed";
    }
    let kept = match crate::fleet_ensure::kept_board(session) {
        Err(_) => return "unknown",
        Ok(None) => return "no-ensure",
        Ok(Some(kept)) => kept,
    };
    let Some((kept, oldest, newest)) = kept.and_then(|k| {
        let ids = &boards.iter().find(|b| b.board == k.board)?.pending;
        let ids = ids.iter().filter(|p| !p.unconfirmed).map(|p| p.id);
        Some((k, ids.clone().min()?, ids.max()?))
    }) else {
        return "unseen";
    };
    let seen = kept.first_sight.unwrap_or(0);
    if newest <= seen {
        "history"
    } else if newest <= kept.cursor {
        if oldest <= seen {
            "passed-part"
        } else {
            "passed"
        }
    } else if oldest <= seen {
        "history-part"
    } else {
        "ahead"
    }
}
/// Whether a poll that succeeded has confirmed any of the ids as unread.
fn confirmed(boards: &[Board]) -> bool {
    let mut ids = boards.iter().flat_map(|b| &b.pending);
    ids.any(|p| !p.unconfirmed)
}
/// Why unread mail known on `board` (`None` is every board) will not be delivered: `None` where no
/// reason was found, which promises nothing, and `unknown` where it cannot be told. (`stale`, where
/// the mail may have been read since it was seen, is for the caller to say.) `target` is
/// `None` where that cannot be told, `watched` whether a delivering watcher runs, `patrolled`
/// whether the patrol has read the board of late.
fn undelivered(
    row: &Listed,
    board: Option<&str>,
    target: Option<bool>,
    watched: bool,
    cursor: &str,
    patrolled: bool,
) -> Option<&'static str> {
    if row.state != "ok" {
        return Some("unknown");
    }
    if row.enabled != Some(true) {
        return Some("disabled");
    }
    let Some((wake, _)) = row.wake_on.as_deref().and_then(|w| parse_wake_on(w).ok()) else {
        return Some("no-wake-on");
    };
    if board.is_some_and(|b| b != wake) {
        return Some("other-board");
    }
    match (target, cursor) {
        (Some(false), _) => Some("no-target"),
        (None, _) => Some("unknown"),
        (_, "passed") => Some("passed"),
        (_, "no-ensure") if watched => Some("no-ensure"),
        // a delivering watcher goes back for it
        (_, "unseen" | "history" | "history-part" | "passed-part") if watched => None,
        (_, "passed-part") => Some("passed"),
        (_, "history-part") => Some("history-part"),
        (_, "no-ensure" | "unseen" | "history") => Some("history"),
        (_, "ahead") if watched || patrolled => None,
        _ => Some("unknown"),
    }
}
fn undelivered_text(reason: &str) -> String {
    let why = match reason {
        "disabled" => "session 已停用",
        "no-wake-on" => "沒有設定 wake_on，監聽和巡檢都不會投遞",
        "other-board" => "不是 wake_on 的板",
        "no-target" => "目前找不到可投遞的視窗",
        "no-ensure" => "本次開機還沒執行過 fleet ensure",
        "history" => "巡檢第一次看板時會把既有訊息當成歷史，也沒有監聽以 --deliver 執行",
        "passed" => return "有未讀但目前不會再叫：巡檢的游標已經越過，先前可能叫過".into(),
        "history-part" => {
            return "有未讀，其中較舊的不會投遞：巡檢第一次看板時把它當成歷史，也沒有監聽以 --deliver 執行".into()
        }
        "stale" => return "上次查到時有未讀，之後查詢失敗或過期，現在是否仍未讀不明".into(),
        _ => return "有未讀，是否會投遞不明".into(),
    };
    format!("有未讀但不會投遞：{why}")
}
/// How old a report may be and still count, in seconds.
fn report_limit() -> u64 {
    select("SELECT value FROM claudecat_fleet_settings WHERE key='report_stale_min'")
        .ok()
        .and_then(|r| {
            crate::fleet_settings::parse_report_stale_min(r.first()?[0]["value"].as_str()?)
        })
        .unwrap_or(crate::fleet_settings::DEFAULT_REPORT_STALE_MIN)
        .saturating_mul(60)
}

fn mode(row: &Listed) -> &'static str {
    if row.state != "ok" {
        "invalid"
    } else if row.enabled == Some(false) {
        "disabled"
    } else if row.wake_on.is_none() {
        "manual-only"
    } else {
        "ensure"
    }
}
#[derive(Serialize, Deserialize, Default)]
struct Report {
    host: String,
    session: String,
    window: Option<String>,
    launcher: Option<String>,
    mode: String,
    wake_on: Option<String>,
    route: Option<route::Route>,
    scope: Option<Scope>,
    missing_aliases: Vec<String>,
    squad: Option<String>,
    flagship: Option<String>,
    patrol: Option<Vec<String>>,
    watch: String,
    last_success: Option<String>,
    watch_last_success: Option<String>,
    board_read: Option<ReadHealth>,
    pending_error: Option<String>,
    boards: Option<Vec<Board>>,
    stream: Option<String>,
    /// Why unread mail that is known will not be delivered (`undelivered`).
    #[serde(default)]
    undelivered: Option<String>,
    findings: Vec<String>,
}
impl Report {
    fn show(&self) {
        let val = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
        println!(
            "{}/{}  launch={}/{}  mode={}  wake_on={}  watch={}  watch_last_success={}  last_success={}",
            self.host,
            self.session,
            val(&self.window),
            val(&self.launcher),
            self.mode,
            val(&self.wake_on),
            self.watch,
            val(&self.watch_last_success),
            val(&self.last_success)
        );
        if let Some(c) = &self.board_read {
            println!(
                "board_read={} last_ok={} failed={}",
                c.board,
                c.success.map_or("?".into(), crate::fleet::rfc3339_utc),
                c.failed
            );
        }
        if let Some(stream) = &self.stream {
            println!("stream={stream}")
        }
        if let Some(r) = &self.route {
            println!("delivery={}", r.reason);
            show_route(r)
        }
        if let Some(s) = &self.scope {
            println!(
                "reader={} to={} board={}",
                s.reader,
                s.to.join(","),
                s.board.as_deref().unwrap_or("all")
            )
        }
        println!(
            "squad={} flagship={} patrol={}",
            val(&self.squad),
            val(&self.flagship),
            self.patrol
                .as_ref()
                .map(|v| v.join(","))
                .unwrap_or_else(|| "unknown".into())
        );
        for b in self.boards.iter().flatten() {
            println!(
                "{} pending={} no_receipt={} truncated={}",
                b.board,
                b.pending.len(),
                b.no_receipt,
                b.truncated
            )
        }
        if let Some(reason) = &self.undelivered {
            println!("{}", undelivered_text(reason))
        }
        for f in &self.findings {
            println!("- {f}")
        }
    }
}
/// The report of another host's doctor. A build from before `undelivered` says nothing of
/// delivery, which is not the same as having found no reason against it.
fn remote_report(raw: &str) -> Result<Report, String> {
    let bad = |_| "remote doctor unavailable or incompatible";
    let raw: serde_json::Value = serde_json::from_str(raw).map_err(bad)?;
    let old = raw.get("undelivered").is_none();
    let mut report: Report = serde_json::from_value(raw).map_err(bad)?;
    if old
        && report
            .boards
            .iter()
            .flatten()
            .any(|b| !b.pending.is_empty())
    {
        report.undelivered = Some("unknown".into());
    }
    Ok(report)
}
fn diagnose(
    rows: &[Listed],
    host: &str,
    session: &str,
    board: Option<String>,
) -> Result<Report, String> {
    let mut d = Report {
        host: host.into(),
        session: session.into(),
        watch: "unknown".into(),
        ..Default::default()
    };
    let Ok(row) = lookup(rows, host, session) else {
        d.mode = "unconfigured".into();
        d.findings
            .push("Check fleet sessions --json and the host/session spelling".into());
        return Ok(d);
    };
    d.window = row.window.clone();
    d.launcher = row.launcher.clone();
    d.mode = mode(row).into();
    d.wake_on = row.wake_on.clone();
    d.squad = row.squad.clone();
    d.patrol = select(crate::fleet_patrol::SELECT_PATROL_SQL)
        .ok()
        .map(|p| {
            p.iter()
                .map(crate::fleet_patrol::read_patrol_row)
                .map(|r| {
                    format!(
                        "{}@{} {} effective_age={}",
                        r.role,
                        r.host,
                        r.state,
                        r.effective_age.map_or("?".into(), |s| format!("{s}s"))
                    )
                })
                .collect()
        });
    if row.squad.is_none() {
        d.findings.push(
            "No squad: squad escalation unavailable. Direct delivery still works when configured"
                .into(),
        )
    } else {
        d.flagship = rows
            .iter()
            .find(|r| {
                r.squad == row.squad && r.flagship && r.enabled == Some(true) && r.state == "ok"
            })
            .map(|r| format!("{}/{}", r.host, r.session));
        if d.flagship.is_none() {
            d.findings.push("No enabled flagship in squad".into())
        }
    }
    match d.mode.as_str() {
        "manual-only" => d.findings.push(format!(
            "No wake_on. Use fleet inbox --session {session} or review the complete registration before enabling board wake"
        )),
        "disabled" => d.findings.push("Session disabled. Check whether this was intentional".into()),
        "invalid" => {
            d.findings.push("Review invalid row in fleet sessions --json".into());
            return Ok(d)
        }
        _ => {}
    }
    let r = row.row().ok_or("invalid registration")?;
    let found = route::local(&r, route::Mode::Inspect, false);
    let has_target = has_target(&found);
    match found {
        Ok(route) => {
            if route.target.is_none() {
                d.findings.push(format!(
                    "{}: preview fleet inbox target --session {session} --pane %ID before --apply",
                    route.reason
                ))
            }
            d.route = Some(route)
        }
        Err(e) => d.findings.push(format!(
            "{e}. Check tmux list-panes -s and the registered directory"
        )),
    }
    let scope = Scope::new(row, board)?;
    let aliases = std::env::var("AIB_NAME").unwrap_or_default();
    if aliases.is_empty() {
        d.findings
            .push("Caller aliases unknown. Verify AIB_NAME in the working pane".into())
    } else {
        d.missing_aliases = scope
            .to
            .iter()
            .filter(|n| !aliases.split(',').any(|a| a.trim().eq_ignore_ascii_case(n)))
            .cloned()
            .collect();
        if !d.missing_aliases.is_empty() {
            d.findings.push(format!("Caller missing aliases {}. For a new Codex use fleet inbox --session {session} --codex",d.missing_aliases.join(",")))
        }
    }
    if let Some((_, to)) = r.wake_on.as_deref().and_then(|v| parse_wake_on(v).ok()) {
        let names = exported_aib_name(&r, &cmd::home()?).unwrap_or_default();
        if to
            .split(',')
            .any(|a| !names.split(',').any(|n| a.eq_ignore_ascii_case(n.trim())))
        {
            d.findings.push("wake_on includes names missing from the launch aliases. Verify AIB_NAME before relying on receipt-based reminders".into());
        }
    }
    let obs = cached(&scope).filter(|o| row.updated_at.as_ref() == Some(&o.registration));
    d.stream = obs.as_ref().and_then(|o| o.stream.clone());
    d.watch = health(obs.as_ref(), crate::gate::unix_now()).into();
    if matches!(d.watch.as_str(), "lost" | "degraded" | "stale") {
        d.findings.push(format!(
            "Check fleet inbox watch --session {session} --once"
        ))
    }
    d.watch_last_success = obs
        .as_ref()
        .and_then(|o| o.success)
        .map(crate::fleet::rfc3339_utc);
    d.board_read = observed(host, session)
        .and_then(|p| p.board_read)
        .filter(|c| {
            Some(&c.registration) == row.updated_at.as_ref()
                && scope.board.as_ref().is_none_or(|b| b == &c.board)
        });
    d.last_success = d.watch_last_success.clone().max(
        d.board_read
            .as_ref()
            .and_then(|c| c.success)
            .map(crate::fleet::rfc3339_utc),
    );
    match scope.pending() {
        Ok(boards) => {
            for b in &boards {
                if b.no_receipt {
                    d.findings.push(format!(
                        "{} no-receipt. Verify reader {} before establishing a baseline",
                        b.board, scope.reader
                    ))
                }
                if b.truncated {
                    d.findings.push(format!(
                        "{} truncated. Review remaining pages with the same reader",
                        b.board
                    ))
                }
            }
            d.last_success = Some(cmd::now());
            d.boards = Some(boards)
        }
        Err(e) => {
            d.findings.push(format!(
                "{e}. Verify llm4cc board pending access for this reader"
            ));
            d.pending_error = Some(e);
        }
    }
    // with the ids only the watcher knows, where this reply is not the whole
    let mut known = d.boards.clone().unwrap_or_default();
    let stored = obs.as_ref().and_then(|o| o.boards.as_deref());
    retain_incomplete(&mut known, stored.unwrap_or_default());
    known.retain(|b| !b.pending.is_empty());
    let reason = if d.pending_error.is_some() {
        // what was unread may have been read since
        stored.is_some_and(confirmed).then_some("stale")
    } else if known.is_empty() {
        None
    } else {
        let now = crate::gate::unix_now();
        undelivered(
            row,
            scope.board.as_deref(),
            has_target,
            // a one-shot has ended, whatever came of it
            obs.as_ref().is_some_and(|o| o.deliver && !o.once)
                && matches!(d.watch.as_str(), "polling" | "degraded"),
            patrol_cursor(session, &known),
            patrolled(d.board_read.as_ref(), now, report_limit()),
        )
    };
    d.undelivered = reason.map(str::to_owned);
    d.scope = Some(scope);
    Ok(d)
}

/// Whether a session has a target for its wakes, `None` where that cannot be told.
fn has_target(found: &Result<route::Route, String>) -> Option<bool> {
    match found {
        Ok(r) => Some(r.target.is_some()),
        Err(e) => (e == route::NO_SESSION).then_some(false),
    }
}
/// The patrol has read the board within `limit`. It reads it only while the session is idle, so
/// an older read does not say that it stopped.
fn patrolled(read: Option<&ReadHealth>, now: u64, limit: u64) -> bool {
    read.is_some_and(|c| !c.failed && now.saturating_sub(c.checked) <= limit)
}

/// The only part of a local observation included in a fleet snapshot.
/// Exclude addresses, process paths, tmux window titles and message bodies.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Pulse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    board_read: Option<ReadHealth>,
    #[serde(default)]
    deliver: bool,
    pub(crate) registration: String,
    board: Option<String>,
    checked: u64,
    deadline: u64,
    once: bool,
    success: Option<u64>,
    error: Option<String>,
    target: Option<String>,
    unread: Option<usize>,
    oldest: Option<(String, Item)>,
    no_receipt: bool,
    truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream: Option<String>,
    /// `patrol_cursor`, where unread mail is known. Absent from builds before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    patrol_cursor: Option<String>,
}
impl Pulse {
    fn valid(&self) -> bool {
        crate::fleet_view::parse_rfc3339_utc(&self.registration).is_some()
            && self.board.as_deref().is_none_or(safe_name)
            && self.oldest.as_ref().is_none_or(|(b, _)| safe_name(b))
            && self.target.as_deref().is_none_or(valid_target)
            && self.board_read.as_ref().is_none_or(|c| {
                c.registration == self.registration
                    && safe_name(&c.board)
                    && c.target.as_deref().is_none_or(valid_target)
                    && c.success.is_none_or(|s| s <= c.checked)
            })
            && self.error.as_deref().is_none_or(|e| {
                matches!(
                    e,
                    "permission-denied"
                        | "pending-unavailable"
                        | "unsupported-pending"
                        | "scope-mismatch"
                        | "board-mismatch"
                )
            })
            && self
                .stream
                .as_deref()
                .is_none_or(|s| matches!(s, "ok" | "unsupported" | "unavailable"))
            && self.success.is_none_or(|s| s <= self.checked)
            && self.deadline >= self.checked
            && self.deadline - self.checked <= 172860
    }
}
/// Only metadata from a board read, independent of the foreground poller.
/// Never use an ensure cursor as a user receipt or unread count.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReadHealth {
    registration: String,
    board: String,
    checked: u64,
    success: Option<u64>,
    failed: bool,
    target: Option<String>,
}

/// The largest file `read_file` takes, over a million stored ids.
const FILE_MAX: u64 = 64 * 1024 * 1024;

pub(super) fn read_file<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Option<T> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    serde_json::from_reader(std::io::BufReader::new(f.take(FILE_MAX))).ok()
}

pub(crate) fn board_check(
    dir: &std::path::Path,
    row: &crate::fleet_sessions::SessionRow,
    board: &str,
    now: u64,
    failed: bool,
) {
    if !safe_name(&row.session) || !safe_name(board) {
        return;
    }
    let file = dir.join(format!("inbox-check-{}.json", row.session));
    let success = if failed {
        read_file::<ReadHealth>(&file)
            .filter(|v| v.registration == row.updated_at && v.board == board)
            .and_then(|v| v.success)
    } else {
        Some(now)
    };
    let check = ReadHealth {
        board: board.into(),
        registration: row.updated_at.clone(),
        checked: now,
        success,
        failed,
        target: route::bound_label(dir, row),
    };
    if let Ok(text) = serde_json::to_string(&check) {
        let _ = data_dir::write_atomic(&file, &text);
    }
}

fn observed(host: &str, session: &str) -> Option<Pulse> {
    if !safe_name(session) {
        return None;
    }
    let mut watch = watch_pulse(host, session);
    let path = data_dir::data_dir().join(format!("inbox-check-{session}.json"));
    if let Some(c) = read_file::<ReadHealth>(&path) {
        if watch
            .as_ref()
            .is_some_and(|w| w.registration != c.registration && w.checked > c.checked)
        {
            return watch;
        }
        if watch
            .as_ref()
            .is_none_or(|w| w.registration != c.registration)
        {
            watch = Some(Pulse {
                registration: c.registration.clone(),
                board: Some(c.board.clone()),
                ..Pulse::default()
            });
        }
        if let Some(w) = watch.as_mut() {
            w.board_read = Some(c)
        }
    }
    watch.filter(Pulse::valid)
}
fn valid_target(t: &str) -> bool {
    t.split_once('/').is_some_and(|(pane, p)| {
        matches!(p, "claude" | "codex")
            && pane
                .strip_prefix('%')
                .is_some_and(|n| n.parse::<u32>().is_ok())
    })
}

fn watch_pulse(host: &str, session: &str) -> Option<Pulse> {
    let o: Observation = read_file(&cache(session))?;
    if o.scope.host != host || o.scope.session != session {
        return None;
    }
    let boards = o.boards.as_deref();
    let no_receipt = boards.is_some_and(|bs| bs.iter().any(|b| b.no_receipt));
    let truncated = boards.is_some_and(|bs| bs.iter().any(|b| b.truncated));
    let oldest = boards
        .into_iter()
        .flatten()
        .flat_map(|b| b.pending.iter().map(move |p| (&b.board, p)))
        .min_by_key(|(_, p)| p.created_at)
        .map(|(b, p)| {
            let unconfirmed = false; // `patrol_cursor` says it of them all
            (
                b.clone(),
                Item {
                    unconfirmed,
                    ..p.clone()
                },
            )
        });
    let patrol_cursor = oldest
        .as_ref()
        .map(|_| patrol_cursor(session, boards.unwrap_or_default()).to_owned());
    let pulse = Pulse {
        board_read: None,
        deliver: o.deliver,
        registration: o.registration,
        board: o.scope.board,
        checked: o.checked,
        deadline: o.deadline,
        once: o.once,
        success: o.success,
        error: o.error,
        target: o.target,
        unread: boards
            .filter(|_| !no_receipt && !truncated)
            .map(|bs| bs.iter().map(|b| b.pending.len()).sum()),
        oldest,
        no_receipt,
        truncated,
        stream: o.stream,
        patrol_cursor,
    };
    pulse.valid().then_some(pulse)
}

pub(crate) fn snapshot(
    host: &str,
    rows: &[crate::fleet_ensure::DesiredSession],
) -> std::collections::BTreeMap<String, Pulse> {
    rows.iter()
        .filter(|r| r.enabled)
        .take(64)
        .filter_map(|r| Some((r.session.clone(), observed(host, &r.session)?)))
        .collect()
}
fn label(t: &route::Target) -> String {
    format!("{}/{}", t.pane, t.program)
}
fn status(me: &str, host: Option<String>, squad: Option<String>, json: bool) -> Result<(), String> {
    let rows = rows()?;
    let snapshots=select("SELECT host, updated_at, CASE WHEN json_valid(payload) THEN json_extract(payload,'$.inbox') END FROM claudecat_fleet").unwrap_or_default();
    let limit = report_limit();
    let asleep = select("SELECT host FROM claudecat_fleet_host_meta").ok();
    let now = crate::gate::unix_now();
    let mut result = vec![];
    let shown: Vec<&Listed> = rows
        .iter()
        .filter(|r| {
            host.as_ref().is_none_or(|h| h == &r.host) && (squad.is_none() || r.squad == squad)
        })
        .collect();
    let work = Work::read(&rows, &shown, now, limit);
    if !json {
        println!(
            "HOST/SESSION  TARGET  MODE  WATCH  LAST_OK  UNREAD  ACCEPT  DOING  OVERDUE  ESCALATED  OLDEST  ERROR  SLEEP  SNAPSHOT  STEP"
        )
    }
    for r in shown {
        let snap = snapshots.iter().find(|s| s[0]["value"] == r.host);
        let freshness = snap
            .and_then(|s| crate::fleet_view::parse_rfc3339_utc(s[1]["value"].as_str()?))
            .map(|stamp| {
                if stamp > now + 60 || now.saturating_sub(stamp) > limit {
                    "stale"
                } else {
                    "recent"
                }
            });
        let sleeping = asleep
            .as_ref()
            .map(|a| a.iter().any(|s| s[0]["value"] == r.host));
        let local = r.host == me && safe_name(&r.session);
        let obs = if local {
            observed(me, &r.session)
        } else {
            snap.and_then(|s| {
                let all: serde_json::Value = serde_json::from_str(s[2]["value"].as_str()?).ok()?;
                serde_json::from_value::<Pulse>(all.get(&r.session)?.clone()).ok()
            })
        }
        .filter(|p| p.valid() && Some(&p.registration) == r.updated_at.as_ref());
        let p = obs.as_ref();
        let read = p.and_then(|v| v.board_read.as_ref());
        let watch = p.filter(|v| v.checked > 0).map_or("unknown", |v| {
            state(v.checked, v.deadline, v.once, v.error.is_some(), now)
        });
        let current = freshness == Some("recent")
            && sleeping == Some(false)
            && matches!(watch, "once" | "polling")
            && r.enabled == Some(true);
        let found = r
            .row()
            .filter(|_| local)
            .map(|row| route::local(&row, route::Mode::Inspect, false));
        let target = if local {
            found
                .as_ref()
                .and_then(|f| f.as_ref().ok()?.target.as_ref().map(label))
        } else {
            p.filter(|_| current)
                .and_then(|p| p.target.clone())
                .or_else(|| {
                    read.filter(|c| {
                        freshness == Some("recent")
                            && sleeping == Some(false)
                            && now.saturating_sub(c.checked) <= limit
                    })
                    .and_then(|c| c.target.clone())
                })
        };
        let unread = p
            .filter(|p| current && !p.no_receipt && !p.truncated && p.success.is_some())
            .and_then(|p| p.unread);
        let oldest = p.and_then(|p| p.oldest.as_ref());
        let known =
            p.filter(|p| p.oldest.is_some() && p.patrol_cursor.as_deref() != Some("unconfirmed"));
        // a poll too old to count, or that failed, does not say that the mail is still unread;
        // `checked` goes on with the stream, so the poll is held to the same time by its own
        let seen_now = matches!(watch, "once" | "polling")
            && (local || freshness == Some("recent") && sleeping == Some(false))
            && p.is_some_and(|p| {
                p.success
                    .is_some_and(|s| s + (p.deadline - p.checked) >= now)
            });
        let blocked = known.and_then(|p| {
            if !seen_now {
                return Some("stale");
            }
            undelivered(
                r,
                p.board.as_deref(),
                if local {
                    found.as_ref().and_then(has_target)
                } else {
                    Some(target.is_some())
                },
                p.deliver && watch == "polling",
                p.patrol_cursor.as_deref().unwrap_or("unknown"),
                patrolled(read, now, limit),
            )
        });
        let last = p
            .and_then(|p| p.success)
            .max(read.and_then(|c| c.success))
            .map(crate::fleet::rfc3339_utc);
        let error = p
            .and_then(|p| p.error.as_deref())
            .or_else(|| read.filter(|c| c.failed).map(|_| "board-read-failed"));
        let delivery = match watch {
            "polling" if p.is_some_and(|v| v.deliver) => "watch+ensure",
            "degraded" | "lost" if mode(r) == "ensure" => "patrol-fallback",
            _ => mode(r),
        };
        let w = work.of(r);
        let remote = !local;
        let fresh_success = p
            .and_then(|p| p.success)
            .max(read.and_then(|c| c.success))
            .is_some_and(|s| now.saturating_sub(s) <= limit);
        let step = if r.enabled == Some(false) {
            "disabled"
        } else if sleeping == Some(true) {
            "asleep"
        } else if remote && freshness.is_none() {
            "no-snapshot"
        } else if remote && freshness == Some("stale") {
            "stale-snapshot"
        } else if error.is_some() {
            "read-failed"
        } else if w.escalated.is_some_and(|n| n > 0) {
            "escalated"
        } else if w.overdue.is_some_and(|n| n > 0) {
            "overdue"
        } else if w.awaiting.is_some_and(|n| n > 0) {
            "awaiting"
        } else if w.in_progress.is_some_and(|n| n > 0) {
            "in-progress"
        } else if unread.is_some_and(|n| n > 0) {
            "unread"
        } else if p.is_some_and(|p| p.checked > 0 && p.no_receipt) {
            "no-receipt"
        } else if !fresh_success {
            "not-watching"
        } else if [unread, w.awaiting, w.in_progress, w.overdue, w.escalated].contains(&None) {
            "unknown"
        } else {
            "clear"
        };
        if !json {
            let count = |n: Option<usize>| n.map_or("?".into(), |n| n.to_string());
            let first = oldest.map_or("?".into(), |(b, msg)| {
                format!(
                    "{b}#{}@{}",
                    msg.id,
                    msg.created_at
                        .map_or("?".into(), |ms| crate::fleet::rfc3339_utc(ms / 1000))
                )
            });
            let line = format!(
                "{}/{}  {}  {}  {watch}  {}  {}  {}  {}  {}  {}  {first}  {}  {}  {}  {step}",
                r.host,
                r.session,
                target.as_deref().unwrap_or("?"),
                delivery,
                last.as_deref().unwrap_or("?"),
                count(unread),
                count(w.awaiting),
                count(w.in_progress),
                count(w.overdue),
                count(w.escalated),
                error.unwrap_or("-"),
                sleeping.map_or("?".into(), |v| v.to_string()),
                freshness.unwrap_or("?")
            );
            println!("{}", line.replace(char::is_control, "?"));
            if let Some(reason) = blocked {
                println!("  {}", undelivered_text(reason));
            } else if unread.is_none() && seen_now && known.is_some() {
                println!("  有未讀，總數不明");
            }
        }
        result.push(serde_json::json!({
            "host":r.host,"session":r.session,"squad":r.squad,"target":target,"mode":mode(r),
            "watch":watch,"delivery":delivery,"board_read":read,"last_success":last,"error":error,"unread":unread,"oldest":oldest,"undelivered":blocked,
            "board":p.and_then(|p|p.board.as_ref()),"no_receipt":p.filter(|p|p.checked>0).map(|p|p.no_receipt),"truncated":p.filter(|p|p.checked>0).map(|p|p.truncated),"stream":p.and_then(|p|p.stream.as_ref()),
            "awaiting_acceptance":w.awaiting,"in_progress":w.in_progress,"overdue":w.overdue,"escalated":w.escalated,
            "dispatch":w.dispatch,"dispatches":w.dispatches,"oldest_waiting":w.oldest_waiting,"step":step,
            "snapshot":freshness,"sleep_expected":sleeping
        }));
    }
    work.explain();
    if json {
        output(&result)?
    } else {
        println!("? unknown (no data or a source that cannot be read), never zero.")
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_pages_keep_unseen_ids_and_do_not_cross_boards() {
        let board = |board: &str, id| Board {
            receipt: None,
            board: board.into(),
            no_receipt: false,
            truncated: true,
            pending: vec![Item {
                id,
                created_at: None,
                unconfirmed: false,
            }],
        };
        let mut next = vec![board("work", 2), board("new", 1)];
        let prior = [board("work", 1), board("new", 1), board("elsewhere", 7)];
        retain_incomplete(&mut next, &prior);
        retain_incomplete(&mut next, &prior);
        assert_eq!(
            next[0].pending.iter().map(|p| p.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(next[1].pending.len(), 1);
        assert_eq!(next.len(), 2, "a board left out was read to its end");
    }

    #[test]
    fn a_broadcast_of_the_session_itself_is_not_unread_and_the_others_stay() {
        let mut scope = Scope {
            session: "alpha".into(),
            host: "gpu".into(),
            to: vec!["alpha".into(), "group".into()],
            reader: "alpha".into(),
            board: None,
        };
        let m = |id: u64, author: &str, to: &str| {
            serde_json::json!({"board": "work", "id": id, "author": author,
                "body": format!("To: {to}\nx"), "created_at": 1})
        };
        let all = [
            m(5, "alpha", "all"),
            m(6, "beta", "all"),
            m(7, "alpha", "all,group"),
        ];
        let bytes = |v: serde_json::Value| serde_json::to_vec(&v).unwrap();
        let boards = scope
            .decode(&bytes(
                serde_json::json!({"reader": "alpha", "to": scope.to, "boards": [
                {"board": "work", "receipt": 4, "no_receipt": false, "truncated": false, "pending": all}]}),
            ))
            .unwrap();
        let ids: Vec<u64> = boards[0].pending.iter().map(|p| p.id).collect();
        assert_eq!(ids, [6, 7]);
        let hits = |page: WaitPage| {
            // the cursor passes what was left out
            assert_eq!(page.cursors["work"], 7);
            page.hits.iter().map(|h| h.id).collect::<Vec<_>>()
        };
        let page = scope
            .decode_wait(&bytes(
                serde_json::json!({"cursors": {"work": 7}, "hits": all}),
            ))
            .unwrap();
        assert_eq!(hits(page), [6, 7]);
        scope.board = Some("work".into());
        let page = scope
            .decode_wait(&bytes(
                serde_json::json!({"board": "work", "cursor": 7, "messages": all}),
            ))
            .unwrap();
        assert_eq!(hits(page), [6, 7]);
    }

    #[test]
    fn inbox_restart_merges_large_pages_by_board_and_never_infers_a_receipt() {
        let scope = Scope {
            session: "alpha".into(),
            host: "gpu".into(),
            to: vec!["alpha".into()],
            reader: "alpha".into(),
            board: None,
        };
        let reply = |boards: serde_json::Value| {
            serde_json::to_vec(
                &serde_json::json!({"reader":"alpha","to":["alpha"],"boards":boards}),
            )
            .unwrap()
        };
        let pending: Vec<_> = (1..=425)
            .map(|id| serde_json::json!({"id":id,"body":"PRIVATE"}))
            .collect();
        let all=scope.decode(&reply(serde_json::json!([{"board":"work","receipt":0,"no_receipt":false,"truncated":false,"pending":pending}]))).unwrap();
        let checkpoint = serde_json::to_string(&all).unwrap();
        assert!(!checkpoint.contains("PRIVATE"));
        let mut prior: Vec<Board> = serde_json::from_str(&checkpoint).unwrap();
        // the last one the stream alone has told of
        prior[0].pending[424].unconfirmed = true;
        let mut next=scope.decode(&reply(serde_json::json!([
            {"board":"work","receipt":200,"no_receipt":false,"truncated":true,"pending":[{"id":201},{"id":426}]},
            {"board":"added","no_receipt":false,"truncated":false,"pending":[{"id":201}]}
        ]))).unwrap();
        retain_incomplete(&mut next, &prior);
        assert_eq!(next[0].pending.len(), 226);
        assert_eq!(next[0].pending[0].id, 201);
        // above the receipt of a poll that succeeded, for doctor as for the watcher
        assert!(next[0].pending.iter().all(|p| !p.unconfirmed));
        assert!(next[1].no_receipt);
        assert_eq!(next[1].pending.len(), 1);
        assert!(scope
            .decode(
                br#"{"reader":"alpha","to":["alpha"],"boards":[],"failed":[{"error":"PRIVATE"}]}"#
            )
            .is_err());
    }

    #[test]
    fn an_older_doctor_does_not_say_whether_unread_mail_is_delivered() {
        let mut d = Report {
            boards: Some(vec![Board {
                receipt: Some(0),
                board: "work".into(),
                no_receipt: false,
                truncated: false,
                pending: vec![Item {
                    id: 1,
                    created_at: None,
                    unconfirmed: false,
                }],
            }]),
            ..Default::default()
        };
        let read = |d: &Report, old: bool| {
            let mut v = serde_json::to_value(d).unwrap();
            if old {
                v.as_object_mut().unwrap().remove("undelivered");
            }
            remote_report(&v.to_string()).unwrap().undelivered
        };
        assert_eq!(read(&d, false), None, "it looked and found no reason");
        assert_eq!(read(&d, true).as_deref(), Some("unknown"));
        d.boards = Some(vec![]);
        assert_eq!(read(&d, true), None, "nothing unread");
    }

    #[test]
    fn an_observation_too_large_to_read_back_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("o.json");
        let text = r#"{"deliver":false,"registration":"","target":null,"scope":{"session":"s","host":"h","to":[],"reader":"s","board":null},"once":false,"checked":1,"success":null,"deadline":2,"error":null,"boards":null}"#;
        let mut o: Observation = serde_json::from_str(text).unwrap();
        persist_observation(&path, &o).unwrap();
        o.target = Some("x".repeat(FILE_MAX as usize));
        assert!(persist_observation(&path, &o).is_err());
        assert!(read_file::<Observation>(&path).unwrap().target.is_none());
    }
    #[test]
    fn stale_and_absent_observers_are_distinct() {
        let mut o = Observation {
            deliver: false,
            registration: "".into(),
            target: None,
            scope: Scope {
                session: "s".into(),
                host: "h".into(),
                to: vec![],
                reader: "s".into(),
                board: None,
            },
            once: false,
            checked: 10,
            success: Some(10),
            deadline: 42,
            error: None,
            boards: None,
            stream: None,
            backfilled: false,
        };
        assert_eq!(health(None, 100), "unknown");
        assert_eq!(health(Some(&o), 42), "polling");
        assert_eq!(health(Some(&o), 43), "lost");
        o.once = true;
        assert_eq!(health(Some(&o), 43), "stale");
    }
}
