//! Patrol watches a board once for all members, including disabled sessions.
//! Only metadata crosses patrols. AIB has no idempotency key, so reserve each
//! notice in Turso before posting and never retry an ambiguous transport error.
use crate::fleet_inbox::safe_name;
use crate::fleet_sessions::{affected_rows, cell, parse_wake_on, rows_of, Listed};
use crate::fleet_store::{execute, text_arg, Http, Store};
use crate::fleet_wake::{run, to_names, Board, Llm4cc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    process::Stdio,
    time::{Duration, Instant},
};

// Leave room for the final reservation and a bounded AIB post.
const WORK: Duration = Duration::from_secs(70);
pub(crate) const BUDGET: Duration =
    Duration::from_secs(WORK.as_secs() + crate::fleet_wake::POST_TIMEOUT.as_secs() + 10);

const WATCH: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_dispatch_watch(
    board TEXT PRIMARY KEY, state TEXT NOT NULL)";
const DELIVERY: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_dispatch_delivery(
    board TEXT, id TEXT, host TEXT, session TEXT, status TEXT,
    PRIMARY KEY(board,id,host,session))";

fn stmt(sql: &str, args: &[&str]) -> Value {
    json!({"type":"execute","stmt":{"sql":sql,"args":args.iter().map(|a|text_arg(a)).collect::<Vec<_>>()}})
}

pub struct Delivery<'a> {
    pub board: &'a str,
    pub host: &'a str,
    pub session: &'a str,
    pub ids: Vec<u64>,
    pub status: &'static str,
}
pub fn record<H: Http>(store: &Store<'_, H>, d: &Delivery) -> Result<(), String> {
    let mut queries = vec![execute(DELIVERY)];
    for id in &d.ids {
        queries.push(stmt(
            "INSERT OR REPLACE INTO claudecat_fleet_dispatch_delivery
             (board,id,host,session,status) VALUES(?,?,?,?,?)",
            &[d.board, &id.to_string(), d.host, d.session, d.status],
        ));
    }
    store.pipeline(queries).map(|_| ())
}

#[derive(Deserialize)]
struct Page {
    board: String,
    messages: Vec<Message>,
    truncated: bool,
}
#[derive(Deserialize)]
struct Message {
    id: u64,
    author: String,
    body: String,
    created_at: u64,
}
#[derive(Serialize, Deserialize, Default)]
struct Watch {
    cursor: u64,
    jobs: Vec<Job>,
    /// Said once the cursor past their message is stored, by the patrol that stored it.
    #[serde(skip)]
    notes: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Job {
    id: u64,
    squad: String,
    host: String,
    session: String,
    to: String,
    sender: String,
    posted: u64,
}

fn headers(body: &str) -> (Option<u64>, &str) {
    let mut lines = body
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .peekable();
    let mut parent = None;
    for _ in 0..2 {
        let Some(line) = lines.peek() else { break };
        if line.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("to:")) {
            lines.next();
        } else if let Some(id) = line.strip_prefix("Re #").and_then(|s| s.parse().ok()) {
            parent = Some(id);
            lines.next();
        } else {
            break;
        }
    }
    (parent, lines.find(|s| !s.is_empty()).unwrap_or(""))
}
pub fn explicit(body: &str) -> bool {
    let (parent, line) = headers(body);
    let to = to_names(body);
    if parent.is_some()
        || to.is_empty()
        || to
            .iter()
            .any(|s| *s == "*" || s.eq_ignore_ascii_case("all"))
    {
        return false;
    }
    if ["[dispatch]", "[派工]", "派工：", "派工:"]
        .iter()
        .any(|prefix| {
            line.get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        })
    {
        return true;
    }
    // e.g. "NUC 派工給 bsrthink（Codex ...）"
    let rest = line
        .split_once(' ')
        .filter(|(by, _)| safe_name(by))
        .map_or(line, |(_, rest)| rest.trim_start());
    rest.strip_prefix("派工給").is_some_and(|target| {
        let name = target
            .trim_start()
            .split(|c: char| !c.is_ascii_alphanumeric() && !"-_.@".contains(c))
            .next()
            .unwrap_or("");
        to.iter().any(|n| n.eq_ignore_ascii_case(name))
    })
}
fn wake(r: &Listed) -> Option<(String, String)> {
    parse_wake_on(r.wake_on.as_deref()?).ok()
}
fn matches(r: &Listed, name: &str, board: &str) -> bool {
    r.session.eq_ignore_ascii_case(name)
        || r.aib_aliases
            .iter()
            .flatten()
            .any(|a| a.eq_ignore_ascii_case(name))
        || wake(r).is_some_and(|(b, to)| {
            b == board && to.split(',').any(|a| a.eq_ignore_ascii_case(name))
        })
}
fn answered(j: &Job, author: &str, rows: &[Listed], board: &str) -> bool {
    if author.eq_ignore_ascii_case(&j.session) || author.eq_ignore_ascii_case(&j.to) {
        return true;
    }
    let host = j.host.split('.').next().unwrap_or("");
    let fallback = ["claude-code", "llm4cc"]
        .iter()
        .any(|p| author.eq_ignore_ascii_case(&format!("{p}@{host}")));
    let mut candidates = rows.iter().filter(|r| {
        if fallback {
            r.host == j.host
        } else {
            matches(r, author, board)
        }
    });
    candidates
        .next()
        .is_some_and(|r| r.host == j.host && r.session == j.session)
        && candidates.next().is_none()
}
impl Watch {
    fn observe(&mut self, m: Message, rows: &[Listed], board: &str, squads: &BTreeSet<&str>) {
        if m.id <= self.cursor {
            return;
        }
        self.cursor = m.id;
        if m.author == "fleet-dispatch" || m.author.starts_with("claudecat@") {
            return;
        }
        let (parent, line) = headers(&m.body);
        if let Some(id) = parent {
            if !line.is_empty() {
                let cancel = ["[cancel]", "[取消]", "取消", "撤回", "cancel"]
                    .iter()
                    .any(|p| {
                        line.get(..p.len())
                            .is_some_and(|s| s.eq_ignore_ascii_case(p))
                    });
                self.jobs.retain(|j| {
                    j.id != id
                        || !(answered(j, &m.author, rows, board)
                            || (cancel && m.author.eq_ignore_ascii_case(&j.sender)))
                });
            }
        } else if explicit(&m.body) {
            let mut said = BTreeSet::new();
            for to in to_names(&m.body).into_iter().filter(|n| safe_name(n)) {
                let mut candidates = rows.iter().filter(|r| {
                    r.squad.as_deref().is_some_and(|s| squads.contains(s)) && matches(r, to, board)
                });
                let Some(r) = candidates.next() else {
                    // Exactly one registered row, and it has no squad: an
                    // overdue dispatch to it cannot be escalated to anyone.
                    let mut matched = rows.iter().filter(|r| matches(r, to, board));
                    if let Some(one) = matched.next() {
                        if one.squad.is_none()
                            && safe_name(&one.session)
                            && matched.next().is_none()
                            && said.insert(format!("{}/{}", one.host, one.session))
                        {
                            self.notes.push(format!(
                                "fleet patrol: dispatch {board} #{} session={}: no squad, overdue cannot be escalated",
                                m.id, one.session
                            ));
                        }
                    }
                    continue;
                };
                if candidates.next().is_some()
                    || !safe_name(&r.session)
                    || self
                        .jobs
                        .iter()
                        .any(|j| j.id == m.id && j.session == r.session && j.host == r.host)
                {
                    continue;
                }
                self.jobs.push(Job {
                    id: m.id,
                    squad: r.squad.clone().unwrap(),
                    host: r.host.clone(),
                    session: r.session.clone(),
                    to: to.into(),
                    sender: m.author.clone(),
                    posted: m.created_at / 1000,
                });
            }
        }
    }
}

fn route(rows: &[Listed], squad: &str, board: &str) -> Option<(String, String)> {
    let mut leads = rows
        .iter()
        .filter(|r| r.squad.as_deref() == Some(squad) && r.flagship);
    let lead = leads.next()?;
    if leads.next().is_some() || lead.enabled != Some(true) || !safe_name(&lead.session) {
        return None;
    }
    if let Some((dest, to)) = wake(lead) {
        if let Some(name) = to.split(',').find(|s| safe_name(s)) {
            return Some((dest, name.into()));
        }
    }
    Some((board.into(), lead.session.clone()))
}
fn save<H: Http>(
    store: &Store<'_, H>,
    board: &str,
    old: Option<&str>,
    state: &Watch,
) -> Result<Option<String>, String> {
    let next = serde_json::to_string(state).map_err(|_| "bad state")?;
    if old == Some(&next) {
        return Ok(Some(next));
    }
    let q = match old {
        None => stmt(
            "INSERT OR IGNORE INTO claudecat_fleet_dispatch_watch(board,state) VALUES(?,?)",
            &[board, &next],
        ),
        Some(old) => stmt(
            "UPDATE claudecat_fleet_dispatch_watch SET state=? WHERE board=? AND state=?",
            &[&next, board, old],
        ),
    };
    Ok((affected_rows(&store.pipeline(vec![q])?[0])? == 1).then_some(next))
}
fn check<H: Http>(
    store: &Store<'_, H>,
    aib: &Llm4cc,
    rows: &[Listed],
    board: &str,
    timeout: u64,
    deadline: Instant,
) -> Result<(), String> {
    let res = store.pipeline(vec![
        execute(WATCH),
        execute(DELIVERY),
        stmt(
            "SELECT state FROM claudecat_fleet_dispatch_watch WHERE board=?",
            &[board],
        ),
    ])?;
    let old = rows_of(&res[2])
        .first()
        .map(|r| cell(r, 0).text().map(String::from).ok_or("bad state"))
        .transpose()?;
    let mut state: Watch = match &old {
        Some(s) => serde_json::from_str(s).map_err(|_| "bad state")?,
        None => Watch::default(),
    };
    let cursor = state.cursor.to_string();
    let (flag, value) = if old.is_some() {
        ("--since", cursor.as_str())
    } else {
        ("--last", "1")
    };
    let mut cmd = aib.command(&[
        "board",
        "read",
        board,
        flag,
        value,
        "--reader",
        "claudecat-dispatch",
        "--json",
    ]);
    cmd.stdout(Stdio::piped());
    let mut page: Page = serde_json::from_slice(&run(cmd)?).map_err(|_| "bad page")?;
    if page.board != board {
        return Err("wrong board".into());
    }
    page.messages.sort_by_key(|m| m.id);
    let squads = rows
        .iter()
        .filter(|r| wake(r).is_some_and(|(b, _)| b == board))
        .filter_map(|r| r.squad.as_deref())
        .collect();
    for m in page.messages {
        if old.is_none() {
            state.cursor = m.id
        } else {
            state.observe(m, rows, board, &squads)
        }
    }
    let Some(mut version) = save(store, board, old.as_deref(), &state)? else {
        return Ok(());
    };
    for note in state.notes.drain(..) {
        eprintln!("{note}");
    }
    // A reply could still be on the next page.
    if page.truncated {
        return Ok(());
    }
    let now = crate::gate::unix_now();
    let mut i = 0;
    while i < state.jobs.len() && Instant::now() < deadline {
        let j = &state.jobs[i];
        if now.saturating_sub(j.posted) < timeout {
            i += 1;
            continue;
        }
        if !safe_name(&j.session) || !safe_name(&j.to) {
            return Err("bad job address".into());
        }
        let receipt = match aib.pending(board, &j.session) {
            Ok(Some(n)) if n >= j.id => "read",
            Ok(_) => "not-seen",
            Err(_) => "unknown",
        };
        let res = store.pipeline(vec![stmt(
            "SELECT status FROM claudecat_fleet_dispatch_delivery
             WHERE board=? AND id=? AND host=? AND session=?",
            &[board, &j.id.to_string(), &j.host, &j.session],
        )])?;
        let status = rows_of(&res[0])
            .first()
            .and_then(|r| cell(r, 0).text().map(String::from))
            .filter(|s| {
                matches!(
                    s.as_str(),
                    "woken" | "responded" | "no-response" | "gave-up" | "typed" | "not-submitted"
                )
            })
            .unwrap_or_else(|| "unknown".into());
        let Some((dest, to)) = route(&store.squad_rows()?.0, &j.squad, board) else {
            eprintln!(
                "fleet patrol: dispatch overdue {board} #{} session={}: squad {} has no single enabled flagship; kept, nobody notified",
                j.id, j.session, j.squad
            );
            i += 1;
            continue;
        };
        if Instant::now() >= deadline {
            break;
        }
        let job = state.jobs.remove(i);
        let Some(next) = save(store, board, Some(&version), &state)? else {
            return Ok(());
        };
        version = next;
        let body = format!(
            "派工逾時未回覆 {board} #{} 收件名={} session={} delivery={status} receipt={receipt}",
            job.id, job.to, job.session
        );
        // An escalation should wake the flagship. Ordinary claudecat@...
        // fallback posts are intentionally ignored by the wake reader.
        if aib.post(&dest, &to, "fleet-dispatch", &body).is_err() {
            eprintln!(
                "fleet patrol: dispatch notice unconfirmed {board} #{} to {to}",
                job.id
            );
        }
    }
    Ok(())
}

pub fn patrol(rows: Vec<Listed>, aib: Llm4cc) {
    let boards: BTreeSet<_> = rows
        .iter()
        .filter(|r| r.squad.is_some())
        .filter_map(wake)
        .map(|w| w.0)
        .collect();
    if boards.is_empty() {
        return;
    }
    let timeout = match std::env::var("CLAUDECAT_DISPATCH_TIMEOUT_SECS") {
        Ok(s) => match s.parse::<u64>() {
            Ok(n) if n > 0 => n,
            _ => {
                eprintln!("fleet patrol: invalid CLAUDECAT_DISPATCH_TIMEOUT_SECS");
                return;
            }
        },
        Err(_) => 1800,
    };
    let deadline = Instant::now() + WORK;
    let result = crate::fleet_cmd::run_phase("dispatch", BUDGET, BUDGET, move || {
        let Ok(store) = crate::fleet_cmd::open_store() else {
            return false;
        };
        for board in boards {
            if Instant::now() >= deadline {
                return false;
            }
            if check(&store, &aib, &rows, &board, timeout, deadline).is_err() {
                eprintln!("fleet patrol: dispatch check failed for {board}")
            }
        }
        true
    });
    if !matches!(result, Ok(true)) {
        eprintln!("fleet patrol: dispatch check incomplete")
    }
}
