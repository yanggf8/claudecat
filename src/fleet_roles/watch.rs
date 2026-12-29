//! What a patrol does for the captains (#51): writes down which of them are away, and posts what
//! a command could not announce. Only what is certain is written; a captain that cannot be told
//! of is taken to be there.

use super::captain::finish;
use super::{
    ensure_role_columns, opt_int, opt_text, read_role_row, statement, RoleRow, ROLE_CAPTAIN,
    SELECT_CAPTAINS_SQL,
};
use crate::fleet_afk::Supervisor;
use crate::fleet_ensure::{BUSY, ELSEWHERE, INDETERMINATE};
use crate::fleet_sessions::{printable, rows_of};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Row, Store};
use crate::fleet_view::parse_rfc3339_utc;
use crate::fleet_wake::Board;

/// Written on the captain that was judged alone: one that came meanwhile is not the one looked for.
const SET_AWAY_SQL: &str = "UPDATE claudecat_fleet_roles SET away_since = ?, judged_at = ? WHERE scope = ? AND role = ? AND host IS ? AND session IS ? AND updated_at = ?";

/// The host's last report where that is no older than `stale_secs`.
fn fresh<'a>(snapshots: &'a [Row], host: &str, now: i64, stale_secs: u64) -> Option<&'a Row> {
    let report = snapshots.iter().find(|r| r.host == host)?;
    let at = i64::try_from(parse_rfc3339_utc(&report.updated_at)?).ok()?;
    (now.abs_diff(at) <= stale_secs).then_some(report)
}

/// Whether a session runs, by its host's last report where that is no older than `stale_secs`.
/// `None` where it cannot be told.
pub fn runs(
    snapshots: &[Row],
    host: &str,
    session: &str,
    now: i64,
    stale_secs: u64,
) -> Option<bool> {
    let report = fresh(snapshots, host, now, stale_secs)?;
    let told = report.snapshot.desired_sessions.as_ref()?;
    let Some(row) = told.iter().find(|d| d.session == session) else {
        // no row of the list: it runs all the same where the report found it
        let beyond = report.snapshot.undesired_sessions.as_ref()?;
        return Some(beyond.iter().any(|u| u.tmux == session));
    };
    let codex = row.state == BUSY && row.program.as_deref() == Some("codex");
    match row.running? {
        true => Some(true),
        false if codex => Some(true),
        // a claude is there that may be this session's
        false if row.state == ELSEWHERE || row.state == INDETERMINATE => None,
        false => Some(false),
    }
}

/// Every captain that can be read; one that cannot is a line.
fn captains<H: Http>(store: &Store<'_, H>) -> Result<(Vec<RoleRow>, Vec<String>), String> {
    ensure_role_columns(store)?;
    let results = store.pipeline(vec![execute(SELECT_CAPTAINS_SQL)])?;
    let (mut read, mut lines) = (Vec::new(), Vec::new());
    for row in rows_of(&results[0]) {
        match read_role_row(row) {
            Some(row) => read.push(row),
            None => lines.push("a captain row cannot be read and is left as it is".to_owned()),
        }
    }
    Ok((read, lines))
}

/// Write down whether `row`'s captain is there: a report that says so, or a host the patrol has
/// not reached for some rounds (`unreachable`). Anything else changes nothing.
fn judge<H: Http>(
    store: &Store<'_, H>,
    row: &RoleRow,
    snapshots: &[Row],
    unreachable: &[String],
    stale_secs: u64,
    now: i64,
) -> Result<(), String> {
    let (Some(host), Some(session)) = (row.host.as_deref(), row.session.as_deref()) else {
        return Ok(());
    };
    let away = match runs(snapshots, host, session, now, stale_secs) {
        Some(there) => !there,
        // a fresh report that cannot tell is of a host that is there, whatever ssh says
        None if fresh(snapshots, host, now, stale_secs).is_none()
            && unreachable.iter().any(|h| h == host) =>
        {
            true
        }
        None => return Ok(()),
    };
    let since = away.then(|| row.away().unwrap_or(now));
    store
        .pipeline(vec![statement(
            SET_AWAY_SQL,
            vec![
                opt_int(since),
                int_arg(now),
                text_arg(&row.scope),
                text_arg(ROLE_CAPTAIN),
                opt_text(Some(host)),
                opt_text(Some(session)),
                int_arg(row.updated_at),
            ],
        )])
        .map(|_| ())
}

/// The captains' part of an effective round: the lines to print. The host reports are read here
/// and not taken from the round's beginning, which its ensures have made old. No post is begun
/// once `spent`.
#[allow(clippy::too_many_arguments)] // the seams and what the round found
pub fn round<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    supervisor: &dyn Fn() -> Supervisor,
    unreachable: &[String],
    stale_secs: &dyn Fn() -> u64,
    now: i64,
    spent: &dyn Fn() -> bool,
) -> Vec<String> {
    let (mut rows, mut lines) = match captains(store) {
        Ok(read) => read,
        Err(e) => return vec![format!("the captains cannot be read: {}", printable(&e))],
    };
    if rows.is_empty() {
        return lines;
    }
    let judged = store.list().and_then(|snapshots| {
        let stale_secs = stale_secs();
        rows.iter()
            .try_for_each(|row| judge(store, row, &snapshots, unreachable, stale_secs, now))
    });
    if let Err(e) = judged {
        lines.push(format!(
            "which captains are away could not be written: {}",
            printable(&e)
        ));
    }
    for row in &mut rows {
        lines.extend(
            finish(store, board, supervisor, row, now, spent)
                .0
                .into_iter()
                .map(|line| format!("{}: {line}", printable(&row.scope))),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::captain::{take, TakeOutcome};
    use crate::fleet_roles::testing::{Between, FakeBoard};
    use crate::fleet_roles::{captain_row, ensure_tables, Actor};
    use crate::fleet_test_turso::Sqlite;
    use serde_json::{json, Value};

    const NOW: i64 = 1_800_000_000;

    fn report(host: &str, age: i64, desired: Value) -> Value {
        json!({"host": host, "os": "linux", "collected_at": crate::fleet::rfc3339_utc((NOW - age) as u64),
            "claudecat_version": "t", "status": null, "sessions": [],
            "desired_sessions": desired, "undesired_sessions": []})
    }

    fn session(state: &str, running: Value) -> Value {
        json!([{"session": "a", "enabled": true, "state": state, "running": running}])
    }

    fn put(db: &Sqlite, report: &Value) {
        db.exec(crate::fleet_store::CREATE_SQL);
        db.exec(&format!(
            "INSERT OR REPLACE INTO claudecat_fleet (host, updated_at, payload) VALUES ('{}', '{}', '{report}')",
            report["host"].as_str().unwrap(),
            report["collected_at"].as_str().unwrap()
        ));
    }

    fn agent() -> Actor {
        Actor::Agent {
            host: "h".into(),
            session: "a".into(),
        }
    }

    /// `h/a` leads tools since an hour ago; the board was as `down` says.
    fn led(down: bool) -> (Sqlite, FakeBoard) {
        let (db, board) = (Sqlite::new(), FakeBoard::default());
        db.store().sessions_ready().unwrap();
        ensure_tables(&db.store()).unwrap();
        db.exec("INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad) VALUES ('h', 'a', '/d', 'n', 't', 'tools')");
        board.down.set(down);
        let at = NOW - 3600;
        let Ok(TakeOutcome::Taken(mut row)) =
            take(&db.store(), "tools", "h", "a", &agent(), "why", at)
        else {
            panic!("not taken");
        };
        finish(
            &db.store(),
            &board,
            &|| Supervisor::Present,
            &mut row,
            at,
            &|| false,
        );
        board.down.set(false);
        (db, board)
    }

    fn patrol<H: Http>(
        store: &Store<'_, H>,
        board: &FakeBoard,
        unreachable: &[&str],
        now: i64,
    ) -> Vec<String> {
        let unreachable: Vec<String> = unreachable.iter().map(|h| (*h).to_owned()).collect();
        round(
            store,
            board,
            &|| Supervisor::Present,
            &unreachable,
            &|| 1800,
            now,
            &|| false,
        )
    }

    /// (away since, judged at) as seconds from `NOW`.
    fn word(db: &Sqlite) -> (Option<i64>, Option<i64>) {
        let row = captain_row(&db.store(), "tools").unwrap().unwrap();
        (row.away().map(|t| t - NOW), row.judged().map(|t| t - NOW))
    }

    #[test]
    fn a_captain_is_away_since_the_first_round_that_did_not_find_it() {
        let (db, board) = led(false);
        let at = |later: i64, running: bool| {
            put(
                &db,
                &report("h", -later, session("missing", json!(running))),
            );
            assert!(patrol(&db.store(), &board, &[], NOW + later).is_empty());
            word(&db)
        };
        assert_eq!(at(0, true), (None, Some(0)));
        assert_eq!(at(600, false), (Some(600), Some(600)));
        assert_eq!(at(1200, false), (Some(600), Some(1200)));
        assert_eq!(at(1800, true), (None, Some(1800)));
        assert_eq!(at(2400, false), (Some(2400), Some(2400)));
        // who leads, and what a take compares, is as it was
        let row = captain_row(&db.store(), "tools").unwrap().unwrap();
        assert_eq!(row.updated_at, NOW - 3600);
        assert_eq!(board.posts.borrow().len(), 1);
    }

    #[test]
    fn what_is_not_certain_changes_nothing() {
        let old = report("h", 1801, session("ok", json!(true)));
        for (unreachable, there) in [
            // no report, an old one, one that tells no sessions, one that cannot make up its mind
            (vec![], None),
            (vec![], Some(old.clone())),
            (vec![], Some(report("h", 0, Value::Null))),
            (
                vec![],
                Some(report("h", 0, session("invalid", Value::Null))),
            ),
            (
                vec![],
                Some(report("h", 0, session("running-elsewhere", json!(false)))),
            ),
            (
                vec![],
                Some(report("h", 0, session("indeterminate", json!(false)))),
            ),
            // another host is the one not reached
            (vec!["g"], Some(old.clone())),
        ] {
            let (db, board) = led(false);
            db.exec(
                "UPDATE claudecat_fleet_roles SET away_since = updated_at, judged_at = updated_at",
            );
            if let Some(there) = &there {
                put(&db, there);
            }
            patrol(&db.store(), &board, &unreachable, NOW);
            assert_eq!(word(&db), (Some(-3600), Some(-3600)), "{there:?}");
        }
        // a host long not reached, whose last report is old, is away
        let (db, board) = led(false);
        put(&db, &old);
        patrol(&db.store(), &board, &["h"], NOW);
        assert_eq!(word(&db), (Some(0), Some(0)));
        // but not one that reported just now all the same
        put(&db, &report("h", 0, session("ok", json!(true))));
        patrol(&db.store(), &board, &["h"], NOW);
        assert_eq!(word(&db), (None, Some(0)));
    }

    #[test]
    fn a_codex_and_a_claude_off_the_list_run_too() {
        let told = |report: Value| {
            let row = Row {
                host: "h".into(),
                updated_at: report["collected_at"].as_str().unwrap().into(),
                snapshot: serde_json::from_value(report).unwrap(),
            };
            runs(&[row], "h", "a", NOW, 1800)
        };
        let mut codex = session("busy", json!(false));
        assert_eq!(told(report("h", 0, codex.clone())), Some(false));
        codex[0]["program"] = json!("codex");
        assert_eq!(told(report("h", 0, codex)), Some(true));
        let mut beyond = report("h", 0, json!([]));
        assert_eq!(told(beyond.clone()), Some(false));
        beyond["undesired_sessions"] =
            json!([{"tmux": "a", "pid": 1, "running": true, "flag": "running-not-desired"}]);
        assert_eq!(told(beyond), Some(true));
    }

    #[test]
    fn a_captain_that_came_meanwhile_is_not_judged_by_the_old_one() {
        let (db, board) = led(false);
        put(&db, &report("h", 0, session("missing", json!(false))));
        let http = Between::new(&db, "SET away_since", || {
            db.exec(&format!(
                "UPDATE claudecat_fleet_roles SET host = 'g', session = 'c', updated_at = {NOW}"
            ));
        });
        patrol(&http.store(), &board, &[], NOW);
        assert_eq!(word(&db), (None, None));
    }

    #[test]
    fn what_a_command_could_not_announce_is_posted_once() {
        let (db, board) = led(true);
        assert!(board.posts.borrow().is_empty());
        board.down.set(true);
        assert_eq!(
            patrol(&db.store(), &board, &[], NOW),
            ["tools: 公告失敗：board unreachable；巡檢會補發"]
        );
        board.down.set(false);
        // two patrols at once, then the next round
        let http = Between::new(&db, "SET owed", || {
            patrol(&db.store(), &board, &[], NOW);
        });
        patrol(&http.store(), &board, &[], NOW);
        patrol(&db.store(), &board, &[], NOW + 600);
        assert_eq!(
            *board.posts.borrow(),
            vec![[
                "claude-code",
                "tools",
                "h/a",
                "隊長公告：h/a 出來帶 tools。理由：why"
            ]
            .map(str::to_owned)]
        );
    }

    #[test]
    fn an_older_change_s_announcement_is_not_posted_for_a_later_captain() {
        let (db, board) = led(true);
        // as a build without the column appoints
        db.exec(&format!("UPDATE claudecat_fleet_roles SET host = 'g', session = 'c', basis = 'supervisor', updated_at = {NOW}"));
        patrol(&db.store(), &board, &[], NOW);
        assert!(board.posts.borrow().is_empty());
    }

    #[test]
    fn trouble_is_a_line_and_no_more() {
        let (db, board) = led(true);
        db.exec("INSERT INTO claudecat_fleet_roles (scope, role, state, basis, by, created_at, updated_at) VALUES ('bad', 'captain', 'captain', 'self', 'x', 1, 'soon')");
        let lines = patrol(&db.store(), &board, &[], NOW);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("cannot be read"));
        // the other squad's is posted all the same
        assert_eq!(board.posts.borrow().len(), 1);
        db.set_down(true);
        assert_eq!(patrol(&db.store(), &board, &[], NOW).len(), 1);
        // no time left: nothing is begun
        let (db, board) = led(true);
        round(
            &db.store(),
            &board,
            &|| Supervisor::Present,
            &[],
            &|| 1800,
            NOW,
            &|| true,
        );
        assert!(board.posts.borrow().is_empty());
    }

    #[test]
    fn a_flagship_that_did_not_move_is_moved_by_the_patrol() {
        let (db, board) = led(false);
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET flagship = 0");
        db.exec("UPDATE claudecat_fleet_roles SET owed = replace(owed, '\"flagship\":false', '\"flagship\":true')");
        let posts = board.posts.borrow().len();
        patrol(&db.store(), &board, &[], NOW);
        assert_eq!(
            db.query_strings("SELECT session FROM claudecat_fleet_sessions_v2 WHERE flagship = 1"),
            [[Some("a".to_owned())]]
        );
        assert_eq!(board.posts.borrow().len(), posts, "announced once");
        let row = captain_row(&db.store(), "tools").unwrap().unwrap();
        assert!(!row.owed().unwrap().flagship);
    }

    #[test]
    fn a_fresh_report_that_cannot_tell_makes_nobody_away() {
        let (db, board) = led(false);
        put(&db, &report("h", 60, session(INDETERMINATE, json!(false))));
        patrol(&db.store(), &board, &["h"], NOW);
        let row = captain_row(&db.store(), "tools").unwrap().unwrap();
        assert_eq!((row.away(), row.judged()), (None, None));
    }
}
