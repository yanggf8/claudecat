//! Per-host metadata of the fleet (`claudecat_fleet_host_meta`): whether a host is expected to
//! be asleep, with an optional free-text note saying what that means. A row's presence is the
//! mark; its `note` is empty where none was given. Shown beside the host everywhere its last
//! report is read (`fleet`'s table and `--json`), so a stale or unreachable report of such a
//! host reads as asleep first, not as a fault.

use std::collections::BTreeMap;

use serde_json::json;

use crate::fleet_sessions::{cell, check_key, is_invisible_format, Cell};
use crate::fleet_store::{execute, text_arg, Http, Store};

pub const CREATE_HOST_META_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_host_meta (host TEXT PRIMARY KEY, note TEXT NOT NULL, updated_at TEXT NOT NULL)";
const UPSERT_ASLEEP_SQL: &str = "INSERT INTO claudecat_fleet_host_meta (host, note, updated_at) VALUES (?, ?, ?) ON CONFLICT(host) DO UPDATE SET note = excluded.note, updated_at = excluded.updated_at";
const SELECT_ASLEEP_SQL: &str = "SELECT host, note FROM claudecat_fleet_host_meta ORDER BY host";
const DELETE_ASLEEP_SQL: &str = "DELETE FROM claudecat_fleet_host_meta WHERE host = ?";

/// The most characters an asleep note may have.
pub const NOTE_MAX_CHARS: usize = 200;

/// A note: up to [`NOTE_MAX_CHARS`] characters (an empty one is no note), no control character
/// and no bidi or zero-width character -- the same characters `check_nick` refuses, minus its
/// ban on blanks: a note is a sentence, shown through `printable` where it is displayed.
pub fn check_note(note: &str) -> Result<(), String> {
    if note.chars().count() > NOTE_MAX_CHARS
        || note
            .chars()
            .any(|c| c.is_control() || is_invisible_format(c))
    {
        return Err(format!(
            "note must be at most {NOTE_MAX_CHARS} characters with no control, bidi or zero-width characters"
        ));
    }
    Ok(())
}

/// The hosts marked expected asleep, by host, with each one's note (empty where it has none),
/// and the `(host, reason)` of each row that was left out.
pub type AsleepList = (BTreeMap<String, String>, Vec<(String, String)>);

impl<H: Http> Store<'_, H> {
    /// Every host marked expected asleep, and the hosts whose row cannot be shown with the
    /// reason for each: a host that is not a host name, cells that are not text (a NULL note
    /// is no note, as another writer may leave one), or a note `check_note` refuses (another
    /// writer shares the table). A reply without the rows is not an empty table: nothing can
    /// then be told.
    pub fn list_asleep(&self) -> Result<AsleepList, String> {
        let results = self.pipeline(vec![
            execute(CREATE_HOST_META_SQL),
            execute(SELECT_ASLEEP_SQL),
        ])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the host meta table".to_owned())?;
        let mut marks = BTreeMap::new();
        let mut skipped = Vec::new();
        for row in rows {
            let host_cell = cell(row, 0);
            let Some(host) = host_cell.text() else {
                let host = host_cell.text().unwrap_or("?").to_owned();
                skipped.push((host, "its cells are not text".to_owned()));
                continue;
            };
            let note_cell = cell(row, 1);
            let note = if note_cell == Cell::Null {
                Some("")
            } else {
                note_cell.text()
            };
            let reason = check_key("host", host).err().or_else(|| {
                note.and_then(|n| check_note(n).err())
                    .or_else(|| note.is_none().then(|| "its cells are not text".to_owned()))
            });
            match (reason, note) {
                (None, Some(note)) => {
                    marks.insert(host.to_owned(), note.to_owned());
                }
                (Some(reason), _) => skipped.push((host.to_owned(), reason)),
                (None, None) => {
                    skipped.push((host.to_owned(), "its cells are not text".to_owned()))
                }
            }
        }
        Ok((marks, skipped))
    }

    /// Mark `host` expected asleep, with `note` (empty for none), replacing any mark it had.
    pub fn set_asleep(&self, host: &str, note: &str, updated_at: &str) -> Result<(), String> {
        let upsert = json!({"type": "execute", "stmt": {
            "sql": UPSERT_ASLEEP_SQL, "args": [text_arg(host), text_arg(note), text_arg(updated_at)],
        }});
        self.pipeline(vec![execute(CREATE_HOST_META_SQL), upsert])
            .map(|_| ())
    }

    /// Take `host`'s expected-asleep mark away; `Ok(false)` when it had none.
    pub fn remove_asleep(&self, host: &str) -> Result<bool, String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_ASLEEP_SQL, "args": [text_arg(host)],
        }});
        let results = self.pipeline(vec![execute(CREATE_HOST_META_SQL), delete])?;
        Ok(crate::fleet_sessions::affected_rows(&results[1])? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_is_up_to_200_characters_without_controls_or_invisible_format() {
        assert!(check_note("").is_ok());
        assert!(check_note("平常睡眠；stale/timeout = 睡眠，不是故障").is_ok());
        assert!(check_note(&"珠".repeat(200)).is_ok());
        assert!(check_note(&"珠".repeat(201)).is_err());
        for bad in [
            "a\nb",
            "a\tb",
            "a\u{7}",
            "a\u{202e}b",
            "a\u{200b}",
            "\u{feff}",
            "\u{2066}",
        ] {
            assert!(check_note(bad).is_err(), "{bad:?}");
        }
    }

    /// A canned Turso that records the pipelines it was given.
    struct Recording {
        body: String,
        calls: std::cell::RefCell<Vec<String>>,
    }
    impl Http for Recording {
        fn post(
            &self,
            _: &str,
            _: &str,
            body: &str,
            _: std::time::Duration,
        ) -> Result<String, String> {
            self.calls.borrow_mut().push(body.to_owned());
            Ok(self.body.clone())
        }
    }

    fn recording_store(body: serde_json::Value) -> (Store<'static, Recording>, &'static Recording) {
        let http: &'static Recording = Box::leak(Box::new(Recording {
            body: body.to_string(),
            calls: std::cell::RefCell::new(Vec::new()),
        }));
        (
            Store {
                config: crate::fleet_store::Config {
                    url: "http://x".into(),
                    token: "SECRET-TOKEN".into(),
                },
                http,
                timeout: std::time::Duration::from_secs(1),
            },
            http,
        )
    }

    fn reply_with_select(result_of_select: serde_json::Value) -> serde_json::Value {
        let ok = |r: serde_json::Value| json!({"type": "ok", "response": {"type": "execute", "result": r}});
        json!({"results": [
            ok(json!({"cols": [], "rows": [], "affected_row_count": 0})),
            ok(result_of_select),
            {"type": "ok", "response": {"type": "close"}},
        ]})
    }

    #[test]
    fn a_reply_without_rows_is_an_error_and_odd_rows_are_skipped_with_a_reason() {
        let (store, _) = recording_store(reply_with_select(json!({"cols": []})));
        let e = store.list_asleep().unwrap_err();
        assert_eq!(e, "Turso reply is missing the rows of the host meta table");
        let t = |v: &str| json!({"type": "text", "value": v});
        let (m, _) = recording_store(reply_with_select(json!({"rows": [
            [t("i5940R3070"), t("平常睡眠")],
            [t("plain"), {"type": "null"}],
            [t("has space"), t("note")],
            [t("badnote"), t("x\u{202e}")],
            [t("intnote"), {"type": "integer", "value": "1"}],
            [{"type": "integer", "value": "2"}, t("note")],
        ]})));
        let (marks, skipped) = m.list_asleep().unwrap();
        assert_eq!(
            marks.into_iter().collect::<Vec<_>>(),
            [
                ("i5940R3070".to_owned(), "平常睡眠".to_owned()),
                ("plain".to_owned(), String::new()),
            ]
        );
        let hosts: Vec<&str> = skipped.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(hosts, ["has space", "badnote", "intnote", "?"]);
    }

    #[test]
    fn an_unreachable_store_is_an_error_not_an_empty_table() {
        struct Down;
        impl Http for Down {
            fn post(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: std::time::Duration,
            ) -> Result<String, String> {
                Err("connection refused".into())
            }
        }
        let http = Down;
        let store = Store {
            config: crate::fleet_store::Config {
                url: "http://x".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: &http,
            timeout: std::time::Duration::from_secs(1),
        };
        assert!(store.list_asleep().is_err());
    }

    #[test]
    fn setting_and_removing_a_mark_send_the_meta_table_statements() {
        let ok = reply_with_select(json!({"rows": [], "affected_row_count": 1}));
        let (store, http) = recording_store(ok.clone());
        store
            .set_asleep("i5940R3070", "平常睡眠；不是故障", "2026-12-13T00:00:00Z")
            .unwrap();
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 1);
        let first: serde_json::Value = serde_json::from_str(&calls[0]).unwrap();
        let sqls: Vec<&str> = first["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str())
            .collect();
        assert_eq!(sqls, [CREATE_HOST_META_SQL, UPSERT_ASLEEP_SQL]);
        let args = first["requests"][1]["stmt"]["args"].as_array().unwrap();
        let values: Vec<&str> = args.iter().map(|a| a["value"].as_str().unwrap()).collect();
        assert_eq!(
            values,
            ["i5940R3070", "平常睡眠；不是故障", "2026-12-13T00:00:00Z"]
        );
        drop(calls);
        let (store, http) = recording_store(ok);
        assert!(store.remove_asleep("i5940R3070").unwrap());
        let calls = http.calls.borrow();
        let first: serde_json::Value = serde_json::from_str(&calls[0]).unwrap();
        let sqls: Vec<&str> = first["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str())
            .collect();
        assert_eq!(sqls, [CREATE_HOST_META_SQL, DELETE_ASLEEP_SQL]);
    }
}
