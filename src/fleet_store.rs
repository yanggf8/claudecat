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
/// power scheme in seconds -- automatic sleep, hibernate and the unattended sleep timeout --
/// `NULL` where a value could not be read (never 0 for "cannot tell"),
/// and when sleep or hibernate was last read. The unattended timeout is not a third way to
/// fall asleep when idle (Windows applies it only after the machine was woken with nobody at
/// it); it is kept as a fact of its own and never decides the sleep state. Its own
/// table, not a field of the snapshot payload: the payload is rewritten by every push -- the
/// gate's automatic push every minute, and a binary too old to know the field -- so a reading
/// kept there would be erased by the next push that did not take one, while this table is
/// written only by the throttled refresh (`fleet_cmd`) and read only by the patrol, and a
/// binary that has never heard of it neither reads nor writes it.
pub const CREATE_SLEEP_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sleep (host TEXT PRIMARY KEY, sleep_secs INTEGER, hibernate_secs INTEGER, read_at TEXT NOT NULL, unattended_sleep_secs INTEGER)";
/// A value this reading could not tell (bound `NULL`) never overwrites a stored one:
/// `COALESCE` keeps the last known number, so what cannot be read does not erase what was
/// read. `read_at` dates the last reading in which sleep or hibernate was read (a partial
/// reading of either moves it); a reading that told only the unattended timeout deliberately
/// leaves `read_at` standing -- moving it would make the stored sleep and hibernate numbers
/// look freshly read when this reading never read them. (All three unknown is never written
/// at all -- see `fleet_cmd::refresh_sleep_reading_with`.)
pub const UPSERT_SLEEP_SQL: &str = "INSERT INTO claudecat_fleet_sleep (host, sleep_secs, hibernate_secs, read_at, unattended_sleep_secs) VALUES (?, ?, ?, ?, ?) ON CONFLICT(host) DO UPDATE SET sleep_secs = COALESCE(excluded.sleep_secs, claudecat_fleet_sleep.sleep_secs), hibernate_secs = COALESCE(excluded.hibernate_secs, claudecat_fleet_sleep.hibernate_secs), unattended_sleep_secs = COALESCE(excluded.unattended_sleep_secs, claudecat_fleet_sleep.unattended_sleep_secs), read_at = CASE WHEN excluded.sleep_secs IS NOT NULL OR excluded.hibernate_secs IS NOT NULL THEN excluded.read_at ELSE claudecat_fleet_sleep.read_at END";
pub const SELECT_SLEEP_SQL: &str =
    "SELECT host, sleep_secs, hibernate_secs, read_at, unattended_sleep_secs FROM claudecat_fleet_sleep ORDER BY host";
/// What the patrol watcher was last told of one always-on host's sleep state, kept in Turso
/// (`claudecat_fleet_sleep_told`) so that both patrol hosts see the same last-told state and a
/// takeover does not tell it again. `state` is `sleep`, `never` or `unknown` -- the kind only,
/// never the minutes: a changed number of minutes that still sleeps is the same state.
pub const CREATE_SLEEP_TOLD_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sleep_told (host TEXT PRIMARY KEY, state TEXT NOT NULL, updated_at TEXT NOT NULL)";
pub const SELECT_SLEEP_TOLD_SQL: &str =
    "SELECT host, state, updated_at FROM claudecat_fleet_sleep_told ORDER BY host";
pub const UPSERT_SLEEP_TOLD_SQL: &str = "INSERT INTO claudecat_fleet_sleep_told (host, state, updated_at) VALUES (?, ?, ?) ON CONFLICT(host) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at";
pub const DELETE_SLEEP_TOLD_SQL: &str = "DELETE FROM claudecat_fleet_sleep_told WHERE host = ?";
/// What the patrol watcher was last told of one host's scheduled wakes
/// (`claudecat_fleet_wake_told`): one row per host and kind -- `first` (the first wake by
/// the host's own task; `value` is `woke`) and `missed` (the missed start last told; its
/// epoch second, as text). Its own table, not synthetic rows of `claudecat_fleet_sleep_told`:
/// the build before scheduled-wake notices deletes every sleep-told row whose host is not on
/// the always-on list, so wake-told rows kept there would be forgotten by an older patrol and
/// told again and again while two builds take turns; a table the older build never names
/// cannot be deleted by it. No constraint beyond the primary key (host, kind).
pub const CREATE_WAKE_TOLD_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_wake_told (host TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY (host, kind))";
pub const SELECT_WAKE_TOLD_SQL: &str =
    "SELECT host, kind, value, updated_at FROM claudecat_fleet_wake_told ORDER BY host, kind";
pub const UPSERT_WAKE_TOLD_SQL: &str = "INSERT INTO claudecat_fleet_wake_told (host, kind, value, updated_at) VALUES (?, ?, ?, ?) ON CONFLICT(host, kind) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at";
pub const DELETE_WAKE_TOLD_SQL: &str =
    "DELETE FROM claudecat_fleet_wake_told WHERE host = ? AND kind = ?";
/// One host's last scheduled wake (`fleet_wake_timer`): when it woke and went to sleep, what
/// woke it and from which state, the task's next start then, whether anyone was logged on
/// to Windows interactively when the round read it (`1`/`0`, `NULL` where that could not be
/// told), whether a wake by this program's own scheduled task has ever been recorded for
/// the host (`own_task_wake_seen`, `1` once seen -- no later record, by any writer, may
/// clear it: every upsert below takes the maximum of the stored and the incoming value,
/// and a writer too old to know the column never names it), and when the round recorded it
/// (RFC 3339 UTC; `NULL` where a thing cannot be told -- never an empty string for that). Its
/// own table, one row per host replaced each round: the snapshot payload is rewritten by every
/// push, so a wake kept there would be erased by the next push that did not take one.
/// `recorded_at` is the time the record's reading was taken, not of the write: a write delayed
/// by retries or by a slow network carries the reading's time, so an older reading arriving
/// late must not replace a newer record. Both sides of the comparison in `UPSERT_WAKE_SQL`
/// are RFC 3339 UTC of one fixed width (`fleet::rfc3339_utc`: `YYYY-MM-DDTHH:MM:SSZ`, always
/// 20 characters), so comparing them as text is comparing them as times.
pub const CREATE_WAKE_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_wake (host TEXT PRIMARY KEY, woke_at TEXT, slept_at TEXT, source TEXT, from_state TEXT, next_at TEXT, recorded_at TEXT NOT NULL, interactive_logged_on INTEGER, own_task_wake_seen INTEGER)";
/// Replace the stored wake only where the new `recorded_at` is not older than the stored
/// one: a delayed older record (`excluded.recorded_at` below the stored reading time) leaves
/// the newer record standing. The logon state is this reading's own, never `COALESCE`d with
/// the earlier one: a reading that could not tell it (bound `NULL`) stores `NULL`, so a
/// stored `false` from an earlier round is not kept standing as the current fact.
pub const UPSERT_WAKE_SQL: &str = "INSERT INTO claudecat_fleet_wake (host, woke_at, slept_at, source, from_state, next_at, recorded_at, interactive_logged_on, own_task_wake_seen) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(host) DO UPDATE SET woke_at = excluded.woke_at, slept_at = excluded.slept_at, source = excluded.source, from_state = excluded.from_state, next_at = excluded.next_at, recorded_at = excluded.recorded_at, interactive_logged_on = excluded.interactive_logged_on, own_task_wake_seen = MAX(COALESCE(excluded.own_task_wake_seen, 0), COALESCE(claudecat_fleet_wake.own_task_wake_seen, 0)) WHERE excluded.recorded_at >= claudecat_fleet_wake.recorded_at";
/// Replace only the exact stored record read back: the one `upsert_wake_record` writes where
/// the stored `recorded_at` is in the future (the host's clock was ahead and was set back),
/// so a later round, on the right clock, can replace a record dated from the future while a
/// delayed older record still cannot replace a newer one that is not in the future.
pub const UPSERT_WAKE_FORCE_SQL: &str = "INSERT INTO claudecat_fleet_wake (host, woke_at, slept_at, source, from_state, next_at, recorded_at, interactive_logged_on, own_task_wake_seen) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(host) DO UPDATE SET woke_at = excluded.woke_at, slept_at = excluded.slept_at, source = excluded.source, from_state = excluded.from_state, next_at = excluded.next_at, recorded_at = excluded.recorded_at, interactive_logged_on = excluded.interactive_logged_on, own_task_wake_seen = MAX(COALESCE(excluded.own_task_wake_seen, 0), COALESCE(claudecat_fleet_wake.own_task_wake_seen, 0)) WHERE claudecat_fleet_wake.recorded_at = ?";
pub const SELECT_WAKE_SQL: &str =
    "SELECT host, woke_at, slept_at, source, from_state, next_at, recorded_at, interactive_logged_on, own_task_wake_seen FROM claudecat_fleet_wake ORDER BY host";
pub const SELECT_WAKE_ONE_SQL: &str =
    "SELECT host, woke_at, slept_at, source, from_state, next_at, recorded_at, interactive_logged_on, own_task_wake_seen FROM claudecat_fleet_wake WHERE host = ?";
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
/// automatic sleep, hibernate and unattended sleep timeouts of the active power scheme in
/// seconds (`0` is never), `None` where a value could not be told -- never 0 for that -- and
/// `read_at`: when sleep or hibernate was last read (RFC 3339 UTC), so a partial reading of
/// either moves it even though the value it could not tell keeps its old number, while a
/// reading that told only the unattended timeout leaves it standing (see `UPSERT_SLEEP_SQL`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepReading {
    pub host: String,
    pub sleep_secs: Option<u64>,
    pub hibernate_secs: Option<u64>,
    pub read_at: String,
    pub unattended_sleep_secs: Option<u64>,
}

/// What one sleep reading (or the lack of one) says about a host sleeping when idle: it will
/// sleep after the shorter non-`never` of the sleep and hibernate timeouts (the sleep one wins
/// a tie), it never sleeps (both read and both `never`), or it cannot be told (no reading, or
/// one of the two not read -- a value that is not known is never taken as `never`). The
/// unattended sleep timeout decides nothing here: Windows applies it only after the machine
/// was woken with nobody at it (a timer, the network), never as a way to fall asleep when
/// idle, so a machine with sleep and hibernate both `never` and an unattended timeout set is
/// awake all day. It is carried as a fact of its own (`unattended_sleep_secs`, shown by
/// `fleet_view`), and an unknown unattended value changes no state.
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
/// `fleet_wake_timer`); `interactive_logged_on` is whether anyone was logged on to
/// Windows interactively at that reading; `own_task_wake_seen` is whether a wake by this
/// program's own scheduled task has ever been recorded for the host -- it only ever goes
/// from `false` to `true` (see the upserts above), so a later record of another wake
/// cannot take the fact back. Every field but `host`, `recorded_at` and
/// `own_task_wake_seen` is `None` where it cannot be told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeRecord {
    pub host: String,
    pub woke_at: Option<String>,
    pub slept_at: Option<String>,
    pub source: Option<String>,
    pub from_state: Option<String>,
    pub next_at: Option<String>,
    pub recorded_at: String,
    pub interactive_logged_on: Option<bool>,
    pub own_task_wake_seen: bool,
}

/// What the patrol watcher was last told of one host's sleep state (`claudecat_fleet_sleep_told`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepTold {
    pub host: String,
    pub state: String,
    pub updated_at: String,
}

/// What the patrol watcher was last told of one host's scheduled wakes
/// (`claudecat_fleet_wake_told`): `kind` is `first` or `missed`, `value` what that kind
/// last told (see `CREATE_WAKE_TOLD_SQL`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeTold {
    pub host: String,
    pub kind: String,
    pub value: String,
    pub updated_at: String,
}

/// An `Option<String>` as a pipeline argument: its text, or SQL NULL where it is not known.
fn opt_text_arg(v: &Option<String>) -> Value {
    match v {
        Some(text) => text_arg(text),
        None => json!({"type": "null"}),
    }
}

/// `interactive_logged_on` as a pipeline argument: 1/0 where told, SQL NULL where not.
fn opt_bool_arg(v: Option<bool>) -> Value {
    match v {
        Some(true) => int_arg(1),
        Some(false) => int_arg(0),
        None => json!({"type": "null"}),
    }
}

fn wake_args(record: &WakeRecord) -> Vec<Value> {
    vec![
        text_arg(&record.host),
        opt_text_arg(&record.woke_at),
        opt_text_arg(&record.slept_at),
        opt_text_arg(&record.source),
        opt_text_arg(&record.from_state),
        opt_text_arg(&record.next_at),
        text_arg(&record.recorded_at),
        opt_bool_arg(record.interactive_logged_on),
        json!({"type": "integer", "value": if record.own_task_wake_seen { "1" } else { "0" }}),
    ]
}

/// The upsert of one wake record: every value bound, none interpolated.
pub fn upsert_wake_request(record: &WakeRecord) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_WAKE_SQL,
        "args": wake_args(record),
    }})
}

/// The force upsert of `UPSERT_WAKE_FORCE_SQL`: the same record, plus the stored
/// `recorded_at` it may replace (bound, like every value here).
pub(crate) fn force_upsert_wake_request(record: &WakeRecord, expected_recorded_at: &str) -> Value {
    let mut args = wake_args(record);
    args.push(text_arg(expected_recorded_at));
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_WAKE_FORCE_SQL,
        "args": args,
    }})
}

/// The one stored wake record of a host, by host (bound).
pub(crate) fn select_wake_one_request(host: &str) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": SELECT_WAKE_ONE_SQL,
        "args": [text_arg(host)],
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
    // The logon state (column 7) is the newest column: a reply without it (a row of a
    // table made before it, read through a select that does not name it) reads as not
    // told, never as a row that cannot be read.
    let logged_on = match crate::fleet_sessions::cell(row, 7) {
        crate::fleet_sessions::Cell::Null | crate::fleet_sessions::Cell::Missing => Some(None),
        crate::fleet_sessions::Cell::Integer(1) => Some(Some(true)),
        crate::fleet_sessions::Cell::Integer(0) => Some(Some(false)),
        _ => None,
    }?;
    let source = opt(3)?;
    // `own_task_wake_seen` (column 8) is newer still: a row made before it (or left
    // `NULL` by a writer too old to know it) has not seen the fact -- missing or NULL
    // column is not seen, never read out of the row's `source` words (an older writer's
    // `計時器` came from owner/context holding our name, which is never proof).
    let own_seen = match crate::fleet_sessions::cell(row, 8) {
        crate::fleet_sessions::Cell::Integer(1) => Some(true),
        crate::fleet_sessions::Cell::Integer(0) => Some(false),
        crate::fleet_sessions::Cell::Null | crate::fleet_sessions::Cell::Missing => Some(false),
        _ => None,
    }?;
    Some(WakeRecord {
        host: crate::fleet_sessions::cell(row, 0).text()?.to_owned(),
        woke_at: opt(1)?,
        slept_at: opt(2)?,
        source,
        from_state: opt(4)?,
        next_at: opt(5)?,
        recorded_at: crate::fleet_sessions::cell(row, 6).text()?.to_owned(),
        interactive_logged_on: logged_on,
        own_task_wake_seen: own_seen,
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
            opt_int_arg(reading.unattended_sleep_secs),
        ],
    }})
}

/// One stored sleep reading from its cells, or `None` where they are not what the table
/// holds (a row another writer left wrong is skipped, never read as a value).
pub(crate) fn sleep_reading(row: &Value) -> Option<SleepReading> {
    let secs = |i: usize| -> Option<Option<u64>> {
        match crate::fleet_sessions::cell(row, i) {
            // `Missing` (a reply without the column -- a table or writer made before
            // `unattended_sleep_secs`, column 4) reads as not told, never as 0.
            crate::fleet_sessions::Cell::Null | crate::fleet_sessions::Cell::Missing => Some(None),
            crate::fleet_sessions::Cell::Integer(n) => u64::try_from(n).ok().map(Some),
            _ => None,
        }
    };
    Some(SleepReading {
        host: crate::fleet_sessions::cell(row, 0).text()?.to_owned(),
        sleep_secs: secs(1)?,
        hibernate_secs: secs(2)?,
        read_at: crate::fleet_sessions::cell(row, 3).text()?.to_owned(),
        unattended_sleep_secs: secs(4)?,
    })
}

pub struct Store<'a, H: Http> {
    pub config: Config,
    pub http: &'a H,
    pub timeout: Duration,
}

/// Whether a statement error says that a column does not exist, in SQLite's own words:
/// a `SELECT` naming it is refused with `no such column: <name>`, an `INSERT` naming it
/// with `table <t> has no column named <name>` -- the two shapes differ, and both are
/// matched here (and only here), so no other refusal is mistaken for a missing column.
pub(crate) fn missing_column(error: &str) -> bool {
    error.contains("no such column") || error.contains("has no column named")
}

/// The snapshots in the result of `SELECT_SQL`.
pub(crate) fn snapshot_rows(result: &Value) -> Vec<Row> {
    let rows = result["response"]["result"]["rows"]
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
    out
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
        Ok(snapshot_rows(&results[1]))
    }

    /// Send `statements` (a `CREATE` and the one statement that needs the new columns of
    /// one table) as they are. Only where the database answers that a column does not
    /// exist -- SQLite's words differ by statement kind: a `SELECT` is refused with
    /// `no such column: <name>`, an `INSERT` with `table <t> has no column named <name>`
    /// (both seen against a real SQLite) -- does `ensure` add the missing columns, and
    /// the statements go once more. Any other error comes back as it is, with no second
    /// try, so a table that already has the columns costs exactly the one call it cost
    /// before the columns existed. The refused statement wrote nothing (the `CREATE`
    /// beside it is `IF NOT EXISTS`, a no-op on a table that is already there), so
    /// sending an `INSERT` again after adding its column is safe.
    fn pipeline_adding_columns(
        &self,
        statements: Vec<Value>,
        ensure: impl Fn(&Self) -> Result<(), String>,
    ) -> Result<Vec<Value>, String> {
        match self.pipeline(statements.clone()) {
            Ok(results) => Ok(results),
            Err(e) if missing_column(&e) => {
                ensure(self)?;
                self.pipeline(statements)
            }
            Err(e) => Err(e),
        }
    }

    /// The sleep table carries `unattended_sleep_secs`: a table made before the column
    /// has none (its `CREATE` above does not add one), and every statement naming it
    /// would be refused. Read the columns (`pragma_table_info`, as the wake table
    /// reads its own) and add the column if it is missing; another writer adding it
    /// at the same moment reads as a duplicate column, which is the column there. A
    /// writer too old to know the column never names it and leaves it standing.
    pub fn ensure_sleep_unattended_column(&self) -> Result<(), String> {
        let results = self.pipeline(vec![
            execute(CREATE_SLEEP_SQL),
            execute("SELECT name FROM pragma_table_info('claudecat_fleet_sleep')"),
        ])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the sleep table".to_owned())?;
        if rows
            .iter()
            .any(|row| crate::fleet_sessions::cell(row, 0).text() == Some("unattended_sleep_secs"))
        {
            return Ok(());
        }
        match self.pipeline(vec![execute(
            "ALTER TABLE claudecat_fleet_sleep ADD COLUMN unattended_sleep_secs INTEGER",
        )]) {
            Ok(_) => Ok(()),
            Err(e) if e.contains("duplicate column") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Record one host's sleep reading: a value it read replaces the stored one, a value it
    /// could not tell (`None`, bound `NULL`) leaves the stored one standing (`UPSERT_SLEEP_SQL`).
    pub fn upsert_sleep_reading(&self, reading: &SleepReading) -> Result<(), String> {
        self.pipeline_adding_columns(
            vec![execute(CREATE_SLEEP_SQL), upsert_sleep_request(reading)],
            Store::ensure_sleep_unattended_column,
        )
        .map(|_| ())
    }

    /// Every host's last sleep reading. A row whose cells are not what the table holds is
    /// skipped, as `list` skips a snapshot it cannot read: the patrol then says nothing of
    /// that host, which is never a failure of the round.
    pub fn list_sleep_readings(&self) -> Result<Vec<SleepReading>, String> {
        let results = self.pipeline_adding_columns(
            vec![execute(CREATE_SLEEP_SQL), execute(SELECT_SLEEP_SQL)],
            Store::ensure_sleep_unattended_column,
        )?;
        // A reply without the rows is an error, not an empty table: read as empty, every
        // always-on host would be told 讀不到.
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the sleep table".to_owned())?;
        Ok(rows.iter().filter_map(sleep_reading).collect())
    }

    /// Every host's last sleep reading, in the one request `list_sleep_readings` sent
    /// before it learnt to add the column: no column is added and nothing is sent again,
    /// so a table without `unattended_sleep_secs` refuses this read as any failed read
    /// there. For a caller that cannot wait on the adding calls -- the patrol's read
    /// before its round, whose result is not yet saved: a step with a deadline later in
    /// the round adds the column, and the next round reads it here.
    pub fn list_sleep_readings_without_adding_columns(&self) -> Result<Vec<SleepReading>, String> {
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

    /// The wake table carries `interactive_logged_on` and `own_task_wake_seen`: a table
    /// made before either column has none (its `CREATE` above does not add one), and
    /// every statement naming it would be refused. Read the columns
    /// (`pragma_table_info`, as the sessions table reads its own) and add each column
    /// that is missing, appended after the ones there are; another writer adding it at
    /// the same moment reads as a duplicate column, which is the column there.
    pub fn ensure_wake_columns(&self) -> Result<(), String> {
        let results = self.pipeline(vec![
            execute(CREATE_WAKE_SQL),
            execute("SELECT name FROM pragma_table_info('claudecat_fleet_wake')"),
        ])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the wake table".to_owned())?;
        for column in ["interactive_logged_on", "own_task_wake_seen"] {
            if rows
                .iter()
                .any(|row| crate::fleet_sessions::cell(row, 0).text() == Some(column))
            {
                continue;
            }
            match self.pipeline(vec![execute(&format!(
                "ALTER TABLE claudecat_fleet_wake ADD COLUMN {column} INTEGER"
            ))]) {
                Ok(_) => {}
                Err(e) if e.contains("duplicate column") => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Record one host's last scheduled wake, replacing the one it kept. A record the
    /// guarded upsert refuses -- the stored `recorded_at` is newer, the reading arriving
    /// late -- is an `Err`, not a silent success (its affected row count is 0): the
    /// round says so and tries again on its own terms. One exception replaces: a stored
    /// record dated in the future (this host's clock was ahead and was set back) is
    /// replaced -- only that exact stored record (`UPSERT_WAKE_FORCE_SQL`) -- so a later
    /// round on the right clock is not refused until the wall clock reaches the future
    /// time. A stored record is in the future against this machine's clock now.
    pub fn upsert_wake_record(&self, record: &WakeRecord) -> Result<(), String> {
        // Sent as it is first: only a missing-column refusal adds the columns and sends
        // it once more (`pipeline_adding_columns`), and a refused insert wrote nothing,
        // so the resend cannot write the record twice. The read-back and the force
        // upsert below need no such care: the first send standing means the columns
        // are there.
        let results = self.pipeline_adding_columns(
            vec![execute(CREATE_WAKE_SQL), upsert_wake_request(record)],
            Store::ensure_wake_columns,
        )?;
        if crate::fleet_sessions::affected_rows(&results[1])? > 0 {
            return Ok(());
        }
        let refused = |stored: Option<&WakeRecord>| {
            format!(
                "the wake record was refused: a newer record stands (recorded_at {}); this record ({}) is older",
                stored
                    .map(|s| s.recorded_at.as_str())
                    .unwrap_or("讀不到"),
                record.recorded_at
            )
        };
        let results = self.pipeline(vec![
            execute(CREATE_WAKE_SQL),
            select_wake_one_request(&record.host),
        ])?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the wake table".to_owned())?;
        let Some(stored) = rows.first().and_then(wake_reading) else {
            return Err(refused(None));
        };
        let future = crate::fleet_view::parse_rfc3339_utc(&stored.recorded_at)
            .is_some_and(|at| at > crate::gate::unix_now());
        if !future {
            return Err(refused(Some(&stored)));
        }
        let results = self.pipeline(vec![
            execute(CREATE_WAKE_SQL),
            force_upsert_wake_request(record, &stored.recorded_at),
        ])?;
        if crate::fleet_sessions::affected_rows(&results[1])? > 0 {
            Ok(())
        } else {
            Err(refused(Some(&stored)))
        }
    }

    /// Every host's last scheduled wake. A row whose cells are not what the table holds is
    /// skipped, as `list_sleep_readings` skips its rows.
    pub fn list_wake_records(&self) -> Result<Vec<WakeRecord>, String> {
        let results = self.pipeline_adding_columns(
            vec![execute(CREATE_WAKE_SQL), execute(SELECT_WAKE_SQL)],
            Store::ensure_wake_columns,
        )?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .cloned()
            .ok_or_else(|| "Turso reply is missing the rows of the wake table".to_owned())?;
        Ok(rows.iter().filter_map(wake_reading).collect())
    }

    /// One host's last scheduled wake; `None` where no record stands for it. A row
    /// whose cells are not what the table holds reads as no record, never as a value.
    pub fn wake_record(&self, host: &str) -> Result<Option<WakeRecord>, String> {
        let results = self.pipeline_adding_columns(
            vec![execute(CREATE_WAKE_SQL), select_wake_one_request(host)],
            Store::ensure_wake_columns,
        )?;
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the wake table".to_owned())?;
        Ok(rows.first().and_then(wake_reading))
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

    /// Every host's last-told scheduled wake. A row whose cells are not what the table holds is
    /// skipped, as `list_sleep_told` skips its rows.
    pub fn list_wake_told(&self) -> Result<Vec<WakeTold>, String> {
        let results = self.pipeline(vec![
            execute(CREATE_WAKE_TOLD_SQL),
            execute(SELECT_WAKE_TOLD_SQL),
        ])?;
        // A reply without the rows is an error, not an empty table: read as empty, what
        // was told would be told again.
        let rows = results[1]["response"]["result"]["rows"]
            .as_array()
            .ok_or_else(|| "Turso reply is missing the rows of the wake-told table".to_owned())?;
        let mut told = Vec::new();
        for row in rows {
            let cells = [
                crate::fleet_sessions::cell(row, 0),
                crate::fleet_sessions::cell(row, 1),
                crate::fleet_sessions::cell(row, 2),
                crate::fleet_sessions::cell(row, 3),
            ];
            let (Some(host), Some(kind), Some(value), Some(updated_at)) = (
                cells[0].text(),
                cells[1].text(),
                cells[2].text(),
                cells[3].text(),
            ) else {
                continue;
            };
            told.push(WakeTold {
                host: host.to_owned(),
                kind: kind.to_owned(),
                value: value.to_owned(),
                updated_at: updated_at.to_owned(),
            });
        }
        Ok(told)
    }

    /// Record what the patrol watcher was last told of one host's scheduled wake of `kind`.
    pub fn upsert_wake_told(&self, told: &WakeTold) -> Result<(), String> {
        let upsert = json!({"type": "execute", "stmt": {
            "sql": UPSERT_WAKE_TOLD_SQL,
            "args": [
                text_arg(&told.host),
                text_arg(&told.kind),
                text_arg(&told.value),
                text_arg(&told.updated_at)
            ],
        }});
        self.pipeline(vec![execute(CREATE_WAKE_TOLD_SQL), upsert])
            .map(|_| ())
    }

    /// Forget what the patrol watcher was last told of `host`'s scheduled wake of `kind`:
    /// the host has no wake-timer setting any more, so a setting made for it later starts
    /// from nothing told.
    pub fn delete_wake_told(&self, host: &str, kind: &str) -> Result<(), String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_WAKE_TOLD_SQL,
            "args": [text_arg(host), text_arg(kind)],
        }});
        self.pipeline(vec![execute(CREATE_WAKE_TOLD_SQL), delete])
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
        let upsert = |woke: &str, recorded: &str, own_seen: i64| {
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
                    rusqlite::types::Value::Null,
                    own_seen,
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
        upsert("2026-12-11T02:30:00Z", "2026-12-11T02:31:00Z", 1);
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T02:30:00Z".to_owned(),
                "2026-12-11T02:31:00Z".to_owned()
            )
        );
        // older reading, written late: the newer record stands
        upsert("2026-12-11T01:30:00Z", "2026-12-11T01:31:00Z", 0);
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T02:30:00Z".to_owned(),
                "2026-12-11T02:31:00Z".to_owned()
            ),
            "the delayed older record replaced nothing"
        );
        // not older: the same reading time replaces, as does a newer one
        upsert("2026-12-11T02:45:00Z", "2026-12-11T02:31:00Z", 0);
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T02:45:00Z".to_owned(),
                "2026-12-11T02:31:00Z".to_owned()
            )
        );
        upsert("2026-12-11T03:30:00Z", "2026-12-11T03:31:00Z", 0);
        assert_eq!(
            stored(&conn),
            (
                "2026-12-11T03:30:00Z".to_owned(),
                "2026-12-11T03:31:00Z".to_owned()
            )
        );
        // the own-task fact only ever goes on: the newer records above (bound 0, a
        // wake by something else) replaced the record but not the fact it was first
        // recorded with
        let seen: i64 = conn
            .query_row(
                "SELECT own_task_wake_seen FROM claudecat_fleet_wake WHERE host = 'alpha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seen, 1, "a later record cannot clear the own-wake fact");
        assert!(
            UPSERT_WAKE_SQL.contains(
                "own_task_wake_seen = MAX(COALESCE(excluded.own_task_wake_seen, 0), COALESCE(claudecat_fleet_wake.own_task_wake_seen, 0))"
            ),
            "{UPSERT_WAKE_SQL}"
        );
        assert!(
            UPSERT_WAKE_FORCE_SQL.contains("own_task_wake_seen = MAX("),
            "{UPSERT_WAKE_FORCE_SQL}"
        );
    }

    /// Turso as a queue of replies, one per pipeline call, recording each request body.
    struct QueueHttp {
        replies: RefCell<std::collections::VecDeque<Value>>,
        calls: RefCell<Vec<Value>>,
    }

    impl Http for QueueHttp {
        fn post(
            &self,
            _url: &str,
            _token: &str,
            body: &str,
            _timeout: Duration,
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

    fn exec_at(affected: u64, rows: Value) -> Value {
        json!({"type":"ok","response":{"type":"execute","result":{
            "cols":[],"rows":rows,"affected_row_count":affected}}})
    }

    fn pipeline_reply(results: Vec<Value>) -> Value {
        let mut results = results;
        results.push(json!({"type":"ok","response":{"type":"close"}}));
        json!({"results": results})
    }

    fn wake_row(recorded_at: &str) -> Value {
        json!([
            {"type":"text","value":"alpha"},
            {"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},
            {"type":"text","value":recorded_at},
            {"type":"null"},
            {"type":"null"}
        ])
    }

    fn queue_store(replies: Vec<Value>) -> Store<'static, QueueHttp> {
        // `Store` borrows its `Http`; the queue outlives the store in every test below
        // by leaking one queue per case (a test-only handle, dropped with the process).
        let http: &'static QueueHttp = Box::leak(Box::new(QueueHttp {
            replies: RefCell::new(replies.into_iter().collect()),
            calls: RefCell::default(),
        }));
        Store {
            config: Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http,
            timeout: Duration::from_secs(2),
        }
    }

    #[test]
    fn a_refused_wake_record_is_an_error_and_a_future_one_is_replaced() {
        let record_at = |secs: u64| WakeRecord {
            host: "alpha".into(),
            woke_at: None,
            slept_at: None,
            source: None,
            from_state: None,
            next_at: None,
            recorded_at: crate::fleet::rfc3339_utc(secs),
            interactive_logged_on: None,
            own_task_wake_seen: false,
        };
        let now = crate::gate::unix_now();
        // a record that lands: affected 1, sent as it is in one call -- no column
        // check before it on a table that has the columns
        let st = queue_store(vec![pipeline_reply(vec![
            exec_at(0, json!([])),
            exec_at(1, json!([])),
        ])]);
        let http = st.http;
        st.upsert_wake_record(&record_at(now)).unwrap();
        assert_eq!(
            http.calls.borrow().len(),
            1,
            "the upsert alone: no column check on the normal path"
        );
        // a delayed older record is refused: affected 0 is an error naming the stored
        // record, and no force upsert follows a stored record that is not in the future
        let stored = crate::fleet::rfc3339_utc(now - 3600);
        let st = queue_store(vec![
            pipeline_reply(vec![exec_at(0, json!([])), exec_at(0, json!([]))]),
            pipeline_reply(vec![
                exec_at(0, json!([])),
                exec_at(0, json!([wake_row(&stored)])),
            ]),
        ]);
        let http = st.http;
        let err = st.upsert_wake_record(&record_at(now - 7200)).unwrap_err();
        assert!(err.contains("refused"), "{err}");
        assert!(err.contains(&stored), "{err}");
        assert_eq!(
            http.calls.borrow().len(),
            2,
            "upsert, read back: no force upsert for a past record"
        );
        // the clock 8 h ahead, then right: the stored record (now + 8 h) is in the
        // future, so the record on the right clock replaces exactly that record
        let future = crate::fleet::rfc3339_utc(now + 8 * 3600);
        let st = queue_store(vec![
            pipeline_reply(vec![exec_at(0, json!([])), exec_at(0, json!([]))]),
            pipeline_reply(vec![
                exec_at(0, json!([])),
                exec_at(0, json!([wake_row(&future)])),
            ]),
            pipeline_reply(vec![exec_at(0, json!([])), exec_at(1, json!([]))]),
        ]);
        let http = st.http;
        st.upsert_wake_record(&record_at(now)).unwrap();
        let calls = http.calls.borrow();
        assert_eq!(
            calls.len(),
            3,
            "upsert, read back, force upsert: no column check before any of them"
        );
        let stmt = &calls[2]["requests"][1]["stmt"];
        assert_eq!(stmt["sql"], UPSERT_WAKE_FORCE_SQL);
        assert_eq!(
            stmt["args"][9],
            json!({"type":"text","value":future}),
            "only the future record read back may be replaced"
        );
    }

    /// A missing column (SQLite's two refusals: `no such column` on a `SELECT`,
    /// `has no column named` on an `INSERT`) adds the column and sends the statement
    /// once more; any other refusal is returned as it is, with no second try.
    #[test]
    fn a_missing_column_adds_it_and_sends_once_more_and_another_error_does_not() {
        assert!(missing_column(
            "Turso statement failed: no such column: unattended_sleep_secs"
        ));
        assert!(missing_column(
            "Turso statement failed: table claudecat_fleet_sleep has no column named unattended_sleep_secs"
        ));
        assert!(!missing_column(
            "Turso statement failed: database is locked"
        ));
        assert!(!missing_column("Turso statement failed: no such table: x"));
        let refused = |message: &str| {
            pipeline_reply(vec![
                exec_at(0, json!([])),
                json!({"type":"error","error":{"message":message}}),
            ])
        };
        let ensured_sleep = || {
            vec![
                pipeline_reply(vec![exec_at(0, json!([])), exec_at(0, json!([]))]),
                pipeline_reply(vec![exec_at(0, json!([]))]),
            ]
        };
        let ensured_wake = || {
            vec![
                pipeline_reply(vec![exec_at(0, json!([])), exec_at(0, json!([]))]),
                pipeline_reply(vec![exec_at(0, json!([]))]),
                pipeline_reply(vec![exec_at(0, json!([]))]),
            ]
        };
        let sleep_row = json!([[
            {"type":"text","value":"mgpu"},
            {"type":"integer","value":"900"},
            {"type":"integer","value":"0"},
            {"type":"text","value":"2026-12-11T00:00:00Z"},
            {"type":"integer","value":"120"}
        ]]);
        // a sleep SELECT on an old table: refused, column added, sent once more
        let mut replies = vec![refused("no such column: unattended_sleep_secs")];
        replies.extend(ensured_sleep());
        replies.push(pipeline_reply(vec![
            exec_at(0, json!([])),
            exec_at(0, sleep_row.clone()),
        ]));
        let st = queue_store(replies);
        let http = st.http;
        let readings = st.list_sleep_readings().unwrap();
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].unattended_sleep_secs, Some(120));
        let calls = http.calls.borrow();
        assert_eq!(
            calls.len(),
            4,
            "select, column look, ALTER, select once more"
        );
        assert!(
            calls[2]["requests"][0]["stmt"]["sql"]
                .as_str()
                .unwrap()
                .contains("ADD COLUMN unattended_sleep_secs"),
            "{:?}",
            calls[2]
        );
        drop(calls);
        // a sleep INSERT on an old table: the refusal wrote nothing, so the resend
        // after the ALTER is the one write
        let mut replies = vec![refused(
            "table claudecat_fleet_sleep has no column named unattended_sleep_secs",
        )];
        replies.extend(ensured_sleep());
        replies.push(pipeline_reply(vec![
            exec_at(0, json!([])),
            exec_at(1, json!([])),
        ]));
        let st = queue_store(replies);
        let http = st.http;
        st.upsert_sleep_reading(&SleepReading {
            host: "mgpu".into(),
            sleep_secs: Some(900),
            hibernate_secs: Some(0),
            read_at: "2026-12-11T00:00:00Z".into(),
            unattended_sleep_secs: Some(120),
        })
        .unwrap();
        assert_eq!(
            http.calls.borrow().len(),
            4,
            "insert, column look, ALTER, insert once more"
        );
        // a wake SELECT on an old table, both readers (the list and the one record)
        for one in [false, true] {
            let mut replies = vec![refused("no such column: interactive_logged_on")];
            replies.extend(ensured_wake());
            replies.push(pipeline_reply(vec![
                exec_at(0, json!([])),
                exec_at(0, json!([wake_row("2026-12-11T02:31:00Z")])),
            ]));
            let st = queue_store(replies);
            let http = st.http;
            if one {
                assert!(st.wake_record("alpha").unwrap().is_some());
            } else {
                assert_eq!(st.list_wake_records().unwrap().len(), 1);
            }
            assert_eq!(
                http.calls.borrow().len(),
                5,
                "select, column look, two ALTERs, select once more (one={one})"
            );
        }
        // a wake INSERT on an old table: refused, both columns added, sent once more
        let mut replies = vec![refused(
            "table claudecat_fleet_wake has no column named interactive_logged_on",
        )];
        replies.extend(ensured_wake());
        replies.push(pipeline_reply(vec![
            exec_at(0, json!([])),
            exec_at(1, json!([])),
        ]));
        let st = queue_store(replies);
        let http = st.http;
        st.upsert_wake_record(&WakeRecord {
            host: "alpha".into(),
            woke_at: None,
            slept_at: None,
            source: None,
            from_state: None,
            next_at: None,
            recorded_at: "2026-12-11T02:31:00Z".into(),
            interactive_logged_on: None,
            own_task_wake_seen: false,
        })
        .unwrap();
        assert_eq!(
            http.calls.borrow().len(),
            5,
            "insert, column look, two ALTERs, insert once more"
        );
        // any other refusal: back as it is, one call, no column look and no resend
        // (a second call would find the queue empty and panic)
        for message in ["database is locked", "no such table: claudecat_fleet_wake"] {
            let st = queue_store(vec![refused(message)]);
            let http = st.http;
            let err = st.list_wake_records().unwrap_err();
            assert!(err.contains(message), "{err}");
            assert_eq!(http.calls.borrow().len(), 1, "{message}: no second try");
            let st = queue_store(vec![refused(message)]);
            let http = st.http;
            let err = st
                .upsert_sleep_reading(&SleepReading {
                    host: "mgpu".into(),
                    sleep_secs: Some(1),
                    hibernate_secs: None,
                    read_at: "2026-12-11T00:00:00Z".into(),
                    unattended_sleep_secs: None,
                })
                .unwrap_err();
            assert!(err.contains(message), "{err}");
            assert_eq!(http.calls.borrow().len(), 1, "{message}: no second try");
        }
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
            unattended_sleep_secs: Some(120),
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
                {"type":"text","value":"2026-12-11T00:00:00Z"},
                {"type":"integer","value":"120"}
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
        // each column keeps its stored value where the new one is NULL, and `read_at` moves
        // only where this reading read sleep or hibernate (see the unattended-only case in
        // `an_unattended_only_reading_keeps_the_stored_read_at`)
        for column in ["sleep_secs", "hibernate_secs", "unattended_sleep_secs"] {
            assert!(
                UPSERT_SLEEP_SQL.contains(&format!(
                    "{column} = COALESCE(excluded.{column}, claudecat_fleet_sleep.{column})"
                )),
                "{UPSERT_SLEEP_SQL}"
            );
        }
        assert!(UPSERT_SLEEP_SQL.contains(
            "read_at = CASE WHEN excluded.sleep_secs IS NOT NULL OR excluded.hibernate_secs IS NOT NULL THEN excluded.read_at ELSE claudecat_fleet_sleep.read_at END"
        ));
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
                     cell(json!({"type":"text","value":"2026-12-11T00:00:00Z"})),
                     cell(json!({"type":"integer","value":"120"}))],
                    [cell(json!({"type":"text","value":"old"})),
                     cell(json!({"type":"integer","value":"600"})),
                     cell(json!({"type":"integer","value":"600"})),
                     cell(json!({"type":"text","value":"2026-12-08T00:00:00Z"}))],
                    [cell(json!({"type":"text","value":"red"})),
                     cell(json!({"type":"integer","value":"-5"})),
                     cell(json!({"type":"integer","value":"0"})),
                     cell(json!({"type":"text","value":"2026-12-10T00:00:00Z"}))],
                    [cell(json!({"type":"text","value":"nuc"})),
                     cell(json!({"type":"integer","value":"0"})),
                     cell(json!({"type":"integer","value":"0"})),
                     cell(json!({"type":"text","value":"2026-12-09T00:00:00Z"})),
                     cell(json!({"type":"integer","value":"0"}))]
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
                    unattended_sleep_secs: Some(120),
                },
                SleepReading {
                    host: "old".into(),
                    sleep_secs: Some(600),
                    hibernate_secs: Some(600),
                    read_at: "2026-12-08T00:00:00Z".into(),
                    unattended_sleep_secs: None,
                },
                SleepReading {
                    host: "nuc".into(),
                    sleep_secs: Some(0),
                    hibernate_secs: Some(0),
                    read_at: "2026-12-09T00:00:00Z".into(),
                    unattended_sleep_secs: Some(0),
                },
            ],
            "the row with a negative timeout is skipped, not read as a value"
        );
        let calls = m.calls.borrow();
        assert_eq!(
            calls.len(),
            1,
            "the list alone: no column check on the normal path (the patrol's first read)"
        );
        let list = calls.last().unwrap().2["requests"].as_array().unwrap();
        assert_eq!(list[0]["stmt"]["sql"], CREATE_SLEEP_SQL);
        assert_eq!(list[1]["stmt"]["sql"], SELECT_SLEEP_SQL);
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
                unattended_sleep_secs: Some(0),
            })
            .unwrap();
        let calls = m.calls.borrow();
        assert_eq!(
            calls.len(),
            1,
            "the recording alone, create-then-upsert as before: no column check first"
        );
        let reqs = calls.last().unwrap().2["requests"].as_array().unwrap();
        assert_eq!(reqs[0]["stmt"]["sql"], CREATE_SLEEP_SQL);
        assert_eq!(reqs[1]["stmt"]["sql"], UPSERT_SLEEP_SQL);
    }

    #[test]
    fn a_reading_says_will_sleep_never_or_unknown_and_unknown_is_never_never() {
        let at =
            |sleep: Option<u64>, hibernate: Option<u64>, unattended: Option<u64>| SleepReading {
                host: "mgpu".into(),
                sleep_secs: sleep,
                hibernate_secs: hibernate,
                read_at: "2026-12-11T00:00:00Z".into(),
                unattended_sleep_secs: unattended,
            };
        // the shorter non-never wins; the sleep one wins a tie
        assert_eq!(
            at(Some(1800), Some(900), Some(0)).state(),
            SleepState::WillSleep {
                secs: 900,
                which: "hibernate"
            }
        );
        assert_eq!(
            at(Some(900), Some(900), Some(0)).state(),
            SleepState::WillSleep {
                secs: 900,
                which: "sleep"
            }
        );
        // one known non-never is enough to know it sleeps, the other unread
        assert_eq!(
            at(Some(900), None, None).state(),
            SleepState::WillSleep {
                secs: 900,
                which: "sleep"
            }
        );
        // the unattended timeout is no way to fall asleep when idle: sleep and hibernate
        // both `never` is `never` whatever it holds, and a shorter unattended timeout never
        // wins over sleep -- Windows applies it only after an unattended wake
        assert_eq!(at(Some(0), Some(0), Some(120)).state(), SleepState::Never);
        assert_eq!(
            at(Some(1800), Some(0), Some(120)).state(),
            SleepState::WillSleep {
                secs: 1800,
                which: "sleep"
            }
        );
        assert_eq!(at(Some(0), Some(0), Some(0)).state(), SleepState::Never);
        // anything not read on either side is unknown, never never
        for reading in [
            at(Some(0), None, Some(0)),
            at(None, Some(0), Some(0)),
            at(None, None, None),
            at(Some(0), None, None),
        ] {
            assert_eq!(reading.state(), SleepState::Unknown, "{reading:?}");
        }
        // `never` needs only sleep and hibernate: an unread unattended timeout is nothing
        assert_eq!(at(Some(0), Some(0), None).state(), SleepState::Never);
        assert_eq!(sleep_state(None), SleepState::Unknown);
        assert_eq!(idle_text(45), "45 秒");
        assert_eq!(idle_text(900), "15 分鐘");
        assert_eq!(idle_text(90), "1.5 分鐘");
    }

    /// The state a reading says is exactly what sleep and hibernate alone say, for every
    /// combination of the two and whatever the unattended value (unknown, `0`, or set) --
    /// the patrol's told states and notices therefore match main's for all of them.
    #[test]
    fn the_unattended_value_changes_no_sleep_state_for_any_combination() {
        let at =
            |sleep: Option<u64>, hibernate: Option<u64>, unattended: Option<u64>| SleepReading {
                host: "alpha".into(),
                sleep_secs: sleep,
                hibernate_secs: hibernate,
                read_at: "2026-12-11T00:00:00Z".into(),
                unattended_sleep_secs: unattended,
            };
        for sleep in [None, Some(0), Some(900), Some(1800)] {
            for hibernate in [None, Some(0), Some(600), Some(1800)] {
                let want = at(sleep, hibernate, None).state();
                for unattended in [None, Some(0), Some(120)] {
                    let reading = at(sleep, hibernate, unattended);
                    assert_eq!(
                        reading.state(),
                        want,
                        "sleep={sleep:?} hibernate={hibernate:?} unattended={unattended:?}"
                    );
                    assert_ne!(
                        reading.state(),
                        SleepState::WillSleep {
                            secs: 120,
                            which: "unattended"
                        },
                        "no state is the unattended timeout's: {reading:?}"
                    );
                }
            }
        }
    }

    /// Really executed against SQLite: an unattended-only reading stores the unattended
    /// value but leaves `read_at` standing, so the stored sleep and hibernate numbers do
    /// not look freshly read; a reading of either moves it.
    #[test]
    fn an_unattended_only_reading_keeps_the_stored_read_at() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_SLEEP_SQL).unwrap();
        let row = |conn: &rusqlite::Connection| {
            conn.query_row(
                "SELECT sleep_secs, hibernate_secs, read_at, unattended_sleep_secs \
                 FROM claudecat_fleet_sleep WHERE host = 'alpha'",
                [],
                |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .unwrap()
        };
        conn.execute(
            UPSERT_SLEEP_SQL,
            rusqlite::params!["alpha", 900i64, 0i64, "2026-12-11T00:00:00Z", 0i64],
        )
        .unwrap();
        assert_eq!(
            row(&conn),
            (
                Some(900),
                Some(0),
                "2026-12-11T00:00:00Z".to_owned(),
                Some(0)
            )
        );
        // only the unattended timeout told: it is stored, the other two numbers stand,
        // and `read_at` does not move
        conn.execute(
            UPSERT_SLEEP_SQL,
            rusqlite::params![
                "alpha",
                rusqlite::types::Value::Null,
                rusqlite::types::Value::Null,
                "2026-12-11T01:00:00Z",
                120i64
            ],
        )
        .unwrap();
        assert_eq!(
            row(&conn),
            (
                Some(900),
                Some(0),
                "2026-12-11T00:00:00Z".to_owned(),
                Some(120)
            ),
            "an unattended-only reading must not make sleep/hibernate look freshly read"
        );
        // a reading of hibernate (sleep untold) moves `read_at` and stores what it read
        conn.execute(
            UPSERT_SLEEP_SQL,
            rusqlite::params![
                "alpha",
                rusqlite::types::Value::Null,
                600i64,
                "2026-12-11T02:00:00Z",
                rusqlite::types::Value::Null
            ],
        )
        .unwrap();
        assert_eq!(
            row(&conn),
            (
                Some(900),
                Some(600),
                "2026-12-11T02:00:00Z".to_owned(),
                Some(120)
            )
        );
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
            interactive_logged_on: Some(false),
            own_task_wake_seen: true,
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
                {"type":"text","value":"2026-12-11T02:31:00Z"},
                {"type":"integer","value":"0"},
                {"type":"integer","value":"1"}
            ])
        );
        // not told is NULL, and the upsert stores that NULL: the logon state is this
        // reading's own, never COALESCEd with the earlier one
        let mut untold = record.clone();
        untold.interactive_logged_on = None;
        assert_eq!(
            upsert_wake_request(&untold)["stmt"]["args"][7],
            json!({"type":"null"})
        );
        for sql in [UPSERT_WAKE_SQL, UPSERT_WAKE_FORCE_SQL] {
            assert!(
                sql.contains("interactive_logged_on = excluded.interactive_logged_on"),
                "{sql}"
            );
            assert!(
                !sql.contains(
                    "COALESCE(excluded.interactive_logged_on, claudecat_fleet_wake.interactive_logged_on)"
                ),
                "{sql}"
            );
        }
        // the force upsert carries the stored recorded_at as its last bound argument
        let force = force_upsert_wake_request(&record, "2026-12-11T10:31:00Z");
        assert_eq!(force["stmt"]["sql"], UPSERT_WAKE_FORCE_SQL);
        assert_eq!(
            force["stmt"]["args"][9],
            json!({"type":"text","value":"2026-12-11T10:31:00Z"})
        );
        // a bad row (an integer slept_at) is skipped, a null-heavy one is read, logon included
        let m = mock(json!({"results":[
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
            {"type":"ok","response":{"type":"execute","result":{
                "cols":[],"rows":[
                    [{"type":"text","value":"alpha"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"text","value":"2026-12-11T02:31:00Z"},{"type":"integer","value":"1"}],
                    [{"type":"text","value":"beta"},{"type":"null"},{"type":"integer","value":"3"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"text","value":"2026-12-11T02:31:00Z"},{"type":"null"}],
                    [{"type":"text","value":"gamma"},{"type":"null"},{"type":"null"},{"type":"text","value":"計時器"},{"type":"null"},{"type":"null"},{"type":"text","value":"2026-12-11T02:31:00Z"},{"type":"null"}],
                    [{"type":"text","value":"delta"},{"type":"null"},{"type":"null"},{"type":"text","value":"claudecat 的排程"},{"type":"null"},{"type":"null"},{"type":"text","value":"2026-12-11T02:31:00Z"},{"type":"null"},{"type":"integer","value":"0"}]
                ]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let records = store(&m).list_wake_records().unwrap();
        assert_eq!(
            m.calls.borrow().len(),
            1,
            "the wake list alone: no column check on the normal path"
        );
        assert_eq!(records.len(), 3, "{records:?}");
        assert_eq!(records[0].host, "alpha");
        assert_eq!(records[0].woke_at, None);
        assert_eq!(records[0].interactive_logged_on, Some(true));
        assert!(!records[0].own_task_wake_seen, "no source, no fact");
        // a row made before the column (no ninth cell): missing column is not seen,
        // never read out of its source -- the old row's `計時器` came from owner/context
        // holding our name, which is never proof
        assert_eq!(records[1].host, "gamma");
        assert!(
            !records[1].own_task_wake_seen,
            "old row: 計時器 alone is not seen"
        );
        // a bound 0 stands even where the source words are ours (a writer that
        // bound the column has said the fact itself, and the source is rewritten
        // by every later wake)
        assert_eq!(records[2].host, "delta");
        assert!(
            !records[2].own_task_wake_seen,
            "the bound column, not the source"
        );
    }

    /// Really executed on SQLite: a reading that cannot tell the logon state stores
    /// NULL, replacing an earlier `false` -- never COALESCEd with it, so nobody is
    /// said to be logged off on the strength of an old reading.
    #[test]
    fn a_logon_state_that_cannot_be_told_stores_null_over_an_earlier_false() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_WAKE_SQL).unwrap();
        let upsert = |logged_on: Option<i64>, recorded: &str, sql: &str| {
            let logged = match logged_on {
                Some(v) => rusqlite::types::Value::Integer(v),
                None => rusqlite::types::Value::Null,
            };
            let mut params = vec![
                rusqlite::types::Value::Text("alpha".to_owned()),
                rusqlite::types::Value::Text("2026-12-11T02:30:00Z".to_owned()),
                rusqlite::types::Value::Null,
                rusqlite::types::Value::Text("裝置".to_owned()),
                rusqlite::types::Value::Text("睡眠".to_owned()),
                rusqlite::types::Value::Null,
                rusqlite::types::Value::Text(recorded.to_owned()),
                logged,
                rusqlite::types::Value::Integer(0),
            ];
            if sql == UPSERT_WAKE_FORCE_SQL {
                params.push(rusqlite::types::Value::Text(recorded.to_owned()));
            }
            conn.execute(sql, rusqlite::params_from_iter(params))
                .unwrap();
        };
        let stored = |conn: &rusqlite::Connection| {
            conn.query_row(
                "SELECT interactive_logged_on FROM claudecat_fleet_wake WHERE host = 'alpha'",
                [],
                |r| r.get::<_, Option<i64>>(0),
            )
            .unwrap()
        };
        // first reading: nobody logged on
        upsert(Some(0), "2026-12-11T02:31:00Z", UPSERT_WAKE_SQL);
        assert_eq!(stored(&conn), Some(0));
        // next reading cannot tell: NULL stands, not the earlier 0
        upsert(None, "2026-12-11T03:31:00Z", UPSERT_WAKE_SQL);
        assert_eq!(
            stored(&conn),
            None,
            "unreadable stores NULL, not the old false"
        );
        // the force upsert (the future-dated record's replacement) does the same
        upsert(Some(0), "2026-12-11T04:31:00Z", UPSERT_WAKE_SQL);
        assert_eq!(stored(&conn), Some(0));
        upsert(None, "2026-12-11T04:31:00Z", UPSERT_WAKE_FORCE_SQL);
        assert_eq!(stored(&conn), None, "force upsert too stores NULL");
    }

    #[test]
    fn wake_told_rows_round_trip_and_bind_their_values() {
        let m = mock(json!({"results":[
            {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
            {"type":"ok","response":{"type":"execute","result":{
                "cols":[{"name":"host"},{"name":"kind"},{"name":"value"},{"name":"updated_at"}],
                "rows":[
                    [{"type":"text","value":"mgpu"},{"type":"text","value":"first"},{"type":"text","value":"woke"},{"type":"text","value":"2026-12-11T00:00:00Z"}],
                    [{"type":"integer","value":"3"},{"type":"text","value":"missed"},{"type":"text","value":"1"},{"type":"text","value":"2026-12-11T00:00:00Z"}]
                ]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}));
        let told = store(&m).list_wake_told().unwrap();
        assert_eq!(
            told,
            vec![WakeTold {
                host: "mgpu".into(),
                kind: "first".into(),
                value: "woke".into(),
                updated_at: "2026-12-11T00:00:00Z".into(),
            }],
            "the row whose host is not text is skipped, not read as a value"
        );
        let calls = m.calls.borrow();
        assert_eq!(
            calls[0].2["requests"][0]["stmt"]["sql"],
            CREATE_WAKE_TOLD_SQL
        );
        assert_eq!(
            calls[0].2["requests"][1]["stmt"]["sql"],
            SELECT_WAKE_TOLD_SQL
        );
        drop(calls);
        let m = mock(ok_results(2));
        let store = store(&m);
        store
            .upsert_wake_told(&WakeTold {
                host: "mgpu".into(),
                kind: "missed".into(),
                value: "1796608800".into(),
                updated_at: "2026-12-11T00:00:00Z".into(),
            })
            .unwrap();
        store.delete_wake_told("mgpu", "missed").unwrap();
        let calls = m.calls.borrow();
        let upsert = calls[0].2["requests"].as_array().unwrap();
        assert_eq!(upsert[0]["stmt"]["sql"], CREATE_WAKE_TOLD_SQL);
        assert_eq!(upsert[1]["stmt"]["sql"], UPSERT_WAKE_TOLD_SQL);
        assert_eq!(
            upsert[1]["stmt"]["args"],
            json!([
                {"type":"text","value":"mgpu"},
                {"type":"text","value":"missed"},
                {"type":"text","value":"1796608800"},
                {"type":"text","value":"2026-12-11T00:00:00Z"}
            ])
        );
        let delete = calls[1].2["requests"].as_array().unwrap();
        assert_eq!(delete[1]["stmt"]["sql"], DELETE_WAKE_TOLD_SQL);
        assert_eq!(
            delete[1]["stmt"]["args"],
            json!([
                {"type":"text","value":"mgpu"},
                {"type":"text","value":"missed"}
            ])
        );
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
