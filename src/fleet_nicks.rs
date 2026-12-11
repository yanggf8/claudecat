//! Nicknames of the fleet's machines (`claudecat_fleet_nicks`): what people call a host, shown
//! beside its name in the `fleet` table. Only a label: the host keeps its name everywhere else.

use std::collections::BTreeMap;

use serde_json::json;

use crate::fleet_sessions::{cell, is_invisible_format};
use crate::fleet_store::{execute, text_arg, Http, Store};

pub const CREATE_NICKS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_nicks (host TEXT PRIMARY KEY, nick TEXT NOT NULL, updated_at TEXT NOT NULL)";
const UPSERT_NICK_SQL: &str = "INSERT INTO claudecat_fleet_nicks (host, nick, updated_at) VALUES (?, ?, ?) ON CONFLICT(host) DO UPDATE SET nick = excluded.nick, updated_at = excluded.updated_at";
const SELECT_NICKS_SQL: &str = "SELECT host, nick FROM claudecat_fleet_nicks ORDER BY host";
const DELETE_NICK_SQL: &str = "DELETE FROM claudecat_fleet_nicks WHERE host = ?";

/// The most characters a nickname may have.
pub const NICK_MAX_CHARS: usize = 16;

/// A nickname: 1-16 characters, no whitespace, no control character, no bidi or zero-width
/// character, and not `-`, which the table shows for a host without a nickname.
pub fn check_nick(nick: &str) -> Result<(), String> {
    let n = nick.chars().count();
    if n == 0
        || n > NICK_MAX_CHARS
        || nick
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || is_invisible_format(c))
        || nick == "-"
    {
        return Err(format!(
            "nick must be 1-{NICK_MAX_CHARS} characters with no whitespace, control, bidi or zero-width characters, and not `-` (the table's mark for none)"
        ));
    }
    Ok(())
}

/// How many terminal columns `text` takes: a CJK character takes two.
pub fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// `text` followed by spaces up to `width` terminal columns.
pub fn pad(text: &str, width: usize) -> String {
    let w = display_width(text);
    format!("{text}{}", " ".repeat(width.saturating_sub(w)))
}

/// The nicknames by host, and the `(host, reason)` of each row that was left out.
pub type NickList = (BTreeMap<String, String>, Vec<(String, String)>);

impl<H: Http> Store<'_, H> {
    /// Every host's nickname, and the hosts whose row cannot be shown with the reason for each:
    /// cells that are not text, or a nickname `check_nick` refuses (another writer shares the
    /// table). A reply without the rows is not an empty table: nothing can then be told.
    pub fn list_nicks(&self) -> Result<NickList, String> {
        let results = self.pipeline(vec![execute(CREATE_NICKS_SQL), execute(SELECT_NICKS_SQL)])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the nick table".to_owned())?;
        let mut nicks = BTreeMap::new();
        let mut skipped = Vec::new();
        for row in rows {
            let (host_cell, nick_cell) = (cell(row, 0), cell(row, 1));
            let (Some(host), Some(nick)) = (host_cell.text(), nick_cell.text()) else {
                let host = host_cell.text().unwrap_or("?").to_owned();
                skipped.push((host, "its cells are not text".to_owned()));
                continue;
            };
            match check_nick(nick) {
                Ok(()) => {
                    nicks.insert(host.to_owned(), nick.to_owned());
                }
                Err(e) => skipped.push((host.to_owned(), e)),
            }
        }
        Ok((nicks, skipped))
    }

    /// Give `host` the nickname `nick`, replacing the one it had.
    pub fn set_nick(&self, host: &str, nick: &str, updated_at: &str) -> Result<(), String> {
        let upsert = json!({"type": "execute", "stmt": {
            "sql": UPSERT_NICK_SQL, "args": [text_arg(host), text_arg(nick), text_arg(updated_at)],
        }});
        self.pipeline(vec![execute(CREATE_NICKS_SQL), upsert])
            .map(|_| ())
    }

    /// Take `host`'s nickname away; `Ok(false)` when it had none.
    pub fn remove_nick(&self, host: &str) -> Result<bool, String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_NICK_SQL, "args": [text_arg(host)],
        }});
        let results = self.pipeline(vec![execute(CREATE_NICKS_SQL), delete])?;
        Ok(crate::fleet_sessions::affected_rows(&results[1])? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nick_is_1_to_16_characters_without_blanks_or_controls() {
        assert!(check_nick("珠機").is_ok());
        assert!(check_nick(&"珠".repeat(16)).is_ok());
        assert!(check_nick(&"珠".repeat(17)).is_err());
        for bad in [
            "",
            "珠 機",
            "a\tb",
            "a\u{7}",
            "a\u{202e}b",
            "a\u{200b}",
            "\u{feff}",
            "\u{2066}",
            "-",
        ] {
            assert!(check_nick(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn printable_escapes_bidi_and_zero_width_characters() {
        use crate::fleet_sessions::printable;
        assert_eq!(printable("a\u{202e}b"), "a\\u{202e}b");
        assert_eq!(printable("a\u{200b}\u{feff}"), "a\\u{200b}\\u{feff}");
        assert_eq!(printable("珠機"), "珠機");
    }

    /// Replies with the same canned body to every pipeline.
    struct Canned(String);
    impl Http for Canned {
        fn post(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: std::time::Duration,
        ) -> Result<String, String> {
            Ok(self.0.clone())
        }
    }

    fn listed(result_of_select: serde_json::Value) -> Result<NickList, String> {
        let ok = |r: serde_json::Value| json!({"type": "ok", "response": {"type": "execute", "result": r}});
        let body = json!({"results": [
            ok(json!({"cols": [], "rows": [], "affected_row_count": 0})),
            ok(result_of_select),
            {"type": "ok", "response": {"type": "close"}},
        ]});
        let http = Canned(body.to_string());
        let store = Store {
            config: crate::fleet_store::Config {
                url: "http://x".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: &http,
            timeout: std::time::Duration::from_secs(1),
        };
        store.list_nicks()
    }

    #[test]
    fn a_reply_without_rows_is_an_error_and_odd_rows_are_skipped_with_a_reason() {
        let e = listed(json!({"cols": []})).unwrap_err();
        assert_eq!(e, "Turso reply is missing the rows of the nick table");
        let t = |v: &str| json!({"type": "text", "value": v});
        let (nicks, skipped) = listed(json!({"rows": [
            [t("a"), t("珠機")],
            [t("b"), t("x\u{202e}")],
            [t("c"), {"type": "integer", "value": "1"}],
            [t("d"), t("-")],
        ]}))
        .unwrap();
        assert_eq!(
            nicks.into_iter().collect::<Vec<_>>(),
            [("a".to_owned(), "珠機".to_owned())]
        );
        let hosts: Vec<&str> = skipped.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(hosts, ["b", "c", "d"]);
    }

    #[test]
    fn cjk_takes_two_columns_when_padded() {
        assert_eq!(display_width("珠機"), 4);
        assert_eq!(pad("珠機", 6), "珠機  ");
        assert_eq!(pad("ab", 1), "ab");
    }
}
