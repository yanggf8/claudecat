//! Who leads a squad (#51): taking the one row it has, replacing its holder, giving it back and
//! ending it. Every write is held to the row as it was read, so of two at once one stands.

use super::announce::{mark, post_owed, tell_squad, tell_supervisor, Marked, Owed};
use super::{
    captain_row, event_stmt, opt_int, opt_text, statement, Actor, RoleRow, BASIS_ACTING,
    BASIS_SELF, BASIS_SUPERVISOR, ROLE_CAPTAIN, STATE_CAPTAIN,
};
use crate::fleet_afk::Supervisor;
use crate::fleet_coordinator::transfer;
use crate::fleet_sessions::{affected_rows, cell, printable, rows_of, Cell};
use crate::fleet_store::{int_arg, text_arg, Http, Store};
use crate::fleet_wake::Board;
use serde_json::Value;

const SELECT_SESSION_SQUAD_SQL: &str =
    "SELECT squad FROM claudecat_fleet_sessions_v2 WHERE host = ? AND session = ?";
const JOIN_SQUAD_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET squad = ? WHERE host = ? AND session = ? AND squad IS NULL";
const INSERT_SQL: &str = "INSERT INTO claudecat_fleet_roles (host, session, state, basis, quote, by, updated_at, acting_for, owed, scope, role, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
const REPLACE_SQL: &str = "UPDATE claudecat_fleet_roles SET host = ?, session = ?, state = ?, basis = ?, quote = ?, by = ?, updated_at = ?, acting_for = ?, owed = ?, away_since = NULL, judged_at = NULL WHERE ";
const DELETE_SQL: &str = "DELETE FROM claudecat_fleet_roles WHERE ";
/// The row as it was read. `judged_at` and `owed` are left out: they say how the patrol looked and
/// what was announced, not who leads.
const AS_READ: &str = "scope = ? AND role = ? AND host IS ? AND session IS ? AND state = ? AND basis = ? AND quote IS ? AND by = ? AND updated_at = ? AND acting_for IS ? AND away_since IS ?";

/// How long a captain is away before another may take over, and how old the patrol's last word on
/// it may be.
pub const AWAY_SECS: i64 = 30 * 60;

const HAND_BACK: &str = "hand-back";

/// Whether a captain is there, by the patrol's last word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    There,
    /// Away for so many seconds.
    Away(i64),
    CannotTell,
}

pub fn standing(row: &RoleRow, now: i64) -> Standing {
    match (row.judged(), row.away()) {
        (Some(judged), _) if (now - judged).abs() >= AWAY_SECS => Standing::CannotTell,
        (None, _) => Standing::CannotTell,
        (Some(_), None) => Standing::There,
        (Some(_), Some(since)) => Standing::Away(now - since),
    }
}

/// What taking a squad came to.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // one is made per command
pub enum TakeOutcome {
    /// This session leads now; `finish` does the rest of it.
    Taken(RoleRow),
    /// It did before.
    Already(RoleRow),
    /// Another does, and may not be replaced.
    Held(RoleRow, Standing),
    /// Another was quicker: that row.
    Beaten(RoleRow),
}

/// Make `host`/`session` the captain of `squad`: `words` are the reason, or the supervisor's. An
/// agent takes a place nobody holds, or one whose holder is away; the supervisor any. A captain
/// the supervisor named is stood in for, not replaced.
pub fn take<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    host: &str,
    session: &str,
    actor: &Actor,
    words: &str,
    now: i64,
) -> Result<TakeOutcome, String> {
    let named = matches!(actor, Actor::Supervisor { .. });
    // only the supervisor's word outlives another change under it
    for _ in 0..if named { 3 } else { 1 } {
        let held = captain_row(store, squad)?;
        if let Some(row) = &held {
            let same =
                !named || (row.basis == BASIS_SUPERVISOR && row.quote.as_deref() == Some(words));
            if row.is(host, session) && same {
                return Ok(TakeOutcome::Already(row.clone()));
            }
            if !named {
                match standing(row, now) {
                    Standing::Away(secs) if secs >= AWAY_SECS => {}
                    other => return Ok(TakeOutcome::Held(row.clone(), other)),
                }
            }
        }
        let new = successor(held.as_ref(), squad, host, session, actor, words, now);
        if write(store, held.as_ref(), &new)? {
            return Ok(TakeOutcome::Taken(new));
        }
    }
    match captain_row(store, squad)? {
        Some(row) if !named && row.is(host, session) => Ok(TakeOutcome::Already(row)),
        Some(row) => Ok(TakeOutcome::Beaten(row)),
        None => Err(format!(
            "the captain of {squad} was ended meanwhile; nothing was written: run it again"
        )),
    }
}

/// The row that makes `host`/`session` captain after `held`.
fn successor(
    held: Option<&RoleRow>,
    squad: &str,
    host: &str,
    session: &str,
    actor: &Actor,
    words: &str,
    now: i64,
) -> RoleRow {
    let me = format!("{host}/{session}");
    let replaced = held.map(RoleRow::holder).filter(|h| *h != me);
    let name = printable(squad);
    let old = printable(replaced.as_deref().unwrap_or("-"));
    let new = printable(&me);
    let by = actor.by();
    let original = held.and_then(|row| match row.basis.as_str() {
        BASIS_SUPERVISOR => Some(row.holder()),
        _ => row.original().map(str::to_owned),
    });
    let mut row = RoleRow {
        scope: squad.to_owned(),
        role: ROLE_CAPTAIN.to_owned(),
        host: Some(host.to_owned()),
        session: Some(session.to_owned()),
        state: STATE_CAPTAIN.to_owned(),
        basis: BASIS_SELF.to_owned(),
        quote: None,
        by: by.clone(),
        updated_at: now,
        acting_for: None,
        away_since: None,
        judged_at: None,
        owed: None,
    };
    let mut supervisor = false;
    let (action, body) = match (actor, original) {
        (Actor::Supervisor { .. }, _) => {
            row.basis = BASIS_SUPERVISOR.to_owned();
            row.quote = Some(words.to_owned());
            let mut body = format!("隊長公告：監督指定 {new} 為 {name} 的隊長。");
            if replaced.is_some() {
                body.push_str(&format!("{old} 換下，請停止派新工。"));
            }
            ("appoint", body)
        }
        (_, Some(original)) if original == me => {
            row.basis = BASIS_SUPERVISOR.to_owned();
            row.quote = held.and_then(|h| h.quote.clone());
            row.by = "supervisor".to_owned();
            (
                "take-back",
                format!("隊長公告：代理隊長 {old} 不在，{new}（監督指定）收回 {name} 的隊長。理由：{words}"),
            )
        }
        (_, Some(original)) => {
            supervisor = true;
            row.basis = BASIS_ACTING.to_owned();
            row.quote = held.and_then(|h| h.quote.clone());
            let original_name = printable(&original);
            row.acting_for = Some(original);
            (
                "act",
                format!("隊長公告：{old} 不在，由 {new} 代理 {name} 的隊長；監督指定的 {original_name} 回來後交還。理由：{words}"),
            )
        }
        (_, None) if replaced.is_some() => (
            "take",
            format!("隊長公告：原隊長 {old} 不在，由 {new} 接手帶 {name}。理由：{words}"),
        ),
        (_, None) => (
            "take",
            format!("隊長公告：{new} 出來帶 {name}。理由：{words}"),
        ),
    };
    let owed = Owed {
        at: now,
        action: action.to_owned(),
        by,
        reason: words.to_owned(),
        other: replaced,
        body,
        flagship: true,
        event: true,
        squad: true,
        supervisor,
    };
    row.owed = Some(owed.text());
    row
}

/// Write `new` where the squad's row is still `old`: whether it is. A write whose answer did not
/// come is read back before anything is said of it.
fn write<H: Http>(
    store: &Store<'_, H>,
    old: Option<&RoleRow>,
    new: &RoleRow,
) -> Result<bool, String> {
    let mut args = vec![
        opt_text(new.host.as_deref()),
        opt_text(new.session.as_deref()),
        text_arg(&new.state),
        text_arg(&new.basis),
        opt_text(new.quote.as_deref()),
        text_arg(&new.by),
        int_arg(new.updated_at),
        opt_text(new.acting_for.as_deref()),
        opt_text(new.owed.as_deref()),
    ];
    let sql = match old {
        Some(old) => {
            args.extend(as_read(old));
            format!("{REPLACE_SQL}{AS_READ}")
        }
        None => {
            args.extend([
                text_arg(&new.scope),
                text_arg(ROLE_CAPTAIN),
                int_arg(new.updated_at),
            ]);
            INSERT_SQL.to_owned()
        }
    };
    let refused = match store
        .pipeline(vec![statement(&sql, args)])
        .and_then(|results| affected_rows(&results[0]))
    {
        Ok(changed) => return Ok(changed > 0),
        Err(e) => e,
    };
    let now = captain_row(store, &new.scope).map_err(|e| {
        format!("whether it was written cannot be told ({refused}; {e}): ask `fleet whoami` before leading")
    })?;
    match now {
        Some(now) if now.same_change(new) => Ok(true),
        now if now.as_ref() == old => Err(refused),
        _ => Ok(false),
    }
}

/// The arguments of `AS_READ`.
fn as_read(row: &RoleRow) -> Vec<Value> {
    vec![
        text_arg(&row.scope),
        text_arg(ROLE_CAPTAIN),
        opt_text(row.host.as_deref()),
        opt_text(row.session.as_deref()),
        text_arg(&row.state),
        text_arg(&row.basis),
        opt_text(row.quote.as_deref()),
        text_arg(&row.by),
        int_arg(row.updated_at),
        opt_text(row.acting_for.as_deref()),
        opt_int(row.away_since),
    ]
}

/// Do what `row`'s change still owes, in order: the flagship, the event, the announcements. A
/// line for what was announced or went wrong, and whether the flagship is where it should be. No
/// post is begun once `spent`.
pub fn finish<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    supervisor: &dyn Fn() -> Supervisor,
    row: &mut RoleRow,
    now: i64,
    spent: &dyn Fn() -> bool,
) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    let mut whole = true;
    let Some(owed) = row.owed() else {
        return (lines, whole);
    };
    if owed.flagship {
        match seat(store, row, now) {
            Ok(true) => {}
            Ok(false) => {
                lines.push("隊長那一格剛又換人，其餘步驟不做；請再查 fleet whoami".to_owned());
                return (lines, false);
            }
            Err(e) => {
                whole = false;
                lines.push(format!(
                    "旗艦還沒移過去：{}；再執行一次同一個指令，或下一輪巡檢，會補上",
                    printable(&e)
                ));
            }
        }
    }
    if owed.event {
        let wrote = store
            .pipeline(vec![event_stmt(
                &row.scope,
                ROLE_CAPTAIN,
                &owed.action,
                row.host.as_deref(),
                row.session.as_deref(),
                &owed.by,
                Some(&owed.reason),
                owed.at,
            )])
            .and_then(|_| mark(store, row, |o| &mut o.event, false));
        if let Err(e) = wrote {
            lines.push(format!("事件紀錄沒有寫好：{}", printable(&e)));
        }
    }
    lines.extend(post_owed(store, board, supervisor, row, spent));
    (lines, whole)
}

/// Make the captain its squad's flagship. `false`: another leads by now, and has it instead.
fn seat<H: Http>(store: &Store<'_, H>, row: &mut RoleRow, now: i64) -> Result<bool, String> {
    let (Some(host), Some(session)) = (row.host.clone(), row.session.clone()) else {
        return Err("the captain row names no session".to_owned());
    };
    join_squad(store, &row.scope, &host, &session)?;
    transfer(store, &row.scope, &host, &session, now)?;
    if mark(store, row, |o| &mut o.flagship, false)? != Marked::Changed {
        return Ok(true);
    }
    // until who leads is still the one it was given to: that one may be replaced meanwhile too
    let mut given = None;
    while let Some(now_leads) = captain_row(store, &row.scope)? {
        let (Some(host), Some(session)) = (&now_leads.host, &now_leads.session) else {
            break;
        };
        let holder = now_leads.holder();
        if given.as_ref() == Some(&holder) {
            break;
        }
        transfer(store, &row.scope, host, session, now)?;
        given = Some(holder);
    }
    Ok(false)
}

/// What ending a captain came to.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // one is made per command
pub enum EndOutcome {
    /// Nobody leads now; `row` did, and the lines say what was announced.
    Ended(RoleRow, Vec<String>),
    /// The captain the supervisor named leads again: its row, which `finish` is still to see to.
    HandedBack(RoleRow),
    Nobody,
    /// `actor` is not of the squad.
    NotMember,
    /// Only the supervisor may end this one.
    Supervisors(RoleRow),
}

/// End the captain of `squad` for `actor`; `member` says whether an agent sails with the squad. A
/// captain that only stands in hands the place back; any other end leaves nobody, and the flagship
/// where it is.
#[allow(clippy::too_many_arguments)] // the seams and who asks
pub fn end<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    supervisor: &dyn Fn() -> Supervisor,
    squad: &str,
    actor: &Actor,
    words: &str,
    member: bool,
    now: i64,
) -> Result<EndOutcome, String> {
    let Some(row) = captain_row(store, squad)? else {
        return Ok(EndOutcome::Nobody);
    };
    let changed =
        || format!("the captain of {squad} changed meanwhile; nothing was ended: look at it again");
    let by = actor.by();
    let named = row.basis == BASIS_SUPERVISOR || row.original().is_some();
    if let Actor::Agent { host, session } = actor {
        if row.is(host, session) {
            if let Some((h, s)) = row.original().and_then(|o| o.split_once('/')) {
                let new = handed_back(&row, (h, s), &by, words, now);
                return if write(store, Some(&row), &new)? {
                    Ok(EndOutcome::HandedBack(new))
                } else {
                    Err(changed())
                };
            }
        } else {
            // the same command again: what it left undone
            if row.owed().is_some_and(|o| {
                o.action == HAND_BACK && o.by == by && (o.flagship || o.event || o.squad)
            }) {
                return Ok(EndOutcome::HandedBack(row));
            }
            if !member {
                return Ok(EndOutcome::NotMember);
            }
            if named {
                return Ok(EndOutcome::Supervisors(row));
            }
        }
    }
    if !delete(store, &row)? {
        return Err(changed());
    }
    let captain = row.holder();
    let owed = Owed {
        at: now,
        action: "end".to_owned(),
        by: by.clone(),
        reason: words.to_owned(),
        body: format!(
            "隊長公告：{} 不再帶 {}（{} 結束）。現在沒有人在帶。理由：{}",
            printable(&captain),
            printable(squad),
            printable(&by),
            words
        ),
        other: Some(captain),
        flagship: false,
        event: true,
        squad: true,
        // a captain the supervisor named that gives up by itself
        supervisor: named && matches!(actor, Actor::Agent { .. }),
    };
    let mut lines = Vec::new();
    if let Err(e) = store.pipeline(vec![event_stmt(
        squad,
        ROLE_CAPTAIN,
        &owed.action,
        row.host.as_deref(),
        row.session.as_deref(),
        &by,
        Some(&owed.reason),
        now,
    )]) {
        lines.push(format!("事件紀錄沒有寫好：{}", printable(&e)));
    }
    // no row is left for the patrol to find these on
    let mut said = vec![tell_squad(store, board, squad, &owed)];
    if owed.supervisor {
        said.push(tell_supervisor(store, board, &supervisor(), squad, &owed));
    }
    lines.extend(
        said.into_iter()
            .map(|s| s.unwrap_or_else(|e| format!("公告失敗，請自行告知：{}", printable(&e)))),
    );
    Ok(EndOutcome::Ended(row, lines))
}

/// The row of the captain the supervisor named, given back by the one that stood in.
fn handed_back(
    acting: &RoleRow,
    (host, session): (&str, &str),
    by: &str,
    words: &str,
    now: i64,
) -> RoleRow {
    let owed = Owed {
        at: now,
        action: HAND_BACK.to_owned(),
        body: format!(
            "隊長公告：代理隊長 {} 把 {} 的隊長交還 {}（監督指定）。交接：{}",
            printable(by),
            printable(&acting.scope),
            printable(&format!("{host}/{session}")),
            words
        ),
        by: by.to_owned(),
        reason: words.to_owned(),
        other: Some(format!("{host}/{session}")),
        flagship: true,
        event: true,
        squad: true,
        supervisor: false,
    };
    RoleRow {
        host: Some(host.to_owned()),
        session: Some(session.to_owned()),
        basis: BASIS_SUPERVISOR.to_owned(),
        by: "supervisor".to_owned(),
        updated_at: now,
        acting_for: None,
        away_since: None,
        judged_at: None,
        owed: Some(owed.text()),
        ..acting.clone()
    }
}

/// Delete the row as it was read: whether it is gone by this. A lost answer is read back.
fn delete<H: Http>(store: &Store<'_, H>, row: &RoleRow) -> Result<bool, String> {
    match store
        .pipeline(vec![statement(
            &format!("{DELETE_SQL}{AS_READ}"),
            as_read(row),
        )])
        .and_then(|results| affected_rows(&results[0]))
    {
        Ok(gone) => Ok(gone > 0),
        Err(e) => match captain_row(store, &row.scope)? {
            None => Ok(true),
            Some(now) if now.same_change(row) => Err(e),
            Some(_) => Ok(false),
        },
    }
}

/// Put the session row in `squad` where it is in none; an error unless it is in `squad` after.
fn join_squad<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    host: &str,
    session: &str,
) -> Result<(), String> {
    let results = store.pipeline(vec![
        statement(
            JOIN_SQUAD_SQL,
            vec![text_arg(squad), text_arg(host), text_arg(session)],
        ),
        statement(
            SELECT_SESSION_SQUAD_SQL,
            vec![text_arg(host), text_arg(session)],
        ),
    ])?;
    match rows_of(&results[1]).first().map(|row| cell(row, 0)) {
        Some(Cell::Text(mine)) if mine == squad => Ok(()),
        _ => Err(format!(
            "the session row of {host}/{session} is not in squad {squad}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::ensure_tables;
    use crate::fleet_roles::testing::{Between, FakeBoard};
    use crate::fleet_test_turso::Sqlite;

    const WORDS: &str = "you lead";

    /// `h/a`, `h/b` and `g/c` sail in tools.
    fn db() -> Sqlite {
        let db = Sqlite::new();
        db.store().sessions_ready().unwrap();
        ensure_tables(&db.store()).unwrap();
        for (host, session) in [("h", "a"), ("h", "b"), ("g", "c")] {
            db.exec(&format!("INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad) VALUES ('{host}', '{session}', '/d', 'n', 't', 'tools')"));
        }
        db
    }

    fn actor(owner: &str) -> Actor {
        let (host, session) = owner.split_once('/').unwrap();
        Actor::Agent {
            host: host.into(),
            session: session.into(),
        }
    }

    fn supervisor() -> Actor {
        Actor::Supervisor {
            quote: WORDS.into(),
        }
    }

    fn present() -> Supervisor {
        Supervisor::Present
    }

    fn unknown() -> Supervisor {
        Supervisor::Unknown {
            reason: "cort not found".into(),
        }
    }

    /// The whole of a take: what it came to and the lines.
    fn take_on<H: Http>(
        store: &Store<'_, H>,
        board: &FakeBoard,
        owner: &str,
        by: &Actor,
        now: i64,
    ) -> Result<(TakeOutcome, Vec<String>), String> {
        let (host, session) = owner.split_once('/').unwrap();
        let words = match by {
            Actor::Supervisor { quote } => quote.clone(),
            Actor::Agent { .. } => "why".to_owned(),
        };
        let outcome = take(store, "tools", host, session, by, &words, now)?;
        let lines = match &outcome {
            TakeOutcome::Taken(row) | TakeOutcome::Already(row) => {
                finish(store, board, &unknown, &mut row.clone(), now, &|| false).0
            }
            _ => Vec::new(),
        };
        Ok((outcome, lines))
    }

    fn agent_takes(db: &Sqlite, board: &FakeBoard, owner: &str, now: i64) -> TakeOutcome {
        take_on(&db.store(), board, owner, &actor(owner), now)
            .unwrap()
            .0
    }

    fn named(db: &Sqlite, board: &FakeBoard, owner: &str, now: i64) -> TakeOutcome {
        take_on(&db.store(), board, owner, &supervisor(), now)
            .unwrap()
            .0
    }

    fn end_by(db: &Sqlite, board: &FakeBoard, who: &Actor, now: i64) -> Result<EndOutcome, String> {
        end(&db.store(), board, &present, "tools", who, "why", true, now)
    }

    /// The patrol found whoever leads away since `since`, and still so at `at`.
    fn away(db: &Sqlite, since: i64, at: i64) {
        db.exec(&format!(
            "UPDATE claudecat_fleet_roles SET away_since = {since}, judged_at = {at}"
        ));
    }

    fn led(db: &Sqlite) -> Option<RoleRow> {
        captain_row(&db.store(), "tools").unwrap()
    }

    /// Who leads, on what basis, for whom.
    fn lead(db: &Sqlite) -> Option<(String, String, Option<String>)> {
        led(db).map(|r| (r.holder(), r.basis.clone(), r.original().map(str::to_owned)))
    }

    fn is(
        holder: &str,
        basis: &str,
        original: Option<&str>,
    ) -> Option<(String, String, Option<String>)> {
        Some((
            holder.to_owned(),
            basis.to_owned(),
            original.map(str::to_owned),
        ))
    }

    fn flagship(db: &Sqlite) -> Vec<String> {
        db.query_strings(
            "SELECT host || '/' || session FROM claudecat_fleet_sessions_v2 WHERE flagship = 1",
        )
        .into_iter()
        .map(|mut row| row.remove(0).unwrap())
        .collect()
    }

    fn actions(db: &Sqlite) -> Vec<String> {
        db.query_strings("SELECT action || ' ' || host || '/' || session || ' by ' || by FROM claudecat_fleet_role_events ORDER BY id")
            .into_iter()
            .map(|mut row| row.remove(0).unwrap())
            .collect()
    }

    fn posts(board: &FakeBoard) -> usize {
        board.posts.borrow().len()
    }

    /// `h/a` named by the supervisor at 100, gone since 200, `h/b` acting from 2000.
    fn acting() -> (Sqlite, FakeBoard) {
        let (db, board) = (db(), FakeBoard::default());
        named(&db, &board, "h/a", 100);
        away(&db, 200, 2000);
        assert!(matches!(
            agent_takes(&db, &board, "h/b", 2000),
            TakeOutcome::Taken(_)
        ));
        board.posts.borrow_mut().clear();
        (db, board)
    }

    #[test]
    fn a_place_nobody_holds_goes_to_who_asks() {
        let (db, board) = (db(), FakeBoard::default());
        assert!(matches!(
            agent_takes(&db, &board, "h/a", 100),
            TakeOutcome::Taken(_)
        ));
        assert_eq!(lead(&db), is("h/a", "self", None));
        assert_eq!(flagship(&db), ["h/a"]);
        assert_eq!(actions(&db), ["take h/a by h/a"]);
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
        // again: nothing twice
        assert!(matches!(
            agent_takes(&db, &board, "h/a", 101),
            TakeOutcome::Already(_)
        ));
        assert_eq!((posts(&board), actions(&db).len()), (1, 1));
    }

    #[test]
    fn of_two_at_once_one_leads_and_one_is_told() {
        let (db, first, second) = (db(), FakeBoard::default(), FakeBoard::default());
        // `h/b` read an empty place, and `h/a` has it before `h/b` writes
        let http = Between::new(&db, "INSERT INTO claudecat_fleet_roles ", || {
            agent_takes(&db, &first, "h/a", 100);
        });
        let (outcome, _) = take_on(&http.store(), &second, "h/b", &actor("h/b"), 100).unwrap();
        assert!(
            matches!(&outcome, TakeOutcome::Beaten(row) if row.holder() == "h/a"),
            "{outcome:?}"
        );
        assert_eq!(lead(&db), is("h/a", "self", None));
        assert_eq!((posts(&first), posts(&second)), (1, 0));
        assert_eq!(flagship(&db), ["h/a"]);
        assert_eq!(actions(&db).len(), 1);
    }

    #[test]
    fn of_two_members_that_take_over_one_does() {
        for by_supervisor in [false, true] {
            let (db, first, second) = (db(), FakeBoard::default(), FakeBoard::default());
            if by_supervisor {
                named(&db, &FakeBoard::default(), "h/a", 100);
            } else {
                agent_takes(&db, &FakeBoard::default(), "h/a", 100);
            }
            away(&db, 200, 2000);
            let http = Between::new(&db, "UPDATE claudecat_fleet_roles SET host", || {
                agent_takes(&db, &first, "h/b", 2000);
            });
            let (outcome, _) = take_on(&http.store(), &second, "g/c", &actor("g/c"), 2000).unwrap();
            assert!(
                matches!(&outcome, TakeOutcome::Beaten(row) if row.holder() == "h/b"),
                "{outcome:?}"
            );
            let squads = first
                .posts
                .borrow()
                .iter()
                .filter(|p| p[1].starts_with("tools"))
                .count();
            assert_eq!((squads, posts(&second)), (1, 0));
            assert_eq!(flagship(&db), ["h/b"]);
        }
    }

    #[test]
    fn a_captain_that_comes_back_before_the_write_keeps_the_place() {
        let (db, board) = (db(), FakeBoard::default());
        agent_takes(&db, &board, "h/a", 100);
        away(&db, 200, 2000);
        let http = Between::new(&db, "UPDATE claudecat_fleet_roles SET host", || {
            db.exec("UPDATE claudecat_fleet_roles SET away_since = NULL, judged_at = 2001");
        });
        let (outcome, _) = take_on(&http.store(), &board, "h/b", &actor("h/b"), 2001).unwrap();
        assert!(matches!(outcome, TakeOutcome::Beaten(_)), "{outcome:?}");
        assert_eq!(lead(&db), is("h/a", "self", None));
        // a patrol that only looked again is no change
        away(&db, 200, 2000);
        let http = Between::new(&db, "UPDATE claudecat_fleet_roles SET host", || {
            db.exec("UPDATE claudecat_fleet_roles SET judged_at = 2002");
        });
        let (outcome, _) = take_on(&http.store(), &board, "h/b", &actor("h/b"), 2002).unwrap();
        assert!(matches!(outcome, TakeOutcome::Taken(_)), "{outcome:?}");
    }

    #[test]
    fn a_captain_is_replaced_only_after_30_minutes_and_on_fresh_word() {
        let (db, board) = (db(), FakeBoard::default());
        agent_takes(&db, &board, "h/a", 100);
        let held = |now| match agent_takes(&db, &board, "h/b", now) {
            TakeOutcome::Held(_, standing) => standing,
            other => panic!("{other:?}"),
        };
        // never judged, however long it leads
        assert_eq!(held(100_000), Standing::CannotTell);
        // there, though idle
        db.exec("UPDATE claudecat_fleet_roles SET judged_at = 100000");
        assert_eq!(held(100_000), Standing::There);
        away(&db, 200, 1999);
        assert_eq!(held(1999), Standing::Away(1799));
        assert_eq!(held(1999 + 1800), Standing::CannotTell);
        assert_eq!(posts(&board), 1);
        assert!(matches!(
            agent_takes(&db, &board, "h/b", 2000),
            TakeOutcome::Taken(_)
        ));
        assert_eq!(lead(&db), is("h/b", "self", None));
        let said = board.posts.borrow()[1].clone();
        assert_eq!(said[1], "tools,a");
        assert_eq!(
            said[3],
            "隊長公告：原隊長 h/a 不在，由 h/b 接手帶 tools。理由：why"
        );
        // the new one is not away by the old one's word
        assert_eq!(led(&db).unwrap().away_since, None);
        // the old one is a member when it is back
        assert!(matches!(
            agent_takes(&db, &board, "h/a", 2001),
            TakeOutcome::Held(_, Standing::CannotTell)
        ));
        // and does not get the place from a hand-back
        assert!(matches!(
            end_by(&db, &board, &actor("h/b"), 2002),
            Ok(EndOutcome::Ended(..))
        ));
        assert_eq!(lead(&db), None);
    }

    #[test]
    fn who_takes_over_from_a_named_captain_acts_for_it_and_the_supervisor_hears() {
        let (db, board) = (db(), FakeBoard::default());
        named(&db, &board, "h/a", 100);
        db.store()
            .set_setting("patrol_notify", "aib:ops:boss", "h")
            .unwrap();
        away(&db, 200, 2000);
        agent_takes(&db, &board, "h/b", 2000);
        assert_eq!(lead(&db), is("h/b", "acting", Some("h/a")));
        assert_eq!(led(&db).unwrap().quote.as_deref(), Some(WORDS));
        assert_eq!(flagship(&db), ["h/b"]);
        let body =
            "隊長公告：h/a 不在，由 h/b 代理 tools 的隊長；監督指定的 h/a 回來後交還。理由：why";
        assert_eq!(
            board.posts.borrow()[1..],
            [
                ["claude-code", "tools,a", "h/b", body].map(str::to_owned),
                ["ops", "boss", "h/b", body].map(str::to_owned),
            ]
        );
        let items = "SELECT squad, source, source_ref, owner, status, evidence FROM claudecat_fleet_coordinator_items";
        assert_eq!(
            db.query_strings(items),
            vec![
                ["tools", "role", "2000:h/a", "supervisor", "received", body]
                    .map(|s| Some(s.to_owned()))
                    .to_vec()
            ]
        );
        // the next one acts for the same captain
        away(&db, 2100, 4000);
        agent_takes(&db, &board, "g/c", 4000);
        assert_eq!(lead(&db), is("g/c", "acting", Some("h/a")));
        assert_eq!(posts(&board), 5);
    }

    #[test]
    fn an_acting_captain_hands_the_place_back() {
        let (db, board) = acting();
        // until then the original waits
        db.exec("UPDATE claudecat_fleet_roles SET judged_at = 2100");
        assert!(matches!(
            agent_takes(&db, &board, "h/a", 2100),
            TakeOutcome::Held(_, Standing::There)
        ));
        let Ok(EndOutcome::HandedBack(row)) = end_by(&db, &board, &actor("h/b"), 2200) else {
            panic!("not handed back");
        };
        let (lines, whole) = finish(
            &db.store(),
            &board,
            &present,
            &mut row.clone(),
            2200,
            &|| false,
        );
        assert!(whole, "{lines:?}");
        assert_eq!(lead(&db), is("h/a", "supervisor", None));
        assert_eq!(led(&db).unwrap().quote.as_deref(), Some(WORDS));
        assert_eq!(flagship(&db), ["h/a"]);
        assert_eq!(actions(&db)[2], "hand-back h/a by h/b");
        assert_eq!(
            *board.posts.borrow(),
            vec![[
                "claude-code",
                "tools,a",
                "h/b",
                "隊長公告：代理隊長 h/b 把 tools 的隊長交還 h/a（監督指定）。交接：why"
            ]
            .map(str::to_owned)]
        );
        // a member again, which may not end a captain the supervisor named
        assert!(matches!(
            end_by(&db, &board, &actor("h/b"), 2300),
            Ok(EndOutcome::Supervisors(_))
        ));
        assert_eq!(posts(&board), 1);
    }

    #[test]
    fn a_hand_back_left_half_done_is_completed_by_the_same_command() {
        let (db, board) = acting();
        db.exec("CREATE TRIGGER t BEFORE UPDATE OF flagship ON claudecat_fleet_sessions_v2 BEGIN SELECT RAISE(ABORT, 'boom'); END");
        for whole in [false, true] {
            let Ok(EndOutcome::HandedBack(mut row)) = end_by(&db, &board, &actor("h/b"), 2200)
            else {
                panic!("not handed back");
            };
            let done = finish(&db.store(), &board, &present, &mut row, 2200, &|| false);
            assert_eq!(done.1, whole, "{done:?}");
            assert_eq!(posts(&board), 1);
            if !whole {
                db.exec("DROP TRIGGER t");
            }
        }
        assert_eq!(flagship(&db), ["h/a"]);
        assert_eq!(actions(&db).len(), 3);
    }

    #[test]
    fn the_original_takes_the_place_back_where_the_acting_one_is_away() {
        let (db, board) = acting();
        away(&db, 2100, 4000);
        assert!(matches!(
            agent_takes(&db, &board, "h/a", 4000),
            TakeOutcome::Taken(_)
        ));
        assert_eq!(lead(&db), is("h/a", "supervisor", None));
        assert_eq!(led(&db).unwrap().quote.as_deref(), Some(WORDS));
        assert_eq!(flagship(&db), ["h/a"]);
        assert_eq!(posts(&board), 1);
    }

    #[test]
    fn the_supervisor_names_another_and_the_original_is_out() {
        let (db, board) = acting();
        named(&db, &board, "g/c", 2200);
        assert_eq!(lead(&db), is("g/c", "supervisor", None));
        assert_eq!(flagship(&db), ["g/c"]);
        assert_eq!(
            *board.posts.borrow(),
            vec![[
                "claude-code",
                "tools,b",
                "supervisor",
                "隊長公告：監督指定 g/c 為 tools 的隊長。h/b 換下，請停止派新工。"
            ]
            .map(str::to_owned)]
        );
        // the one that acted has nothing to hand back any more
        assert!(matches!(
            end_by(&db, &board, &actor("h/b"), 2300),
            Ok(EndOutcome::Supervisors(_))
        ));
        assert_eq!(lead(&db), is("g/c", "supervisor", None));
    }

    #[test]
    fn a_hand_back_does_not_undo_what_the_supervisor_named_meanwhile() {
        let (db, board) = acting();
        let http = Between::new(&db, "UPDATE claudecat_fleet_roles SET host", || {
            named(&db, &FakeBoard::default(), "g/c", 2200);
        });
        let out = end(
            &http.store(),
            &board,
            &present,
            "tools",
            &actor("h/b"),
            "why",
            true,
            2200,
        );
        assert!(out.unwrap_err().contains("changed meanwhile"));
        assert_eq!(lead(&db), is("g/c", "supervisor", None));
        assert_eq!(posts(&board), 0);
    }

    #[test]
    fn the_supervisor_s_word_outlives_a_take_at_the_same_moment() {
        let (db, board) = (db(), FakeBoard::default());
        let http = Between::new(&db, "INSERT INTO claudecat_fleet_roles ", || {
            agent_takes(&db, &FakeBoard::default(), "h/b", 100);
        });
        let (outcome, _) = take_on(&http.store(), &board, "h/a", &supervisor(), 100).unwrap();
        assert!(matches!(outcome, TakeOutcome::Taken(_)), "{outcome:?}");
        assert_eq!(lead(&db), is("h/a", "supervisor", None));
        // and `h/b`, which it was taken from, is told by name
        assert_eq!(board.posts.borrow()[0][1], "tools,b");
    }

    #[test]
    fn the_flagship_ends_with_who_leads() {
        // the supervisor names `g/c` while `h/a` is still moving the flagship to itself
        let (db, board) = (db(), FakeBoard::default());
        let http = Between::new(&db, "SET flagship = 1", || {
            named(&db, &FakeBoard::default(), "g/c", 101);
        });
        let (_, lines) = take_on(&http.store(), &board, "h/a", &actor("h/a"), 100).unwrap();
        assert!(lines[0].contains("剛又換人"), "{lines:?}");
        assert_eq!(lead(&db), is("g/c", "supervisor", None));
        assert_eq!(flagship(&db), ["g/c"]);
        assert_eq!(posts(&board), 0);
    }

    #[test]
    fn the_flagship_follows_who_leads_through_a_second_change() {
        // `h/b` takes the place of `g/c` just as the flagship is handed on to that
        let (db, board) = (db(), FakeBoard::default());
        let http = Between::new(&db, "SET flagship = 1", || {
            named(&db, &FakeBoard::default(), "g/c", 101);
            db.exec("CREATE TRIGGER t AFTER UPDATE OF flagship ON claudecat_fleet_sessions_v2 WHEN NEW.session = 'c' AND NEW.flagship = 1 BEGIN UPDATE claudecat_fleet_roles SET host = 'h', session = 'b', updated_at = 102; END");
        });
        take_on(&http.store(), &board, "h/a", &actor("h/a"), 100).unwrap();
        assert_eq!(flagship(&db), ["h/b"]);
    }

    #[test]
    fn a_lost_answer_is_read_back() {
        let (db, board) = (db(), FakeBoard::default());
        let http = Between::losing(&db, "INSERT INTO claudecat_fleet_roles ");
        let (outcome, _) = take_on(&http.store(), &board, "h/a", &actor("h/a"), 100).unwrap();
        assert!(matches!(outcome, TakeOutcome::Taken(_)), "{outcome:?}");
        assert_eq!(posts(&board), 1);
        // the answer of an end, too
        let http = Between::losing(&db, "DELETE FROM claudecat_fleet_roles");
        let ended = end(
            &http.store(),
            &board,
            &present,
            "tools",
            &actor("h/a"),
            "why",
            true,
            200,
        );
        assert!(matches!(ended, Ok(EndOutcome::Ended(..))), "{ended:?}");
        assert_eq!(posts(&board), 2);
        // of the mark before a post
        let http = Between::losing(&db, "SET owed = ");
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET flagship = 0");
        take_on(&http.store(), &board, "h/a", &actor("h/a"), 300).unwrap();
        assert_eq!((posts(&board), flagship(&db)), (3, vec!["h/a".to_owned()]));
    }

    #[test]
    fn a_write_that_cannot_be_read_back_claims_nothing() {
        let (db, board) = (db(), FakeBoard::default());
        // the database goes away with the write
        let http = Between::new(&db, "INSERT INTO claudecat_fleet_roles ", || {
            db.set_down(true);
        });
        let out = take_on(&http.store(), &board, "h/a", &actor("h/a"), 100);
        assert!(out.unwrap_err().contains("cannot be told"));
        db.set_down(false);
        assert_eq!((lead(&db), posts(&board)), (None, 0));
        // and an unreadable row is no empty place
        agent_takes(&db, &board, "h/a", 100);
        db.exec("UPDATE claudecat_fleet_roles SET judged_at = 'soon'");
        for by in [actor("h/b"), supervisor()] {
            assert!(take_on(&db.store(), &board, "h/b", &by, 200)
                .unwrap_err()
                .contains("cannot be read"));
        }
    }

    #[test]
    fn a_refused_write_is_an_error() {
        let (db, board) = (db(), FakeBoard::default());
        db.exec("CREATE TRIGGER t BEFORE INSERT ON claudecat_fleet_roles BEGIN SELECT RAISE(ABORT, 'boom'); END");
        let out = take_on(&db.store(), &board, "h/a", &actor("h/a"), 100);
        assert!(out.unwrap_err().contains("boom"));
        assert_eq!((posts(&board), actions(&db).len()), (0, 0));
    }

    #[test]
    fn a_member_ends_a_captain_that_came_forward_and_no_other() {
        let (db, board) = (db(), FakeBoard::default());
        agent_takes(&db, &board, "h/a", 100);
        let Ok(EndOutcome::Ended(row, lines)) = end_by(&db, &board, &actor("g/c"), 200) else {
            panic!("not ended");
        };
        assert_eq!(row.holder(), "h/a");
        assert_eq!(lines, ["公告：已發到 claude-code（To: tools,a）"]);
        assert_eq!(lead(&db), None);
        // the flagship stays
        assert_eq!(flagship(&db), ["h/a"]);
        assert_eq!(actions(&db)[1], "end h/a by g/c");
        assert_eq!(
            board.posts.borrow()[1][3],
            "隊長公告：h/a 不再帶 tools（g/c 結束）。現在沒有人在帶。理由：why"
        );
        named(&db, &board, "h/a", 300);
        assert!(matches!(
            end_by(&db, &board, &actor("g/c"), 400),
            Ok(EndOutcome::Supervisors(_))
        ));
        let (db, board) = acting();
        // the original too: it waits for the hand-back
        for member in ["g/c", "h/a"] {
            assert!(matches!(
                end_by(&db, &board, &actor(member), 2100),
                Ok(EndOutcome::Supervisors(_))
            ));
        }
        assert_eq!(lead(&db), is("h/b", "acting", Some("h/a")));
        assert_eq!(posts(&board), 0);
    }

    #[test]
    fn of_two_that_end_a_captain_one_does() {
        let (db, board, other) = (db(), FakeBoard::default(), FakeBoard::default());
        agent_takes(&db, &FakeBoard::default(), "h/a", 100);
        let http = Between::new(&db, "DELETE FROM claudecat_fleet_roles", || {
            end_by(&db, &other, &actor("h/b"), 200).unwrap();
        });
        let out = end(
            &http.store(),
            &board,
            &present,
            "tools",
            &actor("g/c"),
            "why",
            true,
            200,
        );
        assert!(out.unwrap_err().contains("changed meanwhile"));
        assert_eq!((posts(&other), posts(&board)), (1, 0));
    }

    #[test]
    fn the_supervisor_ends_an_acting_captain_and_nobody_leads() {
        let (db, board) = acting();
        assert!(matches!(
            end_by(&db, &board, &supervisor(), 2100),
            Ok(EndOutcome::Ended(..))
        ));
        assert_eq!(lead(&db), None);
        assert!(matches!(
            end_by(&db, &board, &supervisor(), 2200),
            Ok(EndOutcome::Nobody)
        ));
    }

    #[test]
    fn a_named_captain_that_gives_up_tells_the_supervisor() {
        let (db, board) = (db(), FakeBoard::default());
        named(&db, &board, "h/a", 100);
        let Ok(EndOutcome::Ended(_, lines)) = end_by(&db, &board, &actor("h/a"), 200) else {
            panic!("not ended");
        };
        // no watcher is set: an item, though the supervisor is there
        assert_eq!(lines[1], "告知監督：已排進監督回來的摘要");
    }

    #[test]
    fn a_failed_post_leaves_the_captain_and_is_owed() {
        let (db, board) = (db(), FakeBoard::default());
        board.down.set(true);
        let (_, lines) = take_on(&db.store(), &board, "h/a", &actor("h/a"), 100).unwrap();
        assert_eq!(lines, ["公告失敗：board unreachable；巡檢會補發"]);
        assert_eq!(lead(&db), is("h/a", "self", None));
        let owed = led(&db).unwrap().owed().unwrap();
        assert!(owed.squad && !owed.flagship && !owed.event);
        // the same command says it, once
        board.down.set(false);
        for _ in 0..2 {
            agent_takes(&db, &board, "h/a", 101);
        }
        assert_eq!((posts(&board), actions(&db).len()), (1, 1));
    }

    #[test]
    fn a_session_in_another_squad_gets_no_flagship_here() {
        let (db, board) = (db(), FakeBoard::default());
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET squad = NULL WHERE session = 'a'");
        let http = Between::new(&db, "UPDATE claudecat_fleet_sessions_v2 SET squad", || {
            db.exec("UPDATE claudecat_fleet_sessions_v2 SET squad = 'bsr' WHERE session = 'a'");
        });
        let (_, lines) = take_on(&http.store(), &board, "h/a", &actor("h/a"), 100).unwrap();
        assert!(lines[0].contains("h/a is not in squad tools"), "{lines:?}");
        assert!(flagship(&db).is_empty());
    }
}
