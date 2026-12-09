//! Nicknames of the fleet's machines (`claudecat_fleet_nicks`): what people call a host, shown
//! beside its name in the `fleet` table. Only a label: the host keeps its name everywhere else.

use std::collections::BTreeMap;

use serde_json::json;

use crate::fleet_sessions::{cell, rows_of};
use crate::fleet_store::{execute, text_arg, Http, Store};

pub const CREATE_NICKS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_nicks (host TEXT PRIMARY KEY, nick TEXT NOT NULL, updated_at TEXT NOT NULL)";
const UPSERT_NICK_SQL: &str = "INSERT INTO claudecat_fleet_nicks (host, nick, updated_at) VALUES (?, ?, ?) ON CONFLICT(host) DO UPDATE SET nick = excluded.nick, updated_at = excluded.updated_at";
const SELECT_NICKS_SQL: &str = "SELECT host, nick FROM claudecat_fleet_nicks ORDER BY host";
const DELETE_NICK_SQL: &str = "DELETE FROM claudecat_fleet_nicks WHERE host = ?";

/// The most characters a nickname may have.
pub const NICK_MAX_CHARS: usize = 16;

/// A nickname: 1-16 characters, no whitespace, no control character.
pub fn check_nick(nick: &str) -> Result<(), String> {
    let n = nick.chars().count();
    if n == 0 || n > NICK_MAX_CHARS || nick.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "nick must be 1-{NICK_MAX_CHARS} characters with no whitespace or control characters"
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

impl<H: Http> Store<'_, H> {
    /// Every host's nickname. A row whose cells are not text is left out.
    pub fn list_nicks(&self) -> Result<BTreeMap<String, String>, String> {
        let results = self.pipeline(vec![execute(CREATE_NICKS_SQL), execute(SELECT_NICKS_SQL)])?;
        Ok(rows_of(&results[1])
            .iter()
            .filter_map(|row| {
                let host = cell(row, 0).text()?.to_owned();
                let nick = cell(row, 1).text()?.to_owned();
                Some((host, nick))
            })
            .collect())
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
        for bad in ["", "珠 機", "a\tb", "a\u{7}"] {
            assert!(check_nick(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cjk_takes_two_columns_when_padded() {
        assert_eq!(display_width("珠機"), 4);
        assert_eq!(pad("珠機", 6), "珠機  ");
        assert_eq!(pad("ab", 1), "ab");
    }
}
