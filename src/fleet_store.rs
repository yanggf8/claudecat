//! Turso storage for fleet snapshots over the HTTP pipeline API (`POST <db>/v2/pipeline`).
//! One row per host in `claudecat_fleet`; credentials come from the environment or from the
//! file `cort memory configure` writes. Whitespace around the token is trimmed, and a token
//! that is then empty, holds anything but visible ASCII, or looks like a URL is refused --
//! naming where it came from, never the token -- as is a URL with no accepted scheme, so
//! the token never appears in output or error text; an error text that holds the token is
//! replaced whole (see `scrub_token`).
use crate::fleet::{FleetSnapshot, HOST_NAME_UNKNOWN};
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
/// One host's last scheduled wake (`fleet_wake_timer`): when it woke and went to sleep, what
/// woke it and from which state, the task's next start then, and when the round recorded it
/// (RFC 3339 UTC; `NULL` where a thing cannot be told -- never an empty string for that). Its
/// own table, one row per host replaced each round: the snapshot payload is rewritten by every
/// push, so a wake kept there would be erased by the next push that did not take one.
/// `recorded_at` is the time the record's reading was taken, not of the write: a write delayed
/// by retries or by a slow network carries the reading's time, so an older reading arriving
/// late must not replace a newer record. Both sides of the comparison in `UPSERT_WAKE_SQL`
/// are RFC 3339 UTC of one fixed width (`fleet::rfc3339_utc`: `YYYY-MM-DDTHH:MM:SSZ`, always
/// 20 characters), so comparing them as text is comparing them as times.
pub const CREATE_WAKE_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_wake (host TEXT PRIMARY KEY, woke_at TEXT, slept_at TEXT, source TEXT, from_state TEXT, next_at TEXT, recorded_at TEXT NOT NULL)";
/// Replace the stored wake only where the new `recorded_at` is not older than the stored
/// one: a delayed older record (`excluded.recorded_at` below the stored reading time) leaves
/// the newer record standing.
pub const UPSERT_WAKE_SQL: &str = "INSERT INTO claudecat_fleet_wake (host, woke_at, slept_at, source, from_state, next_at, recorded_at) VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT(host) DO UPDATE SET woke_at = excluded.woke_at, slept_at = excluded.slept_at, source = excluded.source, from_state = excluded.from_state, next_at = excluded.next_at, recorded_at = excluded.recorded_at WHERE excluded.recorded_at >= claudecat_fleet_wake.recorded_at";
pub const SELECT_WAKE_SQL: &str =
    "SELECT host, woke_at, slept_at, source, from_state, next_at, recorded_at FROM claudecat_fleet_wake ORDER BY host";
/// How the error of a statement Turso refused begins (`Store::pipeline`), as told apart from a
/// database that was not reached at all.
pub(crate) const STATEMENT_FAILED: &str = "Turso statement failed";
/// The one line for a refused token (HTTP 401/403).
const TOKEN_REFUSED: &str = "Turso rejected the token (HTTP 401/403); re-run `cort memory configure --url URL --token-stdin` with a valid token";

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

/// What kind of failure an error is, decided where it arose -- the HTTP answer, the
/// transport, the pipeline reply, a phase deadline, the collector -- never by searching
/// the finished sentence. One fixed lower-case word each: the push note stores the word
/// (and, for `Http`, the status number beside it), never any text of an error.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    NoConfig,
    ConfigBroken,
    TokenRefused,
    Unreachable,
    Http,
    StatementRefused,
    TimedOut,
    HostUnknown,
    Other,
}

impl FailKind {
    /// The word the note file stores for this kind: its serde name, quotes off.
    pub(crate) fn word(&self) -> String {
        serde_json::to_string(self)
            .unwrap_or_default()
            .trim_matches('"')
            .to_owned()
    }

    /// The kind a stored word names, or `None` where it names none. The word is the
    /// serde name `word` spells, so this is the same mapping read the other way.
    pub(crate) fn parse(word: &str) -> Option<FailKind> {
        serde_json::from_str(&format!("\"{word}\"")).ok()
    }

    /// The kind in words of ours, for `push_failed`'s one line: the store kinds in
    /// their fixed sentences, the push-only kinds in short ones.
    pub(crate) fn phrase(&self, http_status: Option<u16>) -> String {
        match self {
            FailKind::NoConfig => "no usable configuration".to_owned(),
            FailKind::ConfigBroken => "the configuration is broken".to_owned(),
            FailKind::TimedOut => "it timed out".to_owned(),
            FailKind::HostUnknown => HOST_NAME_UNKNOWN.to_owned(),
            FailKind::Other => "it failed for another reason".to_owned(),
            kind => kind.fixed_text(http_status),
        }
    }

    /// Our fixed sentence for a kind, with no detail from any error text: what replaces
    /// a whole error text that holds the token (`scrub_token`).
    fn fixed_text(&self, http_status: Option<u16>) -> String {
        match self {
            FailKind::TokenRefused => TOKEN_REFUSED.to_owned(),
            FailKind::Unreachable => "cannot reach Turso".to_owned(),
            FailKind::Http => match http_status {
                Some(code) => format!("Turso answered HTTP {code}"),
                None => "Turso answered HTTP".to_owned(),
            },
            FailKind::StatementRefused => STATEMENT_FAILED.to_owned(),
            _ => "Turso request failed".to_owned(),
        }
    }
}

/// A Turso error with its kind beside its text: callers that only print it read `text`
/// (byte for byte as it was), and the push note reads `kind` and never the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError {
    pub kind: FailKind,
    pub http_status: Option<u16>,
    pub text: String,
}

impl StoreError {
    fn new(kind: FailKind, text: String) -> StoreError {
        StoreError {
            kind,
            http_status: None,
            text,
        }
    }
    pub(crate) fn other(text: String) -> StoreError {
        StoreError::new(FailKind::Other, text)
    }
    fn http(code: u16) -> StoreError {
        StoreError {
            kind: FailKind::Http,
            http_status: Some(code),
            text: format!("Turso answered HTTP {code}"),
        }
    }
}

/// The HTTP layer, behind a trait so tests never touch the network.
pub trait Http {
    /// POST `body` as JSON with a bearer token; returns the response body.
    fn post(&self, url: &str, token: &str, body: &str, timeout: Duration)
        -> Result<String, String>;
    /// `post` with the kind of a failure beside its text. The default keeps a plain
    /// implementation's text and calls it `Other`; `UreqHttp` decides the kind where each
    /// answer arises.
    fn post_typed(
        &self,
        url: &str,
        token: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<String, StoreError> {
        self.post(url, token, body, timeout)
            .map_err(StoreError::other)
    }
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
        self.post_typed(url, token, body, timeout)
            .map_err(|e| e.text)
    }

    fn post_typed(
        &self,
        url: &str,
        token: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<String, StoreError> {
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
        // No redirect is followed: Turso's pipeline never answers one, and the token and the
        // host stay where they were configured instead of following a `Location` elsewhere
        // (a redirected request could also name that other host in its errors). A 3xx is
        // answered below with the one line `Turso answered HTTP <code>`.
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(timeout)
            .timeout(timeout)
            .build();
        match agent
            .post(url)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json")
            .send_string(body)
        {
            // With `redirects(0)` a 3xx arrives as an `Ok` response; it is Turso answering
            // HTTP <code>, never a reply to read (its body is no pipeline result).
            Ok(resp) if (300..400).contains(&resp.status()) => Err(StoreError::http(resp.status())),
            Ok(resp) => resp.into_string().map_err(|e| StoreError {
                kind: FailKind::Other,
                http_status: None,
                text: scrub_token(
                    format!("reading response: {e}"),
                    token,
                    "reading response failed",
                ),
            }),
            Err(ureq::Error::Status(401 | 403, _)) => Err(StoreError::new(
                FailKind::TokenRefused,
                TOKEN_REFUSED.to_owned(),
            )),
            Err(ureq::Error::Status(code, _)) => Err(StoreError::http(code)),
            // The transport error text names the host, and for a header ureq cannot send it
            // spells the whole header line, token included (`invalid header 'Authorization:
            // Bearer …'`) -- ureq does say that, for a token holding a newline, a control
            // character or a non-ASCII one. Where the text holds the token it is therefore
            // replaced whole here, whatever it says.
            Err(ureq::Error::Transport(t)) => Err(StoreError {
                kind: FailKind::Unreachable,
                http_status: None,
                text: scrub_token(
                    format!("cannot reach Turso: {t}"),
                    token,
                    "cannot reach Turso",
                ),
            }),
        }
    }
}

/// `text`, or `fallback` whole where `text` holds the token as configured or trimmed (a
/// token carrying a trailing newline is spelled in a header line with that newline, and
/// without it in the error's first line). No placeholder is put inside the text. If even
/// the fixed sentence holds the token (a token such as `the`), that does not matter and
/// is not handled.
fn scrub_token(text: String, token: &str, fallback: &str) -> String {
    for needle in [token, token.trim()] {
        if !needle.is_empty() && text.contains(needle) {
            return fallback.to_owned();
        }
    }
    text
}

/// The token trimmed, then only visible ASCII (0x21..=0x7e) may stand in it. Anything
/// else -- empty once trimmed, a space or a tab inside, a control or a non-ASCII
/// character -- is refused with an error naming where the token came from (`from`) and
/// never the token itself. ureq itself can send spaces and tabs; we refuse them because
/// no Turso token has any, and one that does was pasted wrong. (A token ureq cannot send
/// at all it would only answer by spelling it, token included, in its error.) A token
/// holding `://` looks like a URL pasted into the token's place (the two swapped): it is
/// refused the same way, without printing it, because as a host in a request URL it would
/// be spelled out in transport errors.
fn checked_token(token: &str, from: &str) -> Result<String, String> {
    let token = token.trim();
    if token.is_empty() || !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(format!(
            "fleet: the token {from} is empty or holds characters that are not visible ASCII; set a token of visible ASCII only"
        ));
    }
    if token.contains("://") {
        return Err(format!(
            "fleet: the token {from} looks like a URL (it contains `://`); check that the URL and the token are not swapped"
        ));
    }
    Ok(token.to_owned())
}

/// The database URL trimmed, then it must begin with a scheme the pipeline URL accepts
/// (`http://`, `https://`, `libsql://` or its alias `turso://`) with something after it.
/// Anything else -- no scheme, another scheme, or nothing after the scheme -- is refused
/// with an error naming where the URL came from (`from`) and never the URL itself: a URL
/// holding the token pasted into its place would otherwise be spelled out in transport
/// errors as the host name.
fn checked_url(url: &str, from: &str) -> Result<String, String> {
    let url = url.trim();
    let rest = ["http://", "https://", "libsql://", "turso://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme));
    let accepted = rest.is_some_and(|rest| !rest.trim_end_matches('/').is_empty());
    if !accepted {
        return Err(format!(
            "fleet: the URL {from} does not start with http://, https://, libsql:// or turso://; set the database URL with one of those schemes"
        ));
    }
    Ok(url.to_owned())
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
        (Some(url), Some(token)) => {
            return Ok(Config {
                url: checked_url(&url, "in CLAUDECAT_FLEET_URL")?,
                token: checked_token(&token, "in CLAUDECAT_FLEET_TOKEN")?,
            })
        }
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
        (Some(url), Some(token)) => Ok(Config {
            url: checked_url(&url, &format!("in {}", path.display()))?,
            token: checked_token(&token, &format!("in {}", path.display()))?,
        }),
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

/// One host's last scheduled wake, as `claudecat_fleet_wake` keeps it. `source` and
/// `from_state` are the display words the round read of the Windows event (see
/// `fleet_wake_timer`); every field but `host` and `recorded_at` is `None` where it cannot
/// be told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeRecord {
    pub host: String,
    pub woke_at: Option<String>,
    pub slept_at: Option<String>,
    pub source: Option<String>,
    pub from_state: Option<String>,
    pub next_at: Option<String>,
    pub recorded_at: String,
}

/// What the patrol watcher was last told of one host's sleep state (`claudecat_fleet_sleep_told`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepTold {
    pub host: String,
    pub state: String,
    pub updated_at: String,
}

/// An `Option<String>` as a pipeline argument: its text, or SQL NULL where it is not known.
fn opt_text_arg(v: &Option<String>) -> Value {
    match v {
        Some(text) => text_arg(text),
        None => json!({"type": "null"}),
    }
}

/// The upsert of one wake record: every value bound, none interpolated.
pub fn upsert_wake_request(record: &WakeRecord) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_WAKE_SQL,
        "args": [
            text_arg(&record.host),
            opt_text_arg(&record.woke_at),
            opt_text_arg(&record.slept_at),
            opt_text_arg(&record.source),
            opt_text_arg(&record.from_state),
            opt_text_arg(&record.next_at),
            text_arg(&record.recorded_at),
        ],
    }})
}

/// One stored wake record from its cells, or `None` where they are not what the table holds
/// (a row another writer left wrong is skipped, never read as a value).
pub(crate) fn wake_reading(row: &Value) -> Option<WakeRecord> {
    let opt = |i: usize| -> Option<Option<String>> {
        match crate::fleet_sessions::cell(row, i) {
            crate::fleet_sessions::Cell::Null => Some(None),
            crate::fleet_sessions::Cell::Text(text) => Some(Some(text)),
            _ => None,
        }
    };
    Some(WakeRecord {
        host: crate::fleet_sessions::cell(row, 0).text()?.to_owned(),
        woke_at: opt(1)?,
        slept_at: opt(2)?,
        source: opt(3)?,
        from_state: opt(4)?,
        next_at: opt(5)?,
        recorded_at: crate::fleet_sessions::cell(row, 6).text()?.to_owned(),
    })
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
        self.pipeline_typed(statements).map_err(|e| e.text)
    }

    /// `pipeline` with the kind of a failure beside its text: the first statement that failed
    /// is the failure of the call.
    pub(crate) fn pipeline_typed(&self, statements: Vec<Value>) -> Result<Vec<Value>, StoreError> {
        self.pipeline_results_typed(statements)?
            .into_iter()
            .collect()
    }

    /// Like `pipeline`, but the results are kept apart: one `Err` per statement Turso
    /// refused (or the reply did not carry), in the statement's own place, so a caller
    /// reading several tables in one request can judge each table on its own result
    /// instead of losing every table to the first failure. Only a call that could not be
    /// made at all -- the database not reached, or a reply that is not JSON -- is an
    /// `Err` of the whole call, since then no statement has a result to judge.
    pub(crate) fn pipeline_results(
        &self,
        statements: Vec<Value>,
    ) -> Result<Vec<Result<Value, String>>, String> {
        Ok(self
            .pipeline_results_typed(statements)
            .map_err(|e| e.text)?
            .into_iter()
            .map(|result| result.map_err(|e| e.text))
            .collect())
    }

    /// What every call above is made of. Every error leaving the store passes `scrub_token`
    /// here or in `UreqHttp::post_typed` -- transport and HTTP texts there, and the statement
    /// and batch-step messages of a pipeline reply here -- so no text a caller prints can hold
    /// the token. The kind is decided in the branch that raised it.
    fn pipeline_results_typed(
        &self,
        statements: Vec<Value>,
    ) -> Result<Vec<Result<Value, StoreError>>, StoreError> {
        let n = statements.len();
        let mut requests = statements;
        requests.push(json!({"type": "close"}));
        let body = json!({"requests": requests}).to_string();
        let reply = self
            .http
            .post_typed(
                &pipeline_url(&self.config.url),
                &self.config.token,
                &body,
                self.timeout,
            )
            .map_err(|mut e| {
                let fallback = e.kind.fixed_text(e.http_status);
                e.text = scrub_token(e.text, &self.config.token, &fallback);
                e
            })?;
        let reply: Value = serde_json::from_str(&reply)
            .map_err(|_| StoreError::other("Turso sent a reply that is not JSON".to_owned()))?;
        // A refused statement and a failed batch step alike: the database's message,
        // scrubbed whole where it holds the token.
        let statement_failed = |msg: &str| StoreError {
            kind: FailKind::StatementRefused,
            http_status: None,
            text: scrub_token(
                format!("{STATEMENT_FAILED}: {msg}"),
                &self.config.token,
                STATEMENT_FAILED,
            ),
        };
        let results = reply["results"].as_array().cloned().unwrap_or_default();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let Some(result) = results.get(i) else {
                out.push(Err(StoreError::other(
                    "Turso reply is missing statement results".to_owned(),
                )));
                continue;
            };
            if result["type"] == "error" {
                out.push(Err(statement_failed(
                    result["error"]["message"]
                        .as_str()
                        .unwrap_or("unknown error"),
                )));
                continue;
            }
            // A batch is `ok` whatever its steps came to: a step that failed says so in
            // `step_errors` only, and is as much a failure as a statement that failed.
            if let Some(failed) = result["response"]["result"]["step_errors"]
                .as_array()
                .and_then(|errors| errors.iter().find(|e| !e.is_null()))
            {
                out.push(Err(statement_failed(
                    failed["message"].as_str().unwrap_or("unknown error"),
                )));
                continue;
            }
            out.push(Ok(result.clone()));
        }
        Ok(out)
    }

    pub fn push(&self, snap: &FleetSnapshot) -> Result<(), String> {
        self.push_typed(snap).map_err(|e| e.text)
    }

    /// `push` with the kind of a failure beside its text, for the push note.
    pub fn push_typed(&self, snap: &FleetSnapshot) -> Result<(), StoreError> {
        let payload = serde_json::to_string(snap).map_err(|e| StoreError {
            kind: FailKind::Other,
            http_status: None,
            text: scrub_token(e.to_string(), &self.config.token, "Turso request failed"),
        })?;
        self.pipeline_typed(vec![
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

    /// Record one host's last scheduled wake, replacing the one it kept.
    pub fn upsert_wake_record(&self, record: &WakeRecord) -> Result<(), String> {
        self.pipeline(vec![execute(CREATE_WAKE_SQL), upsert_wake_request(record)])
            .map(|_| ())
    }

    /// Every host's last scheduled wake. A row whose cells are not what the table holds is
    /// skipped, as `list_sleep_readings` skips its rows.
    pub fn list_wake_records(&self) -> Result<Vec<WakeRecord>, String> {
        let results = self.pipeline(vec![execute(CREATE_WAKE_SQL), execute(SELECT_WAKE_SQL)])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(rows.iter().filter_map(wake_reading).collect())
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
    fn pipeline_results_keep_each_statements_result_apart() {
        // the middle statement was refused: its place holds that error, the statements
        // before and after it keep their own results -- as `pipeline` (above) would lose
        let ok = json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}});
        let m = mock(json!({"results": [
            ok.clone(),
            {"type":"error","error":{"message":"no such column: woke_at"}},
            ok.clone(),
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let results = store(&m)
            .pipeline_results(vec![
                execute(CREATE_SQL),
                execute(SELECT_WAKE_SQL),
                execute(SELECT_SQL),
            ])
            .unwrap();
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok(), "{:?}", results[0]);
        let err = results[1].as_ref().unwrap_err();
        assert!(err.starts_with(STATEMENT_FAILED), "{err}");
        assert!(err.contains("no such column: woke_at"), "{err}");
        assert!(results[2].is_ok(), "{:?}", results[2]);
        // and `pipeline` over the same reply still fails whole, on that statement
        let m2 = mock(json!({"results": [
            ok.clone(),
            {"type":"error","error":{"message":"no such column: woke_at"}},
            ok,
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let err = store(&m2)
            .pipeline(vec![
                execute(CREATE_SQL),
                execute(SELECT_WAKE_SQL),
                execute(SELECT_SQL),
            ])
            .unwrap_err();
        assert!(err.contains("no such column: woke_at"), "{err}");
        // a reply carrying fewer results than statements: the missing places are errors
        // of their own, the carried ones stand
        let m3 = mock(json!({"results": [
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}}
        ]}));
        let results = store(&m3)
            .pipeline_results(vec![execute(CREATE_SQL), execute(SELECT_SQL)])
            .unwrap();
        assert!(results[0].is_ok(), "{:?}", results[0]);
        assert!(
            results[1]
                .as_ref()
                .unwrap_err()
                .contains("missing statement results"),
            "{:?}",
            results[1]
        );
    }

    #[test]
    fn a_delayed_older_wake_record_does_not_replace_the_newer_one() {
        // both `recorded_at` sides are RFC 3339 UTC of one fixed width, so the text
        // comparison in `UPSERT_WAKE_SQL` is a time comparison
        for secs in [0u64, 1_796_900_000, 4_102_444_800] {
            let text = crate::fleet::rfc3339_utc(secs);
            assert_eq!(text.len(), 20, "{text}");
            assert!(text.ends_with('Z'), "{text}");
        }
        assert!(
            crate::fleet::rfc3339_utc(1_796_900_000) < crate::fleet::rfc3339_utc(1_796_900_060),
            "the fixed-width texts order as the times do"
        );
        assert!(
            UPSERT_WAKE_SQL
                .contains("WHERE excluded.recorded_at >= claudecat_fleet_wake.recorded_at"),
            "{UPSERT_WAKE_SQL}"
        );
        // really executed, not compared with itself: newer first, then an older record
        // written late, then one of the same time, then a newer one
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_WAKE_SQL).unwrap();
        let upsert = |woke: &str, recorded: &str| {
            conn.execute(
                UPSERT_WAKE_SQL,
                rusqlite::params![
                    "alpha",
                    woke,
                    rusqlite::types::Value::Null,
                    "計時器",
                    "睡眠",
                    rusqlite::types::Value::Null,
                    recorded,
                ],
            )
            .unwrap();
        };
        let stored = |conn: &rusqlite::Connection| {
            conn.query_row(
                "SELECT woke_at, recorded_at FROM claudecat_fleet_wake WHERE host = 'alpha'",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap()
        };
        upsert("2026-12-11T02:30:00Z", "2026-12-11T02:31:00Z");
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T02:30:00Z".to_owned(),
                "2026-12-11T02:31:00Z".to_owned()
            )
        );
        // older reading, written late: the newer record stands
        upsert("2026-12-11T01:30:00Z", "2026-12-11T01:31:00Z");
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T02:30:00Z".to_owned(),
                "2026-12-11T02:31:00Z".to_owned()
            ),
            "the delayed older record replaced nothing"
        );
        // not older: the same reading time replaces, as does a newer one
        upsert("2026-12-11T02:45:00Z", "2026-12-11T02:31:00Z");
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T02:45:00Z".to_owned(),
                "2026-12-11T02:31:00Z".to_owned()
            )
        );
        upsert("2026-12-11T03:30:00Z", "2026-12-11T03:31:00Z");
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T03:30:00Z".to_owned(),
                "2026-12-11T03:31:00Z".to_owned()
            )
        );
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
    fn a_wake_record_binds_its_values_and_null_for_what_cannot_be_told() {
        let record = WakeRecord {
            host: "alpha".into(),
            woke_at: Some("2026-12-11T02:30:00Z".into()),
            slept_at: None,
            source: Some("計時器".into()),
            from_state: Some("睡眠".into()),
            next_at: Some("2026-12-11T03:00:00Z".into()),
            recorded_at: "2026-12-11T02:31:00Z".into(),
        };
        let req = upsert_wake_request(&record);
        assert_eq!(req["stmt"]["sql"], UPSERT_WAKE_SQL);
        assert_eq!(
            req["stmt"]["args"],
            json!([
                {"type":"text","value":"alpha"},
                {"type":"text","value":"2026-12-11T02:30:00Z"},
                {"type":"null"},
                {"type":"text","value":"計時器"},
                {"type":"text","value":"睡眠"},
                {"type":"text","value":"2026-12-11T03:00:00Z"},
                {"type":"text","value":"2026-12-11T02:31:00Z"}
            ])
        );
        // a bad row (an integer slept_at) is skipped, a null-heavy one is read
        let m = mock(json!({"results":[
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
            {"type":"ok","response":{"type":"execute","result":{
                "cols":[],"rows":[
                    [{"type":"text","value":"alpha"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"text","value":"2026-12-11T02:31:00Z"}],
                    [{"type":"text","value":"beta"},{"type":"null"},{"type":"integer","value":"3"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"text","value":"2026-12-11T02:31:00Z"}]
                ]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let records = store(&m).list_wake_records().unwrap();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].host, "alpha");
        assert_eq!(records[0].woke_at, None);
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

    /// Whitespace around the token is trimmed, from the environment and from cort's file
    /// alike: a pasted `"TOKEN\n"` is used as `"TOKEN"`, and the header carries no more
    /// than the trimmed token.
    #[test]
    fn config_trims_whitespace_around_the_token() {
        let env = |k: &str| match k {
            "CLAUDECAT_FLEET_URL" => Some("turso://x.io".to_owned()),
            "CLAUDECAT_FLEET_TOKEN" => Some("TOKEN\n".to_owned()),
            _ => None,
        };
        assert_eq!(resolve_config(&env).unwrap().token, "TOKEN");
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().to_string_lossy().into_owned();
        fs::write(
            t.path().join("turso-memory.json"),
            r#"{"url":"turso://file.io","token":"  FILE-TOKEN\n"}"#,
        )
        .unwrap();
        let env = move |k: &str| (k == "CORT_MEMORY_DIR").then(|| dir.clone());
        assert_eq!(resolve_config(&env).unwrap().token, "FILE-TOKEN");
    }

    /// A token holding anything but visible ASCII -- a newline inside it, a non-ASCII
    /// character, or nothing but whitespace -- is refused, from the environment and from
    /// cort's file alike: the error names where the token came from and holds none of
    /// the token itself (not its hidden character, nor a raw newline of its own).
    #[test]
    fn config_refuses_a_token_it_cannot_send_without_printing_it() {
        // The error names where the token came from (`source`) and holds none of it.
        let check = |err: &str, source: &str, token: &str| {
            assert!(err.contains(source), "{token:?}: {err}");
            assert!(!err.contains(token), "{token:?}: {err}");
            assert!(!err.contains('Ø'), "{token:?}: {err}");
            assert!(!err.contains('\n'), "{token:?}: {err}");
        };
        for token in ["TO\nKEN", "TØKEN", " \n\t "] {
            let env = |k: &str| match k {
                "CLAUDECAT_FLEET_URL" => Some("turso://x.io".to_owned()),
                "CLAUDECAT_FLEET_TOKEN" => Some(token.to_owned()),
                _ => None,
            };
            check(
                &resolve_config(&env).unwrap_err(),
                "CLAUDECAT_FLEET_TOKEN",
                token,
            );
            let t = tempfile::tempdir().unwrap();
            let path = t.path().join("turso-memory.json");
            fs::write(
                &path,
                format!(
                    r#"{{"url":"turso://file.io","token":{}}}"#,
                    serde_json::to_string(token).unwrap()
                ),
            )
            .unwrap();
            let dir = t.path().to_string_lossy().into_owned();
            let env = move |k: &str| (k == "CORT_MEMORY_DIR").then(|| dir.clone());
            check(
                &resolve_config(&env).unwrap_err(),
                &path.display().to_string(),
                token,
            );
        }
    }

    /// A token holding `://` -- a URL pasted into the token's place, the two swapped --
    /// is refused from the environment and from cort's file alike, naming where it came
    /// from and holding none of the token (no marker of it stands in the error).
    #[test]
    fn config_refuses_a_token_that_looks_like_a_url_without_printing_it() {
        let token = "https://MARKER-TOKEN.example.io";
        let env = |k: &str| match k {
            "CLAUDECAT_FLEET_URL" => Some("turso://x.io".to_owned()),
            "CLAUDECAT_FLEET_TOKEN" => Some(token.to_owned()),
            _ => None,
        };
        let err = resolve_config(&env).unwrap_err();
        assert!(err.contains("CLAUDECAT_FLEET_TOKEN"), "{err}");
        assert!(!err.contains(token), "{err}");
        assert!(!err.contains("MARKER-TOKEN"), "{err}");
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("turso-memory.json");
        fs::write(
            &path,
            format!(
                r#"{{"url":"turso://file.io","token":{}}}"#,
                serde_json::to_string(token).unwrap()
            ),
        )
        .unwrap();
        let dir = t.path().to_string_lossy().into_owned();
        let env = move |k: &str| (k == "CORT_MEMORY_DIR").then(|| dir.clone());
        let err = resolve_config(&env).unwrap_err();
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(!err.contains(token), "{err}");
        assert!(!err.contains("MARKER-TOKEN"), "{err}");
    }

    /// A URL with no accepted scheme -- another scheme, or the token pasted into the
    /// URL's place with no scheme at all -- is refused from the environment and from
    /// cort's file alike, naming where it came from and holding none of the URL.
    #[test]
    fn config_refuses_a_url_without_an_accepted_scheme_without_printing_it() {
        for url in ["ftp://MARKER-URL.example.io", "MARKER-URL-TOKEN"] {
            let env = |k: &str| match k {
                "CLAUDECAT_FLEET_URL" => Some(url.to_owned()),
                "CLAUDECAT_FLEET_TOKEN" => Some("TOKEN".to_owned()),
                _ => None,
            };
            let err = resolve_config(&env).unwrap_err();
            assert!(err.contains("CLAUDECAT_FLEET_URL"), "{url}: {err}");
            assert!(!err.contains(url), "{url}: {err}");
            assert!(!err.contains("MARKER-URL"), "{url}: {err}");
            let t = tempfile::tempdir().unwrap();
            let path = t.path().join("turso-memory.json");
            fs::write(
                &path,
                format!(
                    r#"{{"url":{},"token":"FILE-TOKEN"}}"#,
                    serde_json::to_string(url).unwrap()
                ),
            )
            .unwrap();
            let dir = t.path().to_string_lossy().into_owned();
            let env = move |k: &str| (k == "CORT_MEMORY_DIR").then(|| dir.clone());
            let err = resolve_config(&env).unwrap_err();
            assert!(err.contains(&path.display().to_string()), "{url}: {err}");
            assert!(!err.contains(url), "{url}: {err}");
            assert!(!err.contains("MARKER-URL"), "{url}: {err}");
        }
        // the accepted schemes still resolve, from either source
        for url in [
            "http://127.0.0.1:9",
            "https://db.example.io",
            "libsql://db.example.io",
            "turso://db.example.io",
        ] {
            let env = |k: &str| match k {
                "CLAUDECAT_FLEET_URL" => Some(url.to_owned()),
                "CLAUDECAT_FLEET_TOKEN" => Some("TOKEN".to_owned()),
                _ => None,
            };
            assert_eq!(resolve_config(&env).unwrap().url, url, "{url}");
        }
    }

    /// Whatever a transport error says, where it holds the token the whole text is
    /// replaced by our fixed sentence: ureq answers a header value it cannot send by
    /// spelling the whole header line, token included.
    #[test]
    fn a_transport_error_holding_the_token_is_replaced_whole() {
        let err = UreqHttp
            .post(
                "http://127.0.0.1:9/v2/pipeline",
                "BAD\nMARKER-TOKEN",
                "{}",
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert_eq!(err, "cannot reach Turso", "{err}");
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
