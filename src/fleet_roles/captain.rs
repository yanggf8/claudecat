//! Captain candidates, election and appointment (#47).

use super::{
    ensure_tables, event_stmt, parse_role_row, Actor, RoleRow, BASIS_ELECTED, BASIS_REGISTERED,
    BASIS_SUPERVISOR, ROLE_CAPTAIN, SELECT_ROLE_SQL, STATE_CAPTAIN, STATE_RESERVE,
};
use crate::fleet_coordinator::transfer;
use crate::fleet_project::{lookup, ProjectRow};
use crate::fleet_sessions::{affected_rows, cell, rows_of, Cell};
use crate::fleet_store::{int_arg, text_arg, Http, Store};
use serde_json::{json, Value};

const INSERT_PROJECT_SQL: &str = "INSERT INTO claudecat_fleet_projects (project, squad, source, registered_by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)";
const INSERT_RESERVE_SQL: &str = "INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?, ?)";
const SELECT_SESSION_SQUAD_SQL: &str =
    "SELECT squad FROM claudecat_fleet_sessions_v2 WHERE host = ? AND session = ?";
const JOIN_SQUAD_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET squad = ? WHERE host = ? AND session = ? AND squad IS NULL";
const COUNT_HOSTS_SQL: &str =
    "SELECT COUNT(DISTINCT host) FROM claudecat_fleet_sessions_v2 WHERE squad = ? AND enabled = 1";
const ELECT_SQL: &str = "UPDATE claudecat_fleet_roles SET state = ?, basis = ?, by = ?, updated_at = ? WHERE scope = ? AND role = ? AND state = ? AND host = ? AND session = ? AND (SELECT COUNT(DISTINCT host) FROM claudecat_fleet_sessions_v2 WHERE squad = ? AND enabled = 1) >= 2";
const UNELECT_SQL: &str = "UPDATE claudecat_fleet_roles SET state = ?, basis = ? WHERE scope = ? AND role = ? AND state = ? AND basis = ? AND host = ? AND session = ?";
const APPOINT_SQL: &str = "INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(scope, role) DO UPDATE SET host = excluded.host, session = excluded.session, state = excluded.state, basis = excluded.basis, quote = excluded.quote, by = excluded.by, updated_at = excluded.updated_at";

/// What registering as a squad's reserve captain came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CandidateOutcome {
    Registered,
    /// This session is the squad's reserve already: its session row is in the squad now.
    AlreadyReserve,
    /// The fleet has no session row for this `host`/`session`.
    NoRow,
    /// The session row is in another squad, `mine`.
    OtherSquad {
        mine: String,
    },
    /// Another squad holds the project: its row, which stands.
    ProjectTaken(ProjectRow),
    /// The squad has a captain or a reserve already: that row, which stands.
    SquadHasCaptain(RoleRow),
}

/// Register `host`/`session` as the reserve captain of `squad` for `project`: first come, first
/// served, as the primary keys of the two tables decide it.
///
/// Only a session with a row in no squad, or in this one, may register: nothing is written
/// otherwise. The project is decided before the role: one that another squad holds is
/// `ProjectTaken` whatever this squad's role row says, and a squad that has a captain or a
/// reserve already still gets a new project written to it, so `fleet join` finds the squad.
///
/// A pipeline runs every statement whatever became of the one before, so each insert that decides
/// who came first goes alone, and nothing more is sent once one is refused. A call that fails
/// part way leaves what was written: with only the project written the same call again goes on
/// from there; with the role written too it puts the session row in the squad and answers
/// `AlreadyReserve`, and the event stays unwritten.
pub fn candidate<H: Http>(
    store: &Store<'_, H>,
    project: &str,
    squad: &str,
    host: &str,
    session: &str,
    now: i64,
) -> Result<CandidateOutcome, String> {
    ensure_tables(store)?;
    match session_squad(store, host, session)? {
        None => return Ok(CandidateOutcome::NoRow),
        Some(Some(mine)) if mine != squad => return Ok(CandidateOutcome::OtherSquad { mine }),
        Some(_) => {}
    }
    let by = Actor::Agent {
        host: host.to_owned(),
        session: session.to_owned(),
    }
    .by();
    let source = if project.starts_with("dir:") {
        "manual"
    } else {
        "git-remote"
    };
    if let Err(refused) = store.pipeline(vec![statement(
        INSERT_PROJECT_SQL,
        vec![
            text_arg(project),
            text_arg(squad),
            text_arg(source),
            text_arg(&by),
            int_arg(now),
            int_arg(now),
        ],
    )]) {
        // Only a row that is there says the insert lost to it; the message is not read.
        match lookup(store, project)? {
            Some(row) if row.squad != squad => return Ok(CandidateOutcome::ProjectTaken(row)),
            Some(_) => {}
            None => return Err(refused),
        }
    }
    if let Some(row) = captain_row(store, squad)? {
        if row.state == STATE_RESERVE
            && row.host.as_deref() == Some(host)
            && row.session.as_deref() == Some(session)
        {
            join_squad(store, squad, host, session)?;
            return Ok(CandidateOutcome::AlreadyReserve);
        }
        return Ok(CandidateOutcome::SquadHasCaptain(row));
    }
    if let Err(refused) = store.pipeline(vec![statement(
        INSERT_RESERVE_SQL,
        vec![
            text_arg(squad),
            text_arg(ROLE_CAPTAIN),
            text_arg(host),
            text_arg(session),
            text_arg(STATE_RESERVE),
            text_arg(BASIS_REGISTERED),
            text_arg(&by),
            int_arg(now),
            int_arg(now),
        ],
    )]) {
        return match captain_row(store, squad)? {
            Some(row) => Ok(CandidateOutcome::SquadHasCaptain(row)),
            None => Err(refused),
        };
    }
    join_squad(store, squad, host, session)?;
    store.pipeline(vec![event_stmt(
        squad,
        ROLE_CAPTAIN,
        "register",
        Some(host),
        Some(session),
        &by,
        None,
        now,
    )])?;
    Ok(CandidateOutcome::Registered)
}

/// What a reserve captain's asking to be elected came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElectOutcome {
    Elected,
    /// The squad's row is not this session's reserve: another's, or a captain already.
    NotReserve,
    /// The squad's enabled rows are on fewer than two hosts, `hosts` of them.
    SingleHost {
        hosts: usize,
    },
    /// The squad has neither a captain nor a reserve.
    NoRow,
}

/// Make the reserve captain `host`/`session` the elected captain of `squad`, and the squad's
/// flagship, once the squad has enabled rows on two hosts or more. An objection deletes the
/// reserve row, so a row that is still there has none standing.
///
/// The role is decided first, by one conditional update, and the flagship moves only once it is
/// won. A flagship that cannot move puts the row back to reserve; what the transfer had written
/// by then stays.
pub fn elect<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    host: &str,
    session: &str,
    now: i64,
) -> Result<ElectOutcome, String> {
    ensure_tables(store)?;
    let Some(row) = captain_row(store, squad)? else {
        return Ok(ElectOutcome::NoRow);
    };
    if row.state != STATE_RESERVE
        || row.host.as_deref() != Some(host)
        || row.session.as_deref() != Some(session)
    {
        return Ok(ElectOutcome::NotReserve);
    }
    let hosts = enabled_hosts(store, squad)?;
    if hosts < 2 {
        return Ok(ElectOutcome::SingleHost { hosts });
    }
    let by = Actor::Agent {
        host: host.to_owned(),
        session: session.to_owned(),
    }
    .by();
    let results = store.pipeline(vec![statement(
        ELECT_SQL,
        vec![
            text_arg(STATE_CAPTAIN),
            text_arg(BASIS_ELECTED),
            text_arg(&by),
            int_arg(now),
            text_arg(squad),
            text_arg(ROLE_CAPTAIN),
            text_arg(STATE_RESERVE),
            text_arg(host),
            text_arg(session),
            text_arg(squad),
        ],
    )])?;
    if affected_rows(&results[0])? == 0 {
        // What refused it is read back: the row, then the hosts.
        return Ok(match captain_row(store, squad)? {
            None => ElectOutcome::NoRow,
            Some(row)
                if row.state != STATE_RESERVE
                    || row.host.as_deref() != Some(host)
                    || row.session.as_deref() != Some(session) =>
            {
                ElectOutcome::NotReserve
            }
            Some(_) => ElectOutcome::SingleHost {
                hosts: enabled_hosts(store, squad)?,
            },
        });
    }
    if let Err(failed) = transfer(store, squad, host, session, now) {
        let back = store.pipeline(vec![statement(
            UNELECT_SQL,
            vec![
                text_arg(STATE_RESERVE),
                text_arg(BASIS_REGISTERED),
                text_arg(squad),
                text_arg(ROLE_CAPTAIN),
                text_arg(STATE_CAPTAIN),
                text_arg(BASIS_ELECTED),
                text_arg(host),
                text_arg(session),
            ],
        )]);
        return Err(match back {
            Ok(_) => failed,
            Err(e) => format!("{failed}; the role could not be put back to reserve: {e}"),
        });
    }
    store.pipeline(vec![event_stmt(
        squad,
        ROLE_CAPTAIN,
        "elect",
        Some(host),
        Some(session),
        &by,
        None,
        now,
    )])?;
    Ok(ElectOutcome::Elected)
}

/// The supervisor names `host`/`session` captain of `squad`, with their words: it takes the place
/// of whoever held the role, and the squad's flagship. One host is enough.
///
/// The flagship moves first, so a row that is not an enabled one of the squad writes no role.
pub fn appoint<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    host: &str,
    session: &str,
    quote: &str,
    now: i64,
) -> Result<(), String> {
    if quote.trim().is_empty() {
        return Err("an appointment needs the supervisor's words: the quote is empty".to_owned());
    }
    ensure_tables(store)?;
    transfer(store, squad, host, session, now)?;
    let by = Actor::Supervisor {
        quote: quote.to_owned(),
    }
    .by();
    // Alone: a pipeline would write the event of a refused upsert too.
    store.pipeline(vec![statement(
        APPOINT_SQL,
        vec![
            text_arg(squad),
            text_arg(ROLE_CAPTAIN),
            text_arg(host),
            text_arg(session),
            text_arg(STATE_CAPTAIN),
            text_arg(BASIS_SUPERVISOR),
            text_arg(quote),
            text_arg(&by),
            int_arg(now),
            int_arg(now),
        ],
    )])?;
    store.pipeline(vec![event_stmt(
        squad,
        ROLE_CAPTAIN,
        "appoint",
        Some(host),
        Some(session),
        &by,
        Some(quote),
        now,
    )])?;
    Ok(())
}

/// The squad of the session row of `host`/`session`: `None` where there is no row, `Some(None)`
/// where the row is in no squad. A squad that cannot be read is an error, not no squad.
fn session_squad<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
) -> Result<Option<Option<String>>, String> {
    let results = store.pipeline(vec![statement(
        SELECT_SESSION_SQUAD_SQL,
        vec![text_arg(host), text_arg(session)],
    )])?;
    let Some(row) = rows_of(&results[0]).first() else {
        return Ok(None);
    };
    match cell(row, 0) {
        Cell::Null => Ok(Some(None)),
        Cell::Text(squad) => Ok(Some(Some(squad))),
        _ => Err(format!("the squad of {host}/{session} cannot be read")),
    }
}

/// Put the session row in `squad` where it is in none; an error unless it is in `squad` after.
fn join_squad<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    host: &str,
    session: &str,
) -> Result<(), String> {
    let results = store.pipeline(vec![statement(
        JOIN_SQUAD_SQL,
        vec![text_arg(squad), text_arg(host), text_arg(session)],
    )])?;
    if affected_rows(&results[0])? == 0
        && session_squad(store, host, session)?.flatten().as_deref() != Some(squad)
    {
        return Err(format!(
            "the session row of {host}/{session} changed while registering: it is not in squad {squad}"
        ));
    }
    Ok(())
}

/// How many hosts hold an enabled row of `squad`; a reply that cannot say is an error.
fn enabled_hosts<H: Http>(store: &Store<'_, H>, squad: &str) -> Result<usize, String> {
    let results = store.pipeline(vec![statement(COUNT_HOSTS_SQL, vec![text_arg(squad)])])?;
    match rows_of(&results[0]).first().map(|row| cell(row, 0)) {
        Some(Cell::Integer(n)) => usize::try_from(n).ok(),
        _ => None,
    }
    .ok_or_else(|| format!("the hosts of squad {squad} cannot be counted"))
}

fn statement(sql: &str, args: Vec<Value>) -> Value {
    json!({"type": "execute", "stmt": {"sql": sql, "args": args}})
}

/// The captain or reserve row of `squad`; a row that cannot be read is an error, not no row.
fn captain_row<H: Http>(store: &Store<'_, H>, squad: &str) -> Result<Option<RoleRow>, String> {
    let results = store.pipeline(vec![statement(
        SELECT_ROLE_SQL,
        vec![text_arg(squad), text_arg(ROLE_CAPTAIN)],
    )])?;
    let Some(row) = rows_of(&results[0]).first() else {
        return Ok(None);
    };
    let cells: Vec<Cell> = (0..9).map(|i| cell(row, i)).collect();
    parse_role_row(&cells)
        .map(Some)
        .ok_or_else(|| format!("the captain row of squad {squad} cannot be read"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_test_turso::Sqlite;
    use std::time::Duration;

    const KEY: &str = "github.com/a/k";

    fn some(v: &str) -> Option<String> {
        Some(v.to_owned())
    }

    fn db() -> Sqlite {
        let db = Sqlite::new();
        ensure_tables(&db.store()).unwrap();
        db
    }

    fn session(db: &Sqlite, host: &str, name: &str, squad: &str) {
        db.exec(&format!("INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad) VALUES ('{host}', '{name}', '/d', '{name}', 't', {squad})"));
    }

    fn squad_of(db: &Sqlite, name: &str) -> Vec<Vec<Option<String>>> {
        db.query_strings(&format!(
            "SELECT squad FROM claudecat_fleet_sessions_v2 WHERE session = '{name}'"
        ))
    }

    fn roles(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings("SELECT scope, role, host, session, state, basis, quote, by, created_at, updated_at FROM claudecat_fleet_roles ORDER BY scope")
    }

    fn projects(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings("SELECT project, squad, source, registered_by, quote, created_at, updated_at FROM claudecat_fleet_projects ORDER BY project")
    }

    fn events(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings("SELECT scope, role, action, host, session, by, quote, at FROM claudecat_fleet_role_events ORDER BY id")
    }

    fn reserve(squad: &str, host: &str, name: &str, at: &str) -> Vec<Option<String>> {
        vec![
            some(squad),
            some(ROLE_CAPTAIN),
            some(host),
            some(name),
            some(STATE_RESERVE),
            some("registered"),
            None,
            some(&format!("{host}/{name}")),
            some(at),
            some(at),
        ]
    }

    #[test]
    fn candidate_registers_reserve() {
        let db = db();
        session(&db, "h", "a", "NULL");
        let got = candidate(&db.store(), KEY, "s1", "h", "a", 7);
        assert_eq!(got, Ok(CandidateOutcome::Registered));
        assert_eq!(roles(&db), vec![reserve("s1", "h", "a", "7")]);
        assert_eq!(squad_of(&db, "a"), vec![vec![some("s1")]]);
        assert_eq!(
            events(&db),
            vec![vec![
                some("s1"),
                some(ROLE_CAPTAIN),
                some("register"),
                some("h"),
                some("a"),
                some("h/a"),
                None,
                some("7"),
            ]]
        );
        assert_eq!(
            projects(&db),
            vec![vec![
                some(KEY),
                some("s1"),
                some("git-remote"),
                some("h/a"),
                None,
                some("7"),
                some("7"),
            ]]
        );
    }

    #[test]
    fn candidate_race_second_loses() {
        let db = db();
        session(&db, "h", "a", "NULL");
        session(&db, "h", "b", "NULL");
        candidate(&db.store(), KEY, "s1", "h", "a", 7).unwrap();
        let got = candidate(&db.store(), KEY, "s2", "h", "b", 8);
        assert_eq!(
            got,
            Ok(CandidateOutcome::ProjectTaken(ProjectRow {
                project: KEY.into(),
                squad: "s1".into(),
                source: "git-remote".into(),
                registered_by: "h/a".into(),
                quote: None,
                created_at: 7,
            }))
        );
        assert_eq!(squad_of(&db, "b"), vec![vec![None]]);
        assert_eq!(roles(&db), vec![reserve("s1", "h", "a", "7")]);
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn candidate_squad_has_captain_registers_the_project() {
        let db = db();
        session(&db, "h", "b", "NULL");
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('s', 'captain', 'n', 'p', 'captain', 'supervisor', 'you', 'supervisor', 1, 2)");
        let got = candidate(&db.store(), KEY, "s", "h", "b", 8);
        assert_eq!(
            got,
            Ok(CandidateOutcome::SquadHasCaptain(RoleRow {
                scope: "s".into(),
                role: ROLE_CAPTAIN.into(),
                host: some("n"),
                session: some("p"),
                state: "captain".into(),
                basis: "supervisor".into(),
                quote: some("you"),
                by: "supervisor".into(),
                updated_at: 2,
            }))
        );
        assert_eq!(
            projects(&db),
            vec![vec![
                some(KEY),
                some("s"),
                some("git-remote"),
                some("h/b"),
                None,
                some("8"),
                some("8"),
            ]]
        );
        assert!(events(&db).is_empty());
        assert_eq!(squad_of(&db, "b"), vec![vec![None]]);
    }

    #[test]
    fn candidate_own_reserve_but_project_elsewhere_is_taken() {
        let db = db();
        session(&db, "h", "a", "NULL");
        candidate(&db.store(), KEY, "s", "h", "a", 5).unwrap();
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET squad = NULL");
        db.exec("INSERT INTO claudecat_fleet_projects VALUES ('dir:/other', 't', 'manual', 'old/one', NULL, 1, 1)");
        let before = projects(&db);
        let got = candidate(&db.store(), "dir:/other", "s", "h", "a", 9);
        assert!(
            matches!(&got, Ok(CandidateOutcome::ProjectTaken(row)) if row.squad == "t"),
            "{got:?}"
        );
        assert_eq!(projects(&db), before);
        assert_eq!(squad_of(&db, "a"), vec![vec![None]]);
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn candidate_same_squad_after_revoke() {
        let db = db();
        session(&db, "h", "b", "NULL");
        db.exec(&format!("INSERT INTO claudecat_fleet_projects VALUES ('{KEY}', 's', 'manual', 'old/one', NULL, 1, 1)"));
        let before = projects(&db);
        let got = candidate(&db.store(), KEY, "s", "h", "b", 8);
        assert_eq!(got, Ok(CandidateOutcome::Registered));
        assert_eq!(projects(&db), before);
        assert_eq!(roles(&db), vec![reserve("s", "h", "b", "8")]);
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn candidate_dir_key_is_manual() {
        let db = db();
        session(&db, "h", "a", "NULL");
        candidate(&db.store(), "dir:~/.claude-code-router", "s", "h", "a", 1).unwrap();
        assert_eq!(
            db.query_strings("SELECT source FROM claudecat_fleet_projects"),
            vec![vec![some("manual")]]
        );
    }

    #[test]
    fn candidate_row_already_in_squad_untouched() {
        let db = db();
        session(&db, "h", "a", "'s'");
        let got = candidate(&db.store(), KEY, "s", "h", "a", 1);
        assert_eq!(got, Ok(CandidateOutcome::Registered));
        assert_eq!(squad_of(&db, "a"), vec![vec![some("s")]]);
        assert_eq!(events(&db).len(), 1);
    }

    fn assert_nothing_registered(db: &Sqlite) {
        assert!(projects(db).is_empty());
        assert!(roles(db).is_empty());
        assert!(events(db).is_empty());
    }

    #[test]
    fn candidate_without_a_row_writes_nothing() {
        let db = db();
        session(&db, "h", "b", "NULL");
        session(&db, "i", "a", "NULL");
        let got = candidate(&db.store(), KEY, "s", "h", "a", 1);
        assert_eq!(got, Ok(CandidateOutcome::NoRow));
        assert_nothing_registered(&db);
    }

    #[test]
    fn candidate_row_in_other_squad_writes_nothing() {
        let db = db();
        session(&db, "h", "a", "'tools'");
        let got = candidate(&db.store(), KEY, "s", "h", "a", 1);
        assert_eq!(
            got,
            Ok(CandidateOutcome::OtherSquad {
                mine: "tools".into()
            })
        );
        assert_eq!(squad_of(&db, "a"), vec![vec![some("tools")]]);
        assert_nothing_registered(&db);
    }

    #[test]
    fn candidate_unreadable_squad_is_an_error() {
        let db = db();
        session(&db, "h", "a", "x'00'");
        let got = candidate(&db.store(), KEY, "s", "h", "a", 1);
        assert_eq!(got, Err("the squad of h/a cannot be read".to_owned()));
        assert_nothing_registered(&db);
    }

    #[test]
    fn candidate_again_completes_and_is_already_reserve() {
        let db = db();
        session(&db, "h", "a", "NULL");
        candidate(&db.store(), KEY, "s", "h", "a", 5).unwrap();
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET squad = NULL");
        let got = candidate(&db.store(), KEY, "s", "h", "a", 9);
        assert_eq!(got, Ok(CandidateOutcome::AlreadyReserve));
        assert_eq!(squad_of(&db, "a"), vec![vec![some("s")]]);
        assert_eq!(roles(&db), vec![reserve("s", "h", "a", "5")]);
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn candidate_row_moved_meanwhile_is_an_error() {
        let db = db();
        session(&db, "h", "a", "NULL");
        let http = Beaten {
            db: &db,
            when: "UPDATE claudecat_fleet_sessions_v2 SET squad",
            first: "UPDATE claudecat_fleet_sessions_v2 SET squad = 'tools'",
        };
        let got = candidate(&beaten_store(&db, &http), KEY, "s", "h", "a", 1);
        assert!(
            matches!(&got, Err(e) if e.contains("changed while registering")),
            "{got:?}"
        );
        assert_eq!(squad_of(&db, "a"), vec![vec![some("tools")]]);
        assert!(events(&db).is_empty());
    }

    /// The database, where another session runs `first` just before a statement holding `when`.
    struct Beaten<'a> {
        db: &'a Sqlite,
        when: &'a str,
        first: &'a str,
    }

    impl Http for Beaten<'_> {
        fn post(
            &self,
            url: &str,
            token: &str,
            body: &str,
            timeout: Duration,
        ) -> Result<String, String> {
            if body.contains(self.when) {
                self.db.exec(self.first);
            }
            self.db.post(url, token, body, timeout)
        }
    }

    fn beaten_store<'a>(db: &Sqlite, http: &'a Beaten<'a>) -> Store<'a, Beaten<'a>> {
        Store {
            config: db.store().config,
            http,
            timeout: Duration::from_secs(2),
        }
    }

    #[test]
    fn candidate_beaten_to_the_role_writes_no_more() {
        let db = db();
        session(&db, "h", "b", "NULL");
        let http = Beaten {
            db: &db,
            when: "INSERT INTO claudecat_fleet_roles",
            first: "INSERT INTO claudecat_fleet_roles VALUES ('s', 'captain', 'h', 'a', 'reserve', 'registered', NULL, 'h/a', 5, 5)",
        };
        let store = beaten_store(&db, &http);
        let got = candidate(&store, KEY, "s", "h", "b", 8);
        assert!(
            matches!(&got, Ok(CandidateOutcome::SquadHasCaptain(row)) if row.by == "h/a"),
            "{got:?}"
        );
        assert_eq!(roles(&db), vec![reserve("s", "h", "a", "5")]);
        assert_eq!(squad_of(&db, "b"), vec![vec![None]]);
        assert!(events(&db).is_empty());
    }

    #[test]
    fn candidate_refused_insert_without_a_row_is_an_error() {
        for table in ["claudecat_fleet_projects", "claudecat_fleet_roles"] {
            let db = db();
            session(&db, "h", "a", "NULL");
            db.exec(&format!(
                "CREATE TRIGGER t BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'boom'); END"
            ));
            let got = candidate(&db.store(), KEY, "s", "h", "a", 1);
            assert!(
                matches!(&got, Err(e) if e.contains("boom")),
                "{table}: {got:?}"
            );
            assert!(roles(&db).is_empty());
            assert!(events(&db).is_empty());
            assert_eq!(squad_of(&db, "a"), vec![vec![None]]);
        }
    }

    fn flagships(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings("SELECT host, session, flagship FROM claudecat_fleet_sessions_v2 ORDER BY host, session")
    }

    fn flag(host: &str, name: &str, value: &str) -> Vec<Option<String>> {
        vec![some(host), some(name), some(value)]
    }

    fn held(
        host: &str,
        name: &str,
        basis: &str,
        quote: Option<&str>,
        by: &str,
        created: &str,
        updated: &str,
    ) -> Vec<Option<String>> {
        vec![
            some("s"),
            some(ROLE_CAPTAIN),
            some(host),
            some(name),
            some(STATE_CAPTAIN),
            some(basis),
            quote.map(str::to_owned),
            some(by),
            some(created),
            some(updated),
        ]
    }

    /// Squad `s` with `h/a` as its reserve captain and a row `i/b` on a second host.
    fn two_hosts() -> Sqlite {
        let db = db();
        session(&db, "h", "a", "NULL");
        candidate(&db.store(), KEY, "s", "h", "a", 5).unwrap();
        session(&db, "i", "b", "'s'");
        db
    }

    fn assert_nothing_elected(db: &Sqlite) {
        assert_eq!(roles(db), vec![reserve("s", "h", "a", "5")]);
        assert!(flagships(db).iter().all(|row| row[2] == some("0")));
        assert_eq!(events(db).len(), 1);
    }

    #[test]
    fn elect_refused_single_host() {
        let db = db();
        session(&db, "h", "a", "NULL");
        session(&db, "h", "b", "'s'");
        candidate(&db.store(), KEY, "s", "h", "a", 5).unwrap();
        let got = elect(&db.store(), "s", "h", "a", 9);
        assert_eq!(got, Ok(ElectOutcome::SingleHost { hosts: 1 }));
        assert_nothing_elected(&db);
    }

    #[test]
    fn elect_two_hosts() {
        let db = two_hosts();
        let got = elect(&db.store(), "s", "h", "a", 9);
        assert_eq!(got, Ok(ElectOutcome::Elected));
        assert_eq!(
            roles(&db),
            vec![held("h", "a", "elected", None, "h/a", "5", "9")]
        );
        assert_eq!(
            flagships(&db),
            vec![flag("h", "a", "1"), flag("i", "b", "0")]
        );
        assert_eq!(
            events(&db)[1],
            vec![
                some("s"),
                some(ROLE_CAPTAIN),
                some("elect"),
                some("h"),
                some("a"),
                some("h/a"),
                None,
                some("9"),
            ]
        );
    }

    #[test]
    fn elect_not_reserve() {
        let db = two_hosts();
        for (host, name) in [("i", "b"), ("h", "b"), ("i", "a")] {
            let got = elect(&db.store(), "s", host, name, 9);
            assert_eq!(got, Ok(ElectOutcome::NotReserve), "{host}/{name}");
        }
        assert_nothing_elected(&db);
    }

    #[test]
    fn elect_of_a_captain_is_not_reserve() {
        let db = two_hosts();
        elect(&db.store(), "s", "h", "a", 9).unwrap();
        let got = elect(&db.store(), "s", "h", "a", 10);
        assert_eq!(got, Ok(ElectOutcome::NotReserve));
        assert_eq!(events(&db).len(), 2);
    }

    #[test]
    fn elect_no_row() {
        let db = db();
        session(&db, "h", "a", "'s'");
        session(&db, "i", "b", "'s'");
        let got = elect(&db.store(), "s", "h", "a", 9);
        assert_eq!(got, Ok(ElectOutcome::NoRow));
        assert!(roles(&db).is_empty());
        assert!(events(&db).is_empty());
        assert!(flagships(&db).iter().all(|row| row[2] == some("0")));
    }

    #[test]
    fn elect_disabled_hosts_not_counted() {
        let db = two_hosts();
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET enabled = 0 WHERE host = 'i'");
        let got = elect(&db.store(), "s", "h", "a", 9);
        assert_eq!(got, Ok(ElectOutcome::SingleHost { hosts: 1 }));
        assert_nothing_elected(&db);
    }

    /// `two_hosts` where `h/a`, the reserve, is disabled and two other hosts count.
    fn reserve_disabled() -> Sqlite {
        let db = two_hosts();
        session(&db, "j", "c", "'s'");
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET enabled = 0 WHERE host = 'h'");
        db
    }

    #[test]
    fn elect_transfer_fails_rolls_back() {
        let db = reserve_disabled();
        let got = elect(&db.store(), "s", "h", "a", 9);
        assert_eq!(got, Err("transfer target h/a is disabled".to_owned()));
        // As registered but for `updated_at`.
        let mut back = reserve("s", "h", "a", "5");
        back[9] = some("9");
        assert_eq!(roles(&db), vec![back]);
        assert!(flagships(&db).iter().all(|row| row[2] == some("0")));
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn elect_rollback_failure_is_told() {
        let db = reserve_disabled();
        db.exec("CREATE TRIGGER t BEFORE UPDATE ON claudecat_fleet_roles WHEN NEW.state = 'reserve' BEGIN SELECT RAISE(ABORT, 'boom'); END");
        let got = elect(&db.store(), "s", "h", "a", 9);
        assert!(
            matches!(&got, Err(e) if e.starts_with("transfer target h/a is disabled; ") && e.contains("boom")),
            "{got:?}"
        );
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn elect_beaten_by_an_objection_is_not_reserve() {
        let db = two_hosts();
        // The objection, and the next candidate's reserve after it.
        let http = Beaten {
            db: &db,
            when: "UPDATE claudecat_fleet_roles",
            first: "UPDATE claudecat_fleet_roles SET host = 'i', session = 'b'",
        };
        let got = elect(&beaten_store(&db, &http), "s", "h", "a", 9);
        assert_eq!(got, Ok(ElectOutcome::NotReserve));
        assert!(flagships(&db).iter().all(|row| row[2] == some("0")));
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn elect_beaten_by_a_deletion_is_no_row() {
        let db = two_hosts();
        let http = Beaten {
            db: &db,
            when: "UPDATE claudecat_fleet_roles",
            first: "DELETE FROM claudecat_fleet_roles",
        };
        let got = elect(&beaten_store(&db, &http), "s", "h", "a", 9);
        assert_eq!(got, Ok(ElectOutcome::NoRow));
        assert!(roles(&db).is_empty());
        assert!(flagships(&db).iter().all(|row| row[2] == some("0")));
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn elect_second_host_disabled_before_update() {
        let db = two_hosts();
        let http = Beaten {
            db: &db,
            when: "UPDATE claudecat_fleet_roles",
            first: "UPDATE claudecat_fleet_sessions_v2 SET enabled = 0 WHERE host = 'i'",
        };
        let got = elect(&beaten_store(&db, &http), "s", "h", "a", 9);
        assert_eq!(got, Ok(ElectOutcome::SingleHost { hosts: 1 }));
        assert_nothing_elected(&db);
    }

    #[test]
    fn appoint_sets_captain_and_flagship() {
        let db = db();
        session(&db, "h", "a", "'s'");
        let got = appoint(&db.store(), "s", "h", "a", "you lead", 9);
        assert_eq!(got, Ok(()));
        assert_eq!(
            roles(&db),
            vec![held(
                "h",
                "a",
                "supervisor",
                Some("you lead"),
                "supervisor",
                "9",
                "9"
            )]
        );
        assert_eq!(flagships(&db), vec![flag("h", "a", "1")]);
        assert_eq!(
            events(&db),
            vec![vec![
                some("s"),
                some(ROLE_CAPTAIN),
                some("appoint"),
                some("h"),
                some("a"),
                some("supervisor"),
                some("you lead"),
                some("9"),
            ]]
        );
    }

    #[test]
    fn appoint_replaces_reserve() {
        let db = two_hosts();
        let got = appoint(&db.store(), "s", "i", "b", "you lead", 9);
        assert_eq!(got, Ok(()));
        assert_eq!(
            roles(&db),
            vec![held(
                "i",
                "b",
                "supervisor",
                Some("you lead"),
                "supervisor",
                "5",
                "9"
            )]
        );
        assert_eq!(
            flagships(&db),
            vec![flag("h", "a", "0"), flag("i", "b", "1")]
        );
    }

    #[test]
    fn appoint_empty_quote_refused() {
        let db = two_hosts();
        for quote in ["", " \t\n"] {
            let got = appoint(&db.store(), "s", "i", "b", quote, 9);
            assert!(matches!(&got, Err(e) if e.contains("quote")), "{got:?}");
        }
        assert_nothing_elected(&db);
    }

    #[test]
    fn appoint_outside_the_squad_writes_no_role() {
        let db = two_hosts();
        let got = appoint(&db.store(), "s", "x", "y", "you lead", 9);
        assert_eq!(
            got,
            Err("transfer target x/y is not a row of squad s".to_owned())
        );
        assert_nothing_elected(&db);
    }
}
