//! Settings of the whole fleet (`claudecat_fleet_settings`): what every machine is to go by and no
//! machine holds in a file of its own. Two so far: `patrol_notify`, who is told how every boot
//! ensure went, and `always_on`, which hosts are expected to stay up (the patrol warns of
//! those whose Windows sleep timeout is not `never`; not set claims nothing).

use serde_json::{json, Value};

use crate::fleet_sessions::cell;
use crate::fleet_store::{execute, text_arg, Http, Store};

pub const CREATE_SETTINGS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL)";
const UPSERT_SETTING_SQL: &str = "INSERT INTO claudecat_fleet_settings (key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at";
const SELECT_SETTING_SQL: &str = "SELECT value FROM claudecat_fleet_settings WHERE key = ?";
const DELETE_SETTING_SQL: &str = "DELETE FROM claudecat_fleet_settings WHERE key = ?";

/// The fleet's patrol watcher, as a row's notify is written: `aib:<board>:<to>`.
pub const PATROL_NOTIFY: &str = "patrol_notify";
/// The hosts expected to stay up, as a JSON array of host names. Not set -- or an empty
/// array -- claims nothing: no host is warned about its sleep setting.
pub const ALWAYS_ON: &str = "always_on";

/// `value` as the list of always-on hosts: a JSON array of host names, each held to the rule
/// `check_key` holds a host to, duplicates taken once (first spelling kept). Anything else --
/// not JSON, not an array, a member that is not a host name -- is an error naming it: a value
/// another writer left that cannot be read claims nothing rather than being guessed at.
pub fn parse_always_on(value: &str) -> Result<Vec<String>, String> {
    let parsed: Value = serde_json::from_str(value)
        .map_err(|_| format!("the `{ALWAYS_ON}` value is not a JSON array of host names"))?;
    let items = parsed
        .as_array()
        .ok_or_else(|| format!("the `{ALWAYS_ON}` value is not a JSON array of host names"))?;
    let mut hosts: Vec<String> = Vec::new();
    for item in items {
        let Some(host) = item.as_str() else {
            return Err(format!(
                "the `{ALWAYS_ON}` value holds a member that is not a host name"
            ));
        };
        crate::fleet_sessions::check_key("host", host)?;
        if !hosts.contains(&host.to_owned()) {
            hosts.push(host.to_owned());
        }
    }
    Ok(hosts)
}

/// `hosts` as the `always_on` setting's value: a JSON array of host names.
pub fn always_on_value(hosts: &[String]) -> String {
    serde_json::to_string(hosts).unwrap_or_else(|_| "[]".into())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_always_on_value_is_a_json_array_of_hosts() {
        assert_eq!(
            always_on_value(&["mgpu".into(), "red".into()]),
            r#"["mgpu","red"]"#
        );
        assert_eq!(
            parse_always_on(r#"["mgpu","red","mgpu"]"#).unwrap(),
            vec!["mgpu".to_owned(), "red".to_owned()],
            "a host named twice is kept once"
        );
        assert_eq!(parse_always_on("[]").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn an_always_on_value_that_is_not_a_list_of_hosts_is_refused() {
        for bad in ["mgpu", "{}", r#"["mgpu",3]"#, r#"[""]"#, ""] {
            assert!(parse_always_on(bad).is_err(), "{bad}");
        }
    }
}
