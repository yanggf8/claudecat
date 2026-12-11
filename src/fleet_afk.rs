//! The supervisor's AFK state, read from cort (`cort afk status --format json`): the one shape cort
//! answers is `{"afk":bool,"since":"RFC3339"|null,"until":"RFC3339"|null,"note":"…"|null,
//! "maybe_back_at":"RFC3339"|null,"overdue":bool}`. ClaudeCat
//! only reads it: it keeps no copy (no table, no cache file) and never writes to cort. A
//! reading that cannot be had -- cort missing, timed out, a non-zero exit, an answer that is
//! not that shape -- is `Unknown` with a one-line reason, never a guess of present or absent.
//! An `until` already past while cort still says afk is still `Afk`, shown as overdue: turning
//! AFK off is the supervisor's own `cort afk off`, never ours. `overdue` in cort's answer is
//! not read; it is computed here from `until` as it always was. `maybe_back_at` (a message
//! arrived during AFK that no machine sent) is only a hint shown on the supervisor line: the
//! supervisor may be back, but only their own `cort afk off` counts as back, so a set
//! `maybe_back_at` changes no state anywhere.
use crate::fleet_report::local_time;
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded, BoundedOutcome};
use serde_json::{json, Value};
use std::time::Duration;

/// How long `cort afk status --format json` may take.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// What a notice that needs a person gains while the supervisor is AFK (`Supervisor::notice_suffix`).
pub const AFK_NOTICE_SUFFIX: &str = "（監督 AFK，請改放 cort question）";

/// The supervisor's state as cort tells it now (board #8550/#8552). `since`/`until` are the
/// RFC3339 strings cort gave; they are parsed again where a clock comparison is made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Supervisor {
    /// The supervisor is away: since when, until when (where one was given), cort's note, and
    /// where one was given the time a message arrived that may mean the supervisor is back
    /// (`maybe_back_at`; a hint only, never a state).
    Afk {
        since: String,
        until: Option<String>,
        note: Option<String>,
        maybe_back_at: Option<String>,
    },
    /// The supervisor is there.
    Present,
    /// It cannot be told, and why (one line, printable, no secrets).
    Unknown { reason: String },
}

impl Supervisor {
    pub fn is_afk(&self) -> bool {
        matches!(self, Supervisor::Afk { .. })
    }

    /// Whether a planned return (`until`) is already past at `now` (unix seconds). Only a
    /// question for an `Afk` with an `until`; anything else is not overdue.
    pub fn overdue(&self, now: u64) -> bool {
        match self {
            Supervisor::Afk {
                until: Some(until), ..
            } => parse_rfc3339(until).is_some_and(|t| t < now),
            _ => false,
        }
    }

    /// The one line above the fleet tables: `監督：AFK，自 HH:MM（預定 HH:MM 回）` (overdue:
    /// `（預定 HH:MM 回，已過）`; no `until`: no parenthesis), `監督：在`, or
    /// `監督：不知道（<reason>）`. The times are this machine's local ones. A `maybe_back_at`
    /// gains `，HH:MM 有訊息，可能回來了（以 cort afk off 為準）` after the parenthesis (the
    /// date too where it is not today's: `，YYYY-MM-DD HH:MM 有訊息…`); without the field
    /// the line is byte for byte as it was.
    pub fn line(&self, now: u64) -> String {
        match self {
            Supervisor::Afk {
                since,
                until,
                maybe_back_at,
                ..
            } => {
                let mut line = format!("監督：AFK，自 {}", local_hhmm(since));
                if let Some(until) = until {
                    if self.overdue(now) {
                        line.push_str(&format!("（預定 {} 回，已過）", local_hhmm(until)));
                    } else {
                        line.push_str(&format!("（預定 {} 回）", local_hhmm(until)));
                    }
                }
                if let Some(maybe_back_at) = maybe_back_at {
                    line.push_str(&format!(
                        "，{} 有訊息，可能回來了（以 cort afk off 為準）",
                        local_clock_or_date(maybe_back_at, now)
                    ));
                }
                line
            }
            Supervisor::Present => "監督：在".to_owned(),
            Supervisor::Unknown { reason } => format!("監督：不知道（{reason}）"),
        }
    }

    /// The `supervisor` object of a `--json` listing: `state` always, `since`/`until` where
    /// cort gave them, `overdue` where an `until` is there to be past, `maybe_back_at` where
    /// cort gave it, `reason` where unknown. Fields that do not apply are omitted, never null.
    pub fn json(&self, now: u64) -> Value {
        match self {
            Supervisor::Afk {
                since,
                until,
                maybe_back_at,
                ..
            } => {
                let mut object = json!({"state": "afk", "since": since});
                if let Some(until) = until {
                    object["until"] = json!(until);
                    object["overdue"] = json!(self.overdue(now));
                }
                if let Some(maybe_back_at) = maybe_back_at {
                    object["maybe_back_at"] = json!(maybe_back_at);
                }
                object
            }
            Supervisor::Present => json!({"state": "present"}),
            Supervisor::Unknown { reason } => {
                json!({"state": "unknown", "reason": printable(reason)})
            }
        }
    }

    /// What a notice that needs a person gains while the supervisor is AFK; nothing otherwise.
    pub fn notice_suffix(&self) -> &'static str {
        if self.is_afk() {
            AFK_NOTICE_SUFFIX
        } else {
            ""
        }
    }

    /// The one line `fleet wsl-keepalive install` refuses with while AFK or unknown, where it
    /// refuses; `None` while present. There is no flag around it: the supervisor's own
    /// `cort afk off` is the way back.
    pub fn install_refusal_line(&self) -> Option<String> {
        match self {
            Supervisor::Afk { .. } => Some(
                "wsl-keepalive install: 監督 AFK，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝"
                    .to_owned(),
            ),
            Supervisor::Unknown { reason } => Some(format!(
                "wsl-keepalive install: 不知道監督在不在：{reason}，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝"
            )),
            Supervisor::Present => None,
        }
    }
}

/// The local `HH:MM` of an RFC3339 time cort gave. `local_time` writes
/// `YYYY-MM-DD HH:MM:SS +HHMM` (and the UTC fallback `YYYY-MM-DDTHH:MM:SSZ`), so the clock
/// stands at 11..16 in both. A time that does not parse cannot be shown as a clock: `-`.
pub fn local_hhmm(rfc3339: &str) -> String {
    match parse_rfc3339(rfc3339) {
        Some(secs) => local_time(secs).get(11..16).unwrap_or("-").to_owned(),
        None => "-".to_owned(),
    }
}

/// The local clock of an RFC3339 time cort gave, with its date where it is not the local
/// date of `now`: `HH:MM` today, `YYYY-MM-DD HH:MM` otherwise (the same slices of
/// `local_time` as `local_hhmm`, plus the date). A time that does not parse is `-`.
fn local_clock_or_date(rfc3339: &str, now: u64) -> String {
    match parse_rfc3339(rfc3339) {
        Some(secs) => {
            let shown = local_time(secs);
            let clock = shown.get(11..16).unwrap_or("-");
            if shown.get(..10) == local_time(now).get(..10) {
                clock.to_owned()
            } else {
                format!("{} {clock}", shown.get(..10).unwrap_or("-"))
            }
        }
        None => "-".to_owned(),
    }
}

/// Seconds since the epoch of an RFC3339 time: `YYYY-MM-DDTHH:MM:SS` with an optional
/// fractional part and exactly a `Z` or a `±HH:MM` offset (two digits each side; `-00:00`
/// is the offset 0). The day must exist in its month -- February has 29 days only in a
/// leap year -- and the clock ranges are the ones `fleet_view::parse_rfc3339_utc` holds.
/// `None` for anything else, impossible dates included: such a time is not a time cort
/// could have meant, so the answer that carried it is `Unknown`, never a guessed instant.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let (body, offset) = if let Some(body) = s.strip_suffix('Z') {
        (body, 0i64)
    } else {
        // the offset is the last six characters, exactly `±HH:MM`: `+1:2`, `+0100` and
        // `+01:000` are not offsets, and a `-` of the date is not one either
        let (head, digits) = s.split_at_checked(s.len().checked_sub(6)?)?;
        let (sign, digits) = digits.split_at_checked(1)?;
        let valid = matches!(sign, "+" | "-")
            && digits.get(2..3).is_some_and(|colon| colon == ":")
            && [0, 1, 3, 4]
                .iter()
                .all(|&i| digits.as_bytes().get(i).is_some_and(u8::is_ascii_digit));
        if !valid {
            return None;
        }
        let hh: i64 = digits.get(..2)?.parse().ok()?;
        let mm: i64 = digits.get(3..)?.parse().ok()?;
        if hh > 23 || mm > 59 {
            return None;
        }
        let offset = hh * 3600 + mm * 60;
        (head, if sign == "-" { -offset } else { offset })
    };
    let body = match body.split_once('.') {
        // a fractional part is digits only, and counts for nothing at second precision
        Some((head, frac)) if !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) => head,
        Some(_) => return None,
        None => body,
    };
    // the day exists in its month (leap years included); `parse_rfc3339_utc` only holds
    // the day to 1..=31, which would let February 31 through as a time in March. Every
    // field is ASCII digits only, of its exact width: a bare `parse` would take a sign
    // (`2026-+1-01T…`, a month of `+1`), which is not a field cort could have meant.
    let digits = |field: Option<&str>| -> Option<i64> {
        let field = field?;
        if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        field.parse().ok()
    };
    let (year, month, day) = (
        digits(body.get(0..4))?,
        digits(body.get(5..7))?,
        digits(body.get(8..10))?,
    );
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days).contains(&day) {
        return None;
    }
    let utc = crate::fleet_view::parse_rfc3339_utc(&format!("{body}Z"))?;
    i64::try_from(utc)
        .ok()?
        .checked_sub(offset)
        .and_then(|t| u64::try_from(t).ok())
}

/// cort as memory forwarding finds it too (`gate::cort_program`).
fn cort_program() -> String {
    crate::gate::cort_program().to_string_lossy().into_owned()
}

/// Read the state once, as of `now` (unix seconds): `cort afk status --format json` under
/// `READ_TIMEOUT`.
pub fn read_at(now: u64) -> Supervisor {
    read_program(&cort_program(), READ_TIMEOUT, now)
}

/// Read the state once, as of `now`: `program afk status --format json` under `budget`. Every way
/// it can fail is `Unknown` with its reason.
pub fn read_program(program: &str, budget: Duration, now: u64) -> Supervisor {
    match run_bounded(program, &["afk", "status", "--format", "json"], budget) {
        BoundedOutcome::NotFound => unknown("cort not found"),
        BoundedOutcome::Failed => unknown("cort did not answer in time or could not be run"),
        BoundedOutcome::Ran(status, _) if !status.success() => unknown(&match status.code() {
            Some(code) => format!("cort exited {code}"),
            None => "cort was killed by a signal".to_owned(),
        }),
        BoundedOutcome::Ran(_, out) => parse_answer(&out, now),
    }
}

fn unknown(reason: &str) -> Supervisor {
    Supervisor::Unknown {
        reason: printable(&reason.replace(['\n', '\r'], " ")),
    }
}

/// cort's answer as the state: exactly the agreed shape. `afk` missing or not a boolean, and
/// (while afk) a `since` missing or unparseable, are `Unknown`; so is an `until` that is
/// there but is not a time, and so is a `maybe_back_at` that is there but is not a time
/// (judged exactly as a bad `until` is: the answer that carried it is `Unknown`, never a
/// guessed instant; missing or null is `None`, as an older cort answers). `overdue` in the
/// answer is never read -- it is computed from `until`. While present,
/// `since`/`until`/`note`/`maybe_back_at` are not cort's to be judged by and are left alone:
/// a `maybe_back_at` while not afk is ignored, the supervisor is there.
pub fn parse_answer(out: &str, _now: u64) -> Supervisor {
    let value: Value = match serde_json::from_str(out) {
        Ok(v) => v,
        Err(_) => return unknown("cort answer is not JSON"),
    };
    let Some(object) = value.as_object() else {
        return unknown("cort answer is not JSON");
    };
    let Some(afk) = object.get("afk").and_then(Value::as_bool) else {
        return unknown("`afk` is missing or not a boolean");
    };
    if !afk {
        return Supervisor::Present;
    }
    let Some(since) = object.get("since").and_then(Value::as_str) else {
        return unknown("`since` is missing or not a valid time");
    };
    if parse_rfc3339(since).is_none() {
        return unknown("`since` is missing or not a valid time");
    }
    let until = match object.get("until") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if parse_rfc3339(text).is_some() => Some(text.clone()),
        Some(_) => return unknown("`until` is not a valid time"),
    };
    let note = object
        .get("note")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let maybe_back_at = match object.get("maybe_back_at") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if parse_rfc3339(text).is_some() => Some(text.clone()),
        Some(_) => return unknown("`maybe_back_at` is not a valid time"),
    };
    Supervisor::Afk {
        since: since.to_owned(),
        until,
        note,
        maybe_back_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const NOW: u64 = 1_796_900_000;

    fn at(secs: u64) -> String {
        crate::fleet::rfc3339_utc(secs)
    }

    fn unknown_reason(out: &str) -> String {
        match parse_answer(out, NOW) {
            Supervisor::Unknown { reason } => reason,
            other => panic!("expected unknown, got {other:?}"),
        }
    }

    #[test]
    fn present_needs_no_since() {
        assert_eq!(parse_answer(r#"{"afk":false}"#, NOW), Supervisor::Present);
        assert_eq!(
            parse_answer(
                &format!(
                    r#"{{"afk":false,"since":"{}","until":null,"note":"x"}}"#,
                    at(NOW - 60)
                ),
                NOW
            ),
            Supervisor::Present
        );
        assert_eq!(Supervisor::Present.json(NOW), json!({"state": "present"}));
        assert_eq!(Supervisor::Present.line(NOW), "監督：在");
    }

    #[test]
    fn afk_carries_since_until_and_note() {
        let out = format!(
            r#"{{"afk":true,"since":"{}","until":"{}","note":"lunch"}}"#,
            at(NOW - 3600),
            at(NOW + 3600)
        );
        let got = parse_answer(&out, NOW);
        assert_eq!(
            got,
            Supervisor::Afk {
                since: at(NOW - 3600),
                until: Some(at(NOW + 3600)),
                note: Some("lunch".to_owned()),
                maybe_back_at: None,
            }
        );
        let v = got.json(NOW);
        assert_eq!(v["state"], "afk");
        assert_eq!(v["since"], at(NOW - 3600));
        assert_eq!(v["until"], at(NOW + 3600));
        assert_eq!(v["overdue"], false);
        assert!(v.get("reason").is_none(), "{v}");
        assert!(
            got.line(NOW).contains("監督：AFK，自 "),
            "{}",
            got.line(NOW)
        );
        assert!(got.line(NOW).contains("（預定 "), "{}", got.line(NOW));
        assert!(got.line(NOW).ends_with("回）"), "{}", got.line(NOW));
        assert!(!got.overdue(NOW));
        assert_eq!(got.notice_suffix(), "（監督 AFK，請改放 cort question）");
        assert_eq!(Supervisor::Present.notice_suffix(), "");
        assert_eq!(
            got.install_refusal_line().unwrap(),
            "wsl-keepalive install: 監督 AFK，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝"
        );
    }

    #[test]
    fn maybe_back_at_is_shown_as_a_hint_and_changes_no_state() {
        let plain_out = format!(
            r#"{{"afk":true,"since":"{}","until":"{}","note":"lunch"}}"#,
            at(NOW - 3600),
            at(NOW + 3600)
        );
        let plain = parse_answer(&plain_out, NOW);
        // without the field (an older cort) and with it null, the line is byte for byte the
        // same as before the field existed, and the JSON omits it
        let plain_line = format!(
            "監督：AFK，自 {}（預定 {} 回）",
            local_hhmm(&at(NOW - 3600)),
            local_hhmm(&at(NOW + 3600))
        );
        assert_eq!(plain.line(NOW), plain_line);
        assert!(
            plain.json(NOW).get("maybe_back_at").is_none(),
            "{}",
            plain.json(NOW)
        );
        let null_out = format!(
            r#"{{"afk":true,"since":"{}","until":"{}","note":"lunch","maybe_back_at":null,"overdue":false}}"#,
            at(NOW - 3600),
            at(NOW + 3600)
        );
        assert_eq!(parse_answer(&null_out, NOW), plain);

        // with the field (today, so no date): the hint after the parenthesis, and the field
        // in the JSON where cort gave it
        let hint_out = format!(
            r#"{{"afk":true,"since":"{}","until":"{}","note":"lunch","maybe_back_at":"{}","overdue":false}}"#,
            at(NOW - 3600),
            at(NOW + 3600),
            at(NOW)
        );
        let got = parse_answer(&hint_out, NOW);
        assert_eq!(
            got,
            Supervisor::Afk {
                since: at(NOW - 3600),
                until: Some(at(NOW + 3600)),
                note: Some("lunch".to_owned()),
                maybe_back_at: Some(at(NOW)),
            }
        );
        assert_eq!(
            got.line(NOW),
            format!(
                "{plain_line}，{} 有訊息，可能回來了（以 cort afk off 為準）",
                local_hhmm(&at(NOW))
            )
        );
        assert_eq!(got.json(NOW)["maybe_back_at"], at(NOW));

        // a hint only: still AFK for everything that asks -- is_afk, the notice suffix, the
        // install refusal, overdue, and the text a wake types
        assert!(got.is_afk(), "{got:?}");
        assert_eq!(got.notice_suffix(), plain.notice_suffix());
        assert_eq!(got.notice_suffix(), "（監督 AFK，請改放 cort question）");
        assert_eq!(got.install_refusal_line(), plain.install_refusal_line());
        assert_eq!(got.overdue(NOW), plain.overdue(NOW));
        assert_eq!(
            crate::fleet_wake::wake_text("go on", &got),
            crate::fleet_wake::wake_text("go on", &plain)
        );
        // and with the planned return already past, the hint does not un-overdue it either
        let past_out = format!(
            r#"{{"afk":true,"since":"{}","until":"{}","maybe_back_at":"{}"}}"#,
            at(NOW - 7200),
            at(NOW - 60),
            at(NOW)
        );
        let past = parse_answer(&past_out, NOW);
        assert!(past.is_afk(), "{past:?}");
        assert!(past.overdue(NOW), "{past:?}");
        assert!(
            past.line(NOW).contains("回，已過），"),
            "{}",
            past.line(NOW)
        );
        assert_eq!(past.json(NOW)["overdue"], true);
    }

    #[test]
    fn maybe_back_at_not_today_carries_its_date_and_without_until_still_shows() {
        // 24 hours before `now` is never today's local date
        let yesterday = NOW - 86_400;
        let shown = crate::fleet_report::local_time(yesterday);
        let with_until = format!(
            r#"{{"afk":true,"since":"{}","until":"{}","maybe_back_at":"{}"}}"#,
            at(NOW - 90_000),
            at(NOW + 3600),
            at(yesterday)
        );
        let got = parse_answer(&with_until, NOW);
        assert_eq!(
            got.line(NOW),
            format!(
                "監督：AFK，自 {}（預定 {} 回），{} {} 有訊息，可能回來了（以 cort afk off 為準）",
                local_hhmm(&at(NOW - 90_000)),
                local_hhmm(&at(NOW + 3600)),
                shown.get(..10).unwrap(),
                shown.get(11..16).unwrap()
            )
        );
        // no until: no parenthesis, the hint stands on its own after `自 HH:MM`
        let no_until = format!(
            r#"{{"afk":true,"since":"{}","until":null,"maybe_back_at":"{}"}}"#,
            at(NOW - 3600),
            at(NOW)
        );
        let got = parse_answer(&no_until, NOW);
        assert_eq!(
            got.line(NOW),
            format!(
                "監督：AFK，自 {}，{} 有訊息，可能回來了（以 cort afk off 為準）",
                local_hhmm(&at(NOW - 3600)),
                local_hhmm(&at(NOW))
            )
        );
        let v = got.json(NOW);
        assert_eq!(v["maybe_back_at"], at(NOW));
        assert!(v.get("until").is_none(), "{v}");
        assert!(v.get("overdue").is_none(), "{v}");
    }

    #[test]
    fn maybe_back_at_while_present_is_ignored_and_a_bad_one_while_afk_is_unknown() {
        // while present the field is not cort's to be judged by: valid or bad, the
        // supervisor is there, and nothing of it reaches the line or the JSON
        for maybe in [at(NOW).as_str(), "soon", "2026-02-31T00:00:00Z"] {
            let out = format!(r#"{{"afk":false,"maybe_back_at":"{maybe}"}}"#);
            let got = parse_answer(&out, NOW);
            assert_eq!(got, Supervisor::Present, "{out}");
            assert_eq!(got.line(NOW), "監督：在");
            assert_eq!(got.json(NOW), json!({"state": "present"}));
            assert!(!got.is_afk(), "{got:?}");
        }
        let out = r#"{"afk":false,"maybe_back_at":5}"#;
        assert_eq!(parse_answer(out, NOW), Supervisor::Present);

        // while afk, a maybe_back_at that is there but is not a time is judged as a bad
        // until is: the whole answer is Unknown, never a guessed instant
        for bad in [
            r#"{"afk":true,"since":"2026-01-01T00:00:00Z","maybe_back_at":"soon"}"#,
            r#"{"afk":true,"since":"2026-01-01T00:00:00Z","maybe_back_at":"2026-02-31T00:00:00Z"}"#,
            r#"{"afk":true,"since":"2026-01-01T00:00:00Z","maybe_back_at":5}"#,
            r#"{"afk":true,"since":"2026-01-01T00:00:00Z","maybe_back_at":true}"#,
            r#"{"afk":true,"since":"2026-01-01T00:00:00Z","maybe_back_at":[]}"#,
        ] {
            let reason = unknown_reason(bad);
            assert!(
                reason.contains("`maybe_back_at` is not a valid time"),
                "{bad}: {reason}"
            );
        }
    }

    #[test]
    fn afk_without_until_has_no_parenthesis_and_no_overdue_field() {
        let got = parse_answer(
            &format!(r#"{{"afk":true,"since":"{}","until":null}}"#, at(NOW - 60)),
            NOW,
        );
        let line = got.line(NOW);
        assert!(line.contains("監督：AFK，自 "), "{line}");
        assert!(!line.contains("預定"), "{line}");
        let v = got.json(NOW);
        assert!(v.get("until").is_none(), "{v}");
        assert!(v.get("overdue").is_none(), "{v}");
        // a missing until is the same as a null one
        assert_eq!(
            parse_answer(
                &format!(r#"{{"afk":true,"since":"{}"}}"#, at(NOW - 60)),
                NOW
            ),
            got
        );
    }

    #[test]
    fn afk_past_its_until_is_still_afk_and_overdue() {
        let got = parse_answer(
            &format!(
                r#"{{"afk":true,"since":"{}","until":"{}"}}"#,
                at(NOW - 7200),
                at(NOW - 60)
            ),
            NOW,
        );
        assert!(got.is_afk(), "{got:?}");
        assert!(got.overdue(NOW));
        assert!(got.line(NOW).contains("回，已過）"), "{}", got.line(NOW));
        assert_eq!(got.json(NOW)["overdue"], true);
    }

    #[test]
    fn corts_own_overdue_contradicting_until_is_ignored_both_ways() {
        // `until` already past but cort says `"overdue":false`: computed from `until`
        // here, so the line says 已過 and the JSON says true
        let past = parse_answer(
            &format!(
                r#"{{"afk":true,"since":"{}","until":"{}","overdue":false}}"#,
                at(NOW - 7200),
                at(NOW - 60)
            ),
            NOW,
        );
        assert!(past.is_afk(), "{past:?}");
        assert!(past.overdue(NOW), "{past:?}");
        assert_eq!(
            past.line(NOW),
            format!(
                "監督：AFK，自 {}（預定 {} 回，已過）",
                local_hhmm(&at(NOW - 7200)),
                local_hhmm(&at(NOW - 60))
            )
        );
        assert_eq!(past.json(NOW)["overdue"], true);

        // `until` ahead but cort says `"overdue":true`: computed from `until` here,
        // so no 已過 and the JSON says false
        let ahead = parse_answer(
            &format!(
                r#"{{"afk":true,"since":"{}","until":"{}","overdue":true}}"#,
                at(NOW - 3600),
                at(NOW + 3600)
            ),
            NOW,
        );
        assert!(ahead.is_afk(), "{ahead:?}");
        assert!(!ahead.overdue(NOW), "{ahead:?}");
        assert_eq!(
            ahead.line(NOW),
            format!(
                "監督：AFK，自 {}（預定 {} 回）",
                local_hhmm(&at(NOW - 3600)),
                local_hhmm(&at(NOW + 3600))
            )
        );
        assert!(!ahead.line(NOW).contains("已過"), "{}", ahead.line(NOW));
        assert_eq!(ahead.json(NOW)["overdue"], false);
    }

    #[test]
    fn every_bad_answer_is_unknown_with_its_reason() {
        for (out, why) in [
            ("", "not JSON"),
            ("not json", "not JSON"),
            ("[1,2]", "not JSON"),
            (r#"{"since":"2026-01-01T00:00:00Z"}"#, "`afk` is missing"),
            (r#"{"afk":"yes"}"#, "`afk` is missing"),
            (r#"{"afk":1}"#, "`afk` is missing"),
            (r#"{"afk":true}"#, "`since` is missing"),
            (r#"{"afk":true,"until":null}"#, "`since` is missing"),
            (r#"{"afk":true,"since":7}"#, "`since` is missing"),
            (r#"{"afk":true,"since":"yesterday"}"#, "`since` is missing"),
            (
                r#"{"afk":true,"since":"2026-01-01T00:00:00Z","until":"soon"}"#,
                "`until` is not a valid time",
            ),
            (
                r#"{"afk":true,"since":"2026-01-01T00:00:00Z","until":5}"#,
                "`until` is not a valid time",
            ),
        ] {
            let reason = unknown_reason(out);
            assert!(reason.contains(why), "{out:?}: {reason:?}");
            assert!(!reason.contains(['\n', '\r']), "{reason:?}");
        }
        let unknown = parse_answer("oops", NOW);
        assert_eq!(unknown.line(NOW), "監督：不知道（cort answer is not JSON）");
        assert_eq!(
            unknown.json(NOW),
            json!({"state": "unknown", "reason": "cort answer is not JSON"})
        );
        assert_eq!(
            unknown.install_refusal_line().unwrap(),
            "wsl-keepalive install: 不知道監督在不在：cort answer is not JSON，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝"
        );
        assert_eq!(Supervisor::Present.install_refusal_line(), None);
        assert_eq!(parse_answer("oops", NOW).notice_suffix(), "");
    }

    #[test]
    fn offset_and_fractional_times_parse() {
        // 2026-01-01T08:00:00+08:00 is 2026-01-01T00:00:00Z
        assert_eq!(
            parse_rfc3339("2026-01-01T08:00:00+08:00"),
            Some(1_767_225_600)
        );
        assert_eq!(
            parse_rfc3339("2026-01-01T00:00:00.500Z"),
            Some(1_767_225_600)
        );
        assert_eq!(
            parse_rfc3339("2025-12-31T19:00:00-05:00"),
            Some(1_767_225_600)
        );
        for bad in [
            "2026-01-01",
            "2026-01-01 00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00+24:00",
            "2026-01-01T00:00:00.",
            "T00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
        // an offset answer is afk, not unknown
        let got = parse_answer(
            r#"{"afk":true,"since":"2026-01-01T08:00:00+08:00","until":null}"#,
            NOW,
        );
        assert!(got.is_afk(), "{got:?}");
    }

    #[test]
    fn impossible_dates_and_offsets_are_not_times_and_so_unknown() {
        // valid edges: February 29 of a leap year (2024, and 2000 by the 400 rule),
        // `-00:00` as the offset 0, and a fractional part
        assert!(parse_rfc3339("2024-02-29T00:00:00Z").is_some());
        assert!(parse_rfc3339("2000-02-29T23:59:59Z").is_some());
        assert_eq!(
            parse_rfc3339("2026-01-01T00:00:00-00:00"),
            parse_rfc3339("2026-01-01T00:00:00Z")
        );
        assert_eq!(
            parse_rfc3339("2026-01-01T00:00:00.500+08:00"),
            parse_rfc3339("2026-01-01T08:00:00+08:00").map(|t| t - 8 * 3600)
        );
        for bad in [
            // days that do not exist in their month, leap years included
            "2026-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2024-02-30T00:00:00Z",
            "2026-02-31T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-01-32T00:00:00Z",
            "2026-01-00T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-00-01T00:00:00Z",
            // clock ranges
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:60:00Z",
            "2026-01-01T00:00:61Z",
            // offsets that are not exactly `±HH:MM`
            "2026-01-01T00:00:00+1:2",
            "2026-01-01T00:00:00+0100",
            "2026-01-01T00:00:00+01:0",
            "2026-01-01T00:00:00+01:000",
            "2026-01-01T00:00:00+001:00",
            "2026-01-01T00:00:00+24:00",
            "2026-01-01T00:00:00+01:60",
            "2026-01-01T00:00:00+",
            "2026-01-01T00:00:00z",
            "2026-01-01t00:00:00Z",
            // a sign in a field is not a digit, whatever the field: `parse` alone
            // would read `+1` (and `-1`) as a number of the right width
            "+026-01-01T00:00:00Z",
            "-026-01-01T00:00:00Z",
            "2026-+1-01T00:00:00Z",
            "2026-01-+1T00:00:00Z",
            "2026-01-01T+1:00:00Z",
            "2026-01-01T-1:00:00Z",
            "2026-01-01T00:+1:00Z",
            "2026-01-01T00:00:+1Z",
            "2026-01-01T00:00:-1Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
            // and so an afk answer carrying one is Unknown, never a guessed time
            let out = format!(r#"{{"afk":true,"since":"{bad}","until":null}}"#);
            assert!(
                matches!(parse_answer(&out, NOW), Supervisor::Unknown { .. }),
                "{bad}"
            );
            let out = format!(r#"{{"afk":true,"since":"2026-01-01T00:00:00Z","until":"{bad}"}}"#);
            assert!(
                matches!(parse_answer(&out, NOW), Supervisor::Unknown { .. }),
                "until {bad}"
            );
        }
    }

    fn script(dir: &std::path::Path, body: &str) -> String {
        let program = dir.join("cort");
        // Written by a child process, never by this one: see `fleet_tmux::write_program`
        // (`Text file busy` when a parallel test forks a writer).
        crate::fleet_tmux::write_program(&program, body);
        program.to_string_lossy().into_owned()
    }

    #[test]
    fn a_missing_cort_is_unknown_not_found() {
        let t = tempfile::tempdir().unwrap();
        let got = read_program(
            &t.path().join("no-cort").to_string_lossy(),
            Duration::from_secs(5),
            NOW,
        );
        assert_eq!(
            got,
            Supervisor::Unknown {
                reason: "cort not found".to_owned()
            }
        );
    }

    #[test]
    fn a_fake_cort_answers_afk_and_its_arguments_are_the_agreed_ones() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("argv");
        let program = script(
            t.path(),
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {}; done\n\
                 printf '{{\"afk\":true,\"since\":\"{}\",\"until\":null,\"note\":null,\"maybe_back_at\":null,\"overdue\":false}}\\n'\n",
                record.display(),
                at(NOW - 60)
            ),
        );
        let got = read_program(&program, Duration::from_secs(5), NOW);
        assert!(got.is_afk(), "{got:?}");
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            // as the cort that shipped takes it (`cort afk status [--format <json|lean>]`):
            // `--json` is refused there (invalid_argument), seen when cort a1 landed
            "afk\nstatus\n--format\njson\n"
        );
    }

    #[test]
    fn a_nonzero_exit_and_a_slow_cort_are_unknown() {
        let t = tempfile::tempdir().unwrap();
        let failing = script(t.path(), "#!/bin/sh\nexit 7\n");
        match read_program(&failing, Duration::from_secs(5), NOW) {
            Supervisor::Unknown { reason } => assert!(reason.contains("exited 7"), "{reason}"),
            other => panic!("{other:?}"),
        }
        let slow = script(t.path(), "#!/bin/sh\nsleep 30\n");
        let began = std::time::Instant::now();
        let got = read_program(&slow, Duration::from_millis(200), NOW);
        assert!(matches!(got, Supervisor::Unknown { .. }), "{got:?}");
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
    }
}
