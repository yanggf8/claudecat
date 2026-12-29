//! A squad's captain in Turso (`claudecat_fleet_roles`), and what was done to it
//! (`claudecat_fleet_role_events`). A squad has one row: whoever writes it leads, and nothing
//! else says so. The flagship of `claudecat_fleet_sessions_v2` follows the captain.

pub mod announce;
pub mod captain;
pub mod join;
pub mod view;
pub mod watch;

use crate::fleet_sessions::{cell, rows_of, Cell, CREATE_SESSIONS_SQL};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use serde_json::{json, Value};

/// `(scope, role)` is `(squad, captain)`. The table is shared with builds that know only the
/// columns up to `updated_at`, and that write those alone over a row that is there: each later
/// column is therefore read only where it fits the row it is on (`RoleRow`).
pub const CREATE_ROLES_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_roles (scope TEXT NOT NULL, role TEXT NOT NULL, host TEXT, session TEXT, state TEXT NOT NULL, basis TEXT NOT NULL, quote TEXT, by TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, acting_for TEXT, away_since INTEGER, judged_at INTEGER, owed TEXT, PRIMARY KEY (scope, role))";
pub const CREATE_ROLE_EVENTS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_role_events (id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, role TEXT NOT NULL, action TEXT NOT NULL, host TEXT, session TEXT, by TEXT NOT NULL, quote TEXT, at INTEGER NOT NULL)";

/// The columns added after the table was first made, each with what `ADD COLUMN` adds.
const ADDED_COLUMNS: [(&str, &str); 4] = [
    ("acting_for", "acting_for TEXT"),
    ("away_since", "away_since INTEGER"),
    ("judged_at", "judged_at INTEGER"),
    ("owed", "owed TEXT"),
];

/// The columns in the order `parse_role_row` reads them.
const SELECT_ROLE_SQL: &str = "SELECT scope, role, host, session, state, basis, quote, by, updated_at, acting_for, away_since, judged_at, owed FROM claudecat_fleet_roles WHERE scope = ? AND role = ?";
/// Every squad's captain, the columns in the same order.
pub(crate) const SELECT_CAPTAINS_SQL: &str = "SELECT scope, role, host, session, state, basis, quote, by, updated_at, acting_for, away_since, judged_at, owed FROM claudecat_fleet_roles WHERE role = 'captain' ORDER BY scope";
const INSERT_EVENT_SQL: &str = "INSERT INTO claudecat_fleet_role_events (scope, role, action, host, session, by, quote, at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)";

pub const ROLE_CAPTAIN: &str = "captain";
pub const STATE_CAPTAIN: &str = "captain";
/// Named by the supervisor, whose words are the row's `quote`.
pub const BASIS_SUPERVISOR: &str = "supervisor";
/// Came forward by itself.
pub const BASIS_SELF: &str = "self";
/// Stands in for the captain the supervisor named (`acting_for`); `quote` stays the words that
/// captain was named with, so the naming is not lost.
pub const BASIS_ACTING: &str = "acting";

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
    /// As stored; `original` says whether it counts.
    pub acting_for: Option<String>,
    /// As stored; `away` says whether it counts.
    pub away_since: Option<i64>,
    /// As stored; `judged` says whether it counts.
    pub judged_at: Option<i64>,
    /// As stored: an `announce::Owed`.
    pub owed: Option<String>,
}

impl RoleRow {
    /// `HOST/SESSION`, a part the row does not hold as `-`.
    pub fn holder(&self) -> String {
        format!(
            "{}/{}",
            self.host.as_deref().unwrap_or("-"),
            self.session.as_deref().unwrap_or("-")
        )
    }

    pub fn is(&self, host: &str, session: &str) -> bool {
        self.host.as_deref() == Some(host) && self.session.as_deref() == Some(session)
    }

    /// The captain the supervisor named, where this one only stands in for it.
    pub fn original(&self) -> Option<&str> {
        self.acting_for
            .as_deref()
            .filter(|_| self.basis == BASIS_ACTING)
    }

    /// Since when the patrol has not found this captain. One from before the row's last change
    /// is another captain's, left by a build that does not know the column.
    pub fn away(&self) -> Option<i64> {
        self.away_since.filter(|t| *t >= self.updated_at)
    }

    /// When the patrol last could tell, of this captain (as `away`).
    pub fn judged(&self) -> Option<i64> {
        self.judged_at.filter(|t| *t >= self.updated_at)
    }
}

/// One `SELECT_ROLE_SQL` row. `None` when a cell is not what its column holds: only SQL NULL is
/// nothing.
pub(crate) fn parse_role_row(cells: &[Cell]) -> Option<RoleRow> {
    let text = |i: usize| cells.get(i)?.text().map(str::to_owned);
    let nullable = |i: usize| match cells.get(i)? {
        Cell::Null => Some(None),
        Cell::Text(t) => Some(Some(t.clone())),
        _ => None,
    };
    let time = |i: usize| match cells.get(i)? {
        Cell::Null => Some(None),
        Cell::Integer(n) => Some(Some(*n)),
        _ => None,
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
        updated_at: time(8)??,
        acting_for: nullable(9)?,
        away_since: time(10)?,
        judged_at: time(11)?,
        owed: nullable(12)?,
    })
}

pub(crate) fn statement(sql: &str, args: Vec<Value>) -> Value {
    json!({"type": "execute", "stmt": {"sql": sql, "args": args}})
}

pub(crate) fn opt_text(v: Option<&str>) -> Value {
    v.map_or_else(|| json!({"type": "null"}), text_arg)
}

pub(crate) fn opt_int(v: Option<i64>) -> Value {
    v.map_or_else(|| json!({"type": "null"}), int_arg)
}

/// One row of a select in the order of `SELECT_ROLE_SQL`.
pub(crate) fn read_role_row(row: &Value) -> Option<RoleRow> {
    parse_role_row(&(0..13).map(|i| cell(row, i)).collect::<Vec<_>>())
}

/// The captain row of `squad`; a row that cannot be read is an error, not no row.
pub(crate) fn captain_row<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
) -> Result<Option<RoleRow>, String> {
    let results = store.pipeline(vec![statement(
        SELECT_ROLE_SQL,
        vec![text_arg(squad), text_arg(ROLE_CAPTAIN)],
    )])?;
    rows_of(&results[0])
        .first()
        .map(|row| {
            read_role_row(row)
                .ok_or_else(|| format!("the captain row of squad {squad} cannot be read"))
        })
        .transpose()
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
    statement(
        INSERT_EVENT_SQL,
        vec![
            text_arg(scope),
            text_arg(role),
            text_arg(action),
            opt_text(host),
            opt_text(session),
            text_arg(by),
            opt_text(quote),
            int_arg(at),
        ],
    )
}

/// The roles table made where it is not there, and given each column it lacks. An ALTER refused
/// as a duplicate column is another machine having added it a moment before.
pub(crate) fn ensure_role_columns<H: Http>(store: &Store<'_, H>) -> Result<(), String> {
    let results = store.pipeline(vec![
        execute(CREATE_ROLES_SQL),
        execute("SELECT name FROM pragma_table_info('claudecat_fleet_roles')"),
    ])?;
    let present = rows_of(&results[1]);
    for (column, definition) in ADDED_COLUMNS {
        if present.iter().any(|r| cell(r, 0).text() == Some(column)) {
            continue;
        }
        match store.pipeline(vec![execute(&format!(
            "ALTER TABLE claudecat_fleet_roles ADD COLUMN {definition}"
        ))]) {
            Ok(_) => {}
            Err(e) if e.contains("duplicate column") => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Make every table the role commands touch where it is not there: the roles and their events,
/// the projects, the sessions and the three coordinator tables.
pub fn ensure_tables<H: Http>(store: &Store<'_, H>) -> Result<(), String> {
    ensure_role_columns(store)?;
    store
        .pipeline(vec![
            execute(CREATE_ROLE_EVENTS_SQL),
            execute(crate::fleet_project::CREATE_PROJECTS_SQL),
            execute(CREATE_SESSIONS_SQL),
            execute(crate::fleet_coordinator::CREATE_COORDINATORS_SQL),
            execute(crate::fleet_coordinator::CREATE_SOURCES_SQL),
            execute(crate::fleet_coordinator::CREATE_ITEMS_SQL),
        ])
        .map(|_| ())
}

/// What the tests of the role commands stand on.
#[cfg(test)]
pub(crate) mod testing {
    use crate::fleet_store::{Http, Store};
    use crate::fleet_test_turso::Sqlite;
    use crate::fleet_wake::{Board, BoardMessage};
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    #[derive(Default)]
    pub(crate) struct FakeBoard {
        pub(crate) down: Cell<bool>,
        /// (board, to, author, body) of every post that went out.
        pub(crate) posts: RefCell<Vec<[String; 4]>>,
    }

    impl Board for FakeBoard {
        fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String> {
            if self.down.get() {
                return Err("board unreachable".to_owned());
            }
            self.posts
                .borrow_mut()
                .push([board, to, author, body].map(str::to_owned));
            Ok(())
        }

        fn read(&self, _: &str, _: Option<u64>) -> Result<Vec<BoardMessage>, String> {
            unreachable!("a role command reads no board")
        }

        fn pending(&self, _: &str, _: &str) -> Result<Option<u64>, String> {
            unreachable!("a role command reads no board")
        }
    }

    /// The database, where `first` happens once, just before the first call that holds `when`.
    pub(crate) struct Between<'a> {
        db: &'a Sqlite,
        when: &'a str,
        first: RefCell<Option<Box<dyn FnOnce() + 'a>>>,
        /// The answer to that call is lost: it was carried out and nobody was told.
        lost: bool,
    }

    impl<'a> Between<'a> {
        pub(crate) fn new(db: &'a Sqlite, when: &'a str, first: impl FnOnce() + 'a) -> Self {
            Between {
                db,
                when,
                first: RefCell::new(Some(Box::new(first))),
                lost: false,
            }
        }

        pub(crate) fn losing(db: &'a Sqlite, when: &'a str) -> Self {
            Between {
                lost: true,
                ..Between::new(db, when, || {})
            }
        }

        pub(crate) fn store(&self) -> Store<'_, Between<'a>> {
            Store {
                config: self.db.store().config,
                http: self,
                timeout: Duration::from_secs(2),
            }
        }
    }

    impl Http for Between<'_> {
        fn post(
            &self,
            url: &str,
            token: &str,
            body: &str,
            timeout: Duration,
        ) -> Result<String, String> {
            let first = body
                .contains(self.when)
                .then(|| self.first.borrow_mut().take())
                .flatten();
            let met = first.is_some();
            if let Some(first) = first {
                first();
            }
            let said = self.db.post(url, token, body, timeout);
            if met && self.lost {
                return Err("timed out".to_owned());
            }
            said
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// The table as builds before `ADDED_COLUMNS` make it, with a row they wrote.
    const OLD_TABLE: &str = "CREATE TABLE claudecat_fleet_roles (scope TEXT NOT NULL, role TEXT NOT NULL, host TEXT, session TEXT, state TEXT NOT NULL, basis TEXT NOT NULL, quote TEXT, by TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (scope, role));
        INSERT INTO claudecat_fleet_roles VALUES ('tools', 'captain', 'nuc', 'persona', 'captain', 'supervisor', 'you lead', 'supervisor', 10, 20)";
    /// What those builds appoint with.
    const OLD_APPOINT: &str = "INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at) VALUES ('tools', 'captain', 'mac', 'ccmac', 'captain', 'supervisor', 'now you', 'supervisor', 50, 50) ON CONFLICT(scope, role) DO UPDATE SET host = excluded.host, session = excluded.session, state = excluded.state, basis = excluded.basis, quote = excluded.quote, by = excluded.by, updated_at = excluded.updated_at";

    #[test]
    fn an_old_table_gets_its_columns_and_its_row_is_read() {
        let db = Sqlite::new();
        db.exec(OLD_TABLE);
        ensure_tables(&db.store()).unwrap();
        ensure_tables(&db.store()).unwrap();
        assert_eq!(
            captain_row(&db.store(), "tools"),
            Ok(Some(RoleRow {
                scope: "tools".into(),
                role: ROLE_CAPTAIN.into(),
                host: some("nuc"),
                session: some("persona"),
                state: STATE_CAPTAIN.into(),
                basis: BASIS_SUPERVISOR.into(),
                quote: some("you lead"),
                by: "supervisor".into(),
                updated_at: 20,
                acting_for: None,
                away_since: None,
                judged_at: None,
                owed: None,
            }))
        );
        let made = Sqlite::new();
        ensure_tables(&made.store()).unwrap();
        let columns = "SELECT name, type FROM pragma_table_info('claudecat_fleet_roles')";
        assert_eq!(db.query_strings(columns), made.query_strings(columns));
    }

    #[test]
    fn what_an_old_build_leaves_in_the_new_columns_is_not_the_new_captain_s() {
        let db = Sqlite::new();
        ensure_tables(&db.store()).unwrap();
        db.exec("INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at, acting_for, away_since, judged_at) VALUES ('tools', 'captain', 'gpu', 'a', 'captain', 'acting', 'q', 'gpu/a', 1, 20, 'nuc/persona', 30, 40)");
        let row = captain_row(&db.store(), "tools").unwrap().unwrap();
        assert_eq!(
            (row.original(), row.away(), row.judged()),
            (Some("nuc/persona"), Some(30), Some(40))
        );
        db.exec(OLD_APPOINT);
        let row = captain_row(&db.store(), "tools").unwrap().unwrap();
        assert_eq!(row.holder(), "mac/ccmac");
        assert_eq!(
            (row.original(), row.away(), row.judged()),
            (None, None, None)
        );
    }

    #[test]
    fn a_row_that_cannot_be_read_is_an_error() {
        for bad in [
            "updated_at = 'soon'",
            "away_since = 'soon'",
            "acting_for = x'00'",
        ] {
            let db = Sqlite::new();
            db.exec(OLD_TABLE);
            ensure_tables(&db.store()).unwrap();
            db.exec(&format!("UPDATE claudecat_fleet_roles SET {bad}"));
            assert_eq!(
                captain_row(&db.store(), "tools"),
                Err("the captain row of squad tools cannot be read".to_owned())
            );
        }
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
                "end",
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
                some("end"),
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
