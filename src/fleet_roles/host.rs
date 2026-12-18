//! The host coordinator and the steward (#47). A host's coordinator is the session that
//! sees to the machine's own affairs when no one else on it does: the first session to
//! claim a host holds it, only the supervisor reassigns a host another session holds, and
//! only the holder releases it. The steward is the fleet's one manager of what the
//! supervisor hands it, appointed with the words of the appointment.

use super::{
    ensure_tables, event_stmt, parse_role_row, Actor, RoleRow, BASIS_CLAIMED, BASIS_SUPERVISOR,
    ROLE_HOST_COORDINATOR, ROLE_STEWARD, SCOPE_FLEET, SELECT_ROLE_SQL, STATE_HELD,
};
use crate::fleet_sessions::{affected_rows, cell, rows_of, Cell};
use crate::fleet_store::{int_arg, text_arg, Http, Store};
use serde_json::{json, Value};

/// The claim of a vacant host: a plain `INSERT`, no `ON CONFLICT` -- two sessions claiming
/// one host at the same moment are told apart by the primary key, and the second's insert
/// is refused, its row read back as held.
const INSERT_CLAIM_SQL: &str = "INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
/// The supervisor's reassignment of a host another session holds. The `WHERE` holds the row
/// as it was read (`host`, `session`, `updated_at`), so a row that changed meanwhile matches
/// nothing and is not overwritten: what stands after a refused reassignment decides.
const REASSIGN_SQL: &str = "UPDATE claudecat_fleet_roles SET host = ?, session = ?, basis = ?, quote = ?, by = ?, updated_at = ? WHERE scope = ? AND role = ? AND host IS ? AND session IS ? AND updated_at = ?";
/// A release: `host` and `session` must both match, so another session's row stands.
const RELEASE_SQL: &str =
    "DELETE FROM claudecat_fleet_roles WHERE scope = ? AND role = ? AND host = ? AND session = ?";
/// The steward's appointment, replacing the one before it.
const STEWARD_SQL: &str = "INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(scope, role) DO UPDATE SET host = excluded.host, session = excluded.session, state = excluded.state, basis = excluded.basis, quote = excluded.quote, by = excluded.by, updated_at = excluded.updated_at";

/// What claiming a host's coordinator came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// The claim was written: a vacant host taken, or the supervisor's reassignment.
    Claimed,
    /// This session already holds the host; nothing was written.
    AlreadyMine,
    /// Another session holds the host: its row, which stands.
    HeldBy(RoleRow),
}

/// An optional text as a pipeline argument: its text, or SQL NULL where there is none.
fn opt_text_arg(v: Option<&str>) -> Value {
    v.map_or_else(|| json!({"type": "null"}), text_arg)
}

/// The one row of a `(scope, role)` pair -- a squad's captain, a host's coordinator, the
/// fleet's steward -- or `None` where no one holds it. A row that is there and cannot be read
/// is an `Err`, never "no role".
pub fn role<H: Http>(
    store: &Store<'_, H>,
    scope: &str,
    role: &str,
) -> Result<Option<RoleRow>, String> {
    let results = store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": SELECT_ROLE_SQL,
        "args": [text_arg(scope), text_arg(role)],
    }})])?;
    let Some(row) = rows_of(&results[0]).first() else {
        return Ok(None);
    };
    let cells: Vec<Cell> = (0..9).map(|i| cell(row, i)).collect();
    parse_role_row(&cells)
        .map(Some)
        .ok_or_else(|| format!("the {role} row of {scope} cannot be read"))
}

/// Claim `host` for `session`, as `actor`. A vacant host is taken by a plain insert; a
/// claim that loses a race for it is told the row that won (`HeldBy`), and an agent that
/// finds it held is told the same -- only the supervisor reassigns, their words kept in
/// the row (`basis=supervisor`) and in the event. A supervisor's words cannot be blank. A
/// session claiming the host it already holds writes nothing. Every claim that is written
/// carries a `claim` event.
pub fn host_coordinator_claim<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    actor: &Actor,
    now: i64,
) -> Result<ClaimOutcome, String> {
    ensure_tables(store)?;
    if let Actor::Supervisor { quote } = actor {
        if quote.trim().is_empty() {
            return Err("a supervisor's claim needs their words: the quote is empty".to_owned());
        }
    }
    if let Some(row) = role(store, host, ROLE_HOST_COORDINATOR)? {
        if row.host.as_deref() == Some(host) && row.session.as_deref() == Some(session) {
            return Ok(ClaimOutcome::AlreadyMine);
        }
        let Actor::Supervisor { quote } = actor else {
            return Ok(ClaimOutcome::HeldBy(row));
        };
        // The reassignment goes alone, its event only after it stood. Its `WHERE` holds the
        // row as it was read, so where it changed meanwhile nothing is overwritten: what
        // stands then decides -- nobody holding the host is a vacancy the supervisor's claim
        // takes, a row that is there is told back as the holder.
        let results = store.pipeline(vec![json!({"type": "execute", "stmt": {
            "sql": REASSIGN_SQL,
            "args": [
                text_arg(host), text_arg(session), text_arg(BASIS_SUPERVISOR), text_arg(quote),
                text_arg(&actor.by()), int_arg(now), text_arg(host), text_arg(ROLE_HOST_COORDINATOR),
                opt_text_arg(row.host.as_deref()), opt_text_arg(row.session.as_deref()), int_arg(row.updated_at),
            ],
        }})])?;
        if affected_rows(&results[0])? == 0 {
            return match role(store, host, ROLE_HOST_COORDINATOR)? {
                Some(standing) => Ok(ClaimOutcome::HeldBy(standing)),
                None => claim_vacant(store, host, session, actor, now),
            };
        }
        store.pipeline(vec![event_stmt(
            host,
            ROLE_HOST_COORDINATOR,
            "claim",
            Some(host),
            Some(session),
            &actor.by(),
            Some(quote),
            now,
        )])?;
        return Ok(ClaimOutcome::Claimed);
    }
    claim_vacant(store, host, session, actor, now)
}

/// Take a host nobody holds. An agent claims for itself; the supervisor's claim of a vacant
/// host appoints `session`, their words kept the same way a reassignment keeps them.
fn claim_vacant<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    actor: &Actor,
    now: i64,
) -> Result<ClaimOutcome, String> {
    let (basis, quote) = match actor {
        Actor::Agent { .. } => (BASIS_CLAIMED, None),
        Actor::Supervisor { quote } => (BASIS_SUPERVISOR, Some(quote.as_str())),
    };
    // The insert goes alone, its event only after it stood: statements after a refused one
    // can still run, and a claim lost to a race must not leave its event behind.
    match store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": INSERT_CLAIM_SQL,
        "args": [
            text_arg(host), text_arg(ROLE_HOST_COORDINATOR), text_arg(host), text_arg(session),
            text_arg(STATE_HELD), text_arg(basis), opt_text_arg(quote), text_arg(&actor.by()),
            int_arg(now), int_arg(now),
        ],
    }})]) {
        Ok(_) => {
            store.pipeline(vec![event_stmt(
                host,
                ROLE_HOST_COORDINATOR,
                "claim",
                Some(host),
                Some(session),
                &actor.by(),
                quote,
                now,
            )])?;
            Ok(ClaimOutcome::Claimed)
        }
        // Lost to a race: the row that won is the answer. Where even that cannot be read
        // back, the refusal stands as the error -- never a claim that did not happen.
        Err(e) if e.contains("UNIQUE constraint failed") => {
            match role(store, host, ROLE_HOST_COORDINATOR)? {
                Some(row) => Ok(ClaimOutcome::HeldBy(row)),
                None => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// Release the host `session` holds. Only the holder's own row goes (`host` and `session`
/// both matching); a release that deleted nothing writes no event and says `false`.
pub fn host_coordinator_release<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    now: i64,
) -> Result<bool, String> {
    ensure_tables(store)?;
    let results = store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": RELEASE_SQL,
        "args": [text_arg(host), text_arg(ROLE_HOST_COORDINATOR), text_arg(host), text_arg(session)],
    }})])?;
    if affected_rows(&results[0])? == 0 {
        return Ok(false);
    }
    store.pipeline(vec![event_stmt(
        host,
        ROLE_HOST_COORDINATOR,
        "release",
        Some(host),
        Some(session),
        &format!("{host}/{session}"),
        None,
        now,
    )])?;
    Ok(true)
}

/// Appoint `(fleet, steward)` to `host`/`session` with the supervisor's words of its
/// scope, replacing the appointment before it. Only the supervisor may call this -- the
/// type takes no `Actor`, so it is the caller that guarantees it -- and every appointment
/// carries an `appoint` event. The words cannot be blank, and the upsert goes alone: its
/// event is written only after it stood.
pub fn steward_set<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    scope_quote: &str,
    now: i64,
) -> Result<(), String> {
    if scope_quote.trim().is_empty() {
        return Err(
            "the steward's appointment needs the supervisor's words: the scope quote is empty"
                .to_owned(),
        );
    }
    ensure_tables(store)?;
    store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": STEWARD_SQL,
        "args": [
            text_arg(SCOPE_FLEET), text_arg(ROLE_STEWARD), text_arg(host), text_arg(session),
            text_arg(STATE_HELD), text_arg(BASIS_SUPERVISOR), text_arg(scope_quote),
            text_arg("supervisor"), int_arg(now), int_arg(now),
        ],
    }})])?;
    store.pipeline(vec![event_stmt(
        SCOPE_FLEET,
        ROLE_STEWARD,
        "appoint",
        Some(host),
        Some(session),
        "supervisor",
        Some(scope_quote),
        now,
    )])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::ensure_tables;
    use crate::fleet_store::Config;
    use crate::fleet_test_turso::Sqlite;
    use std::cell::Cell;
    use std::time::Duration;

    fn some(v: &str) -> Option<String> {
        Some(v.to_owned())
    }

    fn agent(host: &str, session: &str) -> Actor {
        Actor::Agent {
            host: host.into(),
            session: session.into(),
        }
    }

    /// The row a first claim leaves, as `HeldBy` carries it back.
    fn claimed_row(host: &str, session: &str, updated_at: i64) -> RoleRow {
        RoleRow {
            scope: host.into(),
            role: ROLE_HOST_COORDINATOR.into(),
            host: some(host),
            session: some(session),
            state: STATE_HELD.into(),
            basis: BASIS_CLAIMED.into(),
            quote: None,
            by: format!("{host}/{session}"),
            updated_at,
        }
    }

    #[test]
    fn host_claim_vacant() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        assert_eq!(
            host_coordinator_claim(&store, "nuc", "persona", &agent("nuc", "persona"), 100),
            Ok(ClaimOutcome::Claimed)
        );
        assert_eq!(
            db.query_strings(
                "SELECT scope, role, host, session, state, basis, quote, by, updated_at FROM claudecat_fleet_roles"
            ),
            vec![vec![
                some("nuc"),
                some(ROLE_HOST_COORDINATOR),
                some("nuc"),
                some("persona"),
                some(STATE_HELD),
                some(BASIS_CLAIMED),
                None,
                some("nuc/persona"),
                some("100"),
            ]]
        );
        assert_eq!(
            db.query_strings(
                "SELECT scope, role, action, host, session, by, quote, at FROM claudecat_fleet_role_events"
            ),
            vec![vec![
                some("nuc"),
                some(ROLE_HOST_COORDINATOR),
                some("claim"),
                some("nuc"),
                some("persona"),
                some("nuc/persona"),
                None,
                some("100"),
            ]]
        );
        // a supervisor claiming a vacant host is appointing that session: their words are
        // kept, and the basis says the supervisor, not the claim
        assert_eq!(
            host_coordinator_claim(
                &store,
                "mgpu",
                "cc",
                &Actor::Supervisor {
                    quote: "機器的事務交給 cc".into()
                },
                110
            ),
            Ok(ClaimOutcome::Claimed)
        );
        assert_eq!(
            db.query_strings("SELECT basis, quote FROM claudecat_fleet_roles WHERE scope = 'mgpu'"),
            vec![vec![some(BASIS_SUPERVISOR), some("機器的事務交給 cc")]]
        );
    }

    #[test]
    fn host_claim_already_mine() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        host_coordinator_claim(&store, "nuc", "persona", &agent("nuc", "persona"), 100).unwrap();
        assert_eq!(
            host_coordinator_claim(&store, "nuc", "persona", &agent("nuc", "persona"), 200),
            Ok(ClaimOutcome::AlreadyMine)
        );
        // nothing was written: the row and the one event stand as the first claim left them
        assert_eq!(
            db.query_strings("SELECT updated_at FROM claudecat_fleet_roles"),
            vec![vec![some("100")]]
        );
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_role_events"),
            vec![vec![some("1")]]
        );
    }

    #[test]
    fn host_claim_held() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        host_coordinator_claim(&store, "nuc", "a", &agent("nuc", "a"), 100).unwrap();
        assert_eq!(
            host_coordinator_claim(&store, "nuc", "b", &agent("nuc", "b"), 200),
            Ok(ClaimOutcome::HeldBy(claimed_row("nuc", "a", 100)))
        );
        // the row and the events stand as the first claim left them
        assert_eq!(
            db.query_strings("SELECT session, updated_at FROM claudecat_fleet_roles"),
            vec![vec![some("a"), some("100")]]
        );
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_role_events"),
            vec![vec![some("1")]]
        );
    }

    #[test]
    fn host_claim_supervisor_overrides() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        host_coordinator_claim(&store, "nuc", "a", &agent("nuc", "a"), 100).unwrap();
        let supervisor = Actor::Supervisor {
            quote: "nuc 的機器事務改交給 b".into(),
        };
        assert_eq!(
            host_coordinator_claim(&store, "nuc", "b", &supervisor, 200),
            Ok(ClaimOutcome::Claimed)
        );
        assert_eq!(
            db.query_strings(
                "SELECT host, session, state, basis, quote, by, updated_at FROM claudecat_fleet_roles"
            ),
            vec![vec![
                some("nuc"),
                some("b"),
                some(STATE_HELD),
                some(BASIS_SUPERVISOR),
                some("nuc 的機器事務改交給 b"),
                some("supervisor"),
                some("200"),
            ]]
        );
        // the reassignment's event carries the supervisor's words
        assert_eq!(
            db.query_strings(
                "SELECT action, host, session, by, quote FROM claudecat_fleet_role_events WHERE at = 200"
            ),
            vec![vec![
                some("claim"),
                some("nuc"),
                some("b"),
                some("supervisor"),
                some("nuc 的機器事務改交給 b"),
            ]]
        );
    }

    /// The holder released the host between the read and the reassignment: the row is gone
    /// right before `REASSIGN_SQL` reaches the database, so the reassignment matches nothing.
    struct Released<'a> {
        db: &'a Sqlite,
    }

    impl Http for Released<'_> {
        fn post(
            &self,
            url: &str,
            token: &str,
            body: &str,
            timeout: Duration,
        ) -> Result<String, String> {
            if body.contains("UPDATE claudecat_fleet_roles SET host = ?") {
                self.db
                    .exec("DELETE FROM claudecat_fleet_roles WHERE role = 'host-coordinator'");
            }
            self.db.post(url, token, body, timeout)
        }
    }

    #[test]
    fn supervisor_reassign_after_release_claims_vacant() {
        // nobody holds the host once the reassignment lands: the supervisor's claim takes the
        // vacancy instead, appointing `session` with their words, and writes one event
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        db.exec("INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at) VALUES ('nuc', 'host-coordinator', 'nuc', 'a', 'held', 'claimed', NULL, 'nuc/a', 40, 40)");
        let http = Released { db: &db };
        let real = db.store();
        let store = Store {
            config: real.config.clone(),
            http: &http,
            timeout: real.timeout,
        };
        let supervisor = Actor::Supervisor {
            quote: "nuc 的機器事務改交給 b".into(),
        };
        assert_eq!(
            host_coordinator_claim(&store, "nuc", "b", &supervisor, 200),
            Ok(ClaimOutcome::Claimed)
        );
        assert_eq!(
            db.query_strings(
                "SELECT host, session, state, basis, quote, by, updated_at FROM claudecat_fleet_roles"
            ),
            vec![vec![
                some("nuc"),
                some("b"),
                some(STATE_HELD),
                some(BASIS_SUPERVISOR),
                some("nuc 的機器事務改交給 b"),
                some("supervisor"),
                some("200"),
            ]]
        );
        assert_eq!(
            db.query_strings(
                "SELECT action, host, session, by, quote FROM claudecat_fleet_role_events"
            ),
            vec![vec![
                some("claim"),
                some("nuc"),
                some("b"),
                some("supervisor"),
                some("nuc 的機器事務改交給 b"),
            ]]
        );
    }

    #[test]
    fn supervisor_blank_quote_refused() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        for quote in ["", " \t\n"] {
            let supervisor = Actor::Supervisor {
                quote: quote.into(),
            };
            let got = host_coordinator_claim(&store, "nuc", "b", &supervisor, 100);
            assert!(matches!(&got, Err(e) if e.contains("quote")), "{got:?}");
        }
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_roles"),
            vec![vec![some("0")]]
        );
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_role_events"),
            vec![vec![some("0")]]
        );
    }

    #[test]
    fn unreadable_role_is_an_error() {
        // a row that is there and cannot be read is an error, not "no role"
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        db.exec("INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at) VALUES ('nuc', 'host-coordinator', 'nuc', 'a', 'held', 'claimed', NULL, 'nuc/a', 40, 'soon')");
        assert_eq!(
            role(&store, "nuc", ROLE_HOST_COORDINATOR),
            Err("the host-coordinator row of nuc cannot be read".to_owned())
        );
    }

    #[test]
    fn host_release_only_own() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        host_coordinator_claim(&store, "nuc", "a", &agent("nuc", "a"), 100).unwrap();
        assert_eq!(host_coordinator_release(&store, "nuc", "b", 200), Ok(false));
        // the holder's row stands, and no release was recorded
        assert_eq!(
            db.query_strings("SELECT session FROM claudecat_fleet_roles"),
            vec![vec![some("a")]]
        );
        assert_eq!(
            db.query_strings("SELECT action FROM claudecat_fleet_role_events"),
            vec![vec![some("claim")]]
        );
    }

    #[test]
    fn host_release_own() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        host_coordinator_claim(&store, "nuc", "a", &agent("nuc", "a"), 100).unwrap();
        assert_eq!(host_coordinator_release(&store, "nuc", "a", 200), Ok(true));
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_roles"),
            vec![vec![some("0")]]
        );
        assert_eq!(
            db.query_strings(
                "SELECT scope, role, action, host, session, by, at FROM claudecat_fleet_role_events WHERE action = 'release'"
            ),
            vec![vec![
                some("nuc"),
                some(ROLE_HOST_COORDINATOR),
                some("release"),
                some("nuc"),
                some("a"),
                some("nuc/a"),
                some("200"),
            ]]
        );
        // a release with nothing left to delete writes nothing and says false
        assert_eq!(host_coordinator_release(&store, "nuc", "a", 300), Ok(false));
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_role_events"),
            vec![vec![some("2")]]
        );
    }

    #[test]
    fn steward_set_and_read() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        assert_eq!(role(&store, SCOPE_FLEET, ROLE_STEWARD), Ok(None));
        steward_set(&store, "nuc", "persona", "機器的輪替與升級由你兼辦", 100).unwrap();
        assert_eq!(
            role(&store, SCOPE_FLEET, ROLE_STEWARD),
            Ok(Some(RoleRow {
                scope: SCOPE_FLEET.into(),
                role: ROLE_STEWARD.into(),
                host: some("nuc"),
                session: some("persona"),
                state: STATE_HELD.into(),
                basis: BASIS_SUPERVISOR.into(),
                quote: some("機器的輪替與升級由你兼辦"),
                by: "supervisor".into(),
                updated_at: 100,
            }))
        );
        // the second appointment replaces the first, holder and words both
        steward_set(&store, "mgpu", "cc", "改由 mgpu 的 cc 專任", 200).unwrap();
        assert_eq!(
            role(&store, SCOPE_FLEET, ROLE_STEWARD).map(|row| row.map(|r| (
                r.host,
                r.quote,
                r.updated_at
            ))),
            Ok(Some((some("mgpu"), some("改由 mgpu 的 cc 專任"), 200,)))
        );
        assert_eq!(
            db.query_strings("SELECT action, by, quote FROM claudecat_fleet_role_events"),
            vec![
                vec![
                    some("appoint"),
                    some("supervisor"),
                    some("機器的輪替與升級由你兼辦"),
                ],
                vec![
                    some("appoint"),
                    some("supervisor"),
                    some("改由 mgpu 的 cc 專任")
                ],
            ]
        );
    }

    #[test]
    fn steward_failed_upsert_writes_no_event() {
        // the upsert goes alone: a statement that the database refuses (here by trigger --
        // an unreachable database fails the whole call before any statement runs) leaves no
        // appoint event behind, where one pipeline would run the event regardless
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        db.exec("CREATE TRIGGER no_steward BEFORE INSERT ON claudecat_fleet_roles BEGIN SELECT RAISE(ABORT, 'no'); END");
        let got = steward_set(&store, "nuc", "persona", "機器的輪替與升級由你兼辦", 100);
        assert!(matches!(&got, Err(e) if e.contains("no")), "{got:?}");
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_roles"),
            vec![vec![some("0")]]
        );
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_role_events"),
            vec![vec![some("0")]]
        );
    }

    #[test]
    fn steward_blank_scope_refused() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        for scope in ["", " \t\n"] {
            let got = steward_set(&store, "nuc", "persona", scope, 100);
            assert!(matches!(&got, Err(e) if e.contains("quote")), "{got:?}");
        }
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_roles"),
            vec![vec![some("0")]]
        );
        assert_eq!(
            db.query_strings("SELECT COUNT(*) FROM claudecat_fleet_role_events"),
            vec![vec![some("0")]]
        );
    }

    /// A claim that loses a race -- another session's claim lands between the read and the
    /// insert -- is told the row that won, and leaves no event of its own. The wrapper
    /// writes the other claim just before the insert's call reaches the database.
    #[test]
    fn host_claim_race_reads_back_the_winner() {
        struct Racing {
            db: Sqlite,
            calls: Cell<usize>,
            insert_before: Cell<Option<usize>>,
        }
        impl Http for Racing {
            fn post(
                &self,
                url: &str,
                token: &str,
                body: &str,
                timeout: Duration,
            ) -> Result<String, String> {
                let n = self.calls.get() + 1;
                self.calls.set(n);
                if self.insert_before.get() == Some(n) {
                    self.db.exec(
                        "INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, quote, by, created_at, updated_at)
                         VALUES ('nuc', 'host-coordinator', 'nuc', 'b', 'held', 'claimed', NULL, 'nuc/b', 40, 40)",
                    );
                }
                self.db.post(url, token, body, timeout)
            }
        }
        impl Racing {
            fn store(&self) -> Store<'_, Racing> {
                Store {
                    config: Config {
                        url: "turso://db.example.io".into(),
                        token: "SECRET-TOKEN".into(),
                    },
                    http: self,
                    timeout: Duration::from_secs(2),
                }
            }
        }
        let racing = Racing {
            db: Sqlite::new(),
            calls: Cell::new(0),
            insert_before: Cell::new(None),
        };
        let store = racing.store();
        ensure_tables(&store).unwrap();
        // call 1 made the tables, call 2 read no holder, call 3 is the insert: b's claim
        // lands on the database right before it
        racing.insert_before.set(Some(3));
        assert_eq!(
            host_coordinator_claim(&store, "nuc", "a", &agent("nuc", "a"), 100),
            Ok(ClaimOutcome::HeldBy(claimed_row("nuc", "b", 40)))
        );
        assert_eq!(
            racing
                .db
                .query_strings("SELECT session, updated_at FROM claudecat_fleet_roles"),
            vec![vec![some("b"), some("40")]]
        );
        assert_eq!(
            racing
                .db
                .query_strings("SELECT COUNT(*) FROM claudecat_fleet_role_events"),
            vec![vec![some("0")]]
        );
    }

    #[test]
    fn works_on_a_database_without_the_tables() {
        let db = Sqlite::new();
        let store = db.store();
        let agent = Actor::Agent {
            host: "gpu".into(),
            session: "ccgpu".into(),
        };
        assert_eq!(
            host_coordinator_claim(&store, "gpu", "ccgpu", &agent, 1),
            Ok(ClaimOutcome::Claimed)
        );
        let db = Sqlite::new();
        assert_eq!(
            host_coordinator_release(&db.store(), "gpu", "ccgpu", 1),
            Ok(false)
        );
        let db = Sqlite::new();
        assert_eq!(
            steward_set(&db.store(), "nuc", "persona", "scope", 1),
            Ok(())
        );
    }
}
