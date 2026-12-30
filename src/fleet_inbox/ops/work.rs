//! What `status` knows about the work of each row: the marked dispatches `llm4cc` lists, the text
//! dispatches the patrol is waiting on and those it escalated. It only reads. A number whose
//! source cannot be read is `None`, never 0, and `status` shows no message text. `fleet peek` reads
//! the marked dispatches here too.
use super::{select, Scope};
use crate::fleet_dispatch::{text_jobs, timeout, TextJob};
use crate::fleet_sessions::{is_aib_name, parse_wake_on, Listed};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    process::Stdio,
    time::{Duration, Instant},
};

/// Names per `dispatch list` call.
const CHUNK: usize = 32;
/// Bound of all the `dispatch list` calls of one `status`.
const DEADLINE: Duration = Duration::from_secs(20);

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    Open,
    Accepted,
    Done,
    Cancelled,
}
/// A marked dispatch. The moments are the board's, in milliseconds.
#[derive(Deserialize, Serialize, Clone)]
pub(crate) struct Item {
    pub board: String,
    pub id: u64,
    #[serde(rename = "for")]
    each: Option<String>,
    to: Vec<String>,
    pub state: State,
    assignee: Option<String>,
    pub marked_at: u64,
    pub accepted_at: Option<u64>,
    /// The fields from here on are for `fleet peek` alone: `status` shows no message text.
    pub author: Option<String>,
    pub title: Option<String>,
    pub eta_due_at: Option<u64>,
    /// Waits for the supervisor to approve this, since then.
    pub held_for: Option<String>,
    pub held_at: Option<u64>,
}
#[derive(Deserialize)]
struct Reply {
    truncated: bool,
    dispatches: Vec<Item>,
}

fn has(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}
impl Item {
    /// Whether the row of `mine` was asked, or took it: a mark of its own on that message.
    fn concerns(&self, mine: &[String]) -> bool {
        match &self.each {
            Some(name) => has(mine, name),
            None => {
                self.to.iter().any(|n| has(mine, n))
                    || self.assignee.as_ref().is_some_and(|a| has(mine, a))
            }
        }
    }
    /// Whether the item counts for the row of `mine`. A taken `one` is the assignee's, but stays
    /// with its addressees where no row at all (`everyone`) has the assignee's name.
    fn belongs(&self, mine: &[String], everyone: &[String]) -> bool {
        match (&self.each, &self.assignee) {
            (None, Some(a)) if self.state != State::Open && has(everyone, a) => has(mine, a),
            (None, _) => self.to.iter().any(|n| has(mine, n)),
            (Some(name), _) => has(mine, name),
        }
    }
}

/// `llm4cc board dispatch list` over `names`, and whether a reply was cut; `Err` is the word of
/// `dispatch` for why not.
fn list(names: &[String], all: bool) -> Result<(Vec<Item>, bool), &'static str> {
    let llm = Scope::llm().map_err(|_| "unavailable")?;
    let limit = std::env::var("CLAUDECAT_DISPATCH_LIST_TIMEOUT_MS")
        .ok()
        .filter(|_| std::env::var("CLAUDECAT_TEST_SEAMS").as_deref() == Ok("1"))
        .and_then(|v| v.parse().ok())
        .map_or(DEADLINE, Duration::from_millis);
    let deadline = Instant::now() + limit;
    let mut items = BTreeMap::new();
    let mut cut = false;
    for chunk in names.chunks(CHUNK) {
        let to = chunk.join(",");
        let mut args = vec!["board", "dispatch", "list", "--all-boards", "--to", &to];
        if all {
            args.push("--all");
        }
        args.push("--json");
        let mut query = llm.command(&args);
        query
            .env_remove("CLAUDECAT_FLEET_TOKEN")
            .stdout(Stdio::piped());
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("unavailable");
        }
        let bytes = match crate::fleet_wake::run_with_timeout(query, left) {
            Ok((Some(0), bytes)) => bytes,
            // 4: the board's Worker is too old; 2: an llm4cc without the command
            Ok((Some(2 | 4), _)) => return Err("unsupported"),
            _ => return Err("unavailable"),
        };
        let reply: Reply = serde_json::from_slice(&bytes).map_err(|_| "unavailable")?;
        cut |= reply.truncated;
        for item in reply.dispatches {
            // names reach the output, so they are held to what the board takes as a name
            if [
                Some(&item.board),
                item.each.as_ref(),
                item.assignee.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|n| !is_aib_name(n))
            {
                return Err("unavailable");
            }
            items.insert((item.board.clone(), item.id, item.each.clone()), item);
        }
    }
    Ok((items.into_values().collect(), cut))
}

/// The open and accepted dispatches of each session of `asked`, a session being the names it has
/// on the board, and whether the list was cut; `everyone` is the names of every session.
pub(crate) fn in_hand(
    asked: &[Vec<String>],
    everyone: &[String],
) -> Result<(Vec<Vec<Item>>, bool), &'static str> {
    let mut seen = BTreeSet::new();
    let names: Vec<String> = asked
        .iter()
        .flatten()
        .filter(|n| seen.insert(n.to_ascii_lowercase()))
        .cloned()
        .collect();
    let (items, cut) = list(&names, false)?;
    let of = |mine: &Vec<String>| {
        items
            .iter()
            .filter(|i| matches!(i.state, State::Open | State::Accepted))
            .filter(|i| i.belongs(mine, everyone))
            .cloned()
            .collect()
    };
    Ok((asked.iter().map(of).collect(), cut))
}

/// An escalation no reply has closed.
struct Record {
    board: String,
    id: u64,
    host: String,
    session: String,
}
struct Escalations {
    unclosed: Vec<Record>,
    /// When a patrol last completed its check of each board.
    covered: BTreeMap<String, u64>,
    /// Boards with a row that cannot be read.
    bad: BTreeSet<String>,
}
impl Escalations {
    fn read() -> Option<Self> {
        let rows = select("SELECT board, id, host, session, escalated_at FROM claudecat_fleet_dispatch_escalations WHERE closed_at IS NULL").ok()?;
        let mut found = Self {
            unclosed: vec![],
            covered: BTreeMap::new(),
            bad: BTreeSet::new(),
        };
        for r in rows {
            let text = |i: usize| r[i]["value"].as_str().map(String::from);
            let board = text(0)?;
            let known = match text(1) {
                Some(id) if id.is_empty() => {
                    text(4).and_then(|at| at.parse().ok()).map(|at: u64| {
                        let latest = found.covered.entry(board.clone()).or_default();
                        *latest = at.max(*latest);
                    })
                }
                id => (|| {
                    found.unclosed.push(Record {
                        board: board.clone(),
                        id: id?.parse().ok()?,
                        host: text(2)?,
                        session: text(3)?,
                    });
                    Some(())
                })(),
            };
            if known.is_none() {
                found.bad.insert(board);
            }
        }
        Some(found)
    }
    fn of<'a>(&'a self, row: &'a Listed) -> impl Iterator<Item = &'a Record> {
        self.unclosed
            .iter()
            .filter(|e| e.host == row.host && e.session == row.session)
    }
}
#[derive(Default)]
struct Jobs {
    all: Vec<TextJob>,
    /// Boards whose state cannot be read.
    bad: BTreeSet<String>,
    /// Boards with an escalation that is not on record yet.
    unrecorded: BTreeSet<String>,
}
fn jobs() -> Option<Jobs> {
    let mut found = Jobs::default();
    for r in select("SELECT board, state FROM claudecat_fleet_dispatch_watch").ok()? {
        let board = r[0]["value"].as_str()?;
        match r[1]["value"].as_str().and_then(|s| text_jobs(board, s)) {
            Some((jobs, recorded)) => {
                found.all.extend(jobs);
                if !recorded {
                    found.unrecorded.insert(board.into());
                }
            }
            None => {
                found.bad.insert(board.into());
            }
        }
    }
    Some(found)
}

#[derive(Serialize)]
pub(super) struct Listing {
    board: String,
    id: u64,
    #[serde(rename = "for")]
    each: Option<String>,
    state: State,
    assignee: Option<String>,
    marked_at: u64,
    accepted_at: Option<u64>,
    overdue: Option<bool>,
    escalated: Option<bool>,
}
#[derive(Serialize)]
pub(super) struct Waiting {
    board: String,
    id: u64,
    since: u64,
}
pub(super) struct Counts {
    pub dispatch: &'static str,
    pub dispatches: Option<Vec<Listing>>,
    pub oldest_waiting: Option<Waiting>,
    pub awaiting: Option<usize>,
    pub in_progress: Option<usize>,
    pub overdue: Option<usize>,
    pub escalated: Option<usize>,
}

/// Everything read once for all the rows shown.
pub(super) struct Work<'a> {
    rows: &'a [Listed],
    /// Shown rows whose names cannot be resolved, as `host/session`.
    unresolved: Vec<String>,
    names: BTreeMap<(&'a str, &'a str), Vec<String>>,
    everyone: Vec<String>,
    items: Result<Vec<Item>, &'static str>,
    jobs: Option<Jobs>,
    escalations: Option<Escalations>,
    timeout: Result<u64, &'static str>,
    now: u64,
    stale: u64,
}
impl<'a> Work<'a> {
    /// `stale` is the fleet's `report_stale_min` in seconds.
    pub fn read(rows: &'a [Listed], shown: &[&'a Listed], now: u64, stale: u64) -> Self {
        let mut names = BTreeMap::new();
        let mut everyone = vec![];
        for r in rows {
            let key = (r.host.as_str(), r.session.as_str());
            match Scope::addresses(r) {
                Ok((_, to)) => {
                    everyone.extend(to.iter().cloned());
                    names.insert(key, to);
                }
                Err(_) => everyone.extend(super::names(r).unwrap_or(vec![r.session.clone()])),
            }
        }
        let timeout = timeout();
        let jobs = jobs();
        let escalations = Escalations::read();
        let mut seen = BTreeSet::new();
        let asked: Vec<String> = shown
            .iter()
            .filter_map(|r| names.get(&(r.host.as_str(), r.session.as_str())))
            .flatten()
            .filter(|n| seen.insert(n.to_ascii_lowercase()))
            .cloned()
            .collect();
        // Closed marks matter only where something could still be counted against them.
        let all = shown.iter().any(|r| {
            escalations
                .as_ref()
                .is_some_and(|e| e.of(r).next().is_some())
                || timeout.is_ok_and(|t| {
                    jobs.iter().flat_map(|j| &j.all).any(|j| {
                        j.host == r.host
                            && j.session == r.session
                            && now.saturating_sub(j.posted) >= t
                    })
                })
        });
        let unresolved = shown
            .iter()
            .filter(|r| !names.contains_key(&(r.host.as_str(), r.session.as_str())))
            .map(|r| format!("{}/{}", r.host, r.session).replace(char::is_control, "?"))
            .collect();
        Self {
            rows,
            unresolved,
            names,
            everyone,
            items: list(&asked, all).and_then(
                |(items, cut)| {
                    if cut {
                        Err("truncated")
                    } else {
                        Ok(items)
                    }
                },
            ),
            jobs,
            escalations,
            timeout,
            now,
            stale,
        }
    }

    /// The boards the squad of `row` watches: where its text dispatches are tracked.
    fn watched(&self, row: &Listed) -> BTreeSet<String> {
        self.rows
            .iter()
            .filter(|r| row.squad.is_some() && r.squad == row.squad)
            .filter_map(|r| Some(parse_wake_on(r.wake_on.as_deref()?).ok()?.0))
            .collect()
    }

    /// Why numbers are unknown, one line each on stderr.
    pub fn explain(&self) {
        if let Err(e) = self.items {
            let why = match e {
                "unsupported" => "llm4cc or the board's Worker is too old",
                "truncated" => "the list did not fit one reply",
                _ => "llm4cc could not list them",
            };
            eprintln!("fleet inbox status: dispatch list {e}: {why}");
        }
        for row in &self.unresolved {
            eprintln!(
                "fleet inbox status: {row}: its AIB names cannot be resolved, dispatches unknown"
            );
        }
        if let Err(e) = self.timeout {
            eprintln!("fleet inbox status: {e}, overdue unknown");
        }
    }

    pub fn of(&self, row: &Listed) -> Counts {
        let mine = self.names.get(&(row.host.as_str(), row.session.as_str()));
        let (dispatch, marks) = match (&self.items, mine) {
            (Ok(items), Some(mine)) => ("ok", Some((items, mine))),
            (Ok(_), None) => ("unavailable", None),
            (Err(e), _) => (*e, None),
        };
        let past = |since_ms: u64| {
            self.timeout
                .ok()
                .map(|t| (self.now * 1000).saturating_sub(since_ms) >= t.saturating_mul(1000))
        };
        let escalated = self.escalated(row, marks);
        let listed: Option<Vec<&Item>> = marks.map(|(items, mine)| {
            items
                .iter()
                .filter(|i| matches!(i.state, State::Open | State::Accepted))
                .filter(|i| i.belongs(mine, &self.everyone))
                .collect()
        });
        let count = |state| {
            listed
                .as_ref()
                .map(|l| l.iter().filter(|i| i.state == state).count())
        };
        let overdue = (|| {
            let (items, mine) = marks?;
            let timeout = self.timeout.ok()?;
            let marked = listed
                .as_ref()?
                .iter()
                .filter(|i| i.state == State::Open && past(i.marked_at) == Some(true))
                .count();
            // a mark of this row's on the same message, in any state, replaces the job
            let jobs = self.jobs.as_ref()?;
            // without a squad nothing says which boards could hold a job of this row
            if !jobs.bad.is_empty()
                && (row.squad.is_none() || !jobs.bad.is_disjoint(&self.watched(row)))
            {
                return None;
            }
            let texts = jobs
                .all
                .iter()
                .filter(|j| j.host == row.host && j.session == row.session)
                .filter(|j| self.now.saturating_sub(j.posted) >= timeout)
                .filter(|j| {
                    !items
                        .iter()
                        .any(|i| i.board == j.board && i.id == j.id && i.concerns(mine))
                })
                .map(|j| (&j.board, j.id))
                .collect::<BTreeSet<_>>()
                .len();
            Some(marked + texts)
        })();
        let oldest_waiting = listed.as_ref().and_then(|l| {
            l.iter()
                .filter(|i| i.state == State::Open)
                .min_by_key(|i| (i.marked_at, i.id))
                .map(|i| Waiting {
                    board: i.board.clone(),
                    id: i.id,
                    since: i.marked_at,
                })
        });
        let dispatches = listed.as_ref().map(|l| {
            l.iter()
                .map(|i| {
                    let recorded = self
                        .escalations
                        .as_ref()
                        .map(|e| e.of(row).any(|r| r.board == i.board && r.id == i.id));
                    Listing {
                        board: i.board.clone(),
                        id: i.id,
                        each: i.each.clone(),
                        state: i.state,
                        assignee: i.assignee.clone(),
                        marked_at: i.marked_at,
                        accepted_at: i.accepted_at,
                        overdue: if i.state == State::Open {
                            past(i.marked_at)
                        } else {
                            Some(false)
                        },
                        escalated: match recorded {
                            Some(true) => Some(i.state == State::Open),
                            Some(false) => escalated.map(|_| false),
                            None => None,
                        },
                    }
                })
                .collect()
        });
        Counts {
            dispatch,
            awaiting: count(State::Open),
            in_progress: count(State::Accepted),
            dispatches,
            oldest_waiting,
            overdue,
            escalated,
        }
    }

    /// The unclosed escalations of the row nobody has taken up since, known only where a patrol
    /// that records them has lately checked every board its squad watches.
    fn escalated(&self, row: &Listed, marks: Option<(&Vec<Item>, &Vec<String>)>) -> Option<usize> {
        let found = self.escalations.as_ref()?;
        let jobs = self.jobs.as_ref()?;
        let boards = self.watched(row);
        let fresh = |b: &String| {
            !found.bad.contains(b)
                && !jobs.bad.contains(b)
                && !jobs.unrecorded.contains(b)
                && found.covered.get(b).is_some_and(|&at| {
                    at <= self.now + 60 && self.now.saturating_sub(at) <= self.stale
                })
        };
        if boards.is_empty() || !boards.iter().all(fresh) {
            return None;
        }
        let records: Vec<&Record> = found.of(row).collect();
        if records.is_empty() {
            return Some(0);
        }
        let (items, mine) = marks?;
        Some(
            records
                .iter()
                .filter(|r| {
                    !items.iter().any(|i| {
                        i.board == r.board
                            && i.id == r.id
                            && i.state != State::Open
                            && i.concerns(mine)
                    })
                })
                .count(),
        )
    }
}
