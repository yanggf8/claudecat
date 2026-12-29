//! `claudecat fleet patrol` (design 3.3, 5.1-5.3): who patrols the fleet (the primary and the
//! backup, kept in `claudecat_fleet_patrol` on Turso's clock), the round itself (every host with
//! an enabled session row has `fleet ensure` run on it: on this machine directly, elsewhere over
//! ssh), the result file the notifier reads, and the checks `assign` makes before it writes.
//! Everything that starts a process is behind `Runner`; nothing here calls a notifier.
use crate::fleet_cmd::{fail, home, host_arg, open_store, with_store};
use crate::fleet_sessions::{check_key, check_ssh, parse_notify, printable, split_ssh, ListedHost};
use crate::fleet_store::{
    execute, idle_text, int_arg, sleep_state, text_arg, Http, Row, SleepReading, SleepState,
    SleepTold, Store, WakeRecord, WakeTold,
};
use crate::fleet_view::{align, parse_rfc3339_utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PATROL_TABLE: &str = "claudecat_fleet_patrol";
/// `role` is the primary key; `host` is the machine holding the role. Every time in this table is
/// Turso's own clock: written by SQL, never passed in. `generation` counts the assignments: each
/// adds one, and a round may refresh only the assignment it began under.
pub const CREATE_PATROL_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_patrol (role TEXT PRIMARY KEY CHECK (role IN ('primary','backup')), host TEXT NOT NULL, heartbeat_at TEXT NOT NULL, effective_at TEXT NOT NULL, assigned_by TEXT NOT NULL, assigned_at TEXT NOT NULL, generation INTEGER NOT NULL DEFAULT 0)";
/// Both roles in order, each with its ages in seconds as Turso computes them.
pub const SELECT_PATROL_SQL: &str = "SELECT role, host, heartbeat_at, CAST(strftime('%s','now') - strftime('%s',heartbeat_at) AS INTEGER) AS heartbeat_age, effective_at, CAST(strftime('%s','now') - strftime('%s',effective_at) AS INTEGER) AS effective_age, assigned_by, assigned_at, generation FROM claudecat_fleet_patrol ORDER BY role";
/// Both roles in one statement, which is one transaction: both heartbeats start at the moment of
/// assigning (the grace of a new assignment), and each row's generation is the one it had plus
/// one, in the same statement. Args: primary host, who assigns, backup host, who assigns. No
/// time is bound.
pub const ASSIGN_SQL: &str = "INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at, generation) VALUES ('primary', ?, strftime('%Y-%m-%dT%H:%M:%SZ','now'), strftime('%Y-%m-%dT%H:%M:%SZ','now'), ?, strftime('%Y-%m-%dT%H:%M:%SZ','now'), 0), ('backup', ?, strftime('%Y-%m-%dT%H:%M:%SZ','now'), strftime('%Y-%m-%dT%H:%M:%SZ','now'), ?, strftime('%Y-%m-%dT%H:%M:%SZ','now'), 0) ON CONFLICT(role) DO UPDATE SET host = excluded.host, heartbeat_at = excluded.heartbeat_at, effective_at = excluded.effective_at, assigned_by = excluded.assigned_by, assigned_at = excluded.assigned_at, generation = claudecat_fleet_patrol.generation + 1";
/// The end of a round of the machine that holds `role`, and of a backup's standing by. Args: 1
/// when this round is effective -- it reached a remote host, or attempted no remote at all
/// (then `effective_at` moves too; a backup that stands by is not effective, so only its
/// heartbeat moves), the role, the host, the generation the round began under. A machine
/// that was replaced in its role meanwhile, or replaced and given the role back as a new
/// assignment, matches no row and refreshes nothing. No time is bound.
pub const HEARTBEAT_SQL: &str = "UPDATE claudecat_fleet_patrol SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%SZ','now'), effective_at = CASE WHEN ? = 1 THEN strftime('%Y-%m-%dT%H:%M:%SZ','now') ELSE effective_at END WHERE role = ? AND host = ? AND generation = ?";
/// The hosts that have something to patrol: at least one enabled session row.
pub const SELECT_ENABLED_HOSTS_SQL: &str =
    "SELECT DISTINCT host FROM claudecat_fleet_sessions_v2 WHERE enabled = 1 ORDER BY host";
/// Whether the role table has its `generation` column: one row when it has. A table that is not
/// there has none, and says nothing (no row).
pub const GENERATION_THERE_SQL: &str =
    "SELECT name FROM pragma_table_info('claudecat_fleet_patrol') WHERE name = 'generation'";
/// Gives a role table made without it the `generation` column: 0 for the rows that are already
/// there, which is the generation a round that begins now reads. Once the column is there the
/// statement fails with `duplicate column`.
pub const ADD_GENERATION_SQL: &str =
    "ALTER TABLE claudecat_fleet_patrol ADD COLUMN generation INTEGER NOT NULL DEFAULT 0";

/// Written at the end of every round that ran (5.2 step 4), for the notifier: in the data dir.
pub const RESULT_FILE: &str = "fleet-patrol-result.json";
/// A heartbeat older than this means the role's machine is stalled; an effective round older
/// than this means the primary is (the backup's `effective_at` moves only when it takes over, so
/// while it stands by it is old and well).
pub const STALE_AFTER_SECS: i64 = 30 * 60;
/// The reason of the round in which the backup takes over.
pub const TAKEOVER: &str = "primary 停擺";
/// What runs on every other host. A constant: no value from Turso is in it (4.5). `sh -c`
/// because the login shells are zsh, which expands `=name`.
pub const REMOTE_COMMAND: &str = "sh -c \"exec \\\"$HOME/.cargo/bin/claudecat\\\" fleet ensure\"";
/// What asks a host this round did not reach to report: a constant like `REMOTE_COMMAND`,
/// nothing from Turso in it. A plain `fleet push` there, so the host tells the fleet of
/// itself again and the next round patrols it as any other.
pub const PUSH_COMMAND: &str = "sh -c \"exec \\\"$HOME/.cargo/bin/claudecat\\\" fleet push\"";
/// The most one asked host may take to answer the push; past it the child and its process
/// group are killed and reaped. All asked hosts run at the same time, so the whole step
/// takes about this long, not the sum over hosts. Room for the push's own 10 s, the `wrangler
/// whoami` it may run once a day before them (`fleet_tools::LOGIN_PROBE_BUDGET`) and the ssh.
pub const PUSH_TIMEOUT: Duration = Duration::from_secs(75);
/// The most one host may take; past it the child and its process group are killed.
pub const HOST_TIMEOUT: Duration = Duration::from_secs(600);
/// The round's budget. Once this much of `fleet patrol` has run (what it reads from Turso
/// included) no host is started any more: the rest are `SKIPPED`, which is an error and is told
/// of. A host started just in time is left to end by itself, within `HOST_TIMEOUT`.
pub const ROUND_BUDGET: Duration = Duration::from_secs(2 * 60 * 60);
/// What the round has after its budget to write what it came to.
const ROUND_MARGIN: Duration = Duration::from_secs(5 * 60);
/// How long the sleep-state posting at the end of a round may take, from the moment the step
/// begins. Well inside `ROUND_MARGIN`: once this much of the step is used no further post is
/// started, and what is left is told by the next round.
pub(crate) const SLEEP_POST_BUDGET: Duration = Duration::from_secs(60);
/// The margin past a post's own timeout for its kill and reap: what the end step's outer
/// deadline (`sleep_post_outer_timeout`) adds beyond `bound` + the post timeout.
pub(crate) const SLEEP_POST_KILL_MARGIN: Duration = Duration::from_secs(5);
/// The outer deadline of the end step for a given inner `bound`: the bound, plus the
/// whole timeout of one board post (a post started just before the bound is used up
/// still ends inside its own timeout, kill and reap included), plus
/// `SLEEP_POST_KILL_MARGIN`. Past it only a hung database call or DNS resolution can
/// hold the step, there being no bound of their own; the thread is then given up at
/// the outer deadline, never while a post is running. For a real round's bound it
/// stays well inside `ROUND_MARGIN`, with the push step before it (asserted).
fn sleep_post_outer_timeout(bound: Duration) -> Duration {
    bound + crate::fleet_wake::POST_TIMEOUT + SLEEP_POST_KILL_MARGIN
}
/// How long the captains' part of a round may begin new posts. It runs beside the sleep posting,
/// under the same bounds, so it adds nothing to what `ROUND_MARGIN` has to hold.
const CAPTAINS_BUDGET: Duration = SLEEP_POST_BUDGET;
/// What the unit's `TimeoutStartSec=` says (README): the budget, then the whole `HOST_TIMEOUT` of
/// the last host (started just before the budget was spent), then the margin. Without a timeout
/// of its own the unit has systemd's default, 90 s, and a longer round is killed before it writes
/// anything. The unit template test holds the README to this figure.
pub const UNIT_TIMEOUT: Duration =
    Duration::from_secs(ROUND_BUDGET.as_secs() + HOST_TIMEOUT.as_secs() + ROUND_MARGIN.as_secs());
/// The unit the patrol timer hands its failures to (5.3); its file is what `check` looks for.
pub const NOTIFY_UNIT: &str = "claudecat-fleet-patrol-notify.service";
/// What the notifier needs in `~/.secrets`; only whether it is there is ever told.
pub const SECRET_KEY: &str = "AI_BOARD_KEY";
/// How a line of a secrets file says that the key has a value:
/// `[blank]*(export[blank]+)?KEY=<value>`, with `{}` where the key's name goes. The value begins
/// with a character that is neither blank nor a quote, or with a quote behind which, after any
/// blanks, stands a character that is neither blank nor that quote. So `KEY=`, `KEY=""`,
/// `KEY=''`, `KEY="   "` and `KEY= x` (a shell reads that as an empty key, then a command) are no
/// value, and a commented line is no line at all. An ERE: the far side's `grep -E` reads it in
/// `READY_COMMAND`, and this machine reads the same text with the `regex` crate
/// (`secret_present`), so there is one rule on both sides.
pub const KEY_LINE: &str = r#"^[[:blank:]]*(export[[:blank:]]+)?{}=([^[:blank:]"']|"[[:blank:]]*[^[:blank:]"]|'[[:blank:]]*[^[:blank:]'])"#;
/// What `check` runs on every other host: one constant, by the patrol's own road and runner (4.5:
/// nothing from Turso is in it), wrapped for the login shells that are zsh: that shell reads the
/// script in single quotes (a `'` of the script is `'\''`), and the `sh` that runs the script
/// reads the expression in double quotes (a `"` is `\"`). The expression is `KEY_LINE`, given to
/// `grep -qE`: a POSIX ERE, and nothing printed, ever. The status is all that is read: 0 the
/// machine can notify, 10 the notification unit's file is not there, 11 the key is not in
/// `~/.secrets` there. What the far side prints is dropped (`Runner::ssh`).
pub const READY_COMMAND: &str = r#"sh -c 'test -f "$HOME/.config/systemd/user/claudecat-fleet-patrol-notify.service" || exit 10; grep -qE "^[[:blank:]]*(export[[:blank:]]+)?AI_BOARD_KEY=([^[:blank:]\"'\'']|\"[[:blank:]]*[^[:blank:]\"]|'\''[[:blank:]]*[^[:blank:]'\''])" "$HOME/.secrets" 2>/dev/null || exit 11; exit 0'"#;
/// Status of the readiness check (`READY_COMMAND`): the notification unit's file is not there.
pub const READY_UNIT_MISSING: i32 = 10;
/// Status of the readiness check: the key is not in `~/.secrets` there, by the rule of `KEY_LINE`.
pub const READY_KEY_MISSING: i32 = 11;
/// What is kept of one round for the next, per host: its own file, in the data dir. The result
/// file is each round's own and is written by a round that cannot begin too (with no hosts, so
/// that the notifier tells of it); the history is not touched by one of those.
pub const HISTORY_FILE: &str = "fleet-patrol-history.json";
/// The lock of the rounds on this machine, in the data dir: one round at a time.
pub const LOCK_FILE: &str = "fleet-patrol.lock";

/// One host as the last round that ran left it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHistory {
    pub host: String,
    pub result: String,
    pub consecutive: u32,
    /// Rounds in a row the ssh to it failed (`count_ssh_down`).
    #[serde(default, skip_serializing_if = "none_down")]
    pub ssh_down: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde calls it by reference
fn none_down(rounds: &u32) -> bool {
    *rounds == 0
}

/// The history file: each host of the last round that ran.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatrolHistory {
    #[serde(default)]
    pub hosts: Vec<HostHistory>,
}

impl PatrolHistory {
    /// The history once a round came to `hosts`: nothing of a host that was not in it is kept.
    pub fn after(hosts: &[HostResult]) -> PatrolHistory {
        PatrolHistory {
            hosts: hosts
                .iter()
                .map(|h| HostHistory {
                    host: h.host.clone(),
                    result: h.result.clone(),
                    consecutive: h.consecutive,
                    ssh_down: 0,
                })
                .collect(),
        }
    }

    /// Count the rounds in a row whose ssh failed, once this round's are known, those that ask a
    /// silent host to push too. A round that reached the host, or did not try, starts it again.
    fn count_ssh_down(
        &mut self,
        previous: &[HostHistory],
        hosts: &[HostResult],
        observations: &[SshObservation],
    ) {
        for h in &mut self.hosts {
            let down = hosts
                .iter()
                .any(|r| r.host == h.host && matches!(r.result.as_str(), UNREACHABLE | SILENT))
                && observations.iter().any(|o| o.host == h.host && !o.up);
            let before = previous.iter().find(|p| p.host == h.host);
            h.ssh_down = match down {
                true => before.map_or(0, |p| p.ssh_down).saturating_add(1),
                false => 0,
            };
        }
    }

    /// The hosts that could not be reached for `UNREACHABLE_ROUNDS` in a row.
    fn long_unreachable(&self) -> Vec<String> {
        self.hosts
            .iter()
            .filter(|h| h.ssh_down >= UNREACHABLE_ROUNDS)
            .map(|h| h.host.clone())
            .collect()
    }

    /// As the result file is written: whole, private (0600 from its creation), renamed into place.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(self).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        crate::fleet_ensure::write_private(path, &bytes)
    }
}

/// The history file as the last round that ran wrote it; what cannot be read is no history,
/// which is never a failure.
pub fn read_history(path: &Path) -> PatrolHistory {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap_or_default()).unwrap_or_default()
}

pub const OK: &str = "ok";
pub const ERROR: &str = "error";
/// Exit 3 of a remote ensure: busy or attended. Never an error.
pub const ATTENTION: &str = "attention";
/// Exit 4 (4.8): a Claude there runs without the remote control its row asks for. An error, so
/// that it is told of: Claude Code restarting itself drops it, and nothing else would say so.
pub const NO_RC: &str = "no-rc";
/// Exit 2: the host's claudecat is too old to have `ensure`.
pub const TOO_OLD: &str = "too-old";
/// Exit 127: claudecat is not installed there.
pub const NOT_INSTALLED: &str = "not-installed";
/// ssh exit 255. An error only on the third round in a row.
pub const UNREACHABLE: &str = "unreachable";
/// The host's ssh row cannot be used: it was not run.
pub const INVALID: &str = "invalid";
pub const TIMEOUT: &str = "timeout";
pub const UNREACHABLE_ROUNDS: u32 = 3;
/// Not started: the round's budget (`ROUND_BUDGET`) was spent before this host's turn came.
pub const SKIPPED: &str = "skipped";
/// Why a host is `SKIPPED`.
pub const BUDGET_SPENT: &str = "round budget";
/// Not reached this round: another host that has not reported a snapshot for over
/// `SILENT_DAYS_DEFAULT` days (or has none). It is neither an error nor `attention`: the round
/// exits as it would if the host were not counted, and the host is patrolled again once it
/// reports.
pub const SILENT: &str = "silent";
/// How many days of silence before another host stops being patrolled, in days.
pub const SILENT_DAYS_ENV: &str = "CLAUDECAT_PATROL_SILENT_DAYS";
/// The silent limit where `SILENT_DAYS_ENV` says nothing usable.
pub const SILENT_DAYS_DEFAULT: u64 = 2;
const SECS_PER_DAY: u64 = 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Primary,
    Backup,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Primary => "primary",
            Role::Backup => "backup",
        }
    }

    fn parse(s: &str) -> Option<Role> {
        match s {
            "primary" => Some(Role::Primary),
            "backup" => Some(Role::Backup),
            _ => None,
        }
    }
}

/// One row of `claudecat_fleet_patrol` as it was read back: the fields as Turso sent them, the
/// two ages in seconds by Turso's clock, and `state` `ok` or `invalid` with `reason`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatrolRow {
    pub role: String,
    pub host: String,
    pub heartbeat_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_age: Option<i64>,
    pub effective_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_age: Option<i64>,
    pub assigned_by: String,
    pub assigned_at: String,
    /// How many assignments the role had, this one included, when the row was read.
    pub generation: Option<i64>,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What this machine does this round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to do; the line says why. Exit 0.
    Idle(String),
    /// The backup while the primary's last effective round is fresh: no round, but its own
    /// heartbeat is written, so that `show` can tell a backup that stands by from one that died.
    /// Exit 0. `generation` is carried as `Patrol` carries it.
    Standby { generation: i64 },
    /// Patrol as `role`; `reason` is put in the result file when the round is a takeover.
    /// `generation` is the one of this machine's row as it was read: what that row must still say
    /// when the round ends.
    Patrol {
        role: Role,
        reason: Option<&'static str>,
        generation: i64,
    },
}

/// How one host is reached this round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    /// This machine: the same binary, `fleet ensure`, as a child process.
    Local,
    Ssh(Vec<String>),
    /// Not reached this round: the reason it has been silent (`SILENT`).
    Silent(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    /// `Err` says why the host cannot be run; it is then reported and never run.
    pub call: Result<Call, String>,
}

/// How a run ended. `None` in `Exited`: killed by a signal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Exited(Option<i32>),
    /// It did not end in time; it and its process group were killed.
    TimedOut,
    NotRun(String),
}

/// Starts programs. `local` is `fleet ensure` on this machine, whose report goes on as it is.
pub trait Runner {
    fn ssh(&self, program: &Path, argv: &[String], timeout: Duration) -> Outcome;
    fn local(&self, program: &Path, argv: &[String], timeout: Duration) -> Outcome {
        self.ssh(program, argv, timeout)
    }
    /// Every call at the same time, each within `timeout`: one outcome per call, in order.
    /// The default runs them one after another; the machine's runner starts them all.
    fn ssh_many(&self, program: &Path, calls: &[Vec<String>], timeout: Duration) -> Vec<Outcome> {
        calls
            .iter()
            .map(|argv| self.ssh(program, argv, timeout))
            .collect()
    }
}
/// How much of the round is spent, by the clock the round was given.
pub trait Clock {
    fn elapsed(&self) -> Duration;
}

/// The clock of a real round: from the moment `fleet patrol` began.
pub struct SystemClock(pub std::time::Instant);

impl Clock for SystemClock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostResult {
    pub host: String,
    pub result: String,
    pub reason: String,
    /// Rounds in a row this host came to this result.
    pub consecutive: u32,
}

/// The result file: this machine, its role, the round's reason if any, and each host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatrolResult {
    #[serde(default)]
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub hosts: Vec<HostResult>,
}

#[derive(Debug, Default)]
pub struct Round {
    pub hosts: Vec<HostResult>,
    /// A remote host was reached: ssh ended by exiting with a code of its own, which 255 is not.
    /// Ensure run on this machine does not count (5.1).
    pub reached: bool,
    /// A remote host was attempted this round: ssh was run for it, would have been run had
    /// the budget lasted, or its row cannot be used. A silent host is not attempted, and
    /// ensure run on this machine is not a remote attempt. The push at the end of the round
    /// never changes this (or `reached`): it is only asked of hosts neither set names.
    pub attempted_remote: bool,
    /// The remote hosts this round reached: ssh ended by exiting with a code of its own.
    pub reached_hosts: Vec<String>,
    /// The remote hosts whose ssh failed this round (255, killed, timed out, or never
    /// started): asking them to push would only fail again in the same round.
    pub ssh_failed_hosts: Vec<String>,
}

pub struct RoundEnv<'a> {
    pub targets: Vec<Target>,
    /// The hosts as the last round that ran left them: where the consecutive counts come from.
    pub previous: Vec<HostHistory>,
    pub runner: &'a dyn Runner,
    pub ssh: PathBuf,
    pub claudecat: Result<PathBuf, String>,
    pub timeout: Duration,
    /// How much of the round is spent.
    pub clock: &'a dyn Clock,
    /// `ROUND_BUDGET`: past it nothing is started.
    pub budget: Duration,
}

/// One line of `fleet patrol check`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub subject: String,
    pub said: Result<(), String>,
}

pub struct CheckEnv<'a> {
    pub hosts: Vec<ListedHost>,
    pub me: String,
    /// Only this host; `None` is every row of the hosts table.
    pub only: Option<String>,
    pub runner: &'a dyn Runner,
    pub ssh: PathBuf,
    pub timeout: Duration,
    /// Where this user's systemd units are; `None` when it cannot be told.
    pub unit_dir: Option<PathBuf>,
    /// The secrets file; `None` when it cannot be told.
    pub secrets: Option<PathBuf>,
}

/// A text cell as Turso sent it; `None` when it is not there or not text.
fn text(row: &Value, i: usize) -> Option<String> {
    row.get(i).filter(|c| c["type"] == "text")?["value"]
        .as_str()
        .map(str::to_owned)
}

/// An integer cell (Turso sends its decimal digits); `None` unless it is one.
fn integer(row: &Value, i: usize) -> Option<i64> {
    let c = row.get(i).filter(|c| c["type"] == "integer")?;
    c["value"]
        .as_str()
        .and_then(|digits| digits.parse().ok())
        .or_else(|| c["value"].as_i64())
}

fn kind(cell: &Value) -> &str {
    cell["type"].as_str().unwrap_or("another type")
}

/// One row as Turso sent it, held to 3.3. Whatever is wrong with it, it comes back `invalid`
/// with the reason: a role table with a row that cannot be read is one nobody may act on.
pub fn read_patrol_row(row: &Value) -> PatrolRow {
    const COLUMNS: [(&str, bool); 9] = [
        ("role", false),
        ("host", false),
        ("heartbeat_at", false),
        ("heartbeat_age", true),
        ("effective_at", false),
        ("effective_age", true),
        ("assigned_by", false),
        ("assigned_at", false),
        ("generation", true),
    ];
    let mut clauses: Vec<String> = Vec::new();
    for (i, (name, an_age)) in COLUMNS.iter().enumerate() {
        let Some(cell) = row.get(i).filter(|c| c.is_object()) else {
            clauses.push(format!("{name} is missing"));
            continue;
        };
        let wanted = if *an_age { "integer" } else { "text" };
        if cell["type"] != wanted {
            clauses.push(format!("{name} is not {wanted} ({})", kind(cell)));
        }
    }
    let role = text(row, 0).unwrap_or_default();
    let host = text(row, 1).unwrap_or_default();
    if !clauses.is_empty() {
        // the cells are not what the rules are about; they are shown as they are
    } else if Role::parse(&role).is_none() {
        clauses.push(format!(
            "role `{}` is not primary or backup",
            printable(&role)
        ));
    } else if let Err(e) = check_key("host", &host) {
        clauses.push(e);
    }
    let readable = clauses.is_empty();
    PatrolRow {
        state: if readable { "ok" } else { "invalid" },
        reason: (!readable).then(|| format!("cannot be read: {}", clauses.join("; "))),
        role: printable(&role),
        host: printable(&host),
        heartbeat_at: text(row, 2).unwrap_or_default(),
        heartbeat_age: integer(row, 3),
        effective_at: text(row, 4).unwrap_or_default(),
        effective_age: integer(row, 5),
        assigned_by: text(row, 6).unwrap_or_default(),
        assigned_at: text(row, 7).unwrap_or_default(),
        generation: integer(row, 8),
    }
}

/// Whether the look (`GENERATION_THERE_SQL`) came back with a row: the column is there. A reply
/// without rows is not a no: the ALTER is asked then, and cannot hurt.
fn generation_there(result: &Value) -> bool {
    result["response"]["result"]["rows"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty())
}

impl<H: Http> Store<'_, H> {
    /// The role table as this build reads it, made sure of before anything else is asked of it:
    /// made if there is none, and given `generation` if an earlier build of this branch made it
    /// without (`2517dd8` did: on such a table every statement here fails with `no such column`).
    /// It may be run as often and from as many machines as there are: a column that turns out to
    /// be there already is done. One pipeline more per patrol command: a statement that needs the
    /// column cannot be sent before it is known whether there is one.
    fn ensure_patrol_table(&self) -> Result<(), String> {
        let looked = self.pipeline(vec![
            execute(CREATE_PATROL_SQL),
            execute(GENERATION_THERE_SQL),
        ]);
        match looked {
            Ok(results) if generation_there(&results[1]) => Ok(()),
            // made by an earlier build, without the column
            Ok(_) => self.add_generation(),
            // Answered, but refused (a database that does not know `pragma_table_info`): the ALTER
            // is asked instead, and says itself whether the column was already there
            Err(e) if e.starts_with(crate::fleet_store::STATEMENT_FAILED) => self
                .add_generation()
                .map_err(|added| format!("{e}; and the column cannot be added: {added}")),
            // not reached at all: not asked a second time, which would only wait for it again
            Err(e) => Err(e),
        }
    }

    /// Adds the column; a `duplicate column` is the column added by another machine between the
    /// look and this, which is the same thing done.
    fn add_generation(&self) -> Result<(), String> {
        match self.pipeline(vec![execute(ADD_GENERATION_SQL)]) {
            Ok(_) => Ok(()),
            Err(e) if e.contains("duplicate column") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The two roles as Turso has them, with their ages by Turso's clock. A reply without the
    /// rows is not an empty table: nothing can then be told of the roles.
    pub fn list_patrol(&self) -> Result<Vec<PatrolRow>, String> {
        self.ensure_patrol_table()?;
        let results =
            self.pipeline(vec![execute(CREATE_PATROL_SQL), execute(SELECT_PATROL_SQL)])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the role table".to_owned())?;
        Ok(rows.iter().map(read_patrol_row).collect())
    }

    pub fn assign_patrol(&self, primary: &str, backup: &str, by: &str) -> Result<(), String> {
        self.ensure_patrol_table()?;
        // 5.1: both roles in one statement, which no engine can half do
        self.pipeline(vec![
            execute(CREATE_PATROL_SQL),
            json!({"type": "execute", "stmt": {"sql": ASSIGN_SQL, "args": [
                text_arg(primary), text_arg(by), text_arg(backup), text_arg(by)]}}),
        ])
        .map(|_| ())
    }

    pub fn patrol_heartbeat(
        &self,
        role: Role,
        host: &str,
        generation: i64,
        effective: bool,
    ) -> Result<u64, String> {
        self.ensure_patrol_table()?;
        let update = json!({"type": "execute", "stmt": {"sql": HEARTBEAT_SQL,
            "args": [int_arg(i64::from(u8::from(effective))), text_arg(role.as_str()), text_arg(host), int_arg(generation)]}});
        let results = self.pipeline(vec![execute(CREATE_PATROL_SQL), update])?;
        let count = &results[1]["response"]["result"]["affected_row_count"];
        count
            .as_u64()
            .or_else(|| count.as_str().and_then(|s| s.parse().ok()))
            .ok_or_else(|| "Turso reply is missing affected_row_count".to_owned())
    }

    pub fn enabled_hosts(&self) -> Result<Vec<String>, String> {
        let results = self.pipeline(vec![
            execute(crate::fleet_sessions::CREATE_SESSIONS_SQL),
            execute(SELECT_ENABLED_HOSTS_SQL),
        ])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the session table".to_owned())?;
        Ok(rows.iter().filter_map(|row| text(row, 0)).collect())
    }
}

/// 5.1: what this machine does this round. A row that cannot be read makes the whole table one
/// that cannot be acted on.
pub fn decide(rows: &[PatrolRow], me: &str) -> Result<Decision, String> {
    if let Some(bad) = rows.iter().find(|r| r.state != "ok") {
        return Err(format!(
            "the role table cannot be read: {} (role `{}`)",
            bad.reason.as_deref().unwrap_or("invalid"),
            printable(&bad.role)
        ));
    }
    let of = |role: Role| rows.iter().find(|r| r.role == role.as_str());
    let generation = |role: Role| {
        of(role)
            .and_then(|r| r.generation)
            .ok_or_else(|| format!("the {} row's generation cannot be read", role.as_str()))
    };
    if of(Role::Primary).is_some_and(|r| r.host == me) {
        return Ok(Decision::Patrol {
            role: Role::Primary,
            reason: None,
            generation: generation(Role::Primary)?,
        });
    }
    if of(Role::Backup).is_none_or(|r| r.host != me) {
        return Ok(Decision::Idle(
            "this machine is neither the primary nor the backup: nothing to do".to_owned(),
        ));
    }
    // The backup looks at the primary's last effective round, not at its heartbeat: a
    // primary that reaches Turso but attempts a remote and reaches none is stalled all the
    // same (one that attempts no remote at all, every other host being silent, is effective).
    let takeover = match of(Role::Primary) {
        None => Some((TAKEOVER, None)),
        Some(primary) => {
            let age = primary.effective_age.ok_or_else(|| {
                format!(
                    "the primary's last effective round cannot be dated ({})",
                    primary.reason.as_deref().unwrap_or("no age")
                )
            })?;
            (age > STALE_AFTER_SECS).then_some((TAKEOVER, Some(age)))
        }
    };
    Ok(match takeover {
        Some((reason, _)) => Decision::Patrol {
            role: Role::Backup,
            reason: Some(reason),
            generation: generation(Role::Backup)?,
        },
        // the primary is well: no round, and the backup's heartbeat is written all the same,
        // else `show` could not tell a backup that stands by from one that died
        None => Decision::Standby {
            generation: generation(Role::Backup)?,
        },
    })
}

/// What the round of a backup that stands by says.
fn standby_line() -> String {
    format!(
        "backup: the primary patrolled effectively within {} minutes: nothing to do",
        STALE_AFTER_SECS / 60
    )
}

/// Past the limit by Turso's clock; an age that cannot be told is not called stale here (a row
/// without one cannot be read at all).
pub fn is_stale(age: Option<i64>) -> bool {
    age.is_some_and(|a| a > STALE_AFTER_SECS)
}

/// 5.2 step 2, as the argument vector the ssh program is given after its own name (no shell of
/// this machine is in the way): the options, the port only when there is one, `--`, the
/// destination, the command. The program's name is not in it: OpenSSH reads the first word that
/// is no option as the destination. `Err` for a row that is not `user@host[:port]`.
pub fn ssh_argv(ssh: &str, command: &str) -> Result<Vec<String>, String> {
    let (user, host, port) = split_ssh(ssh)
        .ok_or_else(|| format!("ssh must be `user@host[:port]`, got {}", printable(ssh)))?;
    let mut argv: Vec<String> = [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=4",
    ]
    .map(String::from)
    .to_vec();
    if let Some(port) = port {
        argv.extend(["-p".to_owned(), port.to_string()]);
    }
    argv.extend([
        "--".to_owned(),
        format!("{user}@{host}"),
        command.to_owned(),
    ]);
    Ok(argv)
}

/// 5.2 step 3, by exit code. `None`: killed by a signal.
pub fn classify(code: Option<i32>) -> &'static str {
    match code {
        Some(0) => OK,
        Some(1) => ERROR,
        Some(2) => TOO_OLD,
        Some(3) => ATTENTION,
        Some(crate::fleet_ensure::NO_RC_EXIT) => NO_RC,
        // a claude that could not be woken, or sits in a dialog: a person is to look at it
        Some(crate::fleet_ensure::WAKE_EXIT) => ATTENTION,
        Some(127) => NOT_INSTALLED,
        Some(255) => UNREACHABLE,
        Some(_) | None => ERROR,
    }
}

/// What the result of a run says, the same from round to round (the notifier keeps apart what
/// it has already told by host and reason).
fn reason(result: &str, code: Option<i32>, timeout: Duration) -> String {
    let exit = code
        .map(|c| format!("exit {c}"))
        .unwrap_or_else(|| "killed by a signal".to_owned());
    match result {
        ATTENTION if code == Some(crate::fleet_ensure::WAKE_EXIT) => format!(
            "ensure answered {exit}: a session could not be woken or sits in a dialog (`claudecat fleet sessions` shows it in WAKE)"
        ),
        ATTENTION => format!("ensure answered {exit}: a session is busy or attended"),
        ERROR if code == Some(crate::fleet_ensure::POSTCHECK_FAILED) => format!(
            "ensure answered {exit}: a session has no running claude after ensure (its notify boards were told)"
        ),
        NO_RC => format!(
            "ensure answered {exit}: a session runs claude with remote control off (`claudecat fleet ensure --dry-run` there names it)"
        ),
        TOO_OLD => format!("the claudecat there is too old to have `ensure` ({exit})"),
        NOT_INSTALLED => format!("claudecat is not installed there ({exit})"),
        UNREACHABLE => format!("ssh could not reach it ({exit})"),
        TIMEOUT => format!("did not end within {} s and was killed", timeout.as_secs()),
        _ => format!("ensure answered {exit}"),
    }
}

/// Rounds in a row `host` came to `result`.
pub fn consecutive(previous: &[HostHistory], host: &str, result: &str) -> u32 {
    previous
        .iter()
        .find(|h| h.host == host && h.result == result)
        .map_or(1, |h| h.consecutive.saturating_add(1))
}

/// Whether a result makes the round's exit 1. `unreachable` does only on its third round in a
/// row; `attention` (3) and `silent` never do. `skipped` does: a host the round did not come to
/// is not one it found well, where a `silent` one was not expected to be come to at all.
pub fn is_error(result: &str, consecutive: u32) -> bool {
    match result {
        ERROR | NO_RC | TOO_OLD | NOT_INSTALLED | INVALID | TIMEOUT | SKIPPED => true,
        UNREACHABLE => consecutive >= UNREACHABLE_ROUNDS,
        _ => false,
    }
}

/// `SILENT_DAYS_ENV` in days: a positive whole number, `SILENT_DAYS_DEFAULT` where it is not
/// set; where it is set to anything else that value is ignored after `warn` says one line (the
/// whole line, as the caller prints it): a patrol never fails for it.
pub fn silent_days(get: &dyn Fn(&str) -> Option<String>, warn: &dyn Fn(&str)) -> u64 {
    let Some(said) = get(SILENT_DAYS_ENV) else {
        return SILENT_DAYS_DEFAULT;
    };
    match said.parse::<u64>() {
        Ok(n) if n > 0 => n,
        _ => {
            warn(&format!(
                "fleet patrol: {SILENT_DAYS_ENV} is `{}`, not a positive whole number: ignored, using {SILENT_DAYS_DEFAULT}",
                printable(&said)
            ));
            SILENT_DAYS_DEFAULT
        }
    }
}

/// Why `host` is not patrolled this round, or `None` when it is: another machine whose last
/// snapshot in `claudecat_fleet` (at `reported_at`, seconds since the epoch) is older than
/// `silent_days` days, or that has none (`reported_at` `None`, which is also what a snapshot
/// whose time cannot be read comes to: it cannot be told fresh, so it is not reached). Exactly
/// `silent_days` days old is not older, so it is still patrolled. This machine is never
/// silent, however old its own last report is: it reports when it runs.
pub fn silent_reason(
    host: &str,
    me: &str,
    reported_at: Option<u64>,
    now: u64,
    silent_days: u64,
) -> Option<String> {
    if host == me {
        return None;
    }
    let Some(at) = reported_at else {
        return Some(format!(
            "no report: not patrolled until it reports again ({SILENT_DAYS_ENV}={silent_days})"
        ));
    };
    let age = now.saturating_sub(at);
    (age > silent_days.saturating_mul(SECS_PER_DAY)).then(|| {
        format!(
            "no report for {} d: not patrolled until it reports again ({SILENT_DAYS_ENV}={silent_days})",
            age / SECS_PER_DAY
        )
    })
}

/// Every host with an enabled session row, in order, except those on macOS: how each is reached.
/// This machine runs ensure itself; another is reached by its own row, held to 3.2 again. A row
/// that cannot be used is an `Err` here, so it is reported and never run. A host other than this
/// machine that `silent_reason` says has been silent is `Call::Silent` here, however its row
/// reads: it is not reached this round at all.
pub fn plan(
    enabled: &[String],
    hosts: &[ListedHost],
    me: &str,
    snapshots: &[Row],
    now: u64,
    silent_days: u64,
) -> Vec<Target> {
    let macos: Vec<&str> = snapshots
        .iter()
        .filter(|r| r.snapshot.os == "macos")
        .map(|r| r.host.as_str())
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    enabled
        .iter()
        .filter(|h| seen.insert(h.as_str()))
        .filter(|h| !macos.contains(&h.as_str()))
        .map(|host| {
            let reported_at = snapshots
                .iter()
                .find(|r| r.host == *host)
                .and_then(|r| parse_rfc3339_utc(&r.updated_at));
            let call = if let Some(why) = silent_reason(host, me, reported_at, now, silent_days) {
                Ok(Call::Silent(why))
            } else if host == me {
                Ok(Call::Local)
            } else {
                match hosts.iter().find(|h| h.host == *host) {
                    None => Err(format!(
                        "no row in claudecat_fleet_hosts: add one with `claudecat fleet hosts set {} user@addr[:port]`",
                        printable(host)
                    )),
                    Some(listed) => (|| {
                        let row = listed.row().ok_or_else(|| {
                            format!(
                                "invalid ssh row: {}",
                                listed.reason.as_deref().unwrap_or("cannot be read")
                            )
                        })?;
                        check_ssh(&row.ssh).map_err(|e| format!("invalid ssh row: {e}"))?;
                        ssh_argv(&row.ssh, REMOTE_COMMAND).map(Call::Ssh)
                    })(),
                }
            };
            Target {
                host: host.clone(),
                call,
            }
        })
        .collect()
}

/// One round (5.2): each host as planned, in order, as long as the round's budget lasts.
pub fn run_round(env: &RoundEnv) -> Round {
    let mut round = Round::default();
    for target in &env.targets {
        let (outcome, local) = match &target.call {
            // said why, and not run
            Err(why) => {
                // a row that cannot be used: a remote that was to be attempted (`plan`
                // makes this only for another machine), so the round is not effective
                round.attempted_remote = true;
                round.hosts.push(HostResult {
                    host: target.host.clone(),
                    result: INVALID.to_owned(),
                    reason: why.clone(),
                    consecutive: consecutive(&env.previous, &target.host, INVALID),
                });
                continue;
            }
            // silent: not reached and not attempted, by design, budget or none; counted like
            // any other result so the rounds of silence in a row are told, but never an error
            // (see `is_error`)
            Ok(Call::Silent(why)) => {
                round.hosts.push(HostResult {
                    host: target.host.clone(),
                    result: SILENT.to_owned(),
                    reason: why.clone(),
                    consecutive: consecutive(&env.previous, &target.host, SILENT),
                });
                continue;
            }
            // the round's budget is spent: not started, and said so
            Ok(_) if env.clock.elapsed() >= env.budget => {
                // past the budget a remote was still attempted this round -- and not
                // reached, so the round is not effective; this machine is not a remote
                if matches!(&target.call, Ok(Call::Ssh(_))) {
                    round.attempted_remote = true;
                }
                round.hosts.push(HostResult {
                    host: target.host.clone(),
                    result: SKIPPED.to_owned(),
                    reason: BUDGET_SPENT.to_owned(),
                    consecutive: consecutive(&env.previous, &target.host, SKIPPED),
                });
                continue;
            }
            Ok(Call::Local) => match &env.claudecat {
                Err(why) => {
                    round.hosts.push(HostResult {
                        host: target.host.clone(),
                        result: ERROR.to_owned(),
                        reason: why.clone(),
                        consecutive: consecutive(&env.previous, &target.host, ERROR),
                    });
                    continue;
                }
                Ok(program) => (
                    env.runner.local(
                        program,
                        &["fleet".to_owned(), "ensure".to_owned()],
                        env.timeout,
                    ),
                    true,
                ),
            },
            Ok(Call::Ssh(argv)) => {
                round.attempted_remote = true;
                (env.runner.ssh(&env.ssh, argv, env.timeout), false)
            }
        };
        let (result, why) = match &outcome {
            Outcome::NotRun(why) => (ERROR, why.clone()),
            Outcome::TimedOut => (TIMEOUT, reason(TIMEOUT, None, env.timeout)),
            Outcome::Exited(code) => (classify(*code), reason(classify(*code), *code, env.timeout)),
        };
        // reached: only a remote, and one whose ssh ended by exiting with a code of its own,
        // which 255 (ssh itself failed) is not. What ran on this machine is not a remote
        let reached = !local && matches!(&outcome, Outcome::Exited(Some(code)) if *code != 255);
        round.reached |= reached;
        if !local {
            if reached {
                round.reached_hosts.push(target.host.clone());
            } else {
                round.ssh_failed_hosts.push(target.host.clone());
            }
        }
        round.hosts.push(HostResult {
            host: target.host.clone(),
            result: result.to_owned(),
            reason: why,
            consecutive: consecutive(&env.previous, &target.host, result),
        });
    }
    round
}

/// One host asked to push after the round, and the ssh argv it is asked with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushCall {
    pub host: String,
    pub argv: Vec<String>,
}

/// Who is asked to push once the round's ensures are done, and what is said of the rows
/// that cannot be asked. When the round ran out of budget (`SKIPPED` hosts) the step is
/// not started at all: `budget_spent` says so, and the caller logs it once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PushPlan {
    pub calls: Vec<PushCall>,
    /// One log line per unusable row of the hosts table: logged, and never run.
    pub unusable: Vec<String>,
    pub budget_spent: bool,
}

/// Every usable row of the hosts table that this round did not reach is asked to push:
/// a macOS host (never ensured), a `silent` one, and one whose rows are all disabled
/// (never planned) alike. Not this machine, not a host ensure reached, and not one
/// whose ssh just failed this round -- it would only fail again. A row that cannot be
/// used is logged in `unusable` and never run.
pub fn plan_push(hosts: &[ListedHost], me: &str, round: &Round) -> PushPlan {
    if round.hosts.iter().any(|h| h.result == SKIPPED) {
        return PushPlan {
            budget_spent: true,
            ..PushPlan::default()
        };
    }
    let mut plan = PushPlan::default();
    let mut seen = std::collections::BTreeSet::new();
    for listed in hosts {
        if !seen.insert(listed.host.as_str()) || listed.host == me {
            continue;
        }
        if round.reached_hosts.iter().any(|h| h == &listed.host)
            || round.ssh_failed_hosts.iter().any(|h| h == &listed.host)
        {
            continue;
        }
        let why = match listed.row() {
            None => format!(
                "invalid ssh row: {}",
                listed.reason.as_deref().unwrap_or("cannot be read")
            ),
            Some(row) => {
                match check_ssh(&row.ssh).and_then(|()| ssh_argv(&row.ssh, PUSH_COMMAND)) {
                    Err(e) => format!("invalid ssh row: {e}"),
                    Ok(argv) => {
                        plan.calls.push(PushCall {
                            host: listed.host.clone(),
                            argv,
                        });
                        continue;
                    }
                }
            }
        };
        plan.unusable.push(format!(
            "fleet patrol: {}: not asked to push: {why}",
            printable(&listed.host)
        ));
    }
    plan
}

/// The one log line a failed push asking says of its host; `None` when it answered.
fn push_failure_line(host: &str, outcome: &Outcome, timeout: Duration) -> Option<String> {
    let said = match outcome {
        Outcome::Exited(Some(0)) => return None,
        Outcome::Exited(Some(code)) => format!("ssh exited {code}"),
        Outcome::Exited(None) => "ssh was killed by a signal".to_owned(),
        Outcome::TimedOut => format!(
            "ssh did not end within {} s and was killed",
            timeout.as_secs()
        ),
        Outcome::NotRun(e) => e.clone(),
    };
    Some(format!(
        "fleet patrol: {}: asking it to push failed: {said}",
        printable(host)
    ))
}

/// The captains' part of the round (`fleet_roles::watch`) on a thread of its own, beside the
/// steps after it, so that it holds none of them up. What comes back is waited for at the end.
fn watch_captains(
    board: crate::fleet_wake::Llm4cc,
    unreachable: Vec<String>,
) -> std::sync::mpsc::Receiver<()> {
    let (done, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let began = std::time::Instant::now();
        let lines = match open_store() {
            Ok(store) => crate::fleet_roles::watch::round(
                &store,
                &board,
                &|| crate::fleet_afk::read_at(crate::gate::unix_now()),
                &unreachable,
                &crate::fleet_cmd::report_stale_limit_secs,
                crate::gate::unix_now() as i64,
                &|| began.elapsed() >= CAPTAINS_BUDGET,
            ),
            Err(e) => vec![e],
        };
        for line in lines {
            eprintln!("fleet patrol: captains: {line}");
        }
        let _ = done.send(());
    });
    heard
}

struct SshObservation {
    host: String,
    at: u64,
    up: bool,
}

/// Ask every host of `plan` to push, all at the same time within `timeout` each. A
/// failure is one log line per host and changes nothing of the round: this runs after
/// the result file, the history and the heartbeat are written, and touches none of the
/// round's results, counts, exit code or heartbeat -- so none of them is held up by it.
///
/// What past the limit is killed, said plainly: the process group of an ssh still
/// running at the limit, leader and descendants in its group alike. A patrol that is
/// itself killed kills nothing, and a descendant of an ssh that had already ended is
/// no longer tracked by any child here, so neither is covered -- either may outlive
/// this step. What such an ssh asked for is one `fleet push` on that machine, which has its
/// own deadline for collecting and sending and replaces that machine's one fleet row.
/// Two at once can at worst leave the older of two readings taken close together on the
/// row until the next push. The same for a second hosts row that
/// leads to this machine under another host name: `plan_push` keeps one call per host
/// name, so it is asked too and pushes once more.
fn ask_unreached_to_push(
    runner: &dyn Runner,
    ssh: &Path,
    plan: &PushPlan,
    timeout: Duration,
) -> Vec<SshObservation> {
    let mut observations = Vec::new();
    if plan.budget_spent {
        eprintln!("fleet patrol: the round budget is spent: no host is asked to push");
        return observations;
    }
    for line in &plan.unusable {
        eprintln!("{line}");
    }
    if plan.calls.is_empty() {
        return observations;
    }
    let argvs: Vec<Vec<String>> = plan.calls.iter().map(|c| c.argv.clone()).collect();
    let at = crate::gate::unix_now();
    let outcomes = runner.ssh_many(ssh, &argvs, timeout);
    for (call, outcome) in plan.calls.iter().zip(outcomes.iter()) {
        let up = match outcome {
            Outcome::Exited(Some(code)) => Some(*code != 255),
            Outcome::TimedOut => Some(false),
            Outcome::NotRun(_) | Outcome::Exited(None) => None,
        };
        if let Some(up) = up {
            observations.push(SshObservation {
                host: call.host.clone(),
                at,
                up,
            });
        }
        if let Some(line) = push_failure_line(&call.host, outcome, timeout) {
            eprintln!("{line}");
        }
    }
    observations
}

/// The state the patrol watcher was last told of one always-on host's sleep setting, as
/// `claudecat_fleet_sleep_told` keeps it: the kind only -- `sleep` for will-sleep (a changed
/// number of minutes that still sleeps is the same state), `never`, or `unknown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToldState {
    Sleep,
    Never,
    Unknown,
}

impl ToldState {
    fn as_str(self) -> &'static str {
        match self {
            ToldState::Sleep => "sleep",
            ToldState::Never => "never",
            ToldState::Unknown => "unknown",
        }
    }

    fn parse(s: &str) -> Option<ToldState> {
        match s {
            "sleep" => Some(ToldState::Sleep),
            "never" => Some(ToldState::Never),
            "unknown" => Some(ToldState::Unknown),
            _ => None,
        }
    }

    fn of(state: SleepState) -> ToldState {
        match state {
            SleepState::WillSleep { .. } => ToldState::Sleep,
            SleepState::Never => ToldState::Never,
            SleepState::Unknown => ToldState::Unknown,
        }
    }
}

/// What a change of one always-on host's sleep state does this round: post it to the patrol
/// watcher once, record the state without posting (a first `never`: nothing to tell, but what
/// the next change is measured from), or nothing (the state is the one last told, or not known
/// and never was).
fn told_action(previous: Option<ToldState>, current: ToldState) -> ToldAction {
    use ToldState::{Never, Sleep, Unknown};
    match (previous, current) {
        (Some(p), c) if p == c => ToldAction::Nothing,
        (_, Sleep) => ToldAction::Post,
        (Some(Sleep), Never | Unknown) | (Some(Never), Unknown) | (Some(Unknown), Never) => {
            ToldAction::Post
        }
        (None, Never) => ToldAction::RecordOnly,
        // nothing known was lost, and the watcher was not told: kept, it would make the first
        // `never` after it look like a change
        (None, Unknown) => ToldAction::Nothing,
        (Some(Never), Never) | (Some(Unknown), Unknown) => ToldAction::Nothing,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToldAction {
    Post,
    RecordOnly,
    Nothing,
}

/// The one post a change of sleep state makes to the patrol watcher. `unknown` is said only
/// as 「讀不到」: never as the host not sleeping.
fn sleep_told_body(host: &str, state: SleepState) -> String {
    match state {
        SleepState::WillSleep { secs, which } => format!(
            "[sleep] {} 這台閒置 {}會睡（{which}）",
            printable(host),
            idle_text(secs)
        ),
        SleepState::Never => {
            format!(
                "[sleep] {} 現在不會睡（睡眠與休眠逾時都是從不）",
                printable(host)
            )
        }
        SleepState::Unknown => format!("[sleep] {} 睡眠逾時讀不到", printable(host)),
    }
}

/// How `sync_sleep_told` ended: everything told and recorded, or the step's bound
/// (`clock` against `bound`) was used up and the rest is left to the next round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SleepSync {
    Done,
    OutOfTime,
}

/// `sync_sleep_told_bounded` with the bound of a real round, for the tests of what is told.
#[cfg(test)]
fn sync_sleep_told<H: Http>(
    store: &Store<'_, H>,
    board: &dyn crate::fleet_wake::Board,
    me: &str,
    watcher: &(String, String),
    always_on: &[String],
    readings: &[SleepReading],
) -> Result<SleepSync, String> {
    sync_sleep_told_bounded(
        store,
        board,
        me,
        watcher,
        always_on,
        readings,
        &SystemClock(std::time::Instant::now()),
        SLEEP_POST_BUDGET,
    )
}

/// Tell the patrol watcher of every always-on host whose sleep state changed since what was
/// last told of it in `claudecat_fleet_sleep_told` (where both patrol hosts see it, so a
/// takeover does not repeat it): one post per changed host, posted as a boot ensure posts to
/// the watcher (`llm4cc board post`, author `claudecat@<me>`). What was told is written only
/// after its post succeeded -- a failed post is tried again next round -- except a first
/// `never`, which posts nothing and is only recorded. A host off the list is
/// forgotten. The caller has already established that the watcher is set: not set posts
/// nothing and writes nothing. Once `bound` of the step (by `clock`, from the step's start)
/// is used no further post is started (one that went is still recorded, or it would go again)
/// and `SleepSync::OutOfTime` comes back: what is left is told by the next round. A post or a write that fails is said on stderr for
/// that host and stops nothing else: it changes no result, count or exit code of the round.
#[allow(clippy::too_many_arguments)]
fn sync_sleep_told_bounded<H: Http>(
    store: &Store<'_, H>,
    board: &dyn crate::fleet_wake::Board,
    me: &str,
    watcher: &(String, String),
    always_on: &[String],
    readings: &[SleepReading],
    clock: &dyn Clock,
    bound: Duration,
) -> Result<SleepSync, String> {
    // Nothing is begun once `bound` is used -- not even the read of the told rows.
    // No further host is begun either.
    let spent = || clock.elapsed() >= bound;
    if spent() {
        return Ok(SleepSync::OutOfTime);
    }
    let told_rows = store.list_sleep_told()?;
    let mut told: std::collections::HashMap<String, ToldState> = std::collections::HashMap::new();
    for row in &told_rows {
        if let Some(state) = ToldState::parse(&row.state) {
            told.insert(row.host.clone(), state);
        }
    }
    // Off the list, forgotten: told rows of hosts no longer always-on go away, so being put
    // back on the list starts from nothing told (a first reading again). This includes a
    // row whose state is not one of ours: its host is readable, so it is forgotten too.
    for host in told_rows.iter().map(|r| &r.host) {
        if !always_on.iter().any(|h| h == host) {
            if spent() {
                return Ok(SleepSync::OutOfTime);
            }
            if let Err(e) = store.delete_sleep_told(host) {
                eprintln!(
                    "fleet patrol: the last-told sleep state of {} could not be forgotten: {}",
                    printable(host),
                    printable(&e)
                );
            }
        }
    }
    let author = format!("claudecat@{}", printable(me));
    let updated_at = crate::fleet::rfc3339_utc(crate::gate::unix_now());
    for host in always_on {
        let state = sleep_state(readings.iter().find(|r| &r.host == host));
        let current = ToldState::of(state);
        let previous = told.get(host).copied();
        let write = |store: &Store<'_, H>| -> Result<(), String> {
            store.upsert_sleep_told(&SleepTold {
                host: host.clone(),
                state: current.as_str().to_owned(),
                updated_at: updated_at.clone(),
            })
        };
        match told_action(previous, current) {
            ToldAction::Nothing => {}
            ToldAction::RecordOnly => {
                if spent() {
                    return Ok(SleepSync::OutOfTime);
                }
                if let Err(e) = write(store) {
                    eprintln!(
                        "fleet patrol: the sleep state of {} could not be recorded: {}",
                        printable(host),
                        printable(&e)
                    );
                }
            }
            ToldAction::Post => {
                if spent() {
                    return Ok(SleepSync::OutOfTime);
                }
                let body = sleep_told_body(host, state);
                match board.post(&watcher.0, &watcher.1, &author, &body) {
                    // recorded whatever the time: a post that is not recorded is posted again
                    Ok(()) => {
                        if let Err(e) = write(store) {
                            eprintln!(
                                "fleet patrol: the sleep state of {} was told but could not be recorded: {}",
                                printable(host),
                                printable(&e)
                            );
                        }
                    }
                    Err(e) => eprintln!(
                        "fleet patrol: the sleep state of {} could not be told to the patrol watcher: {}",
                        printable(host),
                        printable(&e)
                    ),
                }
            }
        }
    }
    Ok(SleepSync::Done)
}

/// One wake-timer setting as the scheduled-wake tellings read it: the host, the
/// setting, and the moment it was stored (`None` where that cannot be read).
type WakeTimerSettingRow = (
    String,
    crate::fleet_wake_timer::WakeTimerSetting,
    Option<String>,
);
/// Every wake-timer setting as the scheduled-wake tellings read them.
type WakeTimerSettings = Vec<WakeTimerSettingRow>;

/// The kinds of `claudecat_fleet_wake_told` (see `fleet_store`): `first` -- the first
/// wake by the host's own task ever told (`value` is `woke`); `missed` -- the missed
/// start last told (its epoch second, as text). Both patrol hosts read the same table,
/// so a takeover does not tell either again; the older build, which deletes sleep-told
/// rows of hosts off the always-on list, never names this table, so it cannot forget
/// these rows and make them be told again while two builds take turns.
const WAKE_TOLD_FIRST: &str = "first";
const WAKE_TOLD_MISSED: &str = "missed";

/// The stderr line for a scheduled-wake told row that could not be forgotten. The host
/// and the error both go through `printable`, like every line around it: a statement
/// error can carry server-supplied control characters.
fn wake_told_forgotten_line(host: &str, e: &str) -> String {
    format!(
        "fleet patrol: the last-told scheduled wake of {} could not be forgotten: {}",
        printable(host),
        printable(e)
    )
}

/// The stderr line for a scheduled wake that was told but whose told row could not be
/// recorded (see `wake_told_forgotten_line` for the escaping).
fn wake_told_recorded_line(host: &str, e: &str) -> String {
    format!(
        "fleet patrol: the scheduled wake of {} was told but could not be recorded: {}",
        printable(host),
        printable(e)
    )
}

/// The stderr line for a first scheduled wake that could not be told to the watcher
/// (see `wake_told_forgotten_line` for the escaping).
fn wake_first_post_line(host: &str, e: &str) -> String {
    format!(
        "fleet patrol: the first scheduled wake of {} could not be told to the patrol watcher: {}",
        printable(host),
        printable(e)
    )
}

/// The stderr line for a missed scheduled start that could not be told to the watcher
/// (see `wake_told_forgotten_line` for the escaping).
fn wake_missed_post_line(host: &str, e: &str) -> String {
    format!(
        "fleet patrol: the missing scheduled wake of {} could not be told to the patrol watcher: {}",
        printable(host),
        printable(e)
    )
}

/// Tell the patrol watcher, once each, of (a) the first wake by a host's own
/// scheduled task and (b) a host with a wake-timer setting that has had no report one
/// whole repetition interval after a scheduled start was due (`missed_start_due`:
/// inside the setting's window, on its days -- never outside either, never a start at
/// or before the moment the setting was stored, and nothing told where that moment
/// cannot be read; a report stamped up to `MISSED_REPORT_GRACE_SECS` before the start
/// counts as that start's report) -- through the
/// same notice path as the sleep states (the watcher board post, the told rows in
/// Turso, a failed post written nowhere and tried again next round, nothing begun
/// once `bound` of the step is used). A missed start is told once per silence: while
/// the last report stands earlier than the told start less `MISSED_REPORT_GRACE_SECS`,
/// later missed starts of the same silence tell nothing; a report from there on -- the
/// same grace a report before a start counts under -- re-arms the telling for the next
/// silence. A host
/// with no setting any more has its wake told rows forgotten, as a host off the
/// always-on list has its sleep row forgotten. `now` is the epoch second the due
/// starts are counted at.
#[allow(clippy::too_many_arguments)]
fn sync_wake_told_bounded<H: Http>(
    store: &Store<'_, H>,
    board: &dyn crate::fleet_wake::Board,
    me: &str,
    watcher: &(String, String),
    settings: &[WakeTimerSettingRow],
    records: &[WakeRecord],
    now: u64,
    clock: &dyn Clock,
    bound: Duration,
) -> Result<SleepSync, String> {
    // Nothing is begun once `bound` is used -- not even the read of the told rows.
    let spent = || clock.elapsed() >= bound;
    if spent() {
        return Ok(SleepSync::OutOfTime);
    }
    let told_rows = store.list_wake_told()?;
    let mut first_told: Vec<String> = Vec::new();
    let mut missed_told: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for row in &told_rows {
        if row.kind == WAKE_TOLD_FIRST {
            first_told.push(row.host.clone());
        } else if row.kind == WAKE_TOLD_MISSED {
            if let Ok(at) = row.value.parse::<u64>() {
                missed_told.insert(row.host.clone(), at);
            }
        }
    }
    // No setting any more, forgotten: told rows of hosts with no wake-timer setting.
    for row in &told_rows {
        if !settings.iter().any(|(h, _, _)| h == &row.host) {
            if spent() {
                return Ok(SleepSync::OutOfTime);
            }
            if let Err(e) = store.delete_wake_told(&row.host, &row.kind) {
                eprintln!("{}", wake_told_forgotten_line(&row.host, &e));
            }
        }
    }
    let author = format!("claudecat@{}", printable(me));
    let updated_at = crate::fleet::rfc3339_utc(now);
    let write = |store: &Store<'_, H>, host: &str, kind: &str, value: &str| {
        if let Err(e) = store.upsert_wake_told(&WakeTold {
            host: host.to_owned(),
            kind: kind.to_owned(),
            value: value.to_owned(),
            updated_at: updated_at.clone(),
        }) {
            eprintln!("{}", wake_told_recorded_line(host, &e));
        }
    };
    for (host, setting, stored_text) in settings {
        let record = records.iter().find(|r| &r.host == host);
        // (a) the first wake by our own task, told once
        if record.is_some_and(|r| r.own_task_wake_seen) && !first_told.iter().any(|h| h == host) {
            if spent() {
                return Ok(SleepSync::OutOfTime);
            }
            let body = format!(
                "[wake-timer] {} 睡眠喚醒已實測：第一次由 claudecat 的排程喚醒",
                printable(host)
            );
            match board.post(&watcher.0, &watcher.1, &author, &body) {
                Ok(()) => write(store, host, WAKE_TOLD_FIRST, "woke"),
                Err(e) => eprintln!("{}", wake_first_post_line(host, &e)),
            }
        }
        // (b) no report one whole interval after a start was due, told once a silence.
        // The stored moment is read from the same request (`always_on_sleep_wake`):
        // unreadable (not text, or no date in it) tells nothing.
        let stored_at = stored_text
            .as_deref()
            .and_then(crate::fleet_view::parse_rfc3339_utc);
        let last_report: Option<Option<u64>> =
            record.map(|r| crate::fleet_view::parse_rfc3339_utc(&r.recorded_at));
        if let Some(due) = crate::fleet_wake_timer::missed_start_due(setting, now, stored_at) {
            // a report stamped up to the grace before the start counts as its report
            // (the host's clock a little behind; see `MISSED_REPORT_GRACE_SECS`)
            let no_report = match last_report {
                None => true,
                Some(Some(at)) => {
                    at < due.saturating_sub(crate::fleet_wake_timer::MISSED_REPORT_GRACE_SECS)
                }
                Some(None) => false,
            };
            // Told for this silence while the last report stands earlier than the told
            // start less the grace a report before its start counts under: a report
            // stamped from there on (still before the told start itself) arrived for
            // that start, late, and re-arms the telling for the next silence.
            let already_told = missed_told.get(host).is_some_and(|told| match last_report {
                None => true,
                Some(Some(at)) => {
                    at < told.saturating_sub(crate::fleet_wake_timer::MISSED_REPORT_GRACE_SECS)
                }
                Some(None) => true,
            });
            if no_report && !already_told {
                if spent() {
                    return Ok(SleepSync::OutOfTime);
                }
                let body = format!(
                    "[wake-timer] {} {} 的排程開始沒有回報（已過一個間隔）",
                    printable(host),
                    crate::fleet_wake_timer::taipei_md_hm(due)
                );
                match board.post(&watcher.0, &watcher.1, &author, &body) {
                    Ok(()) => write(store, host, WAKE_TOLD_MISSED, &due.to_string()),
                    Err(e) => eprintln!("{}", wake_missed_post_line(host, &e)),
                }
            }
        }
    }
    Ok(SleepSync::Done)
}

/// `sync_wake_told_bounded` with the bound of a real round, for the tests of what is told.
#[cfg(test)]
fn sync_wake_told<H: Http>(
    store: &Store<'_, H>,
    board: &dyn crate::fleet_wake::Board,
    me: &str,
    watcher: &(String, String),
    settings: &[WakeTimerSettingRow],
    records: &[WakeRecord],
    now: u64,
) -> Result<SleepSync, String> {
    sync_wake_told_bounded(
        store,
        board,
        me,
        watcher,
        settings,
        records,
        now,
        &SystemClock(std::time::Instant::now()),
        SLEEP_POST_BUDGET,
    )
}

/// The sleep-state posting at the very end of a round, after the result, the history and
/// the heartbeat are written: nothing of it can delay or lose those, and the round's exit
/// code is already decided and never changes by it.
///
/// It does not use the readings and the list read before the round (a round can take
/// hours; another patrol host may have told newer states meanwhile): it reads both again
/// with `always_on_sleep_wake()` (one request), then the watcher, then the told rows (in
/// `sync_sleep_told`), and after the sleep posting in the same step, the scheduled
/// wakes (`sync_wake_told_bounded`). The two kinds of notices are independent, both
/// inside the one bound, sleep first: the sleep half needs the list, the sleep
/// readings and the sleep-told rows; the scheduled-wake half needs the watcher, the
/// wake settings, the wake records and the wake-told rows. A sleep table, the list or
/// the sleep-told rows that cannot be read (or a list that is not set) posts, records
/// and forgets nothing of the sleep half, says its line, and does not keep the wake
/// notices back; a wake table that cannot be read likewise takes nothing from the
/// sleep posting. A sleep half that runs out of time may leave the wake half to the
/// next round -- the bound is used either way -- but an error may not. While no
/// watcher is set (both halves need it) it likewise posts, records and forgets
/// nothing.
/// Once `bound` of the step is used no further post is started; what is left is told by
/// the next round, said in one line.
fn post_sleep_changes<H: Http>(
    observations: &[SshObservation],
    store: &Store<'_, H>,
    board: &dyn crate::fleet_wake::Board,
    me: &str,
    clock: &dyn Clock,
    bound: Duration,
) {
    let out_of_time = |bound: Duration| {
        eprintln!(
            "fleet patrol: the sleep states were not all told: {} s of this step are used, the rest is told by the next round",
            bound.as_secs()
        )
    };
    // Nothing is begun once the step's bound is used -- no column check either: the
    // request below is sent as it is, and a table missing a column has that column
    // made sure of and its select resent inside `always_on_sleep_wake` (`fleet_settings`).
    if clock.elapsed() >= bound {
        out_of_time(bound);
        return;
    }
    let got = match store.always_on_sleep_wake() {
        Ok(got) => got,
        Err(e) => {
            eprintln!(
                "fleet patrol: the sleep states could not be told: {}",
                printable(&e)
            );
            return;
        }
    };
    let crate::fleet_settings::SleepWake {
        always_on: always_on_value,
        sleep,
        wake_settings,
        wakes,
    } = got;
    // the wake tables ride in the same request but are nothing this step reads: their
    // failure is one line and the sleep posting goes on exactly as it would have
    let mut wake_problems: Vec<String> = Vec::new();
    if let Err(e) = &wake_settings {
        wake_problems.push(format!("the wake-timer settings: {e}"));
    }
    if let Err(e) = &wakes {
        wake_problems.push(format!("the last scheduled wakes: {e}"));
    }
    if !wake_problems.is_empty() {
        eprintln!(
            "fleet patrol: the scheduled wakes could not be read: {}",
            printable(&wake_problems.join("; "))
        );
    }
    // The sleep half stands only where both its tables were read and the list parses
    // (an unset list is an empty list). Where it does not stand, its line is said and
    // the scheduled-wake half below is not kept back by it.
    let sleep_half: Option<(Vec<String>, Vec<SleepReading>)> = match (always_on_value, sleep) {
        (Ok(value), Ok(readings)) => match value {
            None => Some((Vec::new(), readings)),
            Some(v) => match crate::fleet_settings::parse_always_on(&v) {
                Ok(hosts) => Some((hosts, readings)),
                Err(e) => {
                    eprintln!(
                        "fleet patrol: the sleep states could not be told: {}",
                        printable(&e)
                    );
                    None
                }
            },
        },
        (always_on, sleep) => {
            let mut problems: Vec<String> = Vec::new();
            if let Err(e) = always_on {
                problems.push(e);
            }
            if let Err(e) = sleep {
                problems.push(e);
            }
            eprintln!(
                "fleet patrol: the sleep states could not be told: {}",
                printable(&problems.join("; "))
            );
            None
        }
    };
    // The wake half stands only where both its tables were read; a stored setting
    // that does not parse counts as not set, as every other reader counts it.
    let wake_half: Option<(WakeTimerSettings, Vec<WakeRecord>)> = match (wake_settings, wakes) {
        (Ok(raw), Ok(wakes)) => Some((
            raw.iter()
                .filter_map(|(key, value, stored_at)| {
                    let host = key.strip_prefix("wake_timer:")?;
                    let setting =
                        crate::fleet_wake_timer::WakeTimerSetting::from_value(value).ok()?;
                    Some((host.to_owned(), setting, stored_at.clone()))
                })
                .collect(),
            wakes,
        )),
        _ => None,
    };
    if sleep_half.is_none() && wake_half.is_none() {
        return;
    }
    if clock.elapsed() >= bound {
        out_of_time(bound);
        return;
    }
    // The watcher, read after the list and readings above and before the told rows.
    let watcher = match store.setting(crate::fleet_settings::PATROL_NOTIFY) {
        Ok(Some(value)) => match parse_notify(&value) {
            Ok(watcher) => watcher,
            Err(e) => {
                eprintln!(
                    "fleet patrol: the sleep states could not be told: {}",
                    printable(&e)
                );
                return;
            }
        },
        // No watcher set: nothing is posted, recorded or forgotten.
        Ok(None) => return,
        Err(e) => {
            eprintln!(
                "fleet patrol: the sleep states could not be told: {}",
                printable(&e)
            );
            return;
        }
    };
    if clock.elapsed() >= bound {
        out_of_time(bound);
        return;
    }
    // The sleep half first, under the bound. Its failure is one line; only its
    // running out of time leaves the wake half to the next round, an error does not.
    let mut sleep_out_of_time = false;
    if let Some((always_on, readings)) = &sleep_half {
        match sync_sleep_told_bounded(
            store, board, me, &watcher, always_on, readings, clock, bound,
        ) {
            Ok(SleepSync::Done) => {}
            Ok(SleepSync::OutOfTime) => {
                out_of_time(bound);
                sleep_out_of_time = true;
            }
            Err(e) => {
                eprintln!(
                    "fleet patrol: the sleep states could not be told: {}",
                    printable(&e)
                );
            }
        }
    }
    // The scheduled-wake tellings ride the same step, after the sleep ones and under
    // the same bound: only where both wake tables could be read (their failure was
    // said above and takes nothing from the sleep posting), and not where the sleep
    // half used the bound up. What is left is told by the next round.
    if !sleep_out_of_time {
        if let Some((settings, wakes)) = &wake_half {
            match sync_wake_told_bounded(
                store,
                board,
                me,
                &watcher,
                settings,
                wakes,
                crate::gate::unix_now(),
                clock,
                bound,
            ) {
                Ok(SleepSync::Done) => {}
                Ok(SleepSync::OutOfTime) => out_of_time(bound),
                Err(e) => eprintln!(
                    "fleet patrol: the scheduled wakes could not be told: {}",
                    printable(&e)
                ),
            }
            let reporter = crate::fleet_ssh_health::Reporter {
                store,
                board,
                me,
                watcher: &watcher,
            };
            for probe in observations {
                if clock.elapsed() >= bound {
                    break;
                }
                if !settings.iter().any(|(host, _, _)| host == &probe.host) {
                    continue;
                }
                // Only a recent round is evidence that the target should be awake.
                // A successful login can clear a previous alert at any time.
                if !probe.up
                    && !wakes.iter().any(|r| {
                        r.host == probe.host
                            && crate::fleet_ssh_health::fresh(&r.recorded_at, probe.at)
                    })
                {
                    continue;
                }
                if let Err(e) = reporter.observe(
                    &probe.host,
                    crate::fleet_ssh_health::Check::Patrol,
                    probe.up,
                    probe.at,
                    || clock.elapsed() >= bound,
                ) {
                    eprintln!("fleet patrol: SSH check: {}", printable(&e));
                }
            }
        }
    }
}

/// The end step of a round (`post_sleep_changes`: the read, the watcher, the posts and
/// the told rows) run whole on a thread of its own, through `fleet_cmd::run_phase` --
/// the same thread-and-deadline pattern the pushes run under. Two deadlines govern it:
/// inside, `bound` is where starting anything new stops (its own checks, between
/// calls); outside, `outer` is where the thread is given up. The caller derives
/// `outer` from `bound` (`sleep_post_outer_timeout`: `bound` + one post's whole
/// timeout, its kill and reap included, + a small margin), so a post started just
/// before `bound` is used up ends inside the step and is recorded, and its `llm4cc`
/// is stopped by the post itself -- the thread is never given up while a post is
/// running, for its child would outlive the round with nobody to stop it. Only a hung
/// database call or DNS resolution (`fleet_store` has no deadline of its own for it)
/// can meet `outer`: past it the caller goes on without the step -- the round ends,
/// its exit code stands and the lock is released, exactly as if the step had said it
/// ran out of time (the same one line) -- and the abandoned thread is left to its own
/// bounds, as `run_phase` documents. A step cut off after a post and before its told
/// row may therefore tell that state once more next round: the post went out but
/// nothing recorded it, which is the same at-least-once the step already has when
/// recording a told row fails.
/// `true` where the step ended within `outer`, `false` where it was cut off.
fn post_sleep_changes_bounded<H, B>(
    observations: Vec<SshObservation>,
    store: Store<'static, H>,
    board: B,
    me: String,
    bound: Duration,
    outer: Duration,
) -> bool
where
    H: Http + Send + Sync + 'static,
    B: crate::fleet_wake::Board + Send + 'static,
{
    match crate::fleet_cmd::run_phase("sleep posting", outer, outer, move || {
        post_sleep_changes(
            &observations,
            &store,
            &board,
            &me,
            &SystemClock(std::time::Instant::now()),
            bound,
        )
    }) {
        Ok(()) => true,
        Err(_) => {
            eprintln!(
                "fleet patrol: the sleep states were not all told: {} s of this step are used, the rest is told by the next round",
                bound.as_secs()
            );
            false
        }
    }
}

/// The date of a reading's `read_at` (RFC 3339 UTC) as the report says it. What is not a
/// date in that shape -- a value another writer left wrong, hostile text included -- is
/// said as 「日期不明」 and never passed through: the report reaching a person must not carry
/// stored text it cannot vouch for.
fn reading_date(read_at: &str) -> String {
    if crate::fleet_view::parse_rfc3339_utc(read_at).is_some() {
        read_at.chars().take(10).collect()
    } else {
        "日期不明".to_owned()
    }
}

/// What a host's last sleep reading adds to its result in this round, beside the result
/// itself -- never in place of it, so exit codes, history and consecutive counts are as
/// they were without it:
/// - an always-on host whose sleep or hibernate is not `never` is told how long it may idle
///   before it sleeps (the shorter of the two, and which);
/// - a host that could not be reached, or one that was not asked because it has not reported
///   for days (`silent`), whose last reading was not `never` may have fallen asleep: said
///   with that reading's date, whether or not it is on the always-on list.
///
/// A host with no reading, or one of `never`/`never`, or unset values only, gets nothing.
fn sleep_suffix(result: &str, reading: Option<&SleepReading>, always_on: bool) -> String {
    let Some(reading) = reading else {
        return String::new();
    };
    let SleepState::WillSleep { secs, which } = reading.state() else {
        return String::new();
    };
    let mut suffix = String::new();
    if always_on {
        suffix.push_str(&format!("; 這台閒置 {}會睡（{which}）", idle_text(secs)));
    }
    if result == UNREACHABLE || result == SILENT {
        suffix.push_str(&format!(
            "; 可能睡著了（上次讀數日期 {}）",
            reading_date(&reading.read_at)
        ));
    }
    suffix
}

/// Append what each host's last sleep reading says to its reason, in place: `result` and
/// `consecutive` are untouched. A reading or a list that could not be read has already
/// become empty before this is called, so nothing is claimed then.
pub fn annotate_sleep(hosts: &mut [HostResult], readings: &[SleepReading], always_on: &[String]) {
    for host in hosts {
        let reading = readings.iter().find(|r| r.host == host.host);
        let suffix = sleep_suffix(
            &host.result,
            reading,
            always_on.iter().any(|h| h == &host.host),
        );
        host.reason.push_str(&suffix);
    }
}

/// 5.2 step 4: `0` when nothing is an error (attention is not one), `1` when something is or the
/// round has a reason of its own (a takeover is told of).
pub fn exit_code(reason: Option<&str>, hosts: &[HostResult]) -> i32 {
    i32::from(reason.is_some() || hosts.iter().any(|h| is_error(&h.result, h.consecutive)))
}

/// The result file as the last round that ran wrote it; `None` when there is none or it cannot
/// be read, which is no history rather than a failure.
pub fn read_result(path: &Path) -> Option<PatrolResult> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

impl PatrolResult {
    /// Written whole and private (0600 from its creation), renamed into place.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(self).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        crate::fleet_ensure::write_private(path, &bytes)
    }
}

/// An age in seconds as a person reads it; `?` when it cannot be told.
pub fn age_text(secs: Option<i64>) -> String {
    match secs {
        Some(s) if s >= 3600 => format!("{}h", s / 3600),
        Some(s) if s >= 60 => format!("{}m", s / 60),
        Some(s) if s >= 0 => format!("{s}s"),
        _ => "?".to_owned(),
    }
}

/// The primary's row; `None` while the table has none.
fn primary_row(rows: &[PatrolRow]) -> Option<&PatrolRow> {
    rows.iter().find(|r| r.role == Role::Primary.as_str())
}

/// `[heartbeat, effective]`: whether each clock of a role is past the limit, as that role is held
/// to it (5.1) -- the one rule every telling of the roles goes by. The primary is judged on both.
/// The backup writes its heartbeat each time it sees the primary's row (`primary`) well, and its
/// `effective_at` moves only when it takes over: behind a primary whose last effective round is
/// within the limit that clock is old and well, so it is told and not judged. While the backup is
/// the one meant to patrol -- the primary's last effective round is past the limit, or there is no
/// primary -- both its clocks are judged: one that took over, attempted remotes and reached
/// none of them is stalled all the same. The heartbeat of a role is judged whatever the other
/// role says.
fn stale_clocks(r: &PatrolRow, primary: Option<&PatrolRow>) -> [bool; 2] {
    let the_backup_is_to_patrol = primary.is_none_or(|p| is_stale(p.effective_age));
    [
        is_stale(r.heartbeat_age),
        match Role::parse(&r.role) {
            Some(Role::Backup) => the_backup_is_to_patrol && is_stale(r.effective_age),
            _ => is_stale(r.effective_age),
        },
    ]
}

/// `ok`, `warning` (a clock the role is held to is past 30 minutes) or `invalid`.
fn shown_state(r: &PatrolRow, primary: Option<&PatrolRow>) -> &'static str {
    if r.state != "ok" {
        "invalid"
    } else if stale_clocks(r, primary).into_iter().any(|past| past) {
        "warning"
    } else {
        "ok"
    }
}

/// The patrol table: ROLE HOST HEARTBEAT EFFECTIVE STATE ASSIGNED_BY ASSIGNED_AT.
pub fn render_show(rows: &[PatrolRow]) -> String {
    const HEADER: [&str; 7] = [
        "ROLE",
        "HOST",
        "HEARTBEAT",
        "EFFECTIVE",
        "STATE",
        "ASSIGNED_BY",
        "ASSIGNED_AT",
    ];
    let ago = |age: &Option<i64>| format!("{} ago", age_text(*age));
    let mut cells: Vec<Vec<String>> = vec![HEADER.map(str::to_owned).to_vec()];
    let primary = primary_row(rows);
    for r in rows {
        cells.push(vec![
            printable(&r.role),
            printable(&r.host),
            ago(&r.heartbeat_age),
            ago(&r.effective_age),
            match shown_state(r, primary) {
                "warning" => "WARNING: over 30 min".to_owned(),
                other => other.to_owned(),
            },
            printable(&r.assigned_by),
            printable(&r.assigned_at),
        ]);
    }
    align(&cells)
}

/// The same as JSON, with the ages in seconds.
pub fn render_show_json(rows: &[PatrolRow]) -> String {
    let primary = primary_row(rows);
    let shown: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut v = json!({
                "role": r.role,
                "host": r.host,
                "heartbeat_at": r.heartbeat_at,
                "heartbeat_age_secs": r.heartbeat_age,
                "effective_at": r.effective_at,
                "effective_age_secs": r.effective_age,
                "assigned_by": r.assigned_by,
                "assigned_at": r.assigned_at,
                "state": shown_state(r, primary),
            });
            if let Some(why) = &r.reason {
                v["reason"] = json!(why);
            }
            v
        })
        .collect();
    crate::fleet_sessions::shown_json(&shown)
}

/// The lines `claudecat fleet` puts above its table, one per role: none while none is assigned.
/// Both ages of a role are told; the warning is on a clock the role is held to alone.
pub fn header_lines(rows: &[PatrolRow]) -> Vec<String> {
    let primary = primary_row(rows);
    rows.iter()
        .map(|r| {
            let [heartbeat, effective] = stale_clocks(r, primary);
            let part = |what: &str, age: &Option<i64>, past: bool| match past {
                true => format!("{what} {} ago (WARNING: over 30 min)", age_text(*age)),
                false => format!("{what} {} ago", age_text(*age)),
            };
            format!(
                "patrol {} {}: {}, {}",
                printable(&r.role),
                printable(&r.host),
                part("heartbeat", &r.heartbeat_age, heartbeat),
                part("effective", &r.effective_age, effective)
            )
        })
        .collect()
}

/// Whether `key` has a value in the file, by the rule of `KEY_LINE`: the rule the far side's
/// `READY_COMMAND` is held to as well. Only that is ever returned: no byte of the file is in any
/// message.
pub fn secret_present(path: &Path, key: &str) -> Result<bool, String> {
    let read = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    // the key's name is a name, not part of the expression
    let rule = regex::Regex::new(&KEY_LINE.replace("{}", &regex::escape(key)))
        .map_err(|e| format!("a line that gives {key} a value cannot be looked for: {e}"))?;
    Ok(read.lines().any(|line| rule.is_match(line)))
}

/// What the patrol needs on this machine: the notification unit's file, and the key the
/// notifier calls with. Their absence is said; the key's value never is.
fn local_ready(env: &CheckEnv) -> Result<(), String> {
    let units = env.unit_dir.as_deref().ok_or_else(|| {
        "cannot tell where this user's systemd units are: HOME is not set to an absolute path"
            .to_owned()
    })?;
    if !units.join(NOTIFY_UNIT).is_file() {
        return Err(format!(
            "the notification unit {NOTIFY_UNIT} is not in {}",
            units.display()
        ));
    }
    let secrets = env.secrets.as_deref().ok_or_else(|| {
        "cannot tell where ~/.secrets is: HOME is not set to an absolute path".to_owned()
    })?;
    if secret_present(secrets, SECRET_KEY)? {
        Ok(())
    } else {
        Err(format!("{SECRET_KEY} is not in {}", secrets.display()))
    }
}

/// What the readiness check came to over ssh, from its status alone.
fn readiness(outcome: Outcome, timeout: Duration) -> Result<(), String> {
    match outcome {
        Outcome::Exited(Some(0)) => Ok(()),
        Outcome::Exited(Some(255)) => Err(format!("{UNREACHABLE}: ssh exited 255")),
        Outcome::Exited(Some(READY_UNIT_MISSING)) => Err(format!(
            "SSH connected, not ready to notify: the notification unit {NOTIFY_UNIT} is not in ~/.config/systemd/user there"
        )),
        Outcome::Exited(Some(READY_KEY_MISSING)) => Err(format!(
            "SSH connected, not ready to notify: {SECRET_KEY} is not in ~/.secrets there"
        )),
        Outcome::Exited(Some(c)) => Err(format!("the readiness check exited {c}")),
        Outcome::Exited(None) => Err("ssh was killed by a signal".to_owned()),
        Outcome::TimedOut => Err(format!(
            "ssh did not end within {} s and was killed",
            timeout.as_secs()
        )),
        Outcome::NotRun(e) => Err(e),
    }
}

/// One host: this machine is looked at; any other is asked over ssh whether it can notify. Only
/// the status of the check is read, so no value of a secrets file, here or there, is ever in
/// what is said.
fn check_host(env: &CheckEnv, host: &str, listed: Option<&ListedHost>) -> Line {
    let said = if host == env.me {
        // never ssh'd to: what the patrol needs on it is looked at instead
        local_ready(env)
    } else {
        match listed {
            None => Err(format!(
                "no row in claudecat_fleet_hosts: add one with `claudecat fleet hosts set {} user@addr[:port]`",
                printable(host)
            )),
            Some(listed) => listed
                .row()
                .ok_or_else(|| {
                    format!(
                        "invalid ssh row: {}",
                        listed.reason.as_deref().unwrap_or("cannot be read")
                    )
                })
                .and_then(|row| {
                    ssh_argv(&row.ssh, READY_COMMAND).map_err(|e| format!("invalid ssh row: {e}"))
                })
                .and_then(|argv| readiness(env.runner.ssh(&env.ssh, &argv, env.timeout), env.timeout)),
        }
    };
    Line {
        subject: host.to_owned(),
        said,
    }
}

/// `fleet patrol check`: every host of the hosts table, or only `only`: the readiness check over
/// ssh by the patrol's own road and runner; this machine is looked at instead of being ssh'd to.
pub fn check(env: &CheckEnv) -> Vec<Line> {
    let listed: Vec<&ListedHost> = env
        .hosts
        .iter()
        .filter(|h| env.only.as_deref().is_none_or(|o| o == h.host))
        .collect();
    let mut lines: Vec<Line> = listed
        .iter()
        .map(|h| check_host(env, &h.host, Some(h)))
        .collect();
    if lines.is_empty() {
        // this machine asked for by name, with no row of its own: still looked at
        if let Some(only) = env.only.as_deref().filter(|o| *o == env.me) {
            lines.push(check_host(env, only, None));
        }
    }
    if lines.is_empty() {
        // a host nobody wrote a row for
        if let Some(only) = env.only.as_deref() {
            lines.push(check_host(env, only, None));
        }
    }
    lines
}

/// Every line says ok (an empty report says nothing wrong).
pub fn all_ok(lines: &[Line]) -> bool {
    lines.iter().all(|l| l.said.is_ok())
}

/// The machine's runner. A child is a process group of its own, so that past the timeout it is
/// killed whole: the group by its id, which is the child's own pid while it is unreaped, and
/// then the child by its pid. Nothing else belongs to that group.
pub struct SystemRunner;

impl SystemRunner {
    fn spawn(
        &self,
        program: &Path,
        argv: &[String],
        show: bool,
    ) -> Result<std::process::Child, Outcome> {
        let mut command = std::process::Command::new(program);
        command
            .args(argv)
            .stdin(std::process::Stdio::null())
            .process_group(0);
        if !show {
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
        command.spawn().map_err(|e| {
            // the OS says why (not found, no permission); it names nothing of ours
            Outcome::NotRun(format!("cannot start `{}`: {e}", program.display()))
        })
    }

    fn start(&self, program: &Path, argv: &[String], show: bool, timeout: Duration) -> Outcome {
        let mut child = match self.spawn(program, argv, show) {
            Ok(child) => child,
            Err(outcome) => return outcome,
        };
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Outcome::Exited(status.code()),
                Ok(None) => {}
                Err(e) => {
                    kill_group(&mut child);
                    return Outcome::NotRun(format!("cannot wait: {e}"));
                }
            }
            if std::time::Instant::now() >= deadline {
                kill_group(&mut child);
                return Outcome::TimedOut;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn kill_group(child: &mut std::process::Child) {
    let Some(pid) = i32::try_from(child.id()).ok().filter(|p| *p > 0) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    // SAFETY: `kill(2)` takes a process group and a signal and has no other precondition. The
    // child was started in a process group of its own (`process_group(0)`), whose id is its pid;
    // it is unreaped, so that id is nobody else's.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl Runner for SystemRunner {
    /// ssh: what the far side prints is dropped.
    fn ssh(&self, program: &Path, argv: &[String], timeout: Duration) -> Outcome {
        self.start(program, argv, false, timeout)
    }

    /// `fleet ensure` here: its report goes on as it is.
    fn local(&self, program: &Path, argv: &[String], timeout: Duration) -> Outcome {
        self.start(program, argv, true, timeout)
    }

    /// All calls started together, each within `timeout` of the step's start: past the
    /// limit every child still running has its process group killed and is reaped, so
    /// one sleeping machine does not lengthen the step past about `timeout`.
    fn ssh_many(&self, program: &Path, calls: &[Vec<String>], timeout: Duration) -> Vec<Outcome> {
        let began = std::time::Instant::now();
        let mut outcomes: Vec<Option<Outcome>> = vec![None; calls.len()];
        let mut pending: Vec<(usize, std::process::Child)> = Vec::new();
        for (i, argv) in calls.iter().enumerate() {
            match self.spawn(program, argv, false) {
                Ok(child) => pending.push((i, child)),
                Err(outcome) => outcomes[i] = Some(outcome),
            }
        }
        let deadline = began + timeout;
        while !pending.is_empty() {
            let mut still: Vec<(usize, std::process::Child)> = Vec::new();
            for (i, mut child) in pending {
                match child.try_wait() {
                    Ok(Some(status)) => outcomes[i] = Some(Outcome::Exited(status.code())),
                    Ok(None) => still.push((i, child)),
                    Err(e) => {
                        kill_group(&mut child);
                        outcomes[i] = Some(Outcome::NotRun(format!("cannot wait: {e}")));
                    }
                }
            }
            pending = still;
            if pending.is_empty() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                for (i, mut child) in pending {
                    kill_group(&mut child);
                    outcomes[i] = Some(Outcome::TimedOut);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        outcomes
            .into_iter()
            .map(|o| o.unwrap_or_else(|| Outcome::NotRun("the call was not run".to_owned())))
            .collect()
    }
}

/// What the tests may make the binary do that no real run may; nothing without their gate.
#[derive(Debug, Default)]
struct Seams {
    /// The most one host may take, in milliseconds.
    host_timeout: Option<Duration>,
    /// The round's budget, in milliseconds.
    round_budget: Option<Duration>,
    /// The most one host asked to push may take, in milliseconds.
    push_timeout: Option<Duration>,
    /// The `ssh` to run, instead of the one on the PATH.
    ssh: Option<PathBuf>,
    /// Stands in for `~/.config/systemd/user`.
    unit_dir: Option<PathBuf>,
    /// Stands in for `~/.secrets`.
    secrets: Option<PathBuf>,
    /// Stands in for the `llm4cc` that posts a sleep-state change to the patrol watcher.
    llm4cc: Option<PathBuf>,
}

fn seams() -> Result<Seams, String> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut seams = Seams::default();
    if get("CLAUDECAT_TEST_SEAMS").as_deref() != Some("1") {
        return Ok(seams);
    }
    let ms = |name: &str| {
        get(name)
            .map(|v| {
                v.parse::<u64>()
                    .map_err(|_| format!("{name} is {v:?}: a number of milliseconds"))
            })
            .transpose()
            .map(|ms| ms.map(Duration::from_millis))
    };
    seams.host_timeout = ms("CLAUDECAT_PATROL_HOST_TIMEOUT_MS")?;
    seams.round_budget = ms("CLAUDECAT_PATROL_ROUND_BUDGET_MS")?;
    seams.push_timeout = ms("CLAUDECAT_PATROL_PUSH_TIMEOUT_MS")?;
    seams.ssh = get("CLAUDECAT_SSH_PROGRAM").map(PathBuf::from);
    seams.unit_dir = get("CLAUDECAT_SYSTEMD_UNIT_DIR").map(PathBuf::from);
    seams.secrets = get("CLAUDECAT_SECRETS_PATH").map(PathBuf::from);
    seams.llm4cc = get("CLAUDECAT_LLM4CC")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    Ok(seams)
}

/// This machine's name and home: where every patrol command starts.
fn self_host() -> Result<(String, String), String> {
    let home = home()?;
    let me = crate::host::resolve_host()
        .ok_or_else(|| "this machine's host name cannot be determined".to_owned())?;
    Ok((me, home))
}

/// `dir`, made if it is not there: this user's alone from the moment it is made (0700 as it is
/// created, and every parent it has to make), whatever the umask, like the gate's directory. A
/// directory that is there already is left as it is; a file where it should be is said.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(dir)
}

fn result_path() -> PathBuf {
    crate::data_dir::data_dir().join(RESULT_FILE)
}

fn history_path() -> PathBuf {
    crate::data_dir::data_dir().join(HISTORY_FILE)
}

fn lock_path() -> PathBuf {
    crate::data_dir::data_dir().join(LOCK_FILE)
}

/// A round that could not begin, or a backup's standing by whose heartbeat could not be written:
/// said on stderr (exit 1), and written as the result file's reason, with no hosts, so that the
/// notifier tells of it rather than of an older round. The history is not touched: what each
/// host came to in the rounds before is still what it came to.
fn could_not(reason: String, host: &str, role: Option<&str>) -> i32 {
    let result = PatrolResult {
        host: host.to_owned(),
        role: role.map(str::to_owned),
        reason: Some(reason.clone()),
        hosts: Vec::new(),
    };
    if let Err(e) = result.save(&result_path()) {
        return fail(&format!(
            "fleet patrol: {reason}; and the result file cannot be written: {e}"
        ));
    }
    fail(&format!("fleet patrol: {reason}"))
}

fn runner_env(
    seams: &Seams,
    home: &str,
    me: String,
    hosts: Vec<ListedHost>,
    only: Option<String>,
) -> CheckEnv<'static> {
    CheckEnv {
        hosts,
        me,
        only,
        runner: &SystemRunner,
        ssh: seams.ssh.clone().unwrap_or_else(|| PathBuf::from("ssh")),
        timeout: seams.host_timeout.unwrap_or(HOST_TIMEOUT),
        unit_dir: seams
            .unit_dir
            .clone()
            .or_else(|| Some(PathBuf::from(home).join(".config/systemd/user"))),
        secrets: seams
            .secrets
            .clone()
            .or_else(|| Some(PathBuf::from(home).join(".secrets"))),
    }
}

/// `fleet patrol`: one round, when this machine has a role in it (5.1, 5.2); a backup behind a
/// primary that is well writes its heartbeat alone.
pub fn cmd_run() -> i32 {
    // the round's clock starts here: what the round reads from Turso is part of its budget
    let clock = SystemClock(std::time::Instant::now());
    let (me, home) = match self_host() {
        Ok(x) => x,
        Err(e) => return fail(&format!("fleet patrol: {e}.")),
    };
    let seams = match seams() {
        Ok(s) => s,
        Err(e) => return fail(&format!("fleet patrol: {e}.")),
    };
    // The lock is a file in the data dir, which a machine that has not run `update` yet has
    // not got: the directory is made first, this user's alone from the moment it is made.
    let data = crate::data_dir::data_dir();
    if let Err(e) = make_private_dir(&data) {
        return fail(&format!(
            "fleet patrol: the data dir {} cannot be made: {e}",
            data.display()
        ));
    }
    // one round at a time on this machine: the lock is held to the end of this function. A
    // second round finds it taken and does nothing: it would run the same hosts a second time
    // and both would write the result file
    let _lock = match crate::fleet_ensure::take_lock(&lock_path()) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            println!(
                "fleet patrol: another round is still running on this machine: nothing done"
            );
            return 0;
        }
        // whether a round is running cannot be told: not one to add to it
        Err(e) => {
            return could_not(
                format!("it cannot be told whether another round is running (the lock {LOCK_FILE} cannot be taken): {e}"),
                &me,
                None,
            )
        }
    };
    let store = match open_store() {
        Ok(s) => s,
        Err(e) => return could_not(format!("the role table cannot be read: {e}"), &me, None),
    };
    let decision = match store.list_patrol().and_then(|rows| decide(&rows, &me)) {
        Ok(d) => d,
        Err(e) => return could_not(format!("the role table cannot be read: {e}"), &me, None),
    };
    let (role, why, generation) = match decision {
        Decision::Idle(line) => {
            println!("fleet patrol: {line}");
            return 0;
        }
        // The backup, behind a primary that is well: no round, so neither the result file nor the
        // history is written. Its heartbeat is, though it reached no host: the standing by is
        // what `show` tells a backup that died by. The lock is taken as for any round
        Decision::Standby { generation } => {
            println!("fleet patrol: {}", standby_line());
            // A heartbeat that cannot be written is told of as a round that could not begin is:
            // exit 1, and a result file holding this failure alone. The notifier runs on that
            // exit and reads that file: without one it has nothing to post, and with an older
            // round's it posts that one, and never says the heartbeat failed
            if let Err(reason) = write_heartbeat(&store, Role::Backup, &me, generation, false) {
                return could_not(reason, &me, Some(Role::Backup.as_str()));
            }
            return 0;
        }
        Decision::Patrol {
            role,
            reason,
            generation,
        } => (role, reason, generation),
    };
    let read = store
        .enabled_hosts()
        .and_then(|enabled| Ok((enabled, store.list_hosts()?, store.list()?)));
    let (enabled, hosts, snapshots) = match read {
        Ok(x) => x,
        Err(e) => {
            return could_not(
                format!("what to patrol cannot be read: {e}"),
                &me,
                Some(role.as_str()),
            )
        }
    };
    // What the hosts' last sleep readings and the always-on list say, for the suffixes of
    // this round's report only: read here, by the patrol alone (no gate, no push reads
    // them), and best effort -- a table or a value that cannot be read claims nothing and
    // stops nothing, so a binary too old to have written either still patrols exactly as
    // it did. The watcher posting at the end of the round does not use these: it reads
    // both again there (`post_sleep_changes`), so what it tells is fresh at that moment.
    // This read is the one synchronous database read of this kind before the round's
    // result is saved, so it makes exactly the one request it made before the sleep
    // table learnt `unattended_sleep_secs`: the `without_adding_columns` read adds no
    // column and sends nothing again, where a table missing the column fails this read
    // as any failed best-effort read does (one line, and the round goes on without sleep
    // notes). The end step, which has a deadline, adds the column there, and the next
    // round reads the readings here.
    let (sleep_readings, always_on) = match store
        .list_sleep_readings_without_adding_columns()
        .and_then(|readings| {
            store
                .setting(crate::fleet_settings::ALWAYS_ON)
                .map(|value| (readings, value))
        }) {
        Ok((readings, value)) => {
            let hosts = match &value {
                None => Vec::new(),
                Some(v) => match crate::fleet_settings::parse_always_on(v) {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!(
                            "fleet patrol: the always-on list cannot be read and claims nothing: {e}"
                        );
                        Vec::new()
                    }
                },
            };
            (readings, hosts)
        }
        Err(e) => {
            eprintln!("fleet patrol: the sleep readings cannot be read and say nothing: {e}");
            (Vec::new(), Vec::new())
        }
    };
    let path = result_path();
    // the counts of a host come from the history, not from the result file: a round that could
    // not begin replaced that with one holding no hosts
    let previous = read_history(&history_path()).hosts;
    // read only here, when a round is actually run: an idle or standing-by round says nothing
    // about a limit it does not use
    let silent_days = silent_days(&|k| std::env::var(k).ok(), &|line| eprintln!("{line}"));
    let started = crate::gate::unix_now();
    let round = run_round(&RoundEnv {
        targets: plan(
            &enabled,
            &hosts,
            &me,
            &snapshots,
            crate::gate::unix_now(),
            silent_days,
        ),
        previous: previous.clone(),
        runner: &SystemRunner,
        ssh: seams.ssh.clone().unwrap_or_else(|| PathBuf::from("ssh")),
        claudecat: std::env::current_exe()
            .map_err(|e| format!("cannot tell where this program is: {e}")),
        timeout: seams.host_timeout.unwrap_or(HOST_TIMEOUT),
        clock: &clock,
        budget: seams.round_budget.unwrap_or(ROUND_BUDGET),
    });
    // Who is asked to push once the round is written up: planned here, from the round as
    // the ensures left it, and asked only after the heartbeat below.
    let push_plan = plan_push(&hosts, &me, &round);
    let mut observations = Vec::new();
    for row in &round.hosts {
        let up = round.reached_hosts.contains(&row.host);
        if up
            || (round.ssh_failed_hosts.contains(&row.host)
                && matches!(row.result.as_str(), UNREACHABLE | TIMEOUT))
        {
            observations.push(SshObservation {
                host: row.host.clone(),
                at: started,
                up,
            });
        }
    }
    let mut results = round.hosts;
    // Enrich the report after planning pushes. A login warning must never
    // hide a failed ensure, change reachability or cause an extra dispatch.
    let now = crate::gate::unix_now();
    for snapshot in &snapshots {
        use crate::fleet_wrangler::LoginNote;
        // an unverified login is no `attention`: the tools table alone says it
        let Some(LoginNote::Attention(note)) =
            crate::fleet_wrangler::expiry(snapshot.snapshot.tools.as_ref(), now)
        else {
            continue;
        };
        if let Some(row) = results.iter_mut().find(|r| r.host == snapshot.host) {
            if row.result == OK {
                row.result = ATTENTION.into();
                row.consecutive = consecutive(&previous, &row.host, ATTENTION);
            }
            row.reason.push_str(&format!("; {note}"));
        } else {
            println!(
                "{}: attention — {note}",
                crate::fleet_sessions::printable(&snapshot.host)
            );
        }
    }
    annotate_sleep(&mut results, &sleep_readings, &always_on);
    for h in &results {
        println!("{}: {} — {}", h.host, h.result, h.reason);
    }
    let result = PatrolResult {
        host: me.clone(),
        role: Some(role.as_str().to_owned()),
        reason: why.map(str::to_owned),
        hosts: results,
    };
    if let Err(e) = result.save(&path) {
        return fail(&format!(
            "fleet patrol: the result file cannot be written: {e}"
        ));
    }
    let code = exit_code(why, &result.hosts);
    if let Err(e) = PatrolHistory::after(&result.hosts).save(&history_path()) {
        return fail(&format!(
            "fleet patrol: the history file cannot be written: {e}"
        ));
    }
    // the end of the round: effective when it reached a remote host, or when it attempted
    // no remote at all (every other host silent, or none) -- there was nothing more to
    // reach. A remote attempted and not reached (ssh 255, an unusable row, past the
    // budget) keeps the round not effective.
    let effective = round.reached || !round.attempted_remote;
    if let Err(reason) = write_heartbeat(&store, role, &me, generation, effective) {
        return fail(&format!("fleet patrol: {reason}"));
    }
    // Advisory only, after the heartbeat. Reuse the round's snapshots and
    // never change its status, history or routing.
    let mut dispatch_rows = Vec::new();
    if let Ok((rows, _)) = store.squad_rows() {
        let groups = crate::fleet_sessions::squads(&rows);
        if !groups.is_empty() {
            let limit = crate::fleet_cmd::report_stale_limit_secs();
            let now = crate::gate::unix_now();
            for line in crate::fleet_flagship::warnings(&groups, |host| {
                snapshots.iter().any(|s| {
                    s.host == host
                        && crate::fleet_view::parse_rfc3339_utc(&s.updated_at)
                            .is_some_and(|t| now.abs_diff(t) > limit)
                })
            }) {
                println!("{line}");
            }
        }
        dispatch_rows = rows;
    }
    // After the result, the history and the heartbeat, before the sleep-state posting:
    // every host this round did not reach is asked once to push, all at the same time,
    // so a machine the ensures skip (a Mac, a silent one, one with disabled rows only)
    // still reports and is patrolled from the next round on. Nothing of it can hold up
    // the writes above, and `code`, `reached` and `attempted_remote` were decided
    // before it and never change by it. Together with the sleep posting below it stays
    // well inside `ROUND_MARGIN` (asserted in the tests).
    observations.extend(ask_unreached_to_push(
        &SystemRunner,
        &seams.ssh.clone().unwrap_or_else(|| PathBuf::from("ssh")),
        &push_plan,
        seams.push_timeout.unwrap_or(PUSH_TIMEOUT),
    ));
    // After the result, the history and the heartbeat succeeded, before dispatch checks:
    // a change of an always-on host's sleep state is posted once to the patrol watcher, so
    // a round that exits 0 still tells somebody (the lines above stay in this log alone).
    // Nothing of it can delay or lose the writes above, and `code` was decided before it
    // and never changes by it. Best effort as the suffixes are: a failed post leaves what
    // was told unwritten and is tried again next round; the watcher not set posts nothing
    // and writes nothing.
    let board = crate::fleet_wake::Llm4cc {
        program: seams
            .llm4cc
            .clone()
            .unwrap_or_else(|| PathBuf::from(crate::fleet_wake::LLM4CC)),
        search: vec![
            PathBuf::from(&home).join(".local/bin"),
            PathBuf::from(&home).join(".cargo/bin"),
        ],
    };
    // only a round that was effective judges who is away
    let captains = effective.then(|| {
        let mut history = PatrolHistory::after(&result.hosts);
        history.count_ssh_down(&previous, &result.hosts, &observations);
        if let Err(e) = history.save(&history_path()) {
            eprintln!("fleet patrol: which hosts ssh does not reach could not be kept: {e}");
        }
        let unreachable = history.long_unreachable();
        (
            std::time::Instant::now(),
            watch_captains(board.clone(), unreachable),
        )
    });
    // whole step on its own thread: inside at `SLEEP_POST_BUDGET` (nothing new is begun
    // past it), outside at `sleep_post_outer_timeout`, so a post started just before the
    // inner bound still ends and is recorded inside, and only a hung database call or
    // DNS lookup meets the outer deadline and ends the round instead of holding the
    // lock (see `post_sleep_changes_bounded`); `code` above is already decided and
    // never changes.
    post_sleep_changes_bounded(
        observations,
        store,
        board.clone(),
        me,
        SLEEP_POST_BUDGET,
        sleep_post_outer_timeout(SLEEP_POST_BUDGET),
    );
    let mut findings = crate::fleet_ilogpipe::Findings::default();
    if std::env::var("CLAUDECAT_ILOGPIPE").as_deref() == Ok("1") {
        findings.patrol(&result.hosts);
        let limit = crate::fleet_cmd::report_stale_limit_secs();
        for snap in &snapshots {
            if !result
                .hosts
                .iter()
                .any(|r| r.host == snap.host && r.result == OK)
                || crate::fleet_view::parse_rfc3339_utc(&snap.updated_at)
                    .is_none_or(|t| now.abs_diff(t) > limit)
            {
                continue;
            }
            for (session, pulse) in &snap.snapshot.inbox {
                if dispatch_rows.iter().any(|r| {
                    r.host == snap.host
                        && r.session == *session
                        && r.enabled == Some(true)
                        && r.updated_at.as_ref() == Some(&pulse.registration)
                }) {
                    pulse.findings(&snap.host, session, now, &mut findings);
                }
            }
        }
    }
    crate::fleet_dispatch::patrol(dispatch_rows, board);
    if let Some((began, heard)) = captains {
        let left = sleep_post_outer_timeout(CAPTAINS_BUDGET).saturating_sub(began.elapsed());
        if heard.recv_timeout(left).is_err() {
            eprintln!("fleet patrol: captains: not finished, the next round goes on");
        }
    }
    // Last, after all operational decisions, writes and notifications.
    findings.automatic("patrol");
    code
}

/// This machine's heartbeat for `role` written under the `generation` its round began with, the
/// same for a round that patrolled and for one that stood by. `Err` holds the reason (what came
/// after `fleet patrol:`) when it cannot be written. A machine that was replaced in its role
/// meanwhile, and given it back as a new assignment, refreshed nothing: said on stderr, and no
/// error.
fn write_heartbeat<H: Http>(
    store: &Store<'_, H>,
    role: Role,
    me: &str,
    generation: i64,
    effective: bool,
) -> Result<(), String> {
    match store.patrol_heartbeat(role, me, generation, effective) {
        Ok(1) => Ok(()),
        Ok(_) => {
            eprintln!(
                "fleet patrol: this machine is no longer the {}: its heartbeat was not refreshed",
                role.as_str()
            );
            Ok(())
        }
        Err(e) => Err(format!("the heartbeat cannot be written: {e}")),
    }
}

/// `fleet patrol show`: the two roles and how long ago each last patrolled.
pub fn cmd_show(json: bool) -> i32 {
    let rows = match with_store("patrol show", |s| s.list_patrol()) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    if json {
        println!("{}", render_show_json(&rows));
    } else if rows.is_empty() {
        let _ = writeln!(
            std::io::stderr(),
            "fleet patrol show: no role assigned; name the two machines with `claudecat fleet patrol assign --primary <host> --backup <host>`"
        );
    } else {
        print!("{}", render_show(&rows));
    }
    0
}

/// What `fleet patrol assign` was given.
pub struct AssignArgs {
    pub primary: String,
    pub backup: String,
    /// Assign without asking each host first: for a machine that assigns from where the patrol
    /// machines cannot be reached, as the check asks from here. The escape hatch, and no more.
    pub skip_check: bool,
}

/// `fleet patrol assign` (3.3, 5.1): both hosts checked, each for itself (whether it can be
/// reached and can notify), then both roles written at once.
pub fn cmd_assign(args: AssignArgs) -> i32 {
    let what = "patrol assign";
    let (me, home) = match self_host() {
        Ok(x) => x,
        Err(e) => return fail(&format!("fleet {what}: {e}.")),
    };
    let seams = match seams() {
        Ok(s) => s,
        Err(e) => return fail(&format!("fleet {what}: {e}.")),
    };
    let pair = host_arg(&args.primary).and_then(|p| host_arg(&args.backup).map(|b| (p, b)));
    let (primary, backup) = match pair {
        Ok(x) => x,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    if primary == backup {
        return fail(&format!(
            "fleet {what}: the primary and the backup are both `{primary}`: two different machines are needed, or one stall stops every patrol"
        ));
    }
    let (hosts, snapshots) = match with_store(what, |s| Ok((s.list_hosts()?, s.list()?))) {
        Ok(x) => x,
        Err(e) => return fail(&e),
    };
    for host in [&primary, &backup] {
        if !hosts.iter().any(|h| h.host == *host && h.state == "ok") {
            return fail(&format!(
                "fleet {what}: {host} is not in claudecat_fleet_hosts with a usable row: add it with `claudecat fleet hosts set {host} user@addr[:port]`"
            ));
        }
        match snapshots.iter().find(|r| r.host == *host) {
            Some(r) if r.snapshot.os == "macos" => {
                return fail(&format!(
                    "fleet {what}: {host} is a Mac: macOS restores its sessions itself, and ensure refuses to run there"
                ))
            }
            Some(_) => {}
            None => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fleet {what}: warning: no machine has pushed under host `{host}`; it must be that machine's own name"
                );
            }
        }
    }
    if !args.skip_check {
        let env = runner_env(&seams, &home, me.clone(), hosts, None);
        let mut wrong = Vec::new();
        for host in [&primary, &backup] {
            let line = check_host(&env, host, env.hosts.iter().find(|h| h.host == *host));
            if let Err(e) = &line.said {
                let _ = writeln!(std::io::stderr(), "fleet {what}: {}: {e}", line.subject);
                wrong.push(line.subject);
            }
        }
        if !wrong.is_empty() {
            return fail(&format!(
                "fleet {what}: the check failed for {}; fix it, or pass --skip-check to assign anyway",
                wrong.join(", ")
            ));
        }
    }
    if let Err(e) = with_store(what, |s| s.assign_patrol(&primary, &backup, &me)) {
        return fail(&e);
    }
    println!("assigned: primary {primary}, backup {backup}, by {me}; both heartbeats start now");
    0
}

/// `fleet patrol check [--host H]`: ask each host over ssh, by the patrol's own road, whether
/// it can notify (the ssh works, the notification unit's file is there, the key the notifier
/// needs is in `~/.secrets` there); this machine is looked at instead.
pub fn cmd_check(host: Option<String>) -> i32 {
    let what = "patrol check";
    let (me, home) = match self_host() {
        Ok(x) => x,
        Err(e) => return fail(&format!("fleet {what}: {e}.")),
    };
    let seams = match seams() {
        Ok(s) => s,
        Err(e) => return fail(&format!("fleet {what}: {e}.")),
    };
    let only = match host.map(|h| host_arg(&h)).transpose() {
        Ok(o) => o,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let hosts = match with_store(what, |s| s.list_hosts()) {
        Ok(h) => h,
        Err(e) => return fail(&e),
    };
    let lines = check(&runner_env(&seams, &home, me, hosts, only));
    if lines.is_empty() {
        let _ = writeln!(
            std::io::stderr(),
            "fleet {what}: no host recorded; add one with `claudecat fleet hosts set <host> user@addr[:port]`"
        );
        return 0;
    }
    for l in &lines {
        match &l.said {
            Ok(()) => println!("{}: ok", l.subject),
            Err(e) => println!("{}: {e}", l.subject),
        }
    }
    i32::from(!all_ok(&lines))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_store::Config;
    use rusqlite::types::Value as Sql;
    use rusqlite::{params_from_iter, Connection};
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    /// Turso as the tests have it: every statement of a pipeline runs on one in-memory SQLite and
    /// the reply is shaped as Turso shapes it, so the SQL is really executed.
    struct Sqlite {
        conn: Mutex<Connection>,
        bodies: RefCell<Vec<Value>>,
        /// The database does not know `pragma_table_info`: the look at the role table's columns
        /// is refused.
        blind: Cell<bool>,
        /// The role table cannot be altered just now.
        locked: Cell<bool>,
        /// Turso is not reached at all: every call fails before any statement is run.
        down: Cell<bool>,
        /// How many calls came.
        posts: Cell<u32>,
    }

    impl Sqlite {
        /// The store on a database whose role table is the one any patrol command leaves.
        fn new() -> Sqlite {
            Sqlite::on(CREATE_PATROL_SQL)
        }

        /// The store on a database whose role table is the one `table` makes.
        fn on(table: &str) -> Sqlite {
            Sqlite {
                conn: Mutex::new({
                    let conn = Connection::open_in_memory().unwrap();
                    conn.execute_batch(table).unwrap();
                    conn
                }),
                bodies: RefCell::new(Vec::new()),
                blind: Cell::new(false),
                locked: Cell::new(false),
                down: Cell::new(false),
                posts: Cell::new(0),
            }
        }

        fn store(&self) -> Store<'_, Sqlite> {
            Store {
                config: Config {
                    url: "turso://db.example.io".into(),
                    token: "SECRET-TOKEN".into(),
                },
                http: self,
                timeout: Duration::from_secs(2),
            }
        }

        fn stamp(&self, sql: &str) {
            self.conn.lock().unwrap().execute_batch(sql).unwrap();
        }

        /// (heartbeat_at, effective_at, heartbeat age, effective age) of `role`, read straight
        /// from SQLite by the SELECT the patrol reads.
        fn role(&self, role: &str) -> Option<(String, String, Option<i64>, Option<i64>)> {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(SELECT_PATROL_SQL).unwrap();
            let names: Vec<String> = stmt.column_names().iter().map(|n| n.to_string()).collect();
            let at = |name: &str| names.iter().position(|n| *n == name).unwrap();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                if row.get::<_, String>(at("role")).unwrap() != role {
                    continue;
                }
                let text = |name: &str| row.get::<_, String>(at(name)).unwrap();
                return Some((
                    text("heartbeat_at"),
                    text("effective_at"),
                    row.get::<_, Option<i64>>(at("heartbeat_age"))
                        .ok()
                        .flatten(),
                    row.get::<_, Option<i64>>(at("effective_age"))
                        .ok()
                        .flatten(),
                ));
            }
            None
        }
    }

    impl Http for Sqlite {
        fn post(
            &self,
            _url: &str,
            _token: &str,
            body: &str,
            _timeout: Duration,
        ) -> Result<String, String> {
            self.posts.set(self.posts.get() + 1);
            if self.down.get() {
                return Err("cannot reach Turso: connection refused".to_owned());
            }
            let body: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
            self.bodies.borrow_mut().push(body.clone());
            let mut requests = Vec::new();
            for r in body["requests"].as_array().unwrap() {
                if r["type"] != "execute" {
                    continue;
                }
                let args = r["stmt"]["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|v| match v["type"].as_str() {
                                Some("null") => Sql::Null,
                                Some("integer") => Sql::Integer(
                                    v["value"]
                                        .as_str()
                                        .and_then(|s| s.parse().ok())
                                        .unwrap_or(0),
                                ),
                                _ => Sql::Text(v["value"].as_str().unwrap_or_default().to_owned()),
                            })
                            .collect::<Vec<Sql>>()
                    })
                    .unwrap_or_default();
                requests.push((
                    r["stmt"]["sql"].as_str().unwrap_or_default().to_owned(),
                    args,
                ));
            }
            let conn = self.conn.lock().unwrap();
            let mut results = Vec::new();
            for r in body["requests"].as_array().unwrap() {
                if r["type"] != "execute" {
                    results.push(json!({"type": "ok", "response": {"type": "close"}}));
                    continue;
                }
                let (sql, args) = requests
                    .iter()
                    .find(|(s, _)| Some(s.as_str()) == r["stmt"]["sql"].as_str())
                    .unwrap();
                // what this database refuses, as Turso would say it
                let refused =
                    if self.locked.get() && sql.starts_with("ALTER TABLE claudecat_fleet_patrol") {
                        Some("database is locked")
                    } else if self.blind.get() && sql.contains("pragma_table_info") {
                        Some("no such function: pragma_table_info")
                    } else {
                        None
                    };
                if let Some(said) = refused {
                    results.push(json!({"type": "error", "error": {"message": said}}));
                    continue;
                }
                let mut stmt = match conn.prepare(sql) {
                    Ok(stmt) => stmt,
                    Err(e) => {
                        results.push(json!({"type": "error", "error": {"message": e.to_string()}}));
                        continue;
                    }
                };
                if sql.starts_with("SELECT") {
                    let columns = stmt.column_count();
                    let mut rows = stmt.query(params_from_iter(args)).unwrap();
                    let mut out = Vec::new();
                    while let Some(row) = rows.next().unwrap() {
                        let cells: Vec<Value> = (0..columns)
                            .map(|i| match row.get_ref(i).unwrap() {
                                rusqlite::types::ValueRef::Null => json!({"type": "null"}),
                                rusqlite::types::ValueRef::Integer(n) => {
                                    json!({"type": "integer", "value": n.to_string()})
                                }
                                rusqlite::types::ValueRef::Text(t) => json!({
                                    "type": "text",
                                    "value": String::from_utf8_lossy(t)
                                }),
                                other => json!({"type": "float", "value": format!("{other:?}")}),
                            })
                            .collect();
                        out.push(Value::Array(cells));
                    }
                    results.push(json!({"type": "ok", "response": {"type": "execute",
                        "result": {"cols": [], "rows": out}}}));
                } else {
                    match stmt.execute(params_from_iter(args)) {
                        Ok(n) => results.push(json!({"type": "ok", "response": {"type": "execute",
                            "result": {"cols": [], "rows": [], "affected_row_count": n}}})),
                        Err(e) => results
                            .push(json!({"type": "error", "error": {"message": e.to_string()}})),
                    }
                }
            }
            Ok(json!({"results": results}).to_string())
        }
    }

    /// (sql, what it bound) of every statement of the last pipeline sent.
    fn written(db: &Sqlite) -> Vec<(String, Vec<String>)> {
        let bodies = db.bodies.borrow();
        let body = bodies.last().expect("nothing was sent to Turso");
        body["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| {
                let sql = r["stmt"]["sql"].as_str()?.to_owned();
                let args = r["stmt"]["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|v| v["value"].as_str().unwrap_or_default().to_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                Some((sql, args))
            })
            .collect()
    }

    /// Every statement sent to Turso, in order, over all the pipelines.
    fn every_statement(db: &Sqlite) -> Vec<String> {
        db.bodies
            .borrow()
            .iter()
            .flat_map(|body| body["requests"].as_array().into_iter().flatten())
            .filter_map(|r| r["stmt"]["sql"].as_str())
            .map(str::to_owned)
            .collect()
    }

    impl PatrolRow {
        fn like(
            role: &str,
            host: &str,
            heartbeat_age: Option<i64>,
            effective_age: Option<i64>,
        ) -> PatrolRow {
            PatrolRow {
                role: role.into(),
                host: host.into(),
                heartbeat_at: "2026-11-29T00:00:00Z".into(),
                heartbeat_age,
                effective_at: "2026-11-29T00:00:00Z".into(),
                effective_age,
                assigned_by: "i5".into(),
                assigned_at: "2026-11-29T00:00:00Z".into(),
                generation: Some(0),
                state: "ok",
                reason: None,
            }
        }
    }

    #[test]
    fn assign_writes_both_roles_with_fresh_heartbeats_and_who_assigned() {
        let db = Sqlite::new();
        db.store().assign_patrol("nuc", "gpu", "i5").unwrap();
        let sent = written(&db);
        let rows = db.store().list_patrol().unwrap();
        let of = |role: &str| {
            rows.iter()
                .find(|r| r.role == role)
                .unwrap_or_else(|| panic!("{role} was not written: {rows:?}"))
        };
        assert_eq!(
            (of("primary").host.as_str(), of("backup").host.as_str()),
            ("nuc", "gpu")
        );
        for r in &rows {
            assert_eq!((r.assigned_by.as_str(), r.state), ("i5", "ok"), "{r:?}");
            // a new assignment has its grace: both clocks start when it is assigned
            let (heartbeat, effective) = (r.heartbeat_age, r.effective_age);
            assert!(
                matches!((heartbeat, effective), (Some(0..=2), Some(0..=2))),
                "both ages are there and by the database's clock: {r:?}"
            );
            assert_eq!(
                (r.effective_at.as_str(), r.assigned_at.as_str()),
                (r.heartbeat_at.as_str(), r.heartbeat_at.as_str())
            );
        }
        // the time is the database's: nothing is bound that could be a stamp of this machine
        let assign = sent
            .iter()
            .find(|(sql, _)| sql.starts_with("INSERT INTO claudecat_fleet_patrol"))
            .unwrap();
        assert_eq!(assign.1, ["nuc", "i5", "gpu", "i5"]);
    }

    #[test]
    fn assign_writes_both_roles_or_neither() {
        let db = Sqlite::new();
        db.store().assign_patrol("nuc", "gpu", "i5").unwrap();
        db.stamp("CREATE TRIGGER refuse BEFORE UPDATE ON claudecat_fleet_patrol WHEN NEW.role = 'backup' BEGIN SELECT RAISE(ABORT, 'refused'); END");
        let err = db.store().assign_patrol("other", "tp", "i5").unwrap_err();
        assert!(err.contains("refused"), "{err}");
        let rows = db.store().list_patrol().unwrap();
        let hosts: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.role.as_str(), r.host.as_str()))
            .collect();
        assert_eq!(hosts, [("backup", "gpu"), ("primary", "nuc")]);
    }

    #[test]
    fn a_heartbeat_is_stamped_by_the_database_and_effective_only_once_something_was_reached() {
        let db = Sqlite::new();
        db.store().assign_patrol("nuc", "gpu", "i5").unwrap();
        db.stamp("UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z', effective_at = '2000-01-01T00:00:00Z'");
        // a round that reached nothing: the patrol is alive, but it got nothing done
        assert_eq!(
            db.store()
                .patrol_heartbeat(Role::Primary, "nuc", 0, false)
                .unwrap(),
            1
        );
        let (_, effective, heartbeat_age, effective_age) = db.role("primary").unwrap();
        assert_eq!(effective, "2000-01-01T00:00:00Z");
        assert!(
            heartbeat_age.unwrap() <= 2 && effective_age.unwrap() > 800_000_000,
            "heartbeat {heartbeat_age:?}, effective {effective_age:?}"
        );
        // the other role's row is not touched
        assert_eq!(db.role("backup").unwrap().0, "2000-01-01T00:00:00Z");
        let bound = written(&db)
            .into_iter()
            .find(|(sql, _)| sql.starts_with("UPDATE claudecat_fleet_patrol"))
            .unwrap()
            .1;
        assert_eq!(bound, ["0", "primary", "nuc", "0"]);
        // a round that reached a host
        assert_eq!(
            db.store()
                .patrol_heartbeat(Role::Primary, "nuc", 0, true)
                .unwrap(),
            1
        );
        assert!(db.role("primary").unwrap().3.unwrap() <= 2);
    }

    #[test]
    fn a_host_that_was_replaced_in_its_role_cannot_refresh_the_heartbeat() {
        let db = Sqlite::new();
        db.store().assign_patrol("nuc", "gpu", "i5").unwrap();
        // nuc is replaced while its round is still running
        db.store().assign_patrol("other", "gpu", "i5").unwrap();
        db.stamp("UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z'");
        assert_eq!(
            db.store()
                .patrol_heartbeat(Role::Primary, "nuc", 0, true)
                .unwrap(),
            0
        );
        assert_eq!(db.role("primary").unwrap().0, "2000-01-01T00:00:00Z");
        assert_eq!(db.role("backup").unwrap().0, "2000-01-01T00:00:00Z");
        // the machine that holds the role now can, under the generation `assign` gave it
        assert_eq!(
            db.store()
                .patrol_heartbeat(Role::Primary, "other", 1, true)
                .unwrap(),
            1
        );
        assert_ne!(db.role("primary").unwrap().0, "2000-01-01T00:00:00Z");
    }

    #[test]
    fn ages_are_turso_s_arithmetic_and_past_30_minutes_is_stale() {
        let db = Sqlite::new();
        db.stamp("INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at) VALUES ('primary', 'nuc', strftime('%Y-%m-%dT%H:%M:%SZ','now','-31 minutes'), strftime('%Y-%m-%dT%H:%M:%SZ','now','-5 minutes'), 'i5', '2026-11-29T00:00:00Z'), ('backup', 'gpu', strftime('%Y-%m-%dT%H:%M:%SZ','now','-1790 seconds'), strftime('%Y-%m-%dT%H:%M:%SZ','now'), 'i5', '2026-11-29T00:00:00Z')");
        let rows = db.store().list_patrol().unwrap();
        let of = |role: &str| rows.iter().find(|r| r.role == role).unwrap();
        assert!(
            (1860..=1875).contains(&of("primary").heartbeat_age.unwrap()),
            "{:?}",
            of("primary")
        );
        assert!((300..=305).contains(&of("primary").effective_age.unwrap()));
        // just under 30 minutes, with room for a second that passes before the row is read
        assert!((1790..=1795).contains(&of("backup").heartbeat_age.unwrap()));
        assert!(of("backup").effective_age.unwrap() <= 2, "just assigned");
        for r in &rows {
            assert_eq!(
                (r.state, r.assigned_by.as_str(), r.assigned_at.as_str()),
                ("ok", "i5", "2026-11-29T00:00:00Z")
            );
        }
        assert!(is_stale(of("primary").heartbeat_age) && !is_stale(of("primary").effective_age));
        assert!(!is_stale(of("backup").heartbeat_age) && !is_stale(None) && !is_stale(Some(-5)));
        // exactly 30 minutes is not past it, one second more is: told of fixed ages, as the age
        // of a row is a second more whenever the clock ticks between its write and its read
        assert!(!is_stale(Some(1800)) && is_stale(Some(1801)));
        // an old heartbeat alone moves nothing: the primary still gets rounds done, and the
        // backup stands by
        assert_eq!(
            decide(&rows, "gpu").unwrap(),
            Decision::Standby { generation: 0 },
            "{rows:?}"
        );
        // once its effective round is old too, the backup takes over
        db.stamp("UPDATE claudecat_fleet_patrol SET effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','-45 minutes') WHERE role = 'primary'");
        assert_eq!(
            decide(&db.store().list_patrol().unwrap(), "gpu").unwrap(),
            Decision::Patrol {
                role: Role::Backup,
                reason: Some(TAKEOVER),
                generation: 0
            }
        );
    }

    #[test]
    fn a_role_table_with_a_row_that_cannot_be_read_is_no_role_table() {
        let db = Sqlite::new();
        db.stamp("INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at) VALUES ('backup', '', '2026-11-29T00:00:00Z', '2026-11-29T00:00:00Z', 'i5', '2026-11-29T00:00:00Z'), ('primary', 'nuc', 'yesterday', '2026-11-29T00:00:00Z', 'i5', '2026-11-29T00:00:00Z')");
        let rows = db.store().list_patrol().unwrap();
        let states: Vec<(&str, &str)> = rows.iter().map(|r| (r.role.as_str(), r.state)).collect();
        assert_eq!(states, [("backup", "invalid"), ("primary", "invalid")]);
        assert!(rows.iter().all(|r| r.reason.is_some()), "{rows:?}");
        assert!(decide(&rows, "nuc").is_err() && decide(&rows, "gpu").is_err());
        // an empty table is read fine: nobody patrols
        let empty = Sqlite::new();
        assert!(matches!(
            decide(&empty.store().list_patrol().unwrap(), "gpu").unwrap(),
            Decision::Idle(_)
        ));
    }

    #[test]
    fn the_primary_patrols_and_the_backup_waits_for_the_primary_to_stall() {
        let primary = |heartbeat_age: i64, effective_age: i64| {
            PatrolRow::like("primary", "nuc", Some(heartbeat_age), Some(effective_age))
        };
        let backup = PatrolRow::like("backup", "gpu", Some(40 * 60), Some(40 * 60));
        assert_eq!(
            decide(&[primary(0, 600), backup.clone()], "nuc").unwrap(),
            Decision::Patrol {
                role: Role::Primary,
                reason: None,
                generation: 0
            }
        );
        // the primary got something done 10 minutes ago: the backup stands by, whatever its own
        // heartbeat is, and says so under the generation of its row
        for fresh in [0, 29 * 60, -60] {
            assert_eq!(
                decide(&[primary(0, fresh), backup.clone()], "gpu").unwrap(),
                Decision::Standby { generation: 0 },
                "effective age {fresh}"
            );
        }
        assert_eq!(
            decide(&[primary(0, 31 * 60), backup.clone()], "gpu").unwrap(),
            Decision::Patrol {
                role: Role::Backup,
                reason: Some(TAKEOVER),
                generation: 0
            }
        );
        // a stalled heartbeat alone does not move the backup while the primary still reaches
        // the fleet; the other way round it does
        assert_eq!(
            decide(&[primary(45 * 60, 60), backup.clone()], "gpu").unwrap(),
            Decision::Standby { generation: 0 }
        );
        assert_eq!(
            decide(&[primary(0, 45 * 60), backup.clone()], "gpu").unwrap(),
            Decision::Patrol {
                role: Role::Backup,
                reason: Some(TAKEOVER),
                generation: 0
            }
        );
        // neither role; or the backup with no primary at all
        assert!(matches!(
            decide(&[primary(0, 0), backup.clone()], "tp").unwrap(),
            Decision::Idle(_)
        ));
        assert_eq!(
            decide(std::slice::from_ref(&backup), "gpu").unwrap(),
            Decision::Patrol {
                role: Role::Backup,
                reason: Some(TAKEOVER),
                generation: 0
            }
        );
        assert!(matches!(
            decide(std::slice::from_ref(&backup), "tp").unwrap(),
            Decision::Idle(_)
        ));
        // an age that cannot be told makes the table one that cannot be read
        let mut blind = PatrolRow::like("primary", "nuc", Some(0), None);
        assert!(decide(&[blind.clone(), backup.clone()], "gpu").is_err());
        blind.state = "ok";
        blind.reason = None;
        assert!(decide(&[blind, backup], "gpu").is_err());
    }

    #[test]
    fn a_backup_behind_a_fresh_primary_stands_by_under_the_generation_of_its_row() {
        let primary =
            |effective_age: i64| PatrolRow::like("primary", "nuc", Some(0), Some(effective_age));
        // as a backup that has stood by for two hours looks: both of its clocks are old
        let mut backup = PatrolRow::like("backup", "gpu", Some(2 * 3600), Some(2 * 3600));
        backup.generation = Some(7);
        let standing = Decision::Standby { generation: 7 };
        for fresh in [STALE_AFTER_SECS, 600, 0] {
            assert_eq!(
                decide(&[primary(fresh), backup.clone()], "gpu").unwrap(),
                standing,
                "the primary's effective age {fresh}"
            );
        }
        // one second past the limit the backup takes over, under the same generation
        assert_eq!(
            decide(&[primary(STALE_AFTER_SECS + 1), backup.clone()], "gpu").unwrap(),
            Decision::Patrol {
                role: Role::Backup,
                reason: Some(TAKEOVER),
                generation: 7
            }
        );
        assert_eq!(
            decide(&[primary(45 * 60), backup.clone()], "gpu").unwrap(),
            Decision::Patrol {
                role: Role::Backup,
                reason: Some(TAKEOVER),
                generation: 7
            }
        );
        // neither role: nothing to do, and nothing to write
        assert!(matches!(
            decide(&[primary(0), backup.clone()], "tp").unwrap(),
            Decision::Idle(_)
        ));
        // the backup's generation cannot be read: a table that cannot be acted on
        backup.generation = None;
        assert!(decide(&[primary(0), backup.clone()], "gpu").is_err());
    }

    /// How the three tellings of the roles speak of the first role of `rows`: its line of the
    /// table, its state and its effective age as the JSON says them, and its line above the
    /// fleet table.
    fn told(rows: &[PatrolRow]) -> (String, Value, Value, String) {
        let table = render_show(rows)
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let shown: Value = serde_json::from_str(&render_show_json(rows)).unwrap();
        (
            table,
            shown[0]["state"].clone(),
            shown[0]["effective_age_secs"].clone(),
            header_lines(rows)[0].clone(),
        )
    }

    #[test]
    fn show_holds_the_primary_to_both_clocks() {
        // either clock of the primary past the limit is a warning
        for (heartbeat, effective) in [(0, 2 * 3600), (2 * 3600, 0), (0, 31 * 60), (31 * 60, 0)] {
            let rows = [PatrolRow::like(
                "primary",
                "nuc",
                Some(heartbeat),
                Some(effective),
            )];
            let (table, state, _, header) = told(&rows);
            assert_eq!(
                state,
                json!("warning"),
                "heartbeat {heartbeat}, effective {effective}"
            );
            assert!(
                table.contains("WARNING: over 30 min") && header.contains("WARNING"),
                "heartbeat {heartbeat}, effective {effective}: {table} | {header}"
            );
        }
        // exactly 30 minutes on both is not past it
        let rows = [PatrolRow::like(
            "primary",
            "nuc",
            Some(30 * 60),
            Some(30 * 60),
        )];
        let (table, state, _, header) = told(&rows);
        assert_eq!(
            (state, table.contains(" ok "), header.contains("WARNING")),
            (json!("ok"), true, false)
        );
    }

    #[test]
    fn show_judges_the_backup_s_effective_round_only_while_the_backup_is_the_one_to_patrol() {
        let primary = |heartbeat_age: i64, effective_age: i64| {
            PatrolRow::like("primary", "nuc", Some(heartbeat_age), Some(effective_age))
        };
        // a backup with a fresh heartbeat whose last effective round is two hours old
        let backup = PatrolRow::like("backup", "gpu", Some(2 * 60), Some(2 * 3600));
        let stalled = (
            "backup gpu 2m ago 2h ago WARNING: over 30 min i5 2026-11-29T00:00:00Z".to_owned(),
            json!("warning"),
            json!(7200),
            "patrol backup gpu: heartbeat 2m ago, effective 2h ago (WARNING: over 30 min)"
                .to_owned(),
        );
        // behind a well primary that is how a backup is meant to be: it stands by and reaches
        // nothing. The age is told, and not judged
        let rows = [backup.clone(), primary(0, 600)];
        assert_eq!(
            told(&rows),
            (
                "backup gpu 2m ago 2h ago ok i5 2026-11-29T00:00:00Z".to_owned(),
                json!("ok"),
                json!(7200),
                "patrol backup gpu: heartbeat 2m ago, effective 2h ago".to_owned(),
            )
        );
        // only the primary's effective round makes the backup the one to patrol: a primary whose
        // heartbeat alone is stalled still gets rounds done, and the backup's clock is not judged
        assert_eq!(told(&[backup.clone(), primary(45 * 60, 60)]).1, json!("ok"));
        // the primary's last effective round past the limit, its heartbeat fresh or not: the
        // backup is the one to patrol, and one that reached nothing for two hours is stalled
        for stalled_primary in [primary(0, 31 * 60), primary(2 * 3600, 2 * 3600)] {
            assert_eq!(
                told(&[backup.clone(), stalled_primary.clone()]),
                stalled,
                "primary {:?}",
                stalled_primary.effective_age
            );
        }
        // no primary at all: the backup patrols, and is held to both clocks
        assert_eq!(told(std::slice::from_ref(&backup)), stalled);
        // the backup that patrols and gets rounds done is well, with a primary behind it or none
        let working = PatrolRow::like("backup", "gpu", Some(60), Some(60));
        assert_eq!(
            (
                told(std::slice::from_ref(&working)).1,
                told(&[working, primary(0, 2 * 3600)]).1
            ),
            (json!("ok"), json!("ok"))
        );
        // its heartbeat is judged whenever, whatever its effective round says
        let rows = [
            PatrolRow::like("backup", "gpu", Some(31 * 60), Some(60)),
            primary(0, 600),
        ];
        assert_eq!(
            told(&rows).3,
            "patrol backup gpu: heartbeat 31m ago (WARNING: over 30 min), effective 1m ago"
        );
    }

    #[test]
    fn show_and_the_fleet_header_tell_both_ages_and_warn_past_30_minutes() {
        let rows = vec![
            PatrolRow::like("primary", "nuc", Some(125), Some(120)),
            PatrolRow::like("backup", "gpu", Some(31 * 60), None),
        ];
        let lines: Vec<String> = render_show(&rows)
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            lines[0],
            "ROLE HOST HEARTBEAT EFFECTIVE STATE ASSIGNED_BY ASSIGNED_AT"
        );
        assert_eq!(
            lines[1],
            "primary nuc 2m ago 2m ago ok i5 2026-11-29T00:00:00Z"
        );
        assert!(
            lines[2].starts_with("backup gpu 31m ago ? ") && lines[2].contains("WARNING"),
            "{}",
            lines[2]
        );
        let header = header_lines(&rows);
        assert_eq!(header.len(), 2, "{header:?}");
        assert!(
            header[0].contains("primary nuc")
                && header[0].contains("heartbeat 2m ago")
                && header[0].contains("effective 2m ago")
                && !header[0].contains("WARNING"),
            "{}",
            header[0]
        );
        assert!(
            header[1].contains("backup gpu")
                && header[1].contains("heartbeat 31m ago")
                && header[1].contains("WARNING"),
            "{}",
            header[1]
        );
        // no role assigned: nothing is put above the fleet table
        assert!(header_lines(&[]).is_empty());
        let shown: Value = serde_json::from_str(&render_show_json(&rows)).unwrap();
        assert_eq!(
            (shown[0]["state"].clone(), shown[1]["state"].clone()),
            (json!("ok"), json!("warning"))
        );
        assert_eq!(
            (
                shown[1]["heartbeat_age_secs"].clone(),
                shown[1]["effective_age_secs"].clone()
            ),
            (json!(1860), Value::Null)
        );
        assert_eq!(
            (
                age_text(Some(45)),
                age_text(Some(3599)),
                age_text(Some(7200)),
                age_text(None)
            ),
            (
                "45s".to_owned(),
                "59m".to_owned(),
                "2h".to_owned(),
                "?".to_owned()
            )
        );
    }

    #[test]
    fn the_ssh_program_is_given_exactly_the_vector_of_the_design_and_not_its_own_name() {
        let remote = r#"sh -c "exec \"$HOME/.cargo/bin/claudecat\" fleet ensure""#;
        assert_eq!(REMOTE_COMMAND, remote);
        // exactly what is passed to the program, its argv[1..]: OpenSSH reads the first word
        // that is no option as the destination, so the program's own name is not among them
        assert_eq!(
            ssh_argv("yang@nuc.example:2222", REMOTE_COMMAND).unwrap(),
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=4",
                "-p",
                "2222",
                "--",
                "yang@nuc.example",
                remote,
            ]
            .map(String::from)
        );
        let bare = ssh_argv("u@nuc", REMOTE_COMMAND).unwrap();
        assert_eq!(
            &bare[12..],
            &["--", "u@nuc", remote].map(String::from),
            "no -p without a port: {bare:?}"
        );
        // the destination once in the whole vector: right after `--`, where only ssh reads it
        assert_eq!(bare.iter().filter(|a| *a == "u@nuc").count(), 1);
        assert!(ssh_argv("local", "true").is_err());
        assert!(ssh_argv("-oProxyCommand=touch x@y", "true").is_err());
        assert!(ssh_argv("a@b:xyz", "true").is_err());
    }

    fn reading(host: &str, sleep: Option<u64>, hibernate: Option<u64>) -> SleepReading {
        SleepReading {
            host: host.to_owned(),
            sleep_secs: sleep,
            hibernate_secs: hibernate,
            read_at: "2026-12-10T01:02:03Z".to_owned(),
            unattended_sleep_secs: Some(0),
        }
    }

    fn said(host: &str, result: &str, consecutive: u32) -> HostResult {
        HostResult {
            host: host.to_owned(),
            result: result.to_owned(),
            reason: "ssh could not reach it (exit 255)".to_owned(),
            consecutive,
        }
    }

    #[test]
    fn an_always_on_host_is_told_when_it_will_sleep_and_the_shorter_wins() {
        let mut hosts = vec![said("red", OK, 1)];
        annotate_sleep(
            &mut hosts,
            &[reading("red", Some(1800), Some(900))],
            &["red".into()],
        );
        assert!(
            hosts[0]
                .reason
                .contains("這台閒置 15 分鐘會睡（hibernate）"),
            "{}",
            hosts[0].reason
        );
        assert_eq!((hosts[0].result.as_str(), hosts[0].consecutive), (OK, 1));
        assert_eq!(exit_code(None, &hosts), 0);
    }

    #[test]
    fn only_hibernate_set_still_warns_an_always_on_host() {
        let mut hosts = vec![said("red", OK, 1)];
        annotate_sleep(
            &mut hosts,
            &[reading("red", None, Some(1800))],
            &["red".into()],
        );
        assert!(
            hosts[0]
                .reason
                .contains("這台閒置 30 分鐘會睡（hibernate）"),
            "{}",
            hosts[0].reason
        );
    }

    #[test]
    fn a_host_off_the_list_gets_no_sleep_warning_but_may_have_fallen_asleep() {
        // reachable and off the list: nothing said about its setting
        let mut hosts = vec![said("red", OK, 1)];
        annotate_sleep(&mut hosts, &[reading("red", Some(900), Some(0))], &[]);
        assert_eq!(hosts[0].reason, "ssh could not reach it (exit 255)");
        // unreachable and off the list: 可能睡著了 with the reading's date, beside the
        // unreachable result -- result and consecutive counts unchanged
        let mut hosts = vec![said("red", UNREACHABLE, 2)];
        annotate_sleep(&mut hosts, &[reading("red", Some(900), Some(0))], &[]);
        assert!(
            hosts[0]
                .reason
                .contains("可能睡著了（上次讀數日期 2026-12-10）"),
            "{}",
            hosts[0].reason
        );
        assert!(hosts[0]
            .reason
            .starts_with("ssh could not reach it (exit 255)"));
        assert_eq!(
            (hosts[0].result.as_str(), hosts[0].consecutive),
            (UNREACHABLE, 2)
        );
        assert_eq!(
            exit_code(None, &hosts),
            0,
            "second round: still not an error"
        );
    }

    #[test]
    fn unreachable_with_never_or_no_reading_is_as_today() {
        for readings in [
            vec![reading("red", Some(0), Some(0))],
            vec![reading("red", None, None)],
            vec![],
        ] {
            let mut hosts = vec![said("red", UNREACHABLE, 1)];
            annotate_sleep(&mut hosts, &readings, &["red".into()]);
            assert_eq!(
                hosts[0].reason, "ssh could not reach it (exit 255)",
                "{readings:?}"
            );
        }
    }

    #[test]
    fn a_silent_host_with_a_sleeping_reading_gets_maybe_asleep_as_an_unreachable_one() {
        // minutes: silent beside 可能睡著了, with its date; result and counts unchanged
        let mut hosts = vec![said("red", SILENT, 4)];
        annotate_sleep(&mut hosts, &[reading("red", Some(900), Some(0))], &[]);
        assert!(
            hosts[0]
                .reason
                .contains("可能睡著了（上次讀數日期 2026-12-10）"),
            "{}",
            hosts[0].reason
        );
        assert_eq!(
            (hosts[0].result.as_str(), hosts[0].consecutive),
            (SILENT, 4)
        );
        assert_eq!(exit_code(None, &hosts), 0, "silent is never an error");
        // on the list too: both notes, as unreachable gets them
        let mut hosts = vec![said("red", SILENT, 1)];
        annotate_sleep(
            &mut hosts,
            &[reading("red", Some(900), Some(0))],
            &["red".into()],
        );
        assert!(
            hosts[0].reason.contains("這台閒置 15 分鐘會睡（sleep）"),
            "{}",
            hosts[0].reason
        );
        assert!(
            hosts[0].reason.contains("可能睡著了"),
            "{}",
            hosts[0].reason
        );
        // 0: never sleeps, nothing; none: no reading, nothing
        for readings in [vec![reading("red", Some(0), Some(0))], vec![]] {
            let mut hosts = vec![said("red", SILENT, 1)];
            annotate_sleep(&mut hosts, &readings, &["red".into()]);
            assert_eq!(
                hosts[0].reason, "ssh could not reach it (exit 255)",
                "{readings:?}"
            );
        }
    }

    struct FakeBoard {
        posts: RefCell<Vec<(String, String, String, String)>>,
        fail: Cell<bool>,
    }

    impl FakeBoard {
        fn new() -> FakeBoard {
            FakeBoard {
                posts: RefCell::new(Vec::new()),
                fail: Cell::new(false),
            }
        }

        fn bodies(&self) -> Vec<String> {
            self.posts.borrow().iter().map(|p| p.3.clone()).collect()
        }
    }

    impl crate::fleet_wake::Board for FakeBoard {
        fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String> {
            self.posts.borrow_mut().push((
                board.to_owned(),
                to.to_owned(),
                author.to_owned(),
                body.to_owned(),
            ));
            if self.fail.get() {
                Err("llm4cc exited 4".to_owned())
            } else {
                Ok(())
            }
        }

        fn read(
            &self,
            _board: &str,
            _since: Option<u64>,
        ) -> Result<Vec<crate::fleet_wake::BoardMessage>, String> {
            Err("not used".to_owned())
        }

        fn pending(&self, _board: &str, _reader: &str) -> Result<Option<u64>, String> {
            Err("not used".to_owned())
        }
    }

    /// A board whose every post takes `step` of the fake clock.
    struct SlowBoard<'a> {
        posts: RefCell<Vec<String>>,
        clock: &'a FakeClock,
        step: Duration,
    }

    impl crate::fleet_wake::Board for SlowBoard<'_> {
        fn post(&self, _board: &str, _to: &str, _author: &str, body: &str) -> Result<(), String> {
            self.posts.borrow_mut().push(body.to_owned());
            self.clock.0.set(self.clock.0.get() + self.step);
            Ok(())
        }

        fn read(
            &self,
            _board: &str,
            _since: Option<u64>,
        ) -> Result<Vec<crate::fleet_wake::BoardMessage>, String> {
            Err("not used".to_owned())
        }

        fn pending(&self, _board: &str, _reader: &str) -> Result<Option<u64>, String> {
            Err("not used".to_owned())
        }
    }

    /// An Http whose every call blocks until released (or a few seconds pass, so a
    /// cut-off step's abandoned thread ends by itself): the store call that hangs,
    /// DNS included, is what the step's thread deadline exists for.
    static BLOCK_RELEASED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    struct BlockingHttp;

    impl Http for BlockingHttp {
        fn post(
            &self,
            _url: &str,
            _token: &str,
            _body: &str,
            _timeout: Duration,
        ) -> Result<String, String> {
            let began = std::time::Instant::now();
            while !BLOCK_RELEASED.load(std::sync::atomic::Ordering::SeqCst)
                && began.elapsed() < Duration::from_secs(5)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err("the call was blocked".to_owned())
        }
    }

    struct QuietBoard;

    impl crate::fleet_wake::Board for QuietBoard {
        fn post(&self, _board: &str, _to: &str, _author: &str, _body: &str) -> Result<(), String> {
            Ok(())
        }

        fn read(
            &self,
            _board: &str,
            _since: Option<u64>,
        ) -> Result<Vec<crate::fleet_wake::BoardMessage>, String> {
            Err("not used".to_owned())
        }

        fn pending(&self, _board: &str, _reader: &str) -> Result<Option<u64>, String> {
            Err("not used".to_owned())
        }
    }

    fn told_states(db: &Sqlite) -> Vec<(String, String)> {
        db.store()
            .list_sleep_told()
            .unwrap()
            .into_iter()
            .map(|t| (t.host, t.state))
            .collect()
    }

    fn wake_told_states(db: &Sqlite) -> Vec<(String, String, String)> {
        db.store()
            .list_wake_told()
            .unwrap()
            .into_iter()
            .map(|t| (t.host, t.kind, t.value))
            .collect()
    }

    #[test]
    fn a_sleep_state_change_is_posted_once_and_minutes_alone_post_nothing() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let on = ["nuc".to_owned()];
        let sync = |readings: &[SleepReading], me: &str| {
            sync_sleep_told(&db.store(), &board, me, &watcher, &on, readings).unwrap();
        };
        // first reading ever, will sleep: one post, told state `sleep`
        sync(&[reading("nuc", Some(900), Some(0))], "gpu");
        assert_eq!(board.posts.borrow().len(), 1);
        let first = board.posts.borrow()[0].clone();
        let (posted_board, to, author, body) = (&first.0, &first.1, &first.2, &first.3);
        assert_eq!(
            (posted_board.as_str(), to.as_str(), author.as_str()),
            ("fleet", "watch", "claudecat@gpu")
        );
        assert!(
            body.contains("nuc") && body.contains("閒置 15 分鐘會睡（sleep）"),
            "{body}"
        );
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())]
        );
        // same state twice more, and changed minutes that still sleep: nothing, no rewrite bite
        sync(&[reading("nuc", Some(900), Some(0))], "gpu");
        sync(&[reading("nuc", Some(1800), Some(600))], "gpu");
        assert_eq!(board.posts.borrow().len(), 1, "same state, minutes changed");
        // a takeover by the other patrol host reads the same told state from Turso: no repeat
        sync(&[reading("nuc", Some(1800), Some(600))], "tp");
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "the takeover does not repeat it"
        );
        // back to never: one post saying so
        sync(&[reading("nuc", Some(0), Some(0))], "gpu");
        assert_eq!(board.posts.borrow().len(), 2);
        assert!(
            board.bodies()[1].contains("現在不會睡"),
            "{}",
            board.bodies()[1]
        );
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "never".to_owned())]
        );
        // known state lost: one 讀不到 post, never said as not sleeping
        sync(&[reading("nuc", Some(0), None)], "gpu");
        assert_eq!(board.posts.borrow().len(), 3);
        let body = &board.bodies()[2];
        assert!(
            body.contains("讀不到") && !body.contains("不會睡"),
            "{body}"
        );
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "unknown".to_owned())]
        );
        // still unknown: nothing; unknown again known as sleeping: posted as will-sleep
        sync(&[reading("nuc", None, None)], "gpu");
        assert_eq!(board.posts.borrow().len(), 3);
        sync(&[reading("nuc", Some(600), Some(0))], "gpu");
        assert_eq!(board.posts.borrow().len(), 4);
        assert!(
            board.bodies()[3].contains("閒置 10 分鐘會睡（sleep）"),
            "{}",
            board.bodies()[3]
        );
    }

    /// The told state and the notice for a reading are exactly what sleep and hibernate
    /// alone say on main, for every combination of the two and whatever the unattended
    /// value: fresh-host outcomes are identical across unattended `None`/`0`/`120`, and a
    /// change of the unattended value alone tells nothing.
    #[test]
    #[allow(clippy::type_complexity)]
    fn the_unattended_value_changes_no_told_state_or_notice() {
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let on = ["nuc".to_owned()];
        let at = |sleep: Option<u64>, hibernate: Option<u64>, unattended: Option<u64>| {
            let mut r = reading("nuc", sleep, hibernate);
            r.unattended_sleep_secs = unattended;
            r
        };
        for (sleep, hibernate) in [
            (Some(900), Some(0)),
            (Some(0), Some(900)),
            (Some(1800), Some(600)),
            (Some(0), Some(0)),
            (Some(0), None),
            (None, Some(0)),
            (None, None),
        ] {
            let mut want: Option<(Vec<String>, Vec<(String, String)>)> = None;
            for unattended in [None, Some(0), Some(120)] {
                let db = Sqlite::new();
                let board = FakeBoard::new();
                sync_sleep_told(
                    &db.store(),
                    &board,
                    "gpu",
                    &watcher,
                    &on,
                    &[at(sleep, hibernate, unattended)],
                )
                .unwrap();
                let got = (board.bodies(), told_states(&db));
                match &want {
                    None => want = Some(got),
                    Some(want) => assert_eq!(
                        &got, want,
                        "sleep={sleep:?} hibernate={hibernate:?} unattended={unattended:?}"
                    ),
                }
            }
        }
        // a change of the unattended value alone is no change of state: `never` stays
        // `never` (recorded, not posted), and sleep stays sleep with its own words
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let sync = |r: SleepReading| {
            sync_sleep_told(&db.store(), &board, "gpu", &watcher, &on, &[r]).unwrap();
        };
        sync(at(Some(0), Some(0), Some(0)));
        assert!(board.posts.borrow().is_empty(), "first never posts nothing");
        sync(at(Some(0), Some(0), Some(120)));
        sync(at(Some(0), Some(0), None));
        assert!(
            board.posts.borrow().is_empty(),
            "an unattended change alone posts nothing: {:?}",
            board.bodies()
        );
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "never".to_owned())]
        );
        sync(at(Some(900), Some(0), Some(120)));
        assert_eq!(board.posts.borrow().len(), 1);
        assert!(
            board.bodies()[0].contains("閒置 15 分鐘會睡（sleep）"),
            "{}",
            board.bodies()[0]
        );
    }

    #[test]
    fn a_first_never_is_only_recorded_and_a_first_unknown_is_not_even_that() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let on = ["nuc".to_owned(), "red".to_owned()];
        // first reading never: no post; first unknown (no reading at all): no post
        sync_sleep_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &on,
            &[reading("nuc", Some(0), Some(0))],
        )
        .unwrap();
        assert!(board.posts.borrow().is_empty());
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "never".to_owned())]
        );
        // losing the known never afterwards is a known state lost: posted once as 讀不到
        sync_sleep_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &on,
            &[reading("nuc", Some(0), None), reading("red", None, None)],
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "{}",
            board.bodies().join("\n")
        );
        assert!(board.bodies()[0].contains("nuc") && board.bodies()[0].contains("讀不到"));
        // and regaining a known never from unknown posts it as never, once
        sync_sleep_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &on,
            &[reading("nuc", Some(0), Some(0)), reading("red", None, None)],
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            2,
            "{}",
            board.bodies().join("\n")
        );
        assert!(board.bodies()[1].contains("nuc") && board.bodies()[1].contains("現在不會睡"));
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "never".to_owned())]
        );
        // a list set before the machines were ever read: their first `never` is no change
        sync_sleep_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &on,
            &[
                reading("nuc", Some(0), Some(0)),
                reading("red", Some(0), Some(0)),
            ],
        )
        .unwrap();
        assert_eq!(board.posts.borrow().len(), 2, "{:?}", board.bodies());
    }

    #[test]
    fn a_failed_post_writes_nothing_and_is_tried_again_next_round() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        board.fail.set(true);
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let on = ["nuc".to_owned()];
        let readings = [reading("nuc", Some(900), Some(0))];
        sync_sleep_told(&db.store(), &board, "gpu", &watcher, &on, &readings).unwrap();
        assert_eq!(board.posts.borrow().len(), 1, "the post was attempted");
        assert!(
            told_states(&db).is_empty(),
            "nothing written after a failed post"
        );
        // next round, the board works: posted again, and only now recorded
        board.fail.set(false);
        sync_sleep_told(&db.store(), &board, "gpu", &watcher, &on, &readings).unwrap();
        assert_eq!(board.posts.borrow().len(), 2);
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())]
        );
        // and from then on, silence
        sync_sleep_told(&db.store(), &board, "gpu", &watcher, &on, &readings).unwrap();
        assert_eq!(board.posts.borrow().len(), 2);
    }

    #[test]
    fn a_host_off_the_list_is_forgotten_and_posted_again_when_put_back() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let readings = [reading("nuc", Some(900), Some(0))];
        sync_sleep_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &["nuc".to_owned()],
            &readings,
        )
        .unwrap();
        assert_eq!(board.posts.borrow().len(), 1);
        // off the list: forgotten, and no post about leaving
        sync_sleep_told(&db.store(), &board, "gpu", &watcher, &[], &readings).unwrap();
        assert_eq!(board.posts.borrow().len(), 1);
        assert!(told_states(&db).is_empty(), "off the list is forgotten");
        // on the list again with the same sleeping reading: a first reading again, posted
        sync_sleep_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &["nuc".to_owned()],
            &readings,
        )
        .unwrap();
        assert_eq!(board.posts.borrow().len(), 2);
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())]
        );
    }

    fn wake_record(host: &str, recorded_at: &str, seen: bool) -> WakeRecord {
        WakeRecord {
            host: host.to_owned(),
            woke_at: Some(recorded_at.to_owned()),
            slept_at: None,
            source: Some(
                if seen {
                    "claudecat 的排程"
                } else {
                    "裝置（Example NIC）"
                }
                .to_owned(),
            ),
            from_state: Some("睡眠".to_owned()),
            next_at: None,
            recorded_at: recorded_at.to_owned(),
            interactive_logged_on: Some(true),
            own_task_wake_seen: seen,
        }
    }

    #[test]
    fn the_first_wake_by_our_own_task_is_told_once_and_then_forgotten_with_the_setting() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        let settings = vec![(
            "nuc".to_owned(),
            setting,
            Some("2026-12-10T00:00:00Z".to_owned()),
        )];
        // recorded 09:31 Taipei, just after the 09:30 start: seen, and no missed start
        let records = vec![wake_record("nuc", "2026-12-11T01:31:00Z", true)];
        let now = crate::fleet_view::parse_rfc3339_utc("2026-12-11T02:00:00Z").unwrap();
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &records,
            now,
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "{}",
            board.bodies().join("\n")
        );
        assert!(
            board.bodies()[0].contains("[wake-timer] nuc")
                && board.bodies()[0].contains("第一次由 claudecat 的排程喚醒"),
            "{}",
            board.bodies()[0]
        );
        assert_eq!(
            wake_told_states(&db),
            vec![("nuc".to_owned(), "first".to_owned(), "woke".to_owned())],
            "told in its own table, not a synthetic sleep-told row"
        );
        assert!(
            told_states(&db).is_empty(),
            "no synthetic row in the sleep table"
        );
        // again, and a takeover by the other patrol host: nothing more
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &records,
            now,
        )
        .unwrap();
        sync_wake_told(
            &db.store(),
            &board,
            "tp",
            &watcher,
            &settings,
            &records,
            now,
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "told once, takeover included"
        );
        // the sleep sync (any always-on list) leaves the wake told row standing:
        // it is another table's row, and the sleep sync forgets only its own
        sync_sleep_told(&db.store(), &board, "gpu", &watcher, &[], &[]).unwrap();
        assert_eq!(
            wake_told_states(&db),
            vec![("nuc".to_owned(), "first".to_owned(), "woke".to_owned())]
        );
        // with no setting any more, forgotten
        sync_wake_told(&db.store(), &board, "gpu", &watcher, &[], &records, now).unwrap();
        assert!(
            wake_told_states(&db).is_empty(),
            "forgotten with the setting"
        );
    }

    /// Mixed builds: the new patrol tells a scheduled wake once, in its own table;
    /// then the OLD build's statements run over the sleep-told table exactly as on
    /// main (its sync deletes every row whose host is not on the always-on list --
    /// here nobody is); the new patrol then tells nothing again. The old build read
    /// synthetic wake keys out of that table and forgot them with its sleep rows,
    /// so two builds taking turns told them again and again.
    #[test]
    fn a_wake_told_row_survives_the_old_builds_sleep_sync_and_tells_nothing_again() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        let settings = vec![(
            "nuc".to_owned(),
            setting,
            Some("2026-12-10T00:00:00Z".to_owned()),
        )];
        let records = vec![wake_record("nuc", "2026-12-11T01:31:00Z", true)];
        let now = crate::fleet_view::parse_rfc3339_utc("2026-12-11T02:00:00Z").unwrap();
        let tell = |db: &Sqlite, board: &FakeBoard| {
            sync_wake_told(
                &db.store(),
                board,
                "gpu",
                &watcher,
                &settings,
                &records,
                now,
            )
            .unwrap();
        };
        tell(&db, &board);
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "the new patrol tells it once"
        );
        assert_eq!(
            wake_told_states(&db),
            vec![("nuc".to_owned(), "first".to_owned(), "woke".to_owned())]
        );
        // the old build, as on main: its told table with one sleep row, and its
        // forgetting pass over it (always-on list empty here, so every row goes)
        db.stamp(crate::fleet_store::CREATE_SLEEP_TOLD_SQL);
        db.stamp("INSERT INTO claudecat_fleet_sleep_told VALUES ('nuc', 'sleep', '2026-12-10T00:00:00Z')");
        let always_on: Vec<String> = Vec::new();
        let old_rows = db.store().list_sleep_told().unwrap();
        {
            let conn = db.conn.lock().unwrap();
            for row in &old_rows {
                if !always_on.contains(&row.host) {
                    conn.execute(
                        crate::fleet_store::DELETE_SLEEP_TOLD_SQL,
                        rusqlite::params![row.host],
                    )
                    .unwrap();
                }
            }
        }
        assert!(
            told_states(&db).is_empty(),
            "the old build forgot its sleep row, as it always did"
        );
        assert_eq!(
            wake_told_states(&db),
            vec![("nuc".to_owned(), "first".to_owned(), "woke".to_owned())],
            "and could not touch the wake told row: it never names that table"
        );
        // the new patrol again (a takeover by the other host): nothing more told
        tell(&db, &board);
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "told once across the mixed builds"
        );
    }

    /// Every error in the new notice paths goes through `printable`: a statement
    /// error carrying control characters (and an invisible format character) is
    /// written escaped, never raw, on all four lines.
    #[test]
    fn scheduled_wake_error_lines_escape_control_characters() {
        let evil = "boom\u{7}\u{1b}[31m\u{200b}end";
        for line in [
            wake_told_forgotten_line("nuc", evil),
            wake_told_recorded_line("nuc", evil),
            wake_first_post_line("nuc", evil),
            wake_missed_post_line("nuc", evil),
        ] {
            assert!(!line.contains('\u{7}'), "raw bell in {line:?}");
            assert!(!line.contains('\u{1b}'), "raw escape in {line:?}");
            assert!(!line.contains('\u{200b}'), "raw format char in {line:?}");
            assert!(line.contains("\\u{7}"), "escaped bell in {line:?}");
            assert!(line.contains("\\u{1b}"), "escaped escape in {line:?}");
            assert!(
                line.contains("\\u{200b}"),
                "escaped format char in {line:?}"
            );
        }
        // and the host beside the error is escaped the same way
        assert!(wake_first_post_line("a\u{7}b", "x").contains("a\\u{7}b"));
    }

    /// The whole end step ends by its outer deadline even where a store call blocks:
    /// run on its thread through `run_phase`, it returns by the outer deadline plus a
    /// small margin as cut off (the round then goes on: its exit code was decided
    /// before the step, and the lock release does not wait for the abandoned thread).
    /// A real round's outer deadline is derived from its bound
    /// (`sleep_post_outer_timeout`, asserted below); here it is scaled down with the
    /// bound, as the blocked call is what meets it either way.
    #[test]
    fn the_last_step_ends_by_its_outer_deadline_even_where_a_store_call_blocks() {
        static BLOCKING: BlockingHttp = BlockingHttp;
        let store = Store {
            config: Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: &BLOCKING,
            timeout: Duration::from_secs(2),
        };
        let bound = Duration::from_millis(50);
        let outer = bound + Duration::from_millis(50);
        let began = std::time::Instant::now();
        let finished =
            post_sleep_changes_bounded(vec![], store, QuietBoard, "gpu".to_owned(), bound, outer);
        let elapsed = began.elapsed();
        BLOCK_RELEASED.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !finished,
            "the step was cut off at its outer deadline, as out-of-time"
        );
        assert!(
            elapsed < outer + Duration::from_millis(350),
            "returned by the outer deadline plus a small margin, not by the blocked call: {elapsed:?}"
        );
    }

    /// The end step's two deadlines keep their order: the outer one leaves a whole
    /// post timeout (its kill and reap included) past the inner bound, plus the small
    /// margin, and together with the push step stays inside the round's margin. A
    /// post that takes its whole timeout, started inside the bound, ends inside the
    /// step and is recorded -- the outer deadline is past its end, never across it.
    #[test]
    fn a_post_taking_its_whole_timeout_ends_inside_the_step_and_is_recorded() {
        let outer = sleep_post_outer_timeout(SLEEP_POST_BUDGET);
        assert_eq!(
            outer,
            SLEEP_POST_BUDGET + crate::fleet_wake::POST_TIMEOUT + SLEEP_POST_KILL_MARGIN
        );
        assert!(
            outer > SLEEP_POST_BUDGET + crate::fleet_wake::POST_TIMEOUT,
            "a post started just before the bound ends before the outer deadline: {outer:?}"
        );
        assert!(
            SLEEP_POST_KILL_MARGIN > Duration::ZERO
                && SLEEP_POST_KILL_MARGIN < crate::fleet_wake::POST_TIMEOUT,
            "the margin past the post timeout is small: {SLEEP_POST_KILL_MARGIN:?}"
        );
        assert!(
            PUSH_TIMEOUT + outer < ROUND_MARGIN,
            "push step and outer deadline together ({:?} + {outer:?}) inside the margin ({ROUND_MARGIN:?})",
            PUSH_TIMEOUT
        );
        // one host, one post taking the whole post timeout of the fake clock,
        // started at 0 with a 10 s bound: the clock ends past the bound, the post
        // went, and its told row is written (recorded whatever the time, or the
        // state would be told again)
        let db = Sqlite::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let clock = FakeClock::default();
        let board = SlowBoard {
            posts: RefCell::new(Vec::new()),
            clock: &clock,
            step: crate::fleet_wake::POST_TIMEOUT,
        };
        let outcome = sync_sleep_told_bounded(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &["nuc".to_owned()],
            &[reading("nuc", Some(900), Some(0))],
            &clock,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(outcome, SleepSync::Done);
        assert_eq!(board.posts.borrow().len(), 1, "the slow post went inside");
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())],
            "and was recorded although its post used the bound up"
        );
        assert_eq!(
            sleep_post_outer_timeout(Duration::from_secs(10)),
            Duration::from_secs(10) + crate::fleet_wake::POST_TIMEOUT + SLEEP_POST_KILL_MARGIN,
            "the outer deadline for the bound above is past this post's end"
        );
    }

    #[test]
    fn a_missed_scheduled_start_is_told_once_a_silence_and_rearmed_by_a_report() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        let settings = vec![(
            "nuc".to_owned(),
            setting,
            Some("2026-12-10T00:00:00Z".to_owned()),
        )];
        let at = |text: &str| crate::fleet_view::parse_rfc3339_utc(text).unwrap();
        // last report 09:01 Taipei Friday; at 10:00 the 09:30 start is a whole
        // interval (30 min) past due with no report after it
        let records = vec![wake_record("nuc", "2026-12-11T01:01:00Z", false)];
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &records,
            at("2026-12-11T02:00:00Z"),
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "{}",
            board.bodies().join("\n")
        );
        assert!(
            board.bodies()[0].contains("[wake-timer] nuc")
                && board.bodies()[0].contains("12/11 09:30")
                && board.bodies()[0].contains("沒有回報"),
            "{}",
            board.bodies()[0]
        );
        // the same start again, and the next start of the same silence: nothing
        for now in ["2026-12-11T02:00:00Z", "2026-12-11T02:30:00Z"] {
            sync_wake_told(
                &db.store(),
                &board,
                "gpu",
                &watcher,
                &settings,
                &records,
                at(now),
            )
            .unwrap();
        }
        assert_eq!(board.posts.borrow().len(), 1, "once per silence");
        // a report lands (10:31): the 10:30 start is covered; at noon the 11:30
        // start has no report a whole interval after it, told again
        let records = vec![wake_record("nuc", "2026-12-11T02:31:00Z", false)];
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &records,
            at("2026-12-11T03:00:00Z"),
        )
        .unwrap();
        assert_eq!(board.posts.borrow().len(), 1);
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &records,
            at("2026-12-11T04:00:00Z"),
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            2,
            "{}",
            board.bodies().join("\n")
        );
        assert!(
            board.bodies()[1].contains("12/11 11:30"),
            "{}",
            board.bodies()[1]
        );
        // a Monday-only setting owes nothing on Tuesday for a Monday start it
        // reported (18:01 recorded against the 18:00 start)
        let monday =
            crate::fleet_wake_timer::WakeTimerSetting::parse_args("mon", "09:00", "18:00", "30")
                .unwrap();
        let settings = vec![(
            "nuc".to_owned(),
            monday,
            Some("2026-12-10T00:00:00Z".to_owned()),
        )];
        let records = vec![wake_record("nuc", "2026-12-14T10:01:00Z", false)];
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &records,
            at("2026-12-15T02:00:00Z"),
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            2,
            "reported starts tell nothing"
        );
    }

    /// Re-arming uses the report grace: a report stamped 30 s before the told start
    /// arrives after the notice (it counts as that start's report, so nothing more
    /// is told for it), and the next missed start of the following silence is told
    /// again -- the told start less `MISSED_REPORT_GRACE_SECS` is what the last
    /// report is held against, not the told start itself.
    #[test]
    fn a_late_report_inside_the_grace_rearms_the_missed_start_notice() {
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        let settings = vec![(
            "nuc".to_owned(),
            setting,
            Some("2026-12-10T00:00:00Z".to_owned()),
        )];
        let at = |text: &str| crate::fleet_view::parse_rfc3339_utc(text).unwrap();
        let tell = |records: &[WakeRecord], now: &str| {
            sync_wake_told(
                &db.store(),
                &board,
                "gpu",
                &watcher,
                &settings,
                records,
                at(now),
            )
            .unwrap();
        };
        // told for the 09:30 Taipei start (01:30Z), nothing reported since 09:01
        tell(
            &[wake_record("nuc", "2026-12-11T01:01:00Z", false)],
            "2026-12-11T02:00:00Z",
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "{}",
            board.bodies().join("\n")
        );
        assert!(
            board.bodies()[0].contains("12/11 09:30"),
            "{}",
            board.bodies()[0]
        );
        // the report for that start arrives late, stamped 30 s before the start
        // (01:29:30Z): inside the 60 s grace, so that start counts as reported and
        // nothing is told at 02:15Z either
        tell(
            &[wake_record("nuc", "2026-12-11T01:29:30Z", false)],
            "2026-12-11T02:15:00Z",
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "the late report covers its start"
        );
        // the next silence: at 11:00 Taipei the 10:30 start is a whole interval past
        // due with no report after the late one -- told again, because that late
        // report stands at or after the told start less the grace
        tell(
            &[wake_record("nuc", "2026-12-11T01:29:30Z", false)],
            "2026-12-11T03:00:00Z",
        );
        assert_eq!(
            board.posts.borrow().len(),
            2,
            "the next missed start is told again: {}",
            board.bodies().join("\n")
        );
        assert!(
            board.bodies()[1].contains("12/11 10:30"),
            "{}",
            board.bodies()[1]
        );
    }

    /// A missed start is told only for a start scheduled under the setting as stored:
    /// a setting stored mid-window owes nothing for the starts before it, a stored
    /// moment that cannot be read tells nothing, and a report stamped a little before
    /// the start (the host's clock behind) counts as that start's report.
    #[test]
    fn a_missed_start_owes_nothing_before_the_setting_was_stored_or_without_its_moment() {
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let at = |text: &str| crate::fleet_view::parse_rfc3339_utc(text).unwrap();
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        // stored Monday 14:00 Taipei mid-window, no report at all: at 14:31 the 13:30
        // (and 14:00) starts predate the storing -- nothing; at 15:00 the 14:30 start
        // is owed and told
        let db = Sqlite::new();
        let board = FakeBoard::new();
        let settings = vec![(
            "nuc".to_owned(),
            setting.clone(),
            Some("2026-12-14T06:00:00Z".to_owned()),
        )];
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &[],
            at("2026-12-14T06:31:00Z"),
        )
        .unwrap();
        assert!(
            board.posts.borrow().is_empty(),
            "no start scheduled under the stored setting was due yet: {:?}",
            board.bodies()
        );
        sync_wake_told(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &settings,
            &[],
            at("2026-12-14T07:00:00Z"),
        )
        .unwrap();
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "{}",
            board.bodies().join("\n")
        );
        assert!(
            board.bodies()[0].contains("12/14 14:30"),
            "{}",
            board.bodies()[0]
        );
        // stored moment unreadable -- not carried, or carried as no date: nothing told
        // even long after a start this setting names
        for stored in [None, Some("not a date".to_owned())] {
            let db = Sqlite::new();
            let board = FakeBoard::new();
            let settings = vec![("nuc".to_owned(), setting.clone(), stored)];
            sync_wake_told(
                &db.store(),
                &board,
                "gpu",
                &watcher,
                &settings,
                &[],
                at("2026-12-14T10:00:00Z"),
            )
            .unwrap();
            assert!(
                board.posts.borrow().is_empty(),
                "unreadable stored moment tells nothing: {:?}",
                board.bodies()
            );
        }
        // the grace: Friday's 09:30 start (01:30Z), due at 10:00 Taipei (02:00Z). A
        // report 30 s before the start counts as its report; one 90 s before does not
        let stored = Some("2026-12-10T00:00:00Z".to_owned());
        for (recorded, want_posts) in [("2026-12-11T01:29:30Z", 0), ("2026-12-11T01:28:30Z", 1)] {
            let db = Sqlite::new();
            let board = FakeBoard::new();
            let settings = vec![("nuc".to_owned(), setting.clone(), stored.clone())];
            let records = vec![wake_record("nuc", recorded, false)];
            sync_wake_told(
                &db.store(),
                &board,
                "gpu",
                &watcher,
                &settings,
                &records,
                at("2026-12-11T02:00:00Z"),
            )
            .unwrap();
            assert_eq!(
                board.posts.borrow().len(),
                want_posts,
                "report at {recorded}: {}",
                board.bodies().join("\n")
            );
            if want_posts == 1 {
                assert!(
                    board.bodies()[0].contains("12/11 09:30"),
                    "{}",
                    board.bodies()[0]
                );
            }
        }
    }

    /// The database `post_sleep_changes` runs against: the settings, sleep and told tables
    /// made, the always-on list and (with a watcher) the patrol watcher set as given, one
    /// reading of `nuc`, and the told rows given.
    fn sleep_step_db(
        always_on: Option<&str>,
        watcher: bool,
        reading: Option<(i64, i64)>,
        told: &[(&str, &str)],
    ) -> Sqlite {
        let db = Sqlite::new();
        let quoted = |v: &str| v.replace('\'', "''");
        db.stamp(crate::fleet_settings::CREATE_SETTINGS_SQL);
        db.stamp(crate::fleet_store::CREATE_SLEEP_SQL);
        db.stamp(crate::fleet_store::CREATE_SLEEP_TOLD_SQL);
        if let Some(v) = always_on {
            db.stamp(&format!(
                "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '{}', '2026-12-10T00:00:00Z')",
                quoted(v)
            ));
        }
        if watcher {
            db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')");
        }
        if let Some((sleep, hibernate)) = reading {
            db.stamp(&format!(
                "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', {sleep}, {hibernate}, '2026-12-10T01:02:03Z', 0)"
            ));
        }
        for (host, state) in told {
            db.stamp(&format!(
                "INSERT INTO claudecat_fleet_sleep_told VALUES ('{host}', '{}', '2026-12-10T00:00:00Z')",
                quoted(state)
            ));
        }
        db
    }

    #[test]
    fn ssh_health_patrol_only_warns_after_a_recent_round() {
        let db = sleep_step_db(None, true, None, &[]);
        db.stamp(crate::fleet_store::CREATE_WAKE_SQL);
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        let now = crate::gate::unix_now();
        let stamp = crate::fleet::rfc3339_utc(now);
        db.stamp(&format!(
            "INSERT INTO claudecat_fleet_settings VALUES ('wake_timer:jade', '{}', '{stamp}')",
            setting.to_json_string()
        ));
        db.stamp(&format!("INSERT INTO claudecat_fleet_wake VALUES ('jade', NULL, NULL, NULL, NULL, NULL, '{stamp}', 1, 0)"));
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        let probe = |at, up| {
            post_sleep_changes(
                &[SshObservation {
                    host: "jade".into(),
                    at,
                    up,
                }],
                &db.store(),
                &board,
                "nuc",
                &clock,
                Duration::from_secs(60),
            )
        };
        probe(now - 1, false);
        probe(now + 1800, false);
        assert!(board.bodies().is_empty());
        probe(now + 60, false);
        probe(now + 120, false);
        probe(now + 1800, true);
        assert_eq!(board.bodies().len(), 2);
        let posts = board.posts.borrow();
        assert_eq!(posts[0].0, "fleet");
        assert_eq!(posts[0].1, "watch");
        assert!(posts[0].3.contains("jade"));
        assert!(posts[1].3.contains("恢復"));
    }

    #[test]
    fn ssh_health_notifies_once_per_failure_and_recovery_and_retries_posts() {
        use crate::fleet_ssh_health::{Check, Reporter};
        let db = sleep_step_db(None, true, None, &[]);
        let board = FakeBoard::new();
        let store = db.store();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let reporter = Reporter {
            store: &store,
            board: &board,
            watcher: &watcher,
            me: "nuc",
        };
        let local = |up| reporter.observe("jade", Check::Listener(2222), up, 1800000000, || false);
        local(true).unwrap();
        assert!(board.bodies().is_empty());
        board.fail.set(true);
        assert!(local(false).is_err());
        board.fail.set(false);
        local(false).unwrap();
        local(false).unwrap();
        assert_eq!(board.bodies().len(), 2);
        assert!(board.bodies()[1].contains("2222"));
        assert!(board.bodies()[1].contains("sudo service ssh start"));
        let remote = |up| reporter.observe("jade", Check::Patrol, up, 1800000000, || false);
        remote(false).unwrap();
        remote(false).unwrap();
        local(true).unwrap();
        local(true).unwrap();
        remote(true).unwrap();
        remote(true).unwrap();
        assert_eq!(board.bodies().len(), 5);
        assert!(board.bodies()[3].contains("恢復監聽"));
        assert!(board.bodies()[4].contains("SSH 連線已恢復"));
    }

    #[test]
    fn the_last_step_tells_nothing_and_forgets_nothing_when_the_list_or_readings_cannot_be_read() {
        // the list does not parse: the told row there stays, and the change to `never`
        // that would have been posted is not
        let db = sleep_step_db(Some("not json"), true, Some((0, 0)), &[("nuc", "sleep")]);
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert!(board.posts.borrow().is_empty(), "nothing posted");
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())],
            "nothing recorded or forgotten"
        );
        // the readings cannot be read (the sleep table is another writer's shape): no post
        let db = Sqlite::new();
        db.stamp(crate::fleet_settings::CREATE_SETTINGS_SQL);
        db.stamp("CREATE TABLE claudecat_fleet_sleep (host TEXT)");
        db.stamp(crate::fleet_store::CREATE_SLEEP_TOLD_SQL);
        db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')");
        db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')");
        db.stamp("INSERT INTO claudecat_fleet_sleep_told VALUES ('nuc', 'sleep', '2026-12-10T00:00:00Z')");
        let board = FakeBoard::new();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert!(board.posts.borrow().is_empty(), "no post without readings");
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())]
        );
    }

    #[test]
    fn a_wake_table_that_cannot_be_read_takes_no_sleep_message_from_the_last_step() {
        // the wake table is another writer's shape, so its SELECT in the one request
        // fails -- but the wake tellings are simply not made that round: `nuc`
        // changed from sleeping to never, so that change is still posted and its
        // told row still forgotten, exactly as with a readable wake table
        let db = sleep_step_db(Some("[\"nuc\"]"), true, Some((0, 0)), &[("nuc", "sleep")]);
        db.stamp("CREATE TABLE claudecat_fleet_wake (host TEXT)");
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "the sleep change was still told"
        );
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "never".to_owned())],
            "and recorded as told: {:?}",
            told_states(&db)
        );
        // the other direction stands as it did (see the test above): the sleep table
        // unreadable, nothing is posted -- here with the wake table readable and made
        let db = Sqlite::new();
        db.stamp(crate::fleet_settings::CREATE_SETTINGS_SQL);
        db.stamp("CREATE TABLE claudecat_fleet_sleep (host TEXT)");
        db.stamp(crate::fleet_store::CREATE_SLEEP_TOLD_SQL);
        db.stamp(crate::fleet_store::CREATE_WAKE_SQL);
        db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')");
        db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')");
        db.stamp("INSERT INTO claudecat_fleet_sleep_told VALUES ('nuc', 'sleep', '2026-12-10T00:00:00Z')");
        let board = FakeBoard::new();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert!(board.posts.borrow().is_empty(), "no post without readings");
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())]
        );
    }

    /// The two kinds of notices in the last step do not depend on each other: a sleep
    /// table that cannot be read, a sleep-told sync that fails, or no always-on list
    /// at all does not keep a scheduled-wake notice back; and a wake table that
    /// cannot be read does not keep the sleep notice back.
    #[test]
    fn a_sleep_failure_keeps_no_wake_notice_back_and_a_wake_failure_no_sleep_notice() {
        // a first scheduled wake is owed in every case below: the wake table made,
        // the setting stored, and a record whose own task woke the host just now
        let wake_owed = |db: &Sqlite| {
            db.stamp(crate::fleet_store::CREATE_WAKE_SQL);
            let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
                "mon-fri", "09:00", "18:00", "30",
            )
            .unwrap();
            db.stamp(&format!(
                "INSERT INTO claudecat_fleet_settings VALUES ('wake_timer:nuc', '{}', '2026-12-10T00:00:00Z')",
                setting.to_json_string()
            ));
            let now = crate::fleet::rfc3339_utc(crate::gate::unix_now());
            db.stamp(&format!(
                "INSERT INTO claudecat_fleet_wake VALUES ('nuc', '{now}', NULL, 'claudecat 的排程', '睡眠', NULL, '{now}', 1, 1)"
            ));
        };
        let clock = FakeClock::default();
        let first_woke = vec![("nuc".to_owned(), "first".to_owned(), "woke".to_owned())];
        // the sleep query refused (a sleep table of another writer's shape): the
        // wake notice still goes out and is recorded; the sleep told row stands
        let db = Sqlite::new();
        db.stamp(crate::fleet_settings::CREATE_SETTINGS_SQL);
        db.stamp("CREATE TABLE claudecat_fleet_sleep (host TEXT)");
        db.stamp(crate::fleet_store::CREATE_SLEEP_TOLD_SQL);
        db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')");
        db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')");
        db.stamp("INSERT INTO claudecat_fleet_sleep_told VALUES ('nuc', 'sleep', '2026-12-10T00:00:00Z')");
        wake_owed(&db);
        let board = FakeBoard::new();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "the wake notice went out: {:?}",
            board.bodies()
        );
        assert!(
            board.bodies()[0].contains("[wake-timer] nuc"),
            "{}",
            board.bodies()[0]
        );
        assert_eq!(wake_told_states(&db), first_woke);
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())],
            "the sleep half recorded and forgot nothing"
        );
        // the sleep-told sync fails (its table is another writer's shape) though the
        // sleep readings read fine and a sleep change is owed: the wake notice goes
        let db = sleep_step_db(Some("[\"nuc\"]"), true, Some((0, 0)), &[("nuc", "sleep")]);
        db.stamp("DROP TABLE claudecat_fleet_sleep_told");
        db.stamp("CREATE TABLE claudecat_fleet_sleep_told (host TEXT)");
        wake_owed(&db);
        let board = FakeBoard::new();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "only the wake notice: {:?}",
            board.bodies()
        );
        assert!(
            board.bodies()[0].contains("[wake-timer] nuc"),
            "{}",
            board.bodies()[0]
        );
        assert_eq!(wake_told_states(&db), first_woke);
        // no always-on list at all: the wake notice still goes out
        let db = sleep_step_db(None, true, Some((900, 0)), &[("nuc", "sleep")]);
        wake_owed(&db);
        let board = FakeBoard::new();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "the wake notice went out with no list: {:?}",
            board.bodies()
        );
        assert!(board.bodies()[0].contains("[wake-timer] nuc"));
        assert_eq!(wake_told_states(&db), first_woke);
        // the other way round: the wake-told table cannot be read though the wake
        // settings and records read fine -- the sleep notice still goes out
        let db = sleep_step_db(Some("[\"nuc\"]"), true, Some((0, 0)), &[("nuc", "sleep")]);
        wake_owed(&db);
        db.stamp("CREATE TABLE claudecat_fleet_wake_told (host TEXT)");
        let board = FakeBoard::new();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "only the sleep notice: {:?}",
            board.bodies()
        );
        assert!(
            board.bodies()[0].contains("[sleep] nuc"),
            "{}",
            board.bodies()[0]
        );
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "never".to_owned())],
            "the sleep change was told and recorded"
        );
    }

    /// On tables that already have the columns the last step makes exactly the calls
    /// it made before them -- the one request, the watcher, and each half's told
    /// read and record -- and no column look or ALTER at all.
    #[test]
    fn the_last_step_makes_no_extra_call_on_tables_that_have_the_columns() {
        let db = sleep_step_db(Some("[\"nuc\"]"), true, Some((900, 0)), &[]);
        db.stamp(crate::fleet_store::CREATE_WAKE_SQL);
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        db.stamp(&format!(
            "INSERT INTO claudecat_fleet_settings VALUES ('wake_timer:nuc', '{}', '2026-12-10T00:00:00Z')",
            setting.to_json_string()
        ));
        let now = crate::fleet::rfc3339_utc(crate::gate::unix_now());
        db.stamp(&format!(
            "INSERT INTO claudecat_fleet_wake VALUES ('nuc', '{now}', NULL, 'claudecat 的排程', '睡眠', NULL, '{now}', 1, 1)"
        ));
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            2,
            "one sleep notice and one wake notice: {:?}",
            board.bodies()
        );
        assert_eq!(
            db.posts.get(),
            6,
            "one request, the watcher, sleep told read + record, wake told read + record"
        );
        let sent = every_statement(&db);
        assert!(
            !sent
                .iter()
                .any(|s| s.contains("pragma_table_info('claudecat_fleet_sleep')")
                    || s.contains("pragma_table_info('claudecat_fleet_wake')")
                    || s.starts_with("ALTER TABLE claudecat_fleet_sleep")
                    || s.starts_with("ALTER TABLE claudecat_fleet_wake")),
            "no column look and no ALTER on the normal path: {sent:?}"
        );
    }

    /// Tables made by the OLD create statements (no `unattended_sleep_secs` on sleep, no
    /// `interactive_logged_on`/`own_task_wake_seen` on wake): the last step's one request
    /// is refused for the missing columns, makes sure of both tables' columns, and
    /// resends each table's select, so the sleep state is told and recorded instead of
    /// being refused whole -- and with the bound already used, nothing is begun at all.
    #[test]
    fn the_last_step_adds_the_missing_columns_of_old_tables_before_reading_them() {
        const OLD_SLEEP_SQL: &str = "CREATE TABLE claudecat_fleet_sleep (host TEXT PRIMARY KEY, sleep_secs INTEGER, hibernate_secs INTEGER, read_at TEXT NOT NULL)";
        const OLD_WAKE_SQL: &str = "CREATE TABLE claudecat_fleet_wake (host TEXT PRIMARY KEY, woke_at TEXT, slept_at TEXT, source TEXT, from_state TEXT, next_at TEXT, recorded_at TEXT NOT NULL)";
        let old_db = || {
            let db = Sqlite::new();
            db.stamp(crate::fleet_settings::CREATE_SETTINGS_SQL);
            db.stamp(OLD_SLEEP_SQL);
            db.stamp(OLD_WAKE_SQL);
            db.stamp(crate::fleet_store::CREATE_SLEEP_TOLD_SQL);
            db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')");
            db.stamp("INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')");
            db.stamp(
                "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 900, 0, '2026-12-10T01:02:03Z')",
            );
            db.stamp("INSERT INTO claudecat_fleet_sleep_told VALUES ('nuc', 'never', '2026-12-10T00:00:00Z')");
            db
        };
        let columns = |db: &Sqlite, table: &str| -> Vec<String> {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn
                .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .unwrap();
            let rows = stmt.query([]).unwrap();
            rows.mapped(|r| r.get::<_, String>(0))
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let db = old_db();
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "the sleep change on an old sleep table is told, not lost: {:?}",
            board.bodies()
        );
        assert!(
            board.bodies()[0].contains("閒置 15 分鐘會睡（sleep）"),
            "{}",
            board.bodies()[0]
        );
        assert_eq!(
            told_states(&db),
            vec![("nuc".to_owned(), "sleep".to_owned())]
        );
        assert!(
            columns(&db, "claudecat_fleet_sleep")
                .iter()
                .any(|c| c == "unattended_sleep_secs"),
            "the sleep column was added: {:?}",
            columns(&db, "claudecat_fleet_sleep")
        );
        for column in ["interactive_logged_on", "own_task_wake_seen"] {
            assert!(
                columns(&db, "claudecat_fleet_wake")
                    .iter()
                    .any(|c| c == column),
                "the wake column {column} was added: {:?}",
                columns(&db, "claudecat_fleet_wake")
            );
        }
        // with the bound already used, no ensuring is begun at all
        let db = old_db();
        let board = FakeBoard::new();
        let clock = FakeClock(Cell::new(Duration::from_secs(10)));
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(10),
        );
        assert!(board.posts.borrow().is_empty());
        let sent = every_statement(&db);
        assert!(
            !sent
                .iter()
                .any(|s| s.contains("pragma_table_info('claudecat_fleet_sleep')")
                    || s.contains("pragma_table_info('claudecat_fleet_wake')")
                    || s.starts_with("ALTER TABLE claudecat_fleet_sleep")
                    || s.starts_with("ALTER TABLE claudecat_fleet_wake")),
            "nothing was begun once the bound was used: {sent:?}"
        );
        assert!(
            !columns(&db, "claudecat_fleet_sleep")
                .iter()
                .any(|c| c == "unattended_sleep_secs"),
            "and the old table stands as it was"
        );
    }

    #[test]
    fn the_last_step_with_no_watcher_posts_records_and_forgets_nothing() {
        // `red` is off the list and told; with no watcher set it is not forgotten either,
        // so a host taken off and put back meanwhile keeps its old told state
        let db = sleep_step_db(
            Some("[\"nuc\"]"),
            false,
            Some((900, 0)),
            &[("red", "sleep")],
        );
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert!(board.posts.borrow().is_empty());
        assert_eq!(
            told_states(&db),
            vec![("red".to_owned(), "sleep".to_owned())],
            "off the list is not forgotten while no watcher is set"
        );
    }

    #[test]
    fn a_told_row_whose_state_is_not_ours_is_forgotten_too_when_its_host_leaves_the_list() {
        let db = sleep_step_db(
            Some("[]"),
            true,
            None,
            &[("nuc", "bogus"), ("red", "sleep")],
        );
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert!(board.posts.borrow().is_empty());
        assert!(
            told_states(&db).is_empty(),
            "both rows forgotten, the one whose state is not ours included: {:?}",
            told_states(&db)
        );
    }

    #[test]
    fn the_last_step_also_tells_the_first_scheduled_wake_once() {
        // through the existing step: a watcher set, both wake tables readable, the
        // stored record's own-wake fact set and recorded just now (so no missed
        // start is owed): one post, and none at the next round
        let db = sleep_step_db(Some("[]"), true, None, &[]);
        db.stamp(crate::fleet_store::CREATE_WAKE_SQL);
        let setting = crate::fleet_wake_timer::WakeTimerSetting::parse_args(
            "mon-fri", "09:00", "18:00", "30",
        )
        .unwrap();
        db.stamp(&format!(
            "INSERT INTO claudecat_fleet_settings VALUES ('wake_timer:nuc', '{}', '2026-12-10T00:00:00Z')",
            setting.to_json_string()
        ));
        let now = crate::fleet::rfc3339_utc(crate::gate::unix_now());
        db.stamp(&format!(
            "INSERT INTO claudecat_fleet_wake VALUES ('nuc', '{now}', NULL, 'claudecat 的排程', '睡眠', NULL, '{now}', 1, 1)"
        ));
        let board = FakeBoard::new();
        let clock = FakeClock::default();
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(
            board.posts.borrow().len(),
            1,
            "{}",
            board.bodies().join("\n")
        );
        assert!(board.bodies()[0].contains("[wake-timer] nuc"));
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(60),
        );
        assert_eq!(board.posts.borrow().len(), 1, "told once, through the step");
    }

    #[test]
    fn once_the_step_s_bound_is_used_no_further_post_is_started_but_one_that_went_is_recorded() {
        assert_eq!(SLEEP_POST_BUDGET, Duration::from_secs(60));
        assert!(
            SLEEP_POST_BUDGET < ROUND_MARGIN,
            "the bound is well inside the round's margin"
        );
        let db = Sqlite::new();
        let watcher = ("fleet".to_owned(), "watch".to_owned());
        let on = ["nuc".to_owned(), "red".to_owned(), "gpu".to_owned()];
        let readings = [
            reading("nuc", Some(900), Some(0)),
            reading("red", Some(900), Some(0)),
            reading("gpu", Some(900), Some(0)),
        ];
        // each post takes 6 s of the fake clock; the bound is 10 s: `nuc` and `red`
        // are posted, and `red` is recorded although its post used the time up (or it would be
        // posted again); `gpu` is not begun and is told by the next round
        let clock = FakeClock::default();
        let board = SlowBoard {
            posts: RefCell::new(Vec::new()),
            clock: &clock,
            step: Duration::from_secs(6),
        };
        let outcome = sync_sleep_told_bounded(
            &db.store(),
            &board,
            "gpu",
            &watcher,
            &on,
            &readings,
            &clock,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(outcome, SleepSync::OutOfTime);
        assert_eq!(board.posts.borrow().len(), 2, "two posts were started");
        assert_eq!(
            told_states(&db),
            vec![
                ("nuc".to_owned(), "sleep".to_owned()),
                ("red".to_owned(), "sleep".to_owned())
            ],
            "every post that went is recorded: {:?}",
            told_states(&db)
        );
        // with the bound already used up at the step's start, nothing is started at all
        let db = sleep_step_db(Some("[\"nuc\"]"), true, Some((900, 0)), &[]);
        let board = FakeBoard::new();
        let clock = FakeClock(Cell::new(Duration::from_secs(10)));
        post_sleep_changes(
            &[],
            &db.store(),
            &board,
            "gpu",
            &clock,
            Duration::from_secs(10),
        );
        assert!(board.posts.borrow().is_empty());
        assert!(told_states(&db).is_empty());
    }

    #[test]
    fn an_always_on_unreachable_host_gets_both_notes_and_its_exit_code() {
        let mut hosts = vec![said("red", UNREACHABLE, 3)];
        annotate_sleep(
            &mut hosts,
            &[reading("red", Some(900), Some(0))],
            &["red".into()],
        );
        assert!(
            hosts[0].reason.contains("這台閒置 15 分鐘會睡（sleep）"),
            "{}",
            hosts[0].reason
        );
        assert!(
            hosts[0].reason.contains("可能睡著了"),
            "{}",
            hosts[0].reason
        );
        assert_eq!(
            exit_code(None, &hosts),
            1,
            "third unreachable round: an error, as today"
        );
        // an always-on host that never sleeps gets neither note
        let mut hosts = vec![said("red", OK, 1)];
        annotate_sleep(
            &mut hosts,
            &[reading("red", Some(0), Some(0))],
            &["red".into()],
        );
        assert_eq!(hosts[0].reason, "ssh could not reach it (exit 255)");
    }

    #[test]
    fn a_read_at_that_is_no_date_is_said_unknown_and_never_passed_through() {
        assert_eq!(reading_date("2026-12-10T01:02:03Z"), "2026-12-10");
        // hostile text another writer left in the column: control text, and a date-shaped
        // lie (no such month or day) alike -- neither reaches the report as it stands
        for hostile in [
            "x\u{1b}[2J; DROP TABLE claudecat_fleet_sleep",
            "2026-99-99T01:02:03Z",
            "2026-12-10",
            "",
        ] {
            assert_eq!(reading_date(hostile), "日期不明", "{hostile:?}");
        }
        let mut bad = reading("red", Some(900), Some(0));
        bad.read_at = "x\u{1b}[2J".to_owned();
        let mut hosts = vec![said("red", UNREACHABLE, 1)];
        annotate_sleep(&mut hosts, &[bad], &[]);
        assert!(
            hosts[0]
                .reason
                .contains("可能睡著了（上次讀數日期 日期不明）"),
            "{}",
            hosts[0].reason
        );
        assert!(!hosts[0].reason.contains('\u{1b}'), "{}", hosts[0].reason);
    }

    #[test]
    fn exit_codes_are_classified_as_the_design_says() {
        for (code, result) in [
            (Some(0), OK),
            (Some(1), ERROR),
            (Some(2), TOO_OLD),
            (Some(3), ATTENTION),
            (Some(4), NO_RC),
            // a claude that could not be woken, or sits in a dialog
            (Some(5), ATTENTION),
            (Some(127), NOT_INSTALLED),
            (Some(255), UNREACHABLE),
            (Some(9), ERROR),
            (None, ERROR),
        ] {
            assert_eq!(classify(code), result, "{code:?}");
        }
        assert_eq!(crate::fleet_ensure::WAKE_EXIT, 5);
        // attention for a wake says so, apart from the busy-or-attended attention, and each reason
        // is the same from round to round
        let timeout = std::time::Duration::from_secs(1);
        let wake = reason(ATTENTION, Some(5), timeout);
        assert_eq!(
            wake,
            "ensure answered exit 5: a session could not be woken or sits in a dialog (`claudecat fleet sessions` shows it in WAKE)"
        );
        assert_eq!(wake, reason(ATTENTION, Some(5), timeout));
        assert_eq!(
            reason(ATTENTION, Some(3), timeout),
            "ensure answered exit 3: a session is busy or attended"
        );
        // a row left without its claude by ensure: an error with a reason of its own
        assert_eq!(crate::fleet_ensure::POSTCHECK_FAILED, 6);
        assert_eq!(classify(Some(6)), ERROR);
        assert_eq!(
            reason(classify(Some(6)), Some(6), timeout),
            "ensure answered exit 6: a session has no running claude after ensure (its notify boards were told)"
        );
        assert_eq!(reason(ERROR, Some(1), timeout), "ensure answered exit 1");
    }

    #[test]
    fn unreachable_is_an_error_only_on_the_third_round_in_a_row() {
        assert_eq!(
            (
                is_error(UNREACHABLE, 1),
                is_error(UNREACHABLE, 2),
                is_error(UNREACHABLE, 3)
            ),
            (false, false, true)
        );
        assert!(
            is_error(ERROR, 1)
                && is_error(TIMEOUT, 1)
                && is_error(NOT_INSTALLED, 1)
                && is_error(INVALID, 1)
                && is_error(NO_RC, 1)
        );
        // told of from the first round, by a reason that stays the same from round to round
        assert_eq!(
            reason(NO_RC, Some(4), HOST_TIMEOUT),
            reason(NO_RC, Some(4), HOST_TIMEOUT)
        );
        assert!(reason(NO_RC, Some(4), HOST_TIMEOUT).contains("remote control off"));
        assert!(!is_error(OK, 9) && !is_error(ATTENTION, 9));
        let last = |host: &str, result: &str, n: u32| HostHistory {
            host: host.into(),
            result: result.into(),
            consecutive: n,
            ssh_down: 0,
        };
        let past = vec![last("nuc", UNREACHABLE, 2), last("gpu", OK, 7)];
        assert_eq!(consecutive(&past, "nuc", UNREACHABLE), 3);
        // another result, another host, no history: the count starts again
        assert_eq!(consecutive(&past, "nuc", ERROR), 1);
        assert_eq!(consecutive(&past, "gpu", UNREACHABLE), 1);
        assert_eq!(consecutive(&past, "tp", UNREACHABLE), 1);
        assert_eq!(consecutive(&[], "nuc", UNREACHABLE), 1);
    }

    fn host_row(host: &str, ssh: &str, ok: bool) -> ListedHost {
        ListedHost {
            caps: Some(vec![]),
            host: host.into(),
            ssh: Some(ssh.into()),
            updated_at: Some("2026-11-29T00:00:00Z".into()),
            state: if ok { "ok" } else { "invalid" },
            reason: (!ok).then(|| "ssh must be `user@host[:port]`".to_owned()),
        }
    }

    #[test]
    fn a_host_is_long_unreachable_after_three_rounds_whose_ssh_failed() {
        let mut past = Vec::new();
        let mut round = |result: &str, up: Option<bool>| {
            let hosts = [HostResult {
                host: "h".into(),
                result: result.into(),
                reason: String::new(),
                consecutive: 9,
            }];
            let seen: Vec<SshObservation> = up
                .map(|up| SshObservation {
                    host: "h".into(),
                    at: 0,
                    up,
                })
                .into_iter()
                .collect();
            let mut history = PatrolHistory::after(&hosts);
            history.count_ssh_down(&past, &hosts, &seen);
            past = history.hosts.clone();
            !history.long_unreachable().is_empty()
        };
        // unreachable, then silent and asked to push: ssh failed in each
        assert!(!round(UNREACHABLE, Some(false)));
        assert!(!round(SILENT, Some(false)));
        assert!(round(SILENT, Some(false)));
        // silent for long, but ssh answered: the count starts again
        assert!(!round(SILENT, Some(true)));
        assert!(!round(SILENT, Some(false)));
        assert!(!round(SILENT, Some(false)));
        // a round that did not ask, or was only slow, says nothing of it
        for (result, up) in [(SILENT, None), (TIMEOUT, Some(false))] {
            assert!(!round(result, up));
            assert!(!round(SILENT, Some(false)));
            assert!(!round(SILENT, Some(false)));
        }
        assert!(round(SILENT, Some(false)));
    }

    /// A snapshot row as `store.list()` reads it: `host` last reported at `updated_at`, of `os`.
    fn snapshot_row(host: &str, updated_at: &str, os: &str) -> Row {
        Row {
            host: host.into(),
            updated_at: updated_at.into(),
            snapshot: crate::fleet::FleetSnapshot {
                inbox: Default::default(),
                host: host.into(),
                os: os.into(),
                collected_at: updated_at.into(),
                claudecat_version: "test".into(),
                build: None,
                status: None,
                status_error: None,
                sessions: vec![],
                panes_told: None,
                sessions_unsupported: false,
                desired_sessions: None,
                undesired_sessions: None,
                desired_sessions_error: None,
                tools: None,
                checkouts: None,
            },
        }
    }

    #[test]
    fn this_machine_runs_ensure_itself_and_others_are_reached_by_their_own_row() {
        let enabled: Vec<String> = ["gpu", "me", "nuc", "mac", "gone"]
            .iter()
            .map(|h| (*h).to_owned())
            .collect();
        let hosts = vec![
            host_row("nuc", "u@nuc:2222", true),
            host_row("gpu", "u@gpu", false),
            // this machine's own row is never what runs its ensure
            host_row("me", "broken", false),
        ];
        // all reported just now, this machine's own report a month old (it is never silent);
        // `mac` is the macOS one
        let snapshots = vec![
            snapshot_row("gpu", "2026-11-20T10:11:12Z", "linux"),
            snapshot_row("me", "2026-10-21T10:11:12Z", "linux"),
            snapshot_row("nuc", "2026-11-20T10:11:12Z", "linux"),
            snapshot_row("mac", "2026-11-20T10:11:12Z", "macos"),
            snapshot_row("gone", "2026-11-20T10:11:12Z", "linux"),
        ];
        let targets = plan(
            &enabled,
            &hosts,
            "me",
            &snapshots,
            crate::fleet_view::parse_rfc3339_utc("2026-11-20T10:11:12Z").unwrap(),
            SILENT_DAYS_DEFAULT,
        );
        let call = |host: &str| {
            targets
                .iter()
                .find(|t| t.host == host)
                .map(|t| t.call.clone())
        };
        assert_eq!(call("me"), Some(Ok(Call::Local)));
        assert_eq!(
            call("nuc"),
            Some(Ok(Call::Ssh(
                ssh_argv("u@nuc:2222", REMOTE_COMMAND).unwrap()
            )))
        );
        // a row that cannot be used, or no row at all, is a result: never a run
        assert!(
            call("gpu").unwrap().unwrap_err().contains("invalid"),
            "{targets:?}"
        );
        assert!(call("gone")
            .unwrap()
            .unwrap_err()
            .contains("claudecat_fleet_hosts"));
        // macOS is left to the system
        assert!(call("mac").is_none());
        assert_eq!(targets.len(), 4);
        assert!(plan(&[], &hosts, "me", &[], 0, SILENT_DAYS_DEFAULT).is_empty());
    }

    /// Another host whose last report is over two days old, or that has none, is not patrolled
    /// this round; this machine and a fresh (or exactly-two-days-old) report are patrolled as
    /// before, and macOS is still simply left out.
    #[test]
    fn a_host_silent_over_the_limit_is_not_patrolled_this_round() {
        let now = parse_rfc3339_utc("2026-11-20T10:11:12Z").unwrap();
        let enabled: Vec<String> = [
            "me", "fresh", "atlimit", "justover", "over", "nosnap", "blind", "mac",
        ]
        .iter()
        .map(|h| (*h).to_owned())
        .collect();
        let hosts: Vec<ListedHost> = enabled
            .iter()
            .filter(|h| *h != "me")
            .map(|h| host_row(h, &format!("u@{h}"), true))
            .collect();
        let snapshots = vec![
            // this machine, a month silent: a report of its own is never what spares it
            snapshot_row("me", "2026-10-21T10:11:12Z", "linux"),
            snapshot_row("fresh", "2026-11-20T10:11:12Z", "linux"),
            // exactly two days old: not older than two days, still patrolled
            snapshot_row("atlimit", "2026-11-18T10:11:12Z", "linux"),
            // one second past two days
            snapshot_row("justover", "2026-11-18T10:11:11Z", "linux"),
            snapshot_row("over", "2026-11-17T10:11:12Z", "linux"),
            // a time that cannot be read cannot be told fresh
            snapshot_row("blind", "yesterday", "linux"),
            snapshot_row("mac", "2026-11-17T10:11:12Z", "macos"),
            // `nosnap` has no snapshot at all
        ];
        let targets = plan(&enabled, &hosts, "me", &snapshots, now, SILENT_DAYS_DEFAULT);
        let call = |host: &str| {
            targets
                .iter()
                .find(|t| t.host == host)
                .map(|t| t.call.clone())
        };
        assert_eq!(call("me"), Some(Ok(Call::Local)));
        for host in ["fresh", "atlimit"] {
            assert_eq!(
                call(host),
                Some(Ok(Call::Ssh(
                    ssh_argv(&format!("u@{host}"), REMOTE_COMMAND).unwrap()
                ))),
                "{host}"
            );
        }
        assert_eq!(
            call("justover"),
            Some(Ok(Call::Silent(
                "no report for 2 d: not patrolled until it reports again \
                 (CLAUDECAT_PATROL_SILENT_DAYS=2)"
                    .into()
            )))
        );
        assert_eq!(
            call("over"),
            Some(Ok(Call::Silent(
                "no report for 3 d: not patrolled until it reports again \
                 (CLAUDECAT_PATROL_SILENT_DAYS=2)"
                    .into()
            )))
        );
        // no snapshot, and a snapshot whose time cannot be read, say the same thing
        for host in ["nosnap", "blind"] {
            assert_eq!(
                call(host),
                Some(Ok(Call::Silent(
                    "no report: not patrolled until it reports again \
                     (CLAUDECAT_PATROL_SILENT_DAYS=2)"
                        .into()
                ))),
                "{host}"
            );
        }
        // macOS is left out entirely, silent or not
        assert!(call("mac").is_none());
        assert_eq!(targets.len(), enabled.len() - 1);
    }

    /// `CLAUDECAT_PATROL_SILENT_DAYS` is days, a positive whole number; anything else is
    /// ignored with one line, and the default stands.
    #[test]
    fn the_silent_limit_is_positive_whole_days_or_the_default_with_one_line() {
        let said: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let got = |value: Option<&str>| {
            silent_days(
                &|k| {
                    (k == SILENT_DAYS_ENV)
                        .then(|| value.map(str::to_owned))
                        .flatten()
                },
                &|l| said.borrow_mut().push(l.to_owned()),
            )
        };
        assert_eq!(got(None), SILENT_DAYS_DEFAULT);
        assert_eq!(got(Some("1")), 1);
        assert_eq!(got(Some("30")), 30);
        assert!(said.borrow().is_empty());
        for bad in ["", "0", "-1", "1.5", "abc", " 3"] {
            said.borrow_mut().clear();
            assert_eq!(got(Some(bad)), SILENT_DAYS_DEFAULT, "{bad:?}");
            let said = said.borrow();
            assert_eq!(said.len(), 1, "{bad:?}");
            assert!(
                said[0].contains(SILENT_DAYS_ENV) && said[0].contains("using 2"),
                "{bad:?}: {said:?}"
            );
        }
    }

    #[derive(Default)]
    struct Tape(RefCell<Vec<(String, Vec<String>)>>);

    struct Fake<'a> {
        tape: &'a Tape,
        local: Outcome,
        /// What the run whose last word is the key came to.
        ends: HashMap<String, Outcome>,
    }

    impl<'a> Fake<'a> {
        fn new(tape: &'a Tape, local: Outcome, ends: &[(&str, Outcome)]) -> Fake<'a> {
            Fake {
                tape,
                local,
                ends: ends
                    .iter()
                    .map(|(w, o)| ((*w).to_owned(), o.clone()))
                    .collect(),
            }
        }
    }

    impl Runner for Fake<'_> {
        fn ssh(&self, program: &Path, argv: &[String], _timeout: Duration) -> Outcome {
            self.tape
                .0
                .borrow_mut()
                .push((program.to_string_lossy().into_owned(), argv.to_vec()));
            // by the destination where there is one, else by the last word
            argv.iter()
                .position(|a| a == "--")
                .and_then(|i| argv.get(i + 1))
                .or_else(|| argv.last())
                .and_then(|w| self.ends.get(w))
                .cloned()
                .unwrap_or(Outcome::Exited(Some(0)))
        }

        fn local(&self, program: &Path, argv: &[String], _timeout: Duration) -> Outcome {
            self.tape
                .0
                .borrow_mut()
                .push((program.to_string_lossy().into_owned(), argv.to_vec()));
            self.local.clone()
        }
    }

    #[test]
    fn the_round_runs_what_the_plan_says_and_only_a_reached_round_is_effective() {
        let target = |host: &str, call: Result<Call, String>| Target {
            host: host.into(),
            call,
        };
        let targets = vec![
            target("me", Ok(Call::Local)),
            target("nuc", Ok(Call::Ssh(vec!["nuc.local".to_owned()]))),
            target(
                "bad",
                Err("invalid ssh row: it is not `user@host[:port]`".to_owned()),
            ),
        ];
        let round = |targets: &[Target], fake: &Fake, past: Vec<HostHistory>| {
            run_round(&RoundEnv {
                targets: targets.to_vec(),
                previous: past,
                runner: fake,
                ssh: PathBuf::from("ssh"),
                claudecat: Ok(PathBuf::from("/here/claudecat")),
                timeout: Duration::from_secs(1),
                clock: &FakeClock::default(),
                budget: ROUND_BUDGET,
            })
        };
        let said = |done: &Round, host: &str| {
            done.hosts
                .iter()
                .find(|h| h.host == host)
                .cloned()
                .unwrap_or_else(|| panic!("{host} was not reported: {:?}", done.hosts))
        };
        let result = |host: &str, result: &str, n: u32| HostHistory {
            host: host.into(),
            result: result.into(),
            consecutive: n,
            ssh_down: 0,
        };

        let tape = Tape::default();
        let fine = round(
            &targets,
            &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            vec![],
        );
        assert!(fine.reached, "a remote answered and ensure ran here");
        assert_eq!(
            (
                said(&fine, "me").result.as_str(),
                said(&fine, "nuc").result.as_str()
            ),
            (OK, OK)
        );
        assert_eq!(
            (
                said(&fine, "bad").result.as_str(),
                said(&fine, "bad").reason.as_str()
            ),
            (INVALID, "invalid ssh row: it is not `user@host[:port]`")
        );
        // this machine: the same binary and no ssh; the other: ssh as planned; the bad row: nothing
        assert_eq!(
            tape.0.borrow().clone(),
            [
                (
                    "/here/claudecat".to_owned(),
                    vec!["fleet".to_owned(), "ensure".to_owned()]
                ),
                ("ssh".to_owned(), vec!["nuc.local".to_owned()]),
            ]
        );
        assert_eq!(
            exit_code(None, &fine.hosts),
            1,
            "the row that cannot be used is an error"
        );

        // nobody reachable: alive, but nothing got done; no error on the first two rounds
        let remote = vec![targets[1].clone()];
        let tape = Tape::default();
        let dead = Fake::new(
            &tape,
            Outcome::Exited(Some(0)),
            &[("nuc.local", Outcome::Exited(Some(255)))],
        );
        let first = round(&remote, &dead, vec![]);
        assert!(!first.reached);
        assert_eq!(
            (
                said(&first, "nuc").result.as_str(),
                said(&first, "nuc").consecutive
            ),
            (UNREACHABLE, 1)
        );
        assert_eq!(exit_code(None, &first.hosts), 0);
        let third = round(&remote, &dead, vec![result("nuc", UNREACHABLE, 2)]);
        assert_eq!(
            (
                said(&third, "nuc").consecutive,
                exit_code(None, &third.hosts)
            ),
            (3, 1)
        );

        // a host that hangs is stopped, and that is an error
        let tape = Tape::default();
        let slow = Fake::new(
            &tape,
            Outcome::Exited(Some(0)),
            &[("nuc.local", Outcome::TimedOut)],
        );
        let hung = round(&remote, &slow, vec![]);
        assert_eq!(
            (
                said(&hung, "nuc").result.as_str(),
                hung.reached,
                exit_code(None, &hung.hosts)
            ),
            (TIMEOUT, false, 1)
        );

        // what ensure answers: 3 needs a person and is no error, anything else but 0 is one
        for (code, expected, exit) in [
            (Some(3), ATTENTION, 0),
            (Some(1), ERROR, 1),
            (Some(127), NOT_INSTALLED, 1),
        ] {
            let done = round(
                &targets[..1],
                &Fake::new(&Tape::default(), Outcome::Exited(code), &[]),
                vec![],
            );
            assert_eq!(
                (
                    said(&done, "me").result.as_str(),
                    exit_code(None, &done.hosts)
                ),
                (expected, exit),
                "{code:?}"
            );
        }
        let only_me = {
            let tape = Tape::default();
            let ok = Fake::new(&tape, Outcome::Exited(Some(0)), &[]);
            round(&targets[..1], &ok, vec![]).hosts
        };
        assert_eq!(
            (
                exit_code(None, &only_me),
                exit_code(Some(TAKEOVER), &only_me)
            ),
            (0, 1),
            "the round of a takeover is told of, and only it"
        );
        // ensure on this machine alone, whatever it comes to, is no remote that answered
        for local in [
            Outcome::Exited(Some(0)),
            Outcome::Exited(Some(1)),
            Outcome::TimedOut,
        ] {
            let done = run_round(&RoundEnv {
                targets: targets[..1].to_vec(),
                previous: vec![],
                runner: &Fake::new(&Tape::default(), local.clone(), &[]),
                ssh: PathBuf::from("ssh"),
                claudecat: Ok(PathBuf::from("/here/claudecat")),
                timeout: Duration::from_secs(1),
                clock: &FakeClock::default(),
                budget: ROUND_BUDGET,
            });
            assert_eq!(done.hosts.len(), 1);
            assert!(
                !done.reached,
                "{local:?} on this machine is no remote that answered"
            );
        }
        // where the binary cannot be had, nothing runs and it is said
        let nowhere = run_round(&RoundEnv {
            targets: targets[..1].to_vec(),
            previous: vec![],
            runner: &Fake::new(&Tape::default(), Outcome::Exited(Some(0)), &[]),
            ssh: PathBuf::from("ssh"),
            claudecat: Err("no binary".to_owned()),
            timeout: Duration::from_secs(1),
            clock: &FakeClock::default(),
            budget: ROUND_BUDGET,
        });
        assert_eq!(nowhere.hosts[0].result.as_str(), ERROR);
        assert_eq!(nowhere.hosts[0].reason, "no binary");
    }

    /// A process group the test started, killed when the guard is dropped, panic or not.
    struct KillGroup(u32);

    impl Drop for KillGroup {
        fn drop(&mut self) {
            // SAFETY: `kill(2)` takes a process group and a signal and has no other precondition;
            // the group is the one the test's own child made, nothing else belongs to it.
            unsafe {
                libc::kill(-i32::try_from(self.0).unwrap_or(-1), libc::SIGKILL);
            }
        }
    }

    /// What one `kill(pid, 0)` says about whether the process is gone: `Some(true)` when it
    /// answered ESRCH (no such process), `Some(false)` when it is still there (the kill
    /// succeeded, or EPERM: there, and not ours to signal), and `None`, cannot tell, for
    /// any other error. Signal 0 asks without signalling, on every system here: unlike a
    /// `/proc/{pid}/stat` read it also says so on macOS, which has no `/proc` -- there such
    /// a read failed NotFound at once and every pid looked gone whether it was or not. A
    /// zombie still answers until it is reaped, so `gone` polls (a generous bound): the
    /// leader here is reaped by the runner, and a descendant whose leader died is reaped
    /// by init once it is killed.
    fn kill_gone(rc: i32, errno: Option<i32>) -> Option<bool> {
        if rc == 0 {
            Some(false)
        } else {
            match errno {
                Some(libc::ESRCH) => Some(true),
                Some(libc::EPERM) => Some(false),
                _ => None,
            }
        }
    }

    /// Whether every pid is proven gone; `Err` with what the deciding probes saw where one
    /// is not. A pid that cannot be told keeps `gone` polling until the deadline; the last
    /// round's probes are the ones reported, not a later re-read that could have changed
    /// since (Codex review). The bound is generous: a slow machine (macOS scans a program
    /// at its first start) and init reaping an orphan take their seconds.
    fn gone(pids: &[u32]) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let seen: Vec<(Option<bool>, String)> = pids.iter().map(|&p| probe(p)).collect();
            if seen.iter().all(|(gone, _)| *gone == Some(true)) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(seen
                    .into_iter()
                    .map(|(_, said)| said)
                    .collect::<Vec<_>>()
                    .join("; "));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// One `kill(pid, 0)`: its `kill_gone` result and, for a failure message, what that same
    /// call answered -- the return value and the errno behind it. A pid `kill` cannot be
    /// asked about (not a positive `pid_t`) cannot tell, and is never asked: `kill(-1, 0)`
    /// would ask about every process there is.
    fn probe(pid: u32) -> (Option<bool>, String) {
        let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
            return (
                None,
                format!("pid {pid}: not a pid kill can be asked about"),
            );
        };
        // SAFETY: `kill(2)` with signal 0 sends nothing; it only asks, and has no other
        // precondition.
        let rc = unsafe { libc::kill(pid, 0) };
        let errno = (rc != 0)
            .then(|| std::io::Error::last_os_error().raw_os_error())
            .flatten();
        let gone = kill_gone(rc, errno);
        (
            gone,
            format!(
                "pid {}: kill(pid, 0)={rc} errno={errno:?} gone={gone:?}",
                pid as u32
            ),
        )
    }

    fn describe_pid(pid: u32) -> String {
        probe(pid).1
    }

    fn describe_pids(pids: &[u32]) -> String {
        if pids.is_empty() {
            "no pids".to_owned()
        } else {
            pids.iter()
                .map(|&p| describe_pid(p))
                .collect::<Vec<_>>()
                .join("; ")
        }
    }

    #[test]
    fn no_such_process_is_gone_and_a_successful_kill_or_eperm_is_not() {
        // ESRCH: `kill(pid, 0)` failed because there is no such process: gone, on a
        // machine with a `/proc` and on one without (macOS)
        assert_eq!(
            kill_gone(-1, Some(libc::ESRCH)),
            Some(true),
            "an ESRCH answer is a process gone"
        );
        // the kill succeeded: signal 0 was delivered to a living process, so not gone
        assert_eq!(
            kill_gone(0, None),
            Some(false),
            "a successful kill is a process still there"
        );
        // EPERM: there, and not ours to signal: still there
        assert_eq!(
            kill_gone(-1, Some(libc::EPERM)),
            Some(false),
            "an EPERM answer is a process still there"
        );
        // any other error cannot tell, and `gone` keeps polling for it
        for errno in [libc::EINVAL, libc::EACCES] {
            assert_eq!(
                kill_gone(-1, Some(errno)),
                None,
                "errno {errno} cannot tell"
            );
        }
        assert_eq!(kill_gone(-1, None), None, "no errno cannot tell");
    }

    /// A program of the test: `#!/bin/sh`, then `body`; mode 755.
    /// Written by a child process (`fleet_tmux::write_program`), never by this one: this test
    /// process is multi-threaded, and a parallel test's fork while this one held the file open
    /// for writing left the child holding it until it exec'd, so starting the program failed
    /// `Text file busy` (ETXTBSY; board #8570, reproduced with every test binary running).
    fn program(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        crate::fleet_tmux::write_program(&path, &format!("#!/bin/sh\n{body}\n"));
        path
    }

    #[test]
    fn a_child_past_its_timeout_is_killed_with_its_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let lingers = program(
            dir.path(),
            "lingers",
            "sleep 40 &\nprintf '%s %s' \"$$\" \"$!\" > \"$1\"\nwait",
        );
        let began = Instant::now();
        let argv = vec![pids.to_string_lossy().into_owned()];
        // A program may be slow to start (a busy machine, a first-start scan): the
        // time is given again, longer, until the child has started and written its
        // pids, as `time_up_leaves_no_systemd_run_child_behind` does in
        // `fleet_wake_timer`. Each attempt past its timeout kills the child and its
        // group, so starting again leaves nothing behind.
        let mut outcome = Outcome::TimedOut;
        let mut said = String::new();
        let mut budgets_used = Duration::ZERO;
        let mut last_budget = Duration::ZERO;
        for millis in [800, 3_000, 15_000] {
            let budget = Duration::from_millis(millis);
            let _ = std::fs::remove_file(&pids);
            outcome = SystemRunner.ssh(&lingers, &argv, budget);
            budgets_used += budget;
            last_budget = budget;
            if let Ok(s) = std::fs::read_to_string(&pids) {
                if s.split_whitespace().count() == 2 {
                    said = s;
                    break;
                }
            }
        }
        assert!(
            !said.is_empty(),
            "the lingers child never started within its longest time ({last_budget:?}): \
             lingers pids file {pids:?} could not be read: outcome={outcome:?} \
             elapsed={:?}",
            began.elapsed()
        );
        let own: Vec<u32> = said
            .split(' ')
            .map(|p| {
                p.parse().unwrap_or_else(|e| {
                    panic!(
                        "lingers pids file {pids:?} holds {said:?}, unparseable pid {p:?}: \
                         outcome={outcome:?} elapsed={:?}: {e}",
                        began.elapsed()
                    )
                })
            })
            .collect();
        let _guard = KillGroup(own[0]);
        assert_eq!(
            outcome,
            Outcome::TimedOut,
            "lingers past its timeout: outcome={outcome:?} elapsed={:?} pids={own:?} ({})",
            began.elapsed(),
            describe_pids(&own)
        );
        let elapsed = began.elapsed();
        assert!(
            elapsed < budgets_used + Duration::from_secs(10),
            "the timeout was not kept: elapsed={elapsed:?} budgets={budgets_used:?} \
             outcome={outcome:?} pids={own:?} ({})",
            describe_pids(&own)
        );
        if let Err(seen) = gone(&own) {
            panic!(
                "the child or a process of its group was left running: elapsed={:?} \
                 outcome={outcome:?} pids={own:?} ({seen})",
                began.elapsed()
            );
        }
        // a child is a process group of its own, and one that ends is heard
        let group = program(
            dir.path(),
            "group",
            "set -- $(cat /proc/$$/stat)\n[ \"$5\" = \"$1\" ] && exit 0\nexit 9",
        );
        let op = Instant::now();
        let group_outcome = SystemRunner.ssh(&group, &[], Duration::from_secs(20));
        assert_eq!(
            group_outcome,
            Outcome::Exited(Some(0)),
            "a child is a process group of its own: outcome={group_outcome:?} took={:?}",
            op.elapsed()
        );
        let quick = program(dir.path(), "quick", "exit 3");
        let op = Instant::now();
        let quick_outcome = SystemRunner.local(&quick, &[], Duration::from_secs(20));
        assert_eq!(
            quick_outcome,
            Outcome::Exited(Some(3)),
            "a child that ends is heard: outcome={quick_outcome:?} took={:?}",
            op.elapsed()
        );
        let op = Instant::now();
        let nowhere_outcome =
            SystemRunner.ssh(Path::new("/nowhere/nothing"), &[], Duration::from_secs(1));
        assert!(
            matches!(&nowhere_outcome, Outcome::NotRun(_)),
            "a program that cannot start is NotRun: outcome={nowhere_outcome:?} took={:?}",
            op.elapsed()
        );
    }

    #[test]
    fn the_result_file_is_written_whole_and_private_and_is_the_next_round_s_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RESULT_FILE);
        let first = PatrolResult {
            host: "gpu".into(),
            role: Some("backup".to_owned()),
            reason: Some(TAKEOVER.to_owned()),
            hosts: vec![HostResult {
                host: "nuc".into(),
                result: UNREACHABLE.to_owned(),
                reason: "ssh exited 255".to_owned(),
                consecutive: 1,
            }],
        };
        first.save(&path).unwrap();
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600);
        // written under a name of its own and renamed into place: nothing else is left behind
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, [RESULT_FILE.to_owned()]);
        assert_eq!(read_result(&path), Some(first));
        // a file everyone could read is closed as it is replaced
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let second = PatrolResult {
            host: "gpu".into(),
            role: Some("primary".to_owned()),
            reason: None,
            hosts: vec![],
        };
        second.save(&path).unwrap();
        assert_eq!((mode(), read_result(&path)), (0o600, Some(second)));
        // what cannot be read is no history, never a failure
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(read_result(&path), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read_result(&path), None);
    }

    fn check_env<'a>(
        hosts: Vec<ListedHost>,
        only: Option<&str>,
        runner: &'a dyn Runner,
        ready: Option<&Path>,
    ) -> CheckEnv<'a> {
        CheckEnv {
            hosts,
            me: "me".to_owned(),
            only: only.map(str::to_owned),
            runner,
            ssh: PathBuf::from("ssh"),
            timeout: Duration::from_secs(1),
            unit_dir: ready.map(|p| p.join("units")),
            secrets: ready.map(|p| p.join(".secrets")),
        }
    }

    #[test]
    fn check_runs_the_readiness_command_by_the_patrol_s_road_and_never_sshto_this_machine() {
        // as `fleet hosts` lists them: by host
        let hosts = vec![
            host_row("bad", "-oProxyCommand=x@y", false),
            host_row("gpu", "u@gpu", true),
            host_row("me", "u@me", true),
            host_row("nuc", "u@nuc", true),
        ];
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("units")).unwrap();
        std::fs::write(dir.path().join("units").join(NOTIFY_UNIT), "[Service]\n").unwrap();
        std::fs::write(dir.path().join(".secrets"), "AI_BOARD_KEY=k\n").unwrap();
        let said = |report: &[Line], host: &str| {
            report
                .iter()
                .find(|l| l.subject == host)
                .map(|l| l.said.clone())
        };
        let options = [
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=4",
            "--",
        ];
        let call = |dest: &str| {
            options
                .iter()
                .map(|w| (*w).to_owned())
                .chain([dest, READY_COMMAND].map(String::from))
                .collect::<Vec<String>>()
        };
        let tape = Tape::default();
        let fine = Fake::new(&tape, Outcome::Exited(Some(0)), &[]);
        let report = check(&check_env(hosts.clone(), None, &fine, Some(dir.path())));
        // every other usable host once, asked whether it can notify; this machine: no ssh at all
        assert_eq!(
            tape.0.borrow().clone(),
            [
                ("ssh".to_owned(), call("u@gpu")),
                ("ssh".to_owned(), call("u@nuc"))
            ]
        );
        assert_eq!(
            (said(&report, "gpu"), said(&report, "me")),
            (Some(Ok(())), Some(Ok(())))
        );
        assert!(
            said(&report, "bad").is_some_and(|r| r.unwrap_err().contains("invalid")),
            "{report:?}"
        );
        assert_eq!(report.len(), 4);
        assert!(!all_ok(&report));
        assert!(all_ok(&check(&check_env(
            vec![host_row("gpu", "u@gpu", true)],
            None,
            &fine,
            None
        ))));
        // one host, that cannot be reached
        let tape = Tape::default();
        let down = Fake::new(
            &tape,
            Outcome::Exited(Some(0)),
            &[("u@gpu", Outcome::Exited(Some(255)))],
        );
        let report = check(&check_env(
            hosts.clone(),
            Some("gpu"),
            &down,
            Some(dir.path()),
        ));
        assert_eq!(report.len(), 1);
        assert!(
            said(&report, "gpu")
                .unwrap()
                .unwrap_err()
                .contains(UNREACHABLE),
            "{report:?}"
        );
        // this machine asked for by name, with the unit missing
        std::fs::remove_file(dir.path().join("units").join(NOTIFY_UNIT)).unwrap();
        let tape = Tape::default();
        let report = check(&check_env(
            hosts.clone(),
            Some("me"),
            &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            Some(dir.path()),
        ));
        assert!(
            said(&report, "me")
                .unwrap()
                .unwrap_err()
                .contains(NOTIFY_UNIT),
            "{report:?}"
        );
        assert!(tape.0.borrow().is_empty());
        // this machine asked for by name with no row of its own: still looked at
        let report = check(&check_env(vec![], Some("me"), &fine, Some(dir.path())));
        assert_eq!(report.len(), 1);
        // a host nobody wrote a row for
        let report = check(&check_env(hosts, Some("nowhere"), &fine, None));
        assert!(report[0]
            .said
            .clone()
            .unwrap_err()
            .contains("claudecat_fleet_hosts"));
    }

    #[test]
    fn a_secret_is_only_ever_said_to_be_there() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".secrets");
        let value = "S3CR3T-value-9f3a";
        for line in [
            format!("AI_BOARD_KEY={value}\n"),
            format!("export AI_BOARD_KEY=\"{value}\"\n"),
            format!("  export AI_BOARD_KEY='{value}'  \n"),
        ] {
            std::fs::write(&path, &line).unwrap();
            assert_eq!(secret_present(&path, SECRET_KEY), Ok(true), "{line:?}");
        }
        for text in [
            "",
            "AI_BOARD_KEY=\n",
            "export AI_BOARD_KEY=''\n",
            "AI_BOARD_KEY_X=1\n",
            "# AI_BOARD_KEY=commented\n",
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(secret_present(&path, SECRET_KEY), Ok(false), "{text:?}");
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(secret_present(&path, SECRET_KEY), Ok(false));
        // a directory cannot be read as the file: said to be just that
        let unreadable = secret_present(dir.path(), SECRET_KEY).unwrap_err();
        assert!(
            unreadable.contains("cannot read") && !unreadable.contains(value),
            "{unreadable}"
        );
        // what `check` says of a machine that has the key and no unit: the unit, never the key
        std::fs::write(&path, format!("export {SECRET_KEY}=\"{value}\"\n")).unwrap();
        let tape = Tape::default();
        let report = check(&check_env(
            vec![host_row("me", "u@me", true)],
            Some("me"),
            &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            Some(dir.path()),
        ));
        let said = format!("{report:?}");
        assert!(
            said.contains(NOTIFY_UNIT) && !said.contains(value),
            "{said}"
        );
        // with the unit there too the machine is ready, and still nothing was run
        std::fs::create_dir_all(dir.path().join("units")).unwrap();
        std::fs::write(dir.path().join("units").join(NOTIFY_UNIT), "[Service]\n").unwrap();
        let tape = Tape::default();
        let report = check(&check_env(
            vec![host_row("me", "u@me", true)],
            None,
            &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            Some(dir.path()),
        ));
        assert_eq!(
            report,
            [Line {
                subject: "me".into(),
                said: Ok(())
            }]
        );
        assert!(tape.0.borrow().is_empty());
        // without the key the unit alone does not make it ready
        std::fs::remove_file(&path).unwrap();
        let tape = Tape::default();
        let report = check(&check_env(
            vec![host_row("me", "u@me", true)],
            None,
            &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            Some(dir.path()),
        ));
        assert!(report[0].said.clone().unwrap_err().contains(SECRET_KEY));
        assert!(!format!("{report:?}").contains(value));
    }

    #[test]
    fn the_readiness_command_is_one_constant_whose_status_alone_is_read() {
        assert_eq!(
            READY_COMMAND,
            r#"sh -c 'test -f "$HOME/.config/systemd/user/claudecat-fleet-patrol-notify.service" || exit 10; grep -qE "^[[:blank:]]*(export[[:blank:]]+)?AI_BOARD_KEY=([^[:blank:]\"'\'']|\"[[:blank:]]*[^[:blank:]\"]|'\''[[:blank:]]*[^[:blank:]'\''])" "$HOME/.secrets" 2>/dev/null || exit 11; exit 0'"#
        );
        // the command itself, as the far side's `sh` runs it, on homes as the tests make them
        let run = |home: &Path| -> (Option<i32>, String) {
            let out = std::process::Command::new("sh")
                .args(["-c", READY_COMMAND])
                .env("HOME", home)
                .output()
                .unwrap();
            (
                out.status.code(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            )
        };
        let value = "S3CR3T-remote-value";
        for (unit, secrets, status) in [
            (false, None::<String>, READY_UNIT_MISSING),
            (true, None, READY_KEY_MISSING),
            (true, Some(String::new()), READY_KEY_MISSING),
            (
                true,
                Some("export AI_BOARD_KEY=\n".to_owned()),
                READY_KEY_MISSING,
            ),
            (
                true,
                Some(format!("# export AI_BOARD_KEY={value}\n")),
                READY_KEY_MISSING,
            ),
            (true, Some(format!("export AI_BOARD_KEY=\"{value}\"\n")), 0),
            (true, Some(format!("AI_BOARD_KEY={value}\n")), 0),
        ] {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join(".config/systemd/user")).unwrap();
            if unit {
                std::fs::write(
                    home.path().join(".config/systemd/user").join(NOTIFY_UNIT),
                    "[Service]\n",
                )
                .unwrap();
            }
            if let Some(text) = &secrets {
                std::fs::write(home.path().join(".secrets"), text).unwrap();
            }
            let (code, printed) = run(home.path());
            assert_eq!(
                code,
                Some(status),
                "unit {unit}, secrets {secrets:?}: {printed:?}"
            );
            assert!(
                printed.is_empty(),
                "the status is all it says, never a byte of the file: {printed:?}"
            );
        }
    }

    #[test]
    fn check_says_by_the_status_alone_what_a_remote_machine_lacks() {
        let hosts = vec![host_row("gpu", "u@gpu", true)];
        let said = |code: i32| -> Result<(), String> {
            let report = check(&check_env(
                hosts.clone(),
                None,
                &Fake::new(
                    &Tape::default(),
                    Outcome::Exited(Some(0)),
                    &[("u@gpu", Outcome::Exited(Some(code)))],
                ),
                None,
            ));
            assert_eq!(report.len(), 1);
            assert_eq!(report[0].subject, "gpu");
            report[0].said.clone()
        };
        assert_eq!(said(0), Ok(()));
        let unit = said(READY_UNIT_MISSING).unwrap_err();
        assert!(
            unit.contains(NOTIFY_UNIT) && !unit.contains(SECRET_KEY),
            "{unit}"
        );
        let key = said(READY_KEY_MISSING).unwrap_err();
        assert!(
            key.contains(SECRET_KEY) && !key.contains(NOTIFY_UNIT),
            "{key}"
        );
        let down = said(255).unwrap_err();
        assert!(
            down.contains(UNREACHABLE) && !down.contains(NOTIFY_UNIT),
            "{down}"
        );
        assert!(said(7).unwrap_err().contains("exited 7"));
        assert!(said(READY_KEY_MISSING | 4).is_err());
    }

    #[test]
    fn the_history_is_its_own_file_written_whole_and_private_and_feeds_the_next_round_s_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE);
        let last = |host: &str, result: &str, n: u32| HostResult {
            host: host.into(),
            result: result.into(),
            reason: "said by that round alone".to_owned(),
            consecutive: n,
        };
        let history = PatrolHistory::after(&[last("nuc", UNREACHABLE, 2), last("gpu", OK, 7)]);
        assert_eq!(
            history,
            PatrolHistory {
                hosts: vec![
                    HostHistory {
                        host: "nuc".into(),
                        result: UNREACHABLE.into(),
                        consecutive: 2,
                        ssh_down: 0,
                    },
                    HostHistory {
                        host: "gpu".into(),
                        result: OK.into(),
                        consecutive: 7,
                        ssh_down: 0,
                    },
                ]
            },
            "no reason is kept: each round tells its own"
        );
        history.save(&path).unwrap();
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600, "the history file is there, and private");
        // written under a name of its own and renamed into place: nothing else is left behind
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, [HISTORY_FILE.to_owned()]);
        assert_eq!(read_history(&path), history);
        // a file everyone could read is closed as it is replaced
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        PatrolHistory::default().save(&path).unwrap();
        assert_eq!(
            (mode(), read_history(&path)),
            (0o600, PatrolHistory::default())
        );
        // what cannot be read is no history, never a failure
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(read_history(&path), PatrolHistory::default());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read_history(&path), PatrolHistory::default());
        // the counts of the next round come from the history
        assert_eq!(consecutive(&history.hosts, "nuc", UNREACHABLE), 3);
        assert_eq!(consecutive(&history.hosts, "nuc", ERROR), 1);
        assert_eq!(consecutive(&history.hosts, "tp", UNREACHABLE), 1);
        assert_eq!(consecutive(&history.hosts, "gpu", OK), 8);
    }

    #[test]
    fn every_assignment_is_a_new_generation_and_an_old_round_refreshes_nothing_of_it() {
        let db = Sqlite::new();
        let generations = |db: &Sqlite| -> Vec<Option<i64>> {
            db.store()
                .list_patrol()
                .unwrap()
                .iter()
                .map(|r| r.generation)
                .collect()
        };
        db.store().assign_patrol("a", "x", "i5").unwrap();
        assert_eq!(generations(&db), [Some(0), Some(0)], "a first assignment");
        // the generation a round that begins now reads, and keeps to the end of the round
        let round_saw = db
            .store()
            .list_patrol()
            .unwrap()
            .into_iter()
            .find(|r| r.role == "primary")
            .and_then(|r| r.generation)
            .expect("the primary's generation");
        // reassigned twice while that round runs: the role is a's again, as a new assignment
        db.store().assign_patrol("b", "x", "i5").unwrap();
        db.store().assign_patrol("a", "x", "i5").unwrap();
        assert_eq!(
            generations(&db),
            [Some(2), Some(2)],
            "every assignment adds one"
        );
        db.stamp("UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z', effective_at = '2000-01-01T00:00:00Z'");
        assert_eq!(
            db.store()
                .patrol_heartbeat(Role::Primary, "a", round_saw, true)
                .unwrap(),
            0,
            "the round of the assignment that was replaced, though the host is the same"
        );
        assert_eq!(db.role("primary").unwrap().0, "2000-01-01T00:00:00Z");
        assert_eq!(db.role("primary").unwrap().1, "2000-01-01T00:00:00Z");
        // the round of the assignment that holds the role now can
        assert_eq!(
            db.store()
                .patrol_heartbeat(Role::Primary, "a", round_saw + 2, true)
                .unwrap(),
            1
        );
        assert_ne!(db.role("primary").unwrap().0, "2000-01-01T00:00:00Z");
        let bound = written(&db)
            .into_iter()
            .find(|(sql, _)| sql.starts_with("UPDATE claudecat_fleet_patrol"))
            .unwrap()
            .1;
        assert_eq!(bound, ["1", "primary", "a", "2"]);
    }

    /// The role table as `2517dd8` made it: no `generation`.
    const PATROL_TABLE_OF_2517DD8: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_patrol (role TEXT PRIMARY KEY CHECK (role IN ('primary','backup')), host TEXT NOT NULL, heartbeat_at TEXT NOT NULL, effective_at TEXT NOT NULL, assigned_by TEXT NOT NULL, assigned_at TEXT NOT NULL)";

    /// The names of the columns of the role table, read straight from SQLite.
    fn columns(db: &Sqlite) -> Vec<String> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('claudecat_fleet_patrol')")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap()
    }

    fn alters(db: &Sqlite) -> usize {
        every_statement(db)
            .iter()
            .filter(|s| s.starts_with("ALTER TABLE claudecat_fleet_patrol"))
            .count()
    }

    /// (role, generation, state) of every row, by the SELECT the patrol reads.
    fn generations(db: &Sqlite) -> Vec<(String, Option<i64>, &'static str)> {
        db.store()
            .list_patrol()
            .unwrap()
            .iter()
            .map(|r| (r.role.clone(), r.generation, r.state))
            .collect()
    }

    #[test]
    fn a_role_table_made_by_an_earlier_build_is_given_its_generation_column() {
        // the table as 2517dd8 made it, with the row its assign wrote: no generation anywhere
        let db = Sqlite::on(PATROL_TABLE_OF_2517DD8);
        db.stamp("INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at) VALUES ('primary', 'nuc', '2026-11-29T00:00:00Z', '2026-11-29T00:00:00Z', 'i5', '2026-11-29T00:00:00Z')");
        assert!(!columns(&db).contains(&"generation".to_owned()));
        // show: the row that was there is read, under the generation the column gives it
        let rows = db.store().list_patrol().unwrap();
        assert_eq!(
            (
                rows.len(),
                rows[0].state,
                rows[0].generation,
                rows[0].host.as_str()
            ),
            (1, "ok", Some(0), "nuc"),
            "{rows:?}"
        );
        assert_eq!(
            columns(&db).last().map(String::as_str),
            Some("generation"),
            "the column is the table's last"
        );
        // made sure of before anything else is asked of the table: the create, the look, the one
        // ALTER, all by the road every other statement takes
        assert_eq!(
            every_statement(&db)[..3],
            [CREATE_PATROL_SQL, GENERATION_THERE_SQL, ADD_GENERATION_SQL].map(str::to_owned)
        );
        // a round: its heartbeat is written under the generation the round read
        db.stamp("UPDATE claudecat_fleet_patrol SET effective_at = '2000-01-01T00:00:00Z'");
        assert_eq!(
            db.store()
                .patrol_heartbeat(Role::Primary, "nuc", 0, true)
                .unwrap(),
            1
        );
        assert!(db.role("primary").unwrap().3.unwrap() <= 2);
        // assign: the role that was already there counts its assignments from the 0 the column
        // gave it; the other is a new row
        db.store().assign_patrol("nuc", "gpu", "i5").unwrap();
        assert_eq!(
            generations(&db),
            [
                ("backup".to_owned(), Some(0), "ok"),
                ("primary".to_owned(), Some(1), "ok"),
            ]
        );
        assert_eq!(
            alters(&db),
            1,
            "added once, by the first command that came, and by none since"
        );
        // the table this build makes is looked at and left alone
        let fresh = Sqlite::new();
        fresh.store().list_patrol().unwrap();
        fresh.store().assign_patrol("a", "b", "i5").unwrap();
        fresh
            .store()
            .patrol_heartbeat(Role::Primary, "a", 0, false)
            .unwrap();
        let sent = every_statement(&fresh);
        assert_eq!(
            sent[..2],
            [CREATE_PATROL_SQL, GENERATION_THERE_SQL].map(str::to_owned)
        );
        assert!(!sent.iter().any(|s| s.starts_with("ALTER")), "{sent:?}");
        assert_eq!(
            generations(&fresh),
            [
                ("backup".to_owned(), Some(0), "ok"),
                ("primary".to_owned(), Some(0), "ok"),
            ]
        );
        // each command on an old table that nobody has looked at yet makes sure of it by itself
        for first in ["show", "assign", "a round's heartbeat"] {
            let db = Sqlite::on(PATROL_TABLE_OF_2517DD8);
            db.stamp("INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at) VALUES ('primary', 'nuc', '2026-11-29T00:00:00Z', '2026-11-29T00:00:00Z', 'i5', '2026-11-29T00:00:00Z')");
            match first {
                "show" => {
                    db.store().list_patrol().unwrap();
                }
                "assign" => {
                    db.store().assign_patrol("nuc", "gpu", "i5").unwrap();
                }
                _ => {
                    db.store()
                        .patrol_heartbeat(Role::Primary, "nuc", 0, true)
                        .unwrap();
                }
            }
            assert_eq!(
                (alters(&db), columns(&db).last().map(String::as_str)),
                (1, Some("generation")),
                "{first}, on a table nobody had looked at"
            );
        }
    }

    #[test]
    fn a_database_that_does_not_answer_the_look_is_asked_by_the_alter_instead() {
        // the earlier build's table: the ALTER gives it the column
        let db = Sqlite::on(PATROL_TABLE_OF_2517DD8);
        db.blind.set(true);
        db.stamp("INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at) VALUES ('backup', 'gpu', '2026-11-29T00:00:00Z', '2026-11-29T00:00:00Z', 'i5', '2026-11-29T00:00:00Z')");
        assert_eq!(generations(&db), [("backup".to_owned(), Some(0), "ok")]);
        assert!(columns(&db).contains(&"generation".to_owned()));
        // this build's table: the column is there already, and the database saying so of the ALTER
        // is the look done
        let fresh = Sqlite::new();
        fresh.blind.set(true);
        fresh.store().assign_patrol("a", "b", "i5").unwrap();
        assert_eq!(
            generations(&fresh),
            [
                ("backup".to_owned(), Some(0), "ok"),
                ("primary".to_owned(), Some(0), "ok"),
            ]
        );
        // the ALTER refused for a reason of its own: that is an error, and it says what the look
        // said too
        fresh.locked.set(true);
        let err = fresh.store().list_patrol().unwrap_err();
        assert!(
            err.contains("no such function: pragma_table_info")
                && err.contains("database is locked"),
            "{err}"
        );
        // Turso not reached at all: said at once, and not asked a second time, which would only
        // wait for its timeout once more
        let down = Sqlite::on(PATROL_TABLE_OF_2517DD8);
        down.down.set(true);
        let err = down.store().list_patrol().unwrap_err();
        assert!(err.contains("cannot reach Turso"), "{err}");
        assert_eq!((down.posts.get(), down.bodies.borrow().len()), (1, 0));
        // where the look is answered and the column is there, a table that cannot be altered is
        // no trouble
        let still = Sqlite::new();
        still.locked.set(true);
        assert!(still.store().list_patrol().unwrap().is_empty());
    }

    /// The round's clock as the test moves it: how much of the round is spent.
    #[derive(Default)]
    struct FakeClock(Cell<Duration>);

    impl Clock for FakeClock {
        fn elapsed(&self) -> Duration {
            self.0.get()
        }
    }

    /// A runner whose every run takes `step` of the round's clock, and notes what it was asked
    /// to run (the first word it was given).
    struct Slow<'a> {
        clock: &'a FakeClock,
        step: Duration,
        ran: RefCell<Vec<String>>,
    }

    impl Runner for Slow<'_> {
        fn ssh(&self, _program: &Path, argv: &[String], _timeout: Duration) -> Outcome {
            self.ran.borrow_mut().push(argv[0].clone());
            self.clock.0.set(self.clock.0.get() + self.step);
            Outcome::Exited(Some(0))
        }

        fn local(&self, program: &Path, argv: &[String], timeout: Duration) -> Outcome {
            self.ssh(program, argv, timeout)
        }
    }

    #[test]
    fn once_the_round_s_budget_is_spent_no_host_is_started_and_the_rest_are_skipped_as_an_error() {
        let target = |host: &str, call: Result<Call, String>| Target {
            host: host.into(),
            call,
        };
        let remote = |host: &str| target(host, Ok(Call::Ssh(vec![format!("@{host}")])));
        let round =
            |targets: Vec<Target>, budget: Duration, step: Duration, past: Vec<HostHistory>| {
                let clock = FakeClock::default();
                let slow = Slow {
                    clock: &clock,
                    step,
                    ran: RefCell::new(Vec::new()),
                };
                let done = run_round(&RoundEnv {
                    targets,
                    previous: past,
                    runner: &slow,
                    ssh: PathBuf::from("ssh"),
                    claudecat: Ok(PathBuf::from("/here/claudecat")),
                    timeout: Duration::from_secs(1),
                    clock: &clock,
                    budget,
                });
                (done, slow.ran.into_inner())
            };
        let said = |done: &Round, host: &str| {
            done.hosts
                .iter()
                .find(|h| h.host == host)
                .cloned()
                .unwrap_or_else(|| panic!("{host} was not reported: {:?}", done.hosts))
        };
        let five = || ["a", "b", "c", "d", "e"].into_iter().map(remote).collect();
        let abc = || ["@a", "@b", "@c"].map(String::from);

        // every host takes 7 s of a round with 20 s to spend: a, b and c are started, and d
        // would be at 21 s
        let (done, ran) = round(
            five(),
            Duration::from_secs(20),
            Duration::from_secs(7),
            vec![],
        );
        assert_eq!(ran, abc(), "what was started");
        for host in ["d", "e"] {
            assert_eq!(
                (
                    said(&done, host).result.as_str(),
                    said(&done, host).reason.as_str()
                ),
                (SKIPPED, BUDGET_SPENT),
                "{host}"
            );
        }
        assert_eq!(
            (
                said(&done, "c").result.as_str(),
                said(&done, "d").consecutive,
                done.reached,
                exit_code(None, &done.hosts)
            ),
            (OK, 1, true, 1),
            "what ran is well, and the round is an error all the same"
        );
        // spent to the last second is spent: nothing starts at exactly the budget
        let (done, ran) = round(
            five(),
            Duration::from_secs(21),
            Duration::from_secs(7),
            vec![],
        );
        assert_eq!(ran, abc());
        assert_eq!(said(&done, "d").result, SKIPPED);
        // a millisecond more, and d is started
        let (done, ran) = round(
            five(),
            Duration::from_millis(21_001),
            Duration::from_secs(7),
            vec![],
        );
        assert_eq!(ran.len(), 4);
        assert_eq!(
            (
                said(&done, "d").result.as_str(),
                said(&done, "e").result.as_str()
            ),
            (OK, SKIPPED)
        );
        // a round that fits its budget starts everything, and is no error
        let (done, ran) = round(five(), ROUND_BUDGET, Duration::from_secs(7), vec![]);
        assert_eq!((ran.len(), exit_code(None, &done.hosts)), (5, 0));
        // rounds skipped in a row are counted like any other result
        let (done, ran) = round(
            vec![remote("d")],
            Duration::ZERO,
            Duration::from_secs(7),
            vec![HostHistory {
                host: "d".into(),
                result: SKIPPED.into(),
                consecutive: 4,
                ssh_down: 0,
            }],
        );
        assert!(ran.is_empty());
        assert_eq!(
            (
                said(&done, "d").result.as_str(),
                said(&done, "d").consecutive
            ),
            (SKIPPED, 5)
        );
        // what runs on this machine is under the same budget: it takes the whole round
        let (done, ran) = round(
            vec![target("me", Ok(Call::Local)), remote("nuc")],
            Duration::from_secs(7),
            Duration::from_secs(7),
            vec![],
        );
        assert_eq!(ran, ["fleet".to_owned()]);
        assert_eq!(
            (
                said(&done, "me").result.as_str(),
                said(&done, "nuc").result.as_str()
            ),
            (OK, SKIPPED)
        );
        // a row that cannot be used is said so, with a budget or none: nothing is started for it
        // either way
        let (done, ran) = round(
            vec![
                target(
                    "bad",
                    Err("invalid ssh row: it is not `user@host[:port]`".to_owned()),
                ),
                remote("e"),
            ],
            Duration::ZERO,
            Duration::from_secs(7),
            vec![],
        );
        assert!(ran.is_empty());
        assert_eq!(
            (
                said(&done, "bad").result.as_str(),
                said(&done, "e").result.as_str()
            ),
            (INVALID, SKIPPED)
        );
    }

    /// A silent host is in the round's result as `silent`, is never started (no ssh), counts
    /// its rounds of silence like any other result, and is no error: the round exits 0.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_silent_host_is_not_started_and_the_round_is_no_error() {
        let now = parse_rfc3339_utc("2026-11-20T10:11:12Z").unwrap();
        let enabled: Vec<String> = ["fresh", "old"].iter().map(|h| (*h).to_owned()).collect();
        let hosts = vec![
            host_row("fresh", "u@fresh", true),
            host_row("old", "u@old", true),
        ];
        let snapshots = vec![
            snapshot_row("fresh", "2026-11-20T10:11:12Z", "linux"),
            snapshot_row("old", "2026-11-15T10:11:12Z", "linux"),
        ];
        let targets = plan(&enabled, &hosts, "me", &snapshots, now, SILENT_DAYS_DEFAULT);
        let tape = Tape::default();
        let done = run_round(&RoundEnv {
            targets,
            previous: vec![HostHistory {
                host: "old".into(),
                result: SILENT.into(),
                consecutive: 2,
                ssh_down: 0,
            }],
            runner: &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            ssh: PathBuf::from("ssh"),
            claudecat: Ok(PathBuf::from("/here/claudecat")),
            timeout: Duration::from_secs(1),
            clock: &FakeClock::default(),
            budget: ROUND_BUDGET,
        });
        // only the fresh host was reached, over ssh; nothing was started for `old`
        let ran = tape.0.borrow();
        assert_eq!(ran.len(), 1, "{ran:?}");
        assert_eq!(ran[0].0, "ssh");
        assert!(
            ran[0].1.contains(&"u@fresh".to_owned()),
            "the fresh host: {:?}",
            ran[0].1
        );
        let said = |host: &str| {
            done.hosts
                .iter()
                .find(|h| h.host == host)
                .unwrap_or_else(|| panic!("{host} was not reported: {:?}", done.hosts))
        };
        assert_eq!(said("fresh").result, OK);
        assert_eq!(
            (
                said("old").result.as_str(),
                said("old").reason.as_str(),
                said("old").consecutive
            ),
            (
                SILENT,
                "no report for 5 d: not patrolled until it reports again \
                 (CLAUDECAT_PATROL_SILENT_DAYS=2)",
                3
            )
        );
        assert!(done.reached, "the fresh host answered");
        assert!(!is_error(SILENT, said("old").consecutive));
        assert_eq!(exit_code(None, &done.hosts), 0, "silent is not an error");
    }

    /// A round is effective when it reached a remote (as before), and also when it attempted
    /// no remote at all (this machine and silent hosts only, or no hosts at all): there was
    /// nothing more for it to reach, so the backup must not take over for it. A remote that
    /// was attempted and not reached (ssh 255 here) keeps the round not effective.
    #[test]
    fn a_round_with_no_remote_attempted_is_effective_but_one_that_tried_and_failed_is_not() {
        let target = |host: &str, call: Result<Call, String>| Target {
            host: host.into(),
            call,
        };
        let silent = |host: &str| {
            target(
                host,
                Ok(Call::Silent(
                    "no report: not patrolled until it reports again \
                     (CLAUDECAT_PATROL_SILENT_DAYS=2)"
                        .into(),
                )),
            )
        };
        let me = || target("me", Ok(Call::Local));
        let nuc = || target("nuc", Ok(Call::Ssh(vec!["nuc.local".to_owned()])));
        let run = |targets: Vec<Target>, ends: &[(&str, Outcome)]| {
            let tape = Tape::default();
            let fake = Fake::new(&tape, Outcome::Exited(Some(0)), ends);
            let done = run_round(&RoundEnv {
                targets,
                previous: vec![],
                runner: &fake,
                ssh: PathBuf::from("ssh"),
                claudecat: Ok(PathBuf::from("/here/claudecat")),
                timeout: Duration::from_secs(1),
                clock: &FakeClock::default(),
                budget: ROUND_BUDGET,
            });
            let ran = tape.0.borrow().clone();
            (done, ran)
        };
        // The heartbeat a round ends with, as `patrol` writes it: the effective flag in
        // `written`, and where `effective_at` was left.
        let db = Sqlite::new();
        db.store().assign_patrol("nuc", "gpu", "i5").unwrap();
        let heartbeat = |done: &Round| {
            db.stamp(
                "UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z', \
                 effective_at = '2000-01-01T00:00:00Z'",
            );
            let effective = done.reached || !done.attempted_remote;
            write_heartbeat(&db.store(), Role::Primary, "nuc", 0, effective).unwrap();
            let bound = written(&db)
                .into_iter()
                .find(|(sql, _)| sql.starts_with("UPDATE claudecat_fleet_patrol"))
                .unwrap()
                .1;
            (effective, bound[0].clone(), db.role("primary").unwrap().1)
        };

        // This machine and silent remotes only: nothing was attempted, so the round is
        // effective though it reached no remote, and the heartbeat says 1.
        let (done, ran) = run(vec![me(), silent("old")], &[]);
        assert_eq!(ran.len(), 1, "only this machine ran: {ran:?}");
        assert!(!done.reached && !done.attempted_remote, "{done:?}");
        let (effective, bound, at) = heartbeat(&done);
        assert!(
            effective && bound == "1" && at != "2000-01-01T00:00:00Z",
            "effective {effective}, bound {bound}, effective_at {at}"
        );
        // No hosts at all: no remote was attempted either.
        let (done, _) = run(vec![], &[]);
        assert!(!done.reached && !done.attempted_remote, "{done:?}");
        assert!(done.reached || !done.attempted_remote);

        // A silent remote and one ssh could not reach (255): a remote was attempted and
        // reached none, so the round is not effective and the heartbeat says 0.
        let (done, _) = run(
            vec![me(), silent("old"), nuc()],
            &[("nuc.local", Outcome::Exited(Some(255)))],
        );
        assert!(!done.reached && done.attempted_remote, "{done:?}");
        assert_eq!(
            heartbeat(&done),
            (false, "0".to_owned(), "2000-01-01T00:00:00Z".to_owned())
        );

        // A reached remote is effective as before.
        let (done, _) = run(vec![me(), nuc()], &[]);
        assert!(done.reached && done.attempted_remote, "{done:?}");
        let (effective, bound, at) = heartbeat(&done);
        assert!(
            effective && bound == "1" && at != "2000-01-01T00:00:00Z",
            "effective {effective}, bound {bound}, effective_at {at}"
        );
    }

    /// A silent host is `silent` by design, before the budget is ever asked: with the
    /// round's budget already spent it stays `silent`, not `skipped`.
    #[test]
    fn a_silent_host_stays_silent_not_skipped_when_the_budget_is_spent() {
        let tape = Tape::default();
        let clock = FakeClock(Cell::new(Duration::from_secs(10)));
        let done = run_round(&RoundEnv {
            targets: vec![
                Target {
                    host: "old".into(),
                    call: Ok(Call::Silent(
                        "no report: not patrolled until it reports again \
                         (CLAUDECAT_PATROL_SILENT_DAYS=2)"
                            .into(),
                    )),
                },
                Target {
                    host: "nuc".into(),
                    call: Ok(Call::Ssh(vec!["nuc.local".to_owned()])),
                },
            ],
            previous: vec![],
            runner: &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            ssh: PathBuf::from("ssh"),
            claudecat: Ok(PathBuf::from("/here/claudecat")),
            timeout: Duration::from_secs(1),
            clock: &clock,
            budget: Duration::from_secs(1),
        });
        assert!(tape.0.borrow().is_empty(), "nothing was started");
        let said = |host: &str| {
            done.hosts
                .iter()
                .find(|h| h.host == host)
                .unwrap_or_else(|| panic!("{host} was not reported: {:?}", done.hosts))
        };
        assert_eq!(
            (said("old").result.as_str(), said("old").reason.as_str()),
            (
                SILENT,
                "no report: not patrolled until it reports again \
                 (CLAUDECAT_PATROL_SILENT_DAYS=2)"
            )
        );
        assert_eq!(
            (said("nuc").result.as_str(), said("nuc").reason.as_str()),
            (SKIPPED, BUDGET_SPENT),
            "a remote past the budget was attempted and not reached"
        );
        assert!(done.attempted_remote, "{done:?}");
        assert!(!done.reached && done.attempted_remote, "{done:?}");
    }

    /// The push at the end of the round asks exactly the usable hosts table rows this
    /// round did not reach: a macOS host, a silent one and a disabled-only one alike;
    /// never this machine, never one ensure reached, never one whose ssh just failed,
    /// and never a row that cannot be used (which is logged instead).
    #[test]
    fn only_the_unreached_usable_hosts_are_asked_to_push() {
        assert_eq!(
            PUSH_COMMAND,
            r#"sh -c "exec \"$HOME/.cargo/bin/claudecat\" fleet push""#
        );
        let hosts = vec![
            host_row("me", "u@me", true),
            host_row("reached", "u@reached:2222", true),
            host_row("failed", "u@failed", true),
            host_row("timedout", "u@timedout", true),
            host_row("mac", "u@mac", true),
            host_row("silent", "u@silent", true),
            host_row("disabled", "u@disabled", true),
            host_row("badrow", "-oProxyCommand=touch x@y", false),
            host_row("badssh", "-oProxyCommand=touch x@y", true),
            host_row("mac", "u@mac", true),
        ];
        let mut round = Round {
            reached: true,
            attempted_remote: true,
            reached_hosts: vec!["reached".into()],
            ssh_failed_hosts: vec!["failed".into(), "timedout".into()],
            ..Round::default()
        };
        round.hosts.push(HostResult {
            host: "silent".into(),
            result: SILENT.into(),
            reason: "no report for 5 d".into(),
            consecutive: 3,
        });
        let plan = plan_push(&hosts, "me", &round);
        assert!(!plan.budget_spent);
        let asked: Vec<(&str, Vec<String>)> = plan
            .calls
            .iter()
            .map(|c| (c.host.as_str(), c.argv.clone()))
            .collect();
        assert_eq!(
            asked,
            [
                (
                    "mac",
                    ssh_argv("u@mac", PUSH_COMMAND).unwrap()
                ),
                (
                    "silent",
                    ssh_argv("u@silent", PUSH_COMMAND).unwrap()
                ),
                (
                    "disabled",
                    ssh_argv("u@disabled", PUSH_COMMAND).unwrap()
                ),
            ],
            "macOS, silent and disabled-only are asked; me, reached, just-failed and\n             unusable rows are not, and a repeated row is asked once: {plan:?}"
        );
        // the exact argv: the ssh options, the port only when there is one, `--`, the
        // destination once, and the fixed push command (nothing from Turso in it)
        let reached_argv = ssh_argv("u@reached:2222", PUSH_COMMAND).unwrap();
        assert_eq!(
            reached_argv,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=4",
                "-p",
                "2222",
                "--",
                "u@reached",
                PUSH_COMMAND,
            ]
            .map(String::from)
        );
        assert_eq!(plan.unusable.len(), 2, "{plan:?}");
        assert!(
            plan.unusable[0].contains("badrow")
                && plan.unusable[0].contains("not asked to push")
                && plan.unusable[0].contains("invalid ssh row"),
            "{:?}",
            plan.unusable
        );
        assert!(
            plan.unusable[1].contains("badssh") && plan.unusable[1].contains("not asked to push"),
            "{:?}",
            plan.unusable
        );
    }

    /// A round that ran out of budget (`SKIPPED` hosts) asks nobody to push afterwards,
    /// and says so when it is asked; the push, sleep and dispatch steps together stay inside
    /// the round's margin.
    #[test]
    fn a_round_out_of_budget_asks_no_host_to_push() {
        assert!(
            PUSH_TIMEOUT
                >= crate::fleet_tools::LOGIN_PROBE_BUDGET
                    + Duration::from_secs(crate::fleet_cmd::DEFAULT_TIMEOUT_SECS + 10),
            "a push that asks wrangler first still ends in time: {PUSH_TIMEOUT:?}"
        );
        assert!(
            PUSH_TIMEOUT
                + sleep_post_outer_timeout(SLEEP_POST_BUDGET)
                + crate::fleet_dispatch::BUDGET
                < ROUND_MARGIN,
            "push, sleep posting and dispatch checks must fit the round margin"
        );
        let hosts = vec![host_row("mac", "u@mac", true)];
        let mut round = Round::default();
        round.hosts.push(HostResult {
            host: "nuc".into(),
            result: SKIPPED.into(),
            reason: BUDGET_SPENT.into(),
            consecutive: 1,
        });
        let plan = plan_push(&hosts, "me", &round);
        assert!(plan.budget_spent && plan.calls.is_empty(), "{plan:?}");
        let tape = Tape::default();
        ask_unreached_to_push(
            &Fake::new(&tape, Outcome::Exited(Some(0)), &[]),
            Path::new("ssh"),
            &plan,
            PUSH_TIMEOUT,
        );
        assert!(tape.0.borrow().is_empty(), "nothing was started");
    }

    /// A failed push is one log line for its host and changes nothing of the round:
    /// results, reason-bearing counts, exit code, `reached` and `attempted_remote` are
    /// byte for byte what the ensures made them.
    #[test]
    fn a_failed_push_is_one_line_and_changes_nothing_of_the_round() {
        assert_eq!(
            push_failure_line("mac", &Outcome::Exited(Some(0)), PUSH_TIMEOUT),
            None
        );
        assert_eq!(
            push_failure_line("mac", &Outcome::Exited(Some(255)), PUSH_TIMEOUT).unwrap(),
            "fleet patrol: mac: asking it to push failed: ssh exited 255"
        );
        assert_eq!(
            push_failure_line("mac", &Outcome::TimedOut, PUSH_TIMEOUT).unwrap(),
            "fleet patrol: mac: asking it to push failed: ssh did not end within 75 s and was killed"
        );
        assert_eq!(
            push_failure_line("mac", &Outcome::Exited(None), PUSH_TIMEOUT).unwrap(),
            "fleet patrol: mac: asking it to push failed: ssh was killed by a signal"
        );
        assert_eq!(
            push_failure_line(
                "mac",
                &Outcome::NotRun("cannot start `ssh`: x".into()),
                PUSH_TIMEOUT
            )
            .unwrap(),
            "fleet patrol: mac: asking it to push failed: cannot start `ssh`: x"
        );
        let hosts = vec![
            host_row("okhost", "u@okhost", true),
            host_row("badhost", "u@badhost", true),
        ];
        let mut round = Round {
            reached: true,
            attempted_remote: true,
            reached_hosts: vec!["nuc".into()],
            ..Round::default()
        };
        round.hosts.push(HostResult {
            host: "nuc".into(),
            result: OK.into(),
            reason: "ensure answered exit 0".into(),
            consecutive: 2,
        });
        let before = (
            round.hosts.clone(),
            round.reached,
            round.attempted_remote,
            exit_code(None, &round.hosts),
        );
        let plan = plan_push(&hosts, "me", &round);
        assert_eq!(plan.calls.len(), 2, "{plan:?}");
        let tape = Tape::default();
        let fake = Fake::new(
            &tape,
            Outcome::Exited(Some(0)),
            &[("u@badhost", Outcome::Exited(Some(255)))],
        );
        let probes = ask_unreached_to_push(&fake, Path::new("ssh"), &plan, PUSH_TIMEOUT);
        assert_eq!(probes.len(), 2);
        assert!(probes[0].up);
        assert!(!probes[1].up);
        // both were asked, by ssh with the push argv, and nothing else was run
        assert_eq!(
            tape.0.borrow().clone(),
            [
                (
                    "ssh".to_owned(),
                    ssh_argv("u@okhost", PUSH_COMMAND).unwrap()
                ),
                (
                    "ssh".to_owned(),
                    ssh_argv("u@badhost", PUSH_COMMAND).unwrap()
                ),
            ]
        );
        assert_eq!(
            (
                round.hosts.clone(),
                round.reached,
                round.attempted_remote,
                exit_code(None, &round.hosts)
            ),
            before,
            "the failed push changed no result, count, exit code, reached or attempted"
        );
    }

    /// On the machine's own runner the asked hosts run at the same time, proved by a
    /// meeting and not by comparing durations: each child writes its mark and waits
    /// until it sees the other's, then ends; one after another the first could never
    /// meet (the second is not started) and is killed at the limit instead. Several
    /// hanging children then all end at one limit, none of them (nor the process each
    /// started) left behind.
    #[test]
    fn asked_hosts_run_at_the_same_time_and_are_killed_at_one_limit() {
        let dir = tempfile::tempdir().unwrap();
        // the meeting: $1 own mark, $2 the other's, $3 where the meeting is left. The
        // wait is bounded and generous (200 tries), but the limit matters: the two meet
        // at once when they run together and both end well within it.
        let meets = program(
            dir.path(),
            "meets",
            ": > \"$1\"\ni=0\nwhile [ ! -e \"$2\" ]; do\n\
             i=$((i + 1)); [ \"$i\" -gt 200 ] && exit 7\n\
             sleep 0.1 2>/dev/null || sleep 1\ndone\n: > \"$3\"",
        );
        let (mark_a, mark_b) = (dir.path().join("mark-a"), dir.path().join("mark-b"));
        let (met_a, met_b) = (dir.path().join("met-a"), dir.path().join("met-b"));
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let calls = vec![
            vec![text(&mark_a), text(&mark_b), text(&met_a)],
            vec![text(&mark_b), text(&mark_a), text(&met_b)],
        ];
        let outcomes = SystemRunner.ssh_many(&meets, &calls, Duration::from_secs(20));
        assert_eq!(
            outcomes,
            vec![Outcome::Exited(Some(0)), Outcome::Exited(Some(0))],
            "the two children met and ended: {outcomes:?}"
        );
        for met in [&met_a, &met_b] {
            assert!(
                met.exists(),
                "no meeting was left at {met:?}: the children did not run at the same time"
            );
        }
        let lingers = program(
            dir.path(),
            "lingers-many",
            "sleep 40 &\nprintf '%s %s' \"$$\" \"$!\" > \"$1\"\nwait",
        );
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();
        for i in 0..3 {
            let file = dir.path().join(format!("pids{i}"));
            files.push(file.clone());
            calls.push(vec![file.to_string_lossy().into_owned()]);
        }
        // generous for a slow first start (macOS scans a new program): what is proved
        // here is that every child is killed at the one limit, and `gone` below that
        // none of them is left; that they ran together the meeting above proved. A
        // child may still not have started within the first limit on a busy machine:
        // the time is given again, longer, until every child has started and written
        // its pids, as in `a_child_past_its_timeout_is_killed_with_its_process_group`.
        // Each attempt past its limit kills every child and its group.
        let mut outcomes = Vec::new();
        for secs in [5, 20] {
            for file in &files {
                let _ = std::fs::remove_file(file);
            }
            outcomes = SystemRunner.ssh_many(&lingers, &calls, Duration::from_secs(secs));
            if files.iter().all(|f| {
                std::fs::read_to_string(f).is_ok_and(|s| s.split_whitespace().count() == 2)
            }) {
                break;
            }
        }
        assert_eq!(outcomes, vec![Outcome::TimedOut; 3], "{outcomes:?}");
        let mut all: Vec<u32> = Vec::new();
        let mut guards: Vec<KillGroup> = Vec::new();
        for file in &files {
            let said = std::fs::read_to_string(file)
                .unwrap_or_else(|e| panic!("{file:?} could not be read: {e}"));
            let own: Vec<u32> = said
                .split(' ')
                .map(|p| p.trim().parse().expect("a pid the child wrote"))
                .collect();
            guards.push(KillGroup(own[0]));
            all.extend(own);
        }
        if let Err(seen) = gone(&all) {
            panic!("a child past the limit was left running: {seen}");
        }
        // gone: these ids may be another group's from here on, and are not to be killed
        guards.into_iter().for_each(std::mem::forget);
    }

    /// What says the key is there, as a shell would read the line: one table for this machine's
    /// look and for the far side's.
    const KEY_THERE: [&str; 17] = [
        "AI_BOARD_KEY=x",
        "export AI_BOARD_KEY=x",
        "export  AI_BOARD_KEY=x",
        "export\tAI_BOARD_KEY=x",
        "   AI_BOARD_KEY=x",
        "\tAI_BOARD_KEY=x",
        " \t export \t AI_BOARD_KEY=x",
        "AI_BOARD_KEY=\"x\"",
        "AI_BOARD_KEY='x'",
        "export AI_BOARD_KEY=\"x\"  ",
        "AI_BOARD_KEY=\" x \"",
        "AI_BOARD_KEY='  x'",
        "AI_BOARD_KEY=\"x\" # set by hand",
        "AI_BOARD_KEY=x\r",
        "AI_BOARD_KEY=\"'q'\"",
        "AI_BOARD_KEY=\"x",
        "AI_BOARD_KEY=a\"b'c",
    ];
    /// What is no key: nothing behind the `=`, a pair of quotes around nothing or around blanks,
    /// a blank before the value (a shell reads `KEY= x` as an empty key, then a command), a
    /// commented line, or another name.
    const KEY_ABSENT: [&str; 18] = [
        "AI_BOARD_KEY=",
        "AI_BOARD_KEY=\"\"",
        "AI_BOARD_KEY=''",
        "export AI_BOARD_KEY=\"\"",
        "export AI_BOARD_KEY=''",
        "AI_BOARD_KEY=   ",
        "AI_BOARD_KEY=\"   \"",
        "AI_BOARD_KEY=' '",
        "AI_BOARD_KEY= x",
        "AI_BOARD_KEY=\tx",
        "# AI_BOARD_KEY=x",
        "  # export AI_BOARD_KEY=x",
        "exportAI_BOARD_KEY=x",
        "AI_BOARD_KEY_X=x",
        "XAI_BOARD_KEY=x",
        "AI_BOARD_KEY=\"",
        "AI_BOARD_KEY='",
        "alias AI_BOARD_KEY=x",
    ];

    #[test]
    fn the_key_is_read_by_one_rule_here_and_on_the_far_side_by_sh_and_by_zsh() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".config/systemd/user")).unwrap();
        std::fs::write(
            home.path().join(".config/systemd/user").join(NOTIFY_UNIT),
            "[Service]\n",
        )
        .unwrap();
        let secrets = home.path().join(".secrets");
        // the login shells of the fleet are zsh: the constant is run by it too, where it is
        // installed; elsewhere that part is skipped
        let zsh = std::process::Command::new("zsh")
            .arg("--version")
            .env("ZDOTDIR", home.path())
            .output()
            .is_ok_and(|o| o.status.success());
        println!(
            "zsh -c: {}",
            if zsh {
                "the readiness constant is run by it"
            } else {
                "SKIP: zsh is not installed"
            }
        );
        let shells: Vec<&str> = ["sh", "zsh"]
            .into_iter()
            .filter(|s| *s == "sh" || zsh)
            .collect();
        assert!(!shells.is_empty());
        let far_side = |secrets: &Path, there: bool| {
            for shell in &shells {
                let out = std::process::Command::new(shell)
                    .args(["-c", READY_COMMAND])
                    .env("HOME", home.path())
                    .env("ZDOTDIR", home.path())
                    .output()
                    .unwrap();
                let printed = format!("{}{}", text_of(&out.stdout), text_of(&out.stderr));
                assert_eq!(
                    out.status.code(),
                    Some(if there { 0 } else { READY_KEY_MISSING }),
                    "by {shell}: {:?}",
                    std::fs::read_to_string(secrets).unwrap()
                );
                assert!(
                    printed.is_empty(),
                    "by {shell}: the status is all it says: {printed:?}"
                );
            }
        };
        for (text, there) in KEY_THERE
            .iter()
            .map(|l| (*l, true))
            .chain(KEY_ABSENT.iter().map(|l| (*l, false)))
        {
            std::fs::write(&secrets, format!("{text}\n")).unwrap();
            assert_eq!(
                secret_present(&secrets, SECRET_KEY),
                Ok(there),
                "here: {text:?}"
            );
            far_side(&secrets, there);
        }
        // the file as it lies: other lines around the one that counts
        for (file, there) in [
            ("OTHER=1\n# a comment\n", false),
            ("OTHER=1\n\texport AI_BOARD_KEY=x\nMORE='y'\n", true),
            ("export AI_BOARD_KEY=\"\"\nAI_BOARD_KEY_X=1\n", false),
            ("# AI_BOARD_KEY=x\nAI_BOARD_KEY='x'\n", true),
        ] {
            std::fs::write(&secrets, file).unwrap();
            assert_eq!(
                secret_present(&secrets, SECRET_KEY),
                Ok(there),
                "here: {file:?}"
            );
            far_side(&secrets, there);
        }
    }

    fn text_of(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    #[test]
    fn the_far_side_is_asked_by_the_rule_this_machine_reads() {
        // The login shell there reads `READY_COMMAND` and hands the sh it starts its script; that
        // reads the script and hands `grep -E` its expression. Both undone, the expression is
        // `KEY_LINE`, the one this machine reads with the `regex` crate.
        let script = READY_COMMAND
            .strip_prefix("sh -c '")
            .and_then(|c| c.strip_suffix('\''))
            .expect("not `sh -c '...'`")
            .replace("'\\''", "'");
        let asked = script
            .split("grep -qE \"")
            .nth(1)
            .and_then(|r| r.split("\" \"$HOME/.secrets\"").next())
            .expect("no grep of ~/.secrets")
            .replace("\\\"", "\"");
        assert_eq!(asked, KEY_LINE.replace("{}", SECRET_KEY));
        assert!(!asked.contains('\\'), "{asked}");
        // an ERE for any POSIX grep: never -P, and never a line printed
        assert!(
            script.contains("grep -qE \"") && !script.contains("-P"),
            "{script}"
        );
        assert!(
            script.contains("\"$HOME/.secrets\" 2>/dev/null"),
            "{script}"
        );
    }

    #[test]
    fn a_directory_the_patrol_makes_is_this_user_s_alone_from_the_moment_it_is_made() {
        let root = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // not there yet, nor its parents: every directory made is 0700 as it is made, whatever
        // the umask allows
        let fresh = root.path().join("not/yet/there/data");
        make_private_dir(&fresh).unwrap();
        for made in ["not", "not/yet", "not/yet/there", "not/yet/there/data"] {
            assert_eq!(mode(&root.path().join(made)), 0o700, "{made}");
        }
        // again: nothing changes
        make_private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        // a directory that is there already is left as it is
        let open = root.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        make_private_dir(&open).unwrap();
        assert_eq!(mode(&open), 0o755);
        // a file where the directory should be: said, and not replaced
        let file = root.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(make_private_dir(&file).is_err());
        assert!(file.is_file());
    }

    /// Every line of a directive of an `ini` block, with the section it is in.
    fn ini_lines(block: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut section = String::new();
        for line in block.lines() {
            let line = line.trim();
            if line.starts_with('[') && line.ends_with(']') {
                section = line.to_owned();
            } else if line.contains('=') && !line.starts_with('#') {
                out.push((section.clone(), line.to_owned()));
            }
        }
        out
    }

    /// Every line of a directive of the `ini` blocks of `doc`, with the section it is in.
    fn ini_blocks(doc: &str) -> Vec<(String, String)> {
        doc.split("```ini\n")
            .skip(1)
            .flat_map(|rest| ini_lines(rest.split("```").next().unwrap_or("")))
            .collect()
    }

    /// The same of the one `ini` block of `doc` that begins with `first`; none without such a block.
    fn ini_block(doc: &str, first: &str) -> Vec<(String, String)> {
        doc.split("```ini\n")
            .skip(1)
            .find_map(|rest| {
                let block = rest.split("```").next()?;
                (block.lines().next()? == first).then(|| ini_lines(block))
            })
            .unwrap_or_default()
    }

    /// A duration as systemd writes it in a unit: whole hours and minutes.
    fn as_systemd_writes(d: Duration) -> String {
        let secs = d.as_secs();
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }

    #[test]
    fn the_unit_templates_of_the_readme_put_each_directive_in_the_section_systemd_reads_it() {
        let readme =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).unwrap();
        // where systemd reads each directive of the templates; elsewhere it is ignored, and
        // `systemd-analyze verify` does not say so
        let home_of = [
            ("OnFailure", "[Unit]"),
            ("Description", "[Unit]"),
            ("Type", "[Service]"),
            ("ExecStart", "[Service]"),
            ("WantedBy", "[Install]"),
            ("OnBootSec", "[Timer]"),
            ("OnUnitActiveSec", "[Timer]"),
            ("AccuracySec", "[Timer]"),
            ("TimeoutStartSec", "[Service]"),
            ("SuccessExitStatus", "[Service]"),
        ];
        let lines = ini_blocks(&readme);
        assert!(
            lines.len() >= 16,
            "the templates are not where the test looks"
        );
        let mut seen = vec![0; home_of.len()];
        for (section, line) in &lines {
            let key = line.split('=').next().unwrap_or("").trim();
            if let Some((i, (_, home))) = home_of.iter().enumerate().find(|(_, (k, _))| *k == key) {
                seen[i] += 1;
                assert_eq!(section, home, "{line} is in {section}, not {home}");
            }
        }
        assert!(
            seen.iter().all(|n| *n > 0),
            "a directive of the templates is gone, so its section is no longer looked at: {seen:?}"
        );
        // The patrol service runs a whole round, host after host. Without a timeout of its own the
        // unit has systemd's default (90 s), and a longer round is killed before it writes what it
        // came to. Its timeout is the round's budget, then the whole timeout of the last host
        // (started just before the budget was spent), then a margin to write: `UNIT_TIMEOUT`.
        let mut service = ini_block(
            &readme,
            "# ~/.config/systemd/user/claudecat-fleet-patrol.service",
        );
        service.retain(|(_, line)| line.starts_with("TimeoutStartSec="));
        assert_eq!(
            service,
            [(
                "[Service]".to_owned(),
                format!("TimeoutStartSec={}", as_systemd_writes(UNIT_TIMEOUT))
            )],
            "the patrol service's own timeout, where systemd reads it"
        );
        assert!(
            UNIT_TIMEOUT >= ROUND_BUDGET + HOST_TIMEOUT + Duration::from_secs(60)
                && UNIT_TIMEOUT <= ROUND_BUDGET + HOST_TIMEOUT + Duration::from_secs(15 * 60),
            "the budget, the last host's timeout, and a margin of a minute to a quarter of an hour: {UNIT_TIMEOUT:?}"
        );
    }
}
