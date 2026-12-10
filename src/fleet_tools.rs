//! Per-machine tool reporting: the version first line of `codex`, `turso` and `wrangler`, and
//! whether each is logged in. Report-only: drift and login problems are detected and shown, never
//! repaired from here.
//!
//! The triple state is the point. At the snapshot level `tools: None` is a row of a build that told
//! nothing. At the tool level `codex: None` is the binary not being found on that host. Below that,
//! `Some(ToolInfo { version: None, .. })` is the binary being there but its probe failing or timing
//! out, and `logged_in: None` is the login state being unknown. Nothing here is guessed into a
//! value the probe did not produce.
//!
//! Nothing secret leaves this module: the version probes keep a first line of stdout only, the
//! codex login probe discards all output and keeps only whether it succeeded, and the turso and
//! wrangler probes read a credential file only to take a bool and an expiry date out of it. No
//! token value is ever stored in a `ToolInfo`, let alone serialized.
//!
//! For turso the bool tracks token presence, not the JWT `exp`: 2026-12-08 ssh probes found four
//! machines whose token `exp` was up to a month past yet `turso db list` still exited 0, so
//! acceptance does not follow JWT exp and the decoded date is informational only.
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded, BoundedOutcome};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One tool as its machine reports it. A field that is `None` is not written: what could not be
/// told is absent from the JSON, not null, so an unknown login is never read as a logged-out one.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolInfo {
    /// The first line of `<tool> --version`, trimmed, as the tool prints it (rendering strips the
    /// known prefixes); `None` where the probe failed, timed out, or printed nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Whether the tool is logged in, where that could be told. `None` is unknown, not logged out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged_in: Option<bool>,
    /// When the login expires (RFC 3339 UTC), where the tool's own files tell it. Never a token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_expires_at: Option<String>,
}

/// The tools every machine depends on, as one machine reports them. A tool that is `None` here is
/// the binary not being found on that host, which is not the same as a probe that failed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Tools {
    pub codex: Option<ToolInfo>,
    pub turso: Option<ToolInfo>,
    pub wrangler: Option<ToolInfo>,
}

/// The whole of the subprocess probes together: version probes first, then the codex login probe,
/// each with what of the four seconds is left. This is these probes' own bound: a caller with a
/// deadline of its own (`fleet::collect_within`) lowers it to what is left, never raises it.
pub(crate) const TOTAL_BUDGET: Duration = Duration::from_secs(4);
/// How much of a version's first line is kept, in characters, as `short_build` in `fleet_view`
/// keeps a stray value from stretching a row. A longer line is truncated, never wrapped.
const MAX_VERSION_CHARS: usize = 48;

/// Collect this machine's tool report now. Always `Some`: the fixture guard that makes a snapshot
/// describe a fixture tell nothing of tools lives in `fleet::collect`, beside the desired-sessions
/// guard it follows.
pub fn collect_tools() -> Option<Tools> {
    collect_tools_within(TOTAL_BUDGET)
}

/// `collect_tools` under a caller's deadline: the probes together get at most
/// `min(TOTAL_BUDGET, budget)`, each probe what of that is left when it starts. A probe that
/// gets no time (or times out) is unknown -- `Some(ToolInfo { version: None, .. })`, never the
/// outer `None` that means the binary is not there: out of time cannot tell either way.
pub(crate) fn collect_tools_within(budget: Duration) -> Option<Tools> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    Some(collect_tools_with(
        &|program, args, budget| run_bounded(program, args, budget),
        home.as_deref(),
        crate::gate::unix_now(),
        budget.min(TOTAL_BUDGET),
    ))
}

/// The tools report, with the runner and the home injected so a test decides what the probes see
/// without touching the PATH, the developer's real binaries, or its real config files.
///
/// Every subprocess takes at most what is left of `budget`, shared over all of them together: the
/// three version probes in order (codex, turso, wrangler), then the codex login probe. A probe
/// past its share fails as `None` where it stands; no probe's failure stops the rest. A login probe
/// runs only where that tool's version probe produced a version: a binary whose version could not
/// be read is not asked about its login either.
pub fn collect_tools_with(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    home: Option<&Path>,
    now: u64,
    budget: Duration,
) -> Tools {
    let began = Instant::now();
    let remaining = || budget.saturating_sub(began.elapsed());
    let codex_version = version_of(runner, "codex", remaining());
    let turso_version = version_of(runner, "turso", remaining());
    let wrangler_version = version_of(runner, "wrangler", remaining());

    let codex = codex_version.map(|version| {
        let logged_in = if version.is_some() {
            codex_logged_in(runner, remaining())
        } else {
            None
        };
        ToolInfo {
            version,
            logged_in,
            login_expires_at: None,
        }
    });
    let turso = turso_version.map(|version| {
        let (logged_in, login_expires_at) = if version.is_some() {
            turso_login(home, now)
        } else {
            (None, None)
        };
        ToolInfo {
            version,
            logged_in,
            login_expires_at,
        }
    });
    let wrangler = wrangler_version.map(|version| {
        let (logged_in, login_expires_at) = if version.is_some() {
            wrangler_login(home)
        } else {
            (None, None)
        };
        ToolInfo {
            version,
            logged_in,
            login_expires_at,
        }
    });
    Tools {
        codex,
        turso,
        wrangler,
    }
}

/// `<program> --version`, bounded: the outer `None` is the binary not being found, `Some(None)` a
/// probe that failed, timed out, exited nonzero, or printed no first line, and `Some(Some(line))`
/// the first line as printed. Stderr is never kept (`run_bounded` drops it).
fn version_of(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    program: &str,
    budget: Duration,
) -> Option<Option<String>> {
    if budget.is_zero() {
        return Some(None);
    }
    match runner(program, &["--version"], budget) {
        BoundedOutcome::NotFound => None,
        BoundedOutcome::Failed => Some(None),
        BoundedOutcome::Ran(status, out) => {
            if !status.success() {
                return Some(None);
            }
            Some(first_line_version(&out))
        }
    }
}

/// The first line of a version probe's stdout: trimmed, made printable, truncated to
/// `MAX_VERSION_CHARS` characters; `None` for an empty first line.
fn first_line_version(out: &str) -> Option<String> {
    let line = out.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    Some(printable(line).chars().take(MAX_VERSION_CHARS).collect())
}

/// `codex login status`, bounded, its output discarded whole: logged in is exiting successfully.
/// Anything else -- not there any more, failed to start, out of budget -- is unknown.
fn codex_logged_in(
    runner: &dyn Fn(&str, &[&str], Duration) -> BoundedOutcome,
    budget: Duration,
) -> Option<bool> {
    if budget.is_zero() {
        return None;
    }
    match runner("codex", &["login", "status"], budget) {
        BoundedOutcome::Ran(status, _) => Some(status.success()),
        BoundedOutcome::NotFound | BoundedOutcome::Failed => None,
    }
}

/// Turso's login, from its settings file alone: no subprocess, no network. Presence decides the
/// bool: a readable file with a non-empty string `token` is `Some(true)` logged in, regardless
/// of `exp`. Only the `token` string is taken, and only to read the `exp` of its JWT payload as an
/// informational date (kept even when past, `None` when undecodable); the token itself never
/// leaves this function. Acceptance does not follow JWT exp: 2026-12-08 ssh probes found four
/// machines whose token `exp` was up to a month past yet `turso db list` still exited 0, so the
/// bool tracks presence and the date is informational only. The choices where the file cannot
/// answer are deliberate, and they lean to unknown: a missing or unreadable file, invalid JSON,
/// or a non-string `token` are all `None` (unknown). `Some(false)` is said only where the file
/// was read and there is no token in it to be logged in with (absent, empty, or whitespace).
fn turso_login(home: Option<&Path>, _now: u64) -> (Option<bool>, Option<String>) {
    let Some(home) = home else {
        return (None, None);
    };
    let path = home.join(".config/turso/settings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (None, None);
    };
    let Ok(settings) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (None, None);
    };
    let token = match settings.get("token") {
        None => return (Some(false), None),
        Some(serde_json::Value::String(s)) if s.trim().is_empty() => return (Some(false), None),
        Some(serde_json::Value::String(s)) => s,
        Some(_) => return (None, None),
    };
    let login_expires_at = jwt_exp(token).map(crate::fleet::rfc3339_utc);
    (Some(true), login_expires_at)
}

/// The `exp` claim of a JWT, decoded by hand: base64url-decode the middle segment (no signature
/// check -- this reads a date out of the machine's own token, it does not authenticate anyone),
/// parse it as JSON, and take a numeric `exp`. Anything else is `None`.
fn jwt_exp(token: &str) -> Option<u64> {
    let payload = token.trim().split('.').nth(1)?;
    let bytes = base64url_decode(payload)?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let exp = claims.get("exp")?;
    if let Some(n) = exp.as_u64() {
        return Some(n);
    }
    let n = exp.as_f64()?;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let valid = n.is_finite() && n >= 0.0 && n <= u64::MAX as f64;
    valid.then_some(n as u64)
}

/// Base64url (`-` and `_`, padding optional), decoded by hand so this crate gains no dependency for
/// one token. `None` for anything outside the alphabet, a `=` that is not trailing padding, or a
/// length that cannot be whole bytes.
fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let stripped = input.trim_end_matches('=');
    if stripped.len() % 4 == 1 {
        return None;
    }
    let value = |c: char| -> Option<u32> {
        match c {
            'A'..='Z' => Some(u32::from(c) - u32::from('A')),
            'a'..='z' => Some(u32::from(c) - u32::from('a') + 26),
            '0'..='9' => Some(u32::from(c) - u32::from('0') + 52),
            '-' => Some(62),
            '_' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(stripped.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for c in stripped.chars() {
        acc = (acc << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            #[allow(clippy::cast_possible_truncation)]
            out.push((acc >> bits) as u8);
            if bits > 0 {
                acc &= (1u32 << bits) - 1;
            } else {
                acc = 0;
            }
        }
    }
    Some(out)
}

/// Wrangler's login, from its config file alone: no subprocess, no network. Logged in is a
/// `refresh_token` key holding a nonempty value; only that bool and the `expiration_time` string
/// (quotes trimmed) are kept -- the token's value itself is read, checked for emptiness, and
/// dropped. A missing file, or a present one with no `refresh_token`, is `Some(false)`: wrangler
/// itself is installed (its version probe answered) and has no login to speak of. A file that
/// cannot be read as UTF-8, or cannot be read at all for a reason other than absence, is unknown.
fn wrangler_login(home: Option<&Path>) -> (Option<bool>, Option<String>) {
    let Some(home) = home else {
        return (None, None);
    };
    let path = home.join(".config/.wrangler/config/default.toml");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Some(false), None),
        Err(_) => return (None, None),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return (None, None);
    };
    let mut refresh: Option<String> = None;
    let mut expires: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches(['"', '\'']);
        let value = unquote(value.trim());
        match key {
            "refresh_token" => refresh = Some(value.to_owned()),
            "expiration_time" => expires = Some(printable(value)),
            _ => {}
        }
    }
    let logged_in = Some(refresh.is_some_and(|v| !v.trim().is_empty()));
    (logged_in, expires.filter(|v| !v.trim().is_empty()))
}

/// A TOML string value with its surrounding quotes (single or double) trimmed; anything else as it
/// stands.
fn unquote(value: &str) -> &str {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = value.strip_prefix(quote) {
            if let Some(inner) = rest.strip_suffix(quote) {
                return inner;
            }
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::process::Command;

    const NOW: u64 = 1_700_000_000;

    /// What a fake probe answers: there, ran (exit success and its stdout), or failed to run.
    #[derive(Clone)]
    enum Fake {
        Ran(bool, String),
        Failed,
    }

    fn status_of(success: bool) -> std::process::ExitStatus {
        Command::new(if success { "true" } else { "false" })
            .status()
            .unwrap()
    }

    /// A runner that answers `"<program> <args…>"` from `map`, and `NotFound` for anything the map
    /// does not name: the binary is absent unless the test put it there.
    fn fake_runner(
        map: HashMap<&'static str, Fake>,
    ) -> impl Fn(&str, &[&str], Duration) -> BoundedOutcome {
        move |program, args, _budget| {
            let key = format!("{program} {}", args.join(" "));
            match map.get(key.as_str()) {
                Some(Fake::Ran(success, out)) => {
                    BoundedOutcome::Ran(status_of(*success), out.clone())
                }
                Some(Fake::Failed) => BoundedOutcome::Failed,
                None => BoundedOutcome::NotFound,
            }
        }
    }

    fn tools_with(map: HashMap<&'static str, Fake>, home: Option<&Path>) -> Tools {
        collect_tools_with(&fake_runner(map), home, NOW, Duration::from_secs(4))
    }

    fn b64url_encode(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            #[allow(clippy::cast_possible_truncation)]
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[(n >> 6) as usize & 63] as char);
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[n as usize & 63] as char);
            }
        }
        out
    }

    /// A JWT-shaped token whose payload claims `exp`, with a signature segment no real token would
    /// hide: the string a leak would be caught by.
    fn fake_jwt(exp: u64) -> String {
        let header = b64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = b64url_encode(format!(r#"{{"sub":"fleet-test","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.supersecrettokenvalue")
    }

    fn turso_home(settings: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".config/turso");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.json"), settings).unwrap();
        home
    }

    fn wrangler_home(toml: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        if let Some(toml) = toml {
            let dir = home.path().join(".config/.wrangler/config");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("default.toml"), toml).unwrap();
        }
        home
    }

    #[test]
    fn a_missing_binary_is_absent_and_a_failed_probe_is_unknown() {
        let tools = tools_with(HashMap::new(), None);
        assert_eq!(
            tools.codex, None,
            "not found is absent, in the outer Option"
        );
        assert_eq!(tools.turso, None);
        assert_eq!(tools.wrangler, None);

        let mut map = HashMap::new();
        map.insert("codex --version", Fake::Failed);
        map.insert(
            "turso --version",
            Fake::Ran(false, "turso version v9\n".into()),
        );
        map.insert("wrangler --version", Fake::Ran(true, "\n".into()));
        let tools = tools_with(map, None);
        for tool in [&tools.codex, &tools.turso, &tools.wrangler] {
            let info = tool.as_ref().expect("present");
            assert_eq!(info.version, None, "the probe failed, which is not absent");
            assert_eq!(info.logged_in, None, "and no login is asked of it");
            assert_eq!(info.login_expires_at, None);
        }
    }

    #[test]
    fn the_version_is_the_first_line_trimmed_printable_and_truncated() {
        assert_eq!(
            first_line_version("codex-cli 0.174.0\nextra SECRET\n").as_deref(),
            Some("codex-cli 0.174.0")
        );
        assert_eq!(
            first_line_version("  4.131.2  \n").as_deref(),
            Some("4.131.2")
        );
        assert_eq!(
            first_line_version("\n4.131.2\n"),
            None,
            "the first line, only"
        );
        assert_eq!(first_line_version(""), None);
        let long = format!("{}tail", "v".repeat(60));
        let kept = first_line_version(&long).unwrap();
        assert_eq!(kept.chars().count(), MAX_VERSION_CHARS);
        assert!(!kept.contains("tail"));
        // a control character cannot act on the terminal that shows the row
        assert_eq!(first_line_version("a\tb").as_deref(), Some("a\\u{9}b"));
    }

    #[test]
    fn codex_login_is_its_exit_status_and_its_output_is_discarded() {
        for (success, expected) in [(true, Some(true)), (false, Some(false))] {
            let mut map = HashMap::new();
            map.insert(
                "codex --version",
                Fake::Ran(true, "codex-cli 0.174.0\n".into()),
            );
            map.insert(
                "codex login status",
                Fake::Ran(success, "Logged in with SECRET-OUTPUT\n".into()),
            );
            let tools = tools_with(map, None);
            let codex = tools.codex.clone().unwrap();
            assert_eq!(codex.version.as_deref(), Some("codex-cli 0.174.0"));
            assert_eq!(codex.logged_in, expected);
            assert_eq!(codex.login_expires_at, None);
            let json = serde_json::to_string(&tools).unwrap();
            assert!(!json.contains("SECRET-OUTPUT"), "{json}");
        }
        // a version that could not be read asks nothing of the login probe
        let mut map = HashMap::new();
        map.insert(
            "codex --version",
            Fake::Ran(false, "codex-cli 0.174.0\n".into()),
        );
        map.insert("codex login status", Fake::Ran(true, String::new()));
        let tools = tools_with(map, None);
        assert_eq!(tools.codex.unwrap().logged_in, None);
    }

    #[test]
    fn a_timed_out_version_probe_is_unknown_and_returns_promptly() {
        let began = Instant::now();
        match run_bounded("sleep", &["30"], Duration::from_millis(50)) {
            BoundedOutcome::Failed => {}
            other => panic!("a timeout is Failed: {other:?}"),
        }
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        // through the collector too: a failed probe is a present tool that told no version
        let mut map = HashMap::new();
        map.insert("turso --version", Fake::Failed);
        let tools = tools_with(map, None);
        assert_eq!(tools.turso.unwrap().version, None);
    }

    #[test]
    fn an_exhausted_budget_starts_no_probe_at_all() {
        let tools = collect_tools_with(
            &|_, _, _| panic!("no probe may run without budget"),
            None,
            NOW,
            Duration::ZERO,
        );
        for tool in [tools.codex, tools.turso, tools.wrangler] {
            assert_eq!(
                tool,
                Some(ToolInfo {
                    version: None,
                    logged_in: None,
                    login_expires_at: None,
                }),
                "not probed is unknown, not absent"
            );
        }
    }

    #[test]
    fn a_collect_with_no_time_left_tells_no_tool_absent() {
        // `collect_within(0)` is what a caller whose deadline is spent hands the probes:
        // nothing was asked, so nothing can be told absent -- every tool is present with
        // everything unknown, exactly as a timed-out probe is told.
        let tools = collect_tools_within(Duration::ZERO).unwrap();
        for tool in [tools.codex, tools.turso, tools.wrangler] {
            assert_eq!(
                tool,
                Some(ToolInfo {
                    version: None,
                    logged_in: None,
                    login_expires_at: None,
                }),
                "out of time is cannot-be-told, never not installed"
            );
        }
    }

    #[test]
    fn turso_login_tracks_presence_not_its_exp() {
        let mut map = HashMap::new();
        map.insert(
            "turso --version",
            Fake::Ran(true, "turso version v1.0.32\n".into()),
        );

        // presence decides the bool, whatever the exp: a future exp and one already past
        // (before NOW) are both logged in, and the date is told either way
        for (exp, logged_in) in [
            (1_800_000_000u64, Some(true)),
            (1_600_000_000u64, Some(true)),
        ] {
            let token = fake_jwt(exp);
            let home = turso_home(&format!(r#"{{"token":"{token}"}}"#));
            let tools = tools_with(map.clone(), Some(home.path()));
            let turso = tools.turso.clone().unwrap();
            assert_eq!(turso.version.as_deref(), Some("turso version v1.0.32"));
            assert_eq!(turso.logged_in, logged_in, "exp {exp}");
            assert_eq!(
                turso.login_expires_at.as_deref(),
                Some(crate::fleet::rfc3339_utc(exp).as_str())
            );
            let json = serde_json::to_string(&tools).unwrap();
            assert!(
                !json.contains("supersecrettokenvalue"),
                "the token never leaves: {json}"
            );
            assert!(!json.contains(&token), "{json}");
        }

        // read, but no token in it: logged out, which is a thing the file does tell;
        // an empty or whitespace-only token is no token either
        for settings in [r#"{"other":1}"#, r#"{"token":""}"#, r#"{"token":"   "}"#] {
            let home = turso_home(settings);
            let turso = tools_with(map.clone(), Some(home.path())).turso.unwrap();
            assert_eq!(turso.logged_in, Some(false), "{settings}");
            assert_eq!(turso.login_expires_at, None, "{settings}");
        }

        // a token present but undecodable, or not JWT-shaped at all: present, so logged in,
        // with no date to tell
        for settings in [
            r#"{"token":"not-a-jwt"}"#.to_owned(),
            format!(
                r#"{{"token":"{}.{}.sig"}}"#,
                b64url_encode(b"{}"),
                b64url_encode(b"not json")
            ),
            format!(
                r#"{{"token":"{}.not*base64url.sig"}}"#,
                b64url_encode(b"{}")
            ),
        ] {
            let home = turso_home(&settings);
            let tools = tools_with(map.clone(), Some(home.path()));
            let turso = tools.turso.clone().unwrap();
            assert_eq!(turso.logged_in, Some(true), "{settings}");
            assert_eq!(turso.login_expires_at, None, "{settings}");
            let json = serde_json::to_string(&tools).unwrap();
            assert!(!json.contains("not-a-jwt"), "{json}");
        }

        // the file itself unreadable as JSON, or the token not a string: unknown
        for settings in ["{not json", r#"{"token":123}"#] {
            let home = turso_home(settings);
            let turso = tools_with(map.clone(), Some(home.path())).turso.unwrap();
            assert_eq!(turso.logged_in, None, "{settings}");
            assert_eq!(turso.login_expires_at, None, "{settings}");
        }

        // no file at all: unknown (the documented choice above), and no home: unknown
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            tools_with(map.clone(), Some(home.path()))
                .turso
                .unwrap()
                .logged_in,
            None
        );
        assert_eq!(tools_with(map, None).turso.unwrap().logged_in, None);
    }

    #[test]
    fn the_jwt_decoder_takes_an_exp_and_nothing_else() {
        assert_eq!(jwt_exp(&fake_jwt(1_800_000_000)), Some(1_800_000_000));
        assert_eq!(jwt_exp("one.two"), None);
        assert_eq!(jwt_exp("a.b.c"), None);
        let no_exp = format!(
            "{}.{}.sig",
            b64url_encode(b"{}"),
            b64url_encode(br#"{"sub":"x"}"#)
        );
        assert_eq!(jwt_exp(&no_exp), None);
        assert_eq!(base64url_decode(""), Some(Vec::new()));
        assert_eq!(base64url_decode("YQ=="), Some(vec![b'a']));
        assert_eq!(base64url_decode("YWI"), Some(vec![b'a', b'b']));
        assert_eq!(base64url_decode("YQ!"), None);
        assert_eq!(base64url_decode("Y"), None);
    }

    #[test]
    fn wrangler_login_is_a_refresh_token_key_and_its_expiration() {
        let mut map = HashMap::new();
        map.insert("wrangler --version", Fake::Ran(true, "4.131.2\n".into()));

        let home = wrangler_home(Some(
            "# OAuth config\nrefresh_token = \"wranglersecretvalue\"\nexpiration_time = \"2027-01-02T03:04:05Z\"\n",
        ));
        let tools = tools_with(map.clone(), Some(home.path()));
        let wrangler = tools.wrangler.clone().unwrap();
        assert_eq!(wrangler.version.as_deref(), Some("4.131.2"));
        assert_eq!(wrangler.logged_in, Some(true));
        assert_eq!(
            wrangler.login_expires_at.as_deref(),
            Some("2027-01-02T03:04:05Z")
        );
        let json = serde_json::to_string(&tools).unwrap();
        assert!(
            !json.contains("wranglersecretvalue"),
            "only the bool and the date leave: {json}"
        );

        // present, but no refresh token: logged out, and the expiry it does tell is kept
        let home = wrangler_home(Some("expiration_time = '2027-01-02T03:04:05Z'\n"));
        let wrangler = tools_with(map.clone(), Some(home.path())).wrangler.unwrap();
        assert_eq!(wrangler.logged_in, Some(false));
        assert_eq!(
            wrangler.login_expires_at.as_deref(),
            Some("2027-01-02T03:04:05Z")
        );

        // an empty refresh token is no login either
        let home = wrangler_home(Some("refresh_token = \"\"\n"));
        assert_eq!(
            tools_with(map.clone(), Some(home.path()))
                .wrangler
                .unwrap()
                .logged_in,
            Some(false)
        );

        // no file at all: wrangler is installed and has no login, which is logged out
        let home = wrangler_home(None);
        let wrangler = tools_with(map.clone(), Some(home.path())).wrangler.unwrap();
        assert_eq!(wrangler.logged_in, Some(false));
        assert_eq!(wrangler.login_expires_at, None);

        // no home to read under: unknown
        assert_eq!(tools_with(map, None).wrangler.unwrap().logged_in, None);
    }

    #[test]
    fn unknown_fields_are_absent_from_the_json_absent_tools_are_null() {
        let tools = Tools {
            codex: Some(ToolInfo {
                version: None,
                logged_in: None,
                login_expires_at: None,
            }),
            turso: None,
            wrangler: Some(ToolInfo {
                version: Some("4.131.2".into()),
                logged_in: Some(true),
                login_expires_at: Some("2027-01-02T03:04:05Z".into()),
            }),
        };
        let v = serde_json::to_value(&tools).unwrap();
        assert_eq!(v["codex"], serde_json::json!({}));
        assert!(v["turso"].is_null(), "{v}");
        assert_eq!(v["wrangler"]["version"], "4.131.2");
        assert_eq!(v["wrangler"]["logged_in"], true);
        // and it all reads back
        assert_eq!(serde_json::from_value::<Tools>(v).unwrap(), tools);
    }
}
