//! The coordinator of a squad: who holds it, whether its flagship can be woken, and who is told
//! instead (`backup`). The flagship row of `claudecat_fleet_sessions_v2` stays the fact of who
//! holds a squad; `claudecat_fleet_coordinators` only adds the backup to it.

use crate::fleet_sessions::{cell, rows_of, Cell};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use serde_json::{json, Value};

/// Only `backup` is read and written here; the other columns, and the tables
/// `claudecat_fleet_coordinator_sources` and `claudecat_fleet_coordinator_items`, stay for older builds.
pub const CREATE_COORDINATORS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_coordinators (squad TEXT PRIMARY KEY, runbook_text TEXT, runbook_hash TEXT, runbook_updated_at INTEGER, runbook_updated_by TEXT, backup TEXT, role TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, last_return_event_id TEXT, last_return_at INTEGER, last_return_summary TEXT, last_return_summary_at INTEGER, last_return_status TEXT)";

const SELECT_BACKUP_SQL: &str = "SELECT backup FROM claudecat_fleet_coordinators WHERE squad = ?";
const UPSERT_BACKUP_SQL: &str = "INSERT INTO claudecat_fleet_coordinators (squad, backup, created_at, updated_at) VALUES (?, ?, ?, ?) ON CONFLICT(squad) DO UPDATE SET backup = excluded.backup, updated_at = excluded.updated_at";

fn cell_text(row: &Value, i: usize) -> Option<String> {
    match cell(row, i) {
        Cell::Text(text) => Some(text),
        Cell::Null | Cell::Missing => None,
        _ => None,
    }
}

fn cell_int(row: &Value, i: usize) -> Option<i64> {
    match cell(row, i) {
        Cell::Integer(n) => Some(n),
        Cell::Text(text) => text.parse().ok(),
        _ => None,
    }
}

/// The backup of `squad`, where one is set.
pub fn get_backup<H: Http>(store: &Store<'_, H>, squad: &str) -> Result<Option<String>, String> {
    let results = store.pipeline(vec![
        execute(CREATE_COORDINATORS_SQL),
        json!({"type": "execute", "stmt": {
            "sql": SELECT_BACKUP_SQL, "args": [text_arg(squad)],
        }}),
    ])?;
    Ok(rows_of(&results[1])
        .first()
        .and_then(|row| cell_text(row, 0)))
}

/// Set the backup of `squad`; `None` clears it.
pub fn set_backup<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    backup: Option<&str>,
    now: i64,
) -> Result<(), String> {
    let backup = backup.map_or_else(|| json!({"type": "null"}), text_arg);
    store
        .pipeline(vec![
            execute(CREATE_COORDINATORS_SQL),
            json!({"type": "execute", "stmt": {
                "sql": UPSERT_BACKUP_SQL,
                "args": [text_arg(squad), backup, int_arg(now), int_arg(now)],
            }}),
        ])
        .map(|_| ())
}

/// Whether a wake can be typed into the flagship's pane, from what its row
/// registers against what actually runs in front of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeCapability {
    /// An actual claude or codex: a board wake can be typed into its pane.
    BoardWake,
    /// Something else runs there: notice only, a person wakes it.
    NotifyOnly,
    /// The actual program cannot be told (none runs, a shell is in front, or
    /// the snapshot is too old to stand for now).
    Unknown,
}

impl WakeCapability {
    /// The stable word `--json` carries.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BoardWake => "board-wake",
            Self::NotifyOnly => "notify-only",
            Self::Unknown => "unknown",
        }
    }
}

fn known_program(program: &str) -> bool {
    !program.is_empty() && !crate::fleet_actual::is_shell_comm(program)
}

/// Whether the registered launcher and the actual program are told apart: both
/// known (non-shell) and different, on a fresh enough actual. An unconfirmed
/// actual is never called a mismatch.
pub fn capability_mismatch(launcher: &str, actual: Option<&str>, actual_known_fresh: bool) -> bool {
    actual_known_fresh
        && actual.is_some_and(known_program)
        && known_program(launcher)
        && actual != Some(launcher)
}

/// Wakeable exactly where an actual claude or codex runs (the board wake types
/// into both panes); notice-only where a known other program runs; otherwise
/// unconfirmed. `backup` takes no part in the classification (it names who is
/// told instead, in `describe_capability`).
pub fn wake_capability(
    launcher: &str,
    actual: Option<&str>,
    _backup: Option<&str>,
    actual_known_fresh: bool,
) -> WakeCapability {
    if !actual_known_fresh {
        return WakeCapability::Unknown;
    }
    match actual {
        Some("claude" | "codex") => WakeCapability::BoardWake,
        Some(program) if known_program(program) && known_program(launcher) => {
            WakeCapability::NotifyOnly
        }
        _ => WakeCapability::Unknown,
    }
}

/// The one line `show` prints for a capability, backup included where the wake
/// cannot be typed.
pub fn describe_capability(
    capability: WakeCapability,
    launcher: &str,
    actual: Option<&str>,
    backup: Option<&str>,
    actual_known_fresh: bool,
) -> String {
    let backup = backup.unwrap_or("未設定");
    match capability {
        WakeCapability::BoardWake => {
            if capability_mismatch(launcher, actual, actual_known_fresh) {
                format!(
                    "可喚醒（board wake）；⚠️ 不符：登記 launcher {launcher}、實際程式 {}",
                    actual.unwrap_or("-")
                )
            } else {
                "可喚醒（board wake）".to_owned()
            }
        }
        WakeCapability::NotifyOnly => {
            if capability_mismatch(launcher, actual, actual_known_fresh) {
                format!(
                    "⚠️ 不符：登記 launcher {launcher}、實際程式 {}，僅通知、需人工喚醒，備援 {backup}",
                    actual.unwrap_or("-")
                )
            } else {
                format!("僅通知、需人工喚醒，備援 {backup}")
            }
        }
        WakeCapability::Unknown => {
            if actual_known_fresh {
                "尚無法確認（實際程式未知）".to_owned()
            } else {
                "尚無法確認（snapshot 過舊）".to_owned()
            }
        }
    }
}

/// A squad's flagship as `show` reads it: its sessions row, what its host's
/// snapshot last told of the program in front of its window pane, and whether
/// that snapshot is fresh enough to stand for now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlagshipView {
    pub host: String,
    pub session: String,
    pub launcher: Option<String>,
    pub actual_program: Option<String>,
    pub actual_fresh: bool,
    pub snapshot_age_secs: Option<u64>,
    pub snapshot_at: Option<String>,
    pub notify: Option<String>,
    pub enabled: Option<bool>,
}

/// One squad member beside the flagship, for the no-flagship listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberView {
    pub host: String,
    pub session: String,
    pub enabled: Option<bool>,
}

fn effective_backup<'a>(
    backup: Option<&'a str>,
    flagship: Option<&'a FlagshipView>,
) -> Option<&'a str> {
    backup.or_else(|| flagship.and_then(|f| f.notify.as_deref()))
}

fn member_label(member: &MemberView) -> String {
    let state = match member.enabled {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    format!("{}/{} ({state})", member.host, member.session)
}

/// The text `fleet coordinator show` prints: flagship and wake capability,
/// the flagship host's tools, and the backup.
pub fn render_show(
    squad: &str,
    backup: Option<&str>,
    flagship: Option<&FlagshipView>,
    members: &[MemberView],
    tools: Option<&crate::fleet_tools::Tools>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("squad: {squad}\n"));
    match flagship {
        Some(flagship) => {
            let launcher = flagship.launcher.as_deref().unwrap_or("-");
            let effective = effective_backup(backup, Some(flagship));
            let capability = wake_capability(
                launcher,
                flagship.actual_program.as_deref(),
                effective,
                flagship.actual_fresh,
            );
            let stale_mark = if flagship.actual_fresh { "" } else { "*" };
            out.push_str(&format!("旗艦: {}/{}\n", flagship.host, flagship.session));
            out.push_str(&format!("  登記 launcher: {launcher}\n"));
            out.push_str(&format!(
                "  實際程式: {}{stale_mark}\n",
                flagship.actual_program.as_deref().unwrap_or("未知")
            ));
            if !flagship.actual_fresh {
                if let Some(age) = flagship.snapshot_age_secs {
                    out.push_str(&format!(
                        "  snapshot: {} 前（{}）\n",
                        crate::fleet_view::format_age(age),
                        flagship.snapshot_at.as_deref().unwrap_or("-")
                    ));
                }
            }
            out.push_str(&format!(
                "  喚醒能力: {}\n",
                describe_capability(
                    capability,
                    launcher,
                    flagship.actual_program.as_deref(),
                    effective,
                    flagship.actual_fresh,
                )
            ));
            match tools {
                Some(tools) => {
                    out.push_str("  工具（旗艦主機）:\n");
                    for (name, info) in [
                        ("codex", &tools.codex),
                        ("turso", &tools.turso),
                        ("wrangler", &tools.wrangler),
                    ] {
                        match info {
                            Some(info) => out.push_str(&format!(
                                "    {name}: {} logged_in={}\n",
                                info.version.as_deref().unwrap_or("-"),
                                match info.logged_in {
                                    Some(true) => "true",
                                    Some(false) => "false",
                                    None => "未知",
                                }
                            )),
                            None => out.push_str(&format!("    {name}: 未安裝/未回報\n")),
                        }
                    }
                    if launcher == "codex"
                        && tools.codex.as_ref().and_then(|c| c.logged_in) != Some(true)
                    {
                        out.push_str(
                            "  ⚠️ 旗艦登記 launcher 為 codex，但 codex 登入狀態未確認（未登入或未知）\n",
                        );
                    }
                }
                None => {
                    out.push_str("  工具（旗艦主機）: 無資料（尚無 snapshot）\n");
                    if launcher == "codex" {
                        out.push_str(
                            "  ⚠️ 旗艦登記 launcher 為 codex，但 codex 登入狀態未知（無 snapshot）\n",
                        );
                    }
                }
            }
        }
        None => {
            out.push_str("旗艦: 此隊無旗艦\n");
            if members.is_empty() {
                out.push_str("  隊員: -\n");
            } else {
                for member in members {
                    out.push_str(&format!("  隊員: {}\n", member_label(member)));
                }
            }
        }
    }
    out.push_str(&format!("備援: {}\n", backup.unwrap_or("-")));
    out
}

/// The JSON `fleet coordinator show --json` prints. The script-facing minimum:
/// top-level and per-flagship `wake_capability`/`mismatch` (a flagship absent is
/// `unknown`/`false`). `backup` is the squad's own, a flagship's is what stands in for it.
pub fn render_show_json(
    squad: &str,
    backup: Option<&str>,
    flagship: Option<&FlagshipView>,
    members: &[MemberView],
    tools: Option<&crate::fleet_tools::Tools>,
) -> Value {
    let (capability_word, mismatch) = match flagship {
        Some(flagship) => {
            let launcher = flagship.launcher.as_deref().unwrap_or("");
            (
                wake_capability(
                    launcher,
                    flagship.actual_program.as_deref(),
                    effective_backup(backup, Some(flagship)),
                    flagship.actual_fresh,
                )
                .as_str()
                .to_owned(),
                capability_mismatch(
                    launcher,
                    flagship.actual_program.as_deref(),
                    flagship.actual_fresh,
                ),
            )
        }
        None => ("unknown".to_owned(), false),
    };
    let flagship_json = flagship.map(|flagship| {
        json!({
            "host": flagship.host,
            "session": flagship.session,
            "launcher": flagship.launcher,
            "actual_program": flagship.actual_program,
            "actual_fresh": flagship.actual_fresh,
            "snapshot_at": flagship.snapshot_at,
            "snapshot_age_secs": flagship.snapshot_age_secs,
            "enabled": flagship.enabled,
            "notify": flagship.notify,
            "backup": effective_backup(backup, Some(flagship)),
            "wake_capability": capability_word,
            "mismatch": mismatch,
        })
    });
    json!({
        "squad": squad,
        "wake_capability": capability_word,
        "mismatch": mismatch,
        "flagship": flagship_json,
        "members": members.iter().map(|m| json!({
            "host": m.host, "session": m.session, "enabled": m.enabled,
        })).collect::<Vec<_>>(),
        "backup": backup,
        "tools": tools.map(serde_json::to_value).transpose().ok().flatten()
            .unwrap_or(Value::Null),
    })
}

/// What a handover came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferReport {
    /// The flagship handed over from, where this run changed it.
    pub from: Option<String>,
    /// The new flagship, `host/session`.
    pub to: String,
}

const SELECT_SQUAD_ROWS_SQL: &str = "SELECT host, session, squad, flagship, enabled FROM claudecat_fleet_sessions_v2 WHERE squad = ? ORDER BY host, session";
const CLEAR_FLAGSHIPS_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET flagship = 0 WHERE squad = ? AND flagship = 1 AND NOT (host = ? AND session = ?)";
const SET_FLAGSHIP_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET flagship = 1 WHERE squad = ? AND host = ? AND session = ?";

/// Hand squad `squad` over to the row `to_host`/`to_session`.
///
/// The flagship switch is surgical — two one-column `UPDATE`s (the squad's other
/// flagships cleared, then the target set) — never a whole-row upsert, so no
/// other column of any row moves. The target must be a row of this squad and
/// enabled; otherwise nothing is written. A second run changes nothing.
pub fn transfer<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    to_host: &str,
    to_session: &str,
) -> Result<TransferReport, String> {
    let to = format!("{to_host}/{to_session}");
    let results = store.pipeline(vec![
        execute(crate::fleet_sessions::CREATE_SESSIONS_SQL),
        json!({"type": "execute", "stmt": {
            "sql": SELECT_SQUAD_ROWS_SQL, "args": [text_arg(squad)],
        }}),
    ])?;
    let mut rows: Vec<(String, String, bool, bool)> = Vec::new();
    for row in rows_of(&results[1]) {
        let (Some(host), Some(session)) = (cell_text(row, 0), cell_text(row, 1)) else {
            continue;
        };
        rows.push((
            host,
            session,
            cell_int(row, 3) == Some(1),
            cell_int(row, 4) == Some(1),
        ));
    }
    let target = rows
        .iter()
        .find(|(host, session, _, _)| host == to_host && session == to_session)
        .ok_or_else(|| format!("transfer target {to} is not a row of squad {squad}"))?;
    if !target.3 {
        return Err(format!("transfer target {to} is disabled"));
    }
    let old_flagship = rows
        .iter()
        .find(|(_, _, flagship, _)| *flagship)
        .map(|(host, session, _, _)| format!("{host}/{session}"));
    let clear = json!({"type": "execute", "stmt": {
        "sql": CLEAR_FLAGSHIPS_SQL,
        "args": [text_arg(squad), text_arg(to_host), text_arg(to_session)],
    }});
    let set = json!({"type": "execute", "stmt": {
        "sql": SET_FLAGSHIP_SQL,
        "args": [text_arg(squad), text_arg(to_host), text_arg(to_session)],
    }});
    store.pipeline(vec![clear, set])?;
    Ok(TransferReport {
        from: old_flagship.filter(|old| old != &to),
        to,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_store::{Http, Store};
    use serde_json::{json, Value};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::Duration;

    /// Turso as a queue of replies, one per pipeline call, recording each body.
    struct QueueMock {
        replies: RefCell<VecDeque<Value>>,
        calls: RefCell<Vec<Value>>,
    }

    impl Http for QueueMock {
        fn post(
            &self,
            _url: &str,
            _token: &str,
            body: &str,
            _t: Duration,
        ) -> Result<String, String> {
            self.calls
                .borrow_mut()
                .push(serde_json::from_str(body).unwrap());
            Ok(self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("a reply queued for every pipeline call")
                .to_string())
        }
    }

    fn queue_store(replies: Vec<Value>) -> (Store<'static, QueueMock>, &'static QueueMock) {
        let http: &'static QueueMock = Box::leak(Box::new(QueueMock {
            replies: RefCell::new(replies.into_iter().collect()),
            calls: RefCell::default(),
        }));
        (
            Store {
                config: crate::fleet_store::Config {
                    url: "turso://db.example.io".into(),
                    token: "SECRET-TOKEN".into(),
                },
                http,
                timeout: Duration::from_secs(2),
            },
            http,
        )
    }

    fn reply(results: Vec<Value>) -> Value {
        let mut results = results;
        results.push(json!({"type":"ok","response":{"type":"close"}}));
        json!({"results": results})
    }

    fn ok(rows: Value) -> Value {
        json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows,"affected_row_count":1}}})
    }

    fn text(v: &str) -> Value {
        json!({"type":"text","value":v})
    }

    fn int(v: i64) -> Value {
        json!({"type":"integer","value":v.to_string()})
    }

    fn sqls(call: &Value) -> Vec<String> {
        call["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str().map(str::to_owned))
            .collect()
    }

    #[test]
    fn the_backup_is_set_read_and_cleared_and_no_other_column_moves() {
        let db = crate::fleet_test_turso::Sqlite::new();
        let store = db.store();
        assert_eq!(get_backup(&store, "bsr"), Ok(None));
        // a row an older build wrote, with a column nothing here names
        db.exec("INSERT INTO claudecat_fleet_coordinators (squad, runbook_text, created_at, updated_at) VALUES ('bsr', 'old', 1, 1)");
        set_backup(&store, "bsr", Some("aib:ops:gpu"), 2).unwrap();
        assert_eq!(get_backup(&store, "bsr"), Ok(Some("aib:ops:gpu".into())));
        set_backup(&store, "bsr", None, 3).unwrap();
        assert_eq!(get_backup(&store, "bsr"), Ok(None));
        assert_eq!(
            db.query_strings("SELECT runbook_text, CAST(created_at AS TEXT), CAST(updated_at AS TEXT) FROM claudecat_fleet_coordinators"),
            [["old", "1", "3"].map(|v| Some(v.to_owned())).to_vec()]
        );
        // a squad with no row yet
        set_backup(&store, "tools", Some("aib:ops:mac"), 4).unwrap();
        assert_eq!(get_backup(&store, "tools"), Ok(Some("aib:ops:mac".into())));
    }

    fn flagship(launcher: &str, program: Option<&str>, fresh: bool) -> FlagshipView {
        FlagshipView {
            host: "gpu".into(),
            session: "main".into(),
            launcher: Some(launcher.into()),
            actual_program: program.map(str::to_owned),
            actual_fresh: fresh,
            snapshot_age_secs: Some(60),
            snapshot_at: Some("2026-12-14T00:00:00Z".into()),
            notify: Some("aib:board:gpu".into()),
            enabled: Some(true),
        }
    }

    #[test]
    fn capability_table() {
        let backup = Some("aib:board:gpu");
        assert_eq!(
            wake_capability("claude", Some("claude"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(!capability_mismatch("claude", Some("claude"), true));
        assert_eq!(
            wake_capability("claude", Some("codex"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(capability_mismatch("claude", Some("codex"), true));
        assert_eq!(
            wake_capability("codex", Some("codex"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(!capability_mismatch("codex", Some("codex"), true));
        // the reverse mismatch: registered codex, a claude actually runs
        assert_eq!(
            wake_capability("codex", Some("claude"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(capability_mismatch("codex", Some("claude"), true));
        // any other non-shell program against a known launcher is a mismatch too
        assert_eq!(
            wake_capability("claude", Some("vim"), backup, true),
            WakeCapability::NotifyOnly
        );
        assert!(capability_mismatch("claude", Some("vim"), true));
        // unknown actual, a shell, and a stale actual are all unconfirmed
        for (actual, fresh) in [
            (None, true),
            (Some("zsh"), true),
            (Some("codex"), false),
            (None, false),
        ] {
            assert_eq!(
                wake_capability("claude", actual, backup, fresh),
                WakeCapability::Unknown,
                "{actual:?} fresh={fresh}"
            );
            assert!(
                !capability_mismatch("claude", actual, fresh),
                "an unconfirmed actual is never called a mismatch: {actual:?}"
            );
        }
        // a wakeable mismatch still says so, naming the actual program; a
        // notify-only mismatch line names the backup standing in for the wake
        let line = describe_capability(
            WakeCapability::BoardWake,
            "claude",
            Some("codex"),
            backup,
            true,
        );
        assert!(line.contains("可喚醒"), "{line}");
        assert!(line.contains("不符"), "{line}");
        assert!(line.contains("codex"), "{line}");
        let line = describe_capability(
            WakeCapability::NotifyOnly,
            "claude",
            Some("vim"),
            backup,
            true,
        );
        assert!(line.contains("不符"), "{line}");
        assert!(line.contains("aib:board:gpu"), "{line}");
        assert_eq!(WakeCapability::BoardWake.as_str(), "board-wake");
        assert_eq!(WakeCapability::NotifyOnly.as_str(), "notify-only");
        assert_eq!(WakeCapability::Unknown.as_str(), "unknown");
    }

    #[test]
    fn show_flags_a_stale_actual_as_unconfirmed() {
        let view = flagship("claude", Some("codex"), false);
        let text = render_show("bsr", None, Some(&view), &[], None);
        assert!(text.contains("尚無法確認"), "{text}");
        assert!(text.contains("codex*"), "stale actual marked *: {text}");
        assert!(!text.contains("不符"), "never claimed a mismatch: {text}");
    }

    #[test]
    fn show_says_a_registered_claude_actually_running_codex_is_wakeable_but_mismatched() {
        let view = flagship("claude", Some("codex"), true);
        let text = render_show("bsr", None, Some(&view), &[], None);
        assert!(text.contains("可喚醒（board wake）"), "{text}");
        assert!(
            text.contains("不符"),
            "the registration is still wrong: {text}"
        );
        assert!(text.contains("codex"), "{text}");
        assert!(!text.contains("僅通知"), "no longer notify-only: {text}");
        let matching = flagship("codex", Some("codex"), true);
        let text = render_show("bsr", None, Some(&matching), &[], None);
        assert!(text.contains("可喚醒（board wake）"), "{text}");
        assert!(!text.contains("不符"), "{text}");
    }

    #[test]
    fn show_with_no_flagship_says_so_and_lists_members() {
        let members = vec![MemberView {
            host: "nuc".into(),
            session: "a".into(),
            enabled: Some(true),
        }];
        let text = render_show("bsr", None, None, &members, None);
        assert!(text.contains("此隊無旗艦"), "{text}");
        assert!(text.contains("nuc/a"), "{text}");
        assert!(text.contains("備援: -"), "{text}");
    }

    #[test]
    fn show_with_backup_but_no_flagship() {
        let text = render_show("bsr", Some("aib:board:backup"), None, &[], None);
        assert!(text.contains("此隊無旗艦"), "{text}");
        assert!(text.contains("備援: aib:board:backup"), "{text}");
    }

    #[test]
    fn show_warns_when_the_flagship_launcher_codex_is_not_logged_in() {
        let view = flagship("codex", Some("codex"), true);
        let tools = crate::fleet_tools::Tools {
            codex: Some(crate::fleet_tools::ToolInfo {
                version: Some("codex-cli 1".into()),
                path: None,
                logged_in: Some(false),
                login_expires_at: None,
                login_probe: None,
            }),
            turso: None,
            wrangler: None,
            cort: None,
            agy: None,
            claude: None,
        };
        let text = render_show("bsr", None, Some(&view), &[], Some(&tools));
        assert!(text.contains("codex"), "{text}");
        assert!(text.contains("登入"), "the login warning stands: {text}");
        let logged_in = crate::fleet_tools::Tools {
            codex: Some(crate::fleet_tools::ToolInfo {
                version: Some("codex-cli 1".into()),
                path: None,
                logged_in: Some(true),
                login_expires_at: None,
                login_probe: None,
            }),
            ..tools
        };
        let text = render_show("bsr", None, Some(&view), &[], Some(&logged_in));
        assert!(!text.contains("⚠️"), "logged in: no warning: {text}");
    }

    #[test]
    fn show_json_carries_the_capability_contract() {
        let view = flagship("claude", Some("codex"), true);
        let v = render_show_json("bsr", Some("aib:board:backup"), Some(&view), &[], None);
        assert_eq!(v["squad"], "bsr");
        assert_eq!(v["wake_capability"], "board-wake");
        assert_eq!(v["mismatch"], true);
        assert_eq!(v["flagship"]["wake_capability"], "board-wake");
        assert_eq!(v["flagship"]["actual_program"], "codex");
        assert_eq!(v["flagship"]["launcher"], "claude");
        assert_eq!(v["backup"], "aib:board:backup");
        assert_eq!(v["flagship"]["backup"], "aib:board:backup");
        assert_eq!(
            render_show_json("bsr", None, None, &[], None)["backup"],
            Value::Null
        );
    }

    fn ok_affected(n: u64) -> Value {
        json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[],"affected_row_count":n}}})
    }

    fn squad_row(host: &str, session: &str, flagship: bool, enabled: bool) -> Value {
        json!([
            text(host),
            text(session),
            text("bsr"),
            int(i64::from(u8::from(flagship))),
            int(i64::from(u8::from(enabled)))
        ])
    }

    #[test]
    fn transfer_swaps_the_flagship() {
        let (store, http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([
                    squad_row("gpu", "main", true, true),
                    squad_row("nuc", "alt", false, true)
                ])),
            ]),
            reply(vec![ok_affected(1), ok_affected(1)]),
        ]);
        let report = transfer(&store, "bsr", "nuc", "alt").unwrap();
        assert_eq!(report.from.as_deref(), Some("gpu/main"));
        assert_eq!(report.to, "nuc/alt");
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 2, "read squad, swap flagship");
        let swap = sqls(&calls[1]);
        assert!(swap[0].contains("flagship = 0"), "cleared first: {swap:?}");
        assert!(swap[1].contains("flagship = 1"), "then set: {swap:?}");
        assert!(
            !swap
                .iter()
                .any(|s| s.contains("INSERT INTO claudecat_fleet_sessions_v2")),
            "surgical updates only, no whole-row upsert: {swap:?}"
        );
    }

    #[test]
    fn transfer_rerun_is_a_noop() {
        // the target already is the flagship: the swap writes the same values
        let (store, http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([
                    squad_row("gpu", "main", false, true),
                    squad_row("nuc", "alt", true, true)
                ])),
            ]),
            reply(vec![ok_affected(0), ok_affected(1)]),
        ]);
        let report = transfer(&store, "bsr", "nuc", "alt").unwrap();
        assert_eq!(report.from, None, "already the flagship");
        assert_eq!(http.calls.borrow().len(), 2);
    }

    #[test]
    fn transfer_to_a_row_outside_the_squad_or_disabled_is_refused_and_changes_nothing() {
        for (rows, why) in [
            (json!([squad_row("gpu", "main", true, true)]), "outside"),
            (
                json!([
                    squad_row("gpu", "main", true, true),
                    squad_row("nuc", "alt", false, false)
                ]),
                "disabled",
            ),
        ] {
            let (store, http) = queue_store(vec![reply(vec![ok(json!([])), ok(rows)])]);
            let err = transfer(&store, "bsr", "nuc", "alt").unwrap_err();
            assert!(err.contains("nuc/alt"), "{why}: {err}");
            assert_eq!(
                http.calls.borrow().len(),
                1,
                "{why}: refused on the read, nothing written"
            );
        }
    }
}
