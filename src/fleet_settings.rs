//! Settings of the whole fleet (`claudecat_fleet_settings`): what every machine is to go by and no
//! machine holds in a file of its own. Three so far: `patrol_notify`, who is told how every boot
//! ensure went; `always_on`, which hosts are expected to stay up (the patrol warns of those whose
//! Windows sleep timeout is not `never`; not set claims nothing); and `report_stale_min`, how old
//! a host's report may be before what it said is shown as stale rather than as now.

use serde_json::{json, Value};

use crate::fleet_sessions::cell;
use crate::fleet_store::{
    execute, sleep_reading, text_arg, Http, SleepReading, Store, CREATE_SLEEP_SQL, SELECT_SLEEP_SQL,
};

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

/// How old, in minutes, a host's report may be before `fleet` and `fleet sessions` stop showing
/// what it said as now. A positive integer; not set, or set to anything else, is
/// `DEFAULT_REPORT_STALE_MIN`. This is not `CLAUDECAT_FLEET_STALE_MIN`, which only `fleet pick`
/// reads, to list old hosts after fresh ones.
pub const REPORT_STALE_MIN: &str = "report_stale_min";

/// The stale limit in minutes where `report_stale_min` is not set or cannot be read.
pub const DEFAULT_REPORT_STALE_MIN: u64 = 30;

/// `value` as a stale limit in minutes: a positive integer, or `None` where it is not one.
pub fn parse_report_stale_min(value: &str) -> Option<u64> {
    value.parse::<u64>().ok().filter(|n| *n > 0)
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

    /// The `always_on` value (`None` where it is not set) and every host's last sleep reading,
    /// in one pipeline call: the one request `claudecat fleet` may add for its sleep line. A
    /// reply without the rows, or a value that is not text, is an error, as `setting` holds it.
    pub fn always_on_and_sleep(&self) -> Result<(Option<String>, Vec<SleepReading>), String> {
        let select = json!({"type": "execute", "stmt": {
            "sql": SELECT_SETTING_SQL, "args": [text_arg(ALWAYS_ON)],
        }});
        let results = self.pipeline(vec![
            execute(CREATE_SETTINGS_SQL),
            execute(CREATE_SLEEP_SQL),
            select,
            execute(SELECT_SLEEP_SQL),
        ])?;
        let rows = results[2]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the settings table".to_owned())?;
        let value = match rows.first() {
            None => None,
            Some(row) => Some(
                cell(row, 0)
                    .text()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("the value of `{ALWAYS_ON}` is not text"))?,
            ),
        };
        // The readings half is held to the same rule as the setting half above: a reply
        // without the rows is an error, not an empty table.
        let reading_rows = results[3]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the sleep table".to_owned())?;
        let readings = reading_rows.iter().filter_map(sleep_reading).collect();
        Ok((value, readings))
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
    use std::cell::RefCell;
    use std::time::Duration;

    struct Mock {
        calls: RefCell<Vec<Value>>,
        reply: String,
    }

    impl Http for Mock {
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
            Ok(self.reply.clone())
        }
    }

    #[test]
    fn the_always_on_list_and_the_sleep_readings_come_back_in_one_call() {
        let ok = |rows: Value| json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows}}});
        let m = Mock {
            calls: RefCell::new(Vec::new()),
            reply: json!({"results": [
                ok(json!([])),
                ok(json!([])),
                ok(json!([[{"type":"text","value":"[\"mgpu\"]"}]])),
                ok(json!([[
                    {"type":"text","value":"mgpu"},
                    {"type":"integer","value":"900"},
                    {"type":"integer","value":"0"},
                    {"type":"text","value":"2026-12-11T00:00:00Z"}
                ]])),
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
        };
        let store = Store {
            config: crate::fleet_store::Config {
                url: "turso://db.example.io".into(),
                token: "T".into(),
            },
            http: &m,
            timeout: Duration::from_secs(2),
        };
        let (value, readings) = store.always_on_and_sleep().unwrap();
        assert_eq!(value.as_deref(), Some("[\"mgpu\"]"));
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].sleep_secs, Some(900));
        let calls = m.calls.borrow();
        assert_eq!(calls.len(), 1, "both queries in one pipeline call");
        let sqls: Vec<&str> = calls[0]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str())
            .collect();
        assert_eq!(
            sqls,
            [
                CREATE_SETTINGS_SQL,
                crate::fleet_store::CREATE_SLEEP_SQL,
                SELECT_SETTING_SQL,
                crate::fleet_store::SELECT_SLEEP_SQL
            ]
        );
    }

    #[test]
    fn a_reply_without_rows_is_not_an_empty_sleep_table_in_the_one_call() {
        // the settings half has its rows, the readings half has none: an error, as the
        // settings half is held to
        let ok = |rows: Value| json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows}}});
        let m = Mock {
            calls: RefCell::new(Vec::new()),
            reply: json!({"results": [
                ok(json!([])),
                ok(json!([])),
                ok(json!([[{"type":"text","value":"[\"mgpu\"]"}]])),
                {"type":"ok","response":{"type":"execute","result":{"cols":[]}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
        };
        let store = Store {
            config: crate::fleet_store::Config {
                url: "turso://db.example.io".into(),
                token: "T".into(),
            },
            http: &m,
            timeout: Duration::from_secs(2),
        };
        let err = store.always_on_and_sleep().unwrap_err();
        assert!(err.contains("missing the rows of the sleep table"), "{err}");
    }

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

    #[test]
    fn a_stale_limit_is_a_positive_integer_of_minutes() {
        assert_eq!(parse_report_stale_min("30"), Some(30));
        assert_eq!(parse_report_stale_min("1"), Some(1));
        for bad in ["", "0", "-1", "1.5", "abc", " 5", "5 "] {
            assert_eq!(parse_report_stale_min(bad), None, "{bad:?}");
        }
    }
}
