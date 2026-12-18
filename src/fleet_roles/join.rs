//! Joining the squad that looks after a session's project (#47).

use crate::fleet_roles::{ensure_tables, event_stmt};
use crate::fleet_sessions::{affected_rows, cell, rows_of, Cell};
use crate::fleet_store::{text_arg, Http, Store};
use serde_json::{json, Value};

const PROJECT_SQUAD_SQL: &str = "SELECT squad FROM claudecat_fleet_projects WHERE project = ?";
const ROW_SQUAD_SQL: &str =
    "SELECT squad FROM claudecat_fleet_sessions_v2 WHERE host = ? AND session = ?";
const JOIN_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET squad = ? WHERE host = ? AND session = ? AND squad IS NULL";

/// What joining came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    /// The row had no squad and now has the project's.
    Joined { squad: String },
    /// The row is in the project's squad already.
    AlreadyIn { squad: String },
    /// The row is in another squad, which it stays in.
    OtherSquad { mine: String, project_squad: String },
    /// The project has a squad but `(host, session)` has no session row to put in it.
    NoRow { squad: String },
    /// No squad is registered for the project.
    NoSquad,
}

/// Put the session row `(host, session)` in the squad registered for `project`. Only a row with
/// no squad is written: one that another squad holds is reported and left as it is.
pub fn join<H: Http>(
    store: &Store<'_, H>,
    project: &str,
    host: &str,
    session: &str,
    now: i64,
) -> Result<JoinOutcome, String> {
    ensure_tables(store)?;
    let Some(squad) = one_cell(store, PROJECT_SQUAD_SQL, &[project])? else {
        return Ok(JoinOutcome::NoSquad);
    };
    let Cell::Text(squad) = squad else {
        return Err(format!("fleet: cannot read the squad of project {project}"));
    };
    let standing = || -> Result<Option<JoinOutcome>, String> {
        Ok(match one_cell(store, ROW_SQUAD_SQL, &[host, session])? {
            None => Some(JoinOutcome::NoRow {
                squad: squad.clone(),
            }),
            Some(Cell::Null) => None,
            Some(Cell::Text(mine)) if mine == squad => Some(JoinOutcome::AlreadyIn {
                squad: squad.clone(),
            }),
            Some(Cell::Text(mine)) => Some(JoinOutcome::OtherSquad {
                mine,
                project_squad: squad.clone(),
            }),
            Some(_) => return Err(format!("fleet: cannot read the squad of {host}/{session}")),
        })
    };
    if let Some(outcome) = standing()? {
        return Ok(outcome);
    }
    let results = store.pipeline(vec![statement(JOIN_SQL, &[&squad, host, session])])?;
    let changed = results
        .first()
        .ok_or_else(|| "Turso reply is missing a result".to_owned())
        .and_then(affected_rows)?;
    if changed == 0 {
        // the row got a squad, or went away, since it was read
        return standing()?
            .ok_or_else(|| format!("fleet: {host}/{session} was not joined to {squad}"));
    }
    let by = format!("{host}/{session}");
    store.pipeline(vec![event_stmt(
        &squad,
        "member",
        "join",
        Some(host),
        Some(session),
        &by,
        None,
        now,
    )])?;
    Ok(JoinOutcome::Joined { squad })
}

fn statement(sql: &str, args: &[&str]) -> Value {
    let args: Vec<Value> = args.iter().map(|a| text_arg(a)).collect();
    json!({"type": "execute", "stmt": {"sql": sql, "args": args}})
}

/// The first cell of the first row `sql` reads; `None` when there is no row.
fn one_cell<H: Http>(
    store: &Store<'_, H>,
    sql: &str,
    args: &[&str],
) -> Result<Option<Cell>, String> {
    let results = store.pipeline(vec![statement(sql, args)])?;
    let result = results
        .first()
        .ok_or_else(|| "Turso reply is missing a result".to_owned())?;
    Ok(rows_of(result).first().map(|row| cell(row, 0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::ensure_tables;
    use crate::fleet_test_turso::Sqlite;
    use std::time::Duration;

    fn some(v: &str) -> Option<String> {
        Some(v.to_owned())
    }

    fn joined(squad: &str) -> JoinOutcome {
        JoinOutcome::Joined {
            squad: squad.to_owned(),
        }
    }

    /// Project `k` is `tools`'s.
    fn db() -> Sqlite {
        let db = Sqlite::new();
        ensure_tables(&db.store()).unwrap();
        db.exec("INSERT INTO claudecat_fleet_projects (project, squad, source, registered_by, created_at, updated_at) VALUES ('k', 'tools', 'manual', 'h/s', 1, 1)");
        db
    }

    /// A session row with `squad` as SQL text (`NULL`, or a quoted name).
    fn add_row(db: &Sqlite, host: &str, session: &str, squad: &str) {
        db.exec(&format!(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad) VALUES ('{host}', '{session}', '/d', 'n', 't', {squad})"
        ));
    }

    fn squads(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings(
            "SELECT host, session, squad FROM claudecat_fleet_sessions_v2 ORDER BY host, session",
        )
    }

    fn events(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings(
            "SELECT scope, role, action, host, session, by, quote, at FROM claudecat_fleet_role_events",
        )
    }

    #[test]
    fn join_adds_row_to_squad() {
        let db = db();
        add_row(&db, "h", "s", "NULL");
        add_row(&db, "h", "other", "NULL");
        add_row(&db, "elsewhere", "s", "NULL");
        assert_eq!(join(&db.store(), "k", "h", "s", 7), Ok(joined("tools")));
        assert_eq!(
            squads(&db),
            vec![
                vec![some("elsewhere"), some("s"), None],
                vec![some("h"), some("other"), None],
                vec![some("h"), some("s"), some("tools")],
            ]
        );
        assert_eq!(
            events(&db),
            vec![vec![
                some("tools"),
                some("member"),
                some("join"),
                some("h"),
                some("s"),
                some("h/s"),
                None,
                some("7"),
            ]]
        );
    }

    #[test]
    fn join_already_in() {
        let db = db();
        add_row(&db, "h", "s", "'tools'");
        assert_eq!(
            join(&db.store(), "k", "h", "s", 7),
            Ok(JoinOutcome::AlreadyIn {
                squad: "tools".into()
            })
        );
        assert!(events(&db).is_empty());
    }

    #[test]
    fn join_refuses_row_in_other_squad() {
        let db = db();
        add_row(&db, "h", "s", "'bsr'");
        assert_eq!(
            join(&db.store(), "k", "h", "s", 7),
            Ok(JoinOutcome::OtherSquad {
                mine: "bsr".into(),
                project_squad: "tools".into()
            })
        );
        assert_eq!(squads(&db), vec![vec![some("h"), some("s"), some("bsr")]]);
        assert!(events(&db).is_empty());
    }

    #[test]
    fn join_no_row() {
        let db = db();
        add_row(&db, "elsewhere", "s", "NULL");
        assert_eq!(
            join(&db.store(), "k", "h", "s", 7),
            Ok(JoinOutcome::NoRow {
                squad: "tools".into()
            })
        );
        assert_eq!(squads(&db), vec![vec![some("elsewhere"), some("s"), None]]);
        assert!(events(&db).is_empty());
    }

    #[test]
    fn join_no_squad() {
        // a database with no tables yet: join makes them
        let db = Sqlite::new();
        assert_eq!(
            join(&db.store(), "k", "h", "s", 7),
            Ok(JoinOutcome::NoSquad)
        );
    }

    /// Before the first `UPDATE` reaches the database, another writer gives the row a squad.
    struct Beaten<'a> {
        db: &'a Sqlite,
        squad: &'a str,
    }

    impl Http for Beaten<'_> {
        fn post(
            &self,
            url: &str,
            token: &str,
            body: &str,
            timeout: Duration,
        ) -> Result<String, String> {
            if body.contains("UPDATE claudecat_fleet_sessions_v2") {
                self.db.exec(&format!(
                    "UPDATE claudecat_fleet_sessions_v2 SET squad = '{}'",
                    self.squad
                ));
            }
            self.db.post(url, token, body, timeout)
        }
    }

    #[test]
    fn join_beaten_to_the_row_says_what_stands() {
        let db = db();
        add_row(&db, "h", "s", "NULL");
        let http = Beaten {
            db: &db,
            squad: "bsr",
        };
        let real = db.store();
        let store = Store {
            config: real.config.clone(),
            http: &http,
            timeout: real.timeout,
        };
        assert_eq!(
            join(&store, "k", "h", "s", 7),
            Ok(JoinOutcome::OtherSquad {
                mine: "bsr".into(),
                project_squad: "tools".into()
            })
        );
        assert_eq!(squads(&db), vec![vec![some("h"), some("s"), some("bsr")]]);
        assert!(events(&db).is_empty());
    }

    #[test]
    fn join_cannot_tell_from_a_squad_that_is_not_text() {
        let db = db();
        add_row(&db, "h", "s", "x'00'");
        assert_eq!(
            join(&db.store(), "k", "h", "s", 7),
            Err("fleet: cannot read the squad of h/s".to_owned())
        );
        assert!(events(&db).is_empty());
    }
}
