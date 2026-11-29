//! `claudecat fleet patrol` (design 3.3, 5.1-5.3): who patrols the fleet (the primary and the
//! backup, kept in `claudecat_fleet_patrol` on Turso's clock), the round itself (every host with
//! an enabled session row has `fleet ensure` run on it: on this machine directly, elsewhere over
//! ssh), the result file the notifier reads, and the checks `assign` makes before it writes.
//! Everything that starts a process is behind `Runner`; nothing here calls a notifier.
use crate::fleet_cmd::{fail, home, host_arg, open_store, with_store};
use crate::fleet_sessions::{check_key, check_ssh, printable, split_ssh, ListedHost};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use crate::fleet_view::align;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write;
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
/// The end of a round of the machine that holds `role`. Args: 1 when this round reached a remote
/// host (then `effective_at` moves too), the role, the host, the generation the round began
/// under. A machine that was replaced in its role meanwhile, or replaced and given the role back
/// as a new assignment, matches no row and refreshes nothing. No time is bound.
pub const HEARTBEAT_SQL: &str = "UPDATE claudecat_fleet_patrol SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%SZ','now'), effective_at = CASE WHEN ? = 1 THEN strftime('%Y-%m-%dT%H:%M:%SZ','now') ELSE effective_at END WHERE role = ? AND host = ? AND generation = ?";
/// The hosts that have something to patrol: at least one enabled session row.
pub const SELECT_ENABLED_HOSTS_SQL: &str =
    "SELECT DISTINCT host FROM claudecat_fleet_sessions_v2 WHERE enabled = 1 ORDER BY host";

/// Written at the end of every round that ran (5.2 step 4), for the notifier: in the data dir.
pub const RESULT_FILE: &str = "fleet-patrol-result.json";
/// A heartbeat or an effective round older than this means the role's machine is stalled.
pub const STALE_AFTER_SECS: i64 = 30 * 60;
/// The reason of the round in which the backup takes over.
pub const TAKEOVER: &str = "primary 停擺";
/// What runs on every other host. A constant: no value from Turso is in it (4.5). `sh -c`
/// because the login shells are zsh, which expands `=name`.
pub const REMOTE_COMMAND: &str = "sh -c \"exec \\\"$HOME/.cargo/bin/claudecat\\\" fleet ensure\"";
/// The most one host may take; past it the child and its process group are killed.
pub const HOST_TIMEOUT: Duration = Duration::from_secs(600);
/// The unit the patrol timer hands its failures to (5.3); its file is what `check` looks for.
pub const NOTIFY_UNIT: &str = "claudecat-fleet-patrol-notify.service";
/// What the notifier needs in `~/.secrets`; only whether it is there is ever told.
pub const SECRET_KEY: &str = "AI_BOARD_KEY";
/// What `check` runs on every other host: one constant, by the patrol's own road and runner (4.5:
/// nothing from Turso is in it), wrapped for the login shells that are zsh. Its status is all
/// that is read, and the far side prints nothing: 0 the machine can notify, 10 the notification
/// unit's file is not there, 11 the key is not in `~/.secrets` there. The key's value is never
/// printed, and what the far side prints is dropped (`Runner::ssh`).
pub const READY_COMMAND: &str = "sh -c 'test -f \"$HOME/.config/systemd/user/claudecat-fleet-patrol-notify.service\" || exit 10; grep -qE \"^(export )?AI_BOARD_KEY=.\" \"$HOME/.secrets\" 2>/dev/null || exit 11; exit 0'";
/// Status of the readiness check (`READY_COMMAND`): the notification unit's file is not there.
pub const READY_UNIT_MISSING: i32 = 10;
/// Status of the readiness check: the key is not in `~/.secrets` there. The line may read
/// `export AI_BOARD_KEY=…` or `AI_BOARD_KEY=…`, as `secret_present` reads this machine's.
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
                })
                .collect(),
        }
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
}

pub struct RoundEnv<'a> {
    pub targets: Vec<Target>,
    /// The hosts as the last round that ran left them: where the consecutive counts come from.
    pub previous: Vec<HostHistory>,
    pub runner: &'a dyn Runner,
    pub ssh: PathBuf,
    pub claudecat: Result<PathBuf, String>,
    pub timeout: Duration,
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

impl<H: Http> Store<'_, H> {
    /// The two roles as Turso has them, with their ages by Turso's clock. A reply without the
    /// rows is not an empty table: nothing can then be told of the roles.
    pub fn list_patrol(&self) -> Result<Vec<PatrolRow>, String> {
        let results =
            self.pipeline(vec![execute(CREATE_PATROL_SQL), execute(SELECT_PATROL_SQL)])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the role table".to_owned())?;
        Ok(rows.iter().map(read_patrol_row).collect())
    }

    pub fn assign_patrol(&self, primary: &str, backup: &str, by: &str) -> Result<(), String> {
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
        reached: bool,
    ) -> Result<u64, String> {
        let update = json!({"type": "execute", "stmt": {"sql": HEARTBEAT_SQL,
            "args": [int_arg(i64::from(u8::from(reached))), text_arg(role.as_str()), text_arg(host), int_arg(generation)]}});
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
    if !of(Role::Backup).is_some_and(|r| r.host == me) {
        return Ok(Decision::Idle(
            "this machine is neither the primary nor the backup: nothing to do".to_owned(),
        ));
    }
    // The backup looks at the primary's last round that got something done, not at its
    // heartbeat: a primary that reaches Turso but no host is stalled all the same.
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
        None => Decision::Idle(format!(
            "backup: the primary patrolled effectively within {} minutes: nothing to do",
            STALE_AFTER_SECS / 60
        )),
    })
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
        ATTENTION => format!("ensure answered {exit}: a session is busy or attended"),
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
/// row; `attention` (3) never does.
pub fn is_error(result: &str, consecutive: u32) -> bool {
    match result {
        ERROR | TOO_OLD | NOT_INSTALLED | INVALID | TIMEOUT => true,
        UNREACHABLE => consecutive >= UNREACHABLE_ROUNDS,
        _ => false,
    }
}

/// Every host with an enabled session row, in order, except those on macOS: how each is reached.
/// This machine runs ensure itself; another is reached by its own row, held to 3.2 again. A row
/// that cannot be used is an `Err` here, so it is reported and never run.
pub fn plan(enabled: &[String], hosts: &[ListedHost], me: &str, macos: &[String]) -> Vec<Target> {
    let mut seen = std::collections::BTreeSet::new();
    enabled
        .iter()
        .filter(|h| seen.insert(h.as_str()))
        .filter(|h| !macos.contains(h))
        .map(|host| {
            let call = if host == me {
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

/// One round (5.2): each host as planned, in order.
pub fn run_round(env: &RoundEnv) -> Round {
    let mut round = Round::default();
    for target in &env.targets {
        let (outcome, local) = match &target.call {
            // said why, and not run
            Err(why) => {
                round.hosts.push(HostResult {
                    host: target.host.clone(),
                    result: INVALID.to_owned(),
                    reason: why.clone(),
                    consecutive: consecutive(&env.previous, &target.host, INVALID),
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
            Ok(Call::Ssh(argv)) => (env.runner.ssh(&env.ssh, argv, env.timeout), false),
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
        round.hosts.push(HostResult {
            host: target.host.clone(),
            result: result.to_owned(),
            reason: why,
            consecutive: consecutive(&env.previous, &target.host, result),
        });
    }
    round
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

/// `ok`, `warning` (a clock past 30 minutes) or `invalid`.
fn shown_state(r: &PatrolRow) -> &'static str {
    if r.state != "ok" {
        "invalid"
    } else if is_stale(r.heartbeat_age) || is_stale(r.effective_age) {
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
    for r in rows {
        cells.push(vec![
            printable(&r.role),
            printable(&r.host),
            ago(&r.heartbeat_age),
            ago(&r.effective_age),
            match shown_state(r) {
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
                "state": shown_state(r),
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
pub fn header_lines(rows: &[PatrolRow]) -> Vec<String> {
    rows.iter()
        .map(|r| {
            let part = |what: &str, age: &Option<i64>| match age.filter(|a| is_stale(Some(*a))) {
                Some(_) => format!("{what} {} ago (WARNING: over 30 min)", age_text(*age)),
                None => format!("{what} {} ago", age_text(*age)),
            };
            format!(
                "patrol {} {}: {}, {}",
                printable(&r.role),
                printable(&r.host),
                part("heartbeat", &r.heartbeat_age),
                part("effective", &r.effective_age)
            )
        })
        .collect()
}

/// Whether `key` has a value in the file, as a shell would read it (`KEY=…` or `export KEY=…`).
/// Only that is ever returned: no byte of the file is in any message.
pub fn secret_present(path: &Path, key: &str) -> Result<bool, String> {
    let read = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    Ok(read
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (name, value) = line.split_once('=')?;
            Some((name.trim(), value.trim()))
        })
        .any(|(name, raw)| name == key && !unquoted(raw).is_empty()))
}

fn unquoted(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value)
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
            "not ready to notify: the notification unit {NOTIFY_UNIT} is not in ~/.config/systemd/user there"
        )),
        Outcome::Exited(Some(READY_KEY_MISSING)) => Err(format!(
            "not ready to notify: {SECRET_KEY} is not in ~/.secrets there"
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
    fn start(&self, program: &Path, argv: &[String], show: bool, timeout: Duration) -> Outcome {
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
        let mut child = match command.spawn() {
            Ok(child) => child,
            // the OS says why (not found, no permission); it names nothing of ours
            Err(e) => return Outcome::NotRun(format!("cannot start `{}`: {e}", program.display())),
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
}

/// What the tests may make the binary do that no real run may; nothing without their gate.
#[derive(Debug, Default)]
struct Seams {
    /// The most one host may take, in milliseconds.
    host_timeout: Option<Duration>,
    /// The `ssh` to run, instead of the one on the PATH.
    ssh: Option<PathBuf>,
    /// Stands in for `~/.config/systemd/user`.
    unit_dir: Option<PathBuf>,
    /// Stands in for `~/.secrets`.
    secrets: Option<PathBuf>,
}

fn seams() -> Result<Seams, String> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut seams = Seams::default();
    if get("CLAUDECAT_TEST_SEAMS").as_deref() != Some("1") {
        return Ok(seams);
    }
    let ms = get("CLAUDECAT_PATROL_HOST_TIMEOUT_MS")
        .map(|v| {
            v.parse::<u64>().map_err(|_| {
                format!("CLAUDECAT_PATROL_HOST_TIMEOUT_MS is {v:?}: a number of milliseconds")
            })
        })
        .transpose()?;
    seams.host_timeout = ms.map(Duration::from_millis);
    seams.ssh = get("CLAUDECAT_SSH_PROGRAM").map(PathBuf::from);
    seams.unit_dir = get("CLAUDECAT_SYSTEMD_UNIT_DIR").map(PathBuf::from);
    seams.secrets = get("CLAUDECAT_SECRETS_PATH").map(PathBuf::from);
    Ok(seams)
}

/// This machine's name and home: where every patrol command starts.
fn self_host() -> Result<(String, String), String> {
    let home = home()?;
    let me = crate::host::resolve_host()
        .ok_or_else(|| "this machine's host name cannot be determined".to_owned())?;
    Ok((me, home))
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

/// A round that could not begin: said on stderr (exit 1), and written as the result file's
/// reason, so that the notifier tells of it rather than of an older round. The history is not
/// touched: what each host came to in the rounds before is still what it came to.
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

/// `fleet patrol`: one round, when this machine has a role in it (5.1, 5.2).
pub fn cmd_run() -> i32 {
    let (me, _home) = match self_host() {
        Ok(x) => x,
        Err(e) => return fail(&format!("fleet patrol: {e}.")),
    };
    let seams = match seams() {
        Ok(s) => s,
        Err(e) => return fail(&format!("fleet patrol: {e}.")),
    };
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
    let macos: Vec<String> = snapshots
        .iter()
        .filter(|r| r.snapshot.os == "macos")
        .map(|r| r.host.clone())
        .collect();
    let path = result_path();
    // the counts of a host come from the history, not from the result file: a round that could
    // not begin replaced that with one holding no hosts
    let previous = read_history(&history_path()).hosts;
    let round = run_round(&RoundEnv {
        targets: plan(&enabled, &hosts, &me, &macos),
        previous,
        runner: &SystemRunner,
        ssh: seams.ssh.clone().unwrap_or_else(|| PathBuf::from("ssh")),
        claudecat: std::env::current_exe()
            .map_err(|e| format!("cannot tell where this program is: {e}")),
        timeout: seams.host_timeout.unwrap_or(HOST_TIMEOUT),
    });
    for h in &round.hosts {
        println!("{}: {} — {}", h.host, h.result, h.reason);
    }
    let result = PatrolResult {
        host: me.clone(),
        role: Some(role.as_str().to_owned()),
        reason: why.map(str::to_owned),
        hosts: round.hosts,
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
    match store.patrol_heartbeat(role, &me, generation, round.reached) {
        Ok(1) => {}
        // replaced in its role while the round ran, and given it back as a new assignment: not
        // its heartbeat to refresh any more
        Ok(_) => eprintln!(
            "fleet patrol: this machine is no longer the {}: its heartbeat was not refreshed",
            role.as_str()
        ),
        Err(e) => {
            return fail(&format!(
                "fleet patrol: the heartbeat cannot be written: {e}"
            ))
        }
    }
    code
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
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    /// Turso as the tests have it: every statement of a pipeline runs on one in-memory SQLite and
    /// the reply is shaped as Turso shapes it, so the SQL is really executed.
    struct Sqlite {
        conn: Mutex<Connection>,
        bodies: RefCell<Vec<Value>>,
    }

    impl Sqlite {
        fn new() -> Sqlite {
            Sqlite {
                // the table as any patrol command leaves it
                conn: Mutex::new({
                    let conn = Connection::open_in_memory().unwrap();
                    conn.execute_batch(CREATE_PATROL_SQL).unwrap();
                    conn
                }),
                bodies: RefCell::new(Vec::new()),
            }
        }

        fn store(&self) -> Store<'_, Sqlite> {
            Store {
                config: Config {
                    url: "turso://db.example.io".into(),
                    token: "T".into(),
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
        db.stamp("INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at) VALUES ('primary', 'nuc', strftime('%Y-%m-%dT%H:%M:%SZ','now','-31 minutes'), strftime('%Y-%m-%dT%H:%M:%SZ','now','-5 minutes'), 'i5', '2026-11-29T00:00:00Z'), ('backup', 'gpu', strftime('%Y-%m-%dT%H:%M:%SZ','now','-1800 seconds'), strftime('%Y-%m-%dT%H:%M:%SZ','now'), 'i5', '2026-11-29T00:00:00Z')");
        let rows = db.store().list_patrol().unwrap();
        let of = |role: &str| rows.iter().find(|r| r.role == role).unwrap();
        assert!(
            (1860..=1875).contains(&of("primary").heartbeat_age.unwrap()),
            "{:?}",
            of("primary")
        );
        assert!((300..=305).contains(&of("primary").effective_age.unwrap()));
        // exactly 30 minutes is not past it
        assert!((1800..=1802).contains(&of("backup").heartbeat_age.unwrap()));
        assert!(of("backup").effective_age.unwrap() <= 2, "just assigned");
        for r in &rows {
            assert_eq!(
                (r.state, r.assigned_by.as_str(), r.assigned_at.as_str()),
                ("ok", "i5", "2026-11-29T00:00:00Z")
            );
        }
        assert!(is_stale(of("primary").heartbeat_age) && !is_stale(of("primary").effective_age));
        assert!(!is_stale(of("backup").heartbeat_age) && !is_stale(None) && !is_stale(Some(-5)));
        // an old heartbeat alone moves nothing: the primary still gets rounds done
        assert!(
            matches!(decide(&rows, "gpu").unwrap(), Decision::Idle(_)),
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
        // the primary got something done 10 minutes ago: the backup stays still, whatever its
        // own heartbeat is
        for fresh in [0, 29 * 60, -60] {
            assert!(
                matches!(
                    decide(&[primary(0, fresh), backup.clone()], "gpu").unwrap(),
                    Decision::Idle(_)
                ),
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
        assert!(matches!(
            decide(&[primary(45 * 60, 60), backup.clone()], "gpu").unwrap(),
            Decision::Idle(_)
        ));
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

    #[test]
    fn exit_codes_are_classified_as_the_design_says() {
        for (code, result) in [
            (Some(0), OK),
            (Some(1), ERROR),
            (Some(2), TOO_OLD),
            (Some(3), ATTENTION),
            (Some(127), NOT_INSTALLED),
            (Some(255), UNREACHABLE),
            (Some(9), ERROR),
            (None, ERROR),
        ] {
            assert_eq!(classify(code), result, "{code:?}");
        }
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
        );
        assert!(!is_error(OK, 9) && !is_error(ATTENTION, 9));
        let last = |host: &str, result: &str, n: u32| HostHistory {
            host: host.into(),
            result: result.into(),
            consecutive: n,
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
            host: host.into(),
            ssh: Some(ssh.into()),
            updated_at: Some("2026-11-29T00:00:00Z".into()),
            state: if ok { "ok" } else { "invalid" },
            reason: (!ok).then(|| "ssh must be `user@host[:port]`".to_owned()),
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
        let targets = plan(&enabled, &hosts, "me", &["mac".to_owned()]);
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
        assert!(plan(&[], &hosts, "me", &[]).is_empty());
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

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            !s.rsplit(')')
                .next()
                .is_some_and(|rest| rest.starts_with(" Z"))
        })
    }

    fn gone(pids: &[u32]) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && pids.iter().any(|&p| alive(p)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        !pids.iter().any(|&p| alive(p))
    }

    /// A program of the test: `#!/bin/sh`, then `body`; mode 755.
    fn program(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
            .unwrap();
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
        let outcome = SystemRunner.ssh(
            &lingers,
            &[pids.to_string_lossy().into_owned()],
            Duration::from_millis(800),
        );
        let said = std::fs::read_to_string(&pids).expect("the child never ran");
        let own: Vec<u32> = said.split(' ').map(|p| p.parse().unwrap()).collect();
        let _guard = KillGroup(own[0]);
        assert_eq!(outcome, Outcome::TimedOut);
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "the timeout was not kept"
        );
        assert!(
            gone(&own),
            "the child or a process of its group was left running: {own:?}"
        );
        // a child is a process group of its own, and one that ends is heard
        let group = program(
            dir.path(),
            "group",
            "set -- $(cat /proc/$$/stat)\n[ \"$5\" = \"$1\" ] && exit 0\nexit 9",
        );
        assert_eq!(
            SystemRunner.ssh(&group, &[], Duration::from_secs(20)),
            Outcome::Exited(Some(0))
        );
        let quick = program(dir.path(), "quick", "exit 3");
        assert_eq!(
            SystemRunner.local(&quick, &[], Duration::from_secs(20)),
            Outcome::Exited(Some(3))
        );
        assert!(matches!(
            SystemRunner.ssh(Path::new("/nowhere/nothing"), &[], Duration::from_secs(1)),
            Outcome::NotRun(_)
        ));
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
            "sh -c 'test -f \"$HOME/.config/systemd/user/claudecat-fleet-patrol-notify.service\" || exit 10; grep -qE \"^(export )?AI_BOARD_KEY=.\" \"$HOME/.secrets\" 2>/dev/null || exit 11; exit 0'"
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
                    },
                    HostHistory {
                        host: "gpu".into(),
                        result: OK.into(),
                        consecutive: 7,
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

    /// Every line of a directive of the `ini` blocks of `doc`, with the section it is in.
    fn ini_blocks(doc: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for block in doc.split("```ini\n").skip(1) {
            let mut section = String::new();
            for line in block.split("```").next().unwrap_or("").lines() {
                let line = line.trim();
                if line.starts_with('[') && line.ends_with(']') {
                    section = line.to_owned();
                } else if line.contains('=') && !line.starts_with('#') {
                    out.push((section.clone(), line.to_owned()));
                }
            }
        }
        out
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
        ];
        let lines = ini_blocks(&readme);
        assert!(
            lines.len() >= 15,
            "the templates are not where the test looks"
        );
        let mut seen = [0; 8];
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
    }
}
