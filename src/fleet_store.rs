//! Turso storage for fleet snapshots over the HTTP pipeline API (`POST <db>/v2/pipeline`).
//! One row per host in `claudecat_fleet`; credentials come from the environment or from the
//! file `cort memory configure` writes. The token never appears in output or error text.
use crate::fleet::FleetSnapshot;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

pub const NO_CONFIG: &str = "fleet: no Turso config; run `cort memory configure --url URL --token-stdin` or set CLAUDECAT_FLEET_URL and CLAUDECAT_FLEET_TOKEN";
pub const CREATE_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet (host TEXT PRIMARY KEY, updated_at TEXT NOT NULL, payload TEXT NOT NULL)";
pub const UPSERT_SQL: &str = "INSERT INTO claudecat_fleet (host, updated_at, payload) VALUES (?, ?, ?) ON CONFLICT(host) DO UPDATE SET updated_at = excluded.updated_at, payload = excluded.payload";
pub const SELECT_SQL: &str = "SELECT host, updated_at, payload FROM claudecat_fleet ORDER BY host";
/// One host's last Windows sleep reading (`fleet_wsl`): the mains-power timeouts of the active
/// power scheme in seconds, `NULL` where a value could not be read (never 0 for "cannot tell"),
/// and when it was last read in a reading that read at least one of the two values. Its own
/// table, not a field of the snapshot payload: the payload is rewritten by every push -- the
/// gate's automatic push every minute, and a binary too old to know the field -- so a reading
/// kept there would be erased by the next push that did not take one, while this table is
/// written only by the throttled refresh (`fleet_cmd`) and read only by the patrol, and a
/// binary that has never heard of it neither reads nor writes it.
pub const CREATE_SLEEP_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sleep (host TEXT PRIMARY KEY, sleep_secs INTEGER, hibernate_secs INTEGER, read_at TEXT NOT NULL)";
/// A value this reading could not tell (bound `NULL`) never overwrites a stored one:
/// `COALESCE` keeps the last known number, so what cannot be read does not erase what was
/// read. `read_at` still moves: it dates the last reading in which at least one value was
/// read, partial readings included. (Both unknown is never written at all -- see
/// `fleet_cmd::refresh_sleep_reading_with`.)
pub const UPSERT_SLEEP_SQL: &str = "INSERT INTO claudecat_fleet_sleep (host, sleep_secs, hibernate_secs, read_at) VALUES (?, ?, ?, ?) ON CONFLICT(host) DO UPDATE SET sleep_secs = COALESCE(excluded.sleep_secs, claudecat_fleet_sleep.sleep_secs), hibernate_secs = COALESCE(excluded.hibernate_secs, claudecat_fleet_sleep.hibernate_secs), read_at = excluded.read_at";
pub const SELECT_SLEEP_SQL: &str =
    "SELECT host, sleep_secs, hibernate_secs, read_at FROM claudecat_fleet_sleep ORDER BY host";
/// What the patrol watcher was last told of one always-on host's sleep state, kept in Turso
/// (`claudecat_fleet_sleep_told`) so that both patrol hosts see the same last-told state and a
/// takeover does not tell it again. `state` is `sleep`, `never` or `unknown` -- the kind only,
/// never the minutes: a changed number of minutes that still sleeps is the same state.
pub const CREATE_SLEEP_TOLD_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sleep_told (host TEXT PRIMARY KEY, state TEXT NOT NULL, updated_at TEXT NOT NULL)";
pub const SELECT_SLEEP_TOLD_SQL: &str =
    "SELECT host, state, updated_at FROM claudecat_fleet_sleep_told ORDER BY host";
pub const UPSERT_SLEEP_TOLD_SQL: &str = "INSERT INTO claudecat_fleet_sleep_told (host, state, updated_at) VALUES (?, ?, ?) ON CONFLICT(host) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at";
pub const DELETE_SLEEP_TOLD_SQL: &str = "DELETE FROM claudecat_fleet_sleep_told WHERE host = ?";
/// How the error of a statement Turso refused begins (`Store::pipeline`), as told apart from a
/// database that was not reached at all.
pub(crate) const STATEMENT_FAILED: &str = "Turso statement failed";

/// Database URL and auth token. `Debug` hides the token.
#[derive(Clone, PartialEq)]
pub struct Config {
    pub url: String,
    pub token: String,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Config {{ url: {:?}, token: <redacted> }}", self.url)
    }
}

/// The HTTP layer, behind a trait so tests never touch the network.
pub trait Http {
    /// POST `body` as JSON with a bearer token; returns the response body.
    fn post(&self, url: &str, token: &str, body: &str, timeout: Duration)
        -> Result<String, String>;
}

pub struct UreqHttp;

impl Http for UreqHttp {
    fn post(
        &self,
        url: &str,
        token: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        // The one true thing about ureq 2.12.1's timeouts (its vendored `agent.rs`,
        // `stream.rs` and `resolve.rs`): `.timeout_connect()` defaults to 30 s and takes
        // precedence over `.timeout()` for the connect, so both are set here to `timeout`.
        // `.timeout()` sets the overall deadline — it takes precedence over
        // `.timeout_read()`/`.timeout_write()` and bounds redirects and the body read, and
        // the deadline is checked again before each connect and before the read/write
        // timeouts are set — but DNS resolution is not bounded by it: `connect_host`
        // resolves the name first (`StdResolver`'s `ToSocketAddrs::to_socket_addrs`, no
        // deadline applied, "TODO: Find a way to apply deadline to DNS lookup"), and the
        // agent docs say a slow DNS may exceed the timeout because the DNS request cannot
        // be interrupted with the available APIs. A request can therefore outlast
        // `timeout` only inside that one resolution (past it, the deadline is already
        // spent and the next check fails); `fleet_cmd::run_phase`'s thread backstop is
        // what bounds the push around it.
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeout)
            .timeout(timeout)
            .build();
        match agent
            .post(url)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json")
            .send_string(body)
        {
            Ok(resp) => resp.into_string().map_err(|e| format!("reading response: {e}")),
            Err(ureq::Error::Status(401 | 403, _)) => {
                Err("Turso rejected the token (HTTP 401/403); re-run `cort memory configure --url URL --token-stdin` with a valid token".into())
            }
            Err(ureq::Error::Status(code, _)) => Err(format!("Turso answered HTTP {code}")),
            // The transport error text names the host, never a header.
            Err(ureq::Error::Transport(t)) => Err(format!("cannot reach Turso: {t}")),
        }
    }
}

/// `turso://h`, `libsql://h` or `https://h[/]` -> `https://h/v2/pipeline`.
pub fn pipeline_url(db_url: &str) -> String {
    let (scheme, rest) = if let Some(r) = db_url.strip_prefix("http://") {
        ("http", r)
    } else {
        let r = db_url
            .strip_prefix("turso://")
            .or_else(|| db_url.strip_prefix("libsql://"))
            .or_else(|| db_url.strip_prefix("https://"))
            .unwrap_or(db_url);
        ("https", r)
    };
    format!("{scheme}://{}/v2/pipeline", rest.trim_end_matches('/'))
}

/// Where `cort memory configure` keeps its credentials.
pub fn cort_config_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty());
    let dir = if let Some(d) = set("CORT_MEMORY_DIR") {
        PathBuf::from(d)
    } else if let Some(x) = set("XDG_DATA_HOME") {
        PathBuf::from(x).join("cortexyoung/memory")
    } else {
        PathBuf::from(set("HOME")?).join(".local/share/cortexyoung/memory")
    };
    Some(dir.join("turso-memory.json"))
}

/// Environment overrides first, then cort's file.
pub fn resolve_config(env: &dyn Fn(&str) -> Option<String>) -> Result<Config, String> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty());
    match (set("CLAUDECAT_FLEET_URL"), set("CLAUDECAT_FLEET_TOKEN")) {
        (Some(url), Some(token)) => return Ok(Config { url, token }),
        (Some(_), None) => return Err("fleet: CLAUDECAT_FLEET_URL is set but CLAUDECAT_FLEET_TOKEN is not; set both or unset the URL".into()),
        (None, Some(_)) => return Err("fleet: CLAUDECAT_FLEET_TOKEN is set but CLAUDECAT_FLEET_URL is not; set both or unset the token".into()),
        (None, None) => {}
    }
    let path = cort_config_path(env).ok_or_else(|| NO_CONFIG.to_owned())?;
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(NO_CONFIG.into()),
        Err(e) => return Err(format!("fleet: cannot read {}: {e}", path.display())),
    };
    let v: Value = serde_json::from_str(&text).map_err(|_| {
        format!(
            "fleet: {} is not valid JSON; re-run `cort memory configure --url URL --token-stdin`",
            path.display()
        )
    })?;
    let field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    match (field("url"), field("token")) {
        (Some(url), Some(token)) => Ok(Config { url, token }),
        _ => Err(format!(
            "fleet: {} lacks url or token; re-run `cort memory configure --url URL --token-stdin`",
            path.display()
        )),
    }
}

pub(crate) fn text_arg(v: &str) -> Value {
    json!({"type": "text", "value": v})
}

/// The pipeline API carries an integer as a decimal string.
pub(crate) fn int_arg(v: i64) -> Value {
    json!({"type": "integer", "value": v.to_string()})
}

pub fn upsert_request(host: &str, updated_at: &str, payload: &str) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_SQL,
        "args": [text_arg(host), text_arg(updated_at), text_arg(payload)],
    }})
}

pub(crate) fn execute(sql: &str) -> Value {
    json!({"type": "execute", "stmt": {"sql": sql}})
}

pub fn select_request() -> Value {
    execute(SELECT_SQL)
}

pub struct Row {
    pub host: String,
    pub updated_at: String,
    pub snapshot: FleetSnapshot,
}

/// One host's last Windows sleep reading, as `claudecat_fleet_sleep` keeps it: the mains-power
/// automatic sleep and hibernate timeouts of the active power scheme in seconds (`0` is
/// never), `None` where a value could not be told -- never 0 for that -- and `read_at`: when
/// the last reading that read at least one of the two values was taken (RFC 3339 UTC), so a
/// partial reading moves it even though the value it could not tell keeps its old number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepReading {
    pub host: String,
    pub sleep_secs: Option<u64>,
    pub hibernate_secs: Option<u64>,
    pub read_at: String,
}

/// What one sleep reading (or the lack of one) says about a host sleeping when idle: it will
/// sleep after the shorter non-`never` timeout (the sleep one wins a tie), it never sleeps
/// (both timeouts read and both `never`), or it cannot be told (no reading, or a timeout that
/// was not read -- a value that is not known is never taken as `never`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepState {
    WillSleep { secs: u64, which: &'static str },
    Never,
    Unknown,
}

impl SleepReading {
    pub fn state(&self) -> SleepState {
        sleep_state(Some(self))
    }
}

/// The state of `reading`; `Unknown` where there is none.
pub fn sleep_state(reading: Option<&SleepReading>) -> SleepState {
    let Some(reading) = reading else {
        return SleepState::Unknown;
    };
    let mut best: Option<(u64, &'static str)> = None;
    for (secs, which) in [
        (reading.sleep_secs, "sleep"),
        (reading.hibernate_secs, "hibernate"),
    ] {
        if let Some(secs) = secs.filter(|s| *s > 0) {
            if best.is_none_or(|(b, _)| secs < b) {
                best = Some((secs, which));
            }
        }
    }
    if let Some((secs, which)) = best {
        return SleepState::WillSleep { secs, which };
    }
    if reading.sleep_secs == Some(0) && reading.hibernate_secs == Some(0) {
        SleepState::Never
    } else {
        SleepState::Unknown
    }
}

/// An idle time as a report says it: whole minutes where it is whole, one decimal where it
/// is not, seconds under a minute.
pub fn idle_text(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs.is_multiple_of(60) {
        format!("{} 分鐘", secs / 60)
    } else {
        let mins = secs as f64 / 60.0;
        let text = format!("{mins:.1}");
        format!("{} 分鐘", text.trim_end_matches(".0"))
    }
}

/// What the patrol watcher was last told of one host's sleep state (`claudecat_fleet_sleep_told`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepTold {
    pub host: String,
    pub state: String,
    pub updated_at: String,
}

/// An `Option<u64>` as a pipeline argument: its integer, or SQL NULL where it is not known.
fn opt_int_arg(v: Option<u64>) -> Value {
    match v.and_then(|n| i64::try_from(n).ok()) {
        Some(n) => int_arg(n),
        None => json!({"type": "null"}),
    }
}

/// The upsert of one sleep reading: every value bound, none interpolated.
pub fn upsert_sleep_request(reading: &SleepReading) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_SLEEP_SQL,
        "args": [
            text_arg(&reading.host),
            opt_int_arg(reading.sleep_secs),
            opt_int_arg(reading.hibernate_secs),
            text_arg(&reading.read_at),
        ],
    }})
}

/// One stored sleep reading from its cells, or `None` where they are not what the table
/// holds (a row another writer left wrong is skipped, never read as a value).
pub(crate) fn sleep_reading(row: &Value) -> Option<SleepReading> {
    let secs = |i: usize| -> Option<Option<u64>> {
        match crate::fleet_sessions::cell(row, i) {
            crate::fleet_sessions::Cell::Null => Some(None),
            crate::fleet_sessions::Cell::Integer(n) => u64::try_from(n).ok().map(Some),
            _ => None,
        }
    };
    Some(SleepReading {
        host: crate::fleet_sessions::cell(row, 0).text()?.to_owned(),
        sleep_secs: secs(1)?,
        hibernate_secs: secs(2)?,
        read_at: crate::fleet_sessions::cell(row, 3).text()?.to_owned(),
    })
}

pub struct Store<'a, H: Http> {
    pub config: Config,
    pub http: &'a H,
    pub timeout: Duration,
}

impl<H: Http> Store<'_, H> {
    /// Send `statements` (plus a close) in one pipeline call; returns one result per statement.
    pub(crate) fn pipeline(&self, statements: Vec<Value>) -> Result<Vec<Value>, String> {
        let n = statements.len();
        let mut requests = statements;
        requests.push(json!({"type": "close"}));
        let body = json!({"requests": requests}).to_string();
        let reply = self.http.post(
            &pipeline_url(&self.config.url),
            &self.config.token,
            &body,
            self.timeout,
        )?;
        let reply: Value = serde_json::from_str(&reply)
            .map_err(|_| "Turso sent a reply that is not JSON".to_owned())?;
        let results = reply["results"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::with_capacity(n);
        for result in results.into_iter().take(n) {
            if result["type"] == "error" {
                let msg = result["error"]["message"]
                    .as_str()
                    .unwrap_or("unknown error");
                return Err(format!("{STATEMENT_FAILED}: {msg}"));
            }
            // A batch is `ok` whatever its steps came to: a step that failed says so in
            // `step_errors` only, and is as much a failure as a statement that failed.
            if let Some(failed) = result["response"]["result"]["step_errors"]
                .as_array()
                .and_then(|errors| errors.iter().find(|e| !e.is_null()))
            {
                let msg = failed["message"].as_str().unwrap_or("unknown error");
                return Err(format!("{STATEMENT_FAILED}: {msg}"));
            }
            out.push(result);
        }
        if out.len() < n {
            return Err("Turso reply is missing statement results".into());
        }
        Ok(out)
    }

    pub fn push(&self, snap: &FleetSnapshot) -> Result<(), String> {
        let payload = serde_json::to_string(snap).map_err(|e| e.to_string())?;
        self.pipeline(vec![
            execute(CREATE_SQL),
            upsert_request(&snap.host, &snap.collected_at, &payload),
        ])
        .map(|_| ())
    }

    pub fn list(&self) -> Result<Vec<Row>, String> {
        let results = self.pipeline(vec![execute(CREATE_SQL), select_request()])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let cell = |row: &Value, i: usize| row[i]["value"].as_str().map(str::to_owned);
        let mut out = Vec::new();
        for row in &rows {
            let (Some(host), Some(updated_at), Some(payload)) =
                (cell(row, 0), cell(row, 1), cell(row, 2))
            else {
                continue;
            };
            // A row this version cannot read (older or newer schema) is skipped, not fatal.
            if let Ok(snapshot) = serde_json::from_str::<FleetSnapshot>(&payload) {
                out.push(Row {
                    host,
                    updated_at,
                    snapshot,
                });
            }
        }
        Ok(out)
    }

    /// Record one host's sleep reading: a value it read replaces the stored one, a value it
    /// could not tell (`None`, bound `NULL`) leaves the stored one standing (`UPSERT_SLEEP_SQL`).
    pub fn upsert_sleep_reading(&self, reading: &SleepReading) -> Result<(), String> {
        self.pipeline(vec![
            execute(CREATE_SLEEP_SQL),
            upsert_sleep_request(reading),
        ])
        .map(|_| ())
    }

    /// Every host's last sleep reading. A row whose cells are not what the table holds is
    /// skipped, as `list` skips a snapshot it cannot read: the patrol then says nothing of
    /// that host, which is never a failure of the round.
    pub fn list_sleep_readings(&self) -> Result<Vec<SleepReading>, String> {
        let results = self.pipeline(vec![execute(CREATE_SLEEP_SQL), execute(SELECT_SLEEP_SQL)])?;
        // A reply without the rows is an error, not an empty table: read as empty, every
        // always-on host would be told 讀不到.
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the sleep table".to_owned())?;
        Ok(rows.iter().filter_map(sleep_reading).collect())
    }

    /// Every host's last-told sleep state. A row whose cells are not what the table holds is
    /// skipped, as `list_sleep_readings` skips its rows.
    pub fn list_sleep_told(&self) -> Result<Vec<SleepTold>, String> {
        let results = self.pipeline(vec![
            execute(CREATE_SLEEP_TOLD_SQL),
            execute(SELECT_SLEEP_TOLD_SQL),
        ])?;
        // A reply without the rows is an error, not an empty table: read as empty, what
        // was told would be told again.
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the sleep-told table".to_owned())?;
        let mut told = Vec::new();
        for row in rows {
            let cells = [
                crate::fleet_sessions::cell(row, 0),
                crate::fleet_sessions::cell(row, 1),
                crate::fleet_sessions::cell(row, 2),
            ];
            let (Some(host), Some(state), Some(updated_at)) =
                (cells[0].text(), cells[1].text(), cells[2].text())
            else {
                continue;
            };
            told.push(SleepTold {
                host: host.to_owned(),
                state: state.to_owned(),
                updated_at: updated_at.to_owned(),
            });
        }
        Ok(told)
    }

    /// Record what the patrol watcher was last told of `host`'s sleep state.
    pub fn upsert_sleep_told(&self, told: &SleepTold) -> Result<(), String> {
        let upsert = json!({"type": "execute", "stmt": {
            "sql": UPSERT_SLEEP_TOLD_SQL,
            "args": [text_arg(&told.host), text_arg(&told.state), text_arg(&told.updated_at)],
        }});
        self.pipeline(vec![execute(CREATE_SLEEP_TOLD_SQL), upsert])
            .map(|_| ())
    }

    /// Forget what the patrol watcher was last told of `host`: it is off the always-on list,
    /// so being put back on it starts again from nothing told.
    pub fn delete_sleep_told(&self, host: &str) -> Result<(), String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_SLEEP_TOLD_SQL, "args": [text_arg(host)],
        }});
        self.pipeline(vec![execute(CREATE_SLEEP_TOLD_SQL), delete])
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;

    struct Mock {
        calls: RefCell<Vec<(String, String, Value)>>,
        reply: String,
    }

    impl Http for Mock {
        fn post(&self, url: &str, token: &str, body: &str, _t: Duration) -> Result<String, String> {
            self.calls.borrow_mut().push((
                url.into(),
                token.into(),
                serde_json::from_str(body).unwrap(),
            ));
            Ok(self.reply.clone())
        }
    }

    fn mock(reply: Value) -> Mock {
        Mock {
            calls: RefCell::new(Vec::new()),
            reply: reply.to_string(),
        }
    }

    fn store(m: &Mock) -> Store<'_, Mock> {
        Store {
            config: Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: m,
            timeout: Duration::from_secs(2),
        }
    }

    fn snap(host: &str) -> FleetSnapshot {
        crate::fleet::assemble(host, "linux", 0, Ok(json!({"load_1m": 0.5})), Some(vec![]))
    }

    fn ok_results(n: usize) -> Value {
        let mut r: Vec<Value> = (0..n)
            .map(|_| json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}}))
            .collect();
        r.push(json!({"type":"ok","response":{"type":"close"}}));
        json!({"results": r})
    }

    #[test]
    fn pipeline_url_maps_schemes() {
        assert_eq!(pipeline_url("turso://h.io"), "https://h.io/v2/pipeline");
        assert_eq!(pipeline_url("libsql://h.io"), "https://h.io/v2/pipeline");
        assert_eq!(pipeline_url("https://h.io/"), "https://h.io/v2/pipeline");
        assert_eq!(pipeline_url("https://h.io"), "https://h.io/v2/pipeline");
        // plain http is kept so a test can point at a local stub
        assert_eq!(
            pipeline_url("http://127.0.0.1:9"),
            "http://127.0.0.1:9/v2/pipeline"
        );
    }

    #[test]
    fn upsert_binds_values_as_parameters() {
        let evil = "h'); DROP TABLE claudecat_fleet; --";
        let req = upsert_request(evil, "2026-11-20T00:00:00Z", "{\"a\":1}");
        let stmt = &req["stmt"];
        assert_eq!(req["type"], "execute");
        assert_eq!(stmt["sql"], UPSERT_SQL);
        assert!(!stmt["sql"].as_str().unwrap().contains("DROP"));
        assert_eq!(
            stmt["args"],
            json!([
                {"type":"text","value":evil},
                {"type":"text","value":"2026-11-20T00:00:00Z"},
                {"type":"text","value":"{\"a\":1}"}
            ])
        );
        assert!(UPSERT_SQL.contains("ON CONFLICT(host) DO UPDATE"));
    }

    #[test]
    fn push_posts_create_then_upsert_then_close_with_bearer() {
        let m = mock(ok_results(2));
        store(&m).push(&snap("nuc")).unwrap();
        let calls = m.calls.borrow();
        assert_eq!(calls.len(), 1);
        let (url, token, body) = &calls[0];
        assert_eq!(url, "https://db.example.io/v2/pipeline");
        assert_eq!(token, "SECRET-TOKEN");
        let reqs = body["requests"].as_array().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0]["stmt"]["sql"], CREATE_SQL);
        assert_eq!(reqs[1]["stmt"]["sql"], UPSERT_SQL);
        assert_eq!(reqs[1]["stmt"]["args"][0]["value"], "nuc");
        assert_eq!(reqs[2], json!({"type":"close"}));
        let payload: Value =
            serde_json::from_str(reqs[1]["stmt"]["args"][2]["value"].as_str().unwrap()).unwrap();
        assert_eq!(payload["host"], "nuc");
    }

    #[test]
    fn push_reports_a_statement_error_without_the_token() {
        let m = mock(json!({"results":[
            {"type":"error","error":{"message":"no such table"}}
        ]}));
        let err = store(&m).push(&snap("nuc")).unwrap_err();
        assert!(err.contains("no such table"), "{err}");
        assert!(!err.contains("SECRET-TOKEN"), "{err}");
    }

    #[test]
    fn a_failed_step_of_a_batch_fails_the_pipeline() {
        let batch = |errors: Value| {
            mock(json!({"results":[
                {"type":"ok","response":{"type":"batch","result":{
                    "step_results":[{"cols":[],"rows":[]}, null], "step_errors": errors}}},
                {"type":"ok","response":{"type":"close"}}
            ]}))
        };
        let step = json!({"type":"batch","batch":{"steps":[]}});
        // a step that failed is the pipeline's failure, with the database's own words
        let m = batch(json!([null, {"message":"SQLite error: disk I/O error"}]));
        let err = store(&m).pipeline(vec![step.clone()]).unwrap_err();
        assert!(err.starts_with(STATEMENT_FAILED), "{err}");
        assert!(err.contains("disk I/O error"), "{err}");
        // no step failed: the batch's result is the pipeline's
        let m = batch(json!([null, null]));
        assert_eq!(store(&m).pipeline(vec![step]).unwrap().len(), 1);
    }

    #[test]
    fn list_parses_rows_into_snapshots() {
        let payload = serde_json::to_string(&snap("mgpu")).unwrap();
        let m = mock(json!({"results":[
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
            {"type":"ok","response":{"type":"execute","result":{
                "cols":[{"name":"host"},{"name":"updated_at"},{"name":"payload"}],
                "rows":[[
                    {"type":"text","value":"mgpu"},
                    {"type":"text","value":"2026-11-20T00:00:00Z"},
                    {"type":"text","value":payload}
                ]]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let rows = store(&m).list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].host, "mgpu");
        assert_eq!(rows[0].updated_at, "2026-11-20T00:00:00Z");
        assert_eq!(rows[0].snapshot.os, "linux");
        let calls = m.calls.borrow();
        assert_eq!(calls[0].2["requests"][0]["stmt"]["sql"], CREATE_SQL);
        assert_eq!(calls[0].2["requests"][1]["stmt"]["sql"], SELECT_SQL);
    }

    #[test]
    fn a_sleep_reading_binds_its_values_and_null_for_what_cannot_be_told() {
        let reading = SleepReading {
            host: "mgpu".into(),
            sleep_secs: Some(900),
            hibernate_secs: None,
            read_at: "2026-12-11T00:00:00Z".into(),
        };
        let req = upsert_sleep_request(&reading);
        let stmt = &req["stmt"];
        assert_eq!(stmt["sql"], UPSERT_SLEEP_SQL);
        assert_eq!(
            stmt["args"],
            json!([
                {"type":"text","value":"mgpu"},
                {"type":"integer","value":"900"},
                {"type":"null"},
                {"type":"text","value":"2026-12-11T00:00:00Z"}
            ])
        );
        // 0 is a value (never), bound as the integer it is -- only `None` is NULL
        let never = SleepReading {
            sleep_secs: Some(0),
            ..reading
        };
        assert_eq!(
            upsert_sleep_request(&never)["stmt"]["args"][1],
            json!({"type":"integer","value":"0"})
        );
        // a partial reading (hibernate bound NULL above) must not erase a stored timeout:
        // each column keeps its stored value where the new one is NULL, and only `read_at`
        // always moves -- to this reading, which read at least one value
        for column in ["sleep_secs", "hibernate_secs"] {
            assert!(
                UPSERT_SLEEP_SQL.contains(&format!(
                    "{column} = COALESCE(excluded.{column}, claudecat_fleet_sleep.{column})"
                )),
                "{UPSERT_SLEEP_SQL}"
            );
        }
        assert!(UPSERT_SLEEP_SQL.contains("read_at = excluded.read_at"));
    }

    #[test]
    fn sleep_readings_come_back_with_nulls_and_bad_rows_skipped() {
        let cell = |v: Value| v;
        let m = mock(json!({"results":[
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
            {"type":"ok","response":{"type":"execute","result":{
                "cols":[{"name":"host"},{"name":"sleep_secs"},{"name":"hibernate_secs"},{"name":"read_at"}],
                "rows":[
                    [cell(json!({"type":"text","value":"mgpu"})),
                     cell(json!({"type":"integer","value":"900"})),
                     cell(json!({"type":"null"})),
                     cell(json!({"type":"text","value":"2026-12-11T00:00:00Z"}))],
                    [cell(json!({"type":"text","value":"red"})),
                     cell(json!({"type":"integer","value":"-5"})),
                     cell(json!({"type":"integer","value":"0"})),
                     cell(json!({"type":"text","value":"2026-12-10T00:00:00Z"}))],
                    [cell(json!({"type":"text","value":"nuc"})),
                     cell(json!({"type":"integer","value":"0"})),
                     cell(json!({"type":"integer","value":"0"})),
                     cell(json!({"type":"text","value":"2026-12-09T00:00:00Z"}))]
                ]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let readings = store(&m).list_sleep_readings().unwrap();
        assert_eq!(
            readings,
            vec![
                SleepReading {
                    host: "mgpu".into(),
                    sleep_secs: Some(900),
                    hibernate_secs: None,
                    read_at: "2026-12-11T00:00:00Z".into(),
                },
                SleepReading {
                    host: "nuc".into(),
                    sleep_secs: Some(0),
                    hibernate_secs: Some(0),
                    read_at: "2026-12-09T00:00:00Z".into(),
                },
            ],
            "the row with a negative timeout is skipped, not read as a value"
        );
        let calls = m.calls.borrow();
        assert_eq!(calls[0].2["requests"][0]["stmt"]["sql"], CREATE_SLEEP_SQL);
        assert_eq!(calls[0].2["requests"][1]["stmt"]["sql"], SELECT_SLEEP_SQL);
    }

    #[test]
    fn recording_a_sleep_reading_posts_create_then_upsert() {
        let m = mock(ok_results(2));
        store(&m)
            .upsert_sleep_reading(&SleepReading {
                host: "mgpu".into(),
                sleep_secs: Some(0),
                hibernate_secs: Some(0),
                read_at: "2026-12-11T00:00:00Z".into(),
            })
            .unwrap();
        let calls = m.calls.borrow();
        let reqs = calls[0].2["requests"].as_array().unwrap();
        assert_eq!(reqs[0]["stmt"]["sql"], CREATE_SLEEP_SQL);
        assert_eq!(reqs[1]["stmt"]["sql"], UPSERT_SLEEP_SQL);
    }

    #[test]
    fn a_reading_says_will_sleep_never_or_unknown_and_unknown_is_never_never() {
        let at = |sleep: Option<u64>, hibernate: Option<u64>| SleepReading {
            host: "mgpu".into(),
            sleep_secs: sleep,
            hibernate_secs: hibernate,
            read_at: "2026-12-11T00:00:00Z".into(),
        };
        // the shorter non-never wins; the sleep one wins a tie
        assert_eq!(
            at(Some(1800), Some(900)).state(),
            SleepState::WillSleep {
                secs: 900,
                which: "hibernate"
            }
        );
        assert_eq!(
            at(Some(900), Some(900)).state(),
            SleepState::WillSleep {
                secs: 900,
                which: "sleep"
            }
        );
        // one known non-never is enough to know it sleeps, the other unread
        assert_eq!(
            at(Some(900), None).state(),
            SleepState::WillSleep {
                secs: 900,
                which: "sleep"
            }
        );
        assert_eq!(at(Some(0), Some(0)).state(), SleepState::Never);
        // anything not read on both sides is unknown, never never: 0 with an unread
        // hibernate may still sleep by hibernate
        for reading in [
            at(Some(0), None),
            at(None, Some(0)),
            at(None, None),
            at(None, None),
        ] {
            assert_eq!(reading.state(), SleepState::Unknown, "{reading:?}");
        }
        assert_eq!(sleep_state(None), SleepState::Unknown);
        assert_eq!(idle_text(45), "45 秒");
        assert_eq!(idle_text(900), "15 分鐘");
        assert_eq!(idle_text(90), "1.5 分鐘");
    }

    #[test]
    fn told_states_round_trip_and_a_bad_row_is_skipped() {
        let m = mock(json!({"results":[
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
            {"type":"ok","response":{"type":"execute","result":{
                "cols":[{"name":"host"},{"name":"state"},{"name":"updated_at"}],
                "rows":[
                    [{"type":"text","value":"mgpu"},{"type":"text","value":"sleep"},{"type":"text","value":"2026-12-11T00:00:00Z"}],
                    [{"type":"integer","value":"3"},{"type":"text","value":"never"},{"type":"text","value":"2026-12-11T00:00:00Z"}]
                ]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let told = store(&m).list_sleep_told().unwrap();
        assert_eq!(
            told,
            vec![SleepTold {
                host: "mgpu".into(),
                state: "sleep".into(),
                updated_at: "2026-12-11T00:00:00Z".into(),
            }],
            "the row whose host is not text is skipped, not read as a value"
        );
        let calls = m.calls.borrow();
        assert_eq!(
            calls[0].2["requests"][0]["stmt"]["sql"],
            CREATE_SLEEP_TOLD_SQL
        );
        assert_eq!(
            calls[0].2["requests"][1]["stmt"]["sql"],
            SELECT_SLEEP_TOLD_SQL
        );
    }

    #[test]
    fn a_reply_without_rows_is_not_an_empty_sleep_or_told_table() {
        // the select's result has no `rows`: an error, never an empty table (as empty,
        // every always-on host read as 讀不到, or everything was told again)
        let no_rows = mock(json!({"results":[
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
            {"type":"ok","response":{"type":"execute","result":{"cols":[]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let err = store(&no_rows).list_sleep_readings().unwrap_err();
        assert!(err.contains("missing the rows of the sleep table"), "{err}");
        let err = store(&no_rows).list_sleep_told().unwrap_err();
        assert!(
            err.contains("missing the rows of the sleep-told table"),
            "{err}"
        );
    }

    #[test]
    fn recording_and_forgetting_a_told_state_bind_their_values() {
        let m = mock(ok_results(2));
        let store = store(&m);
        store
            .upsert_sleep_told(&SleepTold {
                host: "mgpu".into(),
                state: "never".into(),
                updated_at: "2026-12-11T00:00:00Z".into(),
            })
            .unwrap();
        store.delete_sleep_told("mgpu").unwrap();
        let calls = m.calls.borrow();
        let upsert = calls[0].2["requests"].as_array().unwrap();
        assert_eq!(upsert[0]["stmt"]["sql"], CREATE_SLEEP_TOLD_SQL);
        assert_eq!(upsert[1]["stmt"]["sql"], UPSERT_SLEEP_TOLD_SQL);
        assert_eq!(
            upsert[1]["stmt"]["args"],
            json!([
                {"type":"text","value":"mgpu"},
                {"type":"text","value":"never"},
                {"type":"text","value":"2026-12-11T00:00:00Z"}
            ])
        );
        let delete = calls[1].2["requests"].as_array().unwrap();
        assert_eq!(delete[1]["stmt"]["sql"], DELETE_SLEEP_TOLD_SQL);
        assert_eq!(
            delete[1]["stmt"]["args"],
            json!([{"type":"text","value":"mgpu"}])
        );
    }

    #[test]
    fn config_env_overrides_win() {
        let env = |k: &str| match k {
            "CLAUDECAT_FLEET_URL" => Some("turso://x.io".to_owned()),
            "CLAUDECAT_FLEET_TOKEN" => Some("T".to_owned()),
            _ => None,
        };
        let c = resolve_config(&env).unwrap();
        assert_eq!((c.url.as_str(), c.token.as_str()), ("turso://x.io", "T"));
    }

    #[test]
    fn config_half_set_env_is_an_error_naming_the_missing_one() {
        let env = |k: &str| (k == "CLAUDECAT_FLEET_URL").then(|| "turso://x.io".to_owned());
        let err = resolve_config(&env).unwrap_err();
        assert!(err.contains("CLAUDECAT_FLEET_TOKEN"), "{err}");
    }

    #[test]
    fn config_reads_corts_file_and_debug_hides_the_token() {
        let t = tempfile::tempdir().unwrap();
        fs::write(
            t.path().join("turso-memory.json"),
            r#"{"url":"turso://file.io","token":"FILE-TOKEN"}"#,
        )
        .unwrap();
        let dir = t.path().to_string_lossy().into_owned();
        let env = move |k: &str| (k == "CORT_MEMORY_DIR").then(|| dir.clone());
        let c = resolve_config(&env).unwrap();
        assert_eq!(c.url, "turso://file.io");
        assert_eq!(c.token, "FILE-TOKEN");
        assert!(!format!("{c:?}").contains("FILE-TOKEN"));
    }

    #[test]
    fn config_path_follows_cort_precedence() {
        let a = |k: &str| match k {
            "CORT_MEMORY_DIR" => Some("/m".to_owned()),
            "XDG_DATA_HOME" => Some("/x".to_owned()),
            "HOME" => Some("/h".to_owned()),
            _ => None,
        };
        assert_eq!(
            cort_config_path(&a),
            Some(PathBuf::from("/m/turso-memory.json"))
        );
        let b = |k: &str| match k {
            "XDG_DATA_HOME" => Some("/x".to_owned()),
            "HOME" => Some("/h".to_owned()),
            _ => None,
        };
        assert_eq!(
            cort_config_path(&b),
            Some(PathBuf::from("/x/cortexyoung/memory/turso-memory.json"))
        );
        let c = |k: &str| (k == "HOME").then(|| "/h".to_owned());
        assert_eq!(
            cort_config_path(&c),
            Some(PathBuf::from(
                "/h/.local/share/cortexyoung/memory/turso-memory.json"
            ))
        );
    }

    #[test]
    fn config_missing_gives_the_one_step_message() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().to_string_lossy().into_owned();
        let env = move |k: &str| (k == "CORT_MEMORY_DIR").then(|| dir.clone());
        assert_eq!(resolve_config(&env).unwrap_err(), NO_CONFIG);
    }
}
