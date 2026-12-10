//! Settings of the whole fleet (`claudecat_fleet_settings`): what every machine is to go by and no
//! machine holds in a file of its own. One so far: `patrol_notify`, who is told how every boot
//! ensure went.

use serde_json::{json, Value};

use crate::fleet_sessions::cell;
use crate::fleet_store::{execute, text_arg, Http, Store};

pub const CREATE_SETTINGS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL)";
const UPSERT_SETTING_SQL: &str = "INSERT INTO claudecat_fleet_settings (key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at";
const SELECT_SETTING_SQL: &str = "SELECT value FROM claudecat_fleet_settings WHERE key = ?";
const DELETE_SETTING_SQL: &str = "DELETE FROM claudecat_fleet_settings WHERE key = ?";

/// The fleet's patrol watcher, as a row's notify is written: `aib:<board>:<to>`.
pub const PATROL_NOTIFY: &str = "patrol_notify";

impl<H: Http> Store<'_, H> {
    /// The value of `key`, `None` where it is not set. A reply without the rows, or a value that
    /// is not text, is an error: not an unset key.
    pub fn setting(&self, key: &str) -> Result<Option<String>, String> {
        let select = json!({"type": "execute", "stmt": {
            "sql": SELECT_SETTING_SQL, "args": [text_arg(key)],
        }});
        let results = self.pipeline(vec![execute(CREATE_SETTINGS_SQL), select])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the settings table".to_owned())?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        cell(row, 0)
            .text()
            .map(|value: &str| Some(value.to_owned()))
            .ok_or_else(|| format!("the value of `{key}` is not text"))
    }

    pub fn set_setting(&self, key: &str, value: &str, updated_at: &str) -> Result<(), String> {
        let upsert: Value = json!({"type": "execute", "stmt": {
            "sql": UPSERT_SETTING_SQL,
            "args": [text_arg(key), text_arg(value), text_arg(updated_at)],
        }});
        self.pipeline(vec![execute(CREATE_SETTINGS_SQL), upsert])
            .map(|_| ())
    }

    /// Take `key` away; `Ok(false)` when it was not set.
    pub fn remove_setting(&self, key: &str) -> Result<bool, String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_SETTING_SQL, "args": [text_arg(key)],
        }});
        let results = self.pipeline(vec![execute(CREATE_SETTINGS_SQL), delete])?;
        Ok(crate::fleet_sessions::affected_rows(&results[1])? > 0)
    }
}
