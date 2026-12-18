//! Objections to a captain (#47): anybody in the squad, or the supervisor, may object; the
//! captain's registration is revoked and the squad is told on the board. Who takes over is not
//! decided here: that is the ordinary registration.

use super::{
    ensure_tables, event_stmt, parse_role_row, Actor, Notice, RoleRow, BASIS_ELECTED,
    BASIS_REGISTERED, BASIS_SUPERVISOR, ROLE_CAPTAIN, SELECT_ROLE_SQL,
};
use crate::fleet_afk::Supervisor;
use crate::fleet_coordinator::{add_item, CoordinatorItem, ItemStatus, CREATE_COORDINATORS_SQL};
use crate::fleet_sessions::{affected_rows, cell, parse_notify, rows_of, Cell};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use crate::fleet_wake::Board;
use serde_json::json;

/// The board a squad's notices go to where its coordinator row names no backup.
const DEFAULT_BOARD: &str = "claude-code";
/// The squad of the objecting agent's own row: whether it sails with the squad it objects in.
const ROW_SQUAD_SQL: &str =
    "SELECT squad FROM claudecat_fleet_sessions_v2 WHERE host = ? AND session = ?";
/// The `backup` cell of a squad's coordinator row, read here and not through `get_coordinator`,
/// which cannot tell a row that is not there from one it cannot read: a row that is there
/// must not fall back to the default board.
const SELECT_BACKUP_SQL: &str = "SELECT backup FROM claudecat_fleet_coordinators WHERE squad = ?";
/// Deletes only the row as it was read: one changed meanwhile (a new appointment, say) stands.
const DELETE_ROLE_SQL: &str = "DELETE FROM claudecat_fleet_roles WHERE scope = ? AND role = ? AND host IS ? AND session IS ? AND basis = ? AND updated_at = ?";

/// What came of an objection.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // one is made per command; the row is handed back as it is
pub enum ObjectOutcome {
    /// The registration is gone. `row` is what it held; `posted` is how the notice went;
    /// `told_on_return` is that an item was opened to tell the supervisor on return.
    Revoked {
        row: RoleRow,
        posted: Result<(), String>,
        told_on_return: bool,
    },
    /// The squad has no captain row.
    NoCaptain,
    /// The one objecting is not of the squad: nothing was done and nothing posted.
    NotMember,
    /// The supervisor appointed this captain and the squad could not be told, so nothing was
    /// changed.
    NotAnnounced(String),
}

/// Where a notice to `squad` is posted: the board of its coordinator's backup, else
/// `claude-code`; either way addressed to the squad. A row that is there with a `backup` that
/// is not text, or not `aib:BOARD:TO`, is an `Err`, never the default board.
pub fn squad_notice<H: Http>(store: &Store<'_, H>, squad: &str) -> Result<Notice, String> {
    let results = store.pipeline(vec![
        execute(CREATE_COORDINATORS_SQL),
        json!({"type": "execute", "stmt": {
            "sql": SELECT_BACKUP_SQL,
            "args": [text_arg(squad)],
        }}),
    ])?;
    let board = match rows_of(&results[1]).first().map(|row| cell(row, 0)) {
        None | Some(Cell::Null) => DEFAULT_BOARD.to_owned(),
        Some(Cell::Text(backup)) => {
            parse_notify(&backup)
                .map_err(|_| format!("the backup of squad {squad} is not aib:BOARD:TO"))?
                .0
        }
        Some(_) => return Err(format!("the backup of squad {squad} cannot be read")),
    };
    Ok(Notice {
        board,
        to: squad.to_owned(),
    })
}

/// Whether `actor` may object in `squad`: an agent needs its own row in the sessions table to
/// say the squad -- SQL NULL is no squad, and a squad cell that cannot be read is an `Err`, not
/// a stranger -- and the supervisor needs nobody's row.
fn sails_with<H: Http>(store: &Store<'_, H>, squad: &str, actor: &Actor) -> Result<bool, String> {
    let Actor::Agent { host, session } = actor else {
        return Ok(true);
    };
    let results = store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": ROW_SQUAD_SQL,
        "args": [text_arg(host), text_arg(session)],
    }})])?;
    let Some(row) = rows_of(&results[0]).first() else {
        return Ok(false);
    };
    match cell(row, 0) {
        Cell::Null => Ok(false),
        Cell::Text(mine) => Ok(mine == squad),
        _ => Err(format!("the squad of {host}/{session} cannot be read")),
    }
}

/// The captain row of `squad`. A row that is there and cannot be read is an `Err`, never
/// "no captain".
fn captain_row<H: Http>(store: &Store<'_, H>, squad: &str) -> Result<Option<RoleRow>, String> {
    let results = store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": SELECT_ROLE_SQL,
        "args": [text_arg(squad), text_arg(ROLE_CAPTAIN)],
    }})])?;
    let Some(row) = rows_of(&results[0]).first() else {
        return Ok(None);
    };
    parse_role_row(&(0..9).map(|i| cell(row, i)).collect::<Vec<_>>())
        .map(Some)
        .ok_or_else(|| format!("the captain row of squad {squad} cannot be read"))
}

fn basis_words(basis: &str) -> &str {
    match basis {
        BASIS_REGISTERED => "登記",
        BASIS_ELECTED => "Agent 選出",
        BASIS_SUPERVISOR => "監督指定",
        other => other,
    }
}

/// Revoke the captain of `squad` on `actor`'s objection and tell the squad.
///
/// An agent objecting must itself be of the squad: its row in the sessions table has to say so,
/// and anything else is `NotMember` -- nothing done, nothing posted. The supervisor objects
/// without a row. A `quote` that is empty is an `Err`: an objection states its reason.
/// `notice` is where to tell the squad, or why that cannot be said, which counts as a failed post.
/// An agent objecting to a captain the supervisor appointed must get the notice out first: where
/// it cannot be posted nothing changes. Everywhere else a failed post does not stop the
/// revocation and is handed back in `posted`. An appointment revoked by an agent while
/// the supervisor is not known to be there also opens a coordinator item, so the supervisor's
/// return summary tells it. The flagship is left as it is.
#[allow(clippy::too_many_arguments)] // the seams and the objection's own words
pub fn object<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    notice: Result<&Notice, &str>,
    supervisor: &Supervisor,
    squad: &str,
    actor: &Actor,
    quote: &str,
    now: i64,
) -> Result<ObjectOutcome, String> {
    if quote.trim().is_empty() {
        return Err("an objection needs its reason: the quote is empty".to_owned());
    }
    ensure_tables(store)?;
    if !sails_with(store, squad, actor)? {
        return Ok(ObjectOutcome::NotMember);
    }
    let Some(row) = captain_row(store, squad)? else {
        return Ok(ObjectOutcome::NoCaptain);
    };
    let by = actor.by();
    let captain = format!(
        "{}/{}",
        row.host.as_deref().unwrap_or("-"),
        row.session.as_deref().unwrap_or("-")
    );
    let body = format!(
        "隊長異議：{by} 對 {squad} 的隊長 {captain}（{}）提出異議，將撤銷隊長登記。理由：{quote}。接手由隊員自行處理。",
        basis_words(&row.basis)
    );
    let against_appointment = row.basis == BASIS_SUPERVISOR && matches!(actor, Actor::Agent { .. });
    let posted = notice
        .map_err(str::to_owned)
        .and_then(|n| board.post(&n.board, &n.to, &by, &body));
    if against_appointment {
        if let Err(e) = &posted {
            return Ok(ObjectOutcome::NotAnnounced(e.clone()));
        }
    }
    let optional = |v: Option<&str>| v.map_or_else(|| json!({"type": "null"}), text_arg);
    let deleted = store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": DELETE_ROLE_SQL,
        "args": [text_arg(squad), text_arg(ROLE_CAPTAIN), optional(row.host.as_deref()),
            optional(row.session.as_deref()), text_arg(&row.basis), int_arg(row.updated_at)],
    }})])?;
    if affected_rows(&deleted[0])? == 0 {
        return Err(format!(
            "the captain of {squad} changed while the objection was made; nothing was revoked: read it again"
        ));
    }
    store.pipeline(vec![event_stmt(
        squad,
        ROLE_CAPTAIN,
        "object",
        row.host.as_deref(),
        row.session.as_deref(),
        &by,
        Some(quote),
        now,
    )])?;
    let told_on_return = against_appointment && !matches!(supervisor, Supervisor::Present);
    if told_on_return {
        add_item(
            store,
            &CoordinatorItem {
                squad: squad.to_owned(),
                source: "role".to_owned(),
                source_ref: format!("{now}:{captain}"),
                title: format!("隊長更換告知：{captain} 因異議撤銷（監督指定）"),
                owner: "supervisor".to_owned(),
                status: ItemStatus::Received,
                next_step: None,
                due_at: None,
                evidence: Some(quote.to_owned()),
                last_seen_at: now,
                created_at: now,
                updated_at: now,
            },
        )
        .map_err(|e| {
            format!("the captain of {squad} is revoked but the item telling the supervisor was not opened: {e}")
        })?;
    }
    Ok(ObjectOutcome::Revoked {
        row,
        posted,
        told_on_return,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_test_turso::Sqlite;
    use crate::fleet_wake::BoardMessage;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FakeBoard {
        down: bool,
        /// (board, to, author, body) of every post tried.
        posts: RefCell<Vec<[String; 4]>>,
    }

    impl Board for FakeBoard {
        fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String> {
            self.posts
                .borrow_mut()
                .push([board, to, author, body].map(str::to_owned));
            if self.down {
                Err("board unreachable".to_owned())
            } else {
                Ok(())
            }
        }

        fn read(&self, _: &str, _: Option<u64>) -> Result<Vec<BoardMessage>, String> {
            unreachable!("an objection reads no board")
        }

        fn pending(&self, _: &str, _: &str) -> Result<Option<u64>, String> {
            unreachable!("an objection reads no board")
        }
    }

    /// A board whose post is when the supervisor appoints someone else: the row changes between
    /// the read and the revocation.
    struct AppointingBoard<'a>(&'a Sqlite);

    impl Board for AppointingBoard<'_> {
        fn post(&self, _: &str, _: &str, _: &str, _: &str) -> Result<(), String> {
            self.0.exec(
                "UPDATE claudecat_fleet_roles SET host = 'mac', session = 'ccmac', updated_at = 99",
            );
            Ok(())
        }

        fn read(&self, _: &str, _: Option<u64>) -> Result<Vec<BoardMessage>, String> {
            unreachable!("an objection reads no board")
        }

        fn pending(&self, _: &str, _: &str) -> Result<Option<u64>, String> {
            unreachable!("an objection reads no board")
        }
    }

    #[test]
    fn object_leaves_a_captain_changed_meanwhile() {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let out = run(&db, &AppointingBoard(&db), &afk(), &agent());
        assert!(out
            .unwrap_err()
            .contains("changed while the objection was made"));
        assert_eq!(roles(&db), 1);
        assert!(events(&db).is_empty());
        assert!(items(&db).is_empty());
    }

    const QUOTE: &str = "not this one";

    fn agent() -> Actor {
        Actor::Agent {
            host: "gpu".into(),
            session: "ccgpu".into(),
        }
    }

    fn afk() -> Supervisor {
        Supervisor::Afk {
            since: "2026-12-18T00:00:00Z".into(),
            until: None,
            note: None,
            maybe_back_at: None,
        }
    }

    /// The objecting agent's row sails with tools, so it may object there.
    fn db_of_member() -> Sqlite {
        let db = Sqlite::new();
        ensure_tables(&db.store()).unwrap();
        db.exec("INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad) VALUES ('gpu', 'ccgpu', '/d', 'ccgpu', 't', 'tools')");
        db
    }

    fn db_with_captain(state: &str, basis: &str) -> Sqlite {
        let db = db_of_member();
        db.exec(&format!("INSERT INTO claudecat_fleet_roles VALUES ('tools', 'captain', 'nuc', 'persona', '{state}', '{basis}', NULL, 'nuc/persona', 10, 20)"));
        db
    }

    fn run(
        db: &Sqlite,
        board: &impl Board,
        supervisor: &Supervisor,
        actor: &Actor,
    ) -> Result<ObjectOutcome, String> {
        let notice = Notice {
            board: "claude-code".into(),
            to: "tools".into(),
        };
        object(
            &db.store(),
            board,
            Ok(&notice),
            supervisor,
            "tools",
            actor,
            QUOTE,
            50,
        )
    }

    fn roles(db: &Sqlite) -> usize {
        db.query_strings("SELECT scope FROM claudecat_fleet_roles")
            .len()
    }

    fn events(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings("SELECT scope, role, action, host, session, by, quote, at FROM claudecat_fleet_role_events")
    }

    fn items(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings("SELECT squad, source, source_ref, title, owner, status, evidence FROM claudecat_fleet_coordinator_items")
    }

    fn told(out: Result<ObjectOutcome, String>) -> (Result<(), String>, bool) {
        match out {
            Ok(ObjectOutcome::Revoked {
                posted,
                told_on_return,
                ..
            }) => (posted, told_on_return),
            other => panic!("not revoked: {other:?}"),
        }
    }

    fn strings(v: &[&str]) -> Vec<Option<String>> {
        v.iter().map(|s| Some((*s).to_owned())).collect()
    }

    #[test]
    fn object_no_captain() {
        let db = db_of_member();
        let board = FakeBoard::default();
        let out = run(&db, &board, &Supervisor::Present, &agent());
        assert_eq!(out, Ok(ObjectOutcome::NoCaptain));
        assert!(board.posts.borrow().is_empty());
        assert!(events(&db).is_empty());
    }

    #[test]
    fn object_by_non_member_is_refused() {
        // the objecting agent's row sails with another squad, not tools
        let db = Sqlite::new();
        ensure_tables(&db.store()).unwrap();
        db.exec("INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad) VALUES ('gpu', 'ccgpu', '/d', 'ccgpu', 't', 'bsr')");
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('tools', 'captain', 'nuc', 'persona', 'captain', 'registered', NULL, 'nuc/persona', 10, 20)");
        let board = FakeBoard::default();
        let out = run(&db, &board, &Supervisor::Present, &agent());
        assert_eq!(out, Ok(ObjectOutcome::NotMember));
        assert!(board.posts.borrow().is_empty());
        assert_eq!(roles(&db), 1);
        assert!(events(&db).is_empty());
        assert!(items(&db).is_empty());
    }

    #[test]
    fn object_revokes_reserve() {
        let db = db_with_captain("reserve", BASIS_REGISTERED);
        let board = FakeBoard::default();
        let out = run(&db, &board, &afk(), &agent());
        let Ok(ObjectOutcome::Revoked {
            row,
            posted: Ok(()),
            told_on_return: false,
        }) = out
        else {
            panic!("{out:?}");
        };
        assert_eq!(row.session.as_deref(), Some("persona"));
        assert_eq!(roles(&db), 0);
        assert_eq!(
            events(&db),
            vec![strings(&[
                "tools",
                "captain",
                "object",
                "nuc",
                "persona",
                "gpu/ccgpu",
                QUOTE,
                "50"
            ])]
        );
        assert_eq!(
            *board.posts.borrow(),
            vec![[
                "claude-code",
                "tools",
                "gpu/ccgpu",
                "隊長異議：gpu/ccgpu 對 tools 的隊長 nuc/persona（登記）提出異議，將撤銷隊長登記。理由：not this one。接手由隊員自行處理。"
            ]
            .map(str::to_owned)]
        );
        assert!(items(&db).is_empty());
    }

    #[test]
    fn object_notice_says_will_revoke() {
        // the notice tells what the objection does before it is done, not what it did
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let board = FakeBoard::default();
        let out = run(&db, &board, &Supervisor::Present, &agent());
        assert_eq!(told(out), (Ok(()), false));
        let body = board.posts.borrow()[0][3].clone();
        assert!(body.contains("將撤銷隊長登記"), "{body}");
        assert!(!body.contains("已撤銷"), "{body}");
    }

    #[test]
    fn object_reserve_board_down_still_revoked() {
        for basis in [BASIS_REGISTERED, BASIS_ELECTED] {
            let db = db_with_captain("captain", basis);
            let board = FakeBoard {
                down: true,
                ..FakeBoard::default()
            };
            let (posted, told_on_return) = told(run(&db, &board, &Supervisor::Present, &agent()));
            assert_eq!(posted, Err("board unreachable".to_owned()));
            assert!(!told_on_return);
            assert_eq!(roles(&db), 0);
        }
    }

    #[test]
    fn object_supervisor_captain_present() {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let board = FakeBoard::default();
        let out = run(&db, &board, &Supervisor::Present, &agent());
        assert_eq!(told(out), (Ok(()), false));
        assert_eq!(board.posts.borrow().len(), 1);
        assert!(board.posts.borrow()[0][3].contains("（監督指定）"));
        assert_eq!(roles(&db), 0);
        assert!(items(&db).is_empty());
    }

    fn run_without_notice(db: &Sqlite, board: &FakeBoard) -> Result<ObjectOutcome, String> {
        object(
            &db.store(),
            board,
            Err("no backup to read"),
            &afk(),
            "tools",
            &agent(),
            QUOTE,
            50,
        )
    }

    #[test]
    fn object_reserve_with_unreadable_notice_still_revoked() {
        let db = db_with_captain("reserve", BASIS_REGISTERED);
        let board = FakeBoard::default();
        let (posted, told_on_return) = told(run_without_notice(&db, &board));
        assert_eq!(posted, Err("no backup to read".to_owned()));
        assert!(!told_on_return);
        assert!(board.posts.borrow().is_empty());
        assert_eq!(roles(&db), 0);
        assert_eq!(events(&db).len(), 1);
    }

    #[test]
    fn object_appointment_with_unreadable_notice_not_announced() {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let board = FakeBoard::default();
        assert_eq!(
            run_without_notice(&db, &board),
            Ok(ObjectOutcome::NotAnnounced("no backup to read".to_owned()))
        );
        assert!(board.posts.borrow().is_empty());
        assert_eq!(roles(&db), 1);
        assert!(events(&db).is_empty());
        assert!(items(&db).is_empty());
    }

    #[test]
    fn object_blank_quote_refused() {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let board = FakeBoard::default();
        let notice = Notice {
            board: "claude-code".into(),
            to: "tools".into(),
        };
        for quote in ["", " \t\n"] {
            let actor = Actor::Supervisor {
                quote: quote.into(),
            };
            let got = object(
                &db.store(),
                &board,
                Ok(&notice),
                &afk(),
                "tools",
                &actor,
                quote,
                50,
            );
            assert!(matches!(&got, Err(e) if e.contains("quote")), "{got:?}");
        }
        assert!(board.posts.borrow().is_empty());
        assert_eq!(roles(&db), 1);
        assert!(events(&db).is_empty());
    }

    #[test]
    fn object_unreadable_member_squad_is_an_error() {
        let db = db_with_captain("captain", BASIS_REGISTERED);
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET squad = x'00'");
        let board = FakeBoard::default();
        let out = run(&db, &board, &Supervisor::Present, &agent());
        assert_eq!(out, Err("the squad of gpu/ccgpu cannot be read".to_owned()));
        assert!(board.posts.borrow().is_empty());
        assert_eq!(roles(&db), 1);
    }

    #[test]
    fn object_supervisor_captain_board_down() {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let board = FakeBoard {
            down: true,
            ..FakeBoard::default()
        };
        let out = run(&db, &board, &afk(), &agent());
        assert_eq!(
            out,
            Ok(ObjectOutcome::NotAnnounced("board unreachable".to_owned()))
        );
        assert_eq!(roles(&db), 1);
        assert!(events(&db).is_empty());
        assert!(items(&db).is_empty());
    }

    fn assert_told_on_return(supervisor: &Supervisor) {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let out = run(&db, &FakeBoard::default(), supervisor, &agent());
        assert_eq!(told(out), (Ok(()), true));
        assert_eq!(roles(&db), 0);
        assert_eq!(
            items(&db),
            vec![strings(&[
                "tools",
                "role",
                "50:nuc/persona",
                "隊長更換告知：nuc/persona 因異議撤銷（監督指定）",
                "supervisor",
                "received",
                QUOTE
            ])]
        );
    }

    #[test]
    fn object_supervisor_captain_afk() {
        assert_told_on_return(&afk());
    }

    #[test]
    fn object_supervisor_captain_unknown() {
        assert_told_on_return(&Supervisor::Unknown {
            reason: "cort not found".into(),
        });
    }

    #[test]
    fn object_by_supervisor() {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        let board = FakeBoard {
            down: true,
            ..FakeBoard::default()
        };
        let actor = Actor::Supervisor {
            quote: QUOTE.into(),
        };
        let (posted, told_on_return) = told(run(&db, &board, &afk(), &actor));
        assert!(posted.is_err());
        assert!(!told_on_return);
        assert_eq!(roles(&db), 0);
        assert!(items(&db).is_empty());
    }

    #[test]
    fn object_unreadable_row_is_not_no_captain() {
        let db = db_with_captain("captain", BASIS_REGISTERED);
        db.exec("UPDATE claudecat_fleet_roles SET updated_at = 'soon'");
        let board = FakeBoard::default();
        let out = run(&db, &board, &Supervisor::Present, &agent());
        assert_eq!(
            out,
            Err("the captain row of squad tools cannot be read".to_owned())
        );
        assert!(board.posts.borrow().is_empty());
        assert_eq!(roles(&db), 1);
    }

    #[test]
    fn object_item_not_opened_says_revoked() {
        let db = db_with_captain("captain", BASIS_SUPERVISOR);
        db.exec("CREATE TRIGGER no_items BEFORE INSERT ON claudecat_fleet_coordinator_items BEGIN SELECT RAISE(ABORT, 'no'); END");
        let out = run(&db, &FakeBoard::default(), &afk(), &agent());
        let e = out.unwrap_err();
        assert!(e.contains("is revoked but the item"), "{e}");
        assert_eq!(roles(&db), 0);
    }

    fn set_backup(db: &Sqlite, backup: &str) {
        ensure_tables(&db.store()).unwrap();
        db.exec(&format!("INSERT INTO claudecat_fleet_coordinators (squad, backup, created_at, updated_at) VALUES ('tools', '{backup}', 1, 1)"));
    }

    #[test]
    fn notice_uses_backup_board() {
        let db = Sqlite::new();
        set_backup(&db, "aib:ops:gpu");
        assert_eq!(
            squad_notice(&db.store(), "tools"),
            Ok(Notice {
                board: "ops".into(),
                to: "tools".into()
            })
        );
    }

    #[test]
    fn notice_defaults_to_claude_code() {
        let db = Sqlite::new();
        assert_eq!(
            squad_notice(&db.store(), "tools"),
            Ok(Notice {
                board: "claude-code".into(),
                to: "tools".into()
            })
        );
    }

    #[test]
    fn notice_refuses_a_bad_backup() {
        let db = Sqlite::new();
        set_backup(&db, "ops");
        assert_eq!(
            squad_notice(&db.store(), "tools"),
            Err("the backup of squad tools is not aib:BOARD:TO".to_owned())
        );
    }

    #[test]
    fn notice_unreadable_backup_is_an_error() {
        // a row that is there with a backup that is not text is an error, not the default board
        let db = Sqlite::new();
        ensure_tables(&db.store()).unwrap();
        db.exec("INSERT INTO claudecat_fleet_coordinators (squad, backup, created_at, updated_at) VALUES ('tools', x'00', 1, 1)");
        assert_eq!(
            squad_notice(&db.store(), "tools"),
            Err("the backup of squad tools cannot be read".to_owned())
        );
    }
}
