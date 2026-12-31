//! Reading fleet rows: per-host summary, the human table, and `pick` ordering.
use crate::fleet_nicks::{display_width, pad};
use crate::fleet_store::{idle_text, sleep_state, FailKind, Row, SleepReading, SleepState};
use serde::Serialize;

/// A row older than this (seconds) is reported IDLE: machines only report while running gates, so
/// silence means no work. Its resources are the last reported values. Older than the report
/// stale limit (`fleet_settings::REPORT_STALE_MIN`, 30 minutes where unset) it is STALE instead:
/// read exactly as an IDLE row is, but nothing in it is presented as now.
pub const IDLE_SECS: u64 = 180;

/// The warm-up window a row is read with when it reports none. A row of a build that reports
/// `capacity.warmup_secs` is read with that -- the machine's own `CLAUDECAT_RESERVE_WARMUP_SECS`,
/// which is how long its reservations last; one that reports none gets the gate's default.
const DEFAULT_WARMUP_SECS: u64 = crate::gate::DEFAULT_RESERVE_WARMUP_SECS;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Ok,
    Idle,
    /// No report for longer than the stale limit: read as IDLE is, but said plainly, so its last
    /// reported values cannot be taken for now.
    Stale,
    Unknown,
}

/// The last automatic fleet push on this machine that failed, kept only on that machine (the
/// note beside `fleet-last-push`; see `fleet_cmd`): when it failed, how many automatic pushes
/// have failed in a row since the last success, and what kind of failure it was.
/// `http_status` is set only where the database answered HTTP. A successful push removes
/// the note, so its presence says the newest snapshot has not reached the fleet.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct PushFailed {
    pub at_secs: u64,
    pub consecutive: u64,
    pub kind: FailKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

impl PushFailed {
    /// The one line `claudecat fleet` prints above its table while the note stands. It
    /// says the kind in words of ours and ends by naming `claudecat fleet push` as the
    /// way to see the whole error.
    pub fn line(&self) -> String {
        format!(
            "last automatic fleet push failed at {} ({} in a row): {}; \
             run `claudecat fleet push` to see the whole error",
            crate::fleet::rfc3339_utc(self.at_secs),
            self.consecutive,
            self.kind.phrase(self.http_status)
        )
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One machine, as its last row tells. Every figure is None where the row cannot tell it: a
/// machine whose resources could not be read, or a build older than the figure.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Summary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkouts: Option<Vec<String>>,
    pub host: String,
    pub os: String,
    pub state: State,
    pub updated_at: String,
    pub age_secs: u64,
    pub cpus: Option<u64>,
    pub mem_total_mb: Option<u64>,
    pub load_1m: Option<f64>,
    pub max_load: Option<f64>,
    /// Load, in cores, that can still be added before the limit; never negative. Of a fresh row as
    /// it reported it, reservations subtracted; otherwise what the measured load leaves.
    pub load_headroom: Option<f64>,
    pub mem_available_mb: Option<u64>,
    /// Memory, in MB, that a new run can still get: as the fresh row reported it, reservations
    /// subtracted; otherwise all that is available.
    pub mem_headroom_mb: Option<u64>,
    /// Why a new build or test run would be denied on the machine now. Empty when it would start.
    pub blocked: Vec<String>,
    /// Runs still warming up on the machine, 0 in a row that has outlived its reservations; None
    /// where the build reports no capacity.
    pub warming: Option<usize>,
    /// Jobs under `gate run`: the machine's registrations, one per job whatever the number of
    /// compilers it has running. None where the row cannot tell -- the build reports no holders,
    /// or the machine is idle and has stopped reporting -- rather than 0, which would say that
    /// nothing runs.
    pub holders: Option<usize>,
    /// Compiler processes on the machine, as `status` lists them; None as for `holders`.
    pub compiling: Option<usize>,
    pub sessions_busy: usize,
    /// Claude sessions running on the machine.
    pub sessions_total: usize,
    pub sessions_unsupported: bool,
    /// Desired sessions of the machine that are not running (4.7): None where the machine told
    /// nothing of them, which is not 0 (and is not written).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_missing: Option<usize>,
    /// Desired sessions whose Claude runs with the remote control its row asks for off (4.8):
    /// None where the machine told nothing of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_no_rc: Option<usize>,
    /// How many of the machine's desired sessions run under each login variant
    /// (`subscription`/`gateway`, as the snapshot's rows tell them): not written where no row
    /// told a variant — a build before the field, or nothing readable there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variants: Option<std::collections::BTreeMap<String, usize>>,
    /// The commit the machine's binary was built from, as its row tells it; null in a row of a
    /// build before it.
    pub build: Option<String>,
    /// The tools the machine depends on (codex, turso, wrangler, agy), as its row tells them:
    /// None where the row told nothing of them, which is not written. Within them `agy` keeps
    /// its own not-told (`None`, no key) apart from not-installed (`Some(None)`, `null`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<crate::fleet_tools::Tools>,
    /// The non-interactive-ssh probe of this host (`fleet tools --check-ssh`): only ever set
    /// by that command, on the one row it asked about, and not written otherwise -- a row
    /// that was not asked over ssh carries no `ssh_check` key, as a build before the field
    /// did. It sits beside `tools`, never in place of it: a host logged in at home and
    /// missing over ssh tells both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_check: Option<crate::fleet_tools::SshCheck>,
    /// What people call the machine (`fleet nick`): None where it has no nickname, or the
    /// nicknames could not be read; not written then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nick: Option<String>,
    /// The host is expected to be asleep (`fleet asleep`): its stale or unreachable report
    /// reads as asleep first, not as a fault. `false` -- and not written -- where it is not
    /// marked, or the marks could not be read.
    #[serde(default, skip_serializing_if = "is_false")]
    pub asleep_expected: bool,
    /// The note of the host's expected-asleep mark (`fleet asleep set --note`): only ever
    /// set with `asleep_expected`, and only where a note was given; not written otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The host's sleep state (`sleep`), set only where the host is on the always-on list and
    /// that list could be read: `will_sleep` with `idle_secs` and `which`, `never`, or
    /// `unknown` where the setting cannot be told -- never read as `never`. Not written
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleep: Option<SleepInfo>,
    /// The host's scheduled wake (`wake-timer`), set only where the host has a setting and
    /// that could be read: the setting and its last recorded wake. Not written otherwise,
    /// so a host with no setting -- and every row of `fleet pick` -- is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_timer: Option<crate::fleet_wake_timer::WakeTimerInfo>,
    /// This machine's last failed automatic push, as its local note tells it: only ever set on
    /// this machine's own row, and only by `fleet` reading its own note. None -- and not
    /// written -- everywhere else, other machines' rows included: their notes are theirs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_failed: Option<PushFailed>,
}

/// One always-on host's sleep state, as `fleet --json` writes it in that host's row under
/// `sleep`: `{"state":"will_sleep","idle_secs":900,"which":"sleep","unattended_secs":120}`
/// where it will sleep (`which` is `sleep` or `hibernate` -- the shorter of those two
/// timeouts), `{"state":"never",...}` where both are `never`, and `{"state":"unknown",...}`
/// where the sleep setting cannot be told. `unattended_secs` is a fact of its own, carried
/// for every host with a sleep field: the unattended sleep timeout in seconds (`0` where it
/// was read as `never`), `null` where it is not known. It never decides `state` -- Windows
/// applies it only after the machine was woken with nobody at it, not when idle.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct SleepInfo {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub which: Option<&'static str>,
    pub unattended_secs: Option<u64>,
}

impl SleepInfo {
    fn of(state: SleepState, unattended_secs: Option<u64>) -> SleepInfo {
        match state {
            SleepState::WillSleep { secs, which } => SleepInfo {
                state: "will_sleep",
                idle_secs: Some(secs),
                which: Some(which),
                unattended_secs,
            },
            SleepState::Never => SleepInfo {
                state: "never",
                idle_secs: None,
                which: None,
                unattended_secs,
            },
            SleepState::Unknown => SleepInfo {
                state: "unknown",
                idle_secs: None,
                which: None,
                unattended_secs,
            },
        }
    }
}

/// The BUILD cell: the commit's first 7 hex, `-dirty` kept, `unknown` as it is; a dash where the
/// row told none, and `?` for anything that is none of these, so a stray value cannot stretch
/// the table.
pub fn short_build(build: Option<&str>) -> String {
    let Some(b) = build else {
        return "-".to_owned();
    };
    if b == "unknown" {
        return b.to_owned();
    }
    let (head, dirty) = match b.strip_suffix("-dirty") {
        Some(head) => (head, "-dirty"),
        None => (b, ""),
    };
    if head.len() == 40 && head.bytes().all(|c| c.is_ascii_hexdigit()) {
        format!("{}{dirty}", &head[..7])
    } else {
        "?".to_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Pool {
    Gradle,
    Other,
}

/// Memory a new Gradle run is assumed to need, in MB: the gate's default estimate for one test
/// fork (`DEFAULT_RESERVE_GRADLE_MB`).
pub const GRADLE_NEED_MB: u64 = 3072;
/// Load a new Gradle run is assumed to need, in cores: the gate's default for one test fork
/// (`DEFAULT_RESERVE_GRADLE_LOAD`).
pub const GRADLE_NEED_LOAD: f64 = 1.0;
/// The same for a run of the other pool that names no toolchain (`DEFAULT_RESERVE_OTHER_MB`); it
/// asks for no load.
pub const OTHER_NEED_MB: u64 = 1024;
pub const OTHER_NEED_LOAD: f64 = 0.0;

/// What a job asks of its host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Need {
    /// Memory, in MB.
    pub mb: u64,
    /// Load, in cores.
    pub load: f64,
}

impl Need {
    /// Nothing asked: every host with any room at all.
    pub const NOTHING: Need = Need { mb: 0, load: 0.0 };
}

impl Pool {
    /// What a new run of the pool is assumed to need: the needs `fleet pick --kind` sets.
    pub fn need(self) -> Need {
        match self {
            Pool::Gradle => Need {
                mb: GRADLE_NEED_MB,
                load: GRADLE_NEED_LOAD,
            },
            Pool::Other => Need {
                mb: OTHER_NEED_MB,
                load: OTHER_NEED_LOAD,
            },
        }
    }
}

/// A host fit for a job, with what it has left for it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Pick {
    pub caps: Option<Vec<String>>,
    pub checkouts_known: bool,
    pub host: String,
    /// Cores that can still be added before the limit; never negative.
    pub load_headroom: f64,
    /// MB a new run can still get.
    pub mem_headroom_mb: u64,
    pub cpus: Option<u64>,
    pub mem_total_mb: Option<u64>,
    pub load_1m: f64,
    pub max_load: f64,
    /// Always empty: a host with a reason in it is not listed.
    pub blocked: Vec<String>,
    /// The figures are the last reported ones of a machine that has gone quiet.
    pub idle: bool,
    /// Seconds since the machine last reported (`age_secs` of its row).
    pub age_secs: u64,
    /// The report is older than the stale limit (`CLAUDECAT_FLEET_STALE_MIN`): its figures may
    /// be long past, so it is listed after the fresh ones.
    pub stale: bool,
    /// Whether the host can be dispatched to: this machine or a usable `claudecat_fleet_hosts`
    /// row (`true`), neither (`false`), or not told where the hosts table could not be read.
    pub route: Option<bool>,
}

impl Pick {
    /// `no-route`: told unreachable. Untold (`None`) is not -- never a guess.
    pub fn no_route(&self) -> bool {
        self.route == Some(false)
    }
}

/// The reachability of the hosts of a pick, as `fleet hosts` tells it and this machine knows
/// itself: a host is routable when it is this machine (`me`, the name `resolve_host()` gives) or
/// has a usable row in `claudecat_fleet_hosts`; one that is neither is `no-route`. Where the
/// table could not be read no route is told, which is not `no-route`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Routes {
    Known {
        me: Option<String>,
        with_row: std::collections::HashSet<String>,
    },
    Untold,
}

impl Routes {
    /// The routes of a read hosts table: `me` this machine's own name, and the hosts that have a
    /// usable row.
    pub fn known(me: Option<String>, with_row: impl IntoIterator<Item = String>) -> Routes {
        Routes::Known {
            me,
            with_row: with_row.into_iter().collect(),
        }
    }

    /// The routes of a hosts table that could not be read: untold, and no host guessed
    /// `no-route`.
    pub fn untold() -> Routes {
        Routes::Untold
    }

    /// The route of one host: `Some(true)` where it can be reached, `Some(false)` where it is
    /// `no-route`, `None` where the table could not be read.
    pub fn route(&self, host: &str) -> Option<bool> {
        match self {
            Routes::Known { me, with_row } => {
                Some(me.as_deref() == Some(host) || with_row.contains(host))
            }
            Routes::Untold => None,
        }
    }
}

/// The default of `CLAUDECAT_FLEET_STALE_MIN`, in minutes: past this age a pick is `stale`.
pub const DEFAULT_STALE_MIN: u64 = 120;

/// The stale limit in seconds, as `CLAUDECAT_FLEET_STALE_MIN` states it: minutes, a positive
/// integer, `DEFAULT_STALE_MIN` where the variable is not set. Any other value is `Err` naming
/// the variable and the value -- not silently the default, which would call old load fresh.
pub fn stale_secs(value: Option<&str>) -> Result<u64, String> {
    let minutes = match value {
        None => DEFAULT_STALE_MIN,
        Some(v) => v.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
            format!("CLAUDECAT_FLEET_STALE_MIN must be a positive integer of minutes, got {v}")
        })?,
    };
    Ok(minutes.saturating_mul(60))
}

/// What `fleet pick` is asked: the needs of the job, the age past which a report is `stale`, the
/// routes of the hosts, and the `--routable` and `--fresh` filters.
#[derive(Clone, Debug)]
pub struct PickAsk {
    pub checkouts: Vec<String>,
    pub caps: Vec<String>,
    pub host_caps: std::collections::HashMap<String, Vec<String>>,
    pub need: Need,
    /// The stale limit, in seconds (of `CLAUDECAT_FLEET_STALE_MIN`).
    pub stale_secs: u64,
    pub routes: Routes,
    /// `--routable`: leave the `no-route` hosts out.
    pub routable_only: bool,
    /// `--fresh`: leave the stale hosts out.
    pub fresh_only: bool,
}

/// Seconds since the epoch for `YYYY-MM-DDTHH:MM:SSZ`; None for anything else. Every
/// field is ASCII digits only, of its exact width: a bare `parse` would take a sign
/// (`2026-+1-01T…`, an hour of `+1` or `-1`), which is not a field of that width.
pub fn parse_rfc3339_utc(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| {
        let field = s.get(r)?;
        if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        field.parse::<i64>().ok()
    };
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // days from civil (Howard Hinnant), the inverse of dates::civil_from_days
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss).ok()
}

/// `12s`, `5m`, `3h`, `2d`.
pub fn format_age(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// Why a new build or test run would be denied on the machine now. A machine that reports
/// `capacity` says so itself; one that reports none -- every build older than it, counting slots
/// or not, which decides nothing here -- is judged on its measured load, all that the top-level
/// figures tell about it.
fn blocked(status: &serde_json::Value, load_1m: Option<f64>, max_load: Option<f64>) -> Vec<String> {
    if let Some(reasons) = status
        .get("capacity")
        .filter(|capacity| capacity.is_object())
        .and_then(|capacity| capacity.get("blocked"))
        .and_then(serde_json::Value::as_array)
    {
        return reasons
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    load_1m
        .zip(max_load)
        .filter(|(load, max_load)| load > max_load)
        .map(|_| vec!["load".to_owned()])
        .unwrap_or_default()
}

/// `summarize_with_report_stale` at the default report stale limit. Known limit, left as it is:
/// an `updated_at` further in the future than the limit is not stale here (its age saturates at
/// 0), unlike `fleet sessions`' `report_is_stale` — changing it would change what `fleet pick`
/// does with such a row, so fixing it waits for that to be decided.
pub fn summarize(row: &Row, now: u64) -> Summary {
    summarize_with_report_stale(
        row,
        now,
        crate::fleet_settings::DEFAULT_REPORT_STALE_MIN * 60,
    )
}

/// `summarize` at a fleet's report stale limit (seconds): past it a readable row is STALE, at it
/// IDLE, inside `IDLE_SECS` OK. An `updated_at` that cannot be read has no age to tell and is
/// never fresh: it is past any limit. Everything IDLE gets, a STALE row gets.
pub fn summarize_with_report_stale(row: &Row, now: u64, report_stale_secs: u64) -> Summary {
    let snap = &row.snapshot;
    let unreadable_at = parse_rfc3339_utc(&row.updated_at).is_none();
    let age_secs = parse_rfc3339_utc(&row.updated_at).map_or(u64::MAX, |t| now.saturating_sub(t));
    let status = snap.status.as_ref();
    let state = if status.is_none() {
        State::Unknown
    } else if unreadable_at || age_secs > report_stale_secs {
        State::Stale
    } else if age_secs > IDLE_SECS {
        State::Idle
    } else {
        State::Ok
    };
    let null = serde_json::Value::Null;
    let st = status.unwrap_or(&null);
    let idle = matches!(state, State::Idle | State::Stale);
    let capacity = st.get("capacity").filter(|c| c.is_object());
    let (load_1m, max_load) = (st["load_1m"].as_f64(), st["limits"]["max_load"].as_f64());
    let mem_available_mb = st["mem_available_mb"].as_u64();
    // Row age. A machine pushes at most once a minute, so by the time its row is read the runs it
    // held memory and load for may be past the warm-up window: what they reserved has by then shown
    // up in the measured load and the available memory, or never will. So a row older than the
    // window is read without its reservations -- the headroom is what the measured load leaves of
    // the limit and all that is available -- and a `load` block in it that only they caused, the
    // measured load being within the limit, is dropped with them. A fresh row keeps what it
    // reported.
    //
    // The window is the reporting machine's own, `capacity.warmup_secs`: the reservations in the
    // row decay over that long, whatever it is, and every run in it is past the window once the row
    // is. A row that reports none gets the default.
    let warmup_secs = capacity
        .and_then(|c| c["warmup_secs"].as_u64())
        .unwrap_or(DEFAULT_WARMUP_SECS);
    let past_warmup = age_secs > warmup_secs;
    // A figure of the capacity, in a row young enough for its reservations to count.
    let fresh = |figure: &str| {
        capacity
            .filter(|_| !past_warmup)
            .and_then(|c| c.get(figure))
    };
    // `gate run --hold-load`: held for as long as its holder lives, so past the warm-up window as
    // well -- but not once the row is IDLE: a machine that stopped reporting may have no holder
    // left. A build that reports no holds holds none.
    let held = capacity
        .and_then(|c| c["held_load"].as_f64())
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(0.0);
    let held_now = if idle { 0.0 } else { held };
    // What is still warming up: nothing once the row is past its window. A row can be IDLE and
    // still inside it when its window is longer than IDLE_SECS. None where a fresh row reports no
    // figure.
    let warming_load = if past_warmup {
        Some(0.0)
    } else {
        fresh("reserved_load").and_then(serde_json::Value::as_f64)
    };
    let measured = load_1m
        .zip(max_load)
        .map(|(load, max)| crate::gate::at_least_zero(max - load - held_now));
    // An IDLE row: the limit less the measured load and what is still warming up -- worked out
    // afresh, the reported headroom having been floored at 0 with the holds taken out.
    let idle_headroom = load_1m
        .zip(max_load)
        .zip(warming_load)
        .filter(|_| idle)
        .map(|((load, max), warming)| crate::gate::at_least_zero(max - load - warming));
    let mut blocked = blocked(st, load_1m, max_load);
    // A `load` block that what is left out of the row -- its reservations once stale, its holds
    // once IDLE -- alone caused is dropped with them.
    if (past_warmup || idle)
        && load_1m
            .zip(max_load)
            .zip(warming_load)
            .is_some_and(|((load, max), warming)| load + warming + held_now <= max)
    {
        blocked.retain(|why| why != "load");
    }
    // Two figures, not their sum: a `gate run` is one job, however many compilers it has running.
    // An idle machine has stopped reporting, so what runs on it now is not to be known: None, not
    // 0. So is None for a build that reports no such list.
    let counted = |figure: &str| st[figure].as_array().map(Vec::len).filter(|_| !idle);
    Summary {
        checkouts: snap.checkouts.clone(),
        build: snap.build.clone(),
        host: row.host.clone(),
        os: snap.os.clone(),
        state,
        updated_at: row.updated_at.clone(),
        age_secs,
        cpus: st["limits"]["cpus"].as_u64(),
        mem_total_mb: st["limits"]["mem_total_mb"].as_u64(),
        load_1m,
        max_load,
        // Never negative, whatever a build before the floor reported. A fresh row reported its
        // holds subtracted; an IDLE one is worked out without them. A row of a build before the
        // holds that reports no `reserved_load` reports its headroom as it is.
        load_headroom: idle_headroom
            .or_else(|| {
                fresh("load_headroom")
                    .and_then(serde_json::Value::as_f64)
                    .map(crate::gate::at_least_zero)
            })
            .or(measured),
        mem_available_mb,
        mem_headroom_mb: fresh("mem_headroom_mb")
            .and_then(serde_json::Value::as_u64)
            .or(mem_available_mb),
        blocked,
        // Nothing in a stale row is warming up any more.
        warming: capacity
            .and_then(|c| c["warming"].as_u64())
            .and_then(|w| usize::try_from(w).ok())
            .map(|warming| if past_warmup { 0 } else { warming }),
        holders: counted("holders"),
        compiling: counted("compiling"),
        sessions_busy: if idle {
            0
        } else {
            snap.sessions.iter().filter(|s| s.cpu_percent > 5.0).count()
        },
        sessions_total: snap.sessions.len(),
        sessions_unsupported: snap.sessions_unsupported,
        desired_missing: snap
            .desired_sessions
            .as_deref()
            .map(crate::fleet_ensure::miss_count),
        desired_no_rc: snap
            .desired_sessions
            .as_deref()
            .map(crate::fleet_ensure::no_rc_count),
        // counted from the rows already in hand, only where a variant was told: a machine
        // whose snapshot told none keeps no key, as a build before the field did
        variants: snap.desired_sessions.as_deref().and_then(|rows| {
            let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
            for row in rows {
                if let Some(variant) = &row.variant {
                    *counts.entry(variant.clone()).or_default() += 1;
                }
            }
            (!counts.is_empty()).then_some(counts)
        }),
        tools: snap.tools.clone(),
        ssh_check: None,
        nick: None,
        asleep_expected: false,
        note: None,
        sleep: None,
        wake_timer: None,
        push_failed: None,
    }
}

/// The `sleep` field of every always-on host's row, from its last reading: a host with no
/// reading, or a value that is not known, is `unknown`, never `never`. A host off the list
/// keeps no field. `unattended_secs` rides along for every such host (its reading's
/// unattended timeout, `null` where not known), wake-timer setting or not.
pub fn attach_sleep(rows: &mut [Summary], always_on: &[String], readings: &[SleepReading]) {
    for row in rows {
        if always_on.iter().any(|h| h == &row.host) {
            let reading = readings.iter().find(|r| r.host == row.host);
            row.sleep = Some(SleepInfo::of(
                sleep_state(reading),
                reading.and_then(|r| r.unattended_sleep_secs),
            ));
        }
    }
}

/// The line `claudecat fleet` puts above its table: every always-on host whose last reading
/// is not `never`, each with how long it may idle and which of the two timeouts, and every
/// always-on host whose setting cannot be told as 「讀不到」 -- never taken as `never`, so the
/// line is printed for it too. Beside that, a host with a wake-timer setting whose unattended
/// timeout is known and not `0` is said as its own fact -- 「被喚醒後沒人用，閒置 N 分鐘會再睡」
/// -- shown only for such a host (the timeout applies only after an unattended wake), and
/// enough on its own to print the line for a host that otherwise never sleeps. `None` where
/// no host qualifies, and where the list is empty (not set claims nothing).
pub fn sleep_line(
    always_on: &[String],
    readings: &[SleepReading],
    wake_timer_hosts: &[String],
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for host in always_on {
        let reading = readings.iter().find(|r| r.host == *host);
        let shown = crate::fleet_sessions::printable(host);
        let mut part = match sleep_state(reading) {
            SleepState::WillSleep { secs, which } => {
                format!("{} 閒置 {}會睡（{which}）", shown, idle_text(secs))
            }
            SleepState::Never => String::new(),
            SleepState::Unknown => format!("{} 讀不到", shown),
        };
        if wake_timer_hosts.iter().any(|h| h == host) {
            if let Some(secs) = reading
                .and_then(|r| r.unattended_sleep_secs)
                .filter(|s| *s > 0)
            {
                let clause = format!("被喚醒後沒人用，閒置 {}會再睡", idle_text(secs));
                part = if part.is_empty() {
                    format!("{} {}", shown, clause)
                } else {
                    format!("{part}，{clause}")
                };
            }
        }
        if !part.is_empty() {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("常開主機睡眠：{}", parts.join("、")))
    }
}

/// Rows of cells, each padded to its column's width (two spaces apart, trailing blanks trimmed).
/// The first row is the header.
pub(crate) fn align(cells: &[Vec<String>]) -> String {
    let n = cells.first().map_or(0, Vec::len);
    let widths: Vec<usize> = (0..n)
        .map(|i| {
            cells
                .iter()
                .map(|c| display_width(&c[i]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    cells
        .iter()
        .map(|c| {
            c.iter()
                .zip(&widths)
                .map(|(v, w)| pad(v, *w))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// The table of `claudecat fleet`: one line per host. Memory is in GB with one decimal, load and
/// its headroom in cores. MISS counts the desired sessions that are not running, where the
/// machine told of them; NORC those whose Claude runs with remote control off (4.8). RUN counts the `gate run` jobs and COMP the compiler processes, each on
/// its own; a dash says the row cannot tell, which is the case for every idle row. Idle rows show
/// the last reported load and memory, marked as old values; a row past the stale limit is STALE,
/// read as IDLE is but said so, its SESS, MISS and NORC starred like its load. BUILD is the commit the machine's
/// binary was built from (`short_build`), as of its last report. NICK is the machine's nickname
/// (`fleet nick`), a dash where it has none; a host marked expected asleep (`fleet asleep`)
/// carries `(expected asleep)` after its STATE and one ASLEEP line below the table with its
/// note; columns are lined up by terminal width.
pub fn render_table(rows: &[Summary]) -> String {
    const COLUMNS: usize = 17;
    let mut cells: Vec<[String; COLUMNS]> = vec![[
        "HOST", "NICK", "STATE", "AGE", "CPUS", "MEM_GB", "LOAD", "HEADROOM", "FREE_GB", "BLOCKED",
        "WARM", "RUN", "COMP", "SESS", "MISS", "NORC", "BUILD",
    ]
    .map(str::to_owned)];
    let dash = || "-".to_owned();
    let gb = |mb: u64| format!("{:.1}", mb as f64 / 1024.0);
    for r in rows {
        // Idle and stale rows show the last reported load and memory: mark them as old values.
        let old = if matches!(r.state, State::Idle | State::Stale) {
            "*"
        } else {
            ""
        };
        cells.push([
            r.host.clone(),
            r.nick
                .as_deref()
                .map_or_else(dash, crate::fleet_sessions::printable),
            match (r.state, r.asleep_expected) {
                (State::Ok, true) => "ok (expected asleep)",
                (State::Ok, false) => "ok",
                (State::Idle, true) => "IDLE (expected asleep)",
                (State::Idle, false) => "IDLE",
                (State::Stale, true) => "STALE (expected asleep)",
                (State::Stale, false) => "STALE",
                (State::Unknown, true) => "UNKNOWN (expected asleep)",
                (State::Unknown, false) => "UNKNOWN",
            }
            .to_owned(),
            format_age(r.age_secs),
            r.cpus.map_or_else(dash, |cpus| cpus.to_string()),
            r.mem_total_mb.map_or_else(dash, gb),
            match (r.load_1m, r.max_load) {
                (Some(l), Some(m)) => format!("{l:.2}/{m:.2}{old}"),
                _ => dash(),
            },
            r.load_headroom
                .map_or_else(dash, |headroom| format!("{headroom:.2}{old}")),
            r.mem_headroom_mb
                .map_or_else(dash, |mb| format!("{}{old}", gb(mb))),
            if r.blocked.is_empty() {
                dash()
            } else {
                r.blocked.join(",")
            },
            r.warming.map_or_else(dash, |warming| warming.to_string()),
            r.holders.map_or_else(dash, |holders| holders.to_string()),
            r.compiling
                .map_or_else(dash, |compiling| compiling.to_string()),
            if r.sessions_unsupported {
                dash()
            } else {
                format!("{}{old}", r.sessions_total)
            },
            // not told is a dash: 0 would say that none is missing; an old row's count is a
            // last reported value, starred like its load
            r.desired_missing
                .map_or_else(dash, |missing| format!("{missing}{old}")),
            r.desired_no_rc.map_or_else(dash, |n| format!("{n}{old}")),
            short_build(r.build.as_deref()),
        ]);
    }
    let widths: Vec<usize> = (0..COLUMNS)
        .map(|i| {
            cells
                .iter()
                .map(|c| display_width(&c[i]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let any = |state: State| rows.iter().any(|r| r.state == state);
    let mut out = cells
        .iter()
        .map(|c| {
            let line: Vec<String> = c.iter().zip(&widths).map(|(v, w)| pad(v, *w)).collect();
            line.join("  ").trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    if any(State::Idle) {
        out.push_str("* last reported values (see AGE); IDLE = no recent report, no work\n");
    } else if any(State::Stale) {
        out.push_str("* last reported values (see AGE)\n");
    }
    if any(State::Stale) {
        out.push_str("STALE = no report for longer than the limit, nothing is known of now\n");
    }
    // A host marked expected asleep is said once below the table, with its note where it has
    // one: for such a host a stale (or unreachable) report means asleep first, not a fault
    // needing on-site attention.
    for r in rows.iter().filter(|r| r.asleep_expected) {
        let stale_suffix = if r.state == State::Stale {
            " — stale/timeout means asleep, not a fault"
        } else {
            ""
        };
        let note_suffix = r
            .note
            .as_deref()
            .filter(|n| !n.is_empty())
            .map_or_else(String::new, |n| {
                format!(" ({})", crate::fleet_sessions::printable(n))
            });
        out.push_str(&format!(
            "ASLEEP {}: expected asleep{stale_suffix}{note_suffix}\n",
            crate::fleet_sessions::printable(&r.host)
        ));
    }
    out
}

/// One column of the tools table: how a tool is headed, what prefix its version prints with,
/// whether a login is shown for it, and where in a `Tools` it is read. The getter tells the tool
/// apart in three states, as its field does: the outer `None` is a row of a build before the
/// tool was told (for `codex`/`turso`/`wrangler` no such row has a `tools` at all, and they are
/// always told where one is), `Some(None)` the binary not found on that host, and
/// `Some(Some(..))` what its probe told. Everything that walks the tools walks this one list, so
/// the next tool is one entry here.
struct ToolColumn {
    header: &'static str,
    prefix: &'static str,
    show_login: bool,
    get: fn(&crate::fleet_tools::Tools) -> Option<Option<&crate::fleet_tools::ToolInfo>>,
}

const TOOL_COLUMNS: [ToolColumn; 5] = [
    ToolColumn {
        header: "CODEX",
        prefix: "codex-cli ",
        show_login: true,
        get: |tools| Some(tools.codex.as_ref()),
    },
    ToolColumn {
        header: "TURSO",
        prefix: "turso version ",
        show_login: true,
        get: |tools| Some(tools.turso.as_ref()),
    },
    ToolColumn {
        header: "WRANGLER",
        prefix: "",
        show_login: true,
        get: |tools| Some(tools.wrangler.as_ref()),
    },
    // Claude Code: the version alone, its login not asked.
    ToolColumn {
        header: "CLAUDE",
        prefix: "",
        show_login: false,
        get: |tools| tools.claude.as_ref().map(|claude| claude.as_ref()),
    },
    // agy: no prefix to strip, and no login shown -- none is probed, so its cell is the version
    // alone, with no ` ?` for a login that was never asked.
    ToolColumn {
        header: "AGY",
        prefix: "",
        show_login: false,
        get: |tools| tools.agy.as_ref().map(|agy| agy.as_ref()),
    },
];

/// The version most rows report for one tool -- most frequent, the lexicographically smallest on a
/// tie, so the answer does not depend on row order -- and `None` where fewer than two rows report a
/// version for it, there being nothing to differ from yet.
fn modal_version(rows: &[Summary], column: &ToolColumn) -> Option<String> {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    let mut reporting = 0usize;
    for row in rows {
        let Some(version) = row
            .tools
            .as_ref()
            .and_then(|t| (column.get)(t))
            .and_then(|info| info.and_then(|info| info.version.as_deref()))
        else {
            continue;
        };
        reporting += 1;
        *counts.entry(version).or_default() += 1;
    }
    if reporting < 2 {
        return None;
    }
    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    ranked.first().map(|(version, _)| (*version).to_owned())
}

/// One tool's cell in the tools table. `-` is a row that told nothing of the tool (a build before
/// it, or no tools at all), `absent` a binary not found on that host, `?` a probe that failed or
/// told no version. Otherwise the version as printed with its known prefix stripped, then -- where
/// the column shows a login -- the login state, ` in`, ` out`, or ` ?` where it could not be told,
/// and the first ten characters of the expiry (its date) where there is one. A trailing `*` marks
/// a version differing from `modal`.
fn tool_cell(row: &Summary, column: &ToolColumn, modal: Option<&str>) -> String {
    let Some(tools) = &row.tools else {
        return "-".to_owned();
    };
    let Some(info) = (column.get)(tools) else {
        return "-".to_owned();
    };
    let Some(info) = info else {
        return "absent".to_owned();
    };
    let Some(version) = &info.version else {
        return "?".to_owned();
    };
    let stripped = version.strip_prefix(column.prefix).unwrap_or(version);
    let (login, expiry) = if column.show_login {
        let login = match info.logged_in {
            Some(true) => " in",
            Some(false) => " out",
            None => " ?",
        };
        let expiry = info
            .login_expires_at
            .as_ref()
            .map_or_else(String::new, |e| {
                format!(" exp {}", e.chars().take(10).collect::<String>())
            });
        (login, expiry)
    } else {
        ("", String::new())
    };
    let star = modal.is_some_and(|m| m != version);
    format!("{stripped}{login}{expiry}{}", if star { "*" } else { "" })
}

/// The table of `claudecat fleet tools`: one line per host, by host name, with every tool of
/// `TOOL_COLUMNS` each host reports. AGE is how long ago the host last reported (`format_age`,
/// as the main table), starred on an IDLE or STALE row exactly as the main table stars its last
/// reported values, with the same legends under the table -- a stale host's tools are its last
/// reported ones, never taken for now. A version that differs from the fleet's most common one for
/// that tool carries a trailing `*`, and the legend under the table says so; where no tool has two
/// reports to compare there is no star and no legend. No rows, just the header.
pub fn render_tools_table(rows: &[Summary]) -> String {
    let modals: Vec<Option<String>> = TOOL_COLUMNS
        .iter()
        .map(|column| modal_version(rows, column))
        .collect();
    let mut sorted: Vec<&Summary> = rows.iter().collect();
    sorted.sort_by(|a, b| a.host.cmp(&b.host));
    let mut cells: Vec<Vec<String>> = vec![["HOST".to_owned(), "AGE".to_owned()]
        .into_iter()
        .chain(TOOL_COLUMNS.iter().map(|column| column.header.to_owned()))
        .collect()];
    for row in &sorted {
        // Idle and stale rows show the last reported tools: star the AGE, as the main table
        // stars the values of such a row (its own `*`; see the legends below).
        let old = if matches!(row.state, State::Idle | State::Stale) {
            "*"
        } else {
            ""
        };
        cells.push(
            [
                row.host.clone(),
                format!("{}{old}", format_age(row.age_secs)),
            ]
            .into_iter()
            .chain(
                TOOL_COLUMNS
                    .iter()
                    .zip(&modals)
                    .map(|(column, modal)| tool_cell(row, column, modal.as_deref())),
            )
            .collect(),
        );
    }
    // A row carrying an ssh check tells it under its own line -- the tools its last report
    // told above, and what a non-interactive ssh finds there now, side by side: a tool
    // logged in at home and missing over ssh says both (`logged_in=true`, `ssh=missing`).
    // Only rows the check was asked about carry lines, so an ordinary showing is unchanged.
    let mut lines: Vec<String> = align(&cells).lines().map(str::to_owned).collect();
    let mut insertions: Vec<(usize, Vec<String>)> = Vec::new();
    for (i, row) in sorted.iter().enumerate() {
        if let Some(cort) = row.tools.as_ref().and_then(|t| t.cort.as_ref()) {
            let describe = |s: &crate::fleet_tools::cort::Skill| {
                format!(
                    "{} stamp={}",
                    s.sha256.as_deref().unwrap_or("?"),
                    s.stamp_matches
                )
            };
            insertions.push((
                i + 1,
                vec![format!(
                    "  cort {} path={} Claude={} Codex={}",
                    cort.version.as_deref().unwrap_or("?"),
                    cort.path.as_deref().unwrap_or("?"),
                    describe(&cort.claude),
                    describe(&cort.codex)
                )],
            ));
        }
        let Some(check) = &row.ssh_check else {
            continue;
        };
        let mut block = vec![format!("  ssh check {}: {}", check.host, check.status)];
        for column in &TOOL_COLUMNS {
            let name = column.header.to_lowercase();
            let Some(tool) = check.tools.get(&name) else {
                continue;
            };
            let mut line = format!("    {name}: ssh={}", tool.status);
            if let Some(version) = &tool.version {
                line.push(' ');
                line.push_str(version);
            }
            let logged_in = row
                .tools
                .as_ref()
                .and_then(|tools| (column.get)(tools))
                .and_then(|info| info)
                .and_then(|info| info.logged_in);
            if let Some(logged_in) = logged_in {
                line.push_str(&format!(" logged_in={logged_in}"));
            }
            if matches!(tool.status, "missing" | "off-path") {
                if let Some(path) = row
                    .tools
                    .as_ref()
                    .and_then(|tools| (column.get)(tools))
                    .flatten()
                    .and_then(|info| info.path.as_deref())
                {
                    line.push_str(&format!(
                        " snapshot path={}",
                        crate::fleet_sessions::printable(path)
                    ));
                }
            }
            block.push(line);
        }
        insertions.push((i + 1, block));
    }
    for (at, block) in insertions.into_iter().rev() {
        for (j, line) in block.into_iter().enumerate() {
            lines.insert(at + j, line);
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    let differs = TOOL_COLUMNS.iter().zip(&modals).any(|(column, modal)| {
        modal.as_deref().is_some_and(|modal| {
            rows.iter().any(|row| {
                row.tools
                    .as_ref()
                    .and_then(|t| (column.get)(t))
                    .and_then(|info| info.and_then(|info| info.version.as_deref()))
                    .is_some_and(|v| v != modal)
            })
        })
    });
    if differs {
        out.push_str("* differs from the fleet's most common version for that tool\n");
    }
    // The main table's own words for the same fact: a starred AGE is a last reported row.
    let any = |state: State| rows.iter().any(|r| r.state == state);
    if any(State::Idle) {
        out.push_str("* last reported values (see AGE); IDLE = no recent report, no work\n");
    } else if any(State::Stale) {
        out.push_str("* last reported values (see AGE)\n");
    }
    if any(State::Stale) {
        out.push_str("STALE = no report for longer than the limit, nothing is known of now\n");
    }
    let now = crate::gate::unix_now();
    for row in sorted {
        use crate::fleet_wrangler::LoginNote;
        if let Some(LoginNote::Attention(note) | LoginNote::Unverified(note)) =
            crate::fleet_wrangler::expiry(row.tools.as_ref(), now)
        {
            out.push_str(&format!(
                "{}: {note}\n",
                crate::fleet_sessions::printable(&row.host)
            ));
        }
    }
    out
}

/// Hosts with room for a job that needs `ask.need`: readable (silent ones count as idle), not
/// blocked, with at least that much memory headroom and that much load headroom. One whose
/// headroom is not to be known is left out, there being no telling whether it fits. Best first
/// within its group: most load headroom, then most memory headroom, then by name; and the groups
/// run reachable (or of untold route) and fresh, then those stale, then `no-route`, fresh before
/// stale in it. `ask.routable_only` leaves the `no-route` hosts out, `ask.fresh_only` the stale
/// ones. Nothing else decides -- slots least of all.
pub fn pick(rows: &[Summary], ask: &PickAsk) -> Vec<Pick> {
    let mut fit: Vec<Pick> = rows
        .iter()
        .filter(|r| matches!(r.state, State::Ok | State::Idle | State::Stale))
        .filter(|r| r.blocked.is_empty())
        .filter_map(|r| {
            // Told outside, where this machine and the hosts table are read: here a unit test
            // needs neither.
            let caps = ask.host_caps.get(&r.host);
            if !ask
                .checkouts
                .iter()
                .all(|c| r.checkouts.as_ref().is_some_and(|items| items.contains(c)))
                || !ask
                    .caps
                    .iter()
                    .all(|c| caps.is_some_and(|items| items.contains(c)))
            {
                return None;
            }
            let route = ask.routes.route(&r.host);
            let stale = r.age_secs > ask.stale_secs;
            if (ask.routable_only && route == Some(false)) || (ask.fresh_only && stale) {
                return None;
            }
            Some(Pick {
                caps: caps.cloned(),
                checkouts_known: r.checkouts.is_some(),
                host: r.host.clone(),
                load_headroom: r.load_headroom?,
                mem_headroom_mb: r.mem_headroom_mb?,
                cpus: r.cpus,
                mem_total_mb: r.mem_total_mb,
                load_1m: r.load_1m?,
                max_load: r.max_load?,
                blocked: r.blocked.clone(),
                // STALE is IDLE under its own name: the same silent host, the same figures.
                idle: matches!(r.state, State::Idle | State::Stale),
                age_secs: r.age_secs,
                stale,
                route,
            })
        })
        .filter(|p| p.mem_headroom_mb >= ask.need.mb && p.load_headroom >= ask.need.load)
        .collect();
    // The group a pick is listed in: 0 reachable-or-untold and fresh, 1 those stale, 2 `no-route`
    // and fresh, 3 those stale.
    let group = |p: &Pick| (u8::from(p.no_route()), u8::from(p.stale));
    fit.sort_by(|a, b| {
        group(a)
            .cmp(&group(b))
            .then(b.load_headroom.total_cmp(&a.load_headroom))
            .then(b.mem_headroom_mb.cmp(&a.mem_headroom_mb))
            .then(a.host.cmp(&b.host))
    });
    fit
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::{assemble, Session};
    use serde_json::json;

    const NOW: u64 = 1_795_169_472;

    fn slot(i: usize, occupied: bool) -> serde_json::Value {
        json!({"index": i, "holder": null, "occupied": occupied})
    }

    /// The status document of a build older than `capacity` and `holders`: its slot pools, its
    /// compilers, and the limits such a build reported (6 CPUs, 8000 MB, a limit of 6).
    fn old_status(mem: u64, load: f64, used: usize, total: usize) -> serde_json::Value {
        let slots: Vec<_> = (0..total).map(|i| slot(i, i < used)).collect();
        json!({
            "load_1m": load, "mem_available_mb": mem, "swap_used_mb": 0,
            "slots": slots,
            "other_slots": [slot(0, false), slot(1, true)],
            "limits": {"slots": total, "other_slots": 2, "max_load": 6.0, "cpus": 6, "mem_total_mb": 8000},
            "compiling": [{"pid": 1, "name": "rustc", "cwd": "/x"}]
        })
    }

    /// The status document of a build that reports no slots (6 CPUs, 8000 MB, a limit of 6), with
    /// `capacity` when it has one.
    fn status(capacity: Option<serde_json::Value>) -> serde_json::Value {
        let mut status = json!({
            "load_1m": 0.5, "mem_available_mb": 9000, "swap_used_mb": 0,
            "holders": [], "compiling": [],
            "limits": {"cpus": 6, "mem_total_mb": 8000, "max_load": 6.0},
        });
        if let Some(capacity) = capacity {
            status["capacity"] = capacity;
        }
        status
    }

    /// A capacity as a build reports it while runs are warming up: `load` measured on a limit of 6
    /// with `reserved_load` cores more held for them, `mem` MB available with `reserved_mb` of them
    /// held, and `blocked`. `load_headroom` is as a build before the floor reported it: it may be
    /// negative.
    fn capacity(
        load: f64,
        mem: u64,
        reserved_load: f64,
        reserved_mb: u64,
        blocked: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "cpus": 6, "mem_total_mb": 8000, "max_load": 6.0, "load_1m": load,
            "reserved_load": reserved_load, "load_headroom": 6.0 - load - reserved_load,
            "mem_available_mb": mem, "reserved_mb": reserved_mb,
            "mem_headroom_mb": mem.saturating_sub(reserved_mb), "mem_pressure": 0.1,
            "blocked": blocked, "warming": 1,
        })
    }

    fn sess(cpu: f64) -> Session {
        Session {
            pid: 1,
            cwd: "/w".into(),
            cpu_percent: cpu,
            elapsed_secs: 9,
            tmux: None,
            ..Session::default()
        }
    }

    fn row(host: &str, age: u64, status: Result<serde_json::Value, String>) -> Row {
        let snap = assemble(
            host,
            "linux",
            NOW - age,
            status,
            Some(vec![sess(50.0), sess(1.0), sess(5.0)]),
        );
        Row {
            host: host.into(),
            updated_at: snap.collected_at.clone(),
            snapshot: snap,
        }
    }

    /// A machine whose report is `age` seconds old and says that; its top-level figures are the
    /// same as its capacity's, as on a machine.
    fn reported(host: &str, age: u64, capacity: serde_json::Value) -> Summary {
        let mut st = status(Some(capacity.clone()));
        st["load_1m"] = capacity["load_1m"].clone();
        st["mem_available_mb"] = capacity["mem_available_mb"].clone();
        summarize(&row(host, age, Ok(st)), NOW)
    }

    /// A machine whose report is `age` seconds old and reports no capacity: nothing is reserved on
    /// it, so all `mem` MB are a run's to take.
    fn unreported(host: &str, age: u64, load: f64, mem: u64) -> Summary {
        let mut st = status(None);
        st["load_1m"] = load.into();
        st["mem_available_mb"] = mem.into();
        summarize(&row(host, age, Ok(st)), NOW)
    }

    fn json_of(s: &Summary) -> serde_json::Value {
        serde_json::to_value(s).unwrap()
    }

    #[test]
    fn build_is_shown_short_dirty_kept_and_a_dash_where_the_row_told_none() {
        let head = "417d7cd0123456789abcdef0123456789abcdef0";
        assert_eq!(short_build(Some(head)), "417d7cd");
        assert_eq!(short_build(Some(&format!("{head}-dirty"))), "417d7cd-dirty");
        assert_eq!(short_build(Some("unknown")), "unknown");
        assert_eq!(short_build(None), "-");
        for stray in [
            "417d7cd",
            "",
            "zz7d7cd0123456789abcdef0123456789abcdef0",
            "a very long value from some other build",
        ] {
            assert_eq!(short_build(Some(stray)), "?", "{stray}");
        }
    }

    #[test]
    fn the_table_ends_with_the_build_and_a_row_of_an_older_build_shows_a_dash() {
        let mine = unreported("nuc", 0, 0.0, 4000);
        assert_eq!(mine.build.as_deref(), Some(crate::BUILD_COMMIT));
        let mut older = unreported("mac", 0, 0.0, 4000);
        older.build = None;
        let out = render_table(&[mine.clone(), older.clone()]);
        let last: Vec<&str> = out
            .lines()
            .map(|l| l.split_whitespace().last().unwrap())
            .collect();
        assert_eq!(
            last,
            [
                "BUILD",
                short_build(Some(crate::BUILD_COMMIT)).as_str(),
                "-"
            ],
            "{out}"
        );
        assert_eq!(json_of(&mine)["build"], crate::BUILD_COMMIT);
        assert!(json_of(&older)["build"].is_null());
    }

    fn sleep_reading(
        host: &str,
        sleep: Option<u64>,
        hibernate: Option<u64>,
        unattended: Option<u64>,
    ) -> crate::fleet_store::SleepReading {
        crate::fleet_store::SleepReading {
            host: host.into(),
            sleep_secs: sleep,
            hibernate_secs: hibernate,
            read_at: "2026-12-11T00:00:00Z".into(),
            unattended_sleep_secs: unattended,
        }
    }

    #[test]
    fn the_sleep_line_names_will_sleep_and_unknown_but_never_never() {
        let always_on = vec!["mgpu".to_owned(), "red".to_owned(), "nuc".to_owned()];
        // mgpu will sleep, red's setting cannot be told (no reading), nuc never sleeps
        let readings = vec![
            sleep_reading("mgpu", Some(900), Some(0), Some(0)),
            sleep_reading("nuc", Some(0), Some(0), Some(0)),
        ];
        assert_eq!(
            sleep_line(&always_on, &readings, &[]).as_deref(),
            Some("常開主機睡眠：mgpu 閒置 15 分鐘會睡（sleep）、red 讀不到")
        );
        // a value that is not known is 讀不到 too, never taken as 0
        let readings = vec![sleep_reading("mgpu", Some(0), None, None)];
        assert_eq!(
            sleep_line(&["mgpu".into()], &readings, &[]).as_deref(),
            Some("常開主機睡眠：mgpu 讀不到")
        );
        // the shorter of the two, and which
        let readings = vec![sleep_reading("mgpu", Some(1800), Some(600), Some(0))];
        assert_eq!(
            sleep_line(&["mgpu".into()], &readings, &[]).as_deref(),
            Some("常開主機睡眠：mgpu 閒置 10 分鐘會睡（hibernate）")
        );
        // sleep and hibernate never and an unattended timeout set: not a way to fall
        // asleep when idle, so without a wake-timer setting nothing is said at all --
        // the machine is awake all day
        let readings = vec![sleep_reading("mgpu", Some(0), Some(0), Some(120))];
        assert_eq!(sleep_line(&["mgpu".into()], &readings, &[]), None);
        // with a wake-timer setting it is said as its own fact, and enough on its own
        assert_eq!(
            sleep_line(&["mgpu".into()], &readings, &["mgpu".into()]).as_deref(),
            Some("常開主機睡眠：mgpu 被喚醒後沒人用，閒置 2 分鐘會再睡")
        );
        // beside a will-sleep part it rides along for a wake-timer host only
        let readings = vec![sleep_reading("mgpu", Some(900), Some(0), Some(120))];
        assert_eq!(
            sleep_line(&["mgpu".into()], &readings, &["mgpu".into()]).as_deref(),
            Some("常開主機睡眠：mgpu 閒置 15 分鐘會睡（sleep），被喚醒後沒人用，閒置 2 分鐘會再睡")
        );
        assert_eq!(
            sleep_line(&["mgpu".into()], &readings, &[]).as_deref(),
            Some("常開主機睡眠：mgpu 閒置 15 分鐘會睡（sleep）"),
            "no wake-timer setting: the unattended fact is not shown in the line"
        );
        // unattended `0` or unread says nothing extra, wake-timer or not; and sleep and
        // hibernate both `never` with the unattended value unread is `never`, not 讀不到
        for unattended in [Some(0), None] {
            let readings = vec![sleep_reading("mgpu", Some(0), Some(0), unattended)];
            assert_eq!(
                sleep_line(&["mgpu".into()], &readings, &["mgpu".into()]),
                None,
                "unattended={unattended:?}"
            );
        }
        // no host qualifies: no line; an unset (empty) list: nothing either
        assert_eq!(
            sleep_line(
                &["nuc".into()],
                &[sleep_reading("nuc", Some(0), Some(0), Some(0))],
                &[]
            ),
            None
        );
        assert_eq!(sleep_line(&[], &readings, &["mgpu".into()]), None);
    }

    #[test]
    fn the_sleep_field_rides_only_on_an_always_on_hosts_row() {
        let mut rows = vec![
            unreported("mgpu", 0, 0.0, 4000),
            unreported("red", 0, 0.0, 4000),
            unreported("nuc", 0, 0.0, 4000),
        ];
        let readings = vec![
            sleep_reading("mgpu", Some(900), Some(0), Some(120)),
            sleep_reading("nuc", Some(0), Some(0), Some(0)),
        ];
        attach_sleep(
            &mut rows,
            &["mgpu".into(), "red".into(), "nuc".into()],
            &readings,
        );
        // `unattended_secs` is carried for every host with a reading (here mgpu's 120 and
        // nuc's 0 alike, wake-timer setting or not), and is `null` where not known -- red
        // has no reading at all. It never changes `state`: nuc is `never` on sleep and
        // hibernate alone.
        assert_eq!(
            json_of(&rows[0])["sleep"],
            json!({"state": "will_sleep", "idle_secs": 900, "which": "sleep", "unattended_secs": 120})
        );
        assert_eq!(
            json_of(&rows[1])["sleep"],
            json!({"state": "unknown", "unattended_secs": null})
        );
        assert_eq!(
            json_of(&rows[2])["sleep"],
            json!({"state": "never", "unattended_secs": 0})
        );
        // off the list: no field at all, as where the list could not be read (no attach)
        let mut rows = vec![unreported("mgpu", 0, 0.0, 4000)];
        attach_sleep(&mut rows, &["red".into()], &readings);
        assert!(json_of(&rows[0]).get("sleep").is_none());
        assert!(json_of(&unreported("mgpu", 0, 0.0, 4000))
            .get("sleep")
            .is_none());
    }

    #[test]
    fn the_table_has_miss_and_norc_columns_and_shows_a_dash_where_it_cannot_tell() {
        let two = unreported("nuc", 0, 0.0, 4000);
        assert_eq!(
            (two.desired_missing, two.desired_no_rc),
            (None, None),
            "a row that told nothing"
        );
        let mut rows = vec![two, unreported("gpu", 0, 0.0, 4000)];
        rows[0].desired_missing = Some(2);
        rows[0].desired_no_rc = Some(1);
        rows[1].desired_missing = Some(0);
        rows[1].desired_no_rc = Some(0);
        let out = render_table(&rows);
        let cells: Vec<Vec<&str>> = out
            .lines()
            .map(|l| l.split_whitespace().collect())
            .collect();
        let tail = |i: usize| cells[i][cells[i].len() - 3..cells[i].len() - 1].to_vec();
        assert_eq!(tail(0), ["MISS", "NORC"], "{out}");
        assert_eq!((tail(1), tail(2)), (vec!["2", "1"], vec!["0", "0"]));
        let three = unreported("mac", 0, 0.0, 4000);
        let out = render_table(std::slice::from_ref(&three));
        let line: Vec<&str> = out.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(line[line.len() - 3..line.len() - 1], ["-", "-"], "{out}");
        // the JSON of a row that told nothing has no figure, rather than a 0
        assert!(json_of(&three).get("desired_missing").is_none());
        assert!(json_of(&three).get("desired_no_rc").is_none());
        assert_eq!(json_of(&rows[0])["desired_missing"], serde_json::json!(2));
        assert_eq!(json_of(&rows[0])["desired_no_rc"], serde_json::json!(1));
    }

    fn tool_info(
        version: Option<&str>,
        logged_in: Option<bool>,
        login_expires_at: Option<&str>,
    ) -> crate::fleet_tools::ToolInfo {
        crate::fleet_tools::ToolInfo {
            version: version.map(str::to_owned),
            path: None,
            logged_in,
            login_expires_at: login_expires_at.map(str::to_owned),
            login_probe: None,
        }
    }

    fn all_tools(
        codex: Option<crate::fleet_tools::ToolInfo>,
        turso: Option<crate::fleet_tools::ToolInfo>,
        wrangler: Option<crate::fleet_tools::ToolInfo>,
        agy: Option<Option<crate::fleet_tools::ToolInfo>>,
    ) -> Option<crate::fleet_tools::Tools> {
        Some(crate::fleet_tools::Tools {
            codex,
            turso,
            wrangler,
            cort: None,
            agy,
            claude: Some(Some(tool_info(Some("2.1.358"), None, None))),
        })
    }

    fn with_tools(host: &str, tools: Option<crate::fleet_tools::Tools>) -> Summary {
        let mut s = unreported(host, 0, 0.0, 4000);
        s.tools = tools;
        s
    }

    #[test]
    fn the_tools_table_shows_a_dash_absent_a_question_and_the_login_suffixes() {
        // a row of a build before tools were told: a dash in every tool's column, and no JSON key
        let old = with_tools("a-old", None);
        assert!(json_of(&old).get("tools").is_none());
        // one of each kind of cell, passed in out of host order to show the sort
        let mixed = with_tools(
            "b-mixed",
            all_tools(
                Some(tool_info(Some("codex-cli 0.174.0"), Some(true), None)),
                None,
                Some(tool_info(
                    Some("4.131.2"),
                    Some(false),
                    Some("2020-01-02T03:04:05Z"),
                )),
                Some(Some(tool_info(Some("1.5.28"), None, None))),
            ),
        );
        let unsure = with_tools(
            "c-unsure",
            all_tools(
                Some(tool_info(None, None, None)),
                Some(tool_info(Some("turso version v1.0.32"), None, None)),
                None,
                Some(None),
            ),
        );
        assert_eq!(
            json_of(&mixed)["tools"]["codex"]["version"],
            "codex-cli 0.174.0"
        );
        let out = render_tools_table(&[mixed, unsure, old]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5, "{out}");
        assert!(
            lines[4].contains("b-mixed: Wrangler EXPIRED 2020-01-02"),
            "{out}"
        );
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["HOST", "AGE", "CODEX", "TURSO", "WRANGLER", "CLAUDE", "AGY"]
        );
        assert_eq!(
            lines[1].split_whitespace().collect::<Vec<_>>(),
            ["a-old", "0s", "-", "-", "-", "-", "-"],
            "{out}"
        );
        assert!(lines[2].contains("0.174.0 in"), "{}", lines[2]);
        assert!(lines[2].contains("absent"), "{}", lines[2]);
        assert!(
            lines[2].contains("4.131.2 out exp 2020-01-02"),
            "{}",
            lines[2]
        );
        // agy shows its version alone: no ` ?` for a login that is never probed
        assert!(lines[2].contains("1.5.28"), "{}", lines[2]);
        assert!(!lines[2].contains("1.5.28 ?"), "{}", lines[2]);
        // Claude Code's too
        assert!(lines[2].contains("  2.1.358  "), "{}", lines[2]);
        assert!(lines[3].contains('?'), "{}", lines[3]);
        assert!(lines[3].contains("v1.0.32 ?"), "{}", lines[3]);
        assert!(lines[3].contains("absent"), "{}", lines[3]);
        // one report per tool at most, so nothing differs from anything and no legend is printed
        assert!(!out.contains('*'), "{out}");
        assert_eq!(
            render_tools_table(&[]),
            "HOST  AGE  CODEX  TURSO  WRANGLER  CLAUDE  AGY\n"
        );
    }

    #[test]
    fn the_tools_table_stars_a_version_off_the_fleet_common_one() {
        let at = |host: &str, version: &str| {
            with_tools(
                host,
                all_tools(
                    Some(tool_info(Some(version), Some(true), None)),
                    None,
                    None,
                    None,
                ),
            )
        };
        let rows = vec![
            at("a-common", "codex-cli 0.174.0"),
            at("b-common", "codex-cli 0.174.0"),
            at("c-off", "codex-cli 0.99.0"),
        ];
        let out = render_tools_table(&rows);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5, "{out}");
        assert!(
            lines[1].contains("0.174.0 in") && !lines[1].contains('*'),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("0.174.0 in") && !lines[2].contains('*'),
            "{}",
            lines[2]
        );
        assert!(lines[3].contains("0.99.0 in*"), "{}", lines[3]);
        assert_eq!(
            lines[4],
            "* differs from the fleet's most common version for that tool"
        );

        // a tie is the lexicographically smallest version: "0.10.0" over "0.2.0", as strings
        let rows = vec![
            at("a-two", "codex-cli 0.2.0"),
            at("b-ten", "codex-cli 0.10.0"),
        ];
        let out = render_tools_table(&rows);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[1].contains("0.2.0 in*"), "{}", lines[1]);
        assert!(
            lines[2].contains("0.10.0 in") && !lines[2].contains('*'),
            "{}",
            lines[2]
        );

        // a single report differs from nothing there is to compare it with
        let out = render_tools_table(&[at("only", "codex-cli 0.174.0")]);
        assert!(!out.contains('*'), "{out}");
    }

    #[test]
    fn the_tools_table_tells_agy_apart_in_three_states_and_stars_it() {
        // the other three tools present and in, so only the agy cell differs between rows
        let at = |host: &str, agy: Option<Option<crate::fleet_tools::ToolInfo>>| {
            with_tools(
                host,
                all_tools(
                    Some(tool_info(Some("codex-cli 0.174.0"), Some(true), None)),
                    Some(tool_info(Some("turso version v1.0.32"), Some(true), None)),
                    Some(tool_info(Some("4.131.2"), Some(true), None)),
                    agy,
                ),
            )
        };
        let rows = vec![
            at("a-notold", None),
            at("b-absent", Some(None)),
            at("c-failed", Some(Some(tool_info(None, None, None)))),
            at(
                "d-common",
                Some(Some(tool_info(Some("1.5.28"), None, None))),
            ),
            at(
                "e-common",
                Some(Some(tool_info(Some("1.5.28"), None, None))),
            ),
            at("f-off", Some(Some(tool_info(Some("1.4.0"), None, None)))),
        ];
        // the JSON keeps the three states apart, and a not-told agy is written back not told
        assert!(
            json_of(&rows[0])["tools"].get("agy").is_none(),
            "{:?}",
            json_of(&rows[0])
        );
        assert!(json_of(&rows[1])["tools"]["agy"].is_null());
        assert_eq!(json_of(&rows[2])["tools"]["agy"], json!({}));
        assert_eq!(
            json_of(&rows[3])["tools"]["agy"],
            json!({"version": "1.5.28"}),
            "no logged_in key: agy's login is never told"
        );

        let out = render_tools_table(&rows);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 8, "{out}");
        let agy_cell = |line: &str| line.split_whitespace().last().unwrap().to_owned();
        assert_eq!(agy_cell(lines[1]), "-", "a build before agy: {out}");
        assert_eq!(agy_cell(lines[2]), "absent", "{out}");
        assert_eq!(agy_cell(lines[3]), "?", "{out}");
        assert_eq!(
            agy_cell(lines[4]),
            "1.5.28",
            "the version alone, no login suffix: {out}"
        );
        assert_eq!(agy_cell(lines[5]), "1.5.28", "{out}");
        assert_eq!(
            agy_cell(lines[6]),
            "1.4.0*",
            "off the common version: {out}"
        );
        assert_eq!(
            lines[7],
            "* differs from the fleet's most common version for that tool"
        );
        // the other three columns are unchanged by agy's arrival
        assert!(lines[4].contains("0.174.0 in"), "{}", lines[4]);
        assert!(lines[4].contains("v1.0.32 in"), "{}", lines[4]);
        assert!(lines[4].contains("4.131.2 in"), "{}", lines[4]);
    }

    #[test]
    fn every_tool_column_reads_its_own_field() {
        let tools = all_tools(
            Some(tool_info(Some("codex-cli 9.0.0"), Some(true), None)),
            Some(tool_info(
                Some("turso version 8.0.0"),
                Some(false),
                Some("2027-01-02T03:04:05Z"),
            )),
            Some(tool_info(Some("7.0.0"), None, None)),
            Some(Some(tool_info(Some("1.5.28"), None, None))),
        )
        .unwrap();
        // each entry of the one list reads its own tool's field, none another's
        let versions: Vec<Option<&str>> = TOOL_COLUMNS
            .iter()
            .map(|column| {
                (column.get)(&tools).and_then(|info| info.and_then(|info| info.version.as_deref()))
            })
            .collect();
        assert_eq!(
            versions,
            [
                Some("codex-cli 9.0.0"),
                Some("turso version 8.0.0"),
                Some("7.0.0"),
                Some("2.1.358"),
                Some("1.5.28")
            ]
            .to_vec()
        );
        // and the table puts each in its own column, in the list's order
        let out = render_tools_table(&[with_tools("only", Some(tools))]);
        let header = out.lines().next().unwrap();
        let row = out.lines().nth(1).unwrap();
        let at =
            |s: &str, needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle} in {s}"));
        assert!(
            at(header, "CODEX") < at(header, "TURSO")
                && at(header, "TURSO") < at(header, "WRANGLER")
                && at(header, "WRANGLER") < at(header, "AGY"),
            "{header}"
        );
        assert!(row.contains("9.0.0 in"), "{row}");
        assert!(row.contains("8.0.0 out exp 2027-01-02"), "{row}");
        assert!(row.contains("7.0.0 ?"), "{row}");
        assert!(row.contains("1.5.28"), "{row}");
        assert!(!row.contains("1.5.28 ?"), "agy has no login suffix: {row}");
        assert!(
            at(row, "9.0.0") < at(row, "8.0.0")
                && at(row, "8.0.0") < at(row, "7.0.0")
                && at(row, "7.0.0") < at(row, "1.5.28"),
            "{row}"
        );
        assert!(!out.contains('*'), "one report differs from nothing: {out}");
    }

    #[test]
    fn the_tools_table_shows_the_ssh_check_under_the_row_and_json_carries_it() {
        let mut row = with_tools(
            "aaa",
            all_tools(
                Some(tool_info(Some("codex-cli 0.177.4"), Some(true), None)),
                Some(tool_info(Some("turso version v1.0.0"), Some(true), None)),
                Some(tool_info(Some("wrangler 4.0.0"), Some(false), None)),
                Some(Some(tool_info(Some("agy 1.2.3"), None, None))),
            ),
        );
        // no ssh check asked: no key, no lines under the row
        assert!(json_of(&row).get("ssh_check").is_none());
        assert!(!render_tools_table(&[row.clone()]).contains("ssh check"));

        let tool = |status: &'static str, version: Option<&str>| crate::fleet_tools::SshToolCheck {
            status,
            version: version.map(str::to_owned),
        };
        row.ssh_check = Some(crate::fleet_tools::SshCheck {
            host: "aaa".to_owned(),
            status: "ok",
            tools: [
                ("codex".to_owned(), tool("missing", None)),
                ("turso".to_owned(), tool("ok", Some("turso version v1.0.0"))),
                ("wrangler".to_owned(), tool("failed", None)),
                ("agy".to_owned(), tool("ok", Some("agy 1.2.3"))),
            ]
            .into_iter()
            .collect(),
        });
        // the row's own cell still says codex is in; the ssh lines under it say it is
        // missing over ssh -- both told, neither covering the other
        let out = render_tools_table(&[row.clone()]);
        assert!(out.contains("ssh check aaa: ok"), "{out}");
        assert!(out.contains("codex: ssh=missing"), "{out}");
        assert!(out.contains("logged_in=true"), "{out}");
        assert!(out.contains("turso: ssh=ok turso version v1.0.0"), "{out}");
        assert!(out.contains("wrangler: ssh=failed"), "{out}");
        assert!(out.contains("agy: ssh=ok agy 1.2.3"), "{out}");
        assert_eq!(
            json_of(&row)["ssh_check"],
            serde_json::json!({
                "host": "aaa",
                "status": "ok",
                "tools": {
                    "codex": {"status": "missing"},
                    "turso": {"status": "ok", "version": "turso version v1.0.0"},
                    "wrangler": {"status": "failed"},
                    "agy": {"status": "ok", "version": "agy 1.2.3"},
                },
            })
        );
    }

    #[test]
    fn the_tools_table_shows_age_and_stars_a_stale_hosts_age() {
        let tools = || {
            all_tools(
                Some(tool_info(Some("codex-cli 0.177.3"), Some(true), None)),
                Some(tool_info(Some("turso version v1.0.32"), Some(true), None)),
                None,
                None,
            )
        };
        let fresh = with_tools("a-fresh", tools());
        let mut stale = summarize(&row("b-stale", 7_200, Ok(old_status(9000, 1.0, 0, 1))), NOW);
        assert_eq!(stale.state, State::Stale);
        stale.tools = tools();
        let out = render_tools_table(&[stale, fresh]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["HOST", "AGE", "CODEX", "TURSO", "WRANGLER", "CLAUDE", "AGY"],
            "{out}"
        );
        let fresh_cells: Vec<&str> = lines[1].split_whitespace().collect();
        assert_eq!(fresh_cells[1], "0s", "a fresh row's age, unstarred: {out}");
        assert!(!lines[1].contains('*'), "{}", lines[1]);
        let stale_cells: Vec<&str> = lines[2].split_whitespace().collect();
        assert_eq!(
            stale_cells[1], "2h*",
            "a stale row's age starred, as the main table stars its last reported values: {out}"
        );
        assert!(out.contains("* last reported values (see AGE)"), "{out}");
        assert!(
            out.contains("STALE = no report for longer than the limit"),
            "{out}"
        );
    }

    #[test]
    fn norc_counts_the_reported_rows_in_no_rc() {
        let desired = |session: &str, state: &str| crate::fleet_ensure::DesiredSession {
            question: None,
            session: session.to_owned(),
            window: None,
            enabled: true,
            state: state.to_owned(),
            running: None,
            pid: None,
            pid_start: None,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            wake: None,
            flag: None,
            variant: None,
            model: None,
            program: None,
        };
        let mut r = row("nuc", 0, Ok(status(None)));
        r.snapshot.desired_sessions = Some(vec![
            desired("a", "no-rc"),
            desired("b", "ok"),
            desired("c", "missing"),
        ]);
        let s = summarize(&r, NOW);
        assert_eq!((s.desired_missing, s.desired_no_rc), (Some(1), Some(1)));
    }

    #[test]
    fn variants_are_counted_from_the_reported_rows_and_omitted_when_none_told() {
        let told = |session: &str, variant: Option<&str>| crate::fleet_ensure::DesiredSession {
            question: None,
            session: session.to_owned(),
            window: None,
            enabled: true,
            state: "ok".to_owned(),
            running: Some(true),
            pid: Some(4242),
            pid_start: None,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            wake: None,
            flag: None,
            variant: variant.map(str::to_owned),
            model: None,
            program: None,
        };
        let mut r = row("nuc", 0, Ok(status(None)));
        r.snapshot.desired_sessions = Some(vec![
            told("a", Some("gateway")),
            told("b", Some("gateway")),
            told("c", Some("subscription")),
            told("d", None),
        ]);
        let s = summarize(&r, NOW);
        assert_eq!(
            json_of(&s)["variants"],
            serde_json::json!({"gateway": 2, "subscription": 1}),
            "counted from the reported rows, untold variants not counted"
        );
        // no row told a variant: no key, as a build before the field
        let mut r = row("nuc", 0, Ok(status(None)));
        r.snapshot.desired_sessions = Some(vec![told("a", None)]);
        let s = summarize(&r, NOW);
        assert_eq!(s.variants, None);
        assert!(json_of(&s).get("variants").is_none());
    }

    fn hosts(picked: &[Pick]) -> Vec<&str> {
        picked.iter().map(|p| p.host.as_str()).collect()
    }

    /// `pick` as it read before route and age were told: every listed host routable, nothing
    /// stale, no filter. The tests of the needs and of the within-group order keep their meaning.
    fn plain_pick(rows: &[Summary], need: Need) -> Vec<Pick> {
        pick(
            rows,
            &PickAsk {
                checkouts: vec![],
                caps: vec![],
                host_caps: Default::default(),
                need,
                stale_secs: u64::MAX,
                routes: Routes::known(None, rows.iter().map(|r| r.host.clone())),
                routable_only: false,
                fresh_only: false,
            },
        )
    }

    #[test]
    fn pick_requires_all_known_checkouts_and_caps() {
        let mut rows = vec![
            unreported("known", 5, 1.0, 9000),
            unreported("unknown", 5, 1.0, 9000),
        ];
        rows[0].checkouts = Some(vec!["~/c/repo".into(), "~/a/other".into()]);
        let mut ask = PickAsk {
            checkouts: vec!["~/c/repo".into(), "~/a/other".into()],
            caps: vec!["heavy".into(), "gpu".into()],
            host_caps: [
                ("known".into(), vec!["heavy".into(), "gpu".into()]),
                ("unknown".into(), vec!["heavy".into(), "gpu".into()]),
            ]
            .into(),
            need: Need::NOTHING,
            stale_secs: u64::MAX,
            routes: Routes::known(None, []),
            routable_only: false,
            fresh_only: false,
        };
        let result = pick(&rows, &ask);
        assert_eq!(hosts(&result), ["known"]);
        assert!(result[0].checkouts_known);
        ask.checkouts.clear();
        ask.host_caps.remove("known");
        let result = pick(&rows, &ask);
        assert_eq!(hosts(&result), ["unknown"]);
        assert!(!result[0].checkouts_known);
        ask.caps.clear();
        assert!(pick(&rows, &ask)
            .iter()
            .find(|p| p.host == "known")
            .unwrap()
            .caps
            .is_none());
    }

    #[test]
    fn rfc3339_round_trips_and_rejects_noise() {
        assert_eq!(
            parse_rfc3339_utc("2026-11-20T10:11:12Z"),
            Some(1_795_169_472)
        );
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_utc("2024-02-29T23:59:59Z"),
            Some(1_709_251_199)
        );
        assert_eq!(parse_rfc3339_utc("yesterday"), None);
        // a sign in a field is not a digit, whatever the field: `parse` alone would
        // read `+1` (and `-1`) as a number of the right width -- and `-1` as an hour
        for bad in [
            "2026-+1-01T00:00:00Z",
            "2026-01-+1T00:00:00Z",
            "2026-01-01T+1:00:00Z",
            "2026-01-01T-1:00:00Z",
            "2026-01-01T00:+1:00Z",
            "2026-01-01T00:00:+1Z",
            "2026-01-01T00:00:-1Z",
        ] {
            assert_eq!(parse_rfc3339_utc(bad), None, "{bad}");
        }
    }

    #[test]
    fn age_is_formatted_in_the_largest_whole_unit() {
        assert_eq!(format_age(12), "12s");
        assert_eq!(format_age(59), "59s");
        assert_eq!(format_age(300), "5m");
        assert_eq!(format_age(7300), "2h");
        assert_eq!(format_age(200_000), "2d");
    }

    /// A row of a build that counted slots is read on its top-level figures. It reports neither
    /// capacity nor holders: what is left of its load is figured here, all its available memory is
    /// a run's to take, and who is warming up or running under `gate run` is not to be known. Its
    /// compilers it does report, so COMP is.
    #[test]
    fn summary_reads_the_top_level_figures_of_a_row_that_counts_slots() {
        let s = summarize(&row("nuc", 12, Ok(old_status(5120, 0.5, 1, 3))), NOW);
        assert_eq!(s.host, "nuc");
        assert_eq!(s.state, State::Ok);
        assert_eq!(s.age_secs, 12);
        assert_eq!((s.cpus, s.mem_total_mb), (Some(6), Some(8000)));
        assert_eq!(s.mem_available_mb, Some(5120));
        assert_eq!((s.load_1m, s.max_load), (Some(0.5), Some(6.0)));
        assert_eq!(
            (s.load_headroom, s.mem_headroom_mb),
            (Some(5.5), Some(5120))
        );
        assert_eq!((s.warming, s.holders, s.compiling), (None, None, Some(1)));
        assert_eq!(s.blocked, Vec::<String>::new());
        // busy means cpu strictly above 5%
        assert_eq!((s.sessions_busy, s.sessions_total), (1, 3));
    }

    #[test]
    fn idle_after_180_seconds_not_at_180() {
        assert_eq!(
            summarize(&row("a", 180, Ok(old_status(1, 0.0, 0, 1))), NOW).state,
            State::Ok
        );
        assert_eq!(
            summarize(&row("a", 181, Ok(old_status(1, 0.0, 0, 1))), NOW).state,
            State::Idle
        );
    }

    /// Past the report stale limit a readable row is STALE, not IDLE; at the limit it is not.
    /// The limit is the fleet setting's (30 minutes by default), given here in seconds.
    #[test]
    fn stale_past_the_report_limit_not_at_it() {
        let at = |age: u64, limit: u64| {
            summarize_with_report_stale(&row("a", age, Ok(old_status(1, 0.0, 0, 1))), NOW, limit)
                .state
        };
        assert_eq!(at(300, 300), State::Idle);
        assert_eq!(at(301, 300), State::Stale);
        // the default stands where no setting is read: 30 minutes
        assert_eq!(
            summarize(&row("a", 30 * 60, Ok(old_status(1, 0.0, 0, 1))), NOW).state,
            State::Idle
        );
        assert_eq!(
            summarize(&row("a", 30 * 60 + 1, Ok(old_status(1, 0.0, 0, 1))), NOW).state,
            State::Stale
        );
        assert_eq!(
            json_of(&summarize_with_report_stale(
                &row("a", 301, Ok(old_status(1, 0.0, 0, 1))),
                NOW,
                300
            ))["state"],
            "stale"
        );
    }

    /// An `updated_at` that cannot be read has no age to tell: it is stale, never fresh.
    #[test]
    fn an_unreadable_updated_at_is_stale_never_fresh() {
        let mut r = row("a", 5, Ok(old_status(1, 0.0, 0, 1)));
        r.updated_at = "yesterday".into();
        assert_eq!(summarize(&r, NOW).state, State::Stale);
        assert_eq!(
            summarize_with_report_stale(&r, NOW, u64::MAX).state,
            State::Stale
        );
    }

    /// STALE is IDLE under its own name: one and the same stored row (its load, holders and
    /// busy sessions included), read under a limit it is inside as IDLE and under one it is past
    /// as STALE, differs in no field but `state`, and `pick` takes it the same either way.
    #[test]
    fn pick_treats_a_stale_row_exactly_as_an_idle_one() {
        let mut st = status(Some(capacity(2.0, 9000, 0.0, 0, json!([]))));
        st["load_1m"] = 2.0.into();
        st["holders"] = json!([
            {"pid": 1, "kind": "build", "command": ["cargo", "test"], "started_at": 1},
            {"pid": 2, "kind": "other", "command": ["sleep", "1"], "started_at": 1},
        ]);
        st["compiling"] = json!([{"pid": 3, "name": "rustc", "cwd": "/x"}]);
        let stored = row("a", 400, Ok(st));
        let idle = summarize_with_report_stale(&stored, NOW, 900);
        let stale = summarize_with_report_stale(&stored, NOW, 300);
        assert_eq!(idle.state, State::Idle);
        assert_eq!(stale.state, State::Stale);
        // every field but `state`: load the idle one back with the stale one's state and
        // compare the whole summaries
        let mut relabelled = idle.clone();
        relabelled.state = stale.state;
        assert_eq!(relabelled, stale);
        let picked = plain_pick(&[idle, stale], Need::NOTHING);
        assert_eq!(picked.len(), 2, "{picked:?}");
        assert!(picked.iter().all(|p| p.idle), "{picked:?}");
        assert_eq!(picked[0], picked[1]);
    }

    /// A stale row's table line says STALE, stars its last reported values (SESS, MISS and NORC like
    /// LOAD), and the footnote says what STALE means; an idle row's has no STALE line.
    #[test]
    fn a_stale_rows_table_line_stars_its_last_reported_values() {
        let mut stale = summarize(&row("old", 7_200, Ok(old_status(9000, 1.0, 0, 1))), NOW);
        assert_eq!(stale.state, State::Stale);
        stale.desired_missing = Some(2);
        stale.desired_no_rc = Some(1);
        let out = render_table(std::slice::from_ref(&stale));
        let cells: Vec<&str> = out.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(cells[2], "STALE", "{out}");
        assert!(
            cells[6].ends_with('*') && cells[7].ends_with('*') && cells[8].ends_with('*'),
            "{out}"
        );
        assert_eq!(cells[13], "3*", "{out}");
        assert_eq!(cells[14..16], ["2*", "1*"], "{out}");
        assert!(
            out.contains("STALE = no report for longer than the limit"),
            "{out}"
        );
        assert!(out.contains("* last reported values"), "{out}");
        assert!(!out.contains("no work"), "nothing is known of it: {out}");
        let idle = summarize(&row("idle", 400, Ok(old_status(9000, 1.0, 0, 1))), NOW);
        let out = render_table(std::slice::from_ref(&idle));
        assert!(!out.contains("STALE ="), "{out}");
    }

    /// A host marked expected asleep: its STATE carries the mark even stale, the note stands
    /// below the table with the neutral wording, and the JSON carries `asleep_expected` and
    /// `note`. Without the mark neither is written, and the table is as it was.
    #[test]
    fn an_expected_asleep_host_is_marked_in_the_table_and_the_json_even_stale() {
        let mut zhuji = summarize(
            &row("i5940R3070", 7_200, Ok(old_status(9000, 1.0, 0, 1))),
            NOW,
        );
        assert_eq!(zhuji.state, State::Stale);
        zhuji.asleep_expected = true;
        zhuji.note = Some("平常睡眠；stale/timeout = 睡眠，不是故障".into());
        let out = render_table(std::slice::from_ref(&zhuji));
        assert!(out.contains("STALE (expected asleep)"), "{out}");
        assert!(
            out.contains("ASLEEP i5940R3070: expected asleep — stale/timeout means asleep, not a fault (平常睡眠；stale/timeout = 睡眠，不是故障)"),
            "{out}"
        );
        let j = json_of(&zhuji);
        assert_eq!(j["asleep_expected"], serde_json::json!(true));
        assert_eq!(j["note"], "平常睡眠；stale/timeout = 睡眠，不是故障");
        // a bad note another writer left cannot be shown raw: the table escapes it
        let mut bad = zhuji.clone();
        bad.note = Some("a\u{202e}b".into());
        let out = render_table(std::slice::from_ref(&bad));
        assert!(out.contains("a\\u{202e}b"), "{out}");
        assert!(crate::fleet_sessions::shown_value(&json_of(&bad))["note"]
            .as_str()
            .unwrap()
            .contains("\\u{202e}"));
        // marked with no note: the marker stands, no `note` key
        let mut plain = zhuji.clone();
        plain.note = None;
        let out = render_table(std::slice::from_ref(&plain));
        assert!(
            out.contains(
                "ASLEEP i5940R3070: expected asleep — stale/timeout means asleep, not a fault\n"
            ),
            "{out}"
        );
        let j = json_of(&plain);
        assert_eq!(j["asleep_expected"], serde_json::json!(true));
        assert!(j.get("note").is_none(), "{j}");
        // a fresh marked host carries the mark too
        let mut fresh = unreported("i5940R3070", 0, 0.0, 4000);
        fresh.asleep_expected = true;
        assert!(render_table(std::slice::from_ref(&fresh)).contains("ok (expected asleep)"));
        // unmarked: no keys, no ASLEEP line, the STALE cell as before
        let unmarked = summarize(
            &row("i5940R3070", 7_200, Ok(old_status(9000, 1.0, 0, 1))),
            NOW,
        );
        let j = json_of(&unmarked);
        assert!(j.get("asleep_expected").is_none(), "{j}");
        assert!(j.get("note").is_none(), "{j}");
        let out = render_table(std::slice::from_ref(&unmarked));
        assert!(!out.contains("ASLEEP"), "{out}");
        assert!(out.contains("STALE "), "{out}");
    }

    /// Idle means the machine has stopped reporting: whether anything runs there now is not to be
    /// known -- two holders and a compiler were running when it last said -- so neither figure
    /// claims 0. The figures are the last reported ones.
    #[test]
    fn idle_row_has_no_work_but_keeps_the_machine_and_its_last_resources() {
        let mut st = status(Some(capacity(2.0, 9000, 0.0, 0, json!([]))));
        st["load_1m"] = 2.0.into();
        st["holders"] = json!([
            {"pid": 1, "kind": "build", "command": ["cargo", "test"], "started_at": 1},
            {"pid": 2, "kind": "other", "command": ["sleep", "1"], "started_at": 1},
        ]);
        st["compiling"] = json!([{"pid": 3, "name": "rustc", "cwd": "/x"}]);
        let s = summarize(&row("gpu", 500, Ok(st)), NOW);
        assert_eq!(s.state, State::Idle);
        let j = json_of(&s);
        assert_eq!(
            (j["holders"].clone(), j["compiling"].clone()),
            (serde_json::Value::Null, serde_json::Value::Null),
            "unknown, in the JSON: {j}"
        );
        assert!(j.get("running").is_none(), "{j}");
        // And a dash, not 0, in the table.
        let out = render_table(std::slice::from_ref(&s));
        let cells: Vec<&str> = out.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(cells[11..13], ["-", "-"], "{out}");
        assert_eq!(s.warming, Some(0));
        assert_eq!(s.sessions_busy, 0);
        assert_eq!(s.sessions_total, 3);
        assert_eq!((s.cpus, s.mem_total_mb), (Some(6), Some(8000)));
        assert_eq!(s.mem_available_mb, Some(9000));
        assert_eq!((s.load_1m, s.max_load), (Some(2.0), Some(6.0)));
        assert_eq!(s.age_secs, 500);
    }

    #[test]
    fn unreadable_resources_are_unknown_even_when_fresh() {
        let s = summarize(&row("mac", 1, Err("no /proc".into())), NOW);
        assert_eq!(s.state, State::Unknown);
        assert_eq!(s.mem_available_mb, None);
        assert_eq!(s.load_1m, None);
        assert_eq!((s.load_headroom, s.mem_headroom_mb), (None, None));
        assert_eq!((s.warming, s.holders, s.compiling), (None, None, None));
        assert_eq!(s.blocked, Vec::<String>::new());
    }

    #[test]
    fn unknown_wins_over_idle() {
        assert_eq!(
            summarize(&row("mac", 999, Err("x".into())), NOW).state,
            State::Unknown
        );
    }

    /// One header, and one line per host with what the machine has and what is left of it, for a
    /// row of every kind of build.
    #[test]
    fn table_has_one_header_and_one_line_per_kind_of_row() {
        let mut fresh = status(Some(capacity(0.5, 5120, 2.0, 1536, json!(["memory"]))));
        fresh["mem_available_mb"] = 5120.into();
        fresh["capacity"]["warming"] = 3.into();
        fresh["holders"] = json!([
            {"pid": 1, "kind": "build", "command": ["cargo", "test"], "started_at": 1},
            {"pid": 2, "kind": "other", "command": ["sleep", "1"], "started_at": 1},
        ]);
        fresh["compiling"] = json!([{"pid": 3, "name": "rustc", "cwd": "/x"}]);
        let mut no_capacity = status(None);
        no_capacity["load_1m"] = 6.5.into();
        no_capacity["mem_available_mb"] = 2000.into();
        let rows = vec![
            summarize(&row("nuc", 12, Ok(fresh)), NOW),
            summarize(&row("mgpu", 12, Ok(old_status(9000, 2.0, 3, 3))), NOW),
            summarize(&row("gpu", 400, Ok(old_status(9000, 2.0, 3, 3))), NOW),
            summarize(&row("a1", 12, Ok(no_capacity)), NOW),
            summarize(&row("mac", 5, Err("x".into())), NOW),
        ];
        let out = render_table(&rows);
        // every row here was made by this binary, so tells the commit it was built from
        let b = short_build(Some(crate::BUILD_COMMIT));
        let b = b.as_str();
        let lines: Vec<Vec<&str>> = out
            .lines()
            .map(|l| l.split_whitespace().collect())
            .collect();
        assert_eq!(lines.len(), 7, "{out}");
        assert_eq!(
            lines[0],
            [
                "HOST", "NICK", "STATE", "AGE", "CPUS", "MEM_GB", "LOAD", "HEADROOM", "FREE_GB",
                "BLOCKED", "WARM", "RUN", "COMP", "SESS", "MISS", "NORC", "BUILD",
            ]
        );
        // A build with capacity: 6 - 0.5 - 2.0 cores left, 5120 - 1536 MB free, three runs
        // warming up, two `gate run` holders, one compiler (each its own figure: a run is not
        // counted once more per compiler it has running), and what denies a build there now.
        assert_eq!(
            lines[1],
            [
                "nuc",
                "-",
                "ok",
                "12s",
                "6",
                "7.8",
                "0.50/6.00",
                "3.50",
                "3.5",
                "memory",
                "3",
                "2",
                "1",
                "3",
                "-",
                "-",
                b,
            ]
        );
        // A build that counted slots, with all of them used: read on its top-level figures; a dash
        // for what it never reported (capacity, holders), and its one compiler, which it does.
        assert_eq!(
            lines[2],
            [
                "mgpu",
                "-",
                "ok",
                "12s",
                "6",
                "7.8",
                "2.00/6.00",
                "4.00",
                "8.8",
                "-",
                "-",
                "-",
                "1",
                "3",
                "-",
                "-",
                b,
            ]
        );
        // The same row once old: the last reported figures, marked as such, and who runs there
        // now not to be known.
        assert_eq!(
            lines[3],
            [
                "gpu",
                "-",
                "IDLE",
                "6m",
                "6",
                "7.8",
                "2.00/6.00*",
                "4.00*",
                "8.8*",
                "-",
                "-",
                "-",
                "-",
                "3*",
                "-",
                "-",
                b,
            ]
        );
        // A build with neither capacity nor slots: the same figures, and holders, so who runs.
        assert_eq!(
            lines[4],
            [
                "a1",
                "-",
                "ok",
                "12s",
                "6",
                "7.8",
                "6.50/6.00",
                "0.00",
                "2.0",
                "load",
                "-",
                "0",
                "0",
                "3",
                "-",
                "-",
                b,
            ]
        );
        assert_eq!(
            lines[5],
            [
                "mac", "-", "UNKNOWN", "5s", "-", "-", "-", "-", "-", "-", "-", "-", "-", "3", "-",
                "-", b
            ]
        );
        assert!(lines[6][0].starts_with('*'), "{out}");
        assert!(out.contains("AGE"), "{out}");
    }

    #[test]
    fn table_has_no_footnote_without_idle_rows() {
        let rows = vec![summarize(
            &row("nuc", 12, Ok(old_status(5120, 0.5, 1, 3))),
            NOW,
        )];
        let out = render_table(&rows);
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(!out.contains('*'), "{out}");
    }

    /// 4.4: headroom is how much load can still be added, so it is never negative. A build before
    /// the floor reports it below 0; a row older than its reservations, and a row of a build
    /// without capacity, have it figured here from the measured load, and are floored the same.
    #[test]
    fn load_headroom_is_never_negative() {
        let over = capacity(7.0, 4000, 0.0, 0, json!(["load"]));
        assert_eq!(
            over["load_headroom"], -1.0,
            "the fixture reports it as a build before the floor did"
        );
        assert_eq!(
            json_of(&reported("over", 5, over.clone()))["load_headroom"],
            0.0
        );
        // 0.5 measured and 6.0 reserved on a limit of 6.
        let booked = capacity(0.5, 4000, 6.0, 0, json!(["load"]));
        assert_eq!(booked["load_headroom"], -0.5);
        assert_eq!(
            json_of(&reported("booked", 5, booked))["load_headroom"],
            0.0
        );
        // Stale, and without capacity: 6.5 on 6.0.
        assert_eq!(
            json_of(&reported("stale", 100, over.clone()))["load_headroom"],
            0.0
        );
        assert_eq!(
            json_of(&unreported("old", 5, 6.5, 4000))["load_headroom"],
            0.0
        );
        // The table shows a floor of zero, never a minus.
        let out = render_table(&[
            reported("over", 5, over),
            reported("stale", 100, capacity(6.5, 4000, 0.0, 0, json!(["load"]))),
            unreported("old", 5, 6.5, 4000),
        ]);
        for line in out.lines().skip(1) {
            let cells: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(cells[7], "0.00", "{out}");
        }
        // A reported negative zero is 0 as well: `0.0` in JSON, `0.00` in the table.
        let mut hair = capacity(5.9, 4000, 0.0, 0, json!([]));
        hair["load_headroom"] = json!(-0.0);
        let hair = reported("hair", 5, hair);
        assert_eq!(
            serde_json::to_string(&json_of(&hair)["load_headroom"]).unwrap(),
            "0.0"
        );
        let out = render_table(std::slice::from_ref(&hair));
        let cells: Vec<&str> = out.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(cells[7], "0.00", "{out}");
    }

    /// 4.5: a report older than the warm-up window has outlived its reservations. None is
    /// subtracted from the headroom it is shown with, and nothing in it counts as warming up any
    /// more. The fixture reports no `warmup_secs`, so the gate's default (60 s) stands for it.
    #[test]
    fn a_stale_row_keeps_the_reservations_out_of_its_headroom() {
        // 1.0 measured with 2.0 more reserved; 9000 MB available, 4096 of them reserved.
        let cap = capacity(1.0, 9000, 2.0, 4096, json!([]));
        let stale = reported("stale", 100, cap.clone());
        assert_eq!(
            (stale.load_headroom, stale.mem_headroom_mb),
            (Some(5.0), Some(9000))
        );
        assert_eq!(stale.warming, Some(0));
        // At the end of the window the reservations still count; a second past it they do not.
        let at_end = reported("at-end", 60, cap.clone());
        assert_eq!(
            (at_end.load_headroom, at_end.mem_headroom_mb, at_end.warming),
            (Some(3.0), Some(4904), Some(1))
        );
        let past = reported("past", 61, cap);
        assert_eq!(
            (past.load_headroom, past.mem_headroom_mb, past.warming),
            (Some(5.0), Some(9000), Some(0))
        );
        // The table shows the same.
        let out = render_table(&[stale]);
        let cells: Vec<&str> = out.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(cells[7..11], ["5.00", "8.8", "-", "0"], "{out}");
    }

    /// A report inside the warm-up window still has its reservations: they are subtracted from the
    /// headroom it is shown with and picked on.
    #[test]
    fn a_fresh_row_subtracts_the_reservations() {
        // 1.0 measured with 2.0 more reserved; 9000 MB available, 4096 of them reserved.
        let fresh = reported("fresh", 5, capacity(1.0, 9000, 2.0, 4096, json!([])));
        assert_eq!(
            (fresh.load_headroom, fresh.mem_headroom_mb, fresh.warming),
            (Some(3.0), Some(4904), Some(1))
        );
        let alone = |need: Need| plain_pick(std::slice::from_ref(&fresh), need).len();
        assert_eq!(
            alone(Need {
                mb: 4904,
                load: 3.0
            }),
            1,
            "exactly what is left"
        );
        assert_eq!(
            alone(Need {
                mb: 4905,
                load: 0.0
            }),
            0,
            "one MB short"
        );
        assert_eq!(alone(Need { mb: 0, load: 3.5 }), 0, "and one core short");
        // The twin reported 100 s ago is asked for the same and has all of it.
        let stale = reported("stale", 100, capacity(1.0, 9000, 2.0, 4096, json!([])));
        let alone = |need: Need| plain_pick(std::slice::from_ref(&stale), need).len();
        assert_eq!(
            alone(Need {
                mb: 9000,
                load: 5.0
            }),
            1
        );
        assert_eq!(
            alone(Need {
                mb: 9001,
                load: 0.0
            }),
            0
        );
    }

    /// The window is the reporting machine's own, `capacity.warmup_secs`: one set to 600 s still
    /// has its reservations at 61 s, where the default of 60 s would have dropped them. A row that
    /// reports no window -- a build before the field -- is read with the default.
    #[test]
    fn a_row_keeps_its_reservations_for_its_own_warm_up_window() {
        // 1.0 measured with 2.0 more reserved; 9000 MB available, 4096 of them reserved; and the
        // same with 5.5 measured and 1.0 more reserved, which only the reservation puts over 6.
        let reported_capacity = |warmup: Option<u64>, pressed: bool| {
            let mut cap = if pressed {
                capacity(5.5, 9000, 1.0, 0, json!(["load"]))
            } else {
                capacity(1.0, 9000, 2.0, 4096, json!([]))
            };
            if let Some(warmup) = warmup {
                cap["warmup_secs"] = warmup.into();
            }
            cap
        };
        let subtracted = (Some(3.0), Some(4904), Some(1));
        let dropped = (Some(5.0), Some(9000), Some(0));
        let figures = |s: &Summary| (s.load_headroom, s.mem_headroom_mb, s.warming);
        // 61 s: past the default window, inside one of 600 s.
        let long = reported("long", 61, reported_capacity(Some(600), false));
        assert_eq!(figures(&long), subtracted, "{long:?}");
        assert_eq!(
            figures(&reported("short", 61, reported_capacity(Some(60), false))),
            dropped
        );
        assert_eq!(
            figures(&reported("default", 61, reported_capacity(None, false))),
            dropped
        );
        // The window's own end: at 600 s the reservations still count; a second past it they do not.
        assert_eq!(
            figures(&reported(
                "at-end",
                600,
                reported_capacity(Some(600), false)
            )),
            subtracted
        );
        assert_eq!(
            figures(&reported("past", 601, reported_capacity(Some(600), false))),
            dropped
        );
        // Picked on what is left: 4904 MB there, not the 9000 of a row whose window has passed.
        let fits = |s: &Summary, need: Need| plain_pick(std::slice::from_ref(s), need).len();
        assert_eq!(
            fits(
                &long,
                Need {
                    mb: 9000,
                    load: 0.0
                }
            ),
            0
        );
        assert_eq!(
            fits(
                &long,
                Need {
                    mb: 4904,
                    load: 3.0
                }
            ),
            1
        );
        let short = reported("short", 61, reported_capacity(Some(60), false));
        assert_eq!(
            fits(
                &short,
                Need {
                    mb: 9000,
                    load: 5.0
                }
            ),
            1
        );
        // A `load` block that only the reservations cause stays with them.
        let blocked = |age: u64, warmup: Option<u64>| {
            reported("pressed", age, reported_capacity(warmup, true)).blocked
        };
        assert_eq!(blocked(61, Some(600)), ["load"]);
        assert_eq!(blocked(600, Some(600)), ["load"]);
        assert_eq!(blocked(601, Some(600)), Vec::<String>::new());
        assert_eq!(blocked(61, Some(60)), Vec::<String>::new());
        assert_eq!(blocked(61, None), Vec::<String>::new());
        // The table shows the same.
        let cells = |s: &Summary| -> Vec<String> {
            let out = render_table(std::slice::from_ref(s));
            out.lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(cells(&long)[7..11], ["3.00", "4.8", "-", "1"]);
        assert_eq!(cells(&short)[7..11], ["5.00", "8.8", "-", "0"]);
    }

    /// A `load` in a stale row's `blocked` that only the reservations caused, the measured load
    /// being within the limit, has gone with them. One the measured load causes stays, and so does
    /// every other reason.
    #[test]
    fn a_stale_row_drops_a_load_block_that_only_the_reservations_caused() {
        // 5.5 + 1.0 reserved is over 6; 5.5 alone is not.
        let reserved_only = capacity(5.5, 9000, 1.0, 0, json!(["load"]));
        assert_eq!(
            reported("fresh", 5, reserved_only.clone()).blocked,
            ["load"]
        );
        let stale = reported("stale", 100, reserved_only);
        assert_eq!(stale.blocked, Vec::<String>::new());
        assert_eq!(stale.load_headroom, Some(0.5));
        // Both, each from its own cause: the memory one stays.
        let both = capacity(5.5, 9000, 1.0, 0, json!(["load", "memory"]));
        assert_eq!(reported("stale", 100, both).blocked, ["memory"]);
        // 6.5 measured is over the limit with or without the reservations.
        let measured = capacity(6.5, 9000, 1.0, 0, json!(["load"]));
        assert_eq!(reported("stale", 100, measured).blocked, ["load"]);
        // So the stale row is picked, and a fresh one saying the same is not.
        assert_eq!(
            hosts(&plain_pick(std::slice::from_ref(&stale), Need::NOTHING)),
            ["stale"]
        );
        let fresh = reported("fresh", 5, capacity(5.5, 9000, 1.0, 0, json!(["load"])));
        assert!(plain_pick(std::slice::from_ref(&fresh), Need::NOTHING).is_empty());
    }

    /// `fleet pick --need-load X`: a host must have X cores of load headroom, exactly that much
    /// being enough.
    #[test]
    fn pick_needs_the_load_headroom_asked_for() {
        let rows = [
            reported("room", 5, capacity(1.0, 9000, 0.0, 0, json!([]))), // 5.0 cores
            reported("exact", 5, capacity(4.0, 20000, 0.0, 0, json!([]))), // 2.0 cores
            reported("short", 5, capacity(4.5, 30000, 0.0, 0, json!([]))), // 1.5 cores
        ];
        let listed = |load: f64| -> Vec<String> {
            plain_pick(&rows, Need { mb: 0, load })
                .into_iter()
                .map(|p| p.host)
                .collect()
        };
        assert_eq!(listed(0.0), ["room", "exact", "short"]);
        assert_eq!(listed(1.5), ["room", "exact", "short"]);
        assert_eq!(listed(2.0), ["room", "exact"]);
        assert_eq!(listed(2.5), ["room"]);
        assert!(listed(5.5).is_empty());
    }

    /// Most load headroom first; with the same load headroom, most memory headroom; with both the
    /// same, by name. Rows of every kind are on the one scale.
    #[test]
    fn pick_orders_by_load_headroom_then_memory_then_host() {
        let rows = [
            reported("b-much-memory", 5, capacity(3.0, 20000, 0.0, 0, json!([]))), // 3.0 cores, 20000 MB
            reported("c-most-memory", 5, capacity(3.0, 30000, 0.0, 0, json!([]))), // 3.0 cores, 30000 MB
            reported(
                "a-more-load-room",
                5,
                capacity(1.0, 1000, 0.0, 0, json!([])),
            ), // 5.0 cores, 1000 MB
            reported("d-less-memory", 5, capacity(3.0, 5000, 0.0, 0, json!([]))), // 3.0 cores, 5000 MB
            reported("e-same-as-d", 5, capacity(3.0, 5000, 0.0, 0, json!([]))), // 3.0 cores, 5000 MB
            // Reservations that have expired by now: 5.0 cores and all 5000 MB.
            reported("f-stale", 100, capacity(1.0, 5000, 2.0, 3000, json!([]))),
            // No capacity to report: 6.0 cores, 100 MB.
            unreported("g-old", 5, 0.0, 100),
            // Idle: 5.5 cores and 50000 MB, as last reported.
            unreported("h-idle", 500, 0.5, 50000),
        ];
        let picked = plain_pick(&rows, Need::NOTHING);
        assert_eq!(
            hosts(&picked),
            [
                "g-old",
                "h-idle",
                "f-stale",
                "a-more-load-room",
                "c-most-memory",
                "b-much-memory",
                "d-less-memory",
                "e-same-as-d",
            ]
        );
        let p = |host: &str| picked.iter().find(|p| p.host == host).unwrap();
        assert!(!p("f-stale").idle);
        assert!(p("h-idle").idle);
        assert_eq!(p("g-old").cpus, Some(6));
    }

    /// The groups of a pick: reachable (or of untold route) and fresh first, then those stale,
    /// then `no-route`, fresh before stale in it. Within a group the order is as ever, so the
    /// `no-route` host with the most headroom is not first. A route that could not be told is
    /// never `no-route`: it groups with the reachable and drops no host.
    #[test]
    fn pick_groups_the_reachable_and_fresh_before_the_rest() {
        let rows = [
            // 5.0 cores, fresh, no route to it.
            reported("z-no-row", 5, capacity(1.0, 9000, 0.0, 0, json!([]))),
            // 4.0 cores, fresh, this machine: no row of its own needed.
            reported("here", 5, capacity(2.0, 9000, 0.0, 0, json!([]))),
            // 3.0 cores, stale (past 300 s), reachable by its row.
            reported("rowed", 600, capacity(3.0, 9000, 0.0, 0, json!([]))),
            // 2.0 cores, stale, no route.
            reported("nowhere", 600, capacity(4.0, 9000, 0.0, 0, json!([]))),
        ];
        let ask = |routes: Routes| PickAsk {
            checkouts: vec![],
            caps: vec![],
            host_caps: Default::default(),
            need: Need::NOTHING,
            stale_secs: 300,
            routes,
            routable_only: false,
            fresh_only: false,
        };
        let picked = pick(
            &rows,
            &ask(Routes::known(Some("here".into()), ["rowed".to_owned()])),
        );
        assert_eq!(hosts(&picked), ["here", "rowed", "z-no-row", "nowhere"]);
        let p = |host: &str| picked.iter().find(|p| p.host == host).unwrap();
        assert_eq!(p("here").route, Some(true));
        assert_eq!(p("rowed").route, Some(true));
        assert_eq!(p("z-no-row").route, Some(false));
        assert_eq!(p("z-no-row").age_secs, 5);
        assert!(!p("here").stale);
        assert!(p("rowed").stale);
        assert!(p("z-no-row").no_route());
        assert!(!p("here").no_route());
        // An untold route is not `no-route`: every host keeps its place among the reachable.
        let picked = pick(&rows, &ask(Routes::untold()));
        assert_eq!(hosts(&picked), ["z-no-row", "here", "rowed", "nowhere"]);
        assert!(picked.iter().all(|p| p.route.is_none()));
    }

    /// `--routable` leaves the `no-route` hosts out and `--fresh` the stale ones; together they
    /// leave what is both. `--routable` keeps a host of untold route, which is no `no-route`.
    #[test]
    fn routable_and_fresh_leave_out_only_what_they_name() {
        let rows = [
            reported("z-no-row", 5, capacity(1.0, 9000, 0.0, 0, json!([]))),
            reported("here", 5, capacity(2.0, 9000, 0.0, 0, json!([]))),
            reported("rowed", 600, capacity(3.0, 9000, 0.0, 0, json!([]))),
            reported("nowhere", 600, capacity(4.0, 9000, 0.0, 0, json!([]))),
        ];
        let ask = |routes: Routes, routable_only: bool, fresh_only: bool| PickAsk {
            checkouts: vec![],
            caps: vec![],
            host_caps: Default::default(),
            need: Need::NOTHING,
            stale_secs: 300,
            routes,
            routable_only,
            fresh_only,
        };
        let known = Routes::known(Some("here".into()), ["rowed".to_owned()]);
        assert_eq!(
            hosts(&pick(&rows, &ask(known.clone(), true, false))),
            ["here", "rowed"]
        );
        assert_eq!(
            hosts(&pick(&rows, &ask(known.clone(), false, true))),
            ["here", "z-no-row"]
        );
        assert_eq!(hosts(&pick(&rows, &ask(known, true, true))), ["here"]);
        // Untold route: kept, `--routable` or not, for none of it is `no-route`.
        assert_eq!(
            hosts(&pick(&rows, &ask(Routes::untold(), true, false))),
            ["z-no-row", "here", "rowed", "nowhere"]
        );
    }

    /// A pick turns stale one second past the limit: at exactly `stale_secs` it is fresh, and
    /// `--fresh` drops it from the second past on.
    #[test]
    fn a_pick_is_stale_one_second_past_the_limit_not_at_it() {
        let at = |age: u64| {
            [reported(
                "host",
                age,
                capacity(1.0, 9000, 0.0, 0, json!([])),
            )]
        };
        let ask = |fresh_only: bool| PickAsk {
            checkouts: vec![],
            caps: vec![],
            host_caps: Default::default(),
            need: Need::NOTHING,
            stale_secs: 300,
            routes: Routes::known(None, ["host".to_owned()]),
            routable_only: false,
            fresh_only,
        };
        let at_limit = &pick(&at(300), &ask(false));
        assert_eq!((at_limit[0].stale, at_limit[0].age_secs), (false, 300));
        assert_eq!(pick(&at(300), &ask(true)).len(), 1);
        let past = &pick(&at(301), &ask(false));
        assert_eq!((past[0].stale, past[0].age_secs), (true, 301));
        assert!(pick(&at(301), &ask(true)).is_empty());
    }

    /// `CLAUDECAT_FLEET_STALE_MIN` is minutes, a positive integer; anything else is an error
    /// naming the variable and the value, and where it is not set the default stands.
    #[test]
    fn the_stale_limit_is_positive_integer_minutes_or_an_error_naming_both() {
        assert_eq!(stale_secs(None), Ok(DEFAULT_STALE_MIN * 60));
        assert_eq!(stale_secs(Some("1")), Ok(60));
        assert_eq!(stale_secs(Some("120")), Ok(7200));
        for bad in ["", "0", "-1", "1.5", "abc", " 5"] {
            let err = stale_secs(Some(bad)).unwrap_err();
            assert!(
                err.contains("CLAUDECAT_FLEET_STALE_MIN") && err.contains(bad),
                "{bad:?}: {err}"
            );
        }
    }

    /// A host that would be denied a build now is not picked, however much room it has, and
    /// neither is one whose resources could not be read.
    #[test]
    fn pick_never_lists_a_blocked_or_unreadable_host() {
        let rows = [
            reported(
                "pressed",
                5,
                capacity(0.5, 50000, 0.0, 0, json!(["memory"])),
            ),
            reported("loaded", 5, capacity(0.5, 50000, 6.0, 0, json!(["load"]))),
            unreported("over", 5, 6.5, 50000),
            unreported("old-over", 500, 6.5, 50000),
            summarize(&row("unk", 5, Err("x".into())), NOW),
            summarize(&row("unk-old", 500, Err("x".into())), NOW),
            reported("fine", 5, capacity(0.5, 9000, 0.0, 0, json!([]))),
            // Exactly at the limit is allowed.
            unreported("at-limit", 5, 6.0, 9000),
        ];
        assert_eq!(
            hosts(&plain_pick(&rows, Need::NOTHING)),
            ["fine", "at-limit"]
        );
    }

    /// With no capacity either, the top-level `load_1m`, `limits.max_load` and `mem_available_mb`
    /// are what there is to judge by.
    #[test]
    fn rows_without_capacity_are_judged_on_the_top_level_figures() {
        let mut blind = status(None);
        blind["load_1m"] = serde_json::Value::Null;
        let rows = [
            unreported("over", 5, 6.5, 9000),
            unreported("fits", 5, 0.5, 9000),
            unreported("equal", 5, 6.0, 9000),
            unreported("empty", 5, 0.5, 0),
            summarize(&row("blind", 5, Ok(blind)), NOW),
            unreported("old-over", 500, 6.5, 9000),
        ];
        assert_eq!(
            hosts(&plain_pick(&rows, Need { mb: 1, load: 0.0 })),
            ["fits", "equal"]
        );
        assert_eq!(rows[0].blocked, ["load"]);
        assert_eq!(rows[1].blocked, Vec::<String>::new());
        assert_eq!(rows[5].blocked, ["load"]);
    }

    /// `--hold-load` lasts as long as its holder, not a warm-up window: a row past its window
    /// still has the holds taken out of its headroom, and keeps the `load` block they cause, until
    /// it is IDLE -- a machine that stopped reporting may have no holder left. A row of a build
    /// without the field holds nothing.
    #[test]
    fn held_load_counts_past_the_warm_up_until_the_row_is_idle() {
        // 0.5 measured, 4.0 held, on a limit of 6.
        let mut held = capacity(0.5, 4000, 0.0, 0, json!([]));
        held["held_load"] = json!(4.0);
        held["load_headroom"] = json!(1.5);
        // Fresh: as reported.
        assert_eq!(reported("fresh", 5, held.clone()).load_headroom, Some(1.5));
        // Past the warm-up, still reporting: the measured load and the hold.
        assert_eq!(
            reported("stale", 100, held.clone()).load_headroom,
            Some(1.5)
        );
        // IDLE: the measured load alone.
        assert_eq!(reported("idle", 200, held.clone()).load_headroom, Some(5.5));
        // A build that reports no hold.
        let old = capacity(0.5, 4000, 0.0, 0, json!([]));
        assert_eq!(reported("old", 100, old).load_headroom, Some(5.5));
        // A hold that puts the machine over its limit keeps it blocked past the warm-up, and no
        // longer once the row is IDLE.
        let mut over = capacity(0.5, 4000, 0.0, 0, json!(["load"]));
        over["held_load"] = json!(5.8);
        over["load_headroom"] = json!(0.0);
        let stale = reported("stale", 100, over.clone());
        assert_eq!(
            (stale.load_headroom, stale.blocked.clone()),
            (Some(0.0), vec!["load".to_owned()])
        );
        let idle = reported("idle", 200, over);
        assert_eq!(
            (idle.load_headroom, idle.blocked),
            (Some(5.5), Vec::<String>::new())
        );
    }

    /// A machine whose warm-up window is longer than the IDLE threshold can be IDLE and not past
    /// its window: its headroom is the limit less the measured load and the warm-up reservation --
    /// recomputed, not the reported headroom (floored at 0) with the hold added back -- and a
    /// `load` block only the hold caused is dropped with the hold.
    #[test]
    fn an_idle_row_inside_its_warm_up_is_read_without_its_holds() {
        // 0.5 measured, 5.8 held, nothing warming up, on a limit of 6, with a 600s window.
        let mut over = capacity(0.5, 4000, 0.0, 0, json!(["load"]));
        over["held_load"] = json!(5.8);
        over["load_headroom"] = json!(0.0);
        over["warmup_secs"] = json!(600);
        let idle = reported("idle", 200, over.clone());
        assert_eq!(idle.state, State::Idle);
        assert_eq!(
            (idle.load_headroom, idle.blocked),
            (Some(5.5), Vec::<String>::new())
        );
        // Not IDLE yet: as reported.
        let ok = reported("ok", 100, over.clone());
        assert_eq!(
            (ok.load_headroom, ok.blocked),
            (Some(0.0), vec!["load".to_owned()])
        );
        // 1.0 still warming up counts in the window: 6 - 0.5 - 1.0.
        let mut warming = over.clone();
        warming["reserved_load"] = json!(1.0);
        assert_eq!(reported("w", 200, warming).load_headroom, Some(4.5));
        // A block the warm-up reservation causes stays while the window lasts.
        let mut reserved = over;
        reserved["reserved_load"] = json!(5.8);
        assert_eq!(
            reported("r", 200, reserved).blocked,
            vec!["load".to_owned()]
        );
    }

    /// The note is one line for the table's head and one object in the JSON of this machine's
    /// own row; without it neither is written, and a row from `summarize` never carries one --
    /// only `fleet` reading its own note puts it there.
    #[test]
    fn a_push_failed_note_is_one_line_and_one_json_object_on_its_own_row_only() {
        let note = PushFailed {
            at_secs: NOW,
            consecutive: 3,
            kind: FailKind::Http,
            http_status: Some(500),
        };
        assert_eq!(
            note.line(),
            "last automatic fleet push failed at 2026-11-20T10:11:12Z (3 in a row): \
             Turso answered HTTP 500; run `claudecat fleet push` to see the whole error"
        );
        assert!(!note.line().contains('\n'));
        let mut mine = unreported("nuc", 0, 0.0, 4000);
        assert!(mine.push_failed.is_none());
        assert!(
            json_of(&mine).get("push_failed").is_none(),
            "no note, no field"
        );
        mine.push_failed = Some(note.clone());
        let other = unreported("gpu", 0, 0.0, 4000);
        let v = json_of(&mine);
        assert_eq!(v["push_failed"]["at_secs"], NOW);
        assert_eq!(v["push_failed"]["consecutive"], 3);
        assert_eq!(v["push_failed"]["kind"], "http");
        assert_eq!(v["push_failed"]["http_status"], 500);
        assert!(v["push_failed"].get("error").is_none(), "{v}");
        assert!(json_of(&other).get("push_failed").is_none());
        // The table itself is unchanged by the note: it is the line above it that tells it.
        assert_eq!(
            render_table(std::slice::from_ref(&mine)),
            render_table(std::slice::from_ref(&other)).replace("gpu", "nuc")
        );
    }
}
