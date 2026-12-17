use super::{names, route, safe_name, Llm4cc, LLM4CC};
use crate::fleet_ilogpipe::{Fault, Findings};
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
        /// Request one ilogpipe advisory on stderr using anomaly counts only
        #[arg(long)]
        explain: bool,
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
        /// Request one ilogpipe advisory on stderr using anomaly counts only
        #[arg(long)]
        explain: bool,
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
                explain,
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
                if explain {
                    report.advisory().explain();
                }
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
            Self::Status {
                host,
                squad,
                json,
                explain,
            } => status(
                &me,
                host.as_deref().map(cmd::host_arg).transpose()?,
                squad,
                json,
                explain,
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
        if !reply.failed.is_empty() {
            return Err("pending-unavailable".into());
        }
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
}
#[derive(Serialize, Deserialize)]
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
// A partial reply is never evidence that the unseen tail was read.
fn retain_incomplete(boards: &mut Vec<Board>, prior: &[Board]) {
    for old in prior {
        if !boards.iter().any(|b| b.board == old.board) {
            let mut missing = old.clone();
            missing.truncated = true;
            boards.push(missing);
        }
    }
    for b in boards.iter_mut().filter(|b| b.no_receipt || b.truncated) {
        if let Some(old) = prior.iter().find(|old| old.board == b.board) {
            b.pending.extend(
                old.pending
                    .iter()
                    .filter(|p| b.receipt.is_none_or(|r| p.id > r))
                    .cloned(),
            );
            b.pending.sort_by_key(|p| p.id);
            b.pending.dedup_by_key(|p| p.id);
        }
    }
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
                .unwrap_or_else(|| "unknown".into());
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

fn watch(host: &str, args: &Watch) -> Result<(), String> {
    let session = args.session.as_str();
    let (once, interval, max_backoff) = (args.once, args.interval, args.max_backoff);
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
        let scope = args.check(row)?;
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
            deliver: args.deliver,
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
        // A failed poll can retain old IDs for diagnosis, never for input.
        // The observation must be durable before touching ensure's cursor.
        if obs.deliver && obs.error.is_none() {
            if let Some(b) = obs
                .boards
                .as_deref()
                .and_then(|v| v.first())
                .filter(|b| !b.pending.is_empty() && !b.no_receipt && !b.truncated)
            {
                if let (Some(r), Some(receipt)) = (row.row(), b.receipt) {
                    if !crate::fleet_ensure::deliver_inbox(&r, receipt) {
                        eprintln!("delivery deferred to a later poll or patrol");
                    }
                }
            }
        }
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
    board_read: Option<ReadHealth>,
    pending_error: Option<String>,
    boards: Option<Vec<Board>>,
    findings: Vec<String>,
}
impl Report {
    fn advisory(&self) -> Findings {
        let mut symptoms = Findings::default();
        let mut add = |fault| symptoms.add(&self.host, &self.session, fault);
        match self.mode.as_str() {
            "disabled" => return symptoms,
            "invalid" => add(Fault::InvalidRegistration),
            "unconfigured" => add(Fault::Unconfigured),
            _ => match &self.route {
                Some(r) if r.reason == "ambiguous" => add(Fault::AmbiguousPane),
                Some(r) if r.target.is_some() => {}
                _ => add(Fault::NoTarget),
            },
        }
        if !self.missing_aliases.is_empty() {
            add(Fault::MissingAlias)
        }
        if self.watch == "lost" {
            add(Fault::WatchLost)
        }
        if self.watch == "degraded" {
            add(Fault::WatchDegraded)
        }
        if let Some(e) = self.pending_error.as_deref() {
            add(if e == "permission-denied" {
                Fault::PermissionDenied
            } else {
                Fault::BoardReadFailed
            });
        }
        if self.board_read.as_ref().is_some_and(|c| c.failed) {
            add(Fault::BoardReadFailed)
        }
        for b in self.boards.iter().flatten() {
            if b.no_receipt {
                add(Fault::NoReceipt)
            }
            if b.truncated {
                add(Fault::Truncated)
            }
        }
        symptoms
    }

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
    d.scope = Some(scope);
    Ok(d)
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
}
impl Pulse {
    pub(crate) fn findings(&self, host: &str, session: &str, now: u64, out: &mut Findings) {
        if !self.valid() {
            return;
        }
        let mut add = |fault| out.add(host, session, fault);
        if self.checked != 0 {
            match state(
                self.checked,
                self.deadline,
                self.once,
                self.error.is_some(),
                now,
            ) {
                "lost" => add(Fault::WatchLost),
                "degraded" => add(Fault::WatchDegraded),
                "stale" => return,
                _ => {}
            }
            if self.error.as_deref() == Some("permission-denied") {
                add(Fault::PermissionDenied)
            }
            if self.no_receipt {
                add(Fault::NoReceipt)
            }
            if self.truncated {
                add(Fault::Truncated)
            }
            if self.deliver && self.target.is_none() {
                add(Fault::NoTarget)
            }
        }
        if self.board_read.as_ref().is_some_and(|c| c.failed) {
            add(Fault::BoardReadFailed)
        }
    }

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
    serde_json::from_reader(f.take(4 * 1024 * 1024)).ok()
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
        .map(|(b, p)| (b.clone(), p.clone()));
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
fn status(
    me: &str,
    host: Option<String>,
    squad: Option<String>,
    json: bool,
    explain: bool,
) -> Result<(), String> {
    let mut symptoms = Findings::default();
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
        if explain && r.enabled == Some(true) && sleeping == Some(false) {
            if freshness == Some("stale") {
                symptoms.add(&r.host, &r.session, Fault::StaleSnapshot);
            } else if let Some(v) = p {
                v.findings(&r.host, &r.session, now, &mut symptoms);
            }
        }
        let read = p.and_then(|v| v.board_read.as_ref());
        let watch = p.filter(|v| v.checked > 0).map_or("unknown", |v| {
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
                delivery,
                last.as_deref().unwrap_or("?"),
                unread.map_or("?".into(), |n| n.to_string()),
                error.unwrap_or("-"),
                sleeping.map_or("?".into(), |v| v.to_string()),
                freshness.unwrap_or("?")
            );
        }
        result.push(serde_json::json!({
            "host":r.host,"session":r.session,"squad":r.squad,"target":target,"mode":mode(r),
            "watch":watch,"delivery":delivery,"board_read":read,"last_success":last,"error":error,"unread":unread,"oldest":oldest,
            "board":p.and_then(|p|p.board.as_ref()),"no_receipt":p.filter(|p|p.checked>0).map(|p|p.no_receipt),"truncated":p.filter(|p|p.checked>0).map(|p|p.truncated),
            "awaiting_acceptance":null,"in_progress":null,"overdue":null,"escalated":null,
            "snapshot":freshness,"sleep_expected":sleeping
        }));
    }
    if explain {
        symptoms.explain();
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
            receipt: None,
            board: board.into(),
            no_receipt: false,
            truncated: true,
            pending: vec![Item {
                id,
                created_at: None,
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
        assert!(next[2].truncated);
        assert_eq!(next[2].pending[0].id, 7);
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
        let prior: Vec<Board> = serde_json::from_str(&checkpoint).unwrap();
        let mut next=scope.decode(&reply(serde_json::json!([
            {"board":"work","receipt":200,"no_receipt":false,"truncated":true,"pending":[{"id":201},{"id":426}]},
            {"board":"added","no_receipt":false,"truncated":false,"pending":[{"id":201}]}
        ]))).unwrap();
        retain_incomplete(&mut next, &prior);
        assert_eq!(next[0].pending.len(), 226);
        assert_eq!(next[0].pending[0].id, 201);
        assert!(next[1].no_receipt);
        assert_eq!(next[1].pending.len(), 1);
        assert!(scope
            .decode(
                br#"{"reader":"alpha","to":["alpha"],"boards":[],"failed":[{"error":"PRIVATE"}]}"#
            )
            .is_err());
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
        };
        assert_eq!(health(None, 100), "unknown");
        assert_eq!(health(Some(&o), 42), "polling");
        assert_eq!(health(Some(&o), 43), "lost");
        o.once = true;
        assert_eq!(health(Some(&o), 43), "stale");
    }
}
