//! Desired fleet state in Turso, over the same HTTP pipeline as the snapshots: which tmux
//! sessions each host should keep running (`claudecat_fleet_sessions_v2`) and how a host is
//! reached (`claudecat_fleet_hosts`). This module stores that state, checks a row against the
//! rules (3.1) and the reading machine's allowlist (4.6), and builds the line typed into a pane
//! for it (4.4); nothing here starts or stops a session.
use crate::fleet_allow::Allow;
use crate::fleet_ensure::DesiredSession;
use crate::fleet_store::{execute, int_arg, text_arg, Http, Row, Store};
use crate::fleet_view::{align, format_age, parse_rfc3339_utc};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The table of v3. `CREATE TABLE IF NOT EXISTS` cannot add v3's columns to the table of the
/// first attempt, so v3 has a table of its own.
pub const SESSIONS_TABLE: &str = "claudecat_fleet_sessions_v2";
/// The table of the first attempt: never read or written, only looked for, so `fleet sessions`
/// can say it is there (3.1). A person decides whether to drop it.
pub const OLD_SESSIONS_TABLE: &str = "claudecat_fleet_sessions";

/// One row per (host, session). "(host, dir) unique" is not a constraint here: it is on the
/// expanded, canonicalized directory, which SQL cannot see; `dir_in_use` and `revalidate` hold it.
///
/// `squad`, `flagship`, `env`, `nudge`, `notify`, `wake_on`, `group_name` and `aib_aliases` came
/// later: a table made before
/// them gets them from `Store::sessions_ready`, which adds each one only where it is missing.
pub const CREATE_SESSIONS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sessions_v2 (host TEXT NOT NULL, session TEXT NOT NULL, window TEXT, dir TEXT NOT NULL, name TEXT NOT NULL, start TEXT NOT NULL DEFAULT 'continue', launcher TEXT NOT NULL DEFAULT 'claude', args TEXT NOT NULL DEFAULT '[]', enabled INTEGER NOT NULL DEFAULT 1, updated_at TEXT NOT NULL, squad TEXT, flagship INTEGER NOT NULL DEFAULT 0, env TEXT NOT NULL DEFAULT '{}', nudge TEXT, notify TEXT, wake_on TEXT, group_name TEXT, aib_aliases TEXT NOT NULL DEFAULT '[]', on_demand INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(host, session))";
/// The columns added after the table was first made, each with what `ADD COLUMN` adds: in the
/// order `CREATE_SESSIONS_SQL` has them, so a table migrated and a table made new are alike.
const ADDED_COLUMNS: [(&str, &str); 9] = [
    ("squad", "squad TEXT"),
    ("flagship", "flagship INTEGER NOT NULL DEFAULT 0"),
    ("env", ENV_COLUMN_DEFINITION),
    ("nudge", NUDGE_COLUMN_DEFINITION),
    ("notify", NOTIFY_COLUMN_DEFINITION),
    ("wake_on", WAKE_ON_COLUMN_DEFINITION),
    ("group_name", GROUP_COLUMN_DEFINITION),
    ("aib_aliases", AIB_ALIASES_COLUMN_DEFINITION),
    ("on_demand", ON_DEMAND_COLUMN_DEFINITION),
];
/// The squad, env, nudge, notify, wake_on, group_name and aib_aliases columns on their own: the added
/// columns `fleet ensure` reads (the line it types carries the env and the aib names; the wake
/// types the nudge, posts to the notify, reads the wake_on board; the squad says whom to tell
/// that the board does not reach the row), so `session_cells` adds
/// them alone where `sessions_ready` would add all.
const ENV_COLUMN_DEFINITION: &str = "env TEXT NOT NULL DEFAULT '{}'";
/// NULL is the default nudge, no notify is log only, and no wake_on means the board is never
/// read for the row.
const NUDGE_COLUMN_DEFINITION: &str = "nudge TEXT";
const NOTIFY_COLUMN_DEFINITION: &str = "notify TEXT";
const WAKE_ON_COLUMN_DEFINITION: &str = "wake_on TEXT";
/// The row's repo group (`group` is an SQL keyword) and its other aib names, a JSON array in the
/// order given: with the session they are the `AIB_NAME` the row's claude is started with.
const GROUP_COLUMN_DEFINITION: &str = "group_name TEXT";
const AIB_ALIASES_COLUMN_DEFINITION: &str = "aib_aliases TEXT NOT NULL DEFAULT '[]'";
/// 1: the session may stay closed while there is nothing for it to do (`fleet_wake::on_demand`).
const ON_DEMAND_COLUMN_DEFINITION: &str = "on_demand INTEGER NOT NULL DEFAULT 0";
/// The columns the sessions table has, by name: what `sessions_ready` adds to.
pub const SESSION_COLUMNS_SQL: &str =
    "SELECT name FROM pragma_table_info('claudecat_fleet_sessions_v2')";
/// One flagship per squad, held by the database: two machines that make two rows of a squad its
/// flagship at once cannot both succeed, whatever each one checked before. A row of no squad
/// (NULL) is never in conflict, and members (flagship 0) are not in the index.
pub const CREATE_ONE_FLAGSHIP_INDEX_SQL: &str = "CREATE UNIQUE INDEX IF NOT EXISTS claudecat_fleet_sessions_v2_one_flagship ON claudecat_fleet_sessions_v2(squad) WHERE flagship = 1";
/// What Turso says of a write the index refused, and of the index itself when the table already
/// has two flagships of a squad.
pub const UNIQUE_FAILED: &str = "UNIQUE constraint failed";
/// The flagships of every squad that has more than one, by squad then host and session: why
/// the one-flagship index cannot be made.
pub const DOUBLE_FLAGSHIPS_SQL: &str = "SELECT squad, host, session FROM claudecat_fleet_sessions_v2 WHERE flagship = 1 AND squad IN (SELECT squad FROM claudecat_fleet_sessions_v2 WHERE flagship = 1 GROUP BY squad HAVING count(*) > 1) ORDER BY squad, host, session";
/// Writes the squad too. A binary from before squads lists its own columns and sets only those
/// on a conflict, so its `set` of a row leaves the squad the row has (the same holds for a
/// binary from before env, and the row's env; for one from before wake_on, and the row's
/// wake_on; for one from before the group and the aliases, and the row's own).
pub const UPSERT_SESSION_SQL: &str = "INSERT INTO claudecat_fleet_sessions_v2 (host, session, window, dir, name, start, launcher, args, enabled, updated_at, squad, flagship, env, nudge, notify, wake_on, group_name, aib_aliases, on_demand) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(host, session) DO UPDATE SET window = excluded.window, dir = excluded.dir, name = excluded.name, start = excluded.start, launcher = excluded.launcher, args = excluded.args, enabled = excluded.enabled, updated_at = excluded.updated_at, squad = excluded.squad, flagship = excluded.flagship, env = excluded.env, nudge = excluded.nudge, notify = excluded.notify, wake_on = excluded.wake_on, group_name = excluded.group_name, aib_aliases = excluded.aib_aliases, on_demand = excluded.on_demand";
/// One existing row rewritten, only while it still is what was read: `updated_at` last. A row that
/// was changed or removed since is not touched, and none is made.
pub const UPDATE_SESSION_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET window = ?3, dir = ?4, name = ?5, start = ?6, launcher = ?7, args = ?8, enabled = ?9, updated_at = ?10, squad = ?11, flagship = ?12, env = ?13, nudge = ?14, notify = ?15, wake_on = ?16, group_name = ?17, aib_aliases = ?18, on_demand = ?19 WHERE host = ?1 AND session = ?2 AND updated_at = ?20";
/// What `fleet sessions` and `fleet` read: the rows with their env, nudge, notify, wake_on and
/// squad, and their aib group and aliases. `fleet ensure` keeps reading `SESSION_CELLS_OF_HOST_SQL`, with the squad but without the flagship: a squad
/// decides nothing there beyond whom to tell that the board does not reach the row. The env, nudge and notify sit at the cells after `updated_at`, where
/// that reading has them too; the squad, the flagship, the wake_on, the group and the aliases
/// follow, so no cell that was has moved.
pub const LIST_SESSIONS_SQL: &str = "SELECT host, session, window, dir, name, start, launcher, args, enabled, updated_at, env, nudge, notify, squad, flagship, wake_on, group_name, aib_aliases, on_demand FROM claudecat_fleet_sessions_v2 ORDER BY host, session";
pub const LIST_SESSIONS_OF_HOST_SQL: &str = "SELECT host, session, window, dir, name, start, launcher, args, enabled, updated_at, env, nudge, notify, squad, flagship, wake_on, group_name, aib_aliases, on_demand FROM claudecat_fleet_sessions_v2 WHERE host = ? ORDER BY host, session";
/// The flagship of a squad other than the row (host, session) itself.
pub const FLAGSHIP_OF_SQUAD_SQL: &str = "SELECT host, session FROM claudecat_fleet_sessions_v2 WHERE squad = ? AND flagship = 1 AND NOT (host = ? AND session = ?) ORDER BY host, session LIMIT 1";
pub const SELECT_SESSIONS_SQL: &str = "SELECT host, session, window, dir, name, start, launcher, args, enabled, updated_at FROM claudecat_fleet_sessions_v2 ORDER BY host, session";
pub const SELECT_SESSIONS_OF_HOST_SQL: &str = "SELECT host, session, window, dir, name, start, launcher, args, enabled, updated_at FROM claudecat_fleet_sessions_v2 WHERE host = ? ORDER BY host, session";
/// What `fleet ensure` keeps as its local copy (4.1 step 3): the columns of
/// `SELECT_SESSIONS_OF_HOST_SQL` and the env, nudge, notify, squad, wake_on, group and aliases at the
/// cells after `updated_at`, where the listing reads them too, but not the flagship, which
/// no line typed into a pane needs. The squad is read (its cell stands where the listing
/// reads it) to find whom to tell that the board does not reach the row; the
/// flagship's cell is there as a NULL all the same, so every
/// cell sits at the index the listing reads it at and none had to move.
pub const SESSION_CELLS_OF_HOST_SQL: &str = "SELECT host, session, window, dir, name, start, launcher, args, enabled, updated_at, env, nudge, notify, squad, NULL AS flagship, wake_on, group_name, aib_aliases, on_demand FROM claudecat_fleet_sessions_v2 WHERE host = ? ORDER BY host, session";
pub const DELETE_SESSION_SQL: &str =
    "DELETE FROM claudecat_fleet_sessions_v2 WHERE host = ? AND session = ?";
/// Whether the retired table is still there. Its rows are not touched.
pub const OLD_SESSIONS_TABLE_EXISTS_SQL: &str =
    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'claudecat_fleet_sessions'";
pub const CREATE_HOSTS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_hosts (host TEXT PRIMARY KEY, ssh TEXT NOT NULL, updated_at TEXT NOT NULL, caps TEXT NOT NULL DEFAULT '[]')";
pub const UPSERT_HOST_SQL: &str = "INSERT INTO claudecat_fleet_hosts (host, ssh, updated_at, caps) VALUES (?, ?, ?, ?) ON CONFLICT(host) DO UPDATE SET ssh = excluded.ssh, updated_at = excluded.updated_at, caps = excluded.caps";
pub const SELECT_HOSTS_SQL: &str =
    "SELECT host, ssh, updated_at, caps FROM claudecat_fleet_hosts ORDER BY host";
pub const DELETE_HOST_SQL: &str = "DELETE FROM claudecat_fleet_hosts WHERE host = ?";

/// How to start a session that is not running. The default is `continue`: `resume` with an
/// unknown name opens an interactive picker, which hangs a start nobody attends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Start {
    /// Continue the project's most recent conversation
    Continue,
    /// Start a new conversation
    New,
    /// Resume the conversation called `name`
    Resume,
}

impl Start {
    pub fn as_str(self) -> &'static str {
        match self {
            Start::Continue => "continue",
            Start::New => "new",
            Start::Resume => "resume",
        }
    }

    fn parse(s: &str) -> Option<Start> {
        match s {
            "continue" => Some(Start::Continue),
            "new" => Some(Start::New),
            "resume" => Some(Start::Resume),
            _ => None,
        }
    }
}

/// The shell of a pane, as its `comm` names it. The pane line is written for bash, zsh and sh
/// only: fish reads `\'` inside single quotes as an escape, which is `quote()` escaped out of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Sh,
    Fish,
    Other,
}

impl Shell {
    /// Never by argv[0]: a login shell is `-zsh` there and `zsh` in `comm`.
    pub fn from_comm(comm: &str) -> Shell {
        match comm {
            "bash" => Shell::Bash,
            "zsh" => Shell::Zsh,
            "sh" => Shell::Sh,
            "fish" => Shell::Fish,
            _ => Shell::Other,
        }
    }

    pub fn is_supported(self) -> bool {
        !matches!(self, Shell::Fish | Shell::Other)
    }
}

/// One row of `claudecat_fleet_sessions_v2` as it is meant to be written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionRow {
    pub host: String,
    /// The tmux session name.
    pub session: String,
    /// The tmux window to type in; `None` is the session's first window.
    pub window: Option<String>,
    /// As given: absolute, or under `~`.
    pub dir: String,
    pub name: String,
    pub start: Start,
    /// The program started in the pane: one of the reading machine's allowlisted launchers.
    pub launcher: String,
    /// Flags for the launcher, each followed by its one value.
    pub args: Vec<String>,
    /// Environment variables the launcher runs with, by key: which may exist is the reading
    /// machine's allowlist, as the launcher is.
    pub env: BTreeMap<String, String>,
    /// The line typed to wake the session stuck after a compaction or an API error; `None` is
    /// the default (`DEFAULT_NUDGE`).
    pub nudge: Option<String>,
    /// Where the host that ran ensure tells that it cannot wake the session: `aib:<board>:<to>`;
    /// `None` is the log only.
    pub notify: Option<String>,
    /// The board whose new messages addressed to the row wake its idle claude:
    /// `aib:<board>:<to>`; `None` is no board wake, and the board is never read.
    pub wake_on: Option<String>,
    /// The repo group the session also answers to on aib (`AIB_NAME`'s second name). Given, never
    /// guessed from the session name; `None` is no group.
    pub group: Option<String>,
    /// Further aib names of the session (the machine, a role), in the order given.
    pub aib_aliases: Vec<String>,
    /// The session is started only when there is something for it, and may be closed once it is
    /// done (`fleet_wake::on_demand`); `false`: it is kept running.
    pub on_demand: bool,
    pub enabled: bool,
    pub updated_at: String,
    /// The squad the row belongs to; `None` is no squad. `fleet ensure` reads
    /// it for one thing only: whom to tell that the board does not reach the
    /// row. It decides nothing else there.
    pub squad: Option<String>,
}

/// One row of `claudecat_fleet_sessions_v2` as it was read back. The fields are as Turso sent
/// them, for the reports (the table, the JSON): a field this build could not read is `None`.
/// `state` says whether the row may be used (`ok`), and `reason` why it may not. Nothing that
/// acts on a row takes these fields: it takes `row()`, which is `None` unless the state is `ok`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    pub host: String,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<Start>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launcher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// The env as read back; `None` when its cell could not be read. Shown masked
    /// (`shown_env`).
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_shown_env"
    )]
    pub env: Option<BTreeMap<String, String>>,
    /// The nudge as read back: `None` is the default one (always in the JSON, as `null`) or a
    /// cell that could not be read, which makes the row invalid.
    pub nudge: Option<String>,
    /// The notify as read back: `None` is the log only (always in the JSON, as `null`).
    pub notify: Option<String>,
    /// The wake_on as read back: `None` is no board wake (always in the JSON, as `null`).
    pub wake_on: Option<String>,
    /// The group as read back: `None` is none (always in the JSON, as `null`).
    pub group: Option<String>,
    /// The aliases as read back; `None` when their cell could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aib_aliases: Option<Vec<String>>,
    /// Started only when there is something for it (always in the JSON).
    pub on_demand: bool,
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The squad, `None` for none: always in the JSON, as `null` there. Only who sails with
    /// whom: it never makes a row invalid. `fleet ensure` reads it only to
    /// find whom to tell that the board does not reach the row; it decides nothing else there.
    pub squad: Option<String>,
    /// Whether the row is its squad's flagship.
    pub flagship: bool,
    /// Whether the squad or the flagship could not be read, and so reads as none here. It makes no
    /// row invalid, but who writes the row back must know.
    #[serde(skip)]
    pub squad_unread: bool,
    /// `ok`, or `invalid`: never used, and reported.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Listed {
    #[cfg(test)]
    pub(crate) fn from_row(row: &SessionRow) -> Listed {
        Listed {
            host: row.host.clone(),
            session: row.session.clone(),
            window: row.window.clone(),
            dir: Some(row.dir.clone()),
            name: Some(row.name.clone()),
            start: Some(row.start),
            launcher: Some(row.launcher.clone()),
            args: Some(row.args.clone()),
            env: Some(row.env.clone()),
            nudge: row.nudge.clone(),
            notify: row.notify.clone(),
            wake_on: row.wake_on.clone(),
            group: row.group.clone(),
            aib_aliases: Some(row.aib_aliases.clone()),
            on_demand: row.on_demand,
            enabled: Some(row.enabled),
            updated_at: Some(row.updated_at.clone()),
            squad: row.squad.clone(),
            flagship: false,
            squad_unread: false,
            state: "invalid",
            reason: None,
        }
    }

    /// The row to act on: only while the listing says `ok`, and whole. An `invalid` listing
    /// keeps its fields, to be shown; this is `None` for it, whatever they hold.
    pub fn row(&self) -> Option<SessionRow> {
        (self.state == "ok" && self.reason.is_none())
            .then(|| self.unchecked_row())
            .flatten()
    }

    /// The fields as a row, whatever the state and whatever else is wrong: for the checks that
    /// must see every row (the rules, who holds a directory), never for anything that acts on
    /// one. `row()` is what the rest of the program may have.
    pub(crate) fn unchecked_row(&self) -> Option<SessionRow> {
        Some(SessionRow {
            host: self.host.clone(),
            session: self.session.clone(),
            window: self.window.clone(),
            dir: self.dir.clone()?,
            name: self.name.clone()?,
            start: self.start?,
            launcher: self.launcher.clone()?,
            args: self.args.clone()?,
            env: self.env.clone()?,
            nudge: self.nudge.clone(),
            notify: self.notify.clone(),
            wake_on: self.wake_on.clone(),
            group: self.group.clone(),
            aib_aliases: self.aib_aliases.clone()?,
            on_demand: self.on_demand,
            enabled: self.enabled?,
            updated_at: self.updated_at.clone()?,
            squad: self.squad.clone(),
        })
    }
}

/// What a squad name may be.
pub const SQUAD_RULE: &str = "a squad name must be 1-32 of a-z 0-9 -";

/// A squad name: 1 to 32 of `a-z 0-9 -`. A value parser of the command line.
pub fn parse_squad(s: &str) -> Result<String, String> {
    let ok = (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(s.to_owned())
    } else {
        Err(SQUAD_RULE.to_owned())
    }
}

/// The `--env KEY=VALUE` values of `set` as one map: the first `=` splits a pair, and a key
/// given twice is an error (the last one would silently win otherwise). The key's shape and
/// the value's bytes are `check_row`'s to hold, on the write as on the read.
pub fn parse_env(pairs: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    for pair in pairs {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!(
                "env `{}` must be KEY=VALUE (the first `=` splits)",
                printable(pair)
            ));
        };
        if env.contains_key(key) {
            return Err(format!("env key `{}` is given twice", printable(key)));
        }
        env.insert(key.to_owned(), value.to_owned());
    }
    Ok(env)
}

/// The squad a row is written with: none, or a squad and whether the row is its flagship.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Membership {
    pub squad: Option<String>,
    pub flagship: bool,
}

/// The order of a listing: the rows of a squad by squad name, its flagship first and then by
/// host and session; the rows of no squad last, by host and session. Bytewise, as SQL's
/// `ORDER BY` is.
pub fn squad_order(rows: &mut [Listed]) {
    rows.sort_by(|a, b| squad_key(a).cmp(&squad_key(b)));
}

fn squad_key(r: &Listed) -> (bool, Option<&str>, bool, &str, &str) {
    (
        r.squad.is_none(),
        r.squad.as_deref(),
        !r.flagship,
        &r.host,
        &r.session,
    )
}

/// One row of a squad, as `fleet` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub host: String,
    pub session: String,
    /// `None` when the row's `enabled` cannot be read.
    pub enabled: Option<bool>,
    /// On a member: it says it is a flagship too, which the one-flagship index refuses; only a
    /// table that had two before the index was made could show it. Shown so, never hidden.
    pub flagship: bool,
}

/// A squad: its flagship, when one row says it is, and the rest of its rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Squad {
    pub squad: String,
    pub flagship: Option<Member>,
    pub members: Vec<Member>,
}

/// The squads of `rows`, by name; each squad's rows in `squad_order`. Rows of no squad are none
/// of them.
pub fn squads(rows: &[Listed]) -> Vec<Squad> {
    let mut sorted: Vec<&Listed> = rows.iter().filter(|r| r.squad.is_some()).collect();
    sorted.sort_by(|a, b| squad_key(a).cmp(&squad_key(b)));
    let mut out: Vec<Squad> = Vec::new();
    for r in sorted {
        let name = r.squad.clone().unwrap_or_default();
        if out.last().is_none_or(|s| s.squad != name) {
            out.push(Squad {
                squad: name,
                flagship: None,
                members: Vec::new(),
            });
        }
        let Some(squad) = out.last_mut() else {
            continue;
        };
        let member = Member {
            host: r.host.clone(),
            session: r.session.clone(),
            enabled: r.enabled,
            flagship: false,
        };
        if r.flagship && squad.flagship.is_none() {
            squad.flagship = Some(member);
        } else {
            squad.members.push(Member {
                flagship: r.flagship,
                ..member
            });
        }
    }
    out
}

/// A squad with more than one flagship, and those rows (host, session): only a table edited by
/// hand, or written by two machines before the one-flagship index was made, has one. While any
/// squad has, the index cannot be made and the database holds no squad to one flagship.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Doubled {
    pub squad: String,
    pub flagships: Vec<(String, String)>,
}

/// What is wrong and how to mend it, in one line: `squad bsr has 2 flagships: gpu/b, nuc/a`,
/// for each squad, and the `set` that makes a row a member.
pub fn doubled_flagships(doubled: &[Doubled]) -> String {
    let squads: Vec<String> = doubled
        .iter()
        .map(|d| {
            let rows: Vec<String> = d
                .flagships
                .iter()
                .map(|(h, s)| format!("{}/{}", printable(h), printable(s)))
                .collect();
            format!(
                "squad {} has {} flagships: {}; make all but one members with `claudecat fleet sessions set <host> <session> … --squad {}` (without --flagship)",
                printable(&d.squad),
                d.flagships.len(),
                rows.join(", "),
                printable(&d.squad)
            )
        })
        .collect();
    format!(
        "{}; until then no row is made a flagship",
        squads.join("; ")
    )
}

/// One line per squad, for above the `fleet` table:
/// `squad bsr: flagship NUC11i5/bsrnuc (enabled); members: Thinkpade15/bsrthink (disabled)`.
pub fn squad_lines(squads: &[Squad]) -> Vec<String> {
    let who = |m: &Member| {
        let state = match m.enabled {
            Some(true) => "enabled",
            Some(false) => "disabled",
            None => "unknown",
        };
        let also = if m.flagship { ", also flagship" } else { "" };
        format!(
            "{}/{} ({state}{also})",
            printable(&m.host),
            printable(&m.session)
        )
    };
    squads
        .iter()
        .map(|s| {
            let members: Vec<String> = s.members.iter().map(who).collect();
            format!(
                "squad {}: flagship {}; members: {}",
                printable(&s.squad),
                s.flagship.as_ref().map_or_else(|| "-".to_owned(), who),
                if members.is_empty() {
                    "-".to_owned()
                } else {
                    members.join(", ")
                }
            )
        })
        .collect()
}

/// One row of `claudecat_fleet_hosts` as it is meant to be written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HostRow {
    pub caps: Vec<String>,
    pub host: String,
    pub ssh: String,
    pub updated_at: String,
}

/// One row of `claudecat_fleet_hosts` as it was read back, as sessions are (`Listed`): the
/// fields as Turso sent them, `state` `ok` or `invalid`, and `reason`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ListedHost {
    pub caps: Option<Vec<String>>,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// `ok`, or `invalid`: never used to reach the host, and reported.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ListedHost {
    /// The row to reach the host by: only while the listing says `ok`, and whole.
    pub fn row(&self) -> Option<HostRow> {
        if self.state != "ok" || self.reason.is_some() {
            return None;
        }
        Some(HostRow {
            caps: self.caps.clone()?,
            host: self.host.clone(),
            ssh: self.ssh.clone()?,
            updated_at: self.updated_at.clone()?,
        })
    }
}

pub fn upsert_session_request(row: &SessionRow, membership: &Membership) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_SESSION_SQL,
        "args": session_args(row, membership),
    }})
}

/// The values of a row in the order of its columns, for the statements that write it.
fn session_args(row: &SessionRow, membership: &Membership) -> Vec<Value> {
    vec![
        text_arg(&row.host),
        text_arg(&row.session),
        row.window
            .as_deref()
            .map(text_arg)
            .unwrap_or_else(|| json!({"type": "null"})),
        text_arg(&row.dir),
        text_arg(&row.name),
        text_arg(row.start.as_str()),
        text_arg(&row.launcher),
        text_arg(&serde_json::to_string(&row.args).unwrap_or_else(|_| "[]".into())),
        int_arg(i64::from(u8::from(row.enabled))),
        text_arg(&row.updated_at),
        membership
            .squad
            .as_deref()
            .map(text_arg)
            .unwrap_or_else(|| json!({"type": "null"})),
        int_arg(i64::from(u8::from(membership.flagship))),
        text_arg(&serde_json::to_string(&row.env).unwrap_or_else(|_| "{}".into())),
        row.nudge
            .as_deref()
            .map(text_arg)
            .unwrap_or_else(|| json!({"type": "null"})),
        row.notify
            .as_deref()
            .map(text_arg)
            .unwrap_or_else(|| json!({"type": "null"})),
        row.wake_on
            .as_deref()
            .map(text_arg)
            .unwrap_or_else(|| json!({"type": "null"})),
        row.group
            .as_deref()
            .map(text_arg)
            .unwrap_or_else(|| json!({"type": "null"})),
        text_arg(&serde_json::to_string(&row.aib_aliases).unwrap_or_else(|_| "[]".into())),
        int_arg(i64::from(u8::from(row.on_demand))),
    ]
}

pub fn upsert_host_request(row: &HostRow) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_HOST_SQL,
        "args": [text_arg(&row.host), text_arg(&row.ssh), text_arg(&row.updated_at), text_arg(&serde_json::to_string(&row.caps).unwrap())],
    }})
}

/// One cell as Turso sent it. Only a text cell reads as text: an integer sent as its decimal
/// digits is not the text of those digits, and only SQL NULL is no value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Cell {
    /// The row has no cell here.
    Missing,
    /// SQL NULL.
    Null,
    Text(String),
    /// Turso sends an integer as its decimal digits.
    Integer(i64),
    /// A value of another type, by the name Turso gave it.
    Other(&'static str),
}

impl Cell {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Cell::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The kind standing here, when it is not text.
    fn kind(&self) -> Option<&'static str> {
        match self {
            Cell::Integer(_) => Some("integer"),
            Cell::Other(kind) => Some(kind),
            _ => None,
        }
    }
}

pub(crate) fn cell(row: &Value, i: usize) -> Cell {
    let c = &row[i];
    let Some(kind) = c["type"].as_str() else {
        return Cell::Missing;
    };
    match kind {
        "null" => Cell::Null,
        "text" => c["value"]
            .as_str()
            .map_or(Cell::Other("text"), |text| Cell::Text(text.to_owned())),
        "integer" => c["value"]
            .as_str()
            .and_then(|digits| digits.parse().ok())
            .or_else(|| c["value"].as_i64())
            .map_or(Cell::Other("integer"), Cell::Integer),
        "float" => Cell::Other("float"),
        "blob" => Cell::Other("blob"),
        "boolean" => Cell::Other("boolean"),
        _ => Cell::Other("another type"),
    }
}

/// `A is missing` or `A, B are missing`: `None` when `columns` is empty.
fn not_read(columns: &[&str], what: &str) -> Option<String> {
    match columns {
        [] => None,
        [one] => Some(format!("{one} is {what}")),
        many => Some(format!("{} are {what}", many.join(", "))),
    }
}

/// What keeps the columns from being read: the clauses of a `cannot be read: …` for every
/// column that is not a text cell, or `None` when every one is. A column may allow SQL NULL
/// (`nullable`); a cell that is not there is not a NULL.
pub(crate) fn unreadable(cells: &[Cell], columns: &[(usize, &str, bool)]) -> Option<String> {
    let mut missing: Vec<&str> = Vec::new();
    let mut null: Vec<&str> = Vec::new();
    let mut not_text: Vec<String> = Vec::new();
    for &(i, name, nullable) in columns {
        match &cells[i] {
            Cell::Text(_) => {}
            Cell::Null if nullable => {}
            Cell::Missing => missing.push(name),
            Cell::Null => null.push(name),
            other => not_text.push(format!("{name} is not text ({})", other.kind().unwrap())),
        }
    }
    let mut clauses: Vec<String> = Vec::new();
    clauses.extend(not_read(&missing, "missing"));
    clauses.extend(not_read(&null, "NULL"));
    clauses.extend(not_text);
    (!clauses.is_empty()).then(|| clauses.join("; "))
}

/// The rows in one statement's result; a reply without rows reads as none.
pub(crate) fn rows_of(result: &Value) -> &[Value] {
    match result["response"]["result"]["rows"].as_array() {
        Some(rows) => rows,
        None => &[],
    }
}

/// One row as Turso sent it. Whatever is wrong with it, it comes back: with `state` `invalid`
/// and `reason` saying what could not be read. Every text column must be a text cell, except
/// that `window` may be SQL NULL (no window); `enabled` must be an integer 0 or 1; `env` (cell
/// 10) must be a JSON object of string to string -- a cell that is not there is no env, the
/// shape a local copy of `fleet ensure` from before env has. `nudge`, `notify` and `wake_on`
/// (cells 11, 12 and 15) may be SQL NULL or not there (the default nudge, the log only, no
/// board wake); a cell of another type makes the row invalid, and so does a text the rules of
/// `check_row` refuse. `group_name` (cell 16) reads as those do (NULL or not there: no group);
/// `aib_aliases` (cell 17) must be a JSON array of strings, and a cell that is not there is none,
/// the shape a local copy from before it has. `squad` and `flagship` (cells 13 and 14) are read when they are there
/// and never make a row invalid: a squad that is not text is no squad, and a flagship that is
/// not the integer 1 is none.
pub(crate) fn read_session_row(row: &Value) -> Listed {
    const TEXT: [(usize, &str, bool); 9] = [
        (0, "host", false),
        (1, "session", false),
        (2, "window", true),
        (3, "dir", false),
        (4, "name", false),
        (5, "start", false),
        (6, "launcher", false),
        (7, "args", false),
        (9, "updated_at", false),
    ];
    let cells: Vec<Cell> = (0..19).map(|i| cell(row, i)).collect();
    let text = |i: usize| cells[i].text().map(str::to_owned);
    let start = text(5).and_then(|s| Start::parse(&s));
    let args = text(7).and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok());
    let env = match &cells[10] {
        Cell::Text(s) => serde_json::from_str::<BTreeMap<String, String>>(s).ok(),
        Cell::Missing => Some(BTreeMap::new()),
        _ => None,
    };
    let aib_aliases = match &cells[17] {
        Cell::Text(s) => serde_json::from_str::<Vec<String>>(s).ok(),
        Cell::Missing => Some(Vec::new()),
        _ => None,
    };
    let enabled = match cells[8] {
        Cell::Integer(0) => Some(false),
        Cell::Integer(1) => Some(true),
        _ => None,
    };
    let mut clauses: Vec<String> = Vec::new();
    clauses.extend(unreadable(&cells, &TEXT));
    match cells[8] {
        Cell::Integer(0 | 1) => {}
        Cell::Missing => clauses.push("enabled is missing".to_owned()),
        Cell::Null => clauses.push("enabled is NULL".to_owned()),
        Cell::Text(_) => clauses.push("enabled is not an integer (text)".to_owned()),
        Cell::Integer(_) => clauses.push("enabled is not 0 or 1".to_owned()),
        Cell::Other(kind) => clauses.push(format!("enabled is not an integer ({kind})")),
    }
    if text(5).is_some() && start.is_none() {
        clauses.push(format!(
            "start `{}` is unknown",
            printable(text(5).unwrap_or_default().as_str())
        ));
    }
    if text(7).is_some() && args.is_none() {
        clauses.push("args is not a JSON array of strings".to_owned());
    }
    match &cells[10] {
        Cell::Missing => {}
        Cell::Text(_) if env.is_some() => {}
        Cell::Text(_) => clauses.push("env is not a JSON object of strings".to_owned()),
        Cell::Null => clauses.push("env is NULL".to_owned()),
        other => clauses.push(format!("env is not text ({})", other.kind().unwrap())),
    }
    match &cells[17] {
        Cell::Missing => {}
        Cell::Text(_) if aib_aliases.is_some() => {}
        Cell::Text(_) => clauses.push("aib_aliases is not a JSON array of strings".to_owned()),
        Cell::Null => clauses.push("aib_aliases is NULL".to_owned()),
        other => clauses.push(format!(
            "aib_aliases is not text ({})",
            other.kind().unwrap()
        )),
    }
    match &cells[18] {
        Cell::Integer(0 | 1) | Cell::Missing => {}
        _ => clauses.push("on_demand is not 0 or 1".to_owned()),
    }
    for (i, name) in [
        (11, "nudge"),
        (12, "notify"),
        (15, "wake_on"),
        (16, "group_name"),
    ] {
        match &cells[i] {
            Cell::Text(_) | Cell::Null | Cell::Missing => {}
            other => clauses.push(format!("{name} is not text ({})", other.kind().unwrap())),
        }
    }
    Listed {
        host: text(0).unwrap_or_default(),
        session: text(1).unwrap_or_default(),
        window: text(2),
        dir: text(3),
        name: text(4),
        start,
        launcher: text(6),
        args,
        env,
        nudge: text(11),
        notify: text(12),
        wake_on: text(15),
        group: text(16),
        aib_aliases,
        on_demand: cells[18] == Cell::Integer(1),
        enabled,
        updated_at: text(9),
        squad: text(13),
        flagship: cells[14] == Cell::Integer(1),
        squad_unread: !matches!(cells[13], Cell::Text(_) | Cell::Null | Cell::Missing)
            || !matches!(cells[14], Cell::Integer(0 | 1) | Cell::Missing),
        state: "invalid",
        reason: (!clauses.is_empty()).then(|| format!("{CANNOT_BE_READ}{}", clauses.join("; "))),
    }
}

/// `s` with every control character and invisible format character written as `\u{3}`, so that
/// reporting a row cannot act on, or be reordered by, the terminal that shows it.
pub(crate) fn printable(s: &str) -> String {
    let hidden = |c: char| is_control(c) || is_invisible_format(c);
    if !s.chars().any(hidden) {
        return s.to_owned();
    }
    s.chars()
        .map(|c| {
            if hidden(c) {
                format!("\\u{{{:x}}}", u32::from(c))
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// A format character that reorders or hides text on a terminal: zero-width space and joiners,
/// direction marks and overrides (U+200B-U+200F, U+202A-U+202E, U+2066-U+2069), word joiner and
/// invisible operators (U+2060-U+2064), and the byte order mark (U+FEFF).
pub fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// One host row as Turso sent it, held to 3.2 again. Whatever is wrong with it, it comes back
/// `invalid` with the reason: a row that cannot be read, or whose `ssh` is not
/// `user@host[:port]`, is exactly what a person has to see before a patrol uses it.
fn read_host_row(row: &Value) -> ListedHost {
    const COLUMNS: [(usize, &str, bool); 4] = [
        (0, "host", false),
        (1, "ssh", false),
        (2, "updated_at", false),
        (3, "caps", false),
    ];
    let cells: Vec<Cell> = (0..4).map(|i| cell(row, i)).collect();
    let host = cells[0].text().unwrap_or_default().to_owned();
    let ssh = cells[1].text().map(str::to_owned);
    let updated_at = cells[2].text().map(str::to_owned);
    let caps = cells[3]
        .text()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .filter(|c| check_caps(c).is_ok());
    let reason = unreadable(&cells, &COLUMNS)
        .map(|clauses| format!("cannot be read: {clauses}"))
        .or_else(|| check_key("host", &host).err())
        .or_else(|| check_ssh(ssh.as_deref()?).err())
        .or_else(|| {
            caps.is_none()
                .then(|| "caps must be a JSON array of valid unique names".to_owned())
        });
    ListedHost {
        caps,
        state: if reason.is_some() { "invalid" } else { "ok" },
        reason,
        host,
        ssh,
        updated_at,
    }
}

/// Capability names are lowercase ASCII, unique, and at most 32 bytes.
pub fn check_caps(caps: &[String]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for cap in caps {
        let bytes = cap.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 32
            || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit()
            || !bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            || !seen.insert(cap)
        {
            return Err(format!(
                "invalid or duplicate capability: {}",
                printable(cap)
            ));
        }
    }
    Ok(())
}

/// Rows a statement changed. A reply without the count cannot say whether a row existed.
pub(crate) fn affected_rows(result: &Value) -> Result<u64, String> {
    let v = &result["response"]["result"]["affected_row_count"];
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| "Turso reply is missing affected_row_count".to_owned())
}

impl<H: Http> Store<'_, H> {
    /// The sessions table as this build reads and writes it: made when it is not there, and
    /// given each column of `ADDED_COLUMNS` it lacks (a table made by a build from before
    /// squads, or before env). Two trips, because a Hrana batch's condition cannot tell one
    /// error from another: the table is made and its columns read; then each missing column is
    /// added in a call of its own. An ALTER refused as a duplicate column is another machine
    /// having added it a moment before, and the column is there; any other refusal, of the
    /// read or of an ALTER, is the command's failure, in Turso's words. A table that has its
    /// columns is never altered.
    ///
    /// Then the one-flagship index is made, in a trip of its own, before anything is read or
    /// written: when it cannot be, nothing is sent after it. Refused because a squad already
    /// has two flagships (`UNIQUE_FAILED`), it is no failure: those squads come back, to be
    /// warned of and mended, and no row may be made a flagship meanwhile. Any other refusal is
    /// the command's failure.
    pub fn sessions_ready(&self) -> Result<Vec<Doubled>, String> {
        let present = self.session_columns()?;
        self.add_columns(&ADDED_COLUMNS, &present)?;
        self.one_flagship_index()
    }

    /// The names of the sessions table's columns, after the table is made where it is not.
    fn session_columns(&self) -> Result<Vec<String>, String> {
        let results = self.pipeline(vec![
            execute(CREATE_SESSIONS_SQL),
            execute(SESSION_COLUMNS_SQL),
        ])?;
        Ok(rows_of(&results[1])
            .iter()
            .filter_map(|row| row.get(0)?["value"].as_str().map(str::to_owned))
            .collect())
    }

    /// Each column of `columns` the table lacks, added in a call of its own (the same
    /// two-trip reason as `sessions_ready`). An ALTER refused as a duplicate column is
    /// another machine having added it a moment before, and the column is there; any other
    /// refusal is the command's failure, in Turso's words.
    fn add_columns(&self, columns: &[(&str, &str)], present: &[String]) -> Result<(), String> {
        for (column, definition) in columns {
            if present.iter().any(|p| p == column) {
                continue;
            }
            let alter = format!("ALTER TABLE {SESSIONS_TABLE} ADD COLUMN {definition}");
            match self.pipeline(vec![execute(&alter)]) {
                Ok(_) => {}
                Err(e) if e.contains("duplicate column name") => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The one-flagship index made, alone: no squad doubled then. Refused as a duplicate, the
    /// squads with two flagships or more; with none to be found (mended a moment before by
    /// another machine), the refusal as Turso gave it.
    fn one_flagship_index(&self) -> Result<Vec<Doubled>, String> {
        let refusal = match self.pipeline(vec![execute(CREATE_ONE_FLAGSHIP_INDEX_SQL)]) {
            Ok(_) => return Ok(Vec::new()),
            Err(e) if e.contains(UNIQUE_FAILED) => e,
            Err(e) => return Err(e),
        };
        let results = self.pipeline(vec![execute(DOUBLE_FLAGSHIPS_SQL)])?;
        let mut doubled: Vec<Doubled> = Vec::new();
        for row in rows_of(&results[0]) {
            let owned = |i| cell(row, i).text().map(str::to_owned);
            let (Some(squad), Some(host), Some(session)) = (owned(0), owned(1), owned(2)) else {
                continue;
            };
            if doubled.last().is_none_or(|d| d.squad != squad) {
                doubled.push(Doubled {
                    squad,
                    flagships: Vec::new(),
                });
            }
            if let Some(d) = doubled.last_mut() {
                d.flagships.push((host, session));
            }
        }
        if doubled.is_empty() {
            return Err(refusal);
        }
        Ok(doubled)
    }

    /// `statements` on the sessions table with its squads, after `sessions_ready`: their
    /// results, and the squads with two flagships or more.
    fn on_squads(&self, statements: Vec<Value>) -> Result<(Vec<Value>, Vec<Doubled>), String> {
        let doubled = self.sessions_ready()?;
        Ok((self.pipeline(statements)?, doubled))
    }

    /// Every desired session, or only host `host`'s, ordered by host then session, each checked
    /// again against the rules (3.1), the allowlist of the machine that reads (4.6), and by who
    /// holds a directory (`revalidate`); and whether the retired table
    /// `claudecat_fleet_sessions` still exists. `self_host` is the name `resolve_host()` gives
    /// for the machine that reads, when it gives one.
    pub fn list_sessions(
        &self,
        host: Option<&str>,
        allow: &Allow,
        home: &str,
        self_host: Option<&str>,
    ) -> Result<(Vec<Listed>, bool, Vec<Doubled>), String> {
        let select = match host {
            Some(h) => json!({"type": "execute", "stmt": {
                "sql": LIST_SESSIONS_OF_HOST_SQL, "args": [text_arg(h)],
            }}),
            None => execute(LIST_SESSIONS_SQL),
        };
        let (results, doubled) =
            self.on_squads(vec![select, execute(OLD_SESSIONS_TABLE_EXISTS_SQL)])?;
        let mut rows = read_cells(rows_of(&results[0]), allow, home, self_host);
        squad_order(&mut rows);
        Ok((rows, !rows_of(&results[1]).is_empty(), doubled))
    }

    /// Every row as Turso sent it, for its squad: not held to the rules or to any allowlist,
    /// which say whether a row may be started and nothing of who sails with whom. With them, the
    /// squads that have two flagships or more.
    pub fn squad_rows(&self) -> Result<(Vec<Listed>, Vec<Doubled>), String> {
        let (results, doubled) = self.on_squads(vec![execute(LIST_SESSIONS_SQL)])?;
        Ok((
            rows_of(&results[0]).iter().map(read_session_row).collect(),
            doubled,
        ))
    }

    /// (host, session) of the flagship squad `squad` has, other than the row (host, session); and
    /// the squads that have two flagships or more.
    #[allow(clippy::type_complexity)]
    pub fn flagship_of(
        &self,
        squad: &str,
        host: &str,
        session: &str,
    ) -> Result<(Option<(String, String)>, Vec<Doubled>), String> {
        let (results, doubled) = self.on_squads(vec![json!({"type": "execute", "stmt": {
            "sql": FLAGSHIP_OF_SQUAD_SQL,
            "args": [text_arg(squad), text_arg(host), text_arg(session)],
        }})])?;
        let found = rows_of(&results[0]).iter().find_map(|row| {
            Some((
                cell(row, 0).text()?.to_owned(),
                cell(row, 1).text()?.to_owned(),
            ))
        });
        Ok((found, doubled))
    }

    /// Host `host`'s rows as Turso sent them, cells and all: what `fleet ensure` keeps as its
    /// local copy (4.1 step 3). Reading them is `read_cells`, on that copy as on a reply. The
    /// squad, env, nudge, notify, wake_on, group_name and aib_aliases columns are added to a table that
    /// lacks them first: of the columns added after the table was first made they are the ones
    /// this flow reads (the line typed into a pane carries the env and the aib names; the wake
    /// types the nudge, posts to the notify, reads the wake_on board; the squad says whom to tell
    /// that the board does not reach the row), so an ensure must not fail because no `fleet sessions` has
    /// migrated the table yet. The flagship it never reads is left to
    /// `sessions_ready`.
    pub fn session_cells(&self, host: &str) -> Result<Vec<Vec<Value>>, String> {
        let present = self.session_columns()?;
        self.add_columns(
            &[
                ("squad", "squad TEXT"),
                ("env", ENV_COLUMN_DEFINITION),
                ("nudge", NUDGE_COLUMN_DEFINITION),
                ("notify", NOTIFY_COLUMN_DEFINITION),
                ("wake_on", WAKE_ON_COLUMN_DEFINITION),
                ("group_name", GROUP_COLUMN_DEFINITION),
                ("aib_aliases", AIB_ALIASES_COLUMN_DEFINITION),
                ("on_demand", ON_DEMAND_COLUMN_DEFINITION),
            ],
            &present,
        )?;
        let select = json!({"type": "execute", "stmt": {
            "sql": SESSION_CELLS_OF_HOST_SQL, "args": [text_arg(host)],
        }});
        let results = self.pipeline(vec![select])?;
        Ok(rows_of(&results[0])
            .iter()
            .filter_map(Value::as_array)
            .cloned()
            .collect())
    }

    /// The session of another row on `row.host` whose directory is `row.dir`'s: the same path
    /// after `~` is expanded and the result is canonicalized (3.1, one row per host and dir).
    /// Host, session and dir are taken from the cells as they are: a row wrong in any other way
    /// (`args` not JSON, `updated_at` a mess) still holds its directory.
    ///
    /// This is the best effort of the machine that runs `set`, nothing more: `~` is expanded
    /// and links followed as they are *here*, which is what the host itself sees only when
    /// `set` runs on it. The check that counts is the one on read, on the host (`revalidate`).
    pub fn dir_in_use(&self, row: &SessionRow, home: &str) -> Result<Option<String>, String> {
        let select = json!({"type": "execute", "stmt": {
            "sql": SELECT_SESSIONS_OF_HOST_SQL, "args": [text_arg(&row.host)],
        }});
        let results = self.pipeline(vec![execute(CREATE_SESSIONS_SQL), select])?;
        let key = dir_key(&row.dir, home);
        Ok(rows_of(&results[1])
            .iter()
            .filter_map(claim)
            .find(|(host, session, dir)| {
                *host == row.host && *session != row.session && dir_key(dir, home) == key
            })
            .map(|(_, session, _)| session))
    }

    /// Create or replace one desired session, its squad included; the row's `updated_at` is
    /// stored as given. A second flagship of a squad is refused by the database (`UNIQUE_FAILED`
    /// in the error), however the check before the write came out.
    ///
    /// While a squad has two flagships the index is not there to refuse one, so no row is made a
    /// flagship then: refused here, nothing written. A row made a member, or put in no squad, is
    /// written: that is how a squad is mended; the index is tried again after, and the squads
    /// still doubled come back. That second try failing is not the write's failure (it is
    /// done): the squads come back as they were, and the next command tries again.
    pub fn upsert_session(
        &self,
        row: &SessionRow,
        membership: &Membership,
    ) -> Result<Vec<Doubled>, String> {
        let doubled = self.sessions_ready()?;
        if !doubled.is_empty() && membership.flagship {
            return Err(doubled_flagships(&doubled));
        }
        self.pipeline(vec![upsert_session_request(row, membership)])?;
        if doubled.is_empty() {
            return Ok(doubled);
        }
        Ok(self.one_flagship_index().unwrap_or(doubled))
    }

    /// Delete one desired session; `Ok(false)` when there was no such row.
    /// Rewrite the existing row (its host and session) if it was last written at `read_at`;
    /// whether it was.
    pub fn update_session(
        &self,
        row: &SessionRow,
        membership: &Membership,
        read_at: &str,
    ) -> Result<bool, String> {
        self.sessions_ready()?;
        let mut args = session_args(row, membership);
        args.push(text_arg(read_at));
        let update = json!({"type": "execute", "stmt": {"sql": UPDATE_SESSION_SQL, "args": args}});
        Ok(affected_rows(&self.pipeline(vec![update])?[0])? > 0)
    }

    pub fn remove_session(&self, host: &str, session: &str) -> Result<bool, String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_SESSION_SQL, "args": [text_arg(host), text_arg(session)],
        }});
        let results = self.pipeline(vec![execute(CREATE_SESSIONS_SQL), delete])?;
        Ok(affected_rows(&results[1])? > 0)
    }

    /// The hosts table as this build reads it: made if missing, and given the `caps` column a
    /// table of an older build lacks (another machine adding it first is no error).
    fn hosts_ready(&self) -> Result<(), String> {
        let results = self.pipeline(vec![
            execute(CREATE_HOSTS_SQL),
            execute("SELECT name FROM pragma_table_info('claudecat_fleet_hosts')"),
        ])?;
        let present = rows_of(&results[1])
            .iter()
            .any(|row| row.get(0).and_then(|v| v["value"].as_str()) == Some("caps"));
        if !present {
            match self.pipeline(vec![execute(
                "ALTER TABLE claudecat_fleet_hosts ADD COLUMN caps TEXT NOT NULL DEFAULT '[]'",
            )]) {
                Ok(_) => {}
                Err(e) if e.contains("duplicate column name") => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Every known host and how to reach it, ordered by host, each held to 3.2 again: one that
    /// cannot be used is `invalid` with the reason, and none is dropped.
    pub fn list_hosts(&self) -> Result<Vec<ListedHost>, String> {
        self.hosts_ready()?;
        self.list_hosts_read_only()
    }

    pub(crate) fn list_hosts_read_only(&self) -> Result<Vec<ListedHost>, String> {
        let results = self.pipeline(vec![execute(SELECT_HOSTS_SQL)])?;
        Ok(rows_of(&results[0]).iter().map(read_host_row).collect())
    }

    /// Create or replace how `row.host` is reached; the row's `updated_at` is stored as given.
    pub fn upsert_host(&self, row: &HostRow) -> Result<(), String> {
        self.hosts_ready()?;
        self.pipeline(vec![upsert_host_request(row)]).map(|_| ())
    }

    /// Delete one host; `Ok(false)` when there was no such row.
    pub fn remove_host(&self, host: &str) -> Result<bool, String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_HOST_SQL, "args": [text_arg(host)],
        }});
        let results = self.pipeline(vec![execute(CREATE_HOSTS_SQL), delete])?;
        Ok(affected_rows(&results[1])? > 0)
    }
}

/// A key (`host`, `session` for `rm`): non-empty, no whitespace, no control character.
pub fn check_key(what: &str, value: &str) -> Result<(), String> {
    if value.split_whitespace().count() == 1 && !value.chars().any(is_control) {
        Ok(())
    } else {
        Err(format!(
            "{what} must be non-empty and contain no whitespace or control characters"
        ))
    }
}

/// How the patrol reaches a host: `user@host[:port]` (3.2). `local` is not accepted: the primary
/// and the backup patrol read the same table, and `local` would have the backup run on itself
/// and record the result as another host's. A machine is reached over ssh when `row.host` is
/// not the reader's own name.
pub fn check_ssh(ssh: &str) -> Result<(), String> {
    if split_ssh(ssh).is_none() {
        return Err(format!(
            "ssh must be `user@host[:port]`: a user of A-Z a-z _ 0-9 . - (32 at most), a host of A-Z a-z 0-9 . - (253 at most) and a port 1-65535; `local` is not accepted, got {}",
            printable(ssh)
        ));
    }
    Ok(())
}

/// `user@host[:port]` in pieces; `None` for anything else.
pub(crate) fn split_ssh(ssh: &str) -> Option<(&str, &str, Option<u32>)> {
    let (user, rest) = ssh.split_once('@')?;
    let alnum_dot_dash = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
    let user_ok = |u: &str| {
        u.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && u.chars().count() <= 32
            && u.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
    };
    // the host has no `:` in it, so the last one starts the port
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    if rest.contains('@')
        || !user_ok(user)
        || host.is_empty()
        || host.chars().count() > 253
        || !host
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        || !host.chars().all(alnum_dot_dash)
    {
        return None;
    }
    let port = match port {
        None => None,
        Some(p) => {
            let n: u32 = p.parse().ok()?;
            if !p.bytes().all(|b| b.is_ascii_digit()) || !(1..=65535).contains(&n) {
                return None;
            }
            Some(n)
        }
    };
    Some((user, host, port))
}

/// A control character: C0, DEL or C1. It is never a value: typed into a pty, it acts before
/// any quote is parsed (4.5).
pub fn is_control(c: char) -> bool {
    matches!(c, '\u{0000}'..='\u{001f}' | '\u{007f}' | '\u{0080}'..='\u{009f}')
}

/// A bare name, `[A-Za-z0-9_-]+`: a launcher, or a flag's name after its `--`.
pub(crate) fn is_bare_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// What an env key of a row may be. ASCII only, so counted in bytes as in characters.
pub const ENV_KEY_RULE: &str = "must be 1-64 of A-Z 0-9 _ and start with A-Z or _";

/// An environment variable name a row may carry: `^[A-Z_][A-Z0-9_]{0,63}$`. The allowlist's
/// `[env]` keys are held to it too, so what a machine allows is what a row may name.
pub(crate) fn is_env_key(key: &str) -> bool {
    let b = key.as_bytes();
    b.len() <= 64
        && b.first()
            .is_some_and(|c| c.is_ascii_uppercase() || *c == b'_')
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// 3.1 for one row as written: the rules that need nothing but the row. `Err` names the field
/// and the rule it breaks.
pub fn check_row(row: &SessionRow) -> Result<(), String> {
    const NAME_SET: &str = "must be 1-64 of A-Z a-z 0-9 _ -";
    let rule = |what: &str, ok: bool, text: &str| {
        if ok {
            Ok(())
        } else {
            Err(format!("{what} {text}"))
        }
    };
    no_control("host", &row.host)?;
    rule("host", !row.host.is_empty(), "must not be empty")?;
    rule("session", is_name(&row.session), NAME_SET)?;
    if let Some(window) = &row.window {
        rule("window", is_name(window), NAME_SET)?;
    }
    dir_rule(&row.dir)?;
    no_control("name", &row.name)?;
    let length = row.name.chars().count();
    rule(
        "name",
        (1..=128).contains(&length),
        "must be 1-128 characters",
    )?;
    rule(
        "name",
        !row.name.starts_with('-'),
        "must not start with - (it would be read as a flag)",
    )?;
    rule(
        "launcher",
        is_bare_name(&row.launcher),
        "must be a bare name of A-Z a-z 0-9 _ -",
    )?;
    rule(
        "args",
        row.args.len().is_multiple_of(2),
        "must be flag and value pairs (a positional argument is not allowed)",
    )?;
    for pair in row.args.chunks(2) {
        rule(
            "args:",
            pair[0].strip_prefix("--").is_some_and(is_bare_name),
            "every flag must start with -- and be one word of A-Z a-z 0-9 _ -",
        )?;
        no_control("args value", &pair[1])?;
        // a value that starts with `-` could be read as a flag of the launcher, which the
        // allowlist has not seen (4.5)
        rule(
            "args value",
            !pair[1].starts_with('-'),
            "must not start with - (the launcher would read it as a flag)",
        )?;
    }
    for (key, value) in &row.env {
        rule(
            &format!("env key `{}`", printable(key)),
            is_env_key(key),
            ENV_KEY_RULE,
        )?;
        no_control(&format!("env value of `{}`", printable(key)), value)?;
        rule(
            &format!("env value of `{}`", printable(key)),
            value.len() <= 1024,
            "must be at most 1024 bytes",
        )?;
    }
    if let Some(nudge) = &row.nudge {
        check_nudge(nudge)?;
    }
    if let Some(notify) = &row.notify {
        parse_notify(notify)?;
    }
    if let Some(wake_on) = &row.wake_on {
        parse_wake_on(wake_on)?;
    }
    if let Some(group) = &row.group {
        rule("group", is_group(group), GROUP_RULE)?;
    }
    for alias in &row.aib_aliases {
        rule("aib-alias", is_aib_alias(alias), AIB_ALIAS_RULE)?;
    }
    if row.on_demand {
        crate::fleet_wake::on_demand::check(row)?;
    }
    rule(
        "updated_at",
        is_rfc3339_utc(&row.updated_at),
        "must be RFC 3339 UTC (2026-11-28T00:00:00Z)",
    )
}

/// What a row's group may be: a repo short name.
pub const GROUP_RULE: &str = "must be 1-32 of a-z 0-9 - and not start with -";
/// What each of a row's aib aliases may be: as a group, upper case allowed (`NUC`).
pub const AIB_ALIAS_RULE: &str = "must be 1-32 of A-Z a-z 0-9 - and not start with -";

fn is_group(s: &str) -> bool {
    is_aib_alias(s) && !s.bytes().any(|b| b.is_ascii_uppercase())
}

fn is_aib_alias(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The environment variable of the names an aib client answers to, its first name the reader its
/// reads are recorded as; and of the name its posts are signed with.
pub const AIB_NAME_KEY: &str = "AIB_NAME";
pub const AIB_AUTHOR_KEY: &str = "AIB_AUTHOR";

/// A name aib takes as a reader (`llm4cc`'s own rule): 1-64 of ASCII letters, digits, `-_.@`.
pub(crate) fn is_aib_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'))
}

/// The `AIB_NAME` claudecat makes for a row: the session first (it is the reader), then the
/// group and the aliases, a name given twice kept where it came first. `None` for a session that
/// is not an aib name: nothing is made up in its place, and `aib_left_out` says why.
pub fn generated_aib_name(
    session: &str,
    group: Option<&str>,
    aliases: &[String],
) -> Option<String> {
    if !is_aib_name(session) {
        return None;
    }
    let mut names = vec![session];
    for name in group.into_iter().chain(aliases.iter().map(String::as_str)) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Some(names.join(","))
}

/// Why a session gets no generated `AIB_NAME` and `AIB_AUTHOR`; `None` when it gets them.
pub fn aib_left_out(session: &str) -> Option<String> {
    (!is_aib_name(session)).then(|| {
        format!(
            "no AIB_NAME or AIB_AUTHOR is generated: session `{}` is not an aib name (1-64 of A-Z a-z 0-9 - _ . @)",
            printable(session)
        )
    })
}

/// The `AIB_NAME` a row's claude is started with: the row's own `--env AIB_NAME=…` when it has
/// one (as typed, `~` expanded as every env value is), else the generated one.
pub fn exported_aib_name(row: &SessionRow, home: &str) -> Option<String> {
    match row.env.get(AIB_NAME_KEY) {
        Some(own) => Some(expand(own, home)),
        None => generated_aib_name(&row.session, row.group.as_deref(), &row.aib_aliases),
    }
}

/// The env a row's claude is started with: the generated aib names, and over them the row's own
/// env, so a `--env AIB_NAME=…` or `--env AIB_AUTHOR=…` wins.
fn launch_env(row: &SessionRow) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Some(names) = generated_aib_name(&row.session, row.group.as_deref(), &row.aib_aliases) {
        env.insert(AIB_NAME_KEY.to_owned(), names);
        env.insert(AIB_AUTHOR_KEY.to_owned(), row.session.clone());
    }
    env.extend(row.env.clone());
    env
}

/// What a row's nudge may be: 1-500 characters, none a control character (a newline is one: the
/// line is typed, then Enter, and a second line would be a second message).
pub const NUDGE_RULE: &str = "must be 1-500 characters";
/// The 500 of `NUDGE_RULE` as a number: what is typed (prefix, a row's text and the sentence
/// `fleet_wake` appends) is held to it by shortening the appended sentence, never the row text.
pub const NUDGE_MAX_CHARS: usize = 500;

/// The nudge a row has when its `nudge` is NULL: typed, as one line, to wake a session stopped
/// after a compaction or an API error. It begins with the fixed wake prefix
/// (`fleet_wake::WAKE_PREFIX`): every line claudecat types into a claude begins with it, so
/// cort never takes a scheduled wake for the supervisor coming back.
pub const DEFAULT_NUDGE: &str = "[claudecat wake] this session stopped after a compaction or an API error. Continue the work in progress. This is a scheduled wake, not a reply from the user.";

/// `nudge` held to its rule. `Err` names the rule it breaks.
pub fn check_nudge(nudge: &str) -> Result<(), String> {
    no_control("nudge", nudge)?;
    if (1..=NUDGE_MAX_CHARS).contains(&nudge.chars().count()) {
        Ok(())
    } else {
        Err(format!("nudge {NUDGE_RULE}"))
    }
}

/// What a row's notify may be: where a failed wake is told.
pub const NOTIFY_RULE: &str = "must be aib:<board>:<to>, board and to each 1-64 of A-Z a-z 0-9 . _ , - and not starting with -";

/// A notify, `aib:<board>:<to>`: the board and to, each `[A-Za-z0-9._,-]{1,64}`. `Err` says the
/// rule; the text of a bad value is not echoed back (it is shown through `printable` where it is).
pub fn parse_notify(notify: &str) -> Result<(String, String), String> {
    // not starting with `-`: llm4cc would read it as a flag (as for a row's args values)
    let word = |s: &str| {
        (1..=64).contains(&s.len())
            && !s.starts_with('-')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b',' | b'-'))
    };
    match notify.split(':').collect::<Vec<_>>().as_slice() {
        ["aib", board, to] if word(board) && word(to) => {
            Ok(((*board).to_owned(), (*to).to_owned()))
        }
        _ => Err(format!("notify {NOTIFY_RULE}")),
    }
}

/// A wake_on, `aib:<board>:<to>`: parsed as a notify is (the same shape, the same names), and
/// saying so in its own words where it is refused.
/// A `to` with an empty name (`catgpu,`, `,x`, `a,,b`) is refused: it names nobody, and the
/// board's `To:` header leaves empty names out too, so it is a typo, not a choice.
pub fn parse_wake_on(wake_on: &str) -> Result<(String, String), String> {
    let (board, to) = parse_notify(wake_on).map_err(|_| format!("wake-on {NOTIFY_RULE}"))?;
    if to.split(',').any(str::is_empty) {
        return Err(
            "wake-on to has an empty name (a comma at its start or end, or two in a row)"
                .to_owned(),
        );
    }
    Ok((board, to))
}

fn no_control(what: &str, value: &str) -> Result<(), String> {
    if value.chars().any(is_control) {
        Err(format!("{what} must not contain control characters"))
    } else {
        Ok(())
    }
}

/// 1 to 64 characters of A-Z a-z 0-9 `_` `-`: a session or window name, which cannot name a
/// pane (`%3`) or a special target (`{last}`).
fn is_name(s: &str) -> bool {
    s.chars().count() <= 64 && is_bare_name(s)
}

/// `dir`: absolute or under `~`, and no control character. A path that starts with `-` is
/// neither, so it is never an option of `cd`.
pub(crate) fn dir_rule(dir: &str) -> Result<(), String> {
    no_control("dir", dir)?;
    if dir.starts_with('/') || dir.starts_with("~/") {
        Ok(())
    } else {
        Err("dir must be an absolute path or start with ~/".to_owned())
    }
}

/// `YYYY-MM-DDTHH:MM:SS[.fraction]Z`, and a real moment of the calendar: month 1-12, a day the
/// month has that year (leap years included), hour 0-23, minute and second 0-59.
fn is_rfc3339_utc(s: &str) -> bool {
    /// Year, month, day, hour, minute, second, when `s` has the shape; `None` for anything else.
    fn numbers(s: &str) -> Option<[u32; 6]> {
        let (date, time) = s.strip_suffix('Z')?.split_once('T')?;
        let (time, fraction) = match time.split_once('.') {
            Some((time, fraction)) => (time, Some(fraction)),
            None => (time, None),
        };
        if fraction.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        // a number of exactly `width` ASCII digits
        let number = |digits: &str, width: usize| {
            (digits.len() == width && digits.bytes().all(|b| b.is_ascii_digit()))
                .then(|| digits.parse().ok())
                .flatten()
        };
        let mut date = date.split('-');
        let year = number(date.next()?, 4)?;
        let month = number(date.next()?, 2)?;
        let day = number(date.next()?, 2)?;
        let mut clock = time.split(':');
        let hour = number(clock.next()?, 2)?;
        let minute = number(clock.next()?, 2)?;
        let second = number(clock.next()?, 2)?;
        (date.next().is_none() && clock.next().is_none())
            .then_some([year, month, day, hour, minute, second])
    }
    match numbers(s) {
        Some([year, month, day, hour, minute, second]) => {
            (1..=12).contains(&month)
                && (1..=days_in_month(year, month)).contains(&day)
                && hour <= 23
                && minute <= 59
                && second <= 59
        }
        None => false,
    }
}

/// How many days `month` has in `year`.
fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        // a leap year: every fourth, but not a century unless it is also a fourth of one
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        _ => 28,
    }
}

/// 3.1, then 4.6 against the allowlist of the machine that reads the row.
pub fn validate(row: &SessionRow, allow: &Allow, home: &str) -> Result<(), String> {
    check_row(row).and_then(|()| allow.check(row, home))
}

/// `dir` with `~` expanded, as the key "(host, dir) is unique" and the `dirs` allowlist compare
/// on: where the path really is, as far as the machine that checks can tell. A path that is
/// there is canonical (links and `..` resolved). One that is not made yet is its longest part
/// from the root that is there, canonical, with the rest tidied in text: so a directory still to
/// be made under `~/work` is compared by where `~/work` really is, as one that is made is --
/// through `~/work` or through a link to it, under a home that is a link itself (macOS's
/// `/var`, an automounted `/home`). A path of which nothing is there (another machine's
/// directory, read from here) is as `normalized_key` writes it.
pub fn dir_key(dir: &str, home: &str) -> String {
    let path = std::path::PathBuf::from(expand(dir, home));
    resolve_far(&path).map_or_else(
        || normalized_key(dir, home),
        |p| p.to_string_lossy().into_owned(),
    )
}

/// Where `path` really is, as far as it is there: the longest stretch of it from the root that
/// exists, as `canonicalize` gives it (links and `..` followed), then what comes after, tidied in
/// text as `tidy` does since nothing there can be asked. `None` where not even its first
/// component can be resolved, a relative path that is not there.
fn resolve_far(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::path::{Component, PathBuf};
    let parts: Vec<Component> = path.components().collect();
    for at in (1..=parts.len()).rev() {
        let Ok(there) = std::fs::canonicalize(parts[..at].iter().collect::<PathBuf>()) else {
            continue;
        };
        let mut key: Vec<OsString> = there
            .components()
            .map(|c| c.as_os_str().to_owned())
            .collect();
        for part in &parts[at..] {
            match part {
                // over what is not there: in text, and never above the root
                Component::ParentDir => {
                    if key.len() > 1 {
                        key.pop();
                    }
                }
                Component::CurDir => {}
                _ => key.push(part.as_os_str().to_owned()),
            }
        }
        return Some(key.iter().collect());
    }
    None
}

/// `dir` with `~` expanded (`home`) and the path tidied in text: nothing is read from the file
/// system. That is all that can be told of a path on another machine, whose links and whose
/// home are not this machine's.
pub fn normalized_key(dir: &str, home: &str) -> String {
    tidy(&expand(dir, home))
}

/// The path with `.`, repeated `/` and as many `..` as there are components to remove resolved.
fn tidy(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// Every row as read (`list_sessions` without the allowlist), each checked again: a row that
/// breaks a rule, or that a machine's allowlist does not allow, comes back `invalid` with the
/// reason; none is dropped. A row whose session is no aib name says too that no `AIB_NAME` is
/// generated for it (such a session breaks the name rule as well, so it is never started).
///
/// Then one row per host and directory (3.1), seen from the cells as they are whatever else is
/// wrong with a row, and every row of a directory that two rows name is `invalid`, each naming
/// the other. `self_host` is this machine's own name (`resolve_host()`). A row of that host is
/// compared by where its directory really is (`dir_key`: `~` is this machine's home, links
/// followed): this is the machine that would start the session, so this is the check that
/// counts. A row of another host is compared by its path as written only (`normalized_key`):
/// its links cannot be followed from here, and the reason of such a row says so.
pub fn revalidate(
    listed: Vec<Listed>,
    allow: &Allow,
    home: &str,
    self_host: Option<&str>,
) -> Vec<Listed> {
    let duplicated = duplicated_dirs(&listed, home, self_host);
    listed
        .into_iter()
        .zip(duplicated)
        .map(|(mut l, other)| {
            if l.reason.is_none() {
                if let Some(row) = l.unchecked_row() {
                    l.reason = validate(&row, allow, home).err();
                }
            }
            if let Some((dir, said)) = other {
                let said = format!("dir `{dir}` {said}");
                l.reason = Some(match l.reason {
                    Some(earlier) => format!("{earlier}; {said}"),
                    None => said,
                });
            }
            // an unreadable session (empty) has no name to speak of
            if !l.session.is_empty() {
                if let (Some(reason), Some(why)) = (&l.reason, aib_left_out(&l.session)) {
                    l.reason = Some(format!("{reason}; {why}"));
                }
            }
            l.state = if l.reason.is_some() { "invalid" } else { "ok" };
            l
        })
        .collect()
}

/// For each row of `listed` (in its order) that names a directory another row of its host
/// names too: its own `dir` as written, and the rest of the sentence. `None` for the others.
fn duplicated_dirs(
    listed: &[Listed],
    home: &str,
    self_host: Option<&str>,
) -> Vec<Option<(String, String)>> {
    // (host, session as written, key) of every row that has a directory, in the order read
    let claims: Vec<Option<(String, String, String)>> = listed
        .iter()
        .map(|l| {
            let key = match self_host {
                Some(me) if me == l.host => dir_key(l.dir.as_deref()?, home),
                _ => normalized_key(l.dir.as_deref()?, home),
            };
            Some((l.host.clone(), l.session.clone(), key))
        })
        .collect();
    (0..listed.len())
        .map(|i| {
            let Some((host, _, key)) = &claims[i] else {
                return None;
            };
            let others: Vec<String> = claims
                .iter()
                .enumerate()
                .filter(|(j, claim)| {
                    *j != i
                        && claim.as_ref().is_some_and(|(h, _, k)| h == host && k == key)
                })
                .map(|(_, claim)| {
                    let session = &claim.as_ref().unwrap().1;
                    if session.is_empty() {
                        "a row whose session cannot be read".to_owned()
                    } else {
                        format!("`{}`", printable(session))
                    }
                })
                .collect();
            if others.is_empty() {
                return None;
            }
            let dir = listed[i].dir.as_deref().map(printable)?;
            let how = if Some(host.as_str()) == self_host {
                "(one row per host and directory)".to_owned()
            } else {
                format!("(one row per host and directory; compared by path as written, not canonicalized on {host})")
            };
            let who = match others.as_slice() {
                [one] => format!("is already session {one}'s directory"),
                many => format!("is already the directory of sessions {}", many.join(", ")),
            };
            Some((dir, format!("{who} on this host {how}")))
        })
        .collect()
}

/// Rows as Turso sent them, or as the local copy of `session_cells` kept them, each read and
/// held to the rules again, as `list_sessions` holds a reply (3.1: the read side validates, the
/// local copy included). A row that breaks a rule, or that this machine's allowlist does not
/// allow, is `invalid` with the reason; none is dropped.
pub fn read_cells(
    cells: &[Value],
    allow: &Allow,
    home: &str,
    self_host: Option<&str>,
) -> Vec<Listed> {
    revalidate(
        cells.iter().map(read_session_row).collect(),
        allow,
        home,
        self_host,
    )
}

/// (host, session, dir) of a row as Turso sent it, when all three are text.
fn claim(row: &Value) -> Option<(String, String, String)> {
    Some((
        cell(row, 0).text()?.to_owned(),
        cell(row, 1).text()?.to_owned(),
        cell(row, 3).text()?.to_owned(),
    ))
}

/// `s` as one POSIX shell word: single-quoted, a `'` inside as `'\''`.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `dir` with a leading `~` replaced by `home`: a tilde inside quotes is not expanded.
pub(crate) fn expand(dir: &str, home: &str) -> String {
    match dir.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None if dir == "~" => home.to_owned(),
        None => dir.to_owned(),
    }
}

/// The whole line typed into an idle pane for `row` (4.4), for a row that `validate` accepted
/// and a pane whose shell is `shell`:
///
/// ```text
/// cd -- '<dir>' && env 'KEY=VALUE' … '<launcher>' <start flag> '-n' '<name>' <flag> '<value>'…
/// ```
///
/// `--` keeps a path that starts with `-` from being read as an option of `cd`. Every word is
/// one `quote()`d string. The env words sit before the launcher, the keys in the map's order
/// (sorted), a value under `~` expanded with `home` as the row's dir is: the row's env and the
/// generated `AIB_NAME` and `AIB_AUTHOR` (`launch_env`). A row with neither (its session is no
/// aib name) has no `env` word. `Err` for a shell the line is not written for (fish, anything
/// else).
pub fn pane_command(shell: Shell, row: &SessionRow, home: &str) -> Result<String, String> {
    if !shell.is_supported() {
        return Err(
            "the pane line is written for bash, zsh and sh only: fish reads `\\'` inside single quotes as an escape, which `quote()` is escaped out of, and of any other shell nothing is known"
                .to_owned(),
        );
    }
    let dir = quote(&expand(&row.dir, home));
    let env: Vec<String> = launch_env(row)
        .iter()
        .map(|(key, value)| quote(&format!("{key}={}", expand(value, home))))
        .collect();
    // what the pane runs: the env words under `env` before them (nothing when there is none),
    // then the launcher
    let program = if env.is_empty() {
        quote(&row.launcher)
    } else {
        format!("env {} {}", env.join(" "), quote(&row.launcher))
    };
    // Codex has a resume subcommand and no Claude -n/--continue flags.
    // Keep the allowlisted arguments on every path, including explicit restrictions.
    if row.launcher == "codex" {
        let mut words = vec![program];
        words.extend(row.args.iter().map(|arg| quote(arg)));
        match row.start {
            Start::New => {}
            Start::Continue => words.extend([quote("resume"), quote("--last")]),
            Start::Resume => words.extend([quote("resume"), quote("--"), quote(&row.name)]),
        }
        return Ok(format!("cd -- {dir} && {}", words.join(" ")));
    }
    // the program, `-n`, the name, then each flag and its value: every word one `quote()`d string
    let call = |lead: Vec<String>| -> String {
        lead.into_iter()
            .chain([quote("-n"), quote(&row.name)])
            .chain(row.args.iter().map(|arg| quote(arg)))
            .collect::<Vec<String>>()
            .join(" ")
    };
    let line = match row.start {
        // Nothing to continue: `claude --continue` exits 1 and opens nothing, so the same
        // pane then starts a new conversation (4.4). An on-demand claude that was killed (128
        // and more) starts no new one there: ensure starts it again in its conversation.
        Start::Continue if row.on_demand => format!(
            "cd -- {dir} && {{ {program} {} {} || {{ [ $? -eq 1 ] && {program} {}; }}; }}",
            quote("--continue"),
            call(Vec::new()),
            call(Vec::new())
        ),
        Start::Continue => format!(
            "cd -- {dir} && {{ {program} {} {} || {program} {}; }}",
            quote("--continue"),
            call(Vec::new()),
            call(Vec::new())
        ),
        Start::New => format!("cd -- {dir} && {program} {}", call(Vec::new())),
        Start::Resume => format!(
            "cd -- {dir} && {program} {}",
            call(vec![quote("--resume"), quote(&row.name)])
        ),
    };
    Ok(line)
}

/// How the `reason` of a row begins that has a cell this build could not read.
pub const CANNOT_BE_READ: &str = "cannot be read: ";

/// What stands for a value that is not shown.
pub const MASKED: &str = "***";

/// An env as it is shown (the table, `--json`, the `saved:` line): the value of a key whose name
/// holds `KEY`, `TOKEN` or `SECRET` is `***` (NUC 2026-12-09, aib claude-code #7995), so a row
/// that carries a credential does not print it. What is stored and typed is the value itself.
pub fn shown_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .map(|(key, value)| {
            // any case: a row whose key is not of the allowed shape is listed too, as invalid
            let upper = key.to_ascii_uppercase();
            let secret = ["KEY", "TOKEN", "SECRET"].iter().any(|w| upper.contains(w));
            let value = if secret {
                MASKED.to_owned()
            } else {
                value.clone()
            };
            (key.clone(), value)
        })
        .collect()
}

/// `Listed.env` as `--json` writes it: masked as `shown_env` says.
fn serialize_shown_env<S: serde::Serializer>(
    env: &Option<BTreeMap<String, String>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    env.as_ref().map(shown_env).serialize(serializer)
}

/// What a host's last snapshot said of one session's claude: the actual process state, as of
/// `snapshot_at`. Every field but `snapshot_at` is `None` where that snapshot told nothing of
/// it — a build older than the fields, or unreadable there.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ActualState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// That pid's start time (`stat` field 22), as the snapshot recorded it: what tells the pid
    /// from a later process that reused it. Internal to the listing's own comparison; never
    /// written out.
    #[serde(skip)]
    pub pid_start: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<String>,
    /// The id of the conversation the claude there is in; `None` where several run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// The raw pid-file `status` where `health` cannot be told because it is one the reporting
    /// build did not know (capped, as written); shown as `?<status>` in the HEALTH cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_unknown: Option<String>,
    /// The question an idle claude there stopped on, as the snapshot told it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// What the last wake of the session came to, while its episode lasts: `woken`,
    /// `cannot-wake` or `dialog-stuck`; `None` where none lasts or the snapshot is from a build
    /// before the wake.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flag: Option<String>,
    /// The classified program in front of the row's window pane, as the snapshot
    /// told it (`fleet_ensure::DesiredSession.program`); `None` where the snapshot
    /// told none (an older build, a shell in front, or a platform that cannot).
    /// Read by the coordinator capability check, and shown in the table's `ACTUAL` column
    /// (where present); it changes no `RUN`, health or flag judgement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// The snapshot's `updated_at`: the moment everything above was told at.
    pub snapshot_at: String,
}

/// The `run_reason` of a line whose host never pushed a snapshot, and of one that snapshot has
/// no word of: nothing is told, as against a report that could not be read.
pub(crate) const NO_SNAPSHOT: &str = "no snapshot for this host";
pub(crate) const NOT_IN_SNAPSHOT: &str = "no such session in the snapshot";

/// What a line's host report says of whether its claude runs now. `running` and `not_running`
/// are a fresh report's word; `stale` is an old report's, kept in `SessionsLine::last_seen`
/// where no reader can take it for now; `platform_not_reported` is a platform that never tells
/// its desired sessions (`fleet::desired` on macOS) and whose reporting build told no
/// `panes_told` either, however old its report; `not_told` is everything else that cannot be
/// said, with `run_reason` saying why.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    NotRunning,
    Stale,
    PlatformNotReported,
    NotTold,
}

/// One line of the `fleet sessions` listing: a desired row and what its host's last snapshot
/// said of the session that runs it — or, for a claude beyond the desired list, the snapshot's
/// word of it alone (there is no row: `row` is `None`, and `session` is the claude's own tmux
/// session).
#[derive(Clone, Debug)]
pub struct SessionsLine {
    pub row: Option<Listed>,
    /// Whose line it is: the row's host, or the host whose snapshot told of the claude.
    pub host: String,
    /// The tmux session the line is of: the row's session, or the claude's own.
    pub session: String,
    /// The directory: the row's `dir` as written, or the claude's cwd.
    pub dir: Option<String>,
    /// What the host's last snapshot said, where it is fresh enough to stand for now; `None`
    /// where it says nothing of this line — no snapshot for the host, none told of its desired
    /// sessions, no word of this (session, window), the snapshot table could not be read at
    /// all, the platform never tells, or the snapshot is stale (then `last_seen` holds it).
    pub actual: Option<ActualState>,
    /// What the host's last read of this line was, where that read is stale: what `actual`
    /// would have held then. `None` in every other state.
    pub last_seen: Option<ActualState>,
    /// Whether the claude runs now, as this line can tell it (`RunState`).
    pub run_state: RunState,
    /// Why a `not_told` line was not told: the host's `desired_sessions_error` where it has
    /// one, else no snapshot for the host, no such session in the snapshot, or the snapshots
    /// could not be read. `None` in every other state.
    pub run_reason: Option<String>,
    /// The host snapshot's `updated_at`, wherever the host has a snapshot at all, said of this
    /// line or not.
    pub snapshot_at: Option<String>,
    /// The `AIB_NAME` the row's claude would be started with (`note_aib`); `None` for none, for
    /// a line with no row, for a row that is not `ok` and for a row that cannot be read.
    pub aib_name: Option<String>,
    /// Whether the running claude has another `AIB_NAME` than that, so that a restart would
    /// change it (`note_aib`); `None` where it cannot be told.
    pub restart_to_apply: Option<bool>,
    /// `subscription` or `gateway`: which kind of login the claude the snapshot told of runs
    /// under, from the matching snapshot entry — the same entry that fills `actual`, or
    /// `last_seen` where the snapshot is stale (a stale line carries the stale snapshot's
    /// variant). `None` where no claude runs there, the variant cannot be told, or the
    /// snapshot told nothing of this line.
    pub variant: Option<String>,
    /// The model that claude runs with, where the snapshot told it without guessing; `None`
    /// as for `variant`. Informational only.
    pub model: Option<String>,
}

impl SessionsLine {
    #[allow(clippy::too_many_arguments)]
    fn from_row(
        row: Listed,
        actual: Option<ActualState>,
        last_seen: Option<ActualState>,
        run_state: RunState,
        run_reason: Option<String>,
        snapshot_at: Option<String>,
        variant: Option<String>,
        model: Option<String>,
    ) -> SessionsLine {
        SessionsLine {
            host: row.host.clone(),
            session: row.session.clone(),
            dir: row.dir.clone(),
            row: Some(row),
            actual,
            last_seen,
            run_state,
            run_reason,
            snapshot_at,
            aib_name: None,
            restart_to_apply: None,
            variant,
            model,
        }
    }
}

/// Whether a snapshot at `updated_at` is stale at `now`: older than `stale_secs`, or its moment
/// cannot be read — an age that cannot be told is never fresh. Exactly at the limit is not stale.
/// Further in the future than the limit is stale too: a clock that is ahead must not make an old
/// report look fresh for long; within the limit in the future counts as fresh.
fn report_is_stale(updated_at: &str, now: u64, stale_secs: u64) -> bool {
    parse_rfc3339_utc(updated_at).is_none_or(|t| now.abs_diff(t) > stale_secs)
}

/// Whether this snapshot's platform never tells its desired sessions: macOS, where `desired`
/// reads no process tree and tells `desired_sessions: None` with that error. A snapshot that
/// does tell them (a later build) is read as any other host's. Such a snapshot is read for
/// whether a claude runs below the row's tmux session from its `sessions` and `panes_told`
/// instead (below), where a build that told neither is `PlatformNotReported` as it always was.
fn platform_never_tells(snapshot: &crate::fleet::FleetSnapshot) -> bool {
    snapshot.os == "macos" && snapshot.desired_sessions.is_none()
}

/// Whether claude `cwd` is in the directory a row names, compared in text as the other-host
/// side compares (`normalized_key`: expanded and tidied, never canonicalized on a machine that
/// is not this one). The snapshot does not tell its host's home, so a `~/…` row is compared by
/// the path below the home -- the trailing components of `cwd` -- and an absolute row by the
/// whole tidied path; a cwd that could not be read (`?`) is in no directory that can be told.
/// The home-relative comparison is component by component: `~/a/x` ends at a component
/// boundary of `/Users/u/a/x`, where the `a/x` tail of `/Users/u/ba/x` is only the tail of the
/// `ba` component and is not it. This only picks among several claudes below one tmux
/// session, so a path below a same-named directory elsewhere can at worst pick the other
/// claude, never invent one.
fn cwd_matches_dir(cwd: &str, dir: &str) -> bool {
    if cwd.is_empty() || cwd == "?" {
        return false;
    }
    let cwd = tidy(cwd);
    match dir.strip_prefix("~/") {
        Some(rest) if !rest.is_empty() => {
            let rest = tidy(rest);
            let suffix: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
            let parts: Vec<&str> = cwd.split('/').filter(|p| !p.is_empty()).collect();
            !suffix.is_empty()
                && parts.len() >= suffix.len()
                && parts[parts.len() - suffix.len()..] == suffix[..]
        }
        _ => cwd == tidy(dir),
    }
}

/// What a platform that never tells its desired sessions (macOS) says of a row, from the
/// `sessions` its snapshot told with `panes_told` present: the claude below a pane of the
/// row's tmux session, where several run below it the one whose cwd is the row's directory,
/// else the lowest pid; no such claude where the pane list was read (`panes_told: true`); and
/// a state that says nothing (`running: None`, as a snapshot that told of a session but not
/// whether it runs does) where the pane list could not be read (`false`). `None` where the
/// snapshot told no `panes_told` at all -- a build before it had the field, read as the
/// platform that never tells, however its `sessions` read. HEALTH and ACTIVE are the claude's
/// own, where the build told them; WAKE and FLAG stay untold: nothing here knows them.
fn mac_actual(
    snapshot: &crate::fleet::FleetSnapshot,
    session: &str,
    dir: Option<&str>,
    at: &str,
) -> Option<ActualState> {
    let unknown = || ActualState {
        running: None,
        pid: None,
        pid_start: None,
        activity_at: None,
        session_id: None,
        health: None,
        health_unknown: None,
        question: None,
        wake: None,
        flag: None,
        program: None,
        snapshot_at: at.to_owned(),
    };
    let told = snapshot.panes_told?;
    let below: Vec<&crate::fleet::Session> = snapshot
        .sessions
        .iter()
        .filter(|s| s.tmux.as_deref() == Some(session))
        .collect();
    // the one in the row's directory where one can be told, else the lowest pid
    // of those, one whose own files were told before one of which nothing was: a claude below
    // another, or its helper, is told nothing of
    let first = |s: &&&crate::fleet::Session| {
        (
            s.health.is_none() && s.health_unknown.is_none() && s.activity_at.is_none(),
            s.pid,
        )
    };
    let pick = below
        .iter()
        .filter(|s| dir.is_some_and(|d| cwd_matches_dir(&s.cwd, d)))
        .min_by_key(first)
        .or_else(|| below.iter().min_by_key(first));
    if let Some(picked) = pick {
        return Some(ActualState {
            running: Some(true),
            pid: Some(picked.pid),
            pid_start: None,
            activity_at: picked.activity_at.clone(),
            // of several conversations, which one is the session's cannot be told
            session_id: match below.iter().filter(|s| s.session_id.is_some()).count() {
                1 => picked.session_id.clone(),
                _ => None,
            },
            health: picked.health.clone(),
            health_unknown: picked.health_unknown.clone(),
            question: picked.question.clone(),
            wake: None,
            flag: None,
            program: None,
            snapshot_at: at.to_owned(),
        });
    }
    if told {
        return Some(ActualState {
            running: Some(false),
            ..unknown()
        });
    }
    Some(unknown())
}

/// Join each desired row with its host's latest snapshot (`claudecat_fleet`, the same read
/// `fleet` uses) by (session, window), and collect the claudes the snapshots told of beyond the
/// desired list. `snapshots` `None`: the snapshot table could not be read (the caller says so
/// on stderr); nothing actual is then told. An undesired claude is a line of the host whose
/// snapshot said it, in the snapshots' order (by host, then as that host told them).
///
/// A snapshot older than `stale_secs` at `now` (or with an `updated_at` that cannot be read) is
/// stale: its word goes to `last_seen`, `actual` is `None`, and `run_state` is `Stale` — except
/// on a platform that never tells and told no `panes_told` (a build before it), which is
/// `PlatformNotReported` however old it is. A snapshot of such a platform that does tell
/// `panes_told` is read from its `sessions` (`mac_actual`) and goes stale as any other host's.
/// A fresh snapshot that says whether the claude runs is `Running`/`NotRunning`; everything else
/// that cannot be said is `NotTold`, with the reason in `run_reason`.
pub fn sessions_lines(
    rows: &[Listed],
    snapshots: Option<&[Row]>,
    now: u64,
    stale_secs: u64,
) -> (Vec<SessionsLine>, Vec<SessionsLine>) {
    // each host's snapshot, by host name
    let by_host: BTreeMap<&str, &Row> = snapshots
        .into_iter()
        .flatten()
        .map(|row| (row.host.as_str(), row))
        .collect();
    let lines = rows
        .iter()
        .map(|r| {
            let told = |d: &DesiredSession, at: &str| ActualState {
                running: d.running,
                pid: d.pid,
                pid_start: d.pid_start,
                activity_at: d.activity_at.clone(),
                session_id: d.session_id.clone(),
                health: d.health.clone(),
                health_unknown: d
                    .health_unknown
                    .as_deref()
                    .map(crate::fleet_actual::cap_unknown_status),
                question: d.question.clone(),
                wake: d.wake.clone(),
                flag: d.flag.clone(),
                program: d.program.clone(),
                snapshot_at: at.to_owned(),
            };
            let Some(row) = by_host.get(r.host.as_str()) else {
                let reason = if snapshots.is_none() {
                    "snapshots unreadable"
                } else {
                    NO_SNAPSHOT
                };
                return SessionsLine::from_row(
                    r.clone(),
                    None,
                    None,
                    RunState::NotTold,
                    Some(reason.to_owned()),
                    None,
                    None,
                    None,
                );
            };
            let at = row.updated_at.clone();
            let found = row
                .snapshot
                .desired_sessions
                .iter()
                .flatten()
                .find(|d| d.session == r.session && d.window.as_deref() == r.window.as_deref());
            // the variant and model of that same snapshot entry, fresh or stale: a stale
            // line carries the stale snapshot's, as its `last_seen` does
            let (variant, model) = found
                .map(|d| (d.variant.clone(), d.model.clone()))
                .unwrap_or((None, None));
            let entry = found.map(|d| told(d, &at));
            if platform_never_tells(&row.snapshot) {
                // a build that told no `panes_told` reports no sessions, as it always did,
                // however old its report is; one that did is read from its `sessions`, stale
                // as any other host's
                let Some(mac) = mac_actual(&row.snapshot, &r.session, r.dir.as_deref(), &at) else {
                    return SessionsLine::from_row(
                        r.clone(),
                        None,
                        None,
                        RunState::PlatformNotReported,
                        None,
                        Some(at),
                        variant,
                        model,
                    );
                };
                if report_is_stale(&at, now, stale_secs) {
                    return SessionsLine::from_row(
                        r.clone(),
                        None,
                        Some(mac),
                        RunState::Stale,
                        None,
                        Some(at),
                        variant,
                        model,
                    );
                }
                let (run_state, run_reason) = match mac.running {
                    Some(true) => (RunState::Running, None),
                    Some(false) => (RunState::NotRunning, None),
                    None => (
                        RunState::NotTold,
                        Some("the snapshot does not say whether it runs".to_owned()),
                    ),
                };
                return SessionsLine::from_row(
                    r.clone(),
                    Some(mac),
                    None,
                    run_state,
                    run_reason,
                    Some(at),
                    variant,
                    model,
                );
            }
            if report_is_stale(&at, now, stale_secs) {
                return SessionsLine::from_row(
                    r.clone(),
                    None,
                    entry,
                    RunState::Stale,
                    None,
                    Some(at),
                    variant,
                    model,
                );
            }
            let Some(actual) = entry else {
                let reason = match (
                    &row.snapshot.desired_sessions,
                    &row.snapshot.desired_sessions_error,
                ) {
                    (None, Some(error)) => error.clone(),
                    (None, None) => "the snapshot told nothing of its desired sessions".to_owned(),
                    _ => NOT_IN_SNAPSHOT.to_owned(),
                };
                return SessionsLine::from_row(
                    r.clone(),
                    None,
                    None,
                    RunState::NotTold,
                    Some(reason),
                    Some(at),
                    variant,
                    model,
                );
            };
            let (run_state, run_reason) = match actual.running {
                Some(true) => (RunState::Running, None),
                Some(false) => (RunState::NotRunning, None),
                None => (
                    RunState::NotTold,
                    Some("the snapshot does not say whether it runs".to_owned()),
                ),
            };
            SessionsLine::from_row(
                r.clone(),
                Some(actual),
                None,
                run_state,
                run_reason,
                Some(at),
                variant,
                model,
            )
        })
        .collect();
    let undesired = snapshots
        .into_iter()
        .flatten()
        .flat_map(|row| {
            let platform = platform_never_tells(&row.snapshot);
            let stale = !platform && report_is_stale(&row.updated_at, now, stale_secs);
            row.snapshot
                .undesired_sessions
                .iter()
                .flatten()
                // a desired row for the same (host, session) already carries this claude on
                // its own line (from this snapshot's word, or told not told where the row is
                // newer than the snapshot): the stale undesired line is not a second one
                .filter(|u| {
                    !rows
                        .iter()
                        .any(|r| r.host == row.host && r.session == u.tmux)
                })
                .map(move |u| {
                    let told = ActualState {
                        running: Some(u.running),
                        pid: Some(u.pid),
                        pid_start: None,
                        activity_at: u.activity_at.clone(),
                        session_id: u.session_id.clone(),
                        health: u.health.clone(),
                        health_unknown: u
                            .health_unknown
                            .as_deref()
                            .map(crate::fleet_actual::cap_unknown_status),
                        question: u.question.clone(),
                        wake: None,
                        flag: Some(u.flag.clone()),
                        program: None,
                        snapshot_at: row.updated_at.clone(),
                    };
                    let (actual, last_seen, run_state) = if platform {
                        (None, None, RunState::PlatformNotReported)
                    } else if stale {
                        (None, Some(told), RunState::Stale)
                    } else if u.running {
                        (Some(told), None, RunState::Running)
                    } else {
                        (Some(told), None, RunState::NotRunning)
                    };
                    SessionsLine {
                        row: None,
                        host: row.host.clone(),
                        session: u.tmux.clone(),
                        dir: u.cwd.clone(),
                        actual,
                        last_seen,
                        run_state,
                        run_reason: None,
                        snapshot_at: Some(row.updated_at.clone()),
                        aib_name: None,
                        restart_to_apply: None,
                        // as the snapshot told it (classified by the reporting host), stale
                        // or fresh alike, as `last_seen`/`actual` carry the rest of its word
                        variant: u.variant.clone(),
                        model: u.model.clone(),
                    }
                })
        })
        .collect();
    (lines, undesired)
}

/// Fill in each row line's `aib_name`, and `restart_to_apply` where it can be told: a row that
/// is `ok`, of this machine (`me`; a pid of another host's snapshot names nothing here), with a
/// claude's pid told and a name to export, whose process's environment `running` can read. A
/// stale line's pid is in `last_seen`, not `actual`, so it is never compared: what ran when the
/// snapshot was taken says nothing of what is running now.
/// `running` answers `None` when it cannot, and `Some(None)` for an environment with no
/// `AIB_NAME`. It is given the pid's recorded start (`pid_start`, `None` where the snapshot told
/// none) beside the pid, so a pid reused since the snapshot is told apart from the claude the
/// snapshot saw. Only looked at: nothing is restarted or signalled.
///
/// A row that is not `ok` gets neither: `fleet ensure` would not start it, so what it would
/// export is nothing, and what its running claude carries is not its to compare.
pub fn note_aib(
    lines: &mut [SessionsLine],
    home: &str,
    me: Option<&str>,
    running: &dyn Fn(u32, Option<u64>) -> Option<Option<String>>,
) {
    for line in lines {
        let Some(listed) = &line.row else {
            continue;
        };
        line.aib_name = listed.row().and_then(|row| exported_aib_name(&row, home));
        line.restart_to_apply = (|| {
            if me != Some(line.host.as_str()) {
                return None;
            }
            let wanted = exported_aib_name(&listed.row()?, home)?;
            let actual = line.actual.as_ref()?;
            let has = running(actual.pid?, actual.pid_start)?;
            Some(has.as_deref() != Some(wanted.as_str()))
        })();
    }
}

/// What FLAG says of a line whose running claude does not have the `AIB_NAME` its row exports.
pub const RESTART_TO_APPLY: &str = "restart-to-apply";

/// The sessions table: SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY
/// WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON, then what the hosts' last snapshots said actually runs there: RUN ACTUAL PID
/// ACTIVE HEALTH WAKE FLAG VARIANT SNAP. ROW is the row's validity (`ok` or `invalid`; `-`: no row, a
/// claude beyond the desired list). NUDGE is `default` for a row with none of its own, NOTIFY
/// and WAKE_ON `-` for the log only and no board wake. GROUP and ALIASES (comma-separated) are `-`
/// for none; AIB_NAME is what the row would export. FLAG is the snapshot's, with
/// `restart-to-apply` added (`note_aib`); on a disabled row (`EN` 0) the snapshot's
/// `desired-not-running` is shown as `disabled` instead, never as an absence alarm (the JSON
/// still carries the snapshot's own flag). ACTUAL is the program in front of the pane as the
/// snapshot classified it (`claude`/`codex`/another program's comm), `-` where none is told
/// (a shell in front, an older build, a platform that cannot), and `-*` on a stale line,
/// whose stale program is not shown as now. VARIANT is which kind of login the snapshot's claude
/// runs under (`gateway`/`subscription`), suffixed `/<model>` where the model is told, `-`
/// where the variant is unknown; a stale line shows its stale snapshot's, as RUN does. RUN is `yes` or `no` where a fresh report said so,
/// `? (yes 3h ago)`/`? (no 3h ago)` where a stale one did then (`?` where it did not say),
/// `n/a` where the reporting build does not report it yet (a platform that never tells its
/// desired sessions, told of no `panes_told`), and `-` where it was not told; a stale
/// line's PID, ACTIVE, HEALTH, WAKE and FLAG are `-`, its `last_seen` being not now. ACTIVE and
/// SNAP are ages, SNAP wherever the host has a snapshot, said of this line or not; HEALTH is
/// `?<status>` where the health cannot be told because the reporting build did
/// not know the claude's pid-file status (`health_unknown`); everything not told is `-`. On a
/// Mac RUN says only that a claude is below a pane of that tmux session, not that it is in the
/// foreground. Under
/// the table, one line says a reporting build does not report it yet where one was shown, and a
/// legend for `?` where a stale line was. Every
/// cell goes through `printable`, `args` and `env` (masked, `shown_env`) as JSON included: JSON
/// escapes C0 itself, and would let DEL and C1 through as they are.
pub fn render_sessions_table(lines: &[SessionsLine], now: u64) -> String {
    let mut out = align(&sessions_cells(lines, now));
    out.push_str(&sessions_notes(lines, true));
    out
}

/// The listing a person reads first: which session, whether it is to run and does, since when it is
/// quiet, the model its row gives it, and what is wrong with it. Every other column is in
/// `render_sessions_table` (`--wide`).
pub fn render_sessions_short(lines: &[SessionsLine], now: u64) -> String {
    let wide = sessions_cells(lines, now);
    let at = |name: &str| wide[0].iter().position(|h| h == name);
    let kept: Vec<usize> = ["SQUAD", "HOST", "SESSION", "EN", "RUN", "ACTIVE"]
        .iter()
        .filter_map(|name| at(name))
        .collect();
    let mut cells: Vec<Vec<String>> = wide
        .iter()
        .map(|row| kept.iter().map(|i| row[*i].clone()).collect())
        .collect();
    cells[0].extend(["MODEL".to_owned(), "PROBLEM".to_owned()]);
    for (cells, line) in cells.iter_mut().skip(1).zip(lines) {
        cells.push(row_model(line).map_or_else(|| "-".to_owned(), printable));
        cells.push(problems(line).join(", "));
    }
    let mut out = align(&cells);
    out.push_str(&sessions_notes(lines, false));
    if lines.iter().any(|l| l.row.is_none()) {
        out.push_str("EN -: runs, but is not in the list\n");
    }
    out.push_str("MODEL is what the row gives; all columns: --wide\n");
    out
}

/// The `--model` among the row's flags: what the session is started with next.
fn row_model(line: &SessionsLine) -> Option<&str> {
    line.row
        .as_ref()?
        .args
        .as_ref()?
        .as_chunks::<2>()
        .0
        .iter()
        .find(|pair| pair[0] == "--model")
        .map(|pair| pair[1].as_str())
}

/// What needs somebody: a row that may not be used, a health other than working or waiting, a wake
/// that did not help, and the flags. That a session is not in the list is said by its EN.
fn problems(line: &SessionsLine) -> Vec<String> {
    use crate::fleet_actual::{BUSY, IDLE, IDLE_SHELLS};
    let mut out = Vec::new();
    if let Some(row) = line.row.as_ref().filter(|r| r.state != "ok") {
        out.push(
            row.reason
                .as_deref()
                .map_or("invalid".to_owned(), printable),
        );
    }
    if let Some(actual) = &line.actual {
        out.extend(
            actual
                .health
                .as_deref()
                .filter(|h| ![BUSY, IDLE, IDLE_SHELLS].contains(h))
                .map(printable),
        );
        // a status this build does not know may be anything
        out.extend(actual.health_unknown.as_deref().map(|unknown| {
            format!(
                "?{}",
                printable(&crate::fleet_actual::cap_unknown_status(unknown))
            )
        }));
        out.extend(
            actual
                .wake
                .as_deref()
                .map(|w| format!("wake: {}", printable(w))),
        );
    }
    out.extend(shown_flags(line).into_iter().filter(|f| {
        let beyond = line.row.is_none() && f == crate::fleet_ensure::RUNNING_NOT_DESIRED;
        !beyond && f != "disabled" && f != crate::fleet_ensure::CLOSED
    }));
    out
}

/// The flags of a line as shown.
fn shown_flags(line: &SessionsLine) -> Vec<String> {
    // a disabled row is never shown as an absence alarm: the snapshot's
    // `desired-not-running` (told before the row was disabled, say) reads
    // `disabled` here; the JSON keeps the snapshot's own flag
    let disabled = line.row.as_ref().and_then(|r| r.enabled) == Some(false);
    line.actual
        .as_ref()
        .and_then(|a| {
            a.flag.as_deref().map(|f| {
                if disabled && f == crate::fleet_ensure::DESIRED_NOT_RUNNING {
                    "disabled".to_owned()
                } else {
                    printable(f)
                }
            })
        })
        .into_iter()
        .chain((line.restart_to_apply == Some(true)).then(|| RESTART_TO_APPLY.to_owned()))
        .collect()
}

/// Every column of the listing, its header first.
fn sessions_cells(lines: &[SessionsLine], now: u64) -> Vec<Vec<String>> {
    const HEADER: [&str; 28] = [
        "SQUAD", "HOST", "SESSION", "WINDOW", "START", "NAME", "DIR", "LAUNCHER", "ARGS", "ENV",
        "NUDGE", "NOTIFY", "WAKE_ON", "GROUP", "ALIASES", "AIB_NAME", "EN", "ROW", "REASON", "RUN",
        "ACTUAL", "PID", "ACTIVE", "HEALTH", "WAKE", "FLAG", "VARIANT", "SNAP",
    ];
    let dash = || "-".to_owned();
    let cell = |v: &Option<String>| printable(v.as_deref().unwrap_or("-"));
    let age = |at: Option<&str>| {
        at.and_then(parse_rfc3339_utc)
            .map(|t| format_age(now.saturating_sub(t)))
            .unwrap_or_else(dash)
    };
    let mut cells: Vec<Vec<String>> = vec![HEADER.map(str::to_owned).to_vec()];
    for line in lines {
        let row = line.row.as_ref();
        let actual = line.actual.as_ref();
        let told = |what: &dyn Fn(&ActualState) -> Option<String>| {
            actual
                .and_then(what)
                .map(|x| printable(&x))
                .unwrap_or_else(dash)
        };
        let squad = row
            .and_then(|r| r.squad.as_ref().map(|s| (printable(s), r.flagship)))
            .map(
                |(squad, flagship)| {
                    if flagship {
                        format!("{squad}*")
                    } else {
                        squad
                    }
                },
            )
            .unwrap_or_else(dash);
        cells.push(vec![
            squad,
            printable(&line.host),
            printable(&line.session),
            row.map(|r| cell(&r.window)).unwrap_or_else(dash),
            row.and_then(|r| r.start)
                .map(|s| s.as_str().to_owned())
                .unwrap_or_else(dash),
            row.map(|r| cell(&r.name)).unwrap_or_else(dash),
            cell(&line.dir),
            row.map(|r| cell(&r.launcher)).unwrap_or_else(dash),
            row.map(|r| {
                r.args
                    .as_ref()
                    .map(|a| printable(&serde_json::to_string(a).unwrap_or_default()))
                    .unwrap_or_else(dash)
            })
            .unwrap_or_else(dash),
            row.map(|r| {
                r.env
                    .as_ref()
                    .map(|e| printable(&serde_json::to_string(&shown_env(e)).unwrap_or_default()))
                    .unwrap_or_else(dash)
            })
            .unwrap_or_else(dash),
            // a row that could not be read has no nudge to tell; one with none of its own has
            // the default
            row.map(|r| match (&r.nudge, r.state) {
                (Some(nudge), _) => printable(nudge),
                (None, "ok") => "default".to_owned(),
                (None, _) => "-".to_owned(),
            })
            .unwrap_or_else(dash),
            row.map(|r| cell(&r.notify)).unwrap_or_else(dash),
            row.map(|r| cell(&r.wake_on)).unwrap_or_else(dash),
            row.map(|r| cell(&r.group)).unwrap_or_else(dash),
            row.and_then(|r| r.aib_aliases.as_ref())
                .filter(|a| !a.is_empty())
                .map_or_else(dash, |a| printable(&a.join(","))),
            cell(&line.aib_name),
            row.and_then(|r| r.enabled)
                .map(|e| u8::from(e).to_string())
                .unwrap_or_else(dash),
            row.map(|r| r.state.to_owned()).unwrap_or_else(dash),
            row.and_then(|r| r.reason.as_deref().map(printable))
                .unwrap_or_default(),
            match line.run_state {
                RunState::Running => "yes".to_owned(),
                RunState::NotRunning
                    if actual.and_then(|a| a.flag.as_deref())
                        == Some(crate::fleet_ensure::CLOSED) =>
                {
                    crate::fleet_ensure::CLOSED.to_owned()
                }
                RunState::NotRunning => "no".to_owned(),
                RunState::PlatformNotReported => "n/a".to_owned(),
                RunState::NotTold => dash(),
                RunState::Stale => {
                    let was = match line.last_seen.as_ref().and_then(|a| a.running) {
                        Some(true) => Some("yes"),
                        Some(false) => Some("no"),
                        None => None,
                    };
                    match was {
                        Some(word) => match line.snapshot_at.as_deref().and_then(parse_rfc3339_utc)
                        {
                            Some(t) => {
                                format!("? ({word} {} ago)", format_age(now.saturating_sub(t)))
                            }
                            None => format!("? ({word})"),
                        },
                        None => "?".to_owned(),
                    }
                }
            },
            // the program in front of the pane, as classified by the reporting host: told
            // whether or not its claude runs (RUN's question). `-` where untold; a stale
            // line's is `-*`, never the stale snapshot's program dressed up as now
            if line.run_state == RunState::Stale {
                "-*".to_owned()
            } else {
                told(&|a| a.program.clone())
            },
            actual
                .and_then(|a| a.pid)
                .map_or_else(dash, |pid| pid.to_string()),
            age(actual.and_then(|a| a.activity_at.as_deref())),
            // the health, or where it cannot be told for an unknown status, that status as
            // `?<status>` (capped, printable — both here and in `sessions_lines`)
            actual
                .and_then(|a| a.health.clone())
                .map(|h| printable(&h))
                .or_else(|| {
                    actual
                        .and_then(|a| a.health_unknown.as_deref())
                        .map(|unknown| {
                            format!(
                                "?{}",
                                printable(&crate::fleet_actual::cap_unknown_status(unknown))
                            )
                        })
                })
                .unwrap_or_else(dash),
            told(&|a| a.wake.clone()),
            {
                let flags = shown_flags(line);
                if flags.is_empty() {
                    dash()
                } else {
                    flags.join(",")
                }
            },
            // which kind of login the snapshot's claude runs under, suffixed with its model
            // where told (`gateway/meta/muse-ember-1.1:free`); `-` where unknown. A stale
            // line shows its stale snapshot's, as RUN shows what ran then.
            {
                let base = line.variant.as_deref().map(printable).unwrap_or_else(dash);
                match &line.model {
                    Some(model) => format!("{base}/{}", printable(model)),
                    None => base,
                }
            },
            // the snapshot's age wherever the host has one, said of this line or not
            age(line
                .snapshot_at
                .as_deref()
                .or_else(|| actual.map(|a| a.snapshot_at.as_str()))),
        ]);
    }
    cells
}

/// What the marks of the RUN column mean, where they are in the listing.
fn sessions_notes(lines: &[SessionsLine], wide: bool) -> String {
    let mut out = String::new();
    if lines
        .iter()
        .any(|l| l.run_state == RunState::PlatformNotReported)
    {
        out.push_str("n/a: the reporting build does not report sessions yet\n");
    }
    if lines.iter().any(|l| l.run_state == RunState::Stale) {
        out.push_str(if wide {
            "? = stale report: RUN is what the last report said (see SNAP), not what runs now; ACTUAL -* = unknown then\n"
        } else {
            "? = stale report: RUN is what the last report said and how long ago, not what runs now\n"
        });
    }
    out
}

/// The hosts table: HOST SSH CAPS STATE REASON.
pub fn render_hosts_table(rows: &[ListedHost]) -> String {
    const HEADER: [&str; 5] = ["HOST", "SSH", "CAPS", "STATE", "REASON"];
    let mut cells: Vec<Vec<String>> = vec![HEADER.map(str::to_owned).to_vec()];
    for r in rows {
        cells.push(vec![
            printable(&r.host),
            printable(r.ssh.as_deref().unwrap_or("-")),
            r.caps
                .as_ref()
                .filter(|c| !c.is_empty())
                .map_or_else(|| "-".to_owned(), |c| c.join(",")),
            r.state.to_owned(),
            r.reason.as_deref().map(printable).unwrap_or_default(),
        ]);
    }
    align(&cells)
}

/// The lines as JSON, to be read by a person or a terminal: each row as it always was, with
/// `aib_name`, `restart_to_apply` (`null` where it cannot be told), `variant` and `model`
/// (the snapshot entry's, `null` where unknown), `run_state`
/// (`running`/`not_running`/`stale`/`platform_not_reported`/`not_told`), `run_reason` (`null`
/// unless `not_told`), `snapshot_at` (the host snapshot's moment, `null` where the host has
/// none) and `actual` — what the host's last snapshot said of the session, or `null` where that
/// snapshot says nothing of the line or is stale. Where stale, `actual` is `null` and
/// `last_seen` holds what it would have held, so no reader can take an old `running: true` for
/// now; elsewhere `last_seen` is `null`. A line beyond the desired list has no row: its `state` is `null`
/// and `actual` carries `running-not-desired` — in `last_seen` instead where that snapshot is stale,
/// its `actual` being `null`. Every control character inside a string is shown
/// as `\u{…}`, as the table shows it: JSON's own escapes cover C0 only, and would let DEL and
/// C1 through as they are.
pub fn render_sessions_json(lines: &[SessionsLine]) -> String {
    let values: Vec<Value> = lines.iter().map(|l| line_value(l, None)).collect();
    shown_json(&values)
}

/// The lines as JSON with the supervisor's state (`fleet_afk`) in every row. The output stays
/// the array of rows it always was: wrapping it in an object for a top-level `supervisor`
/// would break every reader that parses an array, so the object rides in each row instead.
pub fn render_sessions_json_with_supervisor(lines: &[SessionsLine], supervisor: &Value) -> String {
    let values: Vec<Value> = lines
        .iter()
        .map(|l| line_value(l, Some(supervisor)))
        .collect();
    shown_json(&values)
}

/// One line as the JSON above writes it, with `supervisor` where one is given.
fn line_value(line: &SessionsLine, supervisor: Option<&Value>) -> Value {
    let mut value = match &line.row {
        Some(row) => serde_json::to_value(row).unwrap_or(Value::Null),
        None => {
            let mut value = json!({
                "host": line.host,
                "session": line.session,
                "enabled": Value::Null,
                "nudge": Value::Null,
                "notify": Value::Null,
                "wake_on": Value::Null,
                "group": Value::Null,
                "squad": Value::Null,
                "flagship": false,
                "state": Value::Null,
            });
            if let Some(dir) = &line.dir {
                value["dir"] = json!(dir);
            }
            value
        }
    };
    if let Some(supervisor) = supervisor {
        value["supervisor"] = supervisor.clone();
    }
    value["aib_name"] = json!(line.aib_name);
    value["restart_to_apply"] = json!(line.restart_to_apply);
    // always told, `null` where unknown, as `restart_to_apply` above
    value["variant"] = json!(line.variant);
    value["model"] = json!(line.model);
    value["run_state"] = json!(line.run_state);
    value["run_reason"] = json!(line.run_reason);
    value["snapshot_at"] = json!(line.snapshot_at);
    value["actual"] = line.actual.as_ref().map_or(Value::Null, |a| {
        serde_json::to_value(a).unwrap_or(Value::Null)
    });
    value["last_seen"] = line.last_seen.as_ref().map_or(Value::Null, |a| {
        serde_json::to_value(a).unwrap_or(Value::Null)
    });
    value
}

/// The hosts as JSON, as `render_sessions_json` writes the sessions.
pub fn render_hosts_json(rows: &[ListedHost]) -> String {
    shown_json(rows)
}

pub(crate) fn shown_json<T: Serialize>(rows: &[T]) -> String {
    serde_json::to_string_pretty(&shown_value(rows)).unwrap_or_else(|_| "[]".into())
}

/// `value` as JSON with every control character inside a string shown as `\u{…}`.
pub(crate) fn shown_value<T: Serialize + ?Sized>(value: &T) -> Value {
    fn show(value: &mut Value) {
        match value {
            Value::String(text) => *text = printable(text),
            Value::Array(items) => items.iter_mut().for_each(show),
            Value::Object(map) => map.values_mut().for_each(show),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(value).unwrap_or(Value::Null);
    show(&mut value);
    value
}

#[cfg(test)]
mod tests {
    #[test]
    fn env_values_of_key_token_and_secret_names_are_masked_when_shown() {
        let env: BTreeMap<String, String> = [
            ("CLAUDE_CONFIG_DIR", "~/.claude-work"),
            ("ANTHROPIC_API_KEY", "sk-abc"),
            ("GH_TOKEN", "ghp-x"),
            ("MY_SECRET_DIR", "/s"),
            ("api_key", "sk-lower"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let shown = shown_env(&env);
        assert_eq!(shown["CLAUDE_CONFIG_DIR"], "~/.claude-work");
        for key in ["ANTHROPIC_API_KEY", "GH_TOKEN", "MY_SECRET_DIR", "api_key"] {
            assert_eq!(shown[key], MASKED, "{key}");
        }
        let json = serde_json::to_string(&serialize_probe(Some(env))).unwrap();
        assert!(
            !json.contains("sk-abc") && !json.contains("ghp-x"),
            "{json}"
        );
        assert!(json.contains("~/.claude-work"), "{json}");
    }

    #[derive(Serialize)]
    struct Probe {
        #[serde(serialize_with = "serialize_shown_env")]
        env: Option<BTreeMap<String, String>>,
    }

    fn serialize_probe(env: Option<BTreeMap<String, String>>) -> Probe {
        Probe { env }
    }

    use super::*;
    use crate::fleet_allow::{parse_allow, DEFAULT_LAUNCHER};
    use crate::fleet_ensure::UndesiredSession;
    use std::fs;
    use std::process::Command;

    /// A row that breaks no rule.
    fn base() -> SessionRow {
        SessionRow {
            host: "nuc".into(),
            session: "bsrnuc".into(),
            window: None,
            dir: "~/c/agent-portal-tpm".into(),
            name: "Bsr nuc".into(),
            start: Start::Continue,
            launcher: "claude".into(),
            args: vec!["--remote-control".into(), "finance-engineering".into()],
            env: BTreeMap::new(),
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: Vec::new(),
            on_demand: false,
            enabled: true,
            updated_at: "2026-11-20T00:00:00Z".into(),
            squad: None,
        }
    }

    fn text(v: &str) -> Value {
        json!({"type":"text","value":v})
    }

    /// `base()`'s row as Turso sends it, under session `session`, with `edit` applied.
    fn read(session: &str, edit: impl FnOnce(&mut Vec<Value>)) -> Listed {
        let r = base();
        let mut c = vec![
            text(&r.host),
            text(session),
            json!({"type":"null"}),
            text(&r.dir),
            text(&r.name),
            text(r.start.as_str()),
            text(&r.launcher),
            text(&serde_json::to_string(&r.args).unwrap()),
            json!({"type":"integer","value":"1"}),
            text(&r.updated_at),
        ];
        edit(&mut c);
        read_session_row(&Value::Array(c))
    }

    #[test]
    fn session_window_dir_name_launcher_args_and_updated_at_are_checked() {
        assert_eq!(check_row(&base()), Ok(()));
        type Change = fn(&mut SessionRow);
        let cases: Vec<(&str, Change)> = vec![
            ("host", |r| r.host = "a\u{3}b".into()),
            ("host", |r| r.host.clear()),
            ("session", |r| r.session = "bsrgpu:claude".into()),
            ("session", |r| r.session.clear()),
            ("session", |r| r.session = "s".repeat(65)),
            ("session", |r| r.session = "a b".into()),
            ("window", |r| r.window = Some("a:b".into())),
            ("window", |r| r.window = Some("%3".into())),
            ("window", |r| r.window = Some(String::new())),
            ("dir", |r| r.dir = "relative/x".into()),
            ("dir", |r| r.dir = "~other/x".into()),
            ("dir", |r| r.dir = "~".into()),
            ("dir", |r| r.dir = "-rf".into()),
            ("dir", |r| r.dir = "/x\u{7f}".into()),
            ("name", |r| r.name.clear()),
            ("name", |r| r.name = "n".repeat(129)),
            ("name", |r| r.name = "-x".into()),
            ("name", |r| r.name = "a\u{0}b".into()),
            ("name", |r| r.name = "a\u{1f}b".into()),
            ("name", |r| r.name = "a\u{7f}b".into()),
            ("name", |r| r.name = "a\u{80}b".into()),
            ("name", |r| r.name = "a\u{9f}b".into()),
            ("launcher", |r| r.launcher = "./claude".into()),
            ("launcher", |r| r.launcher = "/bin/sh".into()),
            ("launcher", |r| r.launcher = "claude --x".into()),
            ("launcher", |r| r.launcher.clear()),
            ("args", |r| r.args = vec!["--remote-control".into()]),
            ("args", |r| r.args = vec!["finance-engineering".into()]),
            ("args", |r| r.args = vec!["-n".into(), "x".into()]),
            ("args", |r| {
                r.args = vec!["--remote-control".into(), "a\u{3}b".into()]
            }),
            ("args value", |r| {
                r.args = vec!["--remote-control".into(), "-x".into()]
            }),
            ("args value", |r| {
                r.args = vec!["--remote-control".into(), "--x".into()]
            }),
            ("env key", |r| {
                r.env = BTreeMap::from([("lower".into(), "x".into())])
            }),
            ("env key", |r| {
                r.env = BTreeMap::from([("1A".into(), "x".into())])
            }),
            ("env key", |r| {
                r.env = BTreeMap::from([(String::new(), "x".into())])
            }),
            ("env key", |r| {
                r.env = BTreeMap::from([("A".repeat(65), "x".into())])
            }),
            ("env key", |r| {
                r.env = BTreeMap::from([("ÉA".into(), "x".into())])
            }),
            ("env value", |r| {
                r.env = BTreeMap::from([("A".into(), "x\u{3}b".into())])
            }),
            ("env value", |r| {
                r.env = BTreeMap::from([("A".into(), "x\u{7f}".into())])
            }),
            ("env value", |r| {
                r.env = BTreeMap::from([("A".into(), "x".repeat(1025))])
            }),
            ("updated_at", |r| r.updated_at = "yesterday".into()),
            ("updated_at", |r| {
                r.updated_at = "2026-11-20T00:00:00+08:00".into()
            }),
        ];
        for (field, change) in cases {
            let mut row = base();
            change(&mut row);
            let err = check_row(&row).unwrap_err();
            assert!(err.starts_with(field), "{field}: {err}");
        }
        // the limits are inclusive, a name is counted in characters, and the start flags vary
        let mut row = SessionRow {
            name: "é".repeat(128),
            session: "s".repeat(64),
            window: Some("w_1-x".into()),
            dir: "~/".into(),
            args: vec![],
            env: BTreeMap::from([
                ("_".into(), String::new()),
                ("A_1".into(), "x".repeat(1024)),
                ("K".repeat(64), "y=z".into()),
            ]),
            start: Start::Resume,
            ..base()
        };
        assert_eq!(check_row(&row), Ok(()));
        row.dir = "/srv/x".into();
        row.start = Start::New;
        assert_eq!(check_row(&row), Ok(()));
    }

    #[test]
    fn ssh_is_strictly_user_at_host_with_an_optional_port_and_never_local() {
        for good in [
            "u@h",
            "yanggf@100.69.52.22:2222",
            "_a.b-c@h-1.io:1",
            "a@b:65535",
            "yanggf@100.93.98.4",
        ] {
            assert_eq!(check_ssh(good), Ok(()), "{good}");
        }
        assert_eq!(check_ssh(&format!("{}@h", "u".repeat(32))), Ok(()));
        assert_eq!(check_ssh(&format!("a@{}", "h".repeat(253))), Ok(()));
        for bad in [
            "local",
            "Local",
            "LOCAL",
            "",
            "@",
            "a@",
            "@h",
            "a@b@c",
            "a@b:xyz",
            "a@b:0",
            "a@b:65536",
            "a@b:-1",
            "a@b:+1",
            "a@b:",
            "a@b:65536x",
            "100.93.98.4",
            "a @b",
            "a@ b",
            "a@b\n",
            "a@b:٢٢",
            "-u@h",
            ".a@h",
            "a@-h",
            "a@.h",
            "a@h:2222 extra",
        ] {
            let err = match check_ssh(bad) {
                Err(err) => err,
                Ok(()) => panic!("{bad:?} was accepted"),
            };
            assert!(
                err.starts_with("ssh must be `user@host[:port]`"),
                "{bad:?}: {err}"
            );
        }
        // the ssh option that would run a command on the machine that patrols (4.5)
        for bad in [
            "-oProxyCommand=touch /tmp/pwned@x",
            "-oProxyCommand=`id`@target",
            "-oProxyCommand=foo@target:22",
        ] {
            assert!(check_ssh(bad).is_err(), "{bad}");
        }
        // one past each length limit
        assert!(check_ssh(&format!("{}@h", "u".repeat(33))).is_err());
        assert!(check_ssh(&format!("a@{}", "h".repeat(254))).is_err());
        // the refused value is shown escaped, so a control character in it cannot act
        assert!(check_ssh("a@b\u{7f}").unwrap_err().contains("\\u{7f}"));
    }

    #[test]
    fn a_key_has_no_whitespace_and_no_control_character() {
        assert_eq!(check_key("host", "nuc-1"), Ok(()));
        for bad in [
            "", " ", "a b", "a\nb", "a\tb", "a\u{3}b", "a\u{7f}", "a\u{9f}",
        ] {
            assert_eq!(
                check_key("host", bad),
                Err(
                    "host must be non-empty and contain no whitespace or control characters"
                        .to_owned()
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn codex_access_launch_keeps_restrictions_for_new_continue_and_resume() {
        let mut r = SessionRow {
            launcher: "codex".into(),
            name: "work".into(),
            args: vec!["--sandbox".into(), "read-only".into()],
            ..base()
        };
        for (start, tail) in [
            (Start::New, ""),
            (Start::Continue, " 'resume' '--last'"),
            (Start::Resume, " 'resume' '--' 'work'"),
        ] {
            r.start = start;
            let line = pane_command(Shell::Bash, &r, "/home/u").unwrap();
            assert!(
                line.ends_with(&format!("'codex' '--sandbox' 'read-only'{tail}")),
                "{line}"
            );
            assert!(!line.contains("danger-full-access"));
        }
    }

    #[test]
    fn the_pane_line_is_cd_dash_dash_then_every_word_quoted() {
        let home = "/home/u";
        let mut r = SessionRow {
            args: vec![],
            ..base()
        };
        let line = |r: &SessionRow| pane_command(Shell::Bash, r, home).unwrap();
        // nothing to continue: `claude --continue` exits 1, and the pane falls back to a new
        // conversation (4.4), from the same line
        assert_eq!(
            line(&r),
            "cd -- '/home/u/c/agent-portal-tpm' && { env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'claude' '--continue' '-n' 'Bsr nuc' || env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'claude' '-n' 'Bsr nuc'; }"
        );
        r.start = Start::New;
        assert_eq!(
            line(&r),
            "cd -- '/home/u/c/agent-portal-tpm' && env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'claude' '-n' 'Bsr nuc'"
        );
        r.start = Start::Resume;
        assert_eq!(
            line(&r),
            "cd -- '/home/u/c/agent-portal-tpm' && env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'claude' '--resume' 'Bsr nuc' '-n' 'Bsr nuc'"
        );
        // a flag and its value are each one word; the launcher is the row's
        r.args = vec!["--remote-control".into(), "finance-engineering".into()];
        r.launcher = "zcode".into();
        assert_eq!(
            line(&r),
            "cd -- '/home/u/c/agent-portal-tpm' && env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'zcode' '--resume' 'Bsr nuc' '-n' 'Bsr nuc' '--remote-control' 'finance-engineering'"
        );
        r.start = Start::Continue;
        assert_eq!(
            line(&r),
            "cd -- '/home/u/c/agent-portal-tpm' && { env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'zcode' '--continue' '-n' 'Bsr nuc' '--remote-control' 'finance-engineering' || env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'zcode' '-n' 'Bsr nuc' '--remote-control' 'finance-engineering'; }"
        );
        // a quote in a directory or a name ends its word and reopens it
        r.dir = "/o'brien".into();
        r.name = "it's".into();
        r.args.clear();
        r.start = Start::Resume;
        assert_eq!(
            line(&r),
            "cd -- '/o'\\''brien' && env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'zcode' '--resume' 'it'\\''s' '-n' 'it'\\''s'"
        );
        // `--` is what keeps a path taken for an option from being one: the line keeps it
        // even for a directory no rule allows (validation refuses the row before this)
        r.dir = "-rf".into();
        assert!(line(&r).starts_with("cd -- '-rf' && "), "{}", line(&r));
        // bash, zsh and sh all take it; fish and any other shell are refused, by name
        for start in [Start::Continue, Start::New, Start::Resume] {
            r.start = start;
            for shell in [Shell::Bash, Shell::Zsh, Shell::Sh] {
                assert_eq!(pane_command(shell, &r, home), Ok(line(&r)));
            }
            for shell in [Shell::Fish, Shell::Other] {
                let err = pane_command(shell, &r, home).unwrap_err();
                assert!(
                    err.contains("fish") && err.contains("bash, zsh and sh"),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn the_pane_line_puts_the_env_words_before_the_launcher_sorted_and_quoted() {
        let home = "/home/u";
        let mut r = SessionRow {
            args: vec![],
            start: Start::New,
            env: BTreeMap::from([
                ("B_KEY".into(), "two words 'x'".into()),
                ("A_KEY".into(), "1".into()),
                ("CLAUDE_CONFIG_DIR".into(), "~/.claude-work".into()),
                ("JUST_TILDE".into(), "~".into()),
                ("NO_TILDE".into(), "~other/x".into()),
                ("EMPTY".into(), String::new()),
            ]),
            ..base()
        };
        let line = |r: &SessionRow| pane_command(Shell::Bash, r, home).unwrap();
        // the keys in the map's order (sorted), every KEY=VALUE one quoted word, a value under
        // `~` (or a bare `~`) expanded with the home of the machine that types, as a row's dir
        // is; `~other` is left as written. No env: the line is what it was before env existed.
        let env_words =
            "env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'A_KEY=1' 'B_KEY=two words '\\''x'\\''' \
'CLAUDE_CONFIG_DIR=/home/u/.claude-work' 'EMPTY=' 'JUST_TILDE=/home/u' 'NO_TILDE=~other/x'";
        assert_eq!(
            line(&r),
            format!("cd -- '/home/u/c/agent-portal-tpm' && {env_words} 'claude' '-n' 'Bsr nuc'")
        );
        // every start, the flags after the name, and `--continue`'s fallback: the env words
        // before each of the two invocations alike
        r.args = vec!["--remote-control".into(), "fin".into()];
        r.start = Start::Resume;
        assert_eq!(
            line(&r),
            format!(
                "cd -- '/home/u/c/agent-portal-tpm' && {env_words} 'claude' '--resume' 'Bsr nuc' '-n' 'Bsr nuc' '--remote-control' 'fin'"
            )
        );
        r.start = Start::Continue;
        assert_eq!(
            line(&r),
            format!(
                "cd -- '/home/u/c/agent-portal-tpm' && {{ {env_words} 'claude' '--continue' '-n' 'Bsr nuc' '--remote-control' 'fin' || {env_words} 'claude' '-n' 'Bsr nuc' '--remote-control' 'fin'; }}"
            )
        );
        // bash, zsh and sh all take the same line; fish and anything else are refused as ever
        for shell in [Shell::Bash, Shell::Zsh, Shell::Sh] {
            assert_eq!(pane_command(shell, &r, home), Ok(line(&r)));
        }
        assert!(pane_command(Shell::Fish, &r, home).is_err());
        // no env of its own: only the generated aib names stand before the launcher
        r.env.clear();
        r.args.clear();
        r.start = Start::New;
        assert_eq!(
            line(&r),
            "cd -- '/home/u/c/agent-portal-tpm' && env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc' 'claude' '-n' 'Bsr nuc'"
        );
    }

    #[test]
    fn a_shell_is_named_by_its_comm_however_argv0_spells_it() {
        assert_eq!(Shell::from_comm("zsh"), Shell::Zsh);
        assert_eq!(Shell::from_comm("bash"), Shell::Bash);
        assert_eq!(Shell::from_comm("sh"), Shell::Sh);
        assert_eq!(Shell::from_comm("fish"), Shell::Fish);
        assert_eq!(Shell::from_comm("-zsh"), Shell::Other);
        assert_eq!(Shell::from_comm("vim"), Shell::Other);
        assert_eq!(Shell::from_comm("claude"), Shell::Other);
        assert!(!Shell::Fish.is_supported() && !Shell::Other.is_supported());
        assert!(
            Shell::Zsh.is_supported() && Shell::Bash.is_supported() && Shell::Sh.is_supported()
        );
    }

    #[test]
    fn rows_kept_as_they_came_are_read_back_through_the_rules() {
        let good = vec![
            text("me"),
            text("bsr"),
            json!({"type":"null"}),
            text("~/w"),
            text("Bsr"),
            text("continue"),
            text("claude"),
            text("[]"),
            json!({"type":"integer","value":"1"}),
            text("2026-11-20T00:00:00Z"),
            text("{}"),
        ];
        let bad = vec![
            text("me"),
            text("evil"),
            json!({"type":"null"}),
            text("~/x"),
            text("-x"),
            text("continue"),
            text("zcode"),
            text("[]"),
            json!({"type":"integer","value":"0"}),
            text("2026-11-20T00:00:00Z"),
            text("{}"),
        ];
        // `session_cells` goes twice: the table made and its columns read (all there: nothing
        // to add), then the rows of the host
        let columns: Vec<Value> = [
            "host",
            "session",
            "window",
            "dir",
            "name",
            "start",
            "launcher",
            "args",
            "enabled",
            "updated_at",
            "env",
            "nudge",
            "notify",
            "squad",
            "flagship",
            "wake_on",
            "group_name",
            "aib_aliases",
            "on_demand",
        ]
        .into_iter()
        .map(|c| json!([text(c)]))
        .collect();
        let reply = Replies(std::cell::RefCell::new(vec![
            json!({"results": [
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":columns}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
            json!({"results": [
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[good.clone(), bad.clone()]}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
        ]));
        use crate::fleet_store::Config;
        let store = Store {
            config: Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: &reply,
            timeout: std::time::Duration::from_secs(2),
        };
        // as Turso sent them: the integer still a decimal string, NULL still a null cell
        let kept = store.session_cells("me").unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0][8], json!({"type":"integer","value":"1"}));
        assert_eq!(kept[1][2], json!({"type":"null"}));
        assert_eq!(kept[1][6]["value"], "zcode");
        // read back from the copy, the rules and the allowlist apply again: nothing is dropped
        let cells: Vec<Value> = kept.iter().map(|c| Value::Array(c.clone())).collect();
        let read = read_cells(&cells, &Allow::default(), "/home/u", Some("me"));
        assert_eq!(read.len(), 2);
        assert_eq!((read[0].state, read[0].reason.as_deref()), ("ok", None));
        assert_eq!(
            read[0].row().as_ref().map(|r| r.session.as_str()),
            Some("bsr")
        );
        assert_eq!(read[1].state, "invalid");
        assert!(
            read[1]
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("name must not start with -"),
            "{:?}",
            read[1].reason
        );
        assert!(
            read[1].row().is_none(),
            "an invalid row never yields a row to act on"
        );
        // the same rows through the listing give the same verdicts: its first call makes the
        // table and reads its columns (all there: nothing to add), its second makes the index,
        // reads the rows and looks for the old table
        struct Replies(std::cell::RefCell<Vec<String>>);
        impl Http for Replies {
            fn post(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: std::time::Duration,
            ) -> Result<String, String> {
                Ok(self.0.borrow_mut().remove(0))
            }
        }
        let names: Vec<Value> = [
            "host",
            "session",
            "window",
            "dir",
            "name",
            "start",
            "launcher",
            "args",
            "enabled",
            "updated_at",
            "env",
            "nudge",
            "notify",
            "squad",
            "flagship",
            "wake_on",
            "group_name",
            "aib_aliases",
            "on_demand",
        ]
        .into_iter()
        .map(|c| json!([text(c)]))
        .collect();
        let listing = Replies(std::cell::RefCell::new(vec![
            json!({"results": [
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":names}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
            // the one-flagship index, in a trip of its own
            json!({"results": [
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
            json!({"results": [
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[good, bad]}}},
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
        ]));
        let store = Store {
            config: store.config,
            http: &listing,
            timeout: store.timeout,
        };
        let (listed, _, _) = store
            .list_sessions(None, &Allow::default(), "/home/u", Some("me"))
            .unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!((listed[0].state, listed[1].state), ("ok", "invalid"));
    }

    /// A fake Turso of `session_cells`: every request body recorded, each answered with the
    /// next reply of the queue.
    struct Asked(std::cell::RefCell<(Vec<String>, Vec<String>)>);
    impl Http for Asked {
        fn post(
            &self,
            _: &str,
            _: &str,
            body: &str,
            _: std::time::Duration,
        ) -> Result<String, String> {
            self.0.borrow_mut().0.push(body.to_owned());
            Ok(self.0.borrow_mut().1.remove(0))
        }
    }

    /// `session_cells` on a table whose columns are `names`, with `alters` columns to add first
    /// (the env, the nudge, the notify, the wake_on, the group_name, the aib_aliases, in that order, as
    /// far as they are missing):
    /// what was sent and read back.
    fn cells_of(names: &[&str], row: Vec<Value>, alters: usize) -> (Vec<String>, Vec<Vec<Value>>) {
        let names: Vec<Value> = names.iter().map(|c| json!([text(c)])).collect();
        let mut replies = vec![
            // the table made and its columns read
            json!({"results": [
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":names}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
        ];
        for _ in 0..alters {
            replies.push(
                json!({"results": [
                    {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                    {"type":"ok","response":{"type":"close"}}
                ]})
                .to_string(),
            );
        }
        // the rows of the host, with the env cell where `session_cells` reads it
        replies.push(
            json!({"results": [
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[row]}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
        );
        let asked = Asked(std::cell::RefCell::new((Vec::new(), replies)));
        use crate::fleet_store::Config;
        let store = Store {
            config: Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: &asked,
            timeout: std::time::Duration::from_secs(2),
        };
        let cells = store.session_cells("me").unwrap();
        let sent = asked.0.borrow().0.clone();
        (sent, cells)
    }

    #[test]
    fn session_cells_reads_the_env_and_adds_the_column_to_a_table_that_lacks_it() {
        let old = [
            "host",
            "session",
            "window",
            "dir",
            "name",
            "start",
            "launcher",
            "args",
            "enabled",
            "updated_at",
            "squad",
            "flagship",
        ];
        let row = vec![
            text("me"),
            text("bsr"),
            json!({"type":"null"}),
            text("~/w"),
            text("Bsr"),
            text("continue"),
            text("claude"),
            text("[]"),
            json!({"type":"integer","value":"1"}),
            text("2026-11-28T00:00:00Z"),
            text("{\"CLAUDE_CONFIG_DIR\":\"~/.claude-work\"}"),
        ];
        let (sent, cells) = cells_of(&old, row.clone(), 7);
        // the columns are added before the read, each in a call of its own: these are the added
        // columns `fleet ensure` reads (the squad, the env, the nudge, the notify, the wake_on,
        // the group and the aliases), and an
        // ensure must not fail because no `fleet sessions` has migrated the table yet
        assert_eq!(sent.len(), 9, "{sent:?}");
        for (i, column) in [
            "env TEXT NOT NULL DEFAULT",
            "nudge TEXT",
            "notify TEXT",
            "wake_on TEXT",
            "group_name TEXT",
            "aib_aliases TEXT NOT NULL DEFAULT",
            "on_demand INTEGER NOT NULL DEFAULT 0",
        ]
        .iter()
        .enumerate()
        {
            assert!(
                sent[1 + i].contains(&format!(
                    "ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN {column}"
                )),
                "{}",
                sent[1 + i]
            );
        }
        assert!(
            sent[8].contains("SELECT host, session, window, dir, name, start, launcher, args, enabled, updated_at, env, nudge, notify, squad, NULL AS flagship, wake_on, group_name, aib_aliases, on_demand FROM"),
            "{}",
            sent[8]
        );
        assert_eq!(cells, vec![row.clone()]);
        // read back, the row carries its env
        let allow =
            parse_allow("launchers = [\"claude\"]\n[env]\nCLAUDE_CONFIG_DIR = \".*\"\n").unwrap();
        let listed = read_cells(
            &[Value::Array(cells[0].clone())],
            &allow,
            "/home/u",
            Some("me"),
        );
        assert_eq!(listed[0].state, "ok", "{:?}", listed[0].reason);
        assert_eq!(
            listed[0].row().unwrap().env,
            BTreeMap::from([("CLAUDE_CONFIG_DIR".to_owned(), "~/.claude-work".to_owned())])
        );
        // a table that has the column: nothing is altered, only read
        let fresh = [
            "host",
            "session",
            "window",
            "dir",
            "name",
            "start",
            "launcher",
            "args",
            "enabled",
            "updated_at",
            "env",
            "nudge",
            "notify",
            "squad",
            "flagship",
            "wake_on",
            "group_name",
            "aib_aliases",
            "on_demand",
        ];
        let (sent, _) = cells_of(&fresh, row.clone(), 0);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(!sent.iter().any(|s| s.contains("ALTER")), "{sent:?}");
        // a table of a build with the env and not the nudge, the notify and the wake_on: those
        // three are added, each by itself, and the env is not
        let env_only: Vec<&str> = fresh
            .iter()
            .copied()
            .filter(|c| {
                !matches!(
                    *c,
                    "nudge" | "notify" | "wake_on" | "group_name" | "aib_aliases" | "on_demand"
                )
            })
            .collect();
        let (sent, _) = cells_of(&env_only, row, 6);
        assert_eq!(sent.len(), 8, "{sent:?}");
        assert!(sent[1].contains("ADD COLUMN nudge TEXT"), "{}", sent[1]);
        assert!(sent[2].contains("ADD COLUMN notify TEXT"), "{}", sent[2]);
        assert!(sent[3].contains("ADD COLUMN wake_on TEXT"), "{}", sent[3]);
        assert!(
            sent[4].contains("ADD COLUMN group_name TEXT"),
            "{}",
            sent[4]
        );
        assert!(sent[5].contains("ADD COLUMN aib_aliases"), "{}", sent[5]);
        assert!(
            !sent.iter().any(|s| s.contains("ADD COLUMN env")),
            "{sent:?}"
        );
    }

    /// A launcher on PATH that prints its cwd and then its argv, one per line, and exits 1
    /// when asked to `--continue`: as Claude Code does in a directory that has no conversation.
    fn launcher(bin: &std::path::Path) -> std::path::PathBuf {
        let launcher = bin.join("fake_claude");
        // written by a child: see `fleet_tmux::write_program`
        crate::fleet_tmux::write_program(
            &launcher,
            "#!/bin/sh\nprintf 'cwd=%s\\n' \"$PWD\"\nfor a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done\nif [ \"$1\" = --continue ]; then printf 'exit=1\\n'; exit 1; fi\nprintf 'exit=0\\n'\n",
        );
        launcher
    }

    /// The directory is under `home`, as `~` in a row is.
    fn round_trip(shell: &str) {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        fs::create_dir(&bin).unwrap();
        launcher(&bin);
        let work = "my 'repo' $(x) `y`";
        fs::create_dir(t.path().join(work)).unwrap();
        let home = t.path().to_str().unwrap();
        let allow = parse_allow(&format!(
            "launchers = [\"{DEFAULT_LAUNCHER}\", \"fake_claude\"]\n[flags]\n\"--remote-control\" = \".*\"\n"
        ))
        .unwrap();
        let mut row = SessionRow {
            dir: format!("~/{work}"),
            name: "it's $(rm -rf ~) `x` a b".into(),
            launcher: "fake_claude".into(),
            args: vec!["--remote-control".into(), "fin 'x' $HOME `z`".into()],
            ..base()
        };
        let shell_kind = Shell::from_comm(shell);
        for start in [Start::Continue, Start::New, Start::Resume] {
            row.start = start;
            validate(&row, &allow, home).unwrap();
            let line = pane_command(shell_kind, &row, home).unwrap();
            let out = Command::new(shell)
                .args(["-c", &line])
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("HOME", home)
                .output()
                .unwrap();
            let shown = format!(
                "{}: {}{}",
                line,
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            // the pane ends with exit 0 whether or not there was a conversation to continue
            assert!(out.status.success(), "{shown}");
            let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_owned)
                .collect();
            let tail: Vec<&str> = vec!["-n", &row.name, "--remote-control", &row.args[1]];
            // each invocation: its argv, then how it ended
            let invocations: Vec<(Vec<&str>, &str)> = match start {
                // the fallback: a second launcher, without `--continue`, in the same directory
                Start::Continue => vec![
                    (
                        std::iter::once("--continue")
                            .chain(tail.iter().copied())
                            .collect(),
                        "exit=1",
                    ),
                    (tail.clone(), "exit=0"),
                ],
                Start::New => vec![(tail.clone(), "exit=0")],
                Start::Resume => vec![(
                    vec!["--resume", row.name.as_str()]
                        .into_iter()
                        .chain(tail.iter().copied())
                        .collect(),
                    "exit=0",
                )],
            };
            let mut expected: Vec<String> = Vec::new();
            for (invocation, ended) in &invocations {
                expected.push(format!("cwd={home}/{work}"));
                expected.extend(invocation.iter().map(|a| format!("arg={a}")));
                expected.push((*ended).to_owned());
            }
            assert_eq!(lines, expected, "{shown}");
        }
    }

    #[test]
    fn the_pane_line_round_trips_through_sh() {
        round_trip("sh");
    }

    #[test]
    fn the_pane_line_round_trips_through_bash_and_zsh() {
        for shell in ["bash", "zsh"] {
            if Command::new(shell).args(["-c", "true"]).status().is_err() {
                eprintln!("SKIP: {shell} is not installed");
            } else {
                round_trip(shell);
            }
        }
    }

    /// The same, for a row that carries env: the launcher says what it saw of the variable the
    /// line set — written `~/…`, so the home the typing machine expanded is what is proved —
    /// after the allowlist has matched the value as written.
    fn env_round_trip(shell: &str) {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let launcher = bin.join("fake_claude");
        crate::fleet_tmux::write_program(
            &launcher,
            "#!/bin/sh\nprintf 'cfg=%s\\n' \"$CLAUDE_CONFIG_DIR\"\nfor a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done\n",
        );
        let work = "my 'repo' $(x)";
        fs::create_dir(t.path().join(work)).unwrap();
        let home = t.path().to_str().unwrap();
        let allow = parse_allow(&format!(
            "launchers = [\"{DEFAULT_LAUNCHER}\", \"fake_claude\"]\n[env]\nCLAUDE_CONFIG_DIR = \"~/\\\\.claude-[a-z]+\"\n"
        ))
        .unwrap();
        let row = SessionRow {
            dir: format!("~/{work}"),
            name: "it's $(rm -rf ~)".into(),
            start: Start::New,
            launcher: "fake_claude".into(),
            env: BTreeMap::from([("CLAUDE_CONFIG_DIR".into(), "~/.claude-work".into())]),
            args: vec![],
            ..base()
        };
        validate(&row, &allow, home).unwrap();
        let line = pane_command(Shell::from_comm(shell), &row, home).unwrap();
        let out = Command::new(shell)
            .args(["-c", &line])
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("HOME", home)
            .output()
            .unwrap();
        let shown = format!(
            "{}: {}{}",
            line,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{shown}");
        // the value as written (`~/.claude-work`) is what the allowlist matched; the launcher
        // runs with the home of this machine in its place
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .collect::<Vec<_>>(),
            [
                format!("cfg={home}/.claude-work").as_str(),
                "arg=-n",
                "arg=it's $(rm -rf ~)",
            ],
            "{shown}"
        );
    }

    #[test]
    fn the_pane_line_round_trips_env_through_sh() {
        env_round_trip("sh");
    }

    #[test]
    fn the_pane_line_round_trips_env_through_bash_and_zsh() {
        for shell in ["bash", "zsh"] {
            if Command::new(shell).args(["-c", "true"]).status().is_err() {
                eprintln!("SKIP: {shell} is not installed");
            } else {
                env_round_trip(shell);
            }
        }
    }

    #[test]
    fn a_row_is_held_to_the_allowlist_of_the_machine_that_reads_it() {
        let home = "/home/u";
        assert_eq!(validate(&base(), &Allow::default(), home), Ok(()));
        let mut r = base();
        r.launcher = "zcode".into();
        assert_eq!(
            validate(&r, &Allow::default(), home).unwrap_err(),
            "launcher `zcode` is not in this machine's allowlist"
        );
        let with_zcode = parse_allow("launchers = [\"claude\", \"zcode\"]").unwrap();
        assert_eq!(validate(&r, &with_zcode, home), Ok(()));
        let mut r = base();
        r.args = vec!["--model".into(), "opus".into()];
        assert_eq!(
            validate(&r, &with_zcode, home).unwrap_err(),
            "flag `--model` is not in this machine's allowlist"
        );
        let mut r = base();
        r.args[1] = "two words".into();
        assert_eq!(
            validate(&r, &with_zcode, home).unwrap_err(),
            "the value of `--remote-control` does not match this machine's allowlist"
        );
        // 3.1 comes first: a row that breaks a field rule says so whatever the allowlist
        let mut r = base();
        r.name = "-x".into();
        r.launcher = "zcode".into();
        assert_eq!(
            validate(&r, &Allow::default(), home).unwrap_err(),
            "name must not start with - (it would be read as a flag)"
        );
    }

    #[test]
    fn every_row_read_is_checked_again_and_reported_not_dropped() {
        let home = "/home/u";
        let plain = |session: &str| read(session, |_| {});
        // each in a directory of its own: only `ok1`, `short` and `two` on nuc, and
        // `other-host` and `expanded` on gpu, name one directory
        let own = |session: &str, i: usize, what: &'static str| {
            let dir = format!("~/own/{session}");
            read(session, move |c| {
                c[3] = text(&dir);
                c[i] = text(what);
            })
        };
        let rows = vec![
            plain("ok1"),
            own("a:b", 1, "a:b"),
            own("dash", 4, "-x"),
            own("path", 6, "./sh"),
            own("evil", 7, "[\"--evil\",\"x\"]"),
            own("attach", 5, "attach"),
            own("notjson", 7, "not json"),
            own("notstrings", 7, "[\"--remote-control\",5]"),
            read_session_row(&json!("nonsense")),
            read("short", |c| c.truncate(4)),
            plain("two"),
            read("other-host", |c| c[0] = text("gpu")),
            read("expanded", |c| {
                c[0] = text("gpu");
                c[3] = text("/home/u/c/agent-portal-tpm");
            }),
            read("fine", |c| c[3] = text("~/fine")),
        ];
        let out = revalidate(rows, &Allow::default(), home, None);
        assert_eq!(out.len(), 14, "no row is dropped");
        let says = |l: &Listed| {
            format!(
                "{} {} {}",
                l.session,
                l.state,
                l.reason.as_deref().unwrap_or("-")
            )
        };
        // read on another machine (nuc is not this one), so by path as written
        let as_written = |host: &str| {
            format!(
                " (one row per host and directory; compared by path as written, not canonicalized on {host})"
            )
        };
        let of = |dir: &str, others: &[&str], host: &str| {
            format!(
                "dir `{dir}` is already the directory of sessions {} on this host{}",
                others
                    .iter()
                    .map(|o| format!("`{o}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                as_written(host)
            )
        };
        let one = |dir: &str, other: &str, host: &str| {
            format!(
                "dir `{dir}` is already session `{other}`'s directory on this host{}",
                as_written(host)
            )
        };
        assert_eq!(
            out.iter().map(says).collect::<Vec<_>>(),
            [
                format!(
                    "ok1 invalid {}",
                    of("~/c/agent-portal-tpm", &["short", "two"], "nuc")
                ),
                "a:b invalid session must be 1-64 of A-Z a-z 0-9 _ -; no AIB_NAME or AIB_AUTHOR is generated: session `a:b` is not an aib name (1-64 of A-Z a-z 0-9 - _ . @)".to_owned(),
                "dash invalid name must not start with - (it would be read as a flag)".to_owned(),
                "path invalid launcher must be a bare name of A-Z a-z 0-9 _ -".to_owned(),
                "evil invalid flag `--evil` is not in this machine's allowlist".to_owned(),
                "attach invalid cannot be read: start `attach` is unknown".to_owned(),
                "notjson invalid cannot be read: args is not a JSON array of strings".to_owned(),
                "notstrings invalid cannot be read: args is not a JSON array of strings".to_owned(),
                " invalid cannot be read: host, session, window, dir, name, start, launcher, args, updated_at are missing; enabled is missing".to_owned(),
                // a row too short to be read keeps the cells it has, its directory among them
                format!(
                    "short invalid cannot be read: name, start, launcher, args, updated_at are missing; enabled is missing; {}",
                    of("~/c/agent-portal-tpm", &["ok1", "two"], "nuc")
                ),
                format!(
                    "two invalid {}",
                    of("~/c/agent-portal-tpm", &["ok1", "short"], "nuc")
                ),
                format!(
                    "other-host invalid {}",
                    one("~/c/agent-portal-tpm", "expanded", "gpu")
                ),
                format!(
                    "expanded invalid {}",
                    one("/home/u/c/agent-portal-tpm", "other-host", "gpu")
                ),
                "fine ok -".to_owned(),
            ]
        );
        // a window is read, `null` or not
        let with_window = read("w", |c| c[2] = text("claude"));
        assert_eq!(with_window.window.as_deref(), Some("claude"));
        assert_eq!(plain("w").window, None);
    }

    #[test]
    fn on_its_own_host_two_rows_in_one_directory_are_both_invalid_and_elsewhere_only_the_path_as_written_counts(
    ) {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap().to_owned();
        fs::create_dir(format!("{home}/real")).unwrap();
        std::os::unix::fs::symlink("real", format!("{home}/link")).unwrap();
        let at = |session: &str, dir: &str| read(session, move |c| c[3] = text(dir));
        let says = |out: &[Listed]| -> Vec<String> {
            out.iter()
                .map(|l| {
                    format!(
                        "{} {} {}",
                        l.session,
                        l.state,
                        l.reason.as_deref().unwrap_or("-")
                    )
                })
                .collect()
        };
        let here = "(one row per host and directory)";
        let as_written = |host: &str| {
            format!(
                "(one row per host and directory; compared by path as written, not canonicalized on {host})"
            )
        };
        let of = |dir: &str, others: &[&str], how: &str| {
            format!(
                "dir `{dir}` is already the directory of sessions {} on this host {how}",
                others
                    .iter()
                    .map(|o| format!("`{o}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let one = |dir: &str, other: &str, how: &str| {
            format!("dir `{dir}` is already session `{other}`'s directory on this host {how}")
        };
        let slash = format!("{home}/real/");
        let parent = format!("{home}/./real/../real");
        let rows = vec![
            at("first", "~/real"),
            at("link", "~/link"),
            at("slash", &slash),
            at("parent", &parent),
            at("own", "~/own"),
        ];
        // read on the host itself: its directories can be followed here, and four are one
        let out = revalidate(rows.clone(), &Allow::default(), &home, Some("nuc"));
        assert_eq!(
            says(&out),
            [
                format!(
                    "first invalid {}",
                    of("~/real", &["link", "slash", "parent"], here)
                ),
                format!(
                    "link invalid {}",
                    of("~/link", &["first", "slash", "parent"], here)
                ),
                format!(
                    "slash invalid {}",
                    of(&slash, &["first", "link", "parent"], here)
                ),
                format!(
                    "parent invalid {}",
                    of(&parent, &["first", "link", "slash"], here)
                ),
                "own ok -".to_owned(),
            ]
        );
        // read on any other machine: a link of that host cannot be followed from here, so only
        // the path as written counts. `link` is left alone; the trailing slash and the `..`,
        // which are `first`'s path in text, are not
        for reader in [None, Some("gpu")] {
            let how = &as_written("nuc");
            assert_eq!(
                says(&revalidate(rows.clone(), &Allow::default(), &home, reader)),
                [
                    format!("first invalid {}", of("~/real", &["slash", "parent"], how)),
                    "link ok -".to_owned(),
                    format!("slash invalid {}", of(&slash, &["first", "parent"], how)),
                    format!("parent invalid {}", of(&parent, &["first", "slash"], how)),
                    "own ok -".to_owned(),
                ],
                "{reader:?}"
            );
        }
        // the same path as written is a duplicate wherever it is read, and the reason says how
        // it was compared; a directory that does not exist is tidied in text only
        let again = format!("{home}/x");
        let third = format!("{home}/./nope/../x/");
        let written = vec![at("first", "~/x"), at("again", &again), at("third", &third)];
        let out = revalidate(written.clone(), &Allow::default(), &home, None);
        let how = &as_written("nuc");
        assert_eq!(
            says(&out),
            [
                format!("first invalid {}", of("~/x", &["again", "third"], how)),
                format!("again invalid {}", of(&again, &["first", "third"], how)),
                format!("third invalid {}", of(&third, &["first", "again"], how)),
            ]
        );
        // on the host itself the same rows, with nothing to follow
        let out = revalidate(written, &Allow::default(), &home, Some("nuc"));
        assert_eq!(
            says(&out),
            [
                format!("first invalid {}", of("~/x", &["again", "third"], here)),
                format!("again invalid {}", of(&again, &["first", "third"], here)),
                format!("third invalid {}", of(&third, &["first", "again"], here)),
            ]
        );
        // a row that is wrong in another way still holds its directory: the whole row beside it
        // is refused too, and it says both
        let rows = vec![
            at("first", "~/real"),
            read("broken", |c| {
                c[3] = text("~/link");
                c[7] = text("not json");
            }),
        ];
        let out = revalidate(rows, &Allow::default(), &home, Some("nuc"));
        assert_eq!(
            says(&out),
            [
                format!("first invalid {}", one("~/real", "broken", here)),
                format!(
                    "broken invalid cannot be read: args is not a JSON array of strings; {}",
                    one("~/link", "first", here)
                ),
            ]
        );
    }

    #[test]
    fn the_directory_key_is_the_canonical_path_where_the_path_exists() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap();
        fs::create_dir(format!("{home}/real")).unwrap();
        std::os::unix::fs::symlink("real", format!("{home}/link")).unwrap();
        std::os::unix::fs::symlink(".", format!("{home}/home_link")).unwrap();
        let canon = fs::canonicalize(format!("{home}/real"))
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        // a directory that exists here is compared by where it really is
        assert_eq!(dir_key("~/real", home), canon);
        assert_eq!(dir_key("~/link", home), canon);
        assert_eq!(dir_key("~/real/../real/", home), canon);
        assert_eq!(dir_key("~/link/../link", home), canon);
        let linked_home = format!("{home}/home_link");
        assert_eq!(dir_key("~/real", &linked_home), canon);
        assert_eq!(dir_key(&canon, home), canon);
        // one that is not made yet: where its nearest ancestor that is made really is (the home
        // itself may be behind a link, as macOS's `/var` is), with the rest tidied
        let there = fs::canonicalize(home).unwrap();
        let shown = |rest: &str| there.join(rest).to_str().unwrap().to_owned();
        assert_eq!(dir_key("~/nope/../x//y/", home), shown("x/y"));
        assert_eq!(dir_key("~/x", home), shown("x"));
        // one of which nothing is here (another host's directory, read from here): expanded and tidied
        assert_eq!(dir_key("/srv/./x", home), "/srv/x");
        assert_eq!(dir_key("/srv/x/../y/z/..", home), "/srv/y");
    }

    /// Found where the tests ran on a Mac, whose temporary directory is `/var/…`, a link to
    /// `/private/var/…`: an allowed `~/a` was compared by where it really is and a row's `~/a/x`,
    /// not made yet, by its text, so the row was refused under its own allowed directory.
    #[test]
    fn the_directory_key_of_a_path_that_is_not_made_yet_is_where_its_nearest_ancestor_is() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().to_str().unwrap();
        fs::create_dir(format!("{home}/real")).unwrap();
        std::os::unix::fs::symlink("real", format!("{home}/link")).unwrap();
        let real = fs::canonicalize(format!("{home}/real"))
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        // through the link, under the link, deep under it: followed as far as it is there
        for (dir, key) in [
            ("~/link/x", format!("{real}/x")),
            ("~/link/x/y", format!("{real}/x/y")),
            ("~/real/../link/x//y/", format!("{real}/x/y")),
        ] {
            assert_eq!(dir_key(dir, home), key, "{dir}");
        }
        // under an ancestor that is not made either: the part that is, is; the rest is as written
        let there = fs::canonicalize(home).unwrap();
        assert_eq!(
            dir_key("~/gone/x/y", home),
            there.join("gone/x/y").to_str().unwrap()
        );
        // `..` over what is not there is tidied in text, and never above what is
        assert_eq!(dir_key("~/link/gone/../x", home), format!("{real}/x"));
        assert_eq!(dir_key("/gone/../x", home), "/x");
        // the same key whether the path is written through the link or by where it is
        assert_eq!(dir_key("~/link/gone", home), dir_key("~/real/gone", home));
    }

    #[test]
    fn a_report_shows_control_characters_as_text() {
        assert_eq!(printable("plain"), "plain");
        assert_eq!(
            printable("a\u{3}\u{d}\u{7f}\u{9f}b"),
            "a\\u{3}\\u{d}\\u{7f}\\u{9f}b"
        );
        assert_eq!(printable("tab\tnew\n"), "tab\\u{9}new\\u{a}");
    }

    #[test]
    fn env_pairs_split_at_the_first_equals_and_a_key_twice_is_refused() {
        assert_eq!(parse_env(&[]).unwrap(), BTreeMap::new());
        assert_eq!(
            parse_env(&["A=1".into(), "B=x=y".into(), "EMPTY=".into()]).unwrap(),
            BTreeMap::from([
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "x=y".to_owned()),
                ("EMPTY".to_owned(), String::new()),
            ])
        );
        // a pair without `=` is nothing to split
        for pair in ["WHAT", ""] {
            let err = parse_env(&[pair.to_owned()]).unwrap_err();
            assert!(
                err.starts_with(&format!("env `{pair}` must be KEY=VALUE")),
                "{pair:?}: {err}"
            );
        }
        // the second of one key, not the first silently overwritten
        for pair in ["A=1", "A="] {
            assert_eq!(
                parse_env(&["A=2".into(), pair.to_owned()]).unwrap_err(),
                "env key `A` is given twice",
                "{pair}"
            );
        }
    }

    #[test]
    fn env_is_read_as_a_json_object_of_strings_and_a_bad_cell_says_so() {
        let home = "/home/u";
        // the machine reading allows the two keys the good rows carry
        let allow =
            parse_allow("launchers = [\"claude\"]\n[env]\n\"A\" = \".*\"\n\"B\" = \".*\"\n")
                .unwrap();
        // each row in a directory of its own, its env cell (the one after `updated_at`) as given
        let at = |session: &str, env: Value| {
            read(session, move |c| {
                c[3] = text(&format!("~/{session}"));
                c.push(env);
            })
        };
        let rows = vec![
            at("empty", text("{}")),
            // a copy of `fleet ensure` from before env: no cell at all, and the row as it was
            read("none", |c| c[3] = text("~/none")),
            at("one", text("{\"A\":\"x\",\"B\":\"y\"}")),
            at("notjson", text("not json")),
            at("array", text("[\"A\",\"x\"]")),
            at("number", text("{\"A\":5}")),
            at("null", text("{\"A\":null}")),
            at("sqlnull", json!({"type": "null"})),
            at("integer", json!({"type": "integer", "value": "5"})),
        ];
        let out = revalidate(rows, &allow, home, None);
        assert_eq!(out.len(), 9, "no row is dropped");
        let says = |l: &Listed| {
            format!(
                "{} {} {}",
                l.session,
                l.state,
                l.reason.as_deref().unwrap_or("-")
            )
        };
        assert_eq!(says(&out[0]), "empty ok -");
        assert_eq!(says(&out[1]), "none ok -");
        assert_eq!(
            out[1].env,
            Some(BTreeMap::new()),
            "a row without the cell reads as no env"
        );
        assert_eq!(
            out[2].env,
            Some(BTreeMap::from([
                ("A".to_owned(), "x".to_owned()),
                ("B".to_owned(), "y".to_owned()),
            ]))
        );
        assert_eq!(out[2].row().as_ref().map(|r| r.env.clone()), out[2].env);
        let not_object = "cannot be read: env is not a JSON object of strings";
        assert_eq!(says(&out[3]), format!("notjson invalid {not_object}"));
        assert_eq!(says(&out[4]), format!("array invalid {not_object}"));
        assert_eq!(says(&out[5]), format!("number invalid {not_object}"));
        assert_eq!(says(&out[6]), format!("null invalid {not_object}"));
        assert_eq!(says(&out[7]), "sqlnull invalid cannot be read: env is NULL");
        assert_eq!(
            says(&out[8]),
            "integer invalid cannot be read: env is not text (integer)"
        );
        // an unreadable env is no env to act on, whatever else the row says
        assert!(out[3].row().is_none());
        assert_eq!(out[3].env, None);
    }

    #[test]
    fn tables_render_a_header_then_one_line_per_row() {
        let ok = Listed {
            state: "ok",
            ..Listed::from_row(&SessionRow {
                args: vec![],
                ..base()
            })
        };
        let invalid = Listed {
            host: "gpu".into(),
            session: "bsrgpu".into(),
            window: Some("claude".into()),
            dir: Some("~/b".into()),
            name: Some("-x".into()),
            start: Some(Start::New),
            launcher: Some("./sh".into()),
            args: Some(vec![]),
            env: Some(BTreeMap::from([("A".to_owned(), "x".to_owned())])),
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: Some(vec![]),
            on_demand: false,
            enabled: Some(false),
            updated_at: Some("2026-11-28T00:00:00Z".into()),
            squad: None,
            flagship: false,
            squad_unread: false,
            state: "invalid",
            reason: Some("launcher must be a bare name of A-Z a-z 0-9 _ -".into()),
        };
        let unreadable = Listed {
            host: "nuc".into(),
            session: "odd".into(),
            window: None,
            dir: None,
            name: None,
            start: None,
            launcher: None,
            args: None,
            env: None,
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: None,
            on_demand: false,
            enabled: None,
            updated_at: None,
            squad: None,
            flagship: false,
            squad_unread: false,
            state: "invalid",
            reason: Some(
                "cannot be read: name, start, launcher, args, updated_at are missing; enabled is missing"
                    .into(),
            ),
        };
        // written out by hand: two spaces between columns, none after the last; the nine
        // columns of the actual state are all `-`, no snapshot having been read. A row that was
        // read has the nudge `default` where it has none of its own; one that was not, `-`
        let lines = [
            "SQUAD  HOST  SESSION  WINDOW  START     NAME     DIR                   LAUNCHER  ARGS  ENV        NUDGE    NOTIFY  WAKE_ON  GROUP  ALIASES  AIB_NAME  EN  ROW      REASON                                                                                   RUN  ACTUAL  PID  ACTIVE  HEALTH  WAKE  FLAG  VARIANT  SNAP",
            "bsr*   nuc   bsrnuc   -       continue  Bsr nuc  ~/c/agent-portal-tpm  claude    []    {}         default  -       -        -      -        -         1   ok                                                                                                -    -       -    -       -       -     -     -        -",
            "bsr    gpu   bsrgpu   claude  new       -x       ~/b                   ./sh      []    {\"A\":\"x\"}  -        -       -        -      -        -         0   invalid  launcher must be a bare name of A-Z a-z 0-9 _ -                                          -    -       -    -       -       -     -     -        -",
            "-      nuc   odd      -       -         -        -                     -         -     -          -        -       -        -      -        -         -   invalid  cannot be read: name, start, launcher, args, updated_at are missing; enabled is missing  -    -       -    -       -       -     -     -        -",
        ];
        let ok = Listed {
            squad: Some("bsr".into()),
            flagship: true,
            ..ok
        };
        let invalid = Listed {
            squad: Some("bsr".into()),
            ..invalid
        };
        let (told, none) = sessions_lines(&[ok, invalid, unreadable], None, LISTING_NOW, 30 * 60);
        assert!(none.is_empty());
        let table = render_sessions_table(&told, LISTING_NOW);
        assert_eq!(table.lines().collect::<Vec<_>>(), lines.to_vec(), "{table}");
        assert_eq!(
            render_sessions_table(&[], LISTING_NOW),
            "SQUAD  HOST  SESSION  WINDOW  START  NAME  DIR  LAUNCHER  ARGS  ENV  NUDGE  NOTIFY  WAKE_ON  GROUP  ALIASES  AIB_NAME  EN  ROW  REASON  RUN  ACTUAL  PID  ACTIVE  HEALTH  WAKE  FLAG  VARIANT  SNAP\n"
        );
        assert_eq!(render_hosts_table(&[]), "HOST  SSH  CAPS  STATE  REASON\n");
    }

    #[test]
    fn start_is_lowercase_in_json_and_on_the_command_line() {
        assert_eq!(
            serde_json::to_value(Start::Continue).unwrap(),
            json!("continue")
        );
        assert_eq!(
            serde_json::to_value(Start::Resume).unwrap(),
            json!("resume")
        );
        assert_eq!(
            serde_json::from_str::<Start>("\"new\"").unwrap(),
            Start::New
        );
        assert_eq!(
            <Start as ValueEnum>::from_str("resume", false).unwrap(),
            Start::Resume
        );
        assert_eq!(
            <Start as ValueEnum>::from_str("continue", false).unwrap(),
            Start::Continue
        );
        assert!(<Start as ValueEnum>::from_str("attach", false).is_err());
        assert_eq!(
            serde_json::to_value(Listed::from_row(&base())).unwrap(),
            json!({
                "host": "nuc", "session": "bsrnuc",
                "dir": "~/c/agent-portal-tpm", "name": "Bsr nuc", "start": "continue",
                "launcher": "claude", "args": ["--remote-control", "finance-engineering"],
                "env": {}, "nudge": null, "notify": null, "wake_on": null, "on_demand": false,
                "group": null, "aib_aliases": [],
                "squad": null, "flagship": false,
                "enabled": true, "updated_at": "2026-11-20T00:00:00Z", "state": "invalid",
            })
        );
    }
    // ---- the fixes of the review ------------------------------------------------------

    #[test]
    fn row_is_none_unless_the_listing_says_ok() {
        let home = "/home/u";
        let out = revalidate(
            vec![
                read("sh", |c| {
                    c[6] = text("sh");
                    c[3] = text("~/sh");
                }),
                read("ok", |_| {}),
            ],
            &Allow::default(),
            home,
            None,
        );
        // the launcher is still shown, with why it cannot run here
        assert_eq!(out[0].launcher.as_deref(), Some("sh"));
        assert_eq!(out[0].state, "invalid");
        assert_eq!(
            out[0].reason.as_deref(),
            Some("launcher `sh` is not in this machine's allowlist")
        );
        assert!(out[0].row().is_none());
        // whole, and allowed: the row
        assert_eq!(out[1].state, "ok");
        assert_eq!(
            out[1].row(),
            Some(SessionRow {
                session: "ok".into(),
                ..base()
            })
        );
        // neither the state nor the fields alone make a row
        let mut l = out[1].clone();
        l.state = "invalid";
        l.reason = Some("something else is wrong".into());
        assert!(l.row().is_none());
        let mut l = out[1].clone();
        l.dir = None;
        assert!(l.row().is_none());
        let mut l = out[1].clone();
        l.args = None;
        assert!(l.row().is_none());
        // whatever is wrong with a field, a row that says ok is still refused when it is missing
        let mut l = out[1].clone();
        l.enabled = None;
        assert!(l.row().is_none());
    }

    /// A host row as Turso sends it (HOST, SSH, UPDATED_AT), with `edit` applied.
    fn read_host(edit: impl FnOnce(&mut Vec<Value>)) -> ListedHost {
        let mut c = vec![
            text("gpu"),
            text("yanggf@100.69.52.22:2222"),
            text("2026-11-28T00:00:00Z"),
            text("[]"),
        ];
        edit(&mut c);
        read_host_row(&Value::Array(c))
    }

    #[test]
    fn capability_names_and_stored_cells_are_checked() {
        assert!(check_caps(&["heavy".into(), "gpu-2".into()]).is_ok());
        for bad in [
            "",
            "Heavy",
            "-x",
            "x_1",
            "abcdefghijklmnopqrstuvwxyz1234567",
        ] {
            assert!(check_caps(&[bad.into()]).is_err(), "{bad}");
        }
        assert!(check_caps(&["a".into(), "a".into()]).is_err());
        for bad in ["{}", "[1]", "[\"BAD\"]", "[\"a\",\"a\"]"] {
            let row = read_host(|c| c[3] = text(bad));
            assert_eq!(row.state, "invalid", "{bad}");
            assert!(row.row().is_none());
        }
        let row = read_host(|c| c[3] = text("[\"heavy\"]"));
        assert_eq!(row.row().unwrap().caps, ["heavy"]);
    }

    #[test]
    fn a_host_row_is_checked_again_on_read_and_reported_never_dropped() {
        let squeeze = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let plain = read_host(|_| {});
        assert_eq!(plain.state, "ok");
        assert_eq!(plain.reason, None);
        assert_eq!(
            plain.row(),
            Some(HostRow {
                caps: vec![],
                host: "gpu".into(),
                ssh: "yanggf@100.69.52.22:2222".into(),
                updated_at: "2026-11-28T00:00:00Z".into(),
            })
        );
        // the ssh option that would run a command on the machine that patrols (4.5)
        let evil = read_host(|c| c[1] = text("-oProxyCommand=evil@x"));
        assert_eq!(evil.state, "invalid");
        let err = evil.reason.as_deref().unwrap();
        assert!(
            err.starts_with("ssh must be `user@host[:port]`")
                && err.contains("-oProxyCommand=evil@x"),
            "{err}"
        );
        // still shown, never used
        assert_eq!(evil.ssh.as_deref(), Some("-oProxyCommand=evil@x"));
        assert!(evil.row().is_none());
        for (edit, why) in [
            ("null", "cannot be read: ssh is NULL"),
            ("integer", "cannot be read: ssh is not text (integer)"),
            ("blob", "cannot be read: ssh is not text (blob)"),
        ] {
            let cell = json!({"type": edit, "value": "7"});
            let l = read_host(move |c| c[1] = cell);
            assert_eq!(l.state, "invalid", "{edit}");
            assert_eq!(l.reason.as_deref(), Some(why), "{edit}");
            assert!(l.row().is_none());
        }
        // a row that is not a row at all comes back too
        for (row, why) in [
            (
                json!([]),
                "cannot be read: host, ssh, updated_at, caps are missing",
            ),
            (
                json!("nonsense"),
                "cannot be read: host, ssh, updated_at, caps are missing",
            ),
            (
                json!([{"type":"text","value":"gpu"}, {"type":"null"}, {"type":"null"}]),
                "cannot be read: caps is missing; ssh, updated_at are NULL",
            ),
        ] {
            let l = read_host_row(&row);
            assert_eq!(l.state, "invalid", "{row}");
            assert_eq!(l.reason.as_deref(), Some(why), "{row}");
            assert!(l.row().is_none());
        }
        // a host that is no key cannot be matched to anything
        let l = read_host(|c| c[0] = text("a b"));
        assert_eq!(l.state, "invalid");
        assert_eq!(
            l.reason.as_deref(),
            Some("host must be non-empty and contain no whitespace or control characters")
        );
        // the table says so, in a column of its own. Written out by hand: two spaces between
        // columns, SSH 24 wide (the longest value) and STATE 7 (the longest state), nothing
        // after the last cell of a line
        let none = read_host(|c| c[1] = json!({"type":"null"}));
        let reason = "ssh must be `user@host[:port]`: a user of A-Z a-z _ 0-9 . - (32 at most), a host of A-Z a-z 0-9 . - (253 at most) and a port 1-65535; `local` is not accepted, got -oProxyCommand=evil@x";
        assert_eq!(
            render_hosts_table(&[plain.clone(), evil, none]),
            [
                format!("HOST  {:<24}  CAPS  {:<7}  REASON", "SSH", "STATE"),
                format!("gpu   {:<24}  -     ok", "yanggf@100.69.52.22:2222"),
                format!(
                    "gpu   {:<24}  -     {:<7}  {reason}",
                    "-oProxyCommand=evil@x", "invalid"
                ),
                format!(
                    "gpu   {:<24}  -     {:<7}  cannot be read: ssh is NULL",
                    "-", "invalid"
                ),
            ]
            .join("\n")
                + "\n"
        );
        assert_eq!(
            squeeze(&render_hosts_table(&[read_host(|c| c[0] = text("a\u{9b}b"))])),
            "HOST SSH CAPS STATE REASON a\\u{9b}b yanggf@100.69.52.22:2222 - invalid host must be non-empty and contain no whitespace or control characters"
        );
        let json_out = render_hosts_json(&[read_host(|c| {
            c[0] = text("a\u{9b}b");
            c[1] = text("-oProxyCommand=`id`\u{7f}@x")
        })]);
        assert!(
            !json_out.chars().any(|c| is_control(c) && c != '\n'),
            "{json_out}"
        );
    }

    #[test]
    fn only_a_null_window_is_no_window_and_a_text_column_must_be_text() {
        let home = "/home/u";
        let window = |cell: Value| {
            let out = revalidate(
                vec![read("w", move |c| c[2] = cell)],
                &Allow::default(),
                home,
                None,
            );
            (out[0].window.clone(), out[0].state, out[0].reason.clone())
        };
        assert_eq!(window(json!({"type":"null"})), (None, "ok", None));
        assert_eq!(window(text("claude")), (Some("claude".into()), "ok", None));
        for kind in ["integer", "float", "blob", "boolean"] {
            assert_eq!(
                window(json!({"type": kind, "value": "7"})),
                (
                    None,
                    "invalid",
                    Some(format!("cannot be read: window is not text ({kind})"))
                ),
                "{kind}"
            );
        }
        // a cell that is not there is not a NULL either
        let out = revalidate(
            vec![read("w", |c| c.truncate(2))],
            &Allow::default(),
            home,
            None,
        );
        assert_eq!(
            out[0].reason.as_deref(),
            Some(
                "cannot be read: window, dir, name, start, launcher, args, updated_at are missing; enabled is missing"
            )
        );
        // every text column: a cell of another type, or a NULL, does not read as text
        for (i, column) in [
            (0, "host"),
            (1, "session"),
            (3, "dir"),
            (4, "name"),
            (5, "start"),
            (6, "launcher"),
            (7, "args"),
            (9, "updated_at"),
        ] {
            let out = revalidate(
                vec![read("t", |c| c[i] = json!({"type":"integer","value":"5"}))],
                &Allow::default(),
                home,
                None,
            );
            assert_eq!(out[0].state, "invalid", "{column}");
            assert_eq!(
                out[0].reason.as_deref(),
                Some(format!("cannot be read: {column} is not text (integer)").as_str()),
                "{column}"
            );
            let out = revalidate(
                vec![read("t", |c| c[i] = json!({"type":"null"}))],
                &Allow::default(),
                home,
                None,
            );
            assert_eq!(out[0].state, "invalid", "{column}");
            assert_eq!(
                out[0].reason.as_deref(),
                Some(format!("cannot be read: {column} is NULL").as_str()),
                "{column}"
            );
            // the cell that was not text is not shown as if it were
            let shown = match i {
                0 => out[0].host.clone(),
                1 => out[0].session.clone(),
                3..=7 => [
                    out[0].dir.as_ref(),
                    out[0].name.as_ref(),
                    None,
                    out[0].launcher.as_ref(),
                    None,
                ][i - 3]
                    .cloned()
                    .unwrap_or_default(),
                _ => out[0].updated_at.clone().unwrap_or_default(),
            };
            assert_eq!(shown, "", "{column}");
        }
        // `enabled` is an integer cell or nothing
        let enabled = |cell: Value| {
            let out = revalidate(
                vec![read("e", move |c| c[8] = cell)],
                &Allow::default(),
                home,
                None,
            );
            (out[0].state, out[0].reason.clone())
        };
        assert_eq!(enabled(json!({"type":"integer","value":"0"})), ("ok", None));
        assert_eq!(enabled(json!({"type":"integer","value":"1"})), ("ok", None));
        assert_eq!(
            enabled(text("1")),
            (
                "invalid",
                Some("cannot be read: enabled is not an integer (text)".to_owned())
            )
        );
        assert_eq!(
            enabled(json!({"type":"null"})),
            (
                "invalid",
                Some("cannot be read: enabled is NULL".to_owned())
            )
        );
        assert_eq!(
            enabled(json!({"type":"integer","value":"2"})),
            (
                "invalid",
                Some("cannot be read: enabled is not 0 or 1".to_owned())
            )
        );
    }

    #[test]
    fn no_control_character_of_a_row_reaches_the_table_or_the_json() {
        let home = "/home/u";
        let rows = vec![
            read("ctl", |c| {
                c[3] = text("~/ctl");
                c[7] = text(r#"["--remote-control","a\u0003b\u007fc\u009bd"]"#)
            }),
            read("c1", |c| {
                c[3] = text("~/c1");
                c[4] = text("a\u{9b}b")
            }),
            read("del", |c| {
                c[3] = text("~/del");
                c[6] = text("a\u{7f}b")
            }),
            read("start", |c| {
                c[3] = text("~/start");
                c[5] = text("a\u{85}b")
            }),
            read("fine", |_| {}),
        ];
        let out = revalidate(rows, &Allow::default(), home, None);
        assert_eq!(out[0].state, "invalid");
        assert_eq!(
            out[0].reason.as_deref(),
            Some("args value must not contain control characters")
        );
        let (lines, none) = sessions_lines(&out, None, LISTING_NOW, 30 * 60);
        assert!(none.is_empty());
        let table = render_sessions_table(&lines, LISTING_NOW);
        // JSON escapes C0 itself; DEL and C1 are written as the table writes them elsewhere
        assert!(
            table.contains(r#"["--remote-control","a\u0003b\u{7f}c\u{9b}d"]"#),
            "{table}"
        );
        assert!(table.contains("a\\u{9b}b"), "{table}");
        assert!(
            table.contains("cannot be read: start `a\\u{85}b` is unknown"),
            "{table}"
        );
        // the JSON shows every string through `printable` (a JSON reader gets the text
        // `a\u{3}b\u{7f}c\u{9b}d`), so its own text has each backslash escaped
        let json_out = render_sessions_json(&lines);
        assert!(json_out.contains(r"a\\u{3}b\\u{7f}c\\u{9b}d"), "{json_out}");
        assert_eq!(
            serde_json::from_str::<Value>(&json_out).unwrap()[4]["state"],
            json!("ok")
        );
        // a row that is whole is shown as it is, its actual columns all `-`
        assert!(table
            .lines()
            .map(squeeze)
            .any(|l| l == "- nuc fine - continue Bsr nuc ~/c/agent-portal-tpm claude [\"--remote-control\",\"finance-engineering\"] {} default - - - - - 1 ok - - - - - - - - -"));
        for (what, text) in [("table", table), ("json", json_out)] {
            let raw = text
                .chars()
                .filter(|c| is_control(*c) && *c != '\n')
                .collect::<String>();
            assert!(raw.is_empty(), "{what}: {raw:?}");
        }
    }

    #[test]
    fn updated_at_is_a_real_utc_stamp() {
        let home = "/home/u";
        let at = |s: &'static str| {
            let out = revalidate(
                vec![read("date", move |c| c[9] = text(s))],
                &Allow::default(),
                home,
                None,
            );
            (out[0].state, out[0].reason.clone())
        };
        let why = "updated_at must be RFC 3339 UTC (2026-11-28T00:00:00Z)";
        for bad in [
            "2026-99-99T99:99:99Z",
            "2026-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-00-10T00:00:00Z",
            "2026-01-00T00:00:00Z",
            "2026-01-32T00:00:00Z",
            "2026-11-28T24:00:00Z",
            "2026-11-28T23:60:00Z",
            "2026-11-28T23:59:60Z",
            "2026-11-28T00:00:00",
            "2026-11-28T00:00:00+08:00",
            "2026-11-28 00:00:00Z",
            "2026-11-28t00:00:00Z",
            "2026-11-28T00:00:00.Z",
            "2026-11-28T00:00:00.5",
            "20261128T000000Z",
            " 2026-11-28T00:00:00Z",
            "2026-11-28T00:00:00Z\n",
            "٢٠٢٦-11-28T00:00:00Z",
        ] {
            assert_eq!(at(bad), ("invalid", Some(why.to_owned())), "{bad:?}");
        }
        for good in [
            "2026-11-28T00:00:00Z",
            "2028-02-29T23:59:59Z",
            "2000-02-29T12:34:56Z",
            "2026-11-28T00:00:00.5Z",
            "2026-11-28T00:00:00.123456789Z",
            "2024-02-29T00:00:00.000Z",
        ] {
            assert_eq!(at(good), ("ok", None), "{good:?}");
        }
    }

    /// `base()` read back as `ok`, in squad `squad` (flagship or not), on `host`/`session`.
    fn in_squad(host: &str, session: &str, squad: Option<&str>, flagship: bool) -> Listed {
        Listed {
            state: "ok",
            squad: squad.map(str::to_owned),
            flagship,
            ..Listed::from_row(&SessionRow {
                host: host.into(),
                session: session.into(),
                ..base()
            })
        }
    }

    #[test]
    fn a_squad_name_is_1_to_32_of_a_z_0_9_and_dash() {
        for good in [
            "bsr",
            "saleslead",
            "a",
            "0",
            "-",
            "web-function-2",
            &"x".repeat(32),
        ] {
            assert_eq!(parse_squad(good), Ok(good.to_owned()), "{good:?}");
        }
        for bad in [
            "",
            "BSR",
            "Bsr",
            "bsr_1",
            "bsr 1",
            "bsr.x",
            "bsr/x",
            "蝦",
            "bsr\n",
            &"x".repeat(33),
        ] {
            let err = parse_squad(bad).unwrap_err();
            assert_eq!(err, "a squad name must be 1-32 of a-z 0-9 -", "{bad:?}");
        }
    }

    #[test]
    fn squads_come_first_by_name_with_the_flagship_first_then_by_host_and_session() {
        let mut rows = vec![
            in_squad("aaa", "free", None, false),
            in_squad("zzz", "s1", Some("saleslead"), false),
            in_squad("bbb", "s2", Some("saleslead"), true),
            in_squad("mmm", "b2", Some("bsr"), false),
            in_squad("mmm", "b1", Some("bsr"), false),
            in_squad("zzz", "b0", Some("bsr"), true),
            in_squad("Thinkpade15", "b3", Some("bsr"), false),
            in_squad("Aaa", "free", None, false),
        ];
        squad_order(&mut rows);
        let order: Vec<String> = rows
            .iter()
            .map(|r| format!("{}/{}", r.host, r.session))
            .collect();
        assert_eq!(
            order,
            [
                "zzz/b0",
                "Thinkpade15/b3",
                "mmm/b1",
                "mmm/b2",
                "bbb/s2",
                "zzz/s1",
                "Aaa/free",
                "aaa/free"
            ]
        );
    }

    #[test]
    fn env_nudge_notify_wake_on_squad_and_flagship_are_read_from_the_six_cells_after_updated_at() {
        // the cells after `updated_at`: env, nudge and notify first (where the listing and the
        // local copy of `fleet ensure` both read them), then the squad and the flagship, which
        // only the listing sends, and the wake_on after those
        let with = |env: Value, squad: Value, flagship: Value, wake_on: Value| {
            read("bsrnuc", move |c| {
                c.push(env);
                c.push(json!({"type":"null"}));
                c.push(json!({"type":"null"}));
                c.push(squad);
                c.push(flagship);
                c.push(wake_on);
            })
        };
        let one = json!({"type":"integer","value":"1"});
        let zero = json!({"type":"integer","value":"0"});
        let no_env = || text("{}"); // an env cell that reads as no env
        let no_wake = || json!({"type":"null"});
        let r = with(no_env(), text("bsr"), one.clone(), no_wake());
        assert_eq!(
            (r.squad.as_deref(), r.flagship, r.wake_on.as_deref()),
            (Some("bsr"), true, None)
        );
        let r = with(no_env(), text("bsr"), zero.clone(), text("aib:b:t"));
        assert_eq!(
            (r.squad.as_deref(), r.flagship, r.wake_on.as_deref()),
            (Some("bsr"), false, Some("aib:b:t"))
        );
        let r = with(no_env(), json!({"type":"null"}), zero, no_wake());
        assert_eq!(
            (r.squad.as_deref(), r.flagship, r.wake_on.as_deref()),
            (None, false, None)
        );
        // the local copy `fleet ensure` keeps has sixteen cells: the env, the nudge, the notify
        // and the wake_on, the squad and the flagship as NULLs, and the row as it was
        let r = read("bsrnuc", |c| {
            c.push(text("{\"A\":\"x\"}"));
            c.push(json!({"type":"null"}));
            c.push(json!({"type":"null"}));
            c.push(json!({"type":"null"}));
            c.push(json!({"type":"null"}));
            c.push(text("aib:b:t"));
        });
        assert_eq!(
            (
                r.env.as_ref().map(|e| e.len()),
                r.squad.as_deref(),
                r.flagship,
                r.wake_on.as_deref()
            ),
            (Some(1), None, false, Some("aib:b:t"))
        );
        // a copy of a build before env: ten cells, no env either, and the row as it was
        let r = read("bsrnuc", |_| {});
        assert_eq!(
            (
                r.env.as_ref().map(|e| e.len()),
                r.squad.as_deref(),
                r.flagship,
                r.reason.as_deref()
            ),
            (Some(0), None, false, None)
        );
        // the squad is only who sails with whom: a squad cell this build cannot read never
        // makes a row invalid, so what `ensure` starts is decided as it was
        for (squad, flagship) in [
            (json!({"type":"integer","value":"7"}), one.clone()),
            (text("BAD NAME"), text("yes")),
        ] {
            let r = with(no_env(), squad, flagship, no_wake());
            assert_eq!(r.reason, None);
            let out = revalidate(vec![r], &Allow::default(), "/home/u", Some("nuc"));
            assert_eq!(out[0].state, "ok", "{:?}", out[0].reason);
            assert!(out[0].row().is_some());
        }
        // what cannot be read is shown as no squad, and as no flagship
        let r = with(
            no_env(),
            json!({"type":"integer","value":"7"}),
            text("1"),
            no_wake(),
        );
        assert_eq!((r.squad.as_deref(), r.flagship), (None, false));
    }

    #[test]
    fn the_sessions_json_has_squad_null_or_a_name_and_flagship_a_bool() {
        let (lines, _) = sessions_lines(
            &[
                in_squad("nuc", "bsrnuc", Some("bsr"), true),
                in_squad("gpu", "lone", None, false),
            ],
            None,
            LISTING_NOW,
            30 * 60,
        );
        let v: Value = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(
            (v[0]["squad"].clone(), v[0]["flagship"].clone()),
            (json!("bsr"), json!(true))
        );
        assert_eq!(
            (v[1]["squad"].clone(), v[1]["flagship"].clone()),
            (Value::Null, json!(false))
        );
        assert!(v[1].as_object().unwrap().contains_key("squad"));
    }

    #[test]
    fn the_sessions_json_with_a_supervisor_keeps_the_array_and_puts_it_in_each_row() {
        let (lines, _) = sessions_lines(
            &[
                in_squad("nuc", "bsrnuc", Some("bsr"), true),
                in_squad("gpu", "lone", None, false),
            ],
            None,
            LISTING_NOW,
            30 * 60,
        );
        let supervisor = json!({"state": "unknown", "reason": "cort not found"});
        let v: Value =
            serde_json::from_str(&render_sessions_json_with_supervisor(&lines, &supervisor))
                .unwrap();
        // still an array of rows, as every reader parses it; the supervisor rides in each row
        let rows = v.as_array().expect("sessions --json is an array");
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row["supervisor"], supervisor);
        }
        // without one, the field is not there at all, as before
        let v: Value = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert!(v[0].as_object().unwrap().get("supervisor").is_none(), "{v}");
    }

    /// PROBLEM has what needs somebody and nothing else: a claude that works or waits, a row that
    /// is off and a session beyond the list are none.
    #[test]
    fn the_short_listing_names_only_what_needs_somebody() {
        let (lines, _) = sessions_lines(&[a_row("nuc", "bsr", None)], None, LISTING_NOW, 30 * 60);
        let actual = |line: &mut SessionsLine, health: &str, wake: Option<&str>, flag: &str| {
            line.actual = Some(ActualState {
                question: None,
                session_id: None,
                health: Some(health.into()),
                wake: wake.map(str::to_owned),
                flag: Some(flag.into()).filter(|f: &String| !f.is_empty()),
                running: Some(true),
                pid: None,
                pid_start: None,
                activity_at: None,
                health_unknown: None,
                program: None,
                snapshot_at: "2026-11-20T10:10:12Z".into(),
            });
        };
        let with = |change: &dyn Fn(&mut SessionsLine)| {
            let mut line = lines[0].clone();
            actual(&mut line, "idle", None, "");
            change(&mut line);
            problems(&line)
        };
        for quiet in ["busy", "idle", "idle-shells"] {
            let beyond = with(&|l| {
                actual(l, quiet, None, "running-not-desired");
                l.row = None;
            });
            assert!(beyond.is_empty(), "{beyond:?}");
        }
        // a row that is off and runs all the same is somebody's to look at
        assert_eq!(
            with(&|l| {
                actual(l, "idle", None, "running-not-desired");
                l.row.as_mut().unwrap().enabled = Some(false);
            }),
            ["running-not-desired"]
        );
        let mut stale = lines[0].clone();
        stale.run_state = RunState::Stale;
        let out = render_sessions_short(&[stale], LISTING_NOW);
        assert!(out.contains("? = stale report"), "{out}");
        assert!(!out.contains("SNAP") && !out.contains("ACTUAL"), "{out}");
        assert_eq!(
            with(&|l| {
                actual(l, "api-error", Some("cannot-wake"), "desired-not-running");
                l.restart_to_apply = Some(true);
            }),
            [
                "api-error",
                "wake: cannot-wake",
                "desired-not-running",
                "restart-to-apply"
            ]
        );
        assert_eq!(
            with(&|l| l.actual.as_mut().unwrap().health_unknown = Some("odd".into())),
            ["?odd"]
        );
        assert!(with(&|l| {
            actual(l, "idle", None, "desired-not-running");
            l.row.as_mut().unwrap().enabled = Some(false);
        })
        .is_empty());
        let mut line = lines[0].clone();
        let row = line.row.as_mut().unwrap();
        row.args = Some(vec!["--model".into(), "m\u{1b}[31m".into()]);
        row.state = "invalid";
        row.reason = Some("why\u{7}".into());
        let out = render_sessions_short(&[line], LISTING_NOW);
        assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "{out:?}");
    }

    #[test]
    fn a_squad_line_names_its_flagship_then_its_members() {
        let mut off = in_squad("Thinkpade15", "bsrthink", Some("bsr"), false);
        off.enabled = Some(false);
        let mut unread = in_squad("odd", "x", Some("bsr"), false);
        unread.enabled = None;
        let rows = vec![
            in_squad("NUC11i5", "bsrnuc", Some("bsr"), true),
            off,
            unread,
            in_squad("MacBook-Pro.local", "wfmac", Some("saleslead"), true),
            in_squad("lone", "a", Some("nolead"), false),
            in_squad("gpu", "free", None, true),
        ];
        let grouped = squads(&rows);
        assert_eq!(
            squad_lines(&grouped),
            [
                "squad bsr: flagship NUC11i5/bsrnuc (enabled); members: Thinkpade15/bsrthink (disabled), odd/x (unknown)",
                "squad nolead: flagship -; members: lone/a (enabled)",
                "squad saleslead: flagship MacBook-Pro.local/wfmac (enabled); members: -",
            ]
        );
        assert!(squad_lines(&squads(&[in_squad("gpu", "free", None, false)])).is_empty());
        // two flagships in one squad -- in a table that had them before the index was made --
        // are both shown, never one hidden as if it were a member
        let two = squads(&[
            in_squad("a", "x", Some("bsr"), true),
            in_squad("b", "y", Some("bsr"), true),
        ]);
        assert_eq!(
            squad_lines(&two),
            ["squad bsr: flagship a/x (enabled); members: b/y (enabled, also flagship)"]
        );
        // a name from the table is shown, never acted on by the terminal
        let lines = squad_lines(&squads(&[in_squad("h\u{1b}", "s", Some("q\u{7}"), true)]));
        assert_eq!(
            lines,
            ["squad q\\u{7}: flagship h\\u{1b}/s (enabled); members: -"]
        );
    }

    #[test]
    fn a_table_migrated_and_a_table_made_new_are_alike() {
        let columns = |db: &rusqlite::Connection| -> Vec<(String, String, i64, Option<String>)> {
            let mut stmt = db
                .prepare("SELECT name, type, \"notnull\", dflt_value FROM pragma_table_info('claudecat_fleet_sessions_v2') ORDER BY cid")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let old = rusqlite::Connection::open_in_memory().unwrap();
        old.execute_batch("CREATE TABLE claudecat_fleet_sessions_v2 (host TEXT NOT NULL, session TEXT NOT NULL, window TEXT, dir TEXT NOT NULL, name TEXT NOT NULL, start TEXT NOT NULL DEFAULT 'continue', launcher TEXT NOT NULL DEFAULT 'claude', args TEXT NOT NULL DEFAULT '[]', enabled INTEGER NOT NULL DEFAULT 1, updated_at TEXT NOT NULL, PRIMARY KEY(host, session))").unwrap();
        old.execute_batch("INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES ('nuc', 'bsrnuc', '/x', 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')").unwrap();
        for (_, definition) in ADDED_COLUMNS {
            old.execute_batch(&format!(
                "ALTER TABLE {SESSIONS_TABLE} ADD COLUMN {definition}"
            ))
            .unwrap();
        }
        let fresh = rusqlite::Connection::open_in_memory().unwrap();
        fresh.execute_batch(CREATE_SESSIONS_SQL).unwrap();
        assert_eq!(columns(&old), columns(&fresh));
        // an old row, kept as it is, reads its env as the column's default: no env
        let env: String = old
            .query_row(
                "SELECT env FROM claudecat_fleet_sessions_v2 WHERE session = 'bsrnuc'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(env, "{}");
        // and the index takes on either
        for db in [&old, &fresh] {
            db.execute_batch(CREATE_ONE_FLAGSHIP_INDEX_SQL).unwrap();
        }
    }

    // ---- the listing joined with the snapshots ----

    const LISTING_NOW: u64 = 1_795_169_472; // 2026-11-20T10:11:12Z

    /// A table line with its column padding reduced to one space, so cells compare as words.
    fn squeeze(line: &str) -> String {
        line.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// One row of the listing as Turso sends it, read through the rules: `ok` on this machine.
    fn a_row(host: &str, session: &str, window: Option<&str>) -> Listed {
        let r = base();
        let cells = vec![
            text(host),
            text(session),
            window.map(text).unwrap_or_else(|| json!({"type": "null"})),
            text(&r.dir),
            text(&r.name),
            text(r.start.as_str()),
            text(&r.launcher),
            text(&serde_json::to_string(&r.args).unwrap()),
            json!({"type":"integer","value":"1"}),
            text(&r.updated_at),
        ];
        read_cells(
            &[Value::Array(cells)],
            &Allow::default(),
            "/home/u",
            Some("nuc"),
        )
        .into_iter()
        .next()
        .unwrap()
    }

    /// A host's snapshot row: pushed `age` seconds before LISTING_NOW, with `desired` told of
    /// its sessions and `undesired` of its claudes beyond the list.
    fn a_snapshot(
        host: &str,
        age: u64,
        desired: Vec<DesiredSession>,
        undesired: Vec<UndesiredSession>,
    ) -> Row {
        let mut snap = crate::fleet::assemble(
            host,
            "linux",
            LISTING_NOW - age,
            Ok(json!({"load_1m": 0.5})),
            Some(vec![]),
        );
        snap.desired_sessions = Some(desired);
        snap.undesired_sessions = Some(undesired);
        Row {
            host: host.to_owned(),
            updated_at: snap.collected_at.clone(),
            snapshot: snap,
        }
    }

    fn desired(
        session: &str,
        window: Option<&str>,
        running: Option<bool>,
        health: Option<&str>,
        flag: Option<&str>,
    ) -> DesiredSession {
        DesiredSession {
            question: None,
            session: session.to_owned(),
            window: window.map(str::to_owned),
            enabled: true,
            state: "ok".to_owned(),
            running,
            pid: running.filter(|r| *r).map(|_| 4242),
            pid_start: None,
            activity_at: running
                .filter(|r| *r)
                .map(|_| "2026-11-20T10:10:02Z".to_owned()),
            session_id: None,
            health: health.map(str::to_owned),
            health_unknown: None,
            wake: None,
            flag: flag.map(str::to_owned),
            variant: None,
            model: None,
            program: None,
        }
    }

    #[test]
    fn variant_and_model_are_told_in_the_listing_json_and_table_fresh_and_stale() {
        let mut gateway = desired("bsr", None, Some(true), Some("idle"), None);
        gateway.variant = Some("gateway".to_owned());
        gateway.model = Some("meta/muse-ember-1.1:free".to_owned());
        let plain = desired("work", Some("claude"), Some(true), Some("idle"), None);
        let mut stale = desired("bsr", None, Some(true), None, None);
        stale.variant = Some("subscription".to_owned());
        stale.model = Some("some-model".to_owned());
        let stray = UndesiredSession {
            question: None,
            tmux: "stray".to_owned(),
            pid: 9,
            cwd: Some("/home/u/stray".to_owned()),
            running: true,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            flag: "running-not-desired".to_owned(),
            variant: Some("gateway".to_owned()),
            model: Some("meta/muse-ember-1.1:free".to_owned()),
        };
        let snapshots = vec![
            a_snapshot("nuc", 60, vec![gateway, plain], vec![stray]),
            a_snapshot("gpu", 7200, vec![stale], vec![]),
        ];
        let rows = vec![
            a_row("nuc", "bsr", None),
            a_row("nuc", "work", Some("claude")),
            a_row("gpu", "bsr", None),
        ];
        let (lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        // the line carries the matching snapshot entry's variant and model
        assert_eq!(
            (lines[0].variant.as_deref(), lines[0].model.as_deref()),
            (Some("gateway"), Some("meta/muse-ember-1.1:free"))
        );
        assert_eq!(
            (lines[1].variant.as_deref(), lines[1].model.as_deref()),
            (None, None)
        );
        // stale: `actual` is none and the word is `last_seen`'s — the variant and model are
        // the stale snapshot's all the same
        assert_eq!(lines[2].run_state, RunState::Stale);
        assert!(lines[2].actual.is_none() && lines[2].last_seen.is_some());
        assert_eq!(
            (lines[2].variant.as_deref(), lines[2].model.as_deref()),
            (Some("subscription"), Some("some-model"))
        );
        // a claude beyond the desired list carries what its snapshot told of it
        assert_eq!(undesired.len(), 1);
        assert_eq!(
            (
                undesired[0].variant.as_deref(),
                undesired[0].model.as_deref()
            ),
            (Some("gateway"), Some("meta/muse-ember-1.1:free"))
        );
        // JSON: the keys are always there, `null` where unknown
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(v[0]["variant"], json!("gateway"));
        assert_eq!(v[0]["model"], json!("meta/muse-ember-1.1:free"));
        assert_eq!(v[1]["variant"], Value::Null);
        assert_eq!(v[1]["model"], Value::Null);
        assert_eq!(v[2]["variant"], json!("subscription"));
        assert_eq!(v[2]["model"], json!("some-model"));
        // table: VARIANT after FLAG, `<variant>/<model>`, `-` where unknown
        let table = render_sessions_table(&lines, LISTING_NOW);
        let squeezed: Vec<String> = table.lines().map(squeeze).collect();
        assert!(squeezed[0].contains("FLAG VARIANT SNAP"), "{table}");
        assert!(
            squeezed[1].contains("gateway/meta/muse-ember-1.1:free"),
            "{table}"
        );
        assert!(squeezed[2].contains(" idle - - - 1m"), "{table}");
        assert!(squeezed[3].contains("subscription/some-model"), "{table}");
    }

    #[test]
    fn rows_join_their_hosts_snapshots_by_session_and_window() {
        let rows = vec![
            a_row("nuc", "bsr", None),
            a_row("nuc", "work", Some("claude")),
            a_row("gpu", "bsr", None),
        ];
        let same_window = desired("work", Some("claude"), Some(true), Some("busy"), None);
        let no_window_told = desired("bsr", None, Some(false), None, Some("desired-not-running"));
        // a window the row does not name: no word of that (session, window)
        let other_window = desired("bsr", Some("other"), Some(true), Some("busy"), None);
        let snapshots = vec![
            a_snapshot(
                "nuc",
                60,
                vec![no_window_told, same_window, other_window],
                vec![],
            ),
            // gpu told nothing of its desired sessions, but told of a claude beyond the list
            a_snapshot(
                "gpu",
                3600,
                vec![],
                vec![UndesiredSession {
                    question: None,
                    tmux: "stray".to_owned(),
                    pid: 9,
                    cwd: Some("/home/u/stray".to_owned()),
                    running: true,
                    activity_at: Some("2026-11-20T10:00:00Z".to_owned()),
                    session_id: None,
                    health: Some("idle".to_owned()),
                    health_unknown: None,
                    flag: "running-not-desired".to_owned(),
                    variant: None,
                    model: None,
                }],
            ),
        ];
        let (lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert_eq!(lines.len(), 3);
        // (session, window) found: told, with the snapshot's own moment
        assert_eq!(
            (
                lines[1].session.as_str(),
                lines[1].actual.as_ref().and_then(|a| a.running),
                lines[1].actual.as_ref().and_then(|a| a.pid),
                lines[1].actual.as_ref().and_then(|a| a.flag.as_deref()),
                lines[1]
                    .actual
                    .as_ref()
                    .map(|a| a.snapshot_at.as_str())
                    .unwrap_or_default(),
            ),
            ("work", Some(true), Some(4242), None, "2026-11-20T10:10:12Z",)
        );
        // a snapshot of a host that never pushed: nothing said of its rows
        assert!(lines.iter().all(|l| l.host != "mac"));
        // the snapshot table could not be read: nothing actual is told, and nothing beyond
        let (blind, none) = sessions_lines(&rows, None, LISTING_NOW, 30 * 60);
        assert_eq!(blind.len(), 3);
        assert!(blind.iter().all(|l| l.actual.is_none()));
        assert!(none.is_empty());
        // a host that told nothing of its desired sessions says nothing of the rows either
        let (told, _) = sessions_lines(
            &[a_row("gpu", "bsr", None)],
            Some(&[a_snapshot("gpu", 60, vec![], vec![])]),
            LISTING_NOW,
            30 * 60,
        );
        assert!(told[0].actual.is_none());
        // a snapshot of a build before the fields: told, but each field not
        let old = DesiredSession {
            question: None,
            session: "bsr".to_owned(),
            window: None,
            enabled: true,
            state: "ok".to_owned(),
            running: None,
            pid: None,
            pid_start: None,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            wake: None,
            flag: None,
            variant: None,
            model: None,
            program: None,
        };
        let (told, _) = sessions_lines(
            &[a_row("nuc", "bsr", None)],
            Some(&[a_snapshot("nuc", 60, vec![old], vec![])]),
            LISTING_NOW,
            30 * 60,
        );
        let actual = told[0].actual.as_ref().unwrap();
        assert_eq!(
            (
                actual.running,
                actual.pid,
                actual.activity_at.as_deref(),
                actual.health.as_deref(),
                actual.flag.as_deref(),
                actual.snapshot_at.as_str()
            ),
            (None, None, None, None, None, "2026-11-20T10:10:12Z")
        );
        // the claudes beyond the list are lines of the host whose snapshot said them; gpu's
        // snapshot is an hour old, past the limit, so its word is last_seen, not actual
        assert_eq!(undesired.len(), 1);
        assert_eq!(undesired[0].run_state, RunState::Stale);
        assert!(undesired[0].actual.is_none());
        assert_eq!(
            (
                undesired[0].row.is_none(),
                undesired[0].host.as_str(),
                undesired[0].session.as_str(),
                undesired[0].dir.as_deref(),
                undesired[0].last_seen.as_ref().and_then(|a| a.pid),
                undesired[0]
                    .last_seen
                    .as_ref()
                    .and_then(|a| a.flag.as_deref()),
            ),
            (
                true,
                "gpu",
                "stray",
                Some("/home/u/stray"),
                Some(9),
                Some("running-not-desired")
            )
        );
        // a host with no snapshot row of its own says nothing of its rows, and none beyond
        let (told, beyond) = sessions_lines(
            &[a_row("mac", "m", None)],
            Some(&snapshots),
            LISTING_NOW,
            30 * 60,
        );
        assert!(told[0].actual.is_none());
        assert_eq!(beyond.len(), 1, "only gpu's snapshot told of one");
    }

    /// An undesired snapshot entry whose (host, session) a desired row now names is the
    /// row's own claude as of the snapshot: one line, the row's, never two. An entry no row
    /// names is still its own line, fresh or stale alike.
    #[test]
    fn an_undesired_entry_a_desired_row_now_names_is_not_a_second_line() {
        let stray = |pid: u32| UndesiredSession {
            question: None,
            tmux: "bsr".to_owned(),
            pid,
            cwd: Some("/home/u/bsr".to_owned()),
            running: true,
            activity_at: Some("2026-11-20T10:00:00Z".to_owned()),
            session_id: None,
            health: Some("idle".to_owned()),
            health_unknown: None,
            flag: "running-not-desired".to_owned(),
            variant: None,
            model: None,
        };
        // (a) a fresh snapshot, taken before the row was set: the undesired entry is stale
        // word of the row's own claude, and the row's line is the only one
        let rows = vec![a_row("nuc", "bsr", None)];
        let snapshots = vec![a_snapshot("nuc", 60, vec![], vec![stray(9)])];
        let (lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].session, "bsr");
        assert!(lines[0].row.is_some());
        assert!(undesired.is_empty(), "{undesired:?}");
        // (b) no desired row names it: still listed, as ainews & co. before registration
        let (lines, undesired) = sessions_lines(&[], Some(&snapshots), LISTING_NOW, 30 * 60);
        assert!(lines.is_empty());
        assert_eq!(undesired.len(), 1);
        assert_eq!(undesired[0].session, "bsr");
        assert!(undesired[0].row.is_none());
        let (lines, undesired) = sessions_lines(
            &[a_row("gpu", "bsr", None)],
            Some(&snapshots),
            LISTING_NOW,
            30 * 60,
        );
        assert_eq!(lines.len(), 1);
        assert_eq!(
            undesired.len(),
            1,
            "another host's row is not this snapshot's"
        );
        // (c) a stale snapshot: the row wins there too, its last_seen kept as the row logic
        // already keeps it, and no second stale line stands beside it
        let snapshots = vec![a_snapshot(
            "nuc",
            7200,
            vec![desired("bsr", None, Some(true), Some("busy"), None)],
            vec![stray(9)],
        )];
        let (lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].run_state, RunState::Stale);
        assert_eq!(lines[0].last_seen.as_ref().and_then(|a| a.pid), Some(4242));
        assert!(undesired.is_empty(), "{undesired:?}");
    }

    #[test]
    fn the_sessions_table_shows_the_actual_columns_and_row_for_validity() {
        // a row told of its claude, one not told, and a claude beyond the desired list
        let rows = vec![a_row("nuc", "bsr", None), a_row("gpu", "bsr", None)];
        let snapshots = vec![
            a_snapshot(
                "nuc",
                60,
                vec![desired("bsr", None, Some(true), Some("busy"), None)],
                vec![UndesiredSession {
                    question: None,
                    tmux: "stray".to_owned(),
                    pid: 9,
                    cwd: Some("/home/u/stray".to_owned()),
                    running: true,
                    activity_at: Some("2026-11-20T10:00:00Z".to_owned()),
                    session_id: None,
                    health: Some("compact-stuck".to_owned()),
                    health_unknown: None,
                    flag: "running-not-desired".to_owned(),
                    variant: None,
                    model: None,
                }],
            ),
            a_snapshot(
                "gpu",
                7200,
                vec![desired(
                    "bsr",
                    None,
                    Some(false),
                    None,
                    Some("desired-not-running"),
                )],
                vec![],
            ),
        ];
        let (mut lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        lines.extend(undesired);
        let out = render_sessions_table(&lines, LISTING_NOW);
        let squeezed: Vec<String> = out.lines().map(squeeze).collect();
        assert_eq!(
            squeezed,
            [
                "SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON RUN ACTUAL PID ACTIVE HEALTH WAKE FLAG VARIANT SNAP",
                "- nuc bsr - continue Bsr nuc ~/c/agent-portal-tpm claude [\"--remote-control\",\"finance-engineering\"] {} default - - - - - 1 ok yes - 4242 1m busy - - - 1m",
                // gpu's report is two hours old, past the limit: RUN says what it said then,
                // ACTUAL is `-*`, PID/ACTIVE/HEALTH/WAKE/FLAG are dashes, SNAP still its age, and a legend follows
                "- gpu bsr - continue Bsr nuc ~/c/agent-portal-tpm claude [\"--remote-control\",\"finance-engineering\"] {} default - - - - - 1 ok ? (no 2h ago) -* - - - - - - 2h",
                "- nuc stray - - - /home/u/stray - - - - - - - - - - - yes - 9 11m compact-stuck - running-not-desired - 1m",
                "? = stale report: RUN is what the last report said (see SNAP), not what runs now; ACTUAL -* = unknown then",
            ],
            "{out}"
        );
    }

    #[test]
    fn the_sessions_table_without_snapshots_shows_dashes_for_all_it_cannot_tell() {
        let rows = vec![a_row("nuc", "bsr", None)];
        let (lines, undesired) = sessions_lines(&rows, None, LISTING_NOW, 30 * 60);
        assert!(undesired.is_empty());
        let out = render_sessions_table(&lines, LISTING_NOW);
        let squeezed: Vec<String> = out.lines().map(squeeze).collect();
        assert_eq!(
            squeezed,
            [
                "SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON RUN ACTUAL PID ACTIVE HEALTH WAKE FLAG VARIANT SNAP",
                "- nuc bsr - continue Bsr nuc ~/c/agent-portal-tpm claude [\"--remote-control\",\"finance-engineering\"] {} default - - - - - 1 ok - - - - - - - - -",
            ],
            "{out}"
        );
    }

    #[test]
    fn the_sessions_table_shows_the_actual_program_separately_from_en_and_run() {
        // EN is the row's autostart setting, RUN whether the launcher's claude runs, and
        // ACTUAL the program in front of the pane: three facts, told apart. A program the
        // snapshot told nothing of (a shell in front, an older build) is `-`; a stale
        // snapshot's program is not shown as now, only `-*` (unknown, stale).
        let mut off = a_row("nuc", "offcodex", None);
        off.enabled = Some(false);
        let mut manual_codex = desired(
            "offcodex",
            None,
            Some(false),
            None,
            Some("desired-not-running"),
        );
        manual_codex.program = Some("codex".to_owned());
        let mut enabled_codex = desired(
            "oncodex",
            None,
            Some(false),
            None,
            Some("desired-not-running"),
        );
        enabled_codex.program = Some("codex".to_owned());
        let shell_only = desired(
            "shellonly",
            None,
            Some(false),
            None,
            Some("desired-not-running"),
        );
        let mut stale_codex = desired("stalecodex", None, Some(true), Some("busy"), None);
        stale_codex.program = Some("codex".to_owned());
        let rows = vec![
            off,
            a_row("nuc", "oncodex", None),
            a_row("nuc", "shellonly", None),
            a_row("gpu", "stalecodex", None),
        ];
        let snapshots = vec![
            a_snapshot(
                "nuc",
                60,
                vec![manual_codex, enabled_codex, shell_only],
                vec![],
            ),
            a_snapshot("gpu", 7200, vec![stale_codex], vec![]),
        ];
        let (lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert!(undesired.is_empty());
        let table = render_sessions_table(&lines, LISTING_NOW);
        let squeezed: Vec<String> = table.lines().map(squeeze).collect();
        assert!(squeezed[0].contains("RUN ACTUAL PID"), "{table}");
        // (a) disabled, then run by hand under codex: ACTUAL says so, and the row is not
        // shown as an absence alarm even though the (pre-disable) snapshot told
        // `desired-not-running` beside it. (b) enabled but another program runs: ACTUAL
        // differs, RUN/FLAG keep their mismatch. (c) nothing but a shell: ACTUAL unknown,
        // `-`. (d) stale (gpu, two hours old): ACTUAL `-*`, the stale program not shown.
        let common = "Bsr nuc ~/c/agent-portal-tpm claude \
            [\"--remote-control\",\"finance-engineering\"] {} default - - - - -";
        let expected: Vec<String> = vec![
            "SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY \
             WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON RUN ACTUAL PID ACTIVE HEALTH \
             WAKE FLAG VARIANT SNAP"
                .to_owned(),
            format!("- nuc offcodex - continue {common} 0 ok no codex - - - - disabled - 1m"),
            format!(
                "- nuc oncodex - continue {common} 1 ok no codex - - - - desired-not-running - 1m"
            ),
            format!(
                "- nuc shellonly - continue {common} 1 ok no - - - - - desired-not-running - 1m"
            ),
            format!("- gpu stalecodex - continue {common} 1 ok ? (yes 2h ago) -* - - - - - - 2h"),
            "? = stale report: RUN is what the last report said (see SNAP), not what runs now; ACTUAL -* = unknown then".to_owned(),
        ];
        assert_eq!(squeezed, expected, "{table}");
        // the JSON is untouched by the table's `disabled`: it still carries the snapshot's
        // own flag and program for the disabled row
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        let offcodex = v.iter().find(|r| r["session"] == "offcodex").unwrap();
        assert_eq!(offcodex["actual"]["program"], json!("codex"), "{v:?}");
        assert_eq!(
            offcodex["actual"]["flag"],
            json!("desired-not-running"),
            "{v:?}"
        );
        let stalecodex = v.iter().find(|r| r["session"] == "stalecodex").unwrap();
        assert_eq!(stalecodex["actual"], Value::Null, "{v:?}");
        assert_eq!(stalecodex["last_seen"]["program"], json!("codex"), "{v:?}");
    }

    /// A snapshot as an older macOS build pushes it: the desired report cannot be told there
    /// and no `panes_told` either, fresh or old.
    fn a_mac_snapshot(host: &str, age: u64) -> Row {
        let mut row = a_snapshot(host, age, vec![], vec![]);
        row.snapshot.os = "macos".into();
        row.snapshot.desired_sessions = None;
        row.snapshot.undesired_sessions = None;
        row.snapshot.desired_sessions_error = Some("no process tree to read on this OS".to_owned());
        row
    }

    /// One claude a macOS snapshot told of, in tmux session `tmux` at `cwd`.
    fn mac_session(pid: u32, cwd: &str, tmux: Option<&str>) -> crate::fleet::Session {
        crate::fleet::Session {
            pid,
            cwd: cwd.to_owned(),
            cpu_percent: 0.0,
            elapsed_secs: 0,
            tmux: tmux.map(str::to_owned),
            ..Default::default()
        }
    }

    /// A macOS snapshot told by the new build: `told` of its pane list and its `sessions`.
    fn a_mac_snapshot_told(
        host: &str,
        age: u64,
        told: Option<bool>,
        sessions: Vec<crate::fleet::Session>,
    ) -> Row {
        let mut row = a_mac_snapshot(host, age);
        row.snapshot.panes_told = told;
        row.snapshot.sessions = sessions;
        row
    }

    /// A stale host's line: RUN says what the last report said then, never as now; PID, ACTIVE,
    /// HEALTH, WAKE and FLAG are dashes; SNAP is its age. In JSON `actual` is null and the old
    /// word is in `last_seen`, for the yes, the no and the not-said alike.
    #[test]
    fn a_stale_report_is_shown_as_then_not_now() {
        let rows = vec![
            a_row("yes-host", "bsr", None),
            a_row("no-host", "bsr", None),
            a_row("mute-host", "bsr", None),
        ];
        let snapshots = vec![
            a_snapshot(
                "yes-host",
                10_800,
                vec![desired("bsr", None, Some(true), Some("busy"), None)],
                vec![UndesiredSession {
                    question: None,
                    tmux: "stray".to_owned(),
                    pid: 9,
                    cwd: None,
                    running: true,
                    activity_at: None,
                    session_id: None,
                    health: None,
                    health_unknown: None,
                    flag: "running-not-desired".to_owned(),
                    variant: None,
                    model: None,
                }],
            ),
            a_snapshot(
                "no-host",
                10_800,
                vec![desired(
                    "bsr",
                    None,
                    Some(false),
                    None,
                    Some("desired-not-running"),
                )],
                vec![],
            ),
            a_snapshot(
                "mute-host",
                10_800,
                vec![desired("bsr", None, None, None, None)],
                vec![],
            ),
        ];
        let (lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert!(lines.iter().all(|l| l.run_state == RunState::Stale));
        assert!(lines.iter().all(|l| l.actual.is_none()));
        assert_eq!(
            lines[0].last_seen.as_ref().and_then(|a| a.running),
            Some(true)
        );
        assert_eq!(
            lines[1].last_seen.as_ref().and_then(|a| a.running),
            Some(false)
        );
        assert_eq!(lines[2].last_seen.as_ref().and_then(|a| a.running), None);
        assert!(lines.iter().all(|l| l.snapshot_at.is_some()));
        // the claude beyond the list of a stale host is read the same way
        assert_eq!(undesired.len(), 1);
        assert_eq!(undesired[0].run_state, RunState::Stale);
        assert!(undesired[0].actual.is_none());
        assert_eq!(undesired[0].last_seen.as_ref().and_then(|a| a.pid), Some(9));

        let mut all = lines;
        all.extend(undesired);
        let out = render_sessions_table(&all, LISTING_NOW);
        assert!(out.contains("? (yes 3h ago)"), "{out}");
        assert!(out.contains("? (no 3h ago)"), "{out}");
        // the stale yes line: no pid, no health, no flag from then
        let yes_line = out.lines().find(|l| l.contains("yes-host")).unwrap();
        assert!(yes_line.contains("? (yes 3h ago)"), "{out}");
        assert!(
            !yes_line.contains("4242") && !yes_line.contains("busy"),
            "{out}"
        );
        assert_eq!(
            out.matches("reporting build does not report sessions")
                .count(),
            0,
            "{out}"
        );

        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&all)).unwrap();
        let of = |host: &str, session: &str| {
            v.iter()
                .find(|l| l["host"] == host && l["session"] == session)
                .unwrap()
                .clone()
        };
        let yes = of("yes-host", "bsr");
        assert_eq!(yes["run_state"], "stale");
        assert_eq!(yes["actual"], Value::Null);
        assert_eq!(yes["last_seen"]["running"], json!(true));
        assert_eq!(yes["last_seen"]["pid"], json!(4242));
        assert_eq!(yes["snapshot_at"], "2026-11-20T07:11:12Z");
        assert_eq!(yes["run_reason"], Value::Null);
        let no = of("no-host", "bsr");
        assert_eq!(no["run_state"], "stale");
        assert_eq!(no["last_seen"]["running"], json!(false));
        let mute = of("mute-host", "bsr");
        assert_eq!(mute["run_state"], "stale");
        assert_eq!(mute["last_seen"]["running"], Value::Null);
        let stray = of("yes-host", "stray");
        assert_eq!(stray["run_state"], "stale");
        assert_eq!(stray["actual"], Value::Null);
        assert_eq!(stray["last_seen"]["running"], json!(true));
    }

    /// At exactly the limit a report is not stale; a second past it, it is — in the future as in
    /// the past. An `updated_at` that cannot be read is stale however fresh everything else looks.
    #[test]
    fn stale_at_the_limit_not_at_it_and_never_fresh_unreadable() {
        let rows = vec![a_row("nuc", "bsr", None)];
        let at = |age: u64| {
            sessions_lines(
                &rows,
                Some(&[a_snapshot(
                    "nuc",
                    age,
                    vec![desired("bsr", None, Some(true), None, None)],
                    vec![],
                )]),
                LISTING_NOW,
                30 * 60,
            )
            .0[0]
                .run_state
        };
        assert_eq!(at(30 * 60), RunState::Running);
        assert_eq!(at(30 * 60 + 1), RunState::Stale);
        // in the future: within the limit is fresh (at it included), just past it and far past
        // it are stale — a clock ahead must not keep an old report looking fresh
        for (ahead, stale) in [
            (30 * 60 - 1, false),
            (30 * 60, false),
            (30 * 60 + 1, true),
            (365 * 86_400, true),
        ] {
            assert_eq!(
                report_is_stale(
                    &crate::fleet::rfc3339_utc(LISTING_NOW + ahead),
                    LISTING_NOW,
                    30 * 60,
                ),
                stale,
                "{ahead}s in the future"
            );
        }

        let mut unreadable = a_snapshot(
            "nuc",
            60,
            vec![desired("bsr", None, Some(true), None, None)],
            vec![],
        );
        unreadable.updated_at = "yesterday".into();
        let (lines, _) = sessions_lines(&rows, Some(&[unreadable]), LISTING_NOW, 30 * 60);
        assert_eq!(lines[0].run_state, RunState::Stale);
        assert!(lines[0].actual.is_none());
        assert_eq!(
            lines[0].last_seen.as_ref().and_then(|a| a.running),
            Some(true)
        );
        assert_eq!(lines[0].snapshot_at.as_deref(), Some("yesterday"));
        let out = render_sessions_table(&lines, LISTING_NOW);
        assert!(out.contains("? (yes)"), "{out}");
        assert!(!out.contains("ago"), "{out}");
    }

    /// macOS by a build that told nothing of its desired sessions and no `panes_told` (as
    /// `a_mac_snapshot` reads), fresh or three hours old: both are
    /// `platform_not_reported` and `n/a`, with one line under the table saying so.
    #[test]
    fn macos_is_platform_not_reported_fresh_and_old() {
        let rows = vec![
            a_row("mac-fresh", "bsr", None),
            a_row("mac-old", "bsr", None),
        ];
        let snapshots = vec![
            a_mac_snapshot("mac-fresh", 60),
            a_mac_snapshot("mac-old", 10_800),
        ];
        let (lines, _) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert!(
            lines
                .iter()
                .all(|l| l.run_state == RunState::PlatformNotReported),
            "{lines:?}"
        );
        assert!(lines
            .iter()
            .all(|l| l.actual.is_none() && l.last_seen.is_none()));
        assert!(lines.iter().all(|l| l.snapshot_at.is_some()));
        let out = render_sessions_table(&lines, LISTING_NOW);
        assert_eq!(
            out.matches("n/a: the reporting build does not report sessions yet")
                .count(),
            1,
            "{out}"
        );
        assert!(!out.contains("? = stale"), "{out}");
        for line in out.lines().filter(|l| l.contains("mac-")) {
            let squeezed = squeeze(line);
            assert!(squeezed.split_whitespace().any(|w| w == "n/a"), "{out}");
        }
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert!(
            v.iter().all(|l| l["run_state"] == "platform_not_reported"),
            "{v:?}"
        );
        assert!(v
            .iter()
            .all(|l| l["actual"] == Value::Null && l["last_seen"] == Value::Null));
    }

    /// A macOS snapshot that told its `panes_told`: a claude below the row's tmux session is
    /// `running` (its pid, nothing else known), none below it where the pane list was read is
    /// `not_running`, and none where it was not is `not_told` with the reason the other
    /// not-told rows use. RUN on a Mac means a claude below a pane of that tmux session, not
    /// that it is in the foreground.
    #[test]
    fn macos_with_panes_told_says_whether_a_claude_runs_below_the_session() {
        let rows = || {
            vec![
                a_row("mac-run", "bsr", None),
                a_row("mac-stop", "bsr", None),
                a_row("mac-mute", "bsr", None),
                a_row("mac-old", "bsr", None),
            ]
        };
        let snapshots = vec![
            // a claude below a pane of the row's tmux session; another below a session whose
            // name only starts the same is not it, and a tmux-less one is not either
            a_mac_snapshot_told(
                "mac-run",
                60,
                Some(true),
                vec![
                    mac_session(99, "/Users/u/bsr2", Some("bsr2")),
                    mac_session(4242, "/Users/u/elsewhere", Some("bsr")),
                    mac_session(55, "/Users/u/nowhere", None),
                ],
            ),
            a_mac_snapshot_told(
                "mac-stop",
                60,
                Some(true),
                vec![mac_session(99, "/Users/u/bsr2", Some("bsr2"))],
            ),
            a_mac_snapshot_told("mac-mute", 60, Some(false), vec![]),
            // an older build: no `panes_told`, and a matching claude changes nothing
            a_mac_snapshot_told(
                "mac-old",
                60,
                None,
                vec![mac_session(4242, "/Users/u/x", Some("bsr"))],
            ),
        ];
        let (lines, undesired) = sessions_lines(&rows(), Some(&snapshots), LISTING_NOW, 30 * 60);
        let line = |host: &str| lines.iter().find(|l| l.host == host).unwrap();
        let run = line("mac-run");
        assert_eq!(run.run_state, RunState::Running);
        assert_eq!(
            (
                run.actual.as_ref().and_then(|a| a.running),
                run.actual.as_ref().and_then(|a| a.pid),
                run.actual.as_ref().and_then(|a| a.activity_at.as_deref()),
                run.actual.as_ref().and_then(|a| a.health.as_deref()),
                run.actual.as_ref().and_then(|a| a.wake.as_deref()),
                run.actual.as_ref().and_then(|a| a.flag.as_deref()),
            ),
            (Some(true), Some(4242), None, None, None, None),
            "HEALTH, ACTIVE, WAKE and FLAG stay untold on a Mac"
        );
        assert!(run.last_seen.is_none());
        let stop = line("mac-stop");
        assert_eq!(stop.run_state, RunState::NotRunning);
        assert_eq!(
            (
                stop.actual.as_ref().and_then(|a| a.running),
                stop.actual.as_ref().and_then(|a| a.pid),
            ),
            (Some(false), None)
        );
        let mute = line("mac-mute");
        assert_eq!(mute.run_state, RunState::NotTold);
        assert_eq!(
            mute.run_reason.as_deref(),
            Some("the snapshot does not say whether it runs")
        );
        assert_eq!(mute.actual.as_ref().and_then(|a| a.running), None);
        let old = line("mac-old");
        assert_eq!(old.run_state, RunState::PlatformNotReported);
        assert!(old.actual.is_none() && old.last_seen.is_none());
        // no claude beyond the list is ever a Mac line: its snapshot tells no undesired ones
        assert!(undesired.is_empty(), "{undesired:?}");

        let out = render_sessions_table(&lines, LISTING_NOW);
        let shown = |host: &str| squeeze(out.lines().find(|l| l.contains(host)).unwrap());
        assert!(shown("mac-run").contains(" yes - 4242 "), "{out}");
        assert!(
            shown("mac-stop").split_whitespace().any(|w| w == "no"),
            "{out}"
        );
        assert!(
            shown("mac-mute").split_whitespace().any(|w| w == "-"),
            "{out}"
        );
        assert!(
            shown("mac-old").split_whitespace().any(|w| w == "n/a"),
            "{out}"
        );
        assert_eq!(
            out.matches("n/a: the reporting build does not report sessions yet")
                .count(),
            1,
            "{out}"
        );
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        let of = |host: &str| v.iter().find(|l| l["host"] == host).unwrap().clone();
        // `actual` has a Linux row's keys, null (absent) where not known
        assert_eq!(
            of("mac-run")["actual"],
            json!({"running": true, "pid": 4242, "snapshot_at": "2026-11-20T10:10:12Z"})
        );
        assert_eq!(of("mac-run")["run_state"], "running");
        assert_eq!(of("mac-run")["run_reason"], Value::Null);
        assert_eq!(
            of("mac-stop")["actual"],
            json!({"running": false, "snapshot_at": "2026-11-20T10:10:12Z"})
        );
        assert_eq!(of("mac-stop")["run_state"], "not_running");
        assert_eq!(of("mac-mute")["run_state"], "not_told");
        assert_eq!(
            of("mac-mute")["run_reason"],
            "the snapshot does not say whether it runs"
        );
        assert_eq!(
            of("mac-mute")["actual"]["snapshot_at"],
            "2026-11-20T10:10:12Z"
        );
        assert!(of("mac-mute")["actual"].get("running").is_none(), "{v:?}");
        assert_eq!(of("mac-old")["run_state"], "platform_not_reported");
        assert_eq!(of("mac-old")["actual"], Value::Null);
    }

    /// Several claudes below one Mac tmux session: the one in the row's directory is the row's,
    /// else the lowest pid -- and a matching claude is running even where the pane list is
    /// told not told (its `tmux` was told by a read list to be there at all).
    /// What the picked claude's own files said is the row's, and a build that told none of it
    /// leaves it untold.
    #[test]
    fn macos_tells_the_health_of_the_claude_it_picked() {
        let mut busy = mac_session(200, "/Users/u/other", Some("bsr"));
        busy.health = Some("busy".into());
        let mut asked = mac_session(300, "/Users/u/work", Some("bsr"));
        asked.health = Some("dialog".into());
        asked.activity_at = Some("2026-12-30T05:00:00Z".into());
        asked.session_id = Some("one".into());
        let mut both = vec![busy.clone(), asked.clone()];
        both[0].session_id = Some("two".into());
        let row = a_mac_snapshot_told("mac", 5, Some(true), vec![busy, asked]);
        let told = mac_actual(&row.snapshot, "bsr", Some("~/work"), "at").unwrap();
        assert_eq!(told.pid, Some(300));
        assert_eq!(told.health.as_deref(), Some("dialog"));
        assert_eq!(told.activity_at.as_deref(), Some("2026-12-30T05:00:00Z"));
        assert_eq!(told.session_id.as_deref(), Some("one"));
        let row = a_mac_snapshot_told("mac", 5, Some(true), both);
        let told = mac_actual(&row.snapshot, "bsr", Some("~/work"), "at").unwrap();
        assert_eq!(told.session_id, None, "two conversations below the session");

        let helper = mac_session(100, "/Users/u/work", Some("bsr"));
        let mut own = mac_session(300, "/Users/u/work", Some("bsr"));
        own.health = Some("idle".into());
        let row = a_mac_snapshot_told("mac", 5, Some(true), vec![helper, own]);
        let told = mac_actual(&row.snapshot, "bsr", Some("~/work"), "at").unwrap();
        assert_eq!(
            (told.pid, told.health.as_deref()),
            (Some(300), Some("idle"))
        );

        let old = r#"{"pid":7,"cwd":"/w","cpu_percent":0.0,"elapsed_secs":1,"tmux":"bsr"}"#;
        let old: crate::fleet::Session = serde_json::from_str(old).unwrap();
        // what is not told is not written: a Linux snapshot reads as it did
        assert!(!serde_json::to_string(&old).unwrap().contains("health"));
        let row = a_mac_snapshot_told("mac", 5, Some(true), vec![old]);
        let told = mac_actual(&row.snapshot, "bsr", None, "at").unwrap();
        assert_eq!((told.health, told.activity_at), (None, None));
    }

    #[test]
    fn macos_picks_the_claude_in_the_rows_directory_else_the_lowest_pid() {
        // `a_row`'s directory as stored is `~/c/agent-portal-tpm`
        let mut row = a_row("mac", "bsr", None);
        row.dir = Some("~/work".into());
        let pick = |sessions: Vec<crate::fleet::Session>| {
            sessions_lines(
                std::slice::from_ref(&row),
                Some(&[a_mac_snapshot_told("mac", 60, Some(false), sessions)]),
                LISTING_NOW,
                30 * 60,
            )
            .0[0]
                .actual
                .as_ref()
                .and_then(|a| a.pid)
        };
        assert_eq!(
            pick(vec![
                mac_session(200, "/Users/u/other", Some("bsr")),
                mac_session(300, "/Users/u/work", Some("bsr")),
            ]),
            Some(300),
            "the one in the row's directory, as stored under `~/`"
        );
        assert_eq!(
            pick(vec![
                mac_session(300, "/Users/u/other", Some("bsr")),
                mac_session(200, "?", Some("bsr")),
            ]),
            Some(200),
            "no directory told: the lowest pid"
        );
        assert_eq!(
            pick(vec![
                mac_session(300, "/Users/u/work/deep", Some("bsr")),
                mac_session(200, "/Users/u/work", Some("bsr")),
            ]),
            Some(200),
            "a directory below the row's is not the row's directory"
        );
        // an absolute row directory is compared whole, tidied
        let mut abs = a_row("mac", "bsr", None);
        abs.dir = Some("/Users/u/work/".into());
        let (lines, _) = sessions_lines(
            &[abs],
            Some(&[a_mac_snapshot_told(
                "mac",
                60,
                Some(true),
                vec![
                    mac_session(200, "/Users/u/other", Some("bsr")),
                    mac_session(300, "/Users/u/work", Some("bsr")),
                ],
            )]),
            LISTING_NOW,
            30 * 60,
        );
        assert_eq!(lines[0].actual.as_ref().and_then(|a| a.pid), Some(300));
    }

    /// `cwd_matches_dir` on a `~/…` row: the path below the home matches only at a path
    /// boundary -- `~/a/x` is `/Users/u/a/x`, not `/Users/u/ba/x` (where `a/x` is only the
    /// tail of the `ba` component) and not a directory below it.
    #[test]
    fn cwd_matches_dir_matches_a_home_relative_dir_only_at_a_path_boundary() {
        assert!(cwd_matches_dir("/Users/u/a/x", "~/a/x"));
        assert!(cwd_matches_dir("/a/x", "~/a/x"));
        assert!(!cwd_matches_dir("/Users/u/ba/x", "~/a/x"));
        assert!(!cwd_matches_dir("/Users/u/a/x2", "~/a/x"));
        assert!(!cwd_matches_dir("/Users/u/a/x/deep", "~/a/x"));
        assert!(!cwd_matches_dir("?", "~/a/x"));
        assert!(!cwd_matches_dir("", "~/a/x"));
        assert!(cwd_matches_dir("/Users/u/a/x/", "/Users/u/a/x"));
        assert!(!cwd_matches_dir("/Users/u/ba/x", "/Users/u/a/x"));
    }

    /// A stale Mac report is stale as any host's: RUN says what it said then, `actual` is null
    /// and the old word is in `last_seen` -- for the yes, the no and the not-told alike. Only
    /// the older build's `n/a` is stale-proof, as it always was.
    #[test]
    fn a_stale_mac_report_is_shown_as_then_not_now() {
        let rows = vec![
            a_row("mac-yes", "bsr", None),
            a_row("mac-no", "bsr", None),
            a_row("mac-mute", "bsr", None),
            a_row("mac-old", "bsr", None),
        ];
        let snapshots = vec![
            a_mac_snapshot_told(
                "mac-yes",
                10_800,
                Some(true),
                vec![mac_session(4242, "/Users/u/x", Some("bsr"))],
            ),
            a_mac_snapshot_told("mac-no", 10_800, Some(true), vec![]),
            a_mac_snapshot_told("mac-mute", 10_800, Some(false), vec![]),
            a_mac_snapshot_told(
                "mac-old",
                10_800,
                None,
                vec![mac_session(4242, "/Users/u/x", Some("bsr"))],
            ),
        ];
        let (lines, _) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        let line = |host: &str| lines.iter().find(|l| l.host == host).unwrap();
        assert_eq!(line("mac-yes").run_state, RunState::Stale);
        assert!(line("mac-yes").actual.is_none());
        assert_eq!(
            (
                line("mac-yes").last_seen.as_ref().and_then(|a| a.running),
                line("mac-yes").last_seen.as_ref().and_then(|a| a.pid),
            ),
            (Some(true), Some(4242))
        );
        assert_eq!(line("mac-no").run_state, RunState::Stale);
        assert_eq!(
            line("mac-no").last_seen.as_ref().and_then(|a| a.running),
            Some(false)
        );
        assert_eq!(line("mac-mute").run_state, RunState::Stale);
        assert_eq!(
            line("mac-mute").last_seen.as_ref().and_then(|a| a.running),
            None
        );
        assert_eq!(line("mac-old").run_state, RunState::PlatformNotReported);
        assert!(line("mac-old").last_seen.is_none());

        let out = render_sessions_table(&lines, LISTING_NOW);
        assert!(out.contains("? (yes 3h ago)"), "{out}");
        assert!(out.contains("? (no 3h ago)"), "{out}");
        let mute_line = out.lines().find(|l| l.contains("mac-mute")).unwrap();
        assert!(squeeze(mute_line).contains(" ? "), "{out}");
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        let yes = v.iter().find(|l| l["host"] == "mac-yes").unwrap();
        assert_eq!(yes["run_state"], "stale");
        assert_eq!(yes["actual"], Value::Null);
        assert_eq!(yes["last_seen"]["running"], json!(true));
        assert_eq!(yes["last_seen"]["pid"], json!(4242));
        assert_eq!(yes["run_reason"], Value::Null);
    }

    /// What `not_told` says and why: no snapshot for the host, the snapshots unreadable, the
    /// host's own error where its report could not be told, and no such session in a fresh
    /// snapshot (whose SNAP still shows). A fresh no is `not_running`, a fresh yes `running`.
    #[test]
    fn not_told_carries_its_reason() {
        let rows = vec![
            a_row("nuc", "bsr", None),
            a_row("gpu", "bsr", None),
            a_row("error-host", "bsr", None),
            a_row("other-host", "bsr", None),
        ];
        let mut error_host = a_snapshot("error-host", 60, vec![], vec![]);
        error_host.snapshot.desired_sessions = None;
        error_host.snapshot.desired_sessions_error =
            Some("not told within the time left".to_owned());
        let snapshots = vec![
            a_snapshot(
                "nuc",
                60,
                vec![desired(
                    "bsr",
                    None,
                    Some(false),
                    None,
                    Some("desired-not-running"),
                )],
                vec![],
            ),
            error_host,
            a_snapshot(
                "other-host",
                60,
                vec![desired("other", None, Some(true), None, None)],
                vec![],
            ),
        ];
        let (lines, _) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        let run = |host: &str| {
            let l = lines.iter().find(|l| l.host == host).unwrap();
            (
                l.run_state,
                l.run_reason.as_deref().map(str::to_owned),
                l.snapshot_at.clone(),
            )
        };
        assert_eq!(
            run("nuc"),
            (
                RunState::NotRunning,
                None,
                Some("2026-11-20T10:10:12Z".into())
            )
        );
        assert_eq!(
            run("gpu"),
            (
                RunState::NotTold,
                Some("no snapshot for this host".into()),
                None
            )
        );
        assert_eq!(
            run("error-host"),
            (
                RunState::NotTold,
                Some("not told within the time left".into()),
                Some("2026-11-20T10:10:12Z".into())
            )
        );
        assert_eq!(
            run("other-host"),
            (
                RunState::NotTold,
                Some("no such session in the snapshot".into()),
                Some("2026-11-20T10:10:12Z".into())
            )
        );
        // SNAP is filled in where there is a snapshot but no word of the session
        let out = render_sessions_table(&lines, LISTING_NOW);
        let other = out.lines().find(|l| l.contains("other-host")).unwrap();
        assert!(squeeze(other).ends_with("1m"), "{out}");
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        let gpu = v.iter().find(|l| l["host"] == "gpu").unwrap();
        assert_eq!(gpu["run_state"], "not_told");
        assert_eq!(gpu["run_reason"], "no snapshot for this host");
        assert_eq!(gpu["snapshot_at"], Value::Null);
        // the snapshots themselves could not be read
        let (blind, _) = sessions_lines(&rows, None, LISTING_NOW, 30 * 60);
        assert!(blind.iter().all(|l| l.run_state == RunState::NotTold));
        assert!(blind
            .iter()
            .all(|l| l.run_reason.as_deref() == Some("snapshots unreadable")));
        assert!(blind.iter().all(|l| l.snapshot_at.is_none()));
    }

    /// A fresh Linux host's line is unchanged but for the added fields: `actual` as it always
    /// was, `run_state` saying what it says, `last_seen` null.
    #[test]
    fn a_fresh_linux_line_gains_only_the_added_fields() {
        let rows = vec![a_row("nuc", "bsr", None)];
        let snapshots = vec![a_snapshot(
            "nuc",
            60,
            vec![desired("bsr", None, Some(true), Some("busy"), None)],
            vec![],
        )];
        let (lines, _) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert_eq!(lines[0].run_state, RunState::Running);
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(
            v[0]["actual"],
            json!({
                "running": true, "pid": 4242, "activity_at": "2026-11-20T10:10:02Z",
                "health": "busy", "snapshot_at": "2026-11-20T10:10:12Z",
            })
        );
        assert_eq!(v[0]["run_state"], "running");
        assert_eq!(v[0]["run_reason"], Value::Null);
        assert_eq!(v[0]["snapshot_at"], "2026-11-20T10:10:12Z");
        assert_eq!(v[0]["last_seen"], Value::Null);
    }

    #[test]
    fn the_json_gains_actual_and_a_claude_beyond_the_list_has_no_state() {
        let rows = vec![a_row("nuc", "bsr", None), a_row("gpu", "bsr", None)];
        let snapshots = vec![a_snapshot(
            "nuc",
            60,
            vec![desired("bsr", None, Some(true), Some("api-error"), None)],
            vec![UndesiredSession {
                question: None,
                tmux: "stray".to_owned(),
                pid: 9,
                cwd: None,
                running: true,
                activity_at: None,
                session_id: None,
                health: None,
                health_unknown: None,
                flag: "running-not-desired".to_owned(),
                variant: None,
                model: None,
            }],
        )];
        let (mut lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        lines.extend(undesired);
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(v.len(), 3);
        // a row whose snapshot says nothing of it: null, not a guess
        assert_eq!(v[1]["actual"], Value::Null);
        assert_eq!(v[1]["state"], "ok");
        // a row told: the actual object, every field it told
        assert_eq!(
            v[0]["actual"],
            json!({
                "running": true, "pid": 4242, "activity_at": "2026-11-20T10:10:02Z",
                "health": "api-error", "snapshot_at": "2026-11-20T10:10:12Z",
            }),
            "the flag it did not tell is not written"
        );
        // a claude beyond the list: no row, no state, and its own word in actual
        assert_eq!(v[2]["state"], Value::Null);
        assert_eq!(v[2]["session"], "stray");
        assert!(v[2].get("dir").is_none(), "its directory could not be read");
        assert_eq!(
            v[2]["actual"],
            json!({
                "running": true, "pid": 9, "flag": "running-not-desired",
                "snapshot_at": "2026-11-20T10:10:12Z",
            })
        );
    }

    #[test]
    fn an_unknown_health_status_is_shown_as_questioned_in_the_table_and_the_json() {
        let rows = vec![a_row("nuc", "bsr", None), a_row("gpu", "bsr", None)];
        let mut plain = desired("bsr", None, Some(true), None, None);
        plain.health_unknown = Some("frobnicate".to_owned());
        // a hostile, over-long one: capped at the snapshot's edge and escaped where printed
        let mut hostile = desired("bsr", None, Some(true), None, None);
        hostile.health_unknown = Some(format!("\u{1b}[2J\u{202e}{}", "x".repeat(60)));
        let snapshots = vec![
            a_snapshot("nuc", 60, vec![plain], vec![]),
            a_snapshot("gpu", 60, vec![hostile], vec![]),
        ];
        let (lines, undesired) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        assert!(undesired.is_empty());
        let out = render_sessions_table(&lines, LISTING_NOW);
        assert!(out.contains("?frobnicate"), "{out}");
        // the hostile one: no raw escape or direction mark reaches the terminal, and the
        // status is capped (ESC + `[2J` + RLO + 27 x = UNKNOWN_STATUS_MAX_CHARS characters)
        assert!(!out.contains('\u{1b}'), "{out:?}");
        assert!(!out.contains('\u{202e}'), "{out:?}");
        let capped = format!("\\u{{1b}}[2J\\u{{202e}}{}", "x".repeat(27));
        assert!(out.contains(&format!("?{capped}")), "{out}");
        assert!(!out.contains(&"x".repeat(29)), "{out}");
        // JSON: `health_unknown` beside the untold health — which is not written at all
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(v[0]["actual"]["health_unknown"], "frobnicate");
        assert!(v[0]["actual"].get("health").is_none(), "{v:?}");
        assert_eq!(v[1]["actual"]["health_unknown"], capped);
        assert!(v[1]["actual"].get("health").is_none(), "{v:?}");
        assert!(!render_sessions_json(&lines).contains('\u{1b}'));
    }

    #[test]
    fn a_claude_idle_with_background_shells_is_told_idle_shells_not_idle() {
        // whoever restarts or closes a session reads HEALTH: one at its prompt with shells
        // still running (`shell` in its pid file) is told `idle-shells`, never plain `idle`
        let stray = UndesiredSession {
            question: None,
            tmux: "stray".to_owned(),
            pid: 9,
            cwd: Some("/srv/stray".to_owned()),
            running: true,
            activity_at: None,
            session_id: None,
            health: Some(crate::fleet_actual::IDLE_SHELLS.to_owned()),
            health_unknown: None,
            flag: "running-not-desired".to_owned(),
            variant: None,
            model: None,
        };
        let snapshots = vec![a_snapshot("nuc", 60, vec![], vec![stray])];
        let (lines, undesired) = sessions_lines(
            &[a_row("nuc", "bsr", None)],
            Some(&snapshots),
            LISTING_NOW,
            30 * 60,
        );
        let mut all = lines;
        all.extend(undesired);
        let out = render_sessions_table(&all, LISTING_NOW);
        assert!(out.contains("idle-shells"), "{out}");
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&all)).unwrap();
        let stray = v.iter().find(|l| l["session"] == "stray").unwrap();
        assert_eq!(stray["actual"]["health"], "idle-shells");
    }

    #[test]
    fn an_unknown_status_of_a_claude_beyond_the_list_is_shown() {
        // the undesired path: no row names this claude, its snapshot carries an unknown status,
        // and the listing shows it — `?<status>` in the table, `health_unknown` in the JSON
        let stray = UndesiredSession {
            question: None,
            tmux: "stray".to_owned(),
            pid: 9,
            cwd: Some("/srv/stray".to_owned()),
            running: true,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: Some("frobnicate".to_owned()),
            flag: "running-not-desired".to_owned(),
            variant: None,
            model: None,
        };
        let snapshots = vec![a_snapshot("nuc", 60, vec![], vec![stray])];
        let (lines, undesired) = sessions_lines(
            &[a_row("nuc", "bsr", None)],
            Some(&snapshots),
            LISTING_NOW,
            30 * 60,
        );
        assert_eq!(undesired.len(), 1);
        assert_eq!(
            undesired[0]
                .actual
                .as_ref()
                .and_then(|a| a.health_unknown.as_deref()),
            Some("frobnicate")
        );
        let mut all = lines;
        all.extend(undesired);
        let out = render_sessions_table(&all, LISTING_NOW);
        assert!(out.contains("?frobnicate"), "{out}");
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&all)).unwrap();
        let stray = v.iter().find(|l| l["session"] == "stray").unwrap();
        assert_eq!(stray["actual"]["health_unknown"], "frobnicate");
        assert!(stray["actual"].get("health").is_none(), "{stray}");
    }

    // ---- nudge and notify ----------------------------------------------------------------

    #[test]
    fn a_nudge_is_one_to_500_characters_with_no_control_character() {
        let with = |nudge: &str| {
            check_row(&SessionRow {
                nudge: Some(nudge.to_owned()),
                ..base()
            })
        };
        assert_eq!(with("continue"), Ok(()));
        assert_eq!(with(&"x".repeat(500)), Ok(()));
        // 500 characters, not bytes
        assert_eq!(with(&"é".repeat(500)), Ok(()));
        assert_eq!(
            with(""),
            Err(format!("nudge {NUDGE_RULE}")),
            "an empty nudge is none"
        );
        assert_eq!(with(&"x".repeat(501)), Err(format!("nudge {NUDGE_RULE}")));
        for bad in ["a\nb", "a\rb", "a\u{3}b", "a\u{7f}b", "a\u{9b}b", "\n"] {
            assert_eq!(
                with(bad),
                Err("nudge must not contain control characters".to_owned()),
                "{bad:?}"
            );
        }
        // no nudge is the default, and the default itself is a nudge the rule accepts
        assert_eq!(check_row(&base()), Ok(()));
        assert_eq!(check_nudge(DEFAULT_NUDGE), Ok(()));
        assert!(!DEFAULT_NUDGE.contains('\n'));
    }

    #[test]
    fn a_notify_is_aib_board_to_with_each_part_of_the_name_alphabet() {
        let with = |n: &str| {
            check_row(&SessionRow {
                notify: Some(n.to_owned()),
                ..base()
            })
        };
        for good in [
            "aib:claude-code:NUC",
            "aib:agent-portal-tpm:thinkpad,mgpu",
            "aib:a.b_c:D-1",
            &format!("aib:{}:{}", "b".repeat(64), "t".repeat(64)),
        ] {
            assert_eq!(with(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "aib",
            "aib:board",
            "aib:board:",
            "aib::to",
            "aib:board:to:more",
            "AIB:board:to",
            "http:board:to",
            "aib:bo ard:to",
            "aib:board:to\n",
            "aib:board:t\u{3}o",
            "aib:bo/ard:to",
            "aib:bo;ard:to",
            "aib:-board:to",
            "aib:board:-to",
            &format!("aib:{}:to", "b".repeat(65)),
            &format!("aib:board:{}", "t".repeat(65)),
        ] {
            assert_eq!(with(bad), Err(format!("notify {NOTIFY_RULE}")), "{bad:?}");
        }
        assert_eq!(
            parse_notify("aib:claude-code:NUC,mgpu"),
            Ok(("claude-code".to_owned(), "NUC,mgpu".to_owned()))
        );
    }

    #[test]
    fn a_wake_on_is_parsed_as_a_notify_is_and_says_so_in_its_own_words() {
        // the same shape, the same names, the same comma list
        assert_eq!(
            parse_wake_on("aib:claude-code:catgpu,NUC"),
            Ok(("claude-code".to_owned(), "catgpu,NUC".to_owned()))
        );
        assert_eq!(
            parse_wake_on("aib:b:t"),
            Ok(("b".to_owned(), "t".to_owned()))
        );
        // refused as a notify is refused, but in the wake-on's own words
        for bad in [
            "",
            "aib",
            "aib:board",
            "aib::to",
            "slack:a:b",
            "aib:board:to:x",
        ] {
            assert_eq!(
                parse_wake_on(bad),
                Err(format!("wake-on {NOTIFY_RULE}")),
                "{bad:?}"
            );
        }
        // an empty name in the to is refused, in words that say so, and not as a notify's rule
        for bad in ["aib:b:catgpu,", "aib:b:,x", "aib:b:a,,b", "aib:b:,"] {
            let e = parse_wake_on(bad).unwrap_err();
            assert!(e.contains("empty name"), "{bad:?}: {e}");
            assert!(!e.contains(NOTIFY_RULE), "{bad:?}: {e}");
        }
        // a notify keeps its acceptance of such a to
        assert!(parse_notify("aib:b:catgpu,").is_ok());
        assert!(parse_notify("aib:b:,x").is_ok());
        assert!(check_row(&SessionRow {
            wake_on: Some("aib:b:catgpu,".into()),
            ..base()
        })
        .unwrap_err()
        .contains("empty name"));
        // and the row is held to it
        assert_eq!(
            check_row(&SessionRow {
                wake_on: Some("aib:claude-code:catgpu".into()),
                ..base()
            }),
            Ok(())
        );
        assert_eq!(
            check_row(&SessionRow {
                wake_on: Some("aib:-b:t".into()),
                ..base()
            })
            .unwrap_err(),
            format!("wake-on {NOTIFY_RULE}")
        );
    }

    #[test]
    fn nudge_notify_and_wake_on_are_read_and_null_or_missing_is_none() {
        let with = |nudge: Value, notify: Value, wake_on: Value| {
            read("bsrnuc", move |c| {
                c.push(text("{}"));
                c.push(nudge);
                c.push(notify);
                c.push(json!({"type":"null"}));
                c.push(json!({"type":"null"}));
                c.push(wake_on);
            })
        };
        let null = || json!({"type":"null"});
        let r = with(
            text("keep going"),
            text("aib:claude-code:NUC"),
            text("aib:claude-code:NUC"),
        );
        assert_eq!(
            (
                r.nudge.as_deref(),
                r.notify.as_deref(),
                r.wake_on.as_deref(),
                r.reason.as_deref()
            ),
            (
                Some("keep going"),
                Some("aib:claude-code:NUC"),
                Some("aib:claude-code:NUC"),
                None
            )
        );
        let r = with(null(), null(), null());
        assert_eq!(
            (r.nudge, r.notify, r.wake_on, r.reason),
            (None, None, None, None)
        );
        // a copy of a build before them: no such cells, and the row as it was -- a row of an
        // old binary has no wake_on cell, so it reads as none
        let r = read("bsrnuc", |c| {
            c.push(text("{}"));
            c.push(null());
            c.push(null());
        });
        assert_eq!(
            (r.nudge, r.notify, r.wake_on, r.reason),
            (None, None, None, None)
        );
        // a cell of another type: the row cannot be read
        let r = with(json!({"type":"integer","value":"1"}), null(), null());
        assert_eq!(
            r.reason.as_deref(),
            Some("cannot be read: nudge is not text (integer)")
        );
        let r = with(null(), json!({"type":"blob","base64":"AA=="}), null());
        assert_eq!(
            r.reason.as_deref(),
            Some("cannot be read: notify is not text (blob)")
        );
        let r = with(null(), null(), json!({"type":"integer","value":"1"}));
        assert_eq!(
            r.reason.as_deref(),
            Some("cannot be read: wake_on is not text (integer)")
        );
        // a text the rules refuse is refused again on the read, so a row written by hand is
        // never acted on: the reason names the field
        for (nudge, notify, wake_on, said) in [
            (
                text("a\nb"),
                null(),
                null(),
                "nudge must not contain control characters",
            ),
            (text(""), null(), null(), "nudge must be 1-500 characters"),
            (
                null(),
                text("aib:x"),
                null(),
                "notify must be aib:<board>:<to>",
            ),
            (
                null(),
                null(),
                text("slack:a:b"),
                "wake-on must be aib:<board>:<to>",
            ),
        ] {
            let out = revalidate(
                vec![with(nudge, notify, wake_on)],
                &Allow::default(),
                "/home/u",
                Some("nuc"),
            );
            assert_eq!(out[0].state, "invalid");
            assert!(
                out[0].reason.as_deref().unwrap_or("").contains(said),
                "{:?}",
                out[0].reason
            );
            assert!(out[0].row().is_none());
        }
        // a good one reaches the row to act on
        let out = revalidate(
            vec![with(
                text("go on"),
                text("aib:claude-code:NUC"),
                text("aib:claude-code:NUC,mgpu"),
            )],
            &Allow::default(),
            "/home/u",
            Some("nuc"),
        );
        let row = out[0].row().expect("ok");
        assert_eq!(
            (
                row.nudge.as_deref(),
                row.notify.as_deref(),
                row.wake_on.as_deref()
            ),
            (
                Some("go on"),
                Some("aib:claude-code:NUC"),
                Some("aib:claude-code:NUC,mgpu")
            )
        );
    }

    #[test]
    fn the_upsert_writes_nudge_notify_and_wake_on_as_text_or_null() {
        let membership = Membership {
            squad: None,
            flagship: false,
        };
        let args = |row: &SessionRow| {
            upsert_session_request(row, &membership)["stmt"]["args"]
                .as_array()
                .unwrap()
                .clone()
        };
        let plain = args(&base());
        assert_eq!(plain.len(), 19);
        assert_eq!(plain[18], json!({"type":"integer","value":"0"}));
        assert_eq!(
            (&plain[13], &plain[14], &plain[15]),
            (
                &json!({"type":"null"}),
                &json!({"type":"null"}),
                &json!({"type":"null"})
            )
        );
        let set = args(&SessionRow {
            nudge: Some("go on".into()),
            notify: Some("aib:b:t".into()),
            wake_on: Some("aib:b:t2".into()),
            ..base()
        });
        assert_eq!(set[13], text("go on"));
        assert_eq!(set[14], text("aib:b:t"));
        assert_eq!(set[15], text("aib:b:t2"));
        // the columns are in the table of a new database, in the migration, and in the writes,
        // in one order
        assert!(CREATE_SESSIONS_SQL
            .contains("env TEXT NOT NULL DEFAULT '{}', nudge TEXT, notify TEXT, wake_on TEXT, group_name TEXT, aib_aliases TEXT NOT NULL DEFAULT '[]',"));
        assert_eq!(
            ADDED_COLUMNS.map(|(name, _)| name),
            [
                "squad",
                "flagship",
                "env",
                "nudge",
                "notify",
                "wake_on",
                "group_name",
                "aib_aliases",
                "on_demand"
            ]
        );
        assert!(UPSERT_SESSION_SQL.contains(
            "flagship, env, nudge, notify, wake_on, group_name, aib_aliases, on_demand) VALUES"
        ));
        assert!(UPSERT_SESSION_SQL.contains(
            "nudge = excluded.nudge, notify = excluded.notify, wake_on = excluded.wake_on"
        ));
    }

    #[test]
    fn the_table_and_the_json_show_nudge_notify_wake_on_and_wake() {
        let row = |nudge: Option<&str>, notify: Option<&str>, wake_on: Option<&str>| Listed {
            state: "ok",
            ..Listed::from_row(&SessionRow {
                nudge: nudge.map(str::to_owned),
                notify: notify.map(str::to_owned),
                wake_on: wake_on.map(str::to_owned),
                ..base()
            })
        };
        let rows = vec![
            Listed {
                session: "a".into(),
                ..row(None, None, None)
            },
            Listed {
                session: "b".into(),
                ..row(Some("go on"), Some("aib:claude-code:NUC"), Some("aib:b:t2"))
            },
            Listed {
                session: "c".into(),
                ..row(Some("tab\there"), None, None)
            },
        ];
        let mut told = desired("a", None, Some(true), Some("compact-stuck"), None);
        told.wake = Some("cannot-wake".to_owned());
        let snapshots = vec![a_snapshot("nuc", 60, vec![told], vec![])];
        let (lines, _) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        let out = render_sessions_table(&lines, LISTING_NOW);
        let squeezed: Vec<String> = out.lines().map(squeeze).collect();
        assert!(
            squeezed[0].contains("ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW"),
            "{out}"
        );
        assert!(
            squeezed[0].contains("HEALTH WAKE FLAG VARIANT SNAP"),
            "{out}"
        );
        // NUDGE: `default` for none, the text otherwise (shown through `printable`); NOTIFY and
        // WAKE_ON `-` for none
        assert!(
            squeezed[1].contains(
                " {} default - - - - - 1 ok yes - 4242 1m compact-stuck cannot-wake - - 1m"
            ),
            "{out}"
        );
        assert!(
            squeezed[2].contains(" {} go on aib:claude-code:NUC aib:b:t2 - - - 1 ok - "),
            "{out}"
        );
        assert!(
            squeezed[3].contains(" {} tab\\u{9}here - - - - - 1 ok "),
            "{out}"
        );
        // the JSON: nudge, notify and wake_on as given, null for none; wake in `actual`
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(
            (&v[0]["nudge"], &v[0]["notify"], &v[0]["wake_on"]),
            (&Value::Null, &Value::Null, &Value::Null)
        );
        assert_eq!(v[1]["nudge"], "go on");
        assert_eq!(v[1]["notify"], "aib:claude-code:NUC");
        assert_eq!(v[1]["wake_on"], "aib:b:t2");
        assert_eq!(v[0]["actual"]["wake"], "cannot-wake");
        assert!(v[1]["actual"].is_null());
    }

    // ---- the aib names: --group, --aib-alias, AIB_NAME and AIB_AUTHOR ---------------------

    /// `base()` with a group and aliases, started new, with no flags of its own.
    fn grouped(group: Option<&str>, aliases: &[&str]) -> SessionRow {
        SessionRow {
            args: vec![],
            start: Start::New,
            group: group.map(str::to_owned),
            aib_aliases: aliases.iter().map(|a| (*a).to_owned()).collect(),
            on_demand: false,
            ..base()
        }
    }

    #[test]
    fn a_group_and_an_alias_are_held_to_their_characters_and_length() {
        let longest = "a".repeat(32);
        for good in ["bsr", "wf-2", "0", &longest] {
            assert_eq!(check_row(&grouped(Some(good), &[])), Ok(()), "{good}");
            assert_eq!(check_row(&grouped(None, &[good])), Ok(()), "{good}");
        }
        // upper case: an alias only
        assert_eq!(check_row(&grouped(None, &["NUC", "mGpu"])), Ok(()));
        assert_eq!(
            check_row(&grouped(Some("NUC"), &[])),
            Err(format!("group {GROUP_RULE}"))
        );
        let long = "a".repeat(33);
        for bad in ["", "-a", "a b", "a,b", "a_b", "a.b", "é", "a\n", &long] {
            assert_eq!(
                check_row(&grouped(Some(bad), &[])),
                Err(format!("group {GROUP_RULE}")),
                "{bad:?}"
            );
            // any one of the aliases
            assert_eq!(
                check_row(&grouped(None, &["fine", bad])),
                Err(format!("aib-alias {AIB_ALIAS_RULE}")),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_group_and_aliases_are_written_and_read_back_in_the_cells_after_wake_on() {
        let membership = Membership::default();
        let args = |row: &SessionRow| {
            upsert_session_request(row, &membership)["stmt"]["args"]
                .as_array()
                .unwrap()
                .clone()
        };
        let none = args(&base());
        assert_eq!(
            (&none[16], &none[17]),
            (&json!({"type":"null"}), &text("[]"))
        );
        let set = args(&grouped(Some("bsr"), &["NUC", "mgpu"]));
        assert_eq!(
            (&set[16], &set[17]),
            (&text("bsr"), &text("[\"NUC\",\"mgpu\"]"))
        );
        let with = |group: Value, aliases: Value| {
            read("bsrnuc", move |c| {
                let null = || json!({"type":"null"});
                c.extend([text("{}"), null(), null(), null(), null(), null()]);
                c.extend([group, aliases]);
            })
        };
        let r = with(text("bsr"), text("[\"NUC\",\"mgpu\"]"));
        assert_eq!(r.group.as_deref(), Some("bsr"));
        assert_eq!(
            r.aib_aliases,
            Some(vec!["NUC".to_owned(), "mgpu".to_owned()])
        );
        assert_eq!(r.reason, None);
        let r = with(json!({"type":"null"}), text("[]"));
        assert_eq!((r.group, r.aib_aliases), (None, Some(vec![])));
        // a local copy from before them: no cell, none
        let r = read("bsrnuc", |_| {});
        assert_eq!((r.group, r.aib_aliases), (None, Some(vec![])));
        // a cell that cannot be read makes the row invalid, and says which
        let one = || json!({"type":"integer","value":"1"});
        for (group, aliases, said) in [
            (one(), text("[]"), "group_name is not text (integer)"),
            (text("g"), one(), "aib_aliases is not text (integer)"),
            (text("g"), json!({"type":"null"}), "aib_aliases is NULL"),
            (
                text("g"),
                text("NUC"),
                "aib_aliases is not a JSON array of strings",
            ),
        ] {
            let r = with(group, aliases);
            assert_eq!(
                r.reason.as_deref(),
                Some(format!("cannot be read: {said}").as_str())
            );
        }
    }

    /// A `group_name` / `aib_aliases` cell that reads back as text but breaks the names' rules
    /// makes the row `invalid` on revalidation, as `fleet sessions` reads it: `validate`'s
    /// refusal, not the cell's shape, says so. A NULL group is none, and refuses nothing.
    #[test]
    fn revalidate_refuses_a_bad_group_or_aliases_read_back_as_text() {
        let read_back = |group: Value, aliases: Value| {
            let r = base();
            let null = || json!({"type":"null"});
            let mut c = vec![
                text(&r.host),
                text(&r.session),
                null(),
                text(&r.dir),
                text(&r.name),
                text(r.start.as_str()),
                text(&r.launcher),
                text(&serde_json::to_string(&r.args).unwrap()),
                json!({"type":"integer","value":"1"}),
                text(&r.updated_at),
            ];
            c.extend([text("{}"), null(), null(), null(), null(), null()]);
            c.extend([group, aliases]);
            read_cells(
                &[Value::Array(c)],
                &Allow::default(),
                "/home/u",
                Some("nuc"),
            )
            .into_iter()
            .next()
            .unwrap()
        };
        let good = read_back(text("bsr"), text("[\"mgpu\",\"NUC\"]"));
        assert_eq!((good.state, good.reason.as_deref()), ("ok", None));
        let none = read_back(json!({"type":"null"}), text("[]"));
        assert_eq!(
            (none.state, none.reason.as_deref()),
            ("ok", None),
            "no group is no fault"
        );
        for (group, aliases, said) in [
            (text("NUC"), text("[]"), format!("group {GROUP_RULE}")),
            (text("-bsr"), text("[]"), format!("group {GROUP_RULE}")),
            (
                text("bsr"),
                text("[\"a,b\"]"),
                format!("aib-alias {AIB_ALIAS_RULE}"),
            ),
            (
                text("bsr"),
                text("[\"\"]"),
                format!("aib-alias {AIB_ALIAS_RULE}"),
            ),
            (
                text("bsr"),
                text("[\"-x\"]"),
                format!("aib-alias {AIB_ALIAS_RULE}"),
            ),
        ] {
            let r = read_back(group, aliases);
            assert_eq!(r.state, "invalid", "{said}");
            assert!(
                r.reason.as_deref().is_some_and(|why| why.contains(&said)),
                "{said}: {:?}",
                r.reason
            );
            assert_eq!(r.row(), None, "an invalid row is no row to act on");
        }
    }

    /// In `--json`, `aib_aliases` is as `args` and `env` are: on a desired row's line only
    /// where its cell could be read (there as `[]` for none), omitted where it could not, and
    /// absent from a line with no row at all.
    #[test]
    fn aib_aliases_in_json_follows_args_and_env() {
        let row = a_row("nuc", "bsr", None);
        let (lines, _) =
            sessions_lines(std::slice::from_ref(&row), Some(&[]), LISTING_NOW, 30 * 60);
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(
            v[0]["aib_aliases"],
            json!([]),
            "a readable cell, none given"
        );
        assert!(v[0].get("args").is_some() && v[0].get("env").is_some());

        let mut unreadable = row;
        unreadable.aib_aliases = None;
        let (lines, _) = sessions_lines(&[unreadable], Some(&[]), LISTING_NOW, 30 * 60);
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert!(
            v[0].get("aib_aliases").is_none(),
            "a cell that could not be read omits the field, as args and env do: {}",
            v[0]
        );

        let stray = UndesiredSession {
            question: None,
            tmux: "stray".to_owned(),
            pid: 9,
            cwd: Some("/srv/stray".to_owned()),
            running: true,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            flag: "running-not-desired".to_owned(),
            variant: None,
            model: None,
        };
        let snapshots = vec![a_snapshot("nuc", 60, vec![], vec![stray])];
        let (_, undesired) = sessions_lines(&[], Some(&snapshots), LISTING_NOW, 30 * 60);
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&undesired)).unwrap();
        for key in ["aib_aliases", "args", "env"] {
            assert!(v[0].get(key).is_none(), "no row, no {key}: {}", v[0]);
        }
        assert_eq!(v[0]["group"], Value::Null);
    }

    #[test]
    fn aib_name_is_the_session_then_the_group_then_the_aliases_without_repeats() {
        let name = |session: &str, group: Option<&str>, aliases: &[&str]| {
            let aliases: Vec<String> = aliases.iter().map(|a| (*a).to_owned()).collect();
            generated_aib_name(session, group, &aliases)
        };
        let is = |s: &str| Some(s.to_owned());
        assert_eq!(name("bsrgpu", None, &[]), is("bsrgpu"));
        assert_eq!(
            name("bsrgpu", Some("bsr"), &["mgpu", "NUC"]),
            is("bsrgpu,bsr,mgpu,NUC")
        );
        // no group: the aliases follow the session, in the order given
        assert_eq!(name("bsrgpu", None, &["z", "a"]), is("bsrgpu,z,a"));
        // a name given twice stays where it came first; the session is first whatever repeats it
        assert_eq!(
            name("cat", Some("cat"), &["mgpu", "cat", "mgpu", "NUC"]),
            is("cat,mgpu,NUC")
        );
        // a session that is no aib name gets nothing, and the reason names it
        let long = "a".repeat(65);
        for bad in ["two words", "a,b", "a:b", "", &long] {
            assert_eq!(name(bad, Some("bsr"), &["NUC"]), None, "{bad:?}");
            assert!(aib_left_out(bad).is_some(), "{bad:?}");
        }
        assert_eq!(aib_left_out("bsr_gpu"), None);
    }

    #[test]
    fn the_pane_line_exports_the_aib_names_quoted_and_the_rows_own_env_wins() {
        let home = "/home/u";
        let line = |r: &SessionRow| pane_command(Shell::Bash, r, home).unwrap();
        let cd = "cd -- '/home/u/c/agent-portal-tpm' &&";
        let mut r = grouped(Some("bsr"), &["mgpu", "NUC"]);
        assert_eq!(
            line(&r),
            format!("{cd} env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc,bsr,mgpu,NUC' 'claude' '-n' 'Bsr nuc'")
        );
        // `--continue` and its fallback alike
        r.start = Start::Continue;
        let words = "env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=bsrnuc,bsr,mgpu,NUC' 'claude'";
        assert_eq!(
            line(&r),
            format!("{cd} {{ {words} '--continue' '-n' 'Bsr nuc' || {words} '-n' 'Bsr nuc'; }}")
        );
        r.start = Start::New;
        // the row's own AIB_NAME wins and is quoted as any env value; the author is still made
        r.env = BTreeMap::from([("AIB_NAME".to_owned(), "it's,me".to_owned())]);
        assert_eq!(
            line(&r),
            format!("{cd} env 'AIB_AUTHOR=bsrnuc' 'AIB_NAME=it'\\''s,me' 'claude' '-n' 'Bsr nuc'")
        );
        assert_eq!(exported_aib_name(&r, home).as_deref(), Some("it's,me"));
        r.env = BTreeMap::from([("AIB_AUTHOR".to_owned(), "someone".to_owned())]);
        assert_eq!(
            line(&r),
            format!("{cd} env 'AIB_AUTHOR=someone' 'AIB_NAME=bsrnuc,bsr,mgpu,NUC' 'claude' '-n' 'Bsr nuc'")
        );
        // a session that is no aib name: nothing generated, only what the row itself gives
        r.session = "two words".to_owned();
        r.env.clear();
        assert_eq!(line(&r), format!("{cd} 'claude' '-n' 'Bsr nuc'"));
        assert_eq!(exported_aib_name(&r, home), None);
        r.env = BTreeMap::from([("AIB_NAME".to_owned(), "own".to_owned())]);
        assert_eq!(
            line(&r),
            format!("{cd} env 'AIB_NAME=own' 'claude' '-n' 'Bsr nuc'")
        );
    }

    #[test]
    fn restart_to_apply_is_told_only_where_the_running_claudes_environment_says_so() {
        let ok = |session: &str, env: &[(&str, &str)]| Listed {
            state: "ok",
            session: session.into(),
            ..Listed::from_row(&SessionRow {
                env: env
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
                ..grouped(Some("bsr"), &[])
            })
        };
        let rows = vec![
            ok("same", &[]),
            ok("differs", &[]),
            ok("unset", &[]),
            ok("unreadable", &[]),
            ok("reused", &[]),
            ok("stopped", &[]),
            Listed {
                state: "invalid",
                reason: Some("no".into()),
                ..ok("invalid", &[])
            },
            ok("own", &[("AIB_NAME", "chosen")]),
            Listed {
                host: "gpu".into(),
                ..ok("elsewhere", &[])
            },
        ];
        let pid = |row: &Listed| match row.session.as_str() {
            "same" => Some(1),
            "differs" => Some(2),
            "unset" => Some(3),
            "unreadable" => Some(4),
            "reused" => Some(5),
            "stopped" => None,
            "own" => Some(7),
            _ => Some(2),
        };
        let mut snapshots = Vec::new();
        for host in ["nuc", "gpu"] {
            let told = rows
                .iter()
                .filter(|r| r.host == host)
                .map(|r| {
                    let mut d = desired(&r.session, None, Some(pid(r).is_some()), None, None);
                    d.pid = pid(r);
                    // every pid was started at 500, except `reused`'s, whose snapshot recorded
                    // another start than the process now at that pid has
                    d.pid_start = pid(r).map(|_| if r.session == "reused" { 999 } else { 500 });
                    d
                })
                .collect();
            snapshots.push(a_snapshot(host, 60, told, vec![]));
        }
        let (mut lines, _) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        // as `ProcFs::claude_aib_name` answers: a start other than the one the process at the
        // pid has (500 here) is cannot tell, whatever pid and environment say
        note_aib(&mut lines, "/home/u", Some("nuc"), &|pid, start| {
            if start != Some(500) {
                return None;
            }
            match pid {
                1 => Some(Some("same,bsr".to_owned())),
                2 => Some(Some("the-whole-machine".to_owned())),
                3 => Some(None),
                7 => Some(Some("chosen".to_owned())),
                _ => None,
            }
        });
        assert_eq!(
            lines
                .iter()
                .map(|l| (l.session.as_str(), l.restart_to_apply))
                .collect::<Vec<_>>(),
            [
                ("same", Some(false)),
                ("differs", Some(true)),
                ("unset", Some(true)),
                ("unreadable", None),
                ("reused", None),
                ("stopped", None),
                ("invalid", None),
                ("own", Some(false)),
                ("elsewhere", None),
            ]
        );
        assert_eq!(lines[1].aib_name.as_deref(), Some("differs,bsr"));
        assert_eq!(lines[7].aib_name.as_deref(), Some("chosen"));
        // an invalid row would export nothing and is compared against nothing
        assert_eq!(lines[6].aib_name, None);
        assert_eq!(lines[4].aib_name.as_deref(), Some("reused,bsr"));
        // a machine whose name cannot be told compares nothing
        let (mut unknown, _) = sessions_lines(&rows, Some(&snapshots), LISTING_NOW, 30 * 60);
        note_aib(&mut unknown, "/home/u", None, &|_, _| Some(None));
        assert!(unknown.iter().all(|l| l.restart_to_apply.is_none()));

        // FLAG carries the mark; the JSON says true, false or null
        let table = render_sessions_table(&lines, LISTING_NOW);
        let squeezed: Vec<String> = table.lines().map(squeeze).collect();
        assert!(
            squeezed[2].contains(" bsr - differs,bsr 1 ok ")
                && squeezed[2].ends_with(" restart-to-apply - 1m"),
            "{table}"
        );
        assert!(!squeezed[1].contains("restart-to-apply"), "{table}");
        assert!(
            !squeezed[5].contains("restart-to-apply"),
            "a reused pid is cannot tell, so the table's FLAG says nothing of it: {table}"
        );
        let v: Vec<Value> = serde_json::from_str(&render_sessions_json(&lines)).unwrap();
        assert_eq!(v[1]["restart_to_apply"], json!(true));
        assert_eq!(v[0]["restart_to_apply"], json!(false));
        assert_eq!(v[3]["restart_to_apply"], Value::Null);
        assert_eq!(v[1]["aib_name"], "differs,bsr");
        assert_eq!(v[1]["group"], "bsr");
        assert_eq!(
            v[6]["aib_name"],
            Value::Null,
            "the invalid row exports none"
        );
        assert_eq!(v[4]["restart_to_apply"], Value::Null, "a reused pid");
        assert!(
            v[1]["actual"].get("pid_start").is_none(),
            "the recorded start is the listing's own, not written out: {}",
            v[1]["actual"]
        );

        // beside the snapshot's own flag, not over it
        lines[1].actual.as_mut().unwrap().flag = Some("running-not-desired".to_owned());
        let table = render_sessions_table(&lines, LISTING_NOW);
        assert!(
            table.contains("running-not-desired,restart-to-apply"),
            "{table}"
        );
    }
}
