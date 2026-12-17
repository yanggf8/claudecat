use super::{names, route, safe_name, Llm4cc, LLM4CC};
use crate::{
    data_dir, fleet_cmd as cmd,
    fleet_sessions::{exported_aib_name, parse_wake_on, Listed},
};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, process::Stdio, time::Duration};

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
    /// Foreground read-only polling. Ctrl-C stops it. Delivery stays with ensure
    Watch {
        #[arg(long)]
        session: String,
        #[arg(long)]
        board: Option<String>,
        #[arg(long)]
        once: bool,
        #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(5..=3600))]
        interval: u64,
        #[arg(long,default_value_t=600,value_parser=clap::value_parser!(u64).range(5..=86400))]
        max_backoff: u64,
    },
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
                    let report: Report = serde_json::from_str(&raw)
                        .map_err(|_| "remote doctor unavailable or incompatible")?;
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
            Self::Watch {
                session,
                board,
                once,
                interval,
                max_backoff,
            } => watch(&me, &session, board, once, interval, max_backoff),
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
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Board {
    board: String,
    no_receipt: bool,
    truncated: bool,
    pending: Vec<Item>,
}
#[derive(Deserialize)]
struct Reply {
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
    fn new(row: &Listed, board: Option<String>) -> Result<Self, String> {
        let r = row.row().ok_or("invalid session registration")?;
        let mut to = names(row)?;
        let mut exported = vec![];
        super::merge(
            &mut exported,
            &exported_aib_name(&r, &cmd::home()?).ok_or("unknown reader")?,
        )?;
        let reader = exported.first().ok_or("empty reader")?.clone();
        super::merge(&mut to, &exported.join(","))?;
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
    fn pending(&self) -> Result<Vec<Board>, String> {
        let home = PathBuf::from(cmd::home()?);
        let llm = Llm4cc {
            program: std::env::var_os("CLAUDECAT_LLM4CC")
                .filter(|_| std::env::var("CLAUDECAT_TEST_SEAMS").as_deref() == Ok("1"))
                .map(PathBuf::from)
                .unwrap_or_else(|| LLM4CC.into()),
            search: vec![home.join(".local/bin"), home.join(".cargo/bin")],
        };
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
    fn decode(&self, bytes: &[u8]) -> Result<Vec<Board>, String> {
        let reply: Reply = serde_json::from_slice(bytes).map_err(|_| "unsupported-pending")?;
        if reply.reader != self.reader
            || self.to != reply.to
            || reply.boards.is_empty()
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
            b.pending.sort_by_key(|p| p.id);
            b.pending.dedup_by_key(|p| p.id);
        }
        Ok(boards)
    }
}
#[derive(Serialize, Deserialize)]
struct Observation {
    registration: String,
    target: Option<String>,
    scope: Scope,
    checked: u64,
    success: Option<u64>,
    deadline: u64,
    once: bool,
    error: Option<String>,
    boards: Option<Vec<Board>>,
}
fn cache(session: &str) -> PathBuf {
    data_dir::data_dir().join(format!("inbox-watch-{session}.json"))
}
fn cached(scope: &Scope) -> Option<Observation> {
    let obs: Observation = serde_json::from_slice(&fs::read(cache(&scope.session)).ok()?).ok()?;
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
// A partial reply is never evidence that the unseen tail was read.
fn retain_incomplete(boards: &mut [Board], prior: &[Board]) {
    for b in boards.iter_mut().filter(|b| b.no_receipt || b.truncated) {
        if let Some(old) = prior.iter().find(|old| old.board == b.board) {
            b.pending.extend(old.pending.iter().cloned());
            b.pending.sort_by_key(|p| p.id);
            b.pending.dedup_by_key(|p| p.id);
        }
    }
}
fn watch(
    host: &str,
    session: &str,
    board: Option<String>,
    once: bool,
    interval: u64,
    max_backoff: u64,
) -> Result<(), String> {
    if !safe_name(session) {
        return Err("invalid session".into());
    }
    let path = cache(session);
    fs::create_dir_all(data_dir::data_dir()).map_err(|e| e.to_string())?;
    let _lock = crate::fleet_ensure::take_lock(&path.with_extension("lock"))
        .map_err(|e| e.to_string())?
        .ok_or("watch already running for session")?;
    let mut delay = interval;
    loop {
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
        if row.enabled != Some(true) {
            return Err("session disabled".into());
        }
        let scope = Scope::new(row, board.clone())?;
        let prior = cached(&scope).filter(|o| row.updated_at.as_ref() == Some(&o.registration));
        let result = scope.pending();
        let now = crate::gate::unix_now();
        let (success, boards, error) = match result {
            Ok(mut boards) => {
                retain_incomplete(
                    &mut boards,
                    prior
                        .as_ref()
                        .and_then(|o| o.boards.as_deref())
                        .unwrap_or_default(),
                );
                delay = interval;
                (Some(now), Some(boards), None)
            }
            Err(e) => {
                delay = delay.saturating_mul(2).min(max_backoff.max(interval));
                (
                    prior.as_ref().and_then(|o| o.success),
                    prior.and_then(|o| o.boards),
                    Some(e),
                )
            }
        };
        let obs = Observation {
            registration: row.updated_at.clone().ok_or("unknown registration")?,
            target: row.row().and_then(|r| {
                route::local(&r, route::Mode::Inspect, false)
                    .ok()?
                    .target
                    .as_ref()
                    .map(label)
            }),
            scope,
            checked: now,
            success,
            deadline: now + delay * 2 + 60,
            once,
            error,
            boards,
        };
        data_dir::write_atomic(
            &path,
            &serde_json::to_string(&obs).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if once {
            output(&obs)?;
            return obs.error.map_or(Ok(()), Err);
        }
        if let Some(e) = obs.error {
            eprintln!("{session} {e}, retry in {delay}s")
        }
        std::thread::sleep(Duration::from_secs(delay));
    }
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
    pending_error: Option<String>,
    boards: Option<Vec<Board>>,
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
        for f in &self.findings {
            println!("- {f}")
        }
    }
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
        d.findings.push("No squad: coordinator mirroring and squad escalation unavailable. Direct delivery still works when configured".into())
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
    match route::local(&r, route::Mode::Inspect, false) {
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
    d.watch = health(obs.as_ref(), crate::gate::unix_now()).into();
    if matches!(d.watch.as_str(), "lost" | "degraded" | "stale") {
        d.findings.push(format!(
            "Check fleet inbox watch --session {session} --once"
        ))
    }
    d.watch_last_success = obs.and_then(|o| o.success).map(crate::fleet::rfc3339_utc);
    d.last_success.clone_from(&d.watch_last_success);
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
    d.scope = Some(scope);
    Ok(d)
}

/// The only part of a local observation included in a fleet snapshot.
/// Exclude addresses, process paths, tmux window titles and message bodies.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Pulse {
    registration: String,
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
}
impl Pulse {
    fn valid(&self) -> bool {
        crate::fleet_view::parse_rfc3339_utc(&self.registration).is_some()
            && self.board.as_deref().is_none_or(safe_name)
            && self.oldest.as_ref().is_none_or(|(b, _)| safe_name(b))
            && self.target.as_deref().is_none_or(|t| {
                t.split_once('/').is_some_and(|(pane, p)| {
                    matches!(p, "claude" | "codex")
                        && pane
                            .strip_prefix('%')
                            .is_some_and(|n| n.parse::<u32>().is_ok())
                })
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
            && self.success.is_none_or(|s| s <= self.checked)
            && self.deadline >= self.checked
            && self.deadline - self.checked <= 172860
    }
}
fn observed(host: &str, session: &str) -> Option<Pulse> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    if !safe_name(session) {
        return None;
    }
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(cache(session))
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let o: Observation = serde_json::from_reader(f.take(1024 * 1024)).ok()?;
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
        .map(|(b, p)| (b.clone(), p.clone()));
    let pulse = Pulse {
        registration: o.registration,
        board: o.scope.board,
        checked: o.checked,
        deadline: o.deadline,
        once: o.once,
        success: o.success,
        error: o.error,
        target: o.target,
        unread: boards
            .filter(|bs| !bs.is_empty() && !no_receipt && !truncated)
            .map(|bs| bs.iter().map(|b| b.pending.len()).sum()),
        oldest,
        no_receipt,
        truncated,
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
    let limit = select("SELECT value FROM claudecat_fleet_settings WHERE key='report_stale_min'")
        .ok()
        .and_then(|r| {
            crate::fleet_settings::parse_report_stale_min(r.first()?[0]["value"].as_str()?)
        })
        .unwrap_or(crate::fleet_settings::DEFAULT_REPORT_STALE_MIN)
        .saturating_mul(60);
    let asleep = select("SELECT host FROM claudecat_fleet_host_meta").ok();
    let now = crate::gate::unix_now();
    let mut result = vec![];
    if !json {
        println!(
            "HOST/SESSION  TARGET  MODE  WATCH  LAST_OK  UNREAD  OLDEST  ERROR  SLEEP  SNAPSHOT"
        )
    }
    for r in rows.iter().filter(|r| {
        host.as_ref().is_none_or(|h| h == &r.host) && (squad.is_none() || r.squad == squad)
    }) {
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
        let watch = p.map_or("unknown", |v| {
            state(v.checked, v.deadline, v.once, v.error.is_some(), now)
        });
        let current = freshness == Some("recent")
            && sleeping == Some(false)
            && matches!(watch, "once" | "polling")
            && r.enabled == Some(true);
        let target = if local {
            r.row().and_then(|row| {
                route::local(&row, route::Mode::Inspect, false)
                    .ok()?
                    .target
                    .as_ref()
                    .map(label)
            })
        } else {
            p.filter(|_| current).and_then(|p| p.target.clone())
        };
        let unread = p
            .filter(|p| current && !p.no_receipt && !p.truncated && p.success.is_some())
            .and_then(|p| p.unread);
        let oldest = p.and_then(|p| p.oldest.as_ref());
        let last = p.and_then(|p| p.success).map(crate::fleet::rfc3339_utc);
        let error = p.and_then(|p| p.error.as_deref());
        if !json {
            let first = oldest.map_or("?".into(), |(b, msg)| {
                format!(
                    "{b}#{}@{}",
                    msg.id,
                    msg.created_at
                        .map_or("?".into(), |ms| crate::fleet::rfc3339_utc(ms / 1000))
                )
            });
            println!(
                "{}/{}  {}  {}  {watch}  {}  {}  {first}  {}  {}  {}",
                r.host,
                r.session,
                target.as_deref().unwrap_or("?"),
                mode(r),
                last.as_deref().unwrap_or("?"),
                unread.map_or("?".into(), |n| n.to_string()),
                error.unwrap_or("-"),
                sleeping.map_or("?".into(), |v| v.to_string()),
                freshness.unwrap_or("?")
            );
        }
        result.push(serde_json::json!({
            "host":r.host,"session":r.session,"squad":r.squad,"target":target,"mode":mode(r),
            "watch":watch,"last_success":last,"error":error,"unread":unread,"oldest":oldest,
            "board":p.and_then(|p|p.board.as_ref()),"no_receipt":p.map(|p|p.no_receipt),"truncated":p.map(|p|p.truncated),
            "awaiting_acceptance":null,"in_progress":null,"overdue":null,"escalated":null,
            "snapshot":freshness,"sleep_expected":sleeping
        }));
    }
    if json {
        output(&result)?
    } else {
        println!("? unknown. Acceptance, progress, timeout and escalation unknown.")
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_pages_keep_unseen_ids_and_do_not_cross_boards() {
        let board = |board: &str, id| Board {
            board: board.into(),
            no_receipt: false,
            truncated: true,
            pending: vec![Item {
                id,
                created_at: None,
            }],
        };
        let mut next = [board("work", 2), board("new", 1)];
        let prior = [board("work", 1), board("new", 1), board("elsewhere", 7)];
        retain_incomplete(&mut next, &prior);
        retain_incomplete(&mut next, &prior);
        assert_eq!(
            next[0].pending.iter().map(|p| p.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(next[1].pending.len(), 1);
    }

    #[test]
    fn stale_and_absent_observers_are_distinct() {
        let mut o = Observation {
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
        };
        assert_eq!(health(None, 100), "unknown");
        assert_eq!(health(Some(&o), 42), "polling");
        assert_eq!(health(Some(&o), 43), "lost");
        o.once = true;
        assert_eq!(health(Some(&o), 43), "stale");
    }
}
