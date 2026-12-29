//! What a change of captain still owes (#51), and telling the squad and the supervisor of it.
//! It is kept on the captain's row, so that whoever finds something still owed there -- the same
//! command run again, or the patrol -- does that and nothing twice.

use super::{captain_row, opt_text, statement, RoleRow, ROLE_CAPTAIN};
use crate::fleet_afk::Supervisor;
use crate::fleet_coordinator::{add_item, CoordinatorItem, ItemStatus, CREATE_COORDINATORS_SQL};
use crate::fleet_sessions::{affected_rows, cell, parse_notify, printable, rows_of, Cell};
use crate::fleet_settings::PATROL_NOTIFY;
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use crate::fleet_wake::Board;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// The board a squad's notices go to where its coordinator row names no backup.
const DEFAULT_BOARD: &str = "claude-code";
/// The `backup` cell of a squad's coordinator row, read here and not through `get_coordinator`,
/// which cannot tell a row that is not there from one it cannot read: a row that is there
/// must not fall back to the default board.
const SELECT_BACKUP_SQL: &str = "SELECT backup FROM claudecat_fleet_coordinators WHERE squad = ?";
const SET_OWED_SQL: &str = "UPDATE claudecat_fleet_roles SET owed = ? WHERE scope = ? AND role = ? AND updated_at = ? AND owed IS ?";

/// Where a notice about a captain is posted, and to whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub board: String,
    pub to: String,
}

/// One change of captain: what was done, and which steps of it are still to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owed {
    /// The `updated_at` of the row it was written with. Another is a later change, by a build
    /// that does not know the column.
    pub at: i64,
    pub action: String,
    pub by: String,
    pub reason: String,
    /// The other captain it concerns, `HOST/SESSION`: the one replaced or ended, or the one given
    /// the place back. The post to the squad names it too.
    pub other: Option<String>,
    /// What the squad is told.
    pub body: String,
    pub flagship: bool,
    pub event: bool,
    pub squad: bool,
    pub supervisor: bool,
}

impl Owed {
    pub(super) fn text(&self) -> String {
        json!(self).to_string()
    }
}

impl RoleRow {
    /// The last change of this row, where this build made it.
    pub fn owed(&self) -> Option<Owed> {
        serde_json::from_str::<Owed>(self.owed.as_deref()?)
            .ok()
            .filter(|o| o.at == self.updated_at)
    }

    /// Whether `other` is this captain by the same change.
    pub(super) fn same_change(&self, other: &RoleRow) -> bool {
        self.host == other.host
            && self.session == other.session
            && self.basis == other.basis
            && self.by == other.by
            && self.updated_at == other.updated_at
    }
}

/// One step of a change.
pub(super) type Step = fn(&mut Owed) -> &mut bool;

/// What marking a step came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Marked {
    Mine,
    /// Another process marked it so before.
    Already,
    /// The row holds another change now, or none.
    Changed,
}

/// Mark one step of `row`'s change as owed or not, against the row as it was read: of two
/// processes that mark the same step, one is told `Mine`.
pub(super) fn mark<H: Http>(
    store: &Store<'_, H>,
    row: &mut RoleRow,
    step: Step,
    still: bool,
) -> Result<Marked, String> {
    loop {
        let Some(mut owed) = row.owed() else {
            return Ok(Marked::Already);
        };
        if *step(&mut owed) == still {
            return Ok(Marked::Already);
        }
        *step(&mut owed) = still;
        let text = owed.text();
        let wrote = store
            .pipeline(vec![statement(
                SET_OWED_SQL,
                vec![
                    text_arg(&text),
                    text_arg(&row.scope),
                    text_arg(ROLE_CAPTAIN),
                    int_arg(row.updated_at),
                    opt_text(row.owed.as_deref()),
                ],
            )])
            .and_then(|results| affected_rows(&results[0]));
        if matches!(wrote, Ok(n) if n > 0) {
            row.owed = Some(text);
            return Ok(Marked::Mine);
        }
        let now = match captain_row(store, &row.scope)? {
            Some(now) if now.same_change(row) => now,
            _ => return Ok(Marked::Changed),
        };
        if let Err(e) = wrote {
            // the answer was lost, or the write was
            if now.owed.as_deref() != Some(&text) {
                return Err(e);
            }
            row.owed = now.owed;
            return Ok(Marked::Mine);
        }
        if now.owed == row.owed {
            return Err(format!(
                "the captain row of squad {} could not be written",
                row.scope
            ));
        }
        // another step was marked meanwhile
        row.owed = now.owed;
    }
}

/// Where a notice to `squad` is posted: the board of its coordinator's backup, else
/// `claude-code`; either way addressed to the squad. A row that is there with a `backup` that
/// is not text, or not `aib:BOARD:TO`, is an `Err`, never the default board.
pub fn squad_notice<H: Http>(store: &Store<'_, H>, squad: &str) -> Result<Notice, String> {
    let results = store.pipeline(vec![
        execute(CREATE_COORDINATORS_SQL),
        statement(SELECT_BACKUP_SQL, vec![text_arg(squad)]),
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

/// Tell the squad, and by name the other captain it concerns.
pub(super) fn tell_squad<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    squad: &str,
    owed: &Owed,
) -> Result<String, String> {
    let mut notice = squad_notice(store, squad)?;
    if let Some((_, session)) = owed.other.as_deref().and_then(|r| r.split_once('/')) {
        // only a name the board can address
        if let Ok((_, to)) = parse_notify(&format!("aib:{}:{squad},{session}", notice.board)) {
            notice.to = to;
        }
    }
    board.post(&notice.board, &notice.to, &owed.by, &owed.body)?;
    Ok(format!(
        "公告：已發到 {}（To: {}）",
        printable(&notice.board),
        printable(&notice.to)
    ))
}

/// Tell the supervisor that a captain they named no longer leads: a post to the patrol's
/// watcher, and an item for their return where they are not known to be there or nobody watches.
pub(super) fn tell_supervisor<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    supervisor: &Supervisor,
    squad: &str,
    owed: &Owed,
) -> Result<String, String> {
    let watcher = store.setting(PATROL_NOTIFY)?;
    let mut told = Vec::new();
    if watcher.is_none() || !matches!(supervisor, Supervisor::Present) {
        let named = owed.other.as_deref().unwrap_or("-");
        // the same item again where a post failed and is tried once more
        add_item(
            store,
            &CoordinatorItem {
                squad: squad.to_owned(),
                source: "role".to_owned(),
                source_ref: format!("{}:{named}", owed.at),
                title: format!("隊長更換告知：{squad} 的 {named} 不再帶隊"),
                owner: "supervisor".to_owned(),
                status: ItemStatus::Received,
                next_step: None,
                due_at: None,
                evidence: Some(owed.body.clone()),
                last_seen_at: owed.at,
                created_at: owed.at,
                updated_at: owed.at,
            },
        )?;
        told.push("已排進監督回來的摘要".to_owned());
    }
    if let Some(watcher) = watcher {
        let (name, to) = parse_notify(&watcher)?;
        board.post(&name, &to, &owed.by, &owed.body)?;
        told.push(format!(
            "已發到 {}（To: {}）",
            printable(&name),
            printable(&to)
        ));
    }
    Ok(format!("告知監督：{}", told.join("；")))
}

/// Post what `row`'s change still owes: each post is taken before it is made, so of a command and
/// a patrol that meet here one posts it, and given back where it fails. A line for each.
pub(super) fn post_owed<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    supervisor: &dyn Fn() -> Supervisor,
    row: &mut RoleRow,
    spent: &dyn Fn() -> bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    let steps: [Step; 2] = [|o| &mut o.squad, |o| &mut o.supervisor];
    for (i, step) in steps.into_iter().enumerate() {
        if spent() {
            break;
        }
        let taken = mark(store, row, step, false);
        let sent = match (taken, row.owed()) {
            (Ok(Marked::Mine), Some(owed)) if i == 0 => tell_squad(store, board, &row.scope, &owed),
            (Ok(Marked::Mine), Some(owed)) => {
                tell_supervisor(store, board, &supervisor(), &row.scope, &owed)
            }
            (Ok(_), _) => continue,
            (Err(e), _) => {
                lines.push(format!("公告還沒發：{}；巡檢會補", printable(&e)));
                continue;
            }
        };
        lines.push(match sent {
            Ok(line) => line,
            Err(e) => {
                let later = match mark(store, row, step, true) {
                    Ok(_) => "巡檢會補發".to_owned(),
                    Err(e) => format!("也記不下來要補發，請自行公告：{}", printable(&e)),
                };
                format!("公告失敗：{}；{later}", printable(&e))
            }
        });
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::ensure_tables;
    use crate::fleet_test_turso::Sqlite;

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
