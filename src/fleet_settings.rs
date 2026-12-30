//! Settings of the whole fleet (`claudecat_fleet_settings`): what every machine is to go by and no
//! machine holds in a file of its own. Three so far: `patrol_notify`, who is told how every boot
//! ensure went; `always_on`, which hosts are expected to stay up (the patrol warns of those whose
//! Windows sleep timeout is not `never`; not set claims nothing); and `report_stale_min`, how old
//! a host's report may be before what it said is shown as stale rather than as now.

use serde_json::{json, Value};

use crate::fleet_sessions::cell;
use crate::fleet_store::{
    execute, sleep_reading, text_arg, wake_reading, Http, SleepReading, Store, WakeRecord,
    CREATE_SLEEP_SQL, CREATE_WAKE_SQL, SELECT_SLEEP_SQL, SELECT_WAKE_SQL,
};

pub const CREATE_SETTINGS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL)";
const UPSERT_SETTING_SQL: &str = "INSERT INTO claudecat_fleet_settings (key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at";
pub(crate) const SELECT_SETTING_SQL: &str =
    "SELECT value FROM claudecat_fleet_settings WHERE key = ?";
const DELETE_SETTING_SQL: &str = "DELETE FROM claudecat_fleet_settings WHERE key = ?";
/// Every scheduled-wake setting: one key per host, `wake_timer:<host>`. The row's
/// `updated_at` rides along (the patrol's missed-start judgement reads when the setting
/// was stored, in the same request); a reader that does not need it ignores the column.
pub const SELECT_WAKE_TIMER_SETTINGS_SQL: &str =
    "SELECT key, value, updated_at FROM claudecat_fleet_settings WHERE key LIKE 'wake_timer:%' ORDER BY key";

/// What the one added pipeline request of `claudecat fleet` reads, each table judged on
/// its own result (`Store::pipeline_results`): the `always_on` value as stored (`None`
/// where unset), the last sleep readings, the wake-timer settings as stored and the last
/// wake records. A table whose statement Turso refused -- or whose reply carries no rows
/// -- is an `Err` in its own field only: a wake table that cannot be read takes away
/// neither the sleep readings nor the always-on list, and a sleep table that cannot be
/// read takes away neither the wake settings nor the wake records.
pub struct SleepWake {
    pub always_on: Result<Option<String>, String>,
    pub sleep: Result<Vec<SleepReading>, String>,
    /// Every `wake_timer:<host>` setting as stored: its key, its value, and the moment
    /// it was stored (`updated_at`), `None` where that could not be read -- the patrol
    /// then tells no missed start for the host, while every other reader is unchanged.
    pub wake_settings: Result<Vec<(String, String, Option<String>)>, String>,
    pub wakes: Result<Vec<WakeRecord>, String>,
}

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

    /// The `always_on` value (`None` where it is not set), every host's last sleep reading,
    /// every `wake_timer:<host>` setting as stored, and every host's last wake record, in
    /// one pipeline call: the one request `claudecat fleet` may add for its sleep line and
    /// its scheduled-wake line together. Each table is judged on its own result, its
    /// `CREATE` included (`pipeline_results`): a statement Turso refused is that table's
    /// `Err`, and a reply without the rows, or the `always_on` value not text, is that
    /// table's error too, as `setting` holds it -- never another table's failure. A wake
    /// setting row whose cells are not text is skipped, as a wake record row that cannot
    /// be read is. Only a call that could not be made at all fails the whole request.
    ///
    /// No column is checked before the request: a table that already has the columns
    /// costs this one call and no other. Only where a table's own statement is refused
    /// for a missing column (`missing_column`) are that table's columns made sure of
    /// and its `CREATE`+`SELECT` sent once more, in that table's results alone -- the
    /// other tables' results stand as they came back.
    pub fn always_on_sleep_wake(&self) -> Result<SleepWake, String> {
        let select = json!({"type": "execute", "stmt": {
            "sql": SELECT_SETTING_SQL, "args": [text_arg(ALWAYS_ON)],
        }});
        let wake_settings = json!({"type": "execute", "stmt": {
            "sql": SELECT_WAKE_TIMER_SETTINGS_SQL,
        }});
        let mut results = self.pipeline_results(vec![
            execute(CREATE_SETTINGS_SQL),
            execute(CREATE_SLEEP_SQL),
            execute(CREATE_WAKE_SQL),
            select,
            execute(SELECT_SLEEP_SQL),
            wake_settings,
            execute(SELECT_WAKE_SQL),
        ])?;
        // A table made before its new column(s) refuses the select naming them whole:
        // make sure of that table's columns and send its own pair once more, the
        // results of every other table standing as they are. The resend's own outcome
        // (still refused, e.g. a table of another writer's shape) becomes the table's.
        for (created, selected, create_sql, select_sql) in [
            (1, 4, CREATE_SLEEP_SQL, SELECT_SLEEP_SQL),
            (2, 6, CREATE_WAKE_SQL, SELECT_WAKE_SQL),
        ] {
            if !matches!(&results[selected], Err(e) if crate::fleet_store::missing_column(e)) {
                continue;
            }
            if created == 1 {
                let _ = self.ensure_sleep_unattended_column();
            } else {
                let _ = self.ensure_wake_columns();
            }
            match self.pipeline(vec![execute(create_sql), execute(select_sql)]) {
                Ok(mut resent) => {
                    results[created] = Ok(resent.remove(0));
                    results[selected] = Ok(resent.remove(0));
                }
                Err(e) => results[selected] = Err(e),
            }
        }
        // One table's result: its CREATE (index `created`) and its SELECT (`select`),
        // each judged on its own. A reply without the rows is that table's error, not
        // an empty table.
        let table = |created: usize, select: usize, name: &str| {
            if let Err(e) = &results[created] {
                return Err(format!("the {name} table: {e}"));
            }
            match &results[select] {
                Err(e) => Err(format!("the {name} table: {e}")),
                Ok(result) => result["response"]["result"]["rows"]
                    .as_array()
                    .cloned()
                    .ok_or_else(|| format!("Turso reply is missing the rows of the {name} table")),
            }
        };
        let always_on = table(0, 3, "settings").and_then(|rows| match rows.first() {
            None => Ok(None),
            Some(row) => cell(row, 0)
                .text()
                .map(|v: &str| Some(v.to_owned()))
                .ok_or_else(|| format!("the value of `{ALWAYS_ON}` is not text")),
        });
        let sleep = table(1, 4, "sleep")
            .map(|rows| rows.iter().filter_map(sleep_reading).collect::<Vec<_>>());
        let wake_settings = table(0, 5, "settings").map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let key = cell(row, 0).text()?.to_owned();
                    let value = cell(row, 1).text()?.to_owned();
                    // `updated_at` unreadable (not text, or not carried) is `None` for
                    // this row alone: the setting still stands for every other reader,
                    // only the missed-start judgement below reads it as untold.
                    let updated_at = cell(row, 2).text().map(str::to_owned);
                    Some((key, value, updated_at))
                })
                .collect::<Vec<_>>()
        });
        let wakes = table(2, 6, "wake")
            .map(|rows| rows.iter().filter_map(wake_reading).collect::<Vec<_>>());
        Ok(SleepWake {
            always_on,
            sleep,
            wake_settings,
            wakes,
        })
    }

    /// Every `wake_timer:<host>` setting as stored, for `fleet wake-timer show`.
    pub fn wake_timer_settings(&self) -> Result<Vec<(String, String)>, String> {
        let results = self.pipeline(vec![
            execute(CREATE_SETTINGS_SQL),
            execute(SELECT_WAKE_TIMER_SETTINGS_SQL),
        ])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the settings table".to_owned())?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let key = cell(row, 0).text()?.to_owned();
                let value = cell(row, 1).text()?.to_owned();
                Some((key, value))
            })
            .collect())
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
                ok(json!([])),
                ok(json!([[{"type":"text","value":"[\"mgpu\"]"}]])),
                ok(json!([[
                    {"type":"text","value":"mgpu"},
                    {"type":"integer","value":"900"},
                    {"type":"integer","value":"0"},
                    {"type":"text","value":"2026-12-11T00:00:00Z"}
                ]])),
                ok(json!([[
                    {"type":"text","value":"wake_timer:mgpu"},
                    {"type":"text","value":"{\"days\":[\"mon\"],\"from\":\"09:00\",\"to\":\"18:00\",\"every\":30}"},
                    {"type":"text","value":"2026-12-10T05:00:00Z"}
                ]])),
                ok(json!([[
                    {"type":"text","value":"mgpu"},
                    {"type":"text","value":"2026-12-11T01:00:00Z"},
                    {"type":"null"},
                    {"type":"text","value":"計時器"},
                    {"type":"text","value":"睡眠"},
                    {"type":"text","value":"2026-12-11T01:30:00Z"},
                    {"type":"text","value":"2026-12-11T01:01:00Z"}
                ]])),
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string(),
        };
        let store = Store {
            config: crate::fleet_store::Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: &m,
            timeout: Duration::from_secs(2),
        };
        let got = store.always_on_sleep_wake().unwrap();
        assert_eq!(got.always_on.unwrap().as_deref(), Some("[\"mgpu\"]"));
        let sleep = got.sleep.unwrap();
        assert_eq!(sleep.len(), 1);
        assert_eq!(sleep[0].sleep_secs, Some(900));
        let wake_settings = got.wake_settings.unwrap();
        assert_eq!(wake_settings.len(), 1);
        assert_eq!(wake_settings[0].0, "wake_timer:mgpu");
        assert_eq!(
            wake_settings[0].2.as_deref(),
            Some("2026-12-10T05:00:00Z"),
            "the stored moment rides along in the same reply, no extra request"
        );
        let wakes = got.wakes.unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].source.as_deref(), Some("計時器"));
        let calls = m.calls.borrow();
        assert_eq!(calls.len(), 1, "every query in one pipeline call");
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
                crate::fleet_store::CREATE_WAKE_SQL,
                SELECT_SETTING_SQL,
                crate::fleet_store::SELECT_SLEEP_SQL,
                SELECT_WAKE_TIMER_SETTINGS_SQL,
                crate::fleet_store::SELECT_WAKE_SQL
            ]
        );
    }

    #[test]
    fn a_reply_without_rows_is_not_an_empty_table_in_the_one_call() {
        // the `always_on` half has its rows, one of the three others has none: that
        // table's field is the error naming it, the other tables stand
        let ok = |rows: Value| json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows}}});
        for (missing, name) in [(4, "sleep"), (5, "settings"), (6, "wake")] {
            let mut results = vec![ok(json!([])); 7];
            results[3] = ok(json!([[{"type":"text","value":"[\"mgpu\"]"}]]));
            results[missing] =
                json!({"type":"ok","response":{"type":"execute","result":{"cols":[]}}});
            results.push(json!({"type":"ok","response":{"type":"close"}}));
            let m = Mock {
                calls: RefCell::new(Vec::new()),
                reply: json!({ "results": results }).to_string(),
            };
            let store = Store {
                config: crate::fleet_store::Config {
                    url: "turso://db.example.io".into(),
                    token: "SECRET-TOKEN".into(),
                },
                http: &m,
                timeout: Duration::from_secs(2),
            };
            let got = store.always_on_sleep_wake().unwrap();
            match missing {
                4 => {
                    let err = got.sleep.unwrap_err();
                    assert!(
                        err.contains(&format!("missing the rows of the {name} table")),
                        "{err}"
                    );
                    assert_eq!(got.always_on.unwrap().as_deref(), Some("[\"mgpu\"]"));
                    assert!(got.wake_settings.is_ok());
                    assert!(got.wakes.is_ok());
                }
                5 => {
                    let err = got.wake_settings.unwrap_err();
                    assert!(
                        err.contains(&format!("missing the rows of the {name} table")),
                        "{err}"
                    );
                    assert_eq!(got.always_on.unwrap().as_deref(), Some("[\"mgpu\"]"));
                    assert!(got.sleep.is_ok());
                    assert!(got.wakes.is_ok());
                }
                _ => {
                    let err = got.wakes.unwrap_err();
                    assert!(
                        err.contains(&format!("missing the rows of the {name} table")),
                        "{err}"
                    );
                    assert_eq!(got.always_on.unwrap().as_deref(), Some("[\"mgpu\"]"));
                    assert!(got.sleep.is_ok());
                    assert!(got.wake_settings.is_ok());
                }
            }
        }
    }

    #[test]
    fn a_refused_statement_is_only_its_own_tables_error() {
        // the wake CREATE and the wake SELECT are refused (for a reason other than a
        // missing column, which alone would add the columns and resend), everything
        // else answered: only the wake fields carry the error, settings and sleep
        // stand whole, and nothing is sent a second time
        let ok = |rows: Value| json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows}}});
        let refused = json!({"type":"error","error":{"message":"database is locked"}});
        let mut results = vec![ok(json!([])); 7];
        results[3] = ok(json!([[{"type":"text","value":"[\"mgpu\"]"}]]));
        results[4] = ok(json!([[
            {"type":"text","value":"mgpu"},
            {"type":"integer","value":"900"},
            {"type":"integer","value":"0"},
            {"type":"text","value":"2026-12-11T00:00:00Z"}
        ]]));
        results[5] = ok(json!([[
            {"type":"text","value":"wake_timer:mgpu"},
            {"type":"text","value":"{\"days\":[\"mon\"],\"from\":\"09:00\",\"to\":\"18:00\",\"every\":30}"}
        ]]));
        results[2] = refused.clone();
        results[6] = refused;
        results.push(json!({"type":"ok","response":{"type":"close"}}));
        let m = Mock {
            calls: RefCell::new(Vec::new()),
            reply: json!({ "results": results }).to_string(),
        };
        let store = Store {
            config: crate::fleet_store::Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: &m,
            timeout: Duration::from_secs(2),
        };
        let got = store.always_on_sleep_wake().unwrap();
        let err = got.wakes.unwrap_err();
        assert!(err.contains("the wake table"), "{err}");
        assert!(err.contains("database is locked"), "{err}");
        assert_eq!(got.always_on.unwrap().as_deref(), Some("[\"mgpu\"]"));
        assert_eq!(got.sleep.unwrap()[0].sleep_secs, Some(900));
        assert_eq!(got.wake_settings.unwrap()[0].0, "wake_timer:mgpu");
        assert_eq!(m.calls.borrow().len(), 1, "still one pipeline call");
    }

    /// Turso as a queue of replies, one per pipeline call, recording each request body.
    struct QueueMock {
        replies: RefCell<std::collections::VecDeque<Value>>,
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

    fn queued_reply(results: Vec<Value>) -> Value {
        let mut results = results;
        results.push(json!({"type":"ok","response":{"type":"close"}}));
        json!({"results": results})
    }

    /// In the one request, a table missing its new column is made sure of and its own
    /// pair resent once (its results alone); the other tables stand as first answered.
    /// A refusal for any other reason is that table's error, with nothing resent.
    #[test]
    fn a_missing_column_in_the_one_request_resends_only_that_table_once() {
        let ok = |rows: Value| json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows}}});
        let refused = |message: &str| json!({"type":"error","error":{"message":message}});
        let base = |sleep_result: Value, wake_result: Value| {
            queued_reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([[{"type":"text","value":"[\"mgpu\"]"}]])),
                sleep_result,
                ok(json!([])),
                wake_result,
            ])
        };
        let sleep_rows = json!([[
            {"type":"text","value":"mgpu"},
            {"type":"integer","value":"900"},
            {"type":"integer","value":"0"},
            {"type":"text","value":"2026-12-11T00:00:00Z"},
            {"type":"integer","value":"120"}
        ]]);
        let wake_rows = json!([[
            {"type":"text","value":"mgpu"},
            {"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},
            {"type":"text","value":"2026-12-11T01:01:00Z"},
            {"type":"null"},{"type":"null"}
        ]]);
        // sleep: refused for its missing column, the column look and ALTER, its pair
        // resent -- and the wake results of the first reply stand untouched
        let (store, http) = queue_store(vec![
            base(
                refused("no such column: unattended_sleep_secs"),
                ok(json!([])),
            ),
            queued_reply(vec![ok(json!([])), ok(json!([]))]),
            queued_reply(vec![ok(json!([]))]),
            queued_reply(vec![ok(json!([])), ok(sleep_rows)]),
        ]);
        let got = store.always_on_sleep_wake().unwrap();
        let sleep = got.sleep.unwrap();
        assert_eq!(sleep.len(), 1);
        assert_eq!(sleep[0].unattended_sleep_secs, Some(120));
        assert_eq!(got.always_on.unwrap().as_deref(), Some("[\"mgpu\"]"));
        assert!(got.wake_settings.is_ok() && got.wakes.is_ok());
        let calls = http.calls.borrow();
        assert_eq!(
            calls.len(),
            4,
            "the one request, column look, ALTER, the sleep pair resent"
        );
        let resent: Vec<&str> = calls[3]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str())
            .collect();
        assert_eq!(
            resent,
            [
                crate::fleet_store::CREATE_SLEEP_SQL,
                crate::fleet_store::SELECT_SLEEP_SQL
            ],
            "only the sleep table's pair was resent"
        );
        drop(calls);
        // wake: refused for its missing columns, the column look and both ALTERs, its
        // pair resent -- and the sleep results of the first reply stand untouched
        let (store, http) = queue_store(vec![
            base(
                ok(json!([])),
                refused("no such column: interactive_logged_on"),
            ),
            queued_reply(vec![ok(json!([])), ok(json!([]))]),
            queued_reply(vec![ok(json!([]))]),
            queued_reply(vec![ok(json!([]))]),
            queued_reply(vec![ok(json!([])), ok(wake_rows)]),
        ]);
        let got = store.always_on_sleep_wake().unwrap();
        let wakes = got.wakes.unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].host, "mgpu");
        assert!(got.sleep.is_ok() && got.wake_settings.is_ok());
        let calls = http.calls.borrow();
        assert_eq!(
            calls.len(),
            5,
            "the one request, column look, two ALTERs, the wake pair resent"
        );
        let resent: Vec<&str> = calls[4]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str())
            .collect();
        assert_eq!(
            resent,
            [
                crate::fleet_store::CREATE_WAKE_SQL,
                crate::fleet_store::SELECT_WAKE_SQL
            ],
            "only the wake table's pair was resent"
        );
        drop(calls);
        // another refusal: that table's error as it is, and no second call at all
        // (a second call would find the queue empty and panic)
        let (store, http) = queue_store(vec![base(ok(json!([])), refused("database is locked"))]);
        let got = store.always_on_sleep_wake().unwrap();
        let err = got.wakes.unwrap_err();
        assert!(err.contains("database is locked"), "{err}");
        assert!(got.sleep.is_ok());
        assert_eq!(
            http.calls.borrow().len(),
            1,
            "no column look and no resend for another refusal"
        );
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
