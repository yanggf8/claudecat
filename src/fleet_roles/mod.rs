//! The fleet's roles in Turso (#47): a squad's captain, a host's coordinator and the fleet's
//! steward (`claudecat_fleet_roles`), and what was done to them (`claudecat_fleet_role_events`).
//! The flagship row of `claudecat_fleet_sessions_v2` stays the fact of who sits in a squad's
//! flagship; the role row says how that came to be.

pub mod captain;
pub mod host;
pub mod join;
pub mod objection;
pub mod view;

use crate::fleet_sessions::{Cell, CREATE_SESSIONS_SQL};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use serde_json::{json, Value};

/// `(scope, role)` is `(squad, captain)`, `(host, host-coordinator)` or `(fleet, steward)`.
pub const CREATE_ROLES_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_roles (scope TEXT NOT NULL, role TEXT NOT NULL, host TEXT, session TEXT, state TEXT NOT NULL, basis TEXT NOT NULL, quote TEXT, by TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (scope, role))";
pub const CREATE_ROLE_EVENTS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_role_events (id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, role TEXT NOT NULL, action TEXT NOT NULL, host TEXT, session TEXT, by TEXT NOT NULL, quote TEXT, at INTEGER NOT NULL)";

/// The columns in the order `parse_role_row` reads them.
pub(crate) const SELECT_ROLE_SQL: &str = "SELECT scope, role, host, session, state, basis, quote, by, updated_at FROM claudecat_fleet_roles WHERE scope = ? AND role = ?";
const INSERT_EVENT_SQL: &str = "INSERT INTO claudecat_fleet_role_events (scope, role, action, host, session, by, quote, at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)";

pub const ROLE_CAPTAIN: &str = "captain";
pub const ROLE_HOST_COORDINATOR: &str = "host-coordinator";
pub const ROLE_STEWARD: &str = "steward";
pub const STATE_RESERVE: &str = "reserve";
pub const STATE_CAPTAIN: &str = "captain";
pub const STATE_HELD: &str = "held";
pub const BASIS_REGISTERED: &str = "registered";
pub const BASIS_SUPERVISOR: &str = "supervisor";
pub const BASIS_ELECTED: &str = "elected";
pub const BASIS_CLAIMED: &str = "claimed";
/// The `scope` of the one role that is the whole fleet's.
pub const SCOPE_FLEET: &str = "fleet";

/// Who does a thing to a role. Nothing proves it: it is what the command's flags said, and it is
/// kept in the events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    Agent {
        host: String,
        session: String,
    },
    /// The supervisor, with their words.
    Supervisor {
        quote: String,
    },
}

impl Actor {
    /// What the `by` column holds.
    pub fn by(&self) -> String {
        match self {
            Actor::Agent { host, session } => format!("{host}/{session}"),
            Actor::Supervisor { .. } => "supervisor".to_owned(),
        }
    }
}

/// One role as it stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleRow {
    pub scope: String,
    pub role: String,
    pub host: Option<String>,
    pub session: Option<String>,
    pub state: String,
    pub basis: String,
    pub quote: Option<String>,
    pub by: String,
    pub updated_at: i64,
}

/// Where a notice about a role is posted, and to whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub board: String,
    pub to: String,
}

/// One `SELECT_ROLE_SQL` row. `None` when a cell is not what its column holds: only SQL NULL is
/// no host, session or quote.
pub(crate) fn parse_role_row(cells: &[Cell]) -> Option<RoleRow> {
    let text = |i: usize| cells.get(i)?.text().map(str::to_owned);
    let nullable = |i: usize| match cells.get(i)? {
        Cell::Null => Some(None),
        Cell::Text(t) => Some(Some(t.clone())),
        _ => None,
    };
    let Some(Cell::Integer(updated_at)) = cells.get(8) else {
        return None;
    };
    Some(RoleRow {
        scope: text(0)?,
        role: text(1)?,
        host: nullable(2)?,
        session: nullable(3)?,
        state: text(4)?,
        basis: text(5)?,
        quote: nullable(6)?,
        by: text(7)?,
        updated_at: *updated_at,
    })
}

/// The pipeline statement that writes one event.
#[allow(clippy::too_many_arguments)] // one argument per column
pub(crate) fn event_stmt(
    scope: &str,
    role: &str,
    action: &str,
    host: Option<&str>,
    session: Option<&str>,
    by: &str,
    quote: Option<&str>,
    at: i64,
) -> Value {
    let optional = |v: Option<&str>| v.map_or_else(|| json!({"type": "null"}), text_arg);
    json!({"type": "execute", "stmt": {
        "sql": INSERT_EVENT_SQL,
        "args": [text_arg(scope), text_arg(role), text_arg(action), optional(host), optional(session), text_arg(by), optional(quote), int_arg(at)],
    }})
}

/// Make every table the role commands touch where it is not there: the roles and their events,
/// the projects, the sessions and the three coordinator tables.
pub fn ensure_tables<H: Http>(store: &Store<'_, H>) -> Result<(), String> {
    store
        .pipeline(vec![
            execute(CREATE_ROLES_SQL),
            execute(CREATE_ROLE_EVENTS_SQL),
            execute(crate::fleet_project::CREATE_PROJECTS_SQL),
            execute(CREATE_SESSIONS_SQL),
            execute(crate::fleet_coordinator::CREATE_COORDINATORS_SQL),
            execute(crate::fleet_coordinator::CREATE_SOURCES_SQL),
            execute(crate::fleet_coordinator::CREATE_ITEMS_SQL),
        ])
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_sessions::{cell, rows_of};
    use crate::fleet_test_turso::Sqlite;

    fn some(v: &str) -> Option<String> {
        Some(v.to_owned())
    }

    #[test]
    fn ensure_tables_twice_is_fine() {
        let db = Sqlite::new();
        let store = db.store();
        assert_eq!(ensure_tables(&store), Ok(()));
        assert_eq!(ensure_tables(&store), Ok(()));
        let names = db.query_strings("SELECT name FROM sqlite_master WHERE type = 'table'");
        for table in [
            "claudecat_fleet_roles",
            "claudecat_fleet_role_events",
            "claudecat_fleet_projects",
            "claudecat_fleet_sessions_v2",
            "claudecat_fleet_coordinators",
            "claudecat_fleet_coordinator_sources",
            "claudecat_fleet_coordinator_items",
        ] {
            assert!(names.contains(&vec![some(table)]), "{table} is missing");
        }
    }

    #[test]
    fn role_row_round_trip() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('tools', 'captain', 'nuc', 'persona', 'captain', 'supervisor', 'you lead', 'supervisor', 10, 20)");
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('fleet', 'steward', NULL, NULL, 'held', 'claimed', NULL, 'h/s', 30, 40)");
        let read = |scope: &str, role: &str| {
            let results = store
                .pipeline(vec![json!({"type": "execute", "stmt": {
                    "sql": SELECT_ROLE_SQL,
                    "args": [text_arg(scope), text_arg(role)],
                }})])
                .unwrap();
            let row = &rows_of(&results[0])[0];
            parse_role_row(&(0..9).map(|i| cell(row, i)).collect::<Vec<_>>())
        };
        assert_eq!(
            read("tools", ROLE_CAPTAIN),
            Some(RoleRow {
                scope: "tools".into(),
                role: ROLE_CAPTAIN.into(),
                host: some("nuc"),
                session: some("persona"),
                state: STATE_CAPTAIN.into(),
                basis: BASIS_SUPERVISOR.into(),
                quote: some("you lead"),
                by: "supervisor".into(),
                updated_at: 20,
            })
        );
        assert_eq!(
            read(SCOPE_FLEET, ROLE_STEWARD),
            Some(RoleRow {
                scope: SCOPE_FLEET.into(),
                role: ROLE_STEWARD.into(),
                host: None,
                session: None,
                state: STATE_HELD.into(),
                basis: BASIS_CLAIMED.into(),
                quote: None,
                by: "h/s".into(),
                updated_at: 40,
            })
        );
    }

    #[test]
    fn event_stmt_inserts() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        store
            .pipeline(vec![event_stmt(
                "tools",
                ROLE_CAPTAIN,
                "object",
                Some("nuc"),
                None,
                "supervisor",
                Some("not this one"),
                50,
            )])
            .unwrap();
        assert_eq!(
            db.query_strings("SELECT scope, role, action, host, session, by, quote, at FROM claudecat_fleet_role_events"),
            vec![vec![
                some("tools"),
                some(ROLE_CAPTAIN),
                some("object"),
                some("nuc"),
                None,
                some("supervisor"),
                some("not this one"),
                some("50"),
            ]]
        );
    }

    #[test]
    fn actor_by() {
        let agent = Actor::Agent {
            host: "i514400RTX4060Ti".into(),
            session: "ccgpu".into(),
        };
        assert_eq!(agent.by(), "i514400RTX4060Ti/ccgpu");
        let supervisor = Actor::Supervisor { quote: "ok".into() };
        assert_eq!(supervisor.by(), "supervisor");
    }
}
