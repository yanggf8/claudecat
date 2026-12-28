//! The `claudecat fleet` subcommands.
use crate::fleet_allow::{allow_path, load_allow, Allow};
use crate::fleet_sessions::{
    check_key, check_row, check_ssh, doubled_flagships, note_aib, parse_env, printable,
    render_hosts_json, render_hosts_table, render_sessions_short, render_sessions_table,
    sessions_lines, squad_lines, squads, Doubled, HostRow, Membership, SessionRow, Start,
    NOTIFY_RULE, OLD_SESSIONS_TABLE, UNIQUE_FAILED,
};
use crate::fleet_store::{
    resolve_config, Config, FailKind, Row, Store, StoreError, UreqHttp, NO_CONFIG,
};
use crate::fleet_view::{
    attach_sleep, format_age, pick, render_table, render_tools_table, sleep_line, stale_secs,
    summarize, summarize_with_report_stale, Need, PickAsk, Pool, PushFailed, Routes, State,
    Summary,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Gate and status push at most this often (seconds).
pub const AUTOPUSH_INTERVAL_SECS: u64 = 60;
/// Whole-run deadline for the automatic background push: collecting and requesting together.
///
/// Why ten seconds, not two: collecting runs subprocesses with bounds of their own — the
/// tool probes (`fleet_tools::TOTAL_BUDGET`), the desired-sessions report
/// (`fleet::DESIRED_BUDGET`), the tmux pane list (`fleet::TMUX_PANES_BUDGET`), the host-name
/// command (`host::HOSTNAME_BUDGET`), the session scan's sampling sleep
/// (`fleet::SESSION_SAMPLE`) and, on macOS in a cold `status_value`, the fresh CPU-busy
/// sample (`gate_cpu_busy::FRESH_SAMPLE`) — and two seconds was below what those alone may legitimately
/// take, so a merely slow host would never have pushed, silently. Ten sits above that sum
/// with room for the request (`collect_allowance` and its test state the relation), nobody
/// waits for the detached child (the gate that spawned it has long returned), and ten stays
/// below `AUTOPUSH_INTERVAL_SECS`, so one hung autopush cannot still be running when the
/// next interval's is due.
pub const AUTOPUSH_TIMEOUT_SECS: u64 = 10;
/// The margin between collecting's own deadline and the whole run's thread backstop: how
/// long after `collect_within` stops answering its subprocesses before the backstop gives
/// up on the collect thread itself. One second, because the kill it waits for is already
/// done by then several times over — `run_bounded` polls every 5 ms and kill-plus-reap is
/// milliseconds — and because that second is also what the request phase still has when
/// collecting used all of its allowance: measured whole pushes take 0.6–1.5 s on our hosts,
/// so a request still gets a real chance inside it. Capped at half of a short budget (see
/// `collect_allowance`) so a 1 s push still leaves collecting something.
const COLLECT_MARGIN: Duration = Duration::from_secs(1);

/// What collecting may take of a whole-run `budget`: the budget less `COLLECT_MARGIN`
/// (itself capped at half the budget, so the allowance stays positive).
fn collect_allowance(budget: Duration) -> Duration {
    budget.saturating_sub(COLLECT_MARGIN.min(budget / 2))
}

/// Default whole-run deadline for an explicit `fleet push`.
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;

fn config() -> Result<Config, String> {
    resolve_config(&|k| std::env::var(k).ok())
}

pub(crate) fn fail(msg: &str) -> i32 {
    let _ = writeln!(std::io::stderr(), "{msg}");
    1
}

/// The mark `maybe_push_background` puts on the detached child it spawns, and only there: how
/// that child tells an automatic push -- whose failure is written down in the note file, its
/// parent being long gone, and which never retakes the Windows sleep reading
/// (`effective_refresh`) -- from every other push that reaches `push` through the same door
/// (an explicit `fleet push`, and `fleet ensure`'s in-process one). An environment variable,
/// not a flag: the detached `fleet push` command line stays the one a person types, and the
/// gate that spawns it sets this only on that child. `push` takes it out of the environment at
/// its top, before any thread or child of its own starts, and keeps it in a variable, so a
/// child of the push -- a collect probe, say -- never inherits the mark.
const AUTOMATIC_PUSH_ENV: &str = "CLAUDECAT_PUSH_IS_AUTOMATIC";

/// Take the automatic-push mark out of the environment, as the first thing `push` does: its
/// verdict stays in the returned bool, and no thread or child the push starts from here on
/// can inherit the mark.
fn take_automatic_push() -> bool {
    let automatic = std::env::var(AUTOMATIC_PUSH_ENV).is_ok_and(|v| v == "1");
    std::env::remove_var(AUTOMATIC_PUSH_ENV);
    automatic
}

/// A push failure: the store's error type already carries kind, status and text -- the
/// text for the person who ran the push, the kind for the note, decided where the error
/// arose (`fleet_store`, `run_phase`, the collector), never by searching the sentence.
type PushError = StoreError;

/// Collect this machine's snapshot and upsert its row. One deadline covers the whole run —
/// collecting and requesting together — so whatever phase hangs (a probe inside `collect`, a
/// connect the OS drops) ends the push at the deadline instead of outliving it: the request's
/// own HTTP timeout is only what is left of the deadline when the request begins. Collecting
/// is told its allowance (`collect_allowance`: the budget less a small margin) and caps every
/// subprocess in it at `min(its own bound, what is left)`, so it ends by itself — children
/// killed and reaped — before this run's thread deadline, which is only the backstop for
/// whatever no cap reached.
///
/// It keeps the failed-autopush note true: a
/// success -- any push's, automatic or explicit -- removes the note, the newest snapshot having
/// been sent; a failure writes or grows it only when this push is the automatic one
/// (`AUTOMATIC_PUSH_ENV`). An explicit push that fails already says so on stderr to the person
/// who ran it, and counting it would mislabel it an automatic failure and inflate the streak.
/// The note is best-effort either way: unwritable, it changes neither the exit code nor the
/// output.
///
/// The note carries no lock: two pushes at once can count two failures as one, or an
/// older failure can write after a newer success cleared it, standing until the next
/// success. The 60-second spacing makes the overlap rare.
pub fn push(timeout_secs: u64) -> i32 {
    push_with(timeout_secs, true)
}

/// Whether this push may retake the Windows sleep reading: an in-process push from
/// `fleet ensure` always may (`push`); a `fleet push` command may unless it is the gate's
/// automatic one (`AUTOMATIC_PUSH_ENV`). The hourly stamp inside `refresh_sleep_reading` is
/// unchanged either way.
fn effective_refresh(in_process: bool, automatic: bool) -> bool {
    in_process || !automatic
}

/// `push`, with the Windows sleep refresh (`refresh_sleep_reading`) on or off. `true` is
/// the patrol/ensure path: `fleet ensure`'s own push at the end of a run, which the
/// patrol runs on every host with sessions every round. `false` is the `fleet push`
/// command, which retakes the reading when due unless it is the gate's automatic push
/// (marked at its spawn, `AUTOMATIC_PUSH_ENV`) -- a PowerShell start costs seconds, so that
/// every-minute push never takes one; and at most once an hour where the reading is taken
/// at all (`refresh_sleep_reading`'s stamp).
pub fn push_with(timeout_secs: u64, in_process: bool) -> i32 {
    let automatic = take_automatic_push();
    let config = match config() {
        Ok(c) => c,
        Err(e) => {
            if automatic {
                // No config at all is its own kind; every other config error -- invalid
                // JSON, a missing field, only one env var set, a refused URL or token --
                // is a broken config. The note stores only the kind's word, never the
                // error's text (which names the config file and its problem), so no
                // config text reaches it either way.
                let kind = if e == NO_CONFIG {
                    FailKind::NoConfig
                } else {
                    FailKind::ConfigBroken
                };
                record_push_failed(&push_failed_path(), crate::gate::unix_now(), kind, None);
            }
            return fail(&e);
        }
    };
    let refresh_sleep = effective_refresh(in_process, automatic);
    // Before collecting and outside its deadline (at most once a day, see there), so the
    // answer is on the row this very push writes.
    crate::fleet_tools::probe_wrangler_login();
    match push_run(
        timeout_secs,
        config,
        crate::fleet::collect_within,
        refresh_sleep,
    ) {
        Ok(()) => {
            clear_push_failed(&push_failed_path());
            0
        }
        Err(e) => {
            if automatic {
                record_push_failed(
                    &push_failed_path(),
                    crate::gate::unix_now(),
                    e.kind,
                    e.http_status,
                );
            }
            fail(&format!("fleet push: {}", e.text))
        }
    }
}

/// The note of the last failed automatic push: beside `fleet-last-push` in the data directory,
/// one small file, only the newest failure kept -- no log that grows.
pub fn push_failed_path() -> PathBuf {
    crate::data_dir::data_dir().join("fleet-push-failed")
}

/// This machine's failed-autopush note, where it stands and reads as one was written; a missing
/// or unreadable or malformed file tells nothing (None), never a guessed failure. Only a
/// regular file of at most `PUSH_FAILED_MAX_BYTES` counts -- judged by `symlink_metadata`,
/// opened through no symlink and non-blocking, so a FIFO is never waited on and a link is
/// never followed. That bounds the file's type and size, not time: it does not bound a
/// read on a stalled filesystem.
pub fn read_push_failed() -> Option<PushFailed> {
    read_push_failed_at(&push_failed_path())
}

/// Most bytes of a note file that is still trusted as one: a note `record_push_failed`
/// writes is a few dozen bytes, so anything past this was not written by a push of this
/// machine.
const PUSH_FAILED_MAX_BYTES: usize = 4096;

fn read_push_failed_at(path: &Path) -> Option<PushFailed> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    // Only a plain file, judged without following anything: a symlink, a FIFO (whose blocking
    // open would wait for its other end) or a directory is not a note, and none of them is
    // read -- the open below is non-blocking, so the check and the open cannot be raced into
    // a wait either.
    let looked = std::fs::symlink_metadata(path).ok()?;
    if !looked.is_file() || looked.len() > PUSH_FAILED_MAX_BYTES as u64 {
        return None;
    }
    // Opened through no symlink, and non-blocking besides: a FIFO swapped in between the
    // check above and this open is opened at once (a blocking open would wait for its
    // writer) and then refused by the file check below, instead of waited on. Read bounded,
    // so a file that grows under the read is still never taken whole.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(PUSH_FAILED_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > PUSH_FAILED_MAX_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    parse_push_failed(&text)
}

/// `at_secs`, then the streak, then the kind's word -- and, for an HTTP answer, its
/// status number as a fourth line. An unknown word, a bad number or too many lines is
/// no note.
fn parse_push_failed(text: &str) -> Option<PushFailed> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() != 3 && lines.len() != 4 {
        return None;
    }
    let at_secs: u64 = lines[0].trim().parse().ok()?;
    let consecutive: u64 = lines[1].trim().parse().ok()?;
    if consecutive == 0 {
        return None;
    }
    let kind = FailKind::parse(lines[2].trim())?;
    // An HTTP answer's note has its status line; every other kind's has exactly three.
    if (kind == FailKind::Http) != (lines.len() == 4) {
        return None;
    }
    let http_status = match kind {
        FailKind::Http => Some(lines[3].trim().parse::<u16>().ok()?),
        _ => None,
    };
    Some(PushFailed {
        at_secs,
        consecutive,
        kind,
        http_status,
    })
}

/// Write the newest automatic failure, counting it onto the streak the note already keeps (a
/// note that cannot be read starts the streak at 1). Only our time, streak and kind(word,
/// with an HTTP status number where there is one) are stored -- never any text of the
/// error. Best-effort: an unwritable data directory leaves the push exactly as it was --
/// same exit, same output, just nothing written down.
fn record_push_failed(path: &Path, at_secs: u64, kind: FailKind, http_status: Option<u16>) {
    let consecutive =
        read_push_failed_at(path).map_or(1, |note| note.consecutive.saturating_add(1));
    let mut text = format!("{at_secs}\n{consecutive}\n{}\n", kind.word());
    if let (FailKind::Http, Some(status)) = (kind, http_status) {
        text.push_str(&format!("{status}\n"));
    }
    let _ = crate::data_dir::write_atomic(path, &text);
}

/// A successful push (see `push`) sent the newest snapshot, so any failure before it is past:
/// remove the note. Best-effort, like the writing.
fn clear_push_failed(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// How often `push` retakes this machine's Windows sleep reading (seconds): the stamp file
/// `fleet-sleep-read` holds when the last attempt started, and only an older (or no) stamp
/// starts PowerShell again.
pub const SLEEP_REFRESH_INTERVAL_SECS: u64 = 60 * 60;
/// The least time a PowerShell reading may still take of a push's budget: below this a push
/// starts nothing at all. A reading normally answers in under a second
/// (`fleet_wsl::SLEEP_READ_TIMEOUT` is only the bound that ends a hang), so five seconds is
/// already generous -- and a push's ordinary 10 s deadline (`DEFAULT_TIMEOUT_SECS`) leaves
/// it after collecting and requesting, which measured whole pushes do in 0.6--1.5 s (see
/// `COLLECT_MARGIN`).
const SLEEP_PS_MINIMUM: Duration = Duration::from_secs(5);
/// What registering a reading may still take of a push's budget after PowerShell: the store
/// request is given only what is left. PowerShell is started only where this reserve and
/// `SLEEP_PS_MINIMUM` both still fit; with less left, nothing is started and nothing is
/// stamped, so the next push retries (and says so on stderr).
const SLEEP_STORE_RESERVE: Duration = Duration::from_secs(2);

/// Whether a sleep reading is due: never taken, taken over the interval ago, or stamped in
/// the future (clock change) -- which counts as due, so it can never block reading forever.
fn sleep_due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|t| t > now || now - t >= SLEEP_REFRESH_INTERVAL_SECS)
}

/// The stamp file recording when this machine last started a sleep reading.
fn sleep_stamp_path() -> PathBuf {
    crate::data_dir::data_dir().join("fleet-sleep-read")
}

/// Retake this machine's Windows sleep reading and record it in `claudecat_fleet_sleep`, when
/// one is due and this push still has time for it. The hourly stamp is written *before*
/// PowerShell is started, so no failure after that point -- PowerShell failing or running
/// out of time, no host name, the store write, a kill -- can start PowerShell again within
/// the interval; a stamp that cannot be written starts nothing. Too little time left starts
/// nothing and stamps nothing, so the next push retries. Every failure after the stamp is an
/// `Err` the caller says on one stderr line; the push itself has already succeeded either
/// way -- the snapshot row is written before this runs. No WSL, no reading: nothing is
/// started. Behind the seams `refresh_sleep_reading_with`, so a test needs no Windows and
/// no Turso to drive it.
fn refresh_sleep_reading(config: &Config, began: Instant, budget: Duration) -> Result<(), String> {
    // A fake /proc means a test fixture: the snapshot would describe the fixture, not the
    // machine, and its sleep row would too (as `maybe_push_background` refuses likewise).
    if std::env::var_os("CLAUDECAT_PROC_ROOT").is_some() {
        return Ok(());
    }
    // Behind the gate of the tests' seams no program of Windows runs, as at boot.
    if !crate::fleet_wsl::reads_windows_at_boot(&|k| std::env::var(k).ok()) {
        return Ok(());
    }
    static HTTP: UreqHttp = UreqHttp;
    let record = |reading: &crate::fleet_store::SleepReading, timeout: Duration| {
        Store {
            config: config.clone(),
            http: &HTTP,
            timeout,
        }
        .upsert_sleep_reading(reading)
    };
    refresh_sleep_reading_with(
        crate::fleet_wsl::is_wsl_this_machine(),
        &crate::fleet_wsl::Interop,
        &sleep_stamp_path(),
        crate::gate::unix_now(),
        began,
        budget,
        &|| crate::host::resolve_host(),
        &record,
    )
}

/// `refresh_sleep_reading` with everything it touches named: whether this machine is a WSL,
/// the Windows side, the stamp path, the clock's now, this machine's host name, and how a
/// reading is recorded (the store, given what time is left for it). The rules are the
/// wrapper's: the stamp before PowerShell, no start on too little time or an unwritable
/// stamp, and a PowerShell that fails or runs out of time is an `Err` (one stderr line at
/// the caller), never a silent `Ok`. A reading in which none of the values could be told
/// records nothing -- the last reading stands -- and is no failure: PowerShell answered.
/// A partial reading records what it read; the value it could not tell does not overwrite
/// the stored one (`fleet_store::UPSERT_SLEEP_SQL`), and `read_at` moves only where sleep
/// or hibernate was read -- an unattended-only reading stores that fact without making
/// the other two look freshly read.
#[allow(clippy::too_many_arguments)]
fn refresh_sleep_reading_with(
    wsl: bool,
    win: &dyn crate::fleet_wsl::Windows,
    stamp: &std::path::Path,
    now: u64,
    began: Instant,
    budget: Duration,
    host_name: &dyn Fn() -> Option<String>,
    record: &dyn Fn(&crate::fleet_store::SleepReading, Duration) -> Result<(), String>,
) -> Result<(), String> {
    if !wsl {
        return Ok(());
    }
    let last = std::fs::read_to_string(stamp)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    if !sleep_due(last, now) {
        return Ok(());
    }
    let left = budget.saturating_sub(began.elapsed());
    if left < SLEEP_PS_MINIMUM + SLEEP_STORE_RESERVE {
        return Err(format!(
            "only {left:?} is left in this push, too little to read the Windows sleep \
             timeouts: nothing was read and nothing was stamped"
        ));
    }
    // Stamp first: whatever fails from here on, PowerShell is not started again within
    // the interval. A stamp that cannot be written starts nothing -- every push would
    // otherwise read.
    crate::data_dir::write_atomic(stamp, &format!("{now}\n")).map_err(|e| {
        format!("the sleep-reading stamp cannot be written, so nothing was read: {e}")
    })?;
    let ps_budget = (left - SLEEP_STORE_RESERVE).min(crate::fleet_wsl::SLEEP_READ_TIMEOUT);
    let Some(t) = crate::fleet_wsl::read_sleep_within(win, ps_budget) else {
        return Err("the Windows sleep timeouts could not be read".into());
    };
    if t.sleep_secs.is_none() && t.hibernate_secs.is_none() && t.unattended_sleep_secs.is_none() {
        // PowerShell answered and told none of the three values: record nothing, as
        // before -- the last reading stands. The stamp above already bars a retry
        // within the interval.
        return Ok(());
    }
    let host = host_name().ok_or_else(|| crate::fleet::HOST_NAME_UNKNOWN.to_owned())?;
    let left = budget.saturating_sub(began.elapsed());
    if left.is_zero() {
        return Err("no time left in this push to record the sleep timeouts".into());
    }
    record(
        &crate::fleet_store::SleepReading {
            host,
            sleep_secs: t.sleep_secs,
            hibernate_secs: t.hibernate_secs,
            read_at: crate::fleet::rfc3339_utc(now),
            unattended_sleep_secs: t.unattended_sleep_secs,
        },
        left,
    )
}

/// `push` with its collector named, so a test can make collecting hang. The collector is
/// told how much time it has (its allowance, above) and is still run under the whole budget
/// as a backstop. Errors carry no `fleet push: ` prefix; a request failure names its phase
/// (`request: …`), as a deadline expiry does (`timed out during collect …`). A collector's
/// own error (a host name that cannot be told, `fleet::collect_within`) goes out as it is,
/// and nothing is requested: there is no row to write it under. The kind is decided where
/// each error arose: the store's, a phase deadline's (`run_phase`), and -- the collector
/// answering with plain text -- its one named error, this machine's host name that
/// cannot be told, matched whole against `fleet::HOST_NAME_UNKNOWN` at this boundary
/// (the one constant the collector returns it by); every other collector error is
/// `Other`.
fn push_run(
    timeout_secs: u64,
    config: Config,
    collect: impl FnOnce(Duration) -> Result<crate::fleet::FleetSnapshot, String> + Send + 'static,
    refresh_sleep: bool,
) -> Result<(), PushError> {
    let snapshot_config = config.clone();
    let refresh_config = config;
    push_run_inner(
        timeout_secs,
        collect,
        move |began, budget| {
            if refresh_sleep {
                refresh_sleep_reading(&refresh_config, began, budget)
            } else {
                Ok(())
            }
        },
        move |snap, timeout| {
            static HTTP: UreqHttp = UreqHttp;
            Store {
                config: snapshot_config,
                http: &HTTP,
                timeout,
            }
            .push_typed(snap)
        },
    )
}

/// `push_run` with the snapshot write and the sleep refresh named, so a test can drive a
/// whole push -- and a failing refresh forcing nothing but one stderr line -- with neither
/// Turso nor Windows. A refresh failure is said on stderr and nowhere else: the snapshot
/// row is already written, so the push succeeded.
fn push_run_inner(
    timeout_secs: u64,
    collect: impl FnOnce(Duration) -> Result<crate::fleet::FleetSnapshot, String> + Send + 'static,
    refresh: impl FnOnce(Instant, Duration) -> Result<(), String>,
    write_snapshot: impl FnOnce(&crate::fleet::FleetSnapshot, Duration) -> Result<(), PushError>
        + Send
        + 'static,
) -> Result<(), PushError> {
    let budget = Duration::from_secs(timeout_secs.max(1));
    let began = Instant::now();
    let allowance = collect_allowance(budget);
    let snap = run_phase(
        "collect",
        budget,
        budget.saturating_sub(began.elapsed()),
        move || collect(allowance),
    )?
    .map_err(|e| {
        if e == crate::fleet::HOST_NAME_UNKNOWN {
            PushError {
                kind: FailKind::HostUnknown,
                http_status: None,
                text: e,
            }
        } else {
            PushError::other(e)
        }
    })?;
    let left = budget.saturating_sub(began.elapsed());
    run_phase("request", budget, left, move || {
        write_snapshot(&snap, left).map_err(|mut e| {
            e.text = format!("request: {}", e.text);
            e
        })
    })??;
    // The snapshot row is written; the sleep reading rides what time is left of this push's
    // own deadline, so it can never outlive it. Its failure is said on stderr and nowhere
    // else: the push succeeded.
    if let Err(e) = refresh(began, budget) {
        let _ = writeln!(
            std::io::stderr(),
            "fleet push: the Windows sleep timeouts cannot be recorded: {e}"
        );
    }
    Ok(())
}

/// Run `work` on a thread of its own, at most `budget` of it — as `fleet_tmux::within_deadline`
/// bounds a report: past the deadline the caller goes on without it and the thread is abandoned
/// rather than waited for. What the abandoned thread and anything it started then do depends
/// on who called: an explicit `fleet push` returns and its process exits, ending the thread
/// (a subprocess already in its own process group is not killed by that exit — collecting's
/// own caps are what kill those, before this backstop ever fires); `fleet ensure`, which
/// calls `push` in-process (`fleet_ensure`'s `push:` seam), does not exit, so the abandoned
/// thread keeps running until its own bound fires — `run_bounded`'s cap kills its child,
/// ureq's connect/read/write timeouts end its socket (`fleet_store`) — and only work with no
/// bound of its own can outlive the push that abandoned it there: a file read, and DNS
/// resolution, which ureq runs before applying any deadline and cannot interrupt (see
/// `fleet_store`).
/// `total` is the whole run's budget, the one the error states; the phase is named, always.
pub(crate) fn run_phase<T: Send + 'static>(
    phase: &'static str,
    total: Duration,
    budget: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, PushError> {
    let (done, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    match heard.recv_timeout(budget) {
        Ok(v) => Ok(v),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(PushError {
            kind: FailKind::TimedOut,
            http_status: None,
            text: format!("timed out during {phase} after {} s", total.as_secs()),
        }),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(PushError::other(format!(
            "{phase} failed: its thread stopped without answering"
        ))),
    }
}

/// Every machine's last row. `limit` tells the report stale limit in seconds; it is asked only
/// once the rows are there. `fleet pick` gives the default without reading the setting: it takes
/// a STALE row exactly as an IDLE one, so the limit changes nothing it says.
pub(crate) fn summaries(limit: fn() -> u64) -> Result<Vec<Summary>, String> {
    let config = config()?;
    let store = Store {
        config,
        http: &UreqHttp,
        timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
    };
    let now = crate::gate::unix_now();
    let rows = store.list().map_err(|e| format!("fleet: {e}"))?;
    let stale_secs = limit();
    Ok(rows
        .iter()
        .map(|r| summarize_with_report_stale(r, now, stale_secs))
        .collect())
}

/// The fleet's report stale limit in seconds, as `report_stale_min` states it: unset is the
/// default (`DEFAULT_REPORT_STALE_MIN` minutes). A value another writer left that is no positive
/// integer of minutes, or a table that cannot be read, costs one line on stderr and the default:
/// showing old reports as now is the fault this limit exists to prevent, and a listing that
/// fails outright would prevent nothing. This is not `CLAUDECAT_FLEET_STALE_MIN`, which only
/// `fleet pick` reads (there, a silent host is listed after the fresh ones).
pub(crate) fn report_stale_limit_secs() -> u64 {
    let default = crate::fleet_settings::DEFAULT_REPORT_STALE_MIN;
    match with_store("report stale", |s| {
        s.setting(crate::fleet_settings::REPORT_STALE_MIN)
    }) {
        Ok(Some(value)) => match crate::fleet_settings::parse_report_stale_min(&value) {
            Some(minutes) => minutes.saturating_mul(60),
            None => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fleet: the report_stale_min setting (`{}`) is not a positive integer of minutes; {default} is used",
                    printable(&value)
                );
                default * 60
            }
        },
        Ok(None) => default * 60,
        Err(e) => {
            let _ = writeln!(
                std::io::stderr(),
                "fleet: the report_stale_min setting cannot be read; {default} is used ({})",
                printable(&e)
            );
            default * 60
        }
    }
}

/// On stderr, after `prefix` (`fleet sessions`): the squads with two flagships or more and how
/// to mend them. Nothing when there is none.
fn warn_doubled(prefix: &str, doubled: &[Doubled]) {
    if !doubled.is_empty() {
        let _ = writeln!(
            std::io::stderr(),
            "{prefix}: warning: {}",
            doubled_flagships(doubled)
        );
    }
}

/// The squads of the sessions table, for the lines above the `fleet` table. A table that cannot
/// be read is said on stderr and is no reason to hide the hosts: no squads then.
fn fleet_squads() -> Vec<crate::fleet_sessions::Listed> {
    match with_store("squads", |s| s.squad_rows()) {
        Ok((rows, doubled)) => {
            warn_doubled("fleet", &doubled);
            rows
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "fleet: the squads cannot be read: {e}");
            Vec::new()
        }
    }
}

/// `rows` as `--json` writes them, with the supervisor's state in every row. The output stays
/// the array of hosts it always was -- wrapping it in an object would break every reader that
/// parses an array (the coordinator's included), so the state rides in each row instead of
/// the top level a wrapper would have given it.
fn fleet_json(rows: &[Summary], supervisor: &crate::fleet_afk::Supervisor, now: u64) -> String {
    let mut value = crate::fleet_sessions::shown_value(rows);
    if let Some(items) = value.as_array_mut() {
        for item in items {
            if let Some(object) = item.as_object_mut() {
                object.insert("supervisor".to_owned(), supervisor.json(now));
            }
        }
    }
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| "[]".into())
}

/// What the one added request of `fleet` was parsed into: the always-on hosts and
/// their sleep readings, and the wake-timer settings with the last wake records.
struct SleepWakeContext {
    hosts: Vec<String>,
    readings: Vec<crate::fleet_store::SleepReading>,
    wake_settings: Vec<(String, crate::fleet_wake_timer::WakeTimerSetting)>,
    wakes: Vec<crate::fleet_store::WakeRecord>,
}

/// The always-on list and the last sleep readings for `fleet`'s sleep line and `sleep`
/// fields, and the wake-timer settings with the last wake records for its scheduled-wake
/// line and `wake_timer` fields: one added Turso request (every query in one pipeline
/// call, `always_on_sleep_wake`), each table judged on its own result. A table that
/// cannot be read costs one line on stderr at most -- every problem named in that same
/// line -- and nothing else of `fleet` changes: either half stands without the other (a
/// wake table that cannot be read takes away no sleep line; a sleep table that cannot be
/// read takes away no wake line), and within a half both of its tables must have been
/// read, so what could not be told is claimed neither way, as before. A setting value
/// that cannot be read is named in that same one line and counts as not set. An unset or
/// empty always-on list claims nothing for the sleep line, and no wake-timer setting
/// means no wake line at all.
fn fleet_sleep_context() -> Option<SleepWakeContext> {
    let store = match open_store() {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(
                std::io::stderr(),
                "fleet: the always-on hosts' sleep settings cannot be read: {}",
                printable(&e)
            );
            return None;
        }
    };
    // No column check before the one request: a sleep or wake table made before its
    // new column(s) refuses its select whole, and `always_on_sleep_wake` then makes
    // sure of that table's columns and resends its select once (`fleet_settings`).
    let got = match store.always_on_sleep_wake() {
        Ok(got) => got,
        Err(e) => {
            let _ = writeln!(
                std::io::stderr(),
                "fleet: the always-on hosts' sleep settings cannot be read: {}",
                printable(&e)
            );
            return None;
        }
    };
    let crate::fleet_settings::SleepWake {
        always_on,
        sleep,
        wake_settings,
        wakes,
    } = got;
    let mut problems: Vec<String> = Vec::new();
    // the sleep half stands only where both its tables were read, as on main where the
    // whole request failed: no list or no readings, no sleep line and no `sleep` field
    let (hosts, readings) = match (always_on, sleep) {
        (Ok(Some(value)), Ok(readings)) => {
            let hosts = match crate::fleet_settings::parse_always_on(&value) {
                Ok(hosts) => hosts,
                Err(e) => {
                    problems.push(format!("the always-on hosts' sleep settings: {e}"));
                    Vec::new()
                }
            };
            (hosts, readings)
        }
        (Ok(None), Ok(readings)) => (Vec::new(), readings),
        (always_on, sleep) => {
            if let Err(e) = always_on {
                problems.push(format!("the always-on hosts' sleep settings: {e}"));
            }
            if let Err(e) = sleep {
                problems.push(format!("the hosts' sleep readings: {e}"));
            }
            (Vec::new(), Vec::new())
        }
    };
    // the wake half likewise: a settings table or a wake table unread, no wake line and
    // no `wake_timer` field, while the sleep half above stands on its own
    let (wake_settings_out, wakes_out) = match (wake_settings, wakes) {
        (Ok(stored), Ok(records)) => {
            let mut parsed = Vec::new();
            // the stored moment rides along for the patrol's missed-start judgement;
            // `fleet`'s own showing does not read it, as every other reader but that one
            for (key, value, _stored_at) in &stored {
                let Some(host) = key.strip_prefix("wake_timer:") else {
                    continue;
                };
                match crate::fleet_wake_timer::WakeTimerSetting::from_value(value) {
                    Ok(setting) => parsed.push((host.to_owned(), setting)),
                    Err(e) => problems.push(format!(
                        "the wake-timer setting of {}: {e}",
                        printable(host)
                    )),
                }
            }
            (parsed, records)
        }
        (wake_settings, wakes) => {
            if let Err(e) = wake_settings {
                problems.push(format!("the wake-timer settings: {e}"));
            }
            if let Err(e) = wakes {
                problems.push(format!("the last scheduled wakes: {e}"));
            }
            (Vec::new(), Vec::new())
        }
    };
    if !problems.is_empty() {
        let _ = writeln!(
            std::io::stderr(),
            "fleet: the sleep settings cannot be read: {}",
            printable(&problems.join("; "))
        );
    }
    Some(SleepWakeContext {
        hosts,
        readings,
        wake_settings: wake_settings_out,
        wakes: wakes_out,
    })
}

/// Every machine's latest snapshot: a table, or JSON. The JSON is the array of hosts it always
/// was, each row gaining a `supervisor` object; the squads are in the table's lines only, and
/// in `fleet sessions --json`. Above the table stands the supervisor line (`fleet_afk`); this
/// machine's failed-autopush note, while it stands, is the one line just above the table and
/// the `push_failed` field of its own row in the JSON. Where neither has a place for it -- the
/// list itself cannot be read, the text list is empty (no machine has pushed yet: the case
/// where every push has failed, which is what the note is for), or in JSON this machine has
/// no row (or its name cannot be told) for the field to ride on -- the line is said on
/// stderr instead, so stdout stays clean for `--json`; a list that cannot be read is the
/// usual companion of a failed push, and must not hide the note that says so.
pub fn show(json: bool) -> i32 {
    // Read before the list, so a list that fails -- unreachable database, refused token,
    // the usual reasons of a failed push -- cannot return before the note is read.
    let push_failed = read_push_failed();
    let mut rows = match summaries(report_stale_limit_secs) {
        Ok(r) if r.is_empty() => r,
        Ok(r) => with_asleep(with_nicks(r)),
        Err(e) => {
            if let Some(note) = &push_failed {
                let _ = writeln!(std::io::stderr(), "{}", note.line());
            }
            return fail(&e);
        }
    };
    // the sleep line (`fleet_view::sleep_line`) and the `sleep` field of an always-on host's
    // row ride on this one read; nothing is read for an empty fleet, which says its failure
    // as it always did
    let sleep_context = if rows.is_empty() {
        None
    } else {
        fleet_sleep_context()
    };
    if let Some(context) = &sleep_context {
        attach_sleep(&mut rows, &context.hosts, &context.readings);
        crate::fleet_wake_timer::attach_wake_timers(
            &mut rows,
            &context.wake_settings,
            &context.wakes,
        );
    }
    // This machine's failed-autopush note rides on its own row (`push_failed`, not written
    // where there is none) and, in the text table, also as the one line above the table.
    // Reading it never fails the table: no note, no line, no field.
    let mut attached = false;
    if let Some(note) = &push_failed {
        if let Some(me) = crate::host::resolve_host() {
            for row in &mut rows {
                if row.host == me {
                    row.push_failed = Some(note.clone());
                    attached = true;
                    break;
                }
            }
        }
    }
    if json {
        if let Some(note) = &push_failed {
            if !attached {
                let _ = writeln!(std::io::stderr(), "{}", note.line());
            }
        }
        let now = crate::gate::unix_now();
        let supervisor = crate::fleet_afk::read_at(now);
        println!("{}", fleet_json(&rows, &supervisor, now));
    } else if rows.is_empty() {
        // No table for the line to stand above, and no row for it to ride on: said on
        // stderr, as on the other paths where neither has a place for it.
        if let Some(note) = &push_failed {
            let _ = writeln!(std::io::stderr(), "{}", note.line());
        }
        return fail(
            "fleet: no machine has pushed yet; run `claudecat fleet push` on each machine",
        );
    } else {
        // the supervisor's state first, read once: AFK, present, or cannot be told
        let now = crate::gate::unix_now();
        println!("{}", crate::fleet_afk::read_at(now).line(now));
        // 5.1: who patrols, and how long ago each last did; nothing while no role is assigned,
        // and a table that cannot be read is no reason to hide this one
        match with_store("patrol", |s| s.list_patrol()) {
            Ok(roles) if !roles.is_empty() => {
                for line in crate::fleet_patrol::header_lines(&roles) {
                    println!("{line}");
                }
            }
            Ok(_) => {}
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fleet: the patrol roles cannot be read: {e}"
                );
            }
        }
        // one line per squad, after the patrol's; nothing while no row is in a squad
        let listed = fleet_squads();
        let groups = squads(&listed);
        for line in squad_lines(&groups) {
            println!("{line}");
        }
        // the always-on hosts that will sleep or cannot be told, just above the table;
        // nothing where no host qualifies, the list is not set, or it could not be read
        if let Some(context) = &sleep_context {
            let wake_hosts: Vec<String> = context
                .wake_settings
                .iter()
                .map(|(host, _)| host.clone())
                .collect();
            if let Some(line) = sleep_line(&context.hosts, &context.readings, &wake_hosts) {
                println!("{line}");
            }
            // the scheduled-wake line beside it, just above the table; nothing where no
            // host has a setting
            if let Some(line) = crate::fleet_wake_timer::wake_timer_line(
                &context.wake_settings,
                &context.wakes,
                now,
            ) {
                println!("{line}");
            }
        }
        if let Some(note) = &push_failed {
            println!("{}", note.line());
        }
        print!("{}", render_table(&rows));
        for line in crate::fleet_lease::warnings(&listed, &groups, |host| {
            rows.iter()
                .any(|r| r.host == host && r.state == State::Stale)
        }) {
            println!("{line}");
        }
    }
    0
}

/// `rows` with each host's nickname. Nicknames that cannot be read are said on stderr and are no
/// reason to hide the hosts: the rows then have none.
fn with_nicks(mut rows: Vec<Summary>) -> Vec<Summary> {
    match with_store("nick", |s| s.list_nicks()) {
        Ok((mut nicks, skipped)) => {
            for r in &mut rows {
                r.nick = nicks.remove(&r.host);
            }
            warn_skipped_nicks(&skipped);
        }
        Err(e) => {
            // with_store already led with `fleet nick: `
            let e = e.strip_prefix("fleet nick: ").unwrap_or(&e);
            let _ = writeln!(
                std::io::stderr(),
                "fleet: the nicknames cannot be read: {e}"
            );
        }
    }
    rows
}

/// `rows` with each host's expected-asleep mark. Marks that cannot be read are said on stderr
/// and are no reason to hide the hosts: the rows then have none, as `with_nicks`.
fn with_asleep(mut rows: Vec<Summary>) -> Vec<Summary> {
    match with_store("asleep", |s| s.list_asleep()) {
        Ok((marks, skipped)) => {
            for r in &mut rows {
                if let Some(note) = marks.get(&r.host) {
                    r.asleep_expected = true;
                    r.note = (!note.is_empty()).then(|| note.clone());
                }
            }
            warn_skipped_asleep(&skipped);
        }
        Err(e) => {
            // with_store already led with `fleet asleep: `
            let e = e.strip_prefix("fleet asleep: ").unwrap_or(&e);
            let _ = writeln!(
                std::io::stderr(),
                "fleet: the expected-asleep marks cannot be read: {e}"
            );
        }
    }
    rows
}

/// On stderr, one line per host whose expected-asleep row was left out, with the reason.
fn warn_skipped_asleep(skipped: &[(String, String)]) {
    for (host, reason) in skipped {
        let _ = writeln!(
            std::io::stderr(),
            "fleet: the expected-asleep mark of {} is not shown: {reason}",
            printable(host)
        );
    }
}

/// Every host marked expected asleep: a table, or JSON (`[{"host", "note"}]`, `note` null
/// where the mark has none).
pub fn asleep_cmd(json: bool) -> i32 {
    let (marks, skipped) = match with_store("asleep", |s| s.list_asleep()) {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    warn_skipped_asleep(&skipped);
    if json {
        let rows: Vec<_> = marks
            .iter()
            .map(|(host, note)| {
                serde_json::json!({
                    "host": host,
                    "note": if note.is_empty() { serde_json::Value::Null } else { serde_json::json!(note) },
                })
            })
            .collect();
        println!("{}", crate::fleet_sessions::shown_json(&rows));
    } else if marks.is_empty() {
        return fail(
            "fleet asleep: none marked; mark one with `claudecat fleet asleep set <host> [--note \"...\"]`",
        );
    } else {
        let mut cells = vec![vec!["HOST".to_owned(), "NOTE".to_owned()]];
        cells.extend(marks.iter().map(|(h, n)| {
            vec![
                printable(h),
                if n.is_empty() {
                    "-".to_owned()
                } else {
                    printable(n)
                },
            ]
        }));
        print!("{}", crate::fleet_view::align(&cells));
    }
    0
}

/// Mark a host expected asleep, with the note it was given (none where `--note` is absent or
/// blank at the edges).
pub fn asleep_set(host: &str, note: Option<&str>) -> i32 {
    let what = "asleep set";
    let note = note.unwrap_or("");
    let host = match crate::fleet_host_meta::check_note(note).and_then(|()| host_arg(host)) {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let note = note.trim();
    if let Err(e) = with_store(what, |s| s.set_asleep(&host, note, &now())) {
        return fail(&e);
    }
    if note.is_empty() {
        println!("saved: {host} asleep_expected=true");
    } else {
        println!(
            "saved: {host} asleep_expected=true note={}",
            printable(note)
        );
    }
    0
}

/// Take a host's expected-asleep mark away.
pub fn asleep_rm(host: &str) -> i32 {
    let what = "asleep rm";
    let host = match host_arg(host) {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    match with_store(what, |s| s.remove_asleep(&host)) {
        Ok(true) => {
            println!("removed: {host}");
            0
        }
        Ok(false) => fail(&format!(
            "fleet {what}: {host} is not marked expected asleep"
        )),
        Err(e) => fail(&e),
    }
}

/// On stderr, one line per host whose nickname row was left out, with the reason.
fn warn_skipped_nicks(skipped: &[(String, String)]) {
    for (host, reason) in skipped {
        let _ = writeln!(
            std::io::stderr(),
            "fleet: the nickname of {} is not shown: {reason}",
            printable(host)
        );
    }
}

/// Every host's nickname: a table, or JSON (`[{"host", "nick"}]`).
pub fn nick_cmd(json: bool) -> i32 {
    let (nicks, skipped) = match with_store("nick", |s| s.list_nicks()) {
        Ok(n) => n,
        Err(e) => return fail(&e),
    };
    warn_skipped_nicks(&skipped);
    if json {
        let rows: Vec<_> = nicks
            .iter()
            .map(|(host, nick)| serde_json::json!({"host": host, "nick": nick}))
            .collect();
        println!("{}", crate::fleet_sessions::shown_json(&rows));
    } else if nicks.is_empty() {
        return fail(
            "fleet nick: none recorded; add one with `claudecat fleet nick set <host> <nick>`",
        );
    } else {
        let mut cells = vec![vec!["HOST".to_owned(), "NICK".to_owned()]];
        cells.extend(nicks.iter().map(|(h, n)| vec![printable(h), printable(n)]));
        print!("{}", crate::fleet_view::align(&cells));
    }
    0
}

/// Give a host a nickname.
pub fn nick_set(host: &str, nick: &str) -> i32 {
    let what = "nick set";
    let host = match crate::fleet_nicks::check_nick(nick).and_then(|()| host_arg(host)) {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    if let Err(e) = with_store(what, |s| s.set_nick(&host, nick, &now())) {
        return fail(&e);
    }
    println!("saved: {host} nick={nick}");
    0
}

/// Take a host's nickname away.
pub fn nick_rm(host: &str) -> i32 {
    let what = "nick rm";
    let host = match host_arg(host) {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    match with_store(what, |s| s.remove_nick(&host)) {
        Ok(true) => {
            println!("removed: {host}");
            0
        }
        Ok(false) => fail(&format!("fleet {what}: {host} has no nickname")),
        Err(e) => fail(&e),
    }
}

/// `fleet patrol notify`: who is told how every boot ensure went, or `-` where nobody is set. A
/// value another writer left that is no `aib:<board>:<to>` is shown escaped and said to be none.
pub fn patrol_notify_show(json: bool) -> i32 {
    let what = "patrol notify";
    let key = crate::fleet_settings::PATROL_NOTIFY;
    let value = match with_store(what, |s| s.setting(key)) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    if let Some(Err(e)) = value.as_deref().map(crate::fleet_sessions::parse_notify) {
        let _ = writeln!(
            std::io::stderr(),
            "fleet {what}: the value set is not used: {e}"
        );
    }
    if json {
        let shown = crate::fleet_sessions::shown_value(&serde_json::json!({ key: value }));
        println!("{shown}");
    } else {
        println!(
            "{}",
            value.as_deref().map_or_else(|| "-".to_owned(), printable)
        );
    }
    0
}

pub fn patrol_notify_set(target: &str) -> i32 {
    let what = "patrol notify set";
    if let Err(e) = crate::fleet_sessions::parse_notify(target) {
        return fail(&format!("fleet {what}: {e}"));
    }
    let key = crate::fleet_settings::PATROL_NOTIFY;
    if let Err(e) = with_store(what, |s| s.set_setting(key, target, &now())) {
        return fail(&e);
    }
    println!("saved: patrol notify={target}");
    0
}

pub fn patrol_notify_rm() -> i32 {
    let what = "patrol notify rm";
    match with_store(what, |s| {
        s.remove_setting(crate::fleet_settings::PATROL_NOTIFY)
    }) {
        Ok(true) => {
            println!("removed: patrol notify");
            0
        }
        Ok(false) => fail(&format!("fleet {what}: it is not set")),
        Err(e) => fail(&e),
    }
}

/// `fleet patrol always-on`: the hosts expected to stay up, one per line, or `-` where the
/// list is not set (nothing claimed). A value another writer left unreadable is not shown
/// at all -- text says `-`, JSON an empty list -- and stderr says it is not used.
pub fn patrol_always_on_show(json: bool) -> i32 {
    let what = "patrol always-on";
    let key = crate::fleet_settings::ALWAYS_ON;
    let value = match with_store(what, |s| s.setting(key)) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let hosts = match &value {
        None => Vec::new(),
        Some(v) => match crate::fleet_settings::parse_always_on(v) {
            Ok(h) => h,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fleet {what}: the value set is not used: {e}"
                );
                Vec::new()
            }
        },
    };
    if json {
        let shown = if value.is_none() {
            serde_json::json!({key: serde_json::Value::Null})
        } else {
            serde_json::json!({key: hosts})
        };
        println!("{}", crate::fleet_sessions::shown_value(&shown));
    } else if hosts.is_empty() {
        println!("-");
    } else {
        for host in &hosts {
            println!("{}", printable(host));
        }
    }
    0
}

/// Set the whole list of always-on hosts, replacing the one there was. `.` is this machine;
/// a host named twice is kept once.
pub fn patrol_always_on_set(given: &[String]) -> i32 {
    let what = "patrol always-on set";
    let mut hosts: Vec<String> = Vec::new();
    for host in given {
        match host_arg(host) {
            Ok(h) => {
                if !hosts.contains(&h) {
                    hosts.push(h);
                }
            }
            Err(e) => return fail(&format!("fleet {what}: {e}")),
        }
    }
    if hosts.is_empty() {
        return fail(&format!("fleet {what}: no host is given"));
    }
    let value = crate::fleet_settings::always_on_value(&hosts);
    if let Err(e) = with_store(what, |s| {
        s.set_setting(crate::fleet_settings::ALWAYS_ON, &value, &now())
    }) {
        return fail(&e);
    }
    println!("saved: patrol always_on={}", hosts.join(","));
    0
}

/// Take the list of always-on hosts away: afterwards nothing is claimed.
pub fn patrol_always_on_rm() -> i32 {
    let what = "patrol always-on rm";
    match with_store(what, |s| s.remove_setting(crate::fleet_settings::ALWAYS_ON)) {
        Ok(true) => {
            println!("removed: patrol always_on");
            0
        }
        Ok(false) => fail(&format!("fleet {what}: it is not set")),
        Err(e) => fail(&e),
    }
}

/// `fleet report-stale-min`: the stale limit in effect, in minutes — the value set, or the
/// default where none is. A value another writer left that is no positive integer costs one
/// line on stderr and the default is shown, as every other reader of the setting does.
pub fn report_stale_show(json: bool) -> i32 {
    let what = "report-stale-min";
    let key = crate::fleet_settings::REPORT_STALE_MIN;
    let value = match with_store(what, |s| s.setting(key)) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let default = crate::fleet_settings::DEFAULT_REPORT_STALE_MIN;
    let minutes = match value.as_deref() {
        None => default,
        Some(v) => match crate::fleet_settings::parse_report_stale_min(v) {
            Some(m) => m,
            None => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fleet {what}: the value set (`{}`) is not a positive integer of minutes; {default} is used",
                    printable(v)
                );
                default
            }
        },
    };
    if json {
        let shown = crate::fleet_sessions::shown_value(&serde_json::json!({ key: minutes }));
        println!("{shown}");
    } else {
        println!("{minutes}");
    }
    0
}

pub fn report_stale_set(minutes: &str) -> i32 {
    let what = "report-stale-min set";
    let Some(minutes) = crate::fleet_settings::parse_report_stale_min(minutes) else {
        return fail(&format!(
            "fleet {what}: minutes must be a positive integer, got `{}`",
            printable(minutes)
        ));
    };
    let key = crate::fleet_settings::REPORT_STALE_MIN;
    if let Err(e) = with_store(what, |s| s.set_setting(key, &minutes.to_string(), &now())) {
        return fail(&e);
    }
    println!("saved: report_stale_min={minutes}");
    0
}

pub fn report_stale_rm() -> i32 {
    let what = "report-stale-min rm";
    match with_store(what, |s| {
        s.remove_setting(crate::fleet_settings::REPORT_STALE_MIN)
    }) {
        Ok(true) => {
            println!("removed: report_stale_min");
            0
        }
        Ok(false) => fail(&format!("fleet {what}: it is not set")),
        Err(e) => fail(&e),
    }
}

/// What `fleet pick` is to find room for, and the notice `--kind` earns when it is given. `--kind`
/// sets the needs of its runs where `--need-mb` and `--need-load` say nothing; where they do, theirs
/// are the needs.
fn need_of(
    kind: Option<Pool>,
    need_mb: Option<u64>,
    need_load: Option<f64>,
) -> (Need, Option<String>) {
    let (default_mb, default_load) = kind.map_or((0, 0.0), |kind| {
        let need = kind.need();
        (need.mb, need.load)
    });
    let need = Need {
        mb: need_mb.unwrap_or(default_mb),
        load: need_load.unwrap_or(default_load),
    };
    // One line on stderr, naming the flags that replace it; stdout stays the list or the JSON. It
    // names the needs in effect -- the flags' own values where they were given -- so that a reader
    // who follows it asks for the same thing, not for the kind's defaults.
    let notice = kind.map(|_| {
        format!(
            "fleet pick: --kind is deprecated and will be removed in the next version; use --need-mb {} --need-load {} instead",
            need.mb, need.load
        )
    });
    (need, notice)
}

/// Hosts ordered by fitness for a new job; exit 1 when none is fit, exit 2 when
/// `CLAUDECAT_FLEET_STALE_MIN` is not a positive integer.
pub fn pick_cmd(
    kind: Option<Pool>,
    need_mb: Option<u64>,
    need_load: Option<f64>,
    routable: bool,
    fresh: bool,
    filters: (Vec<String>, Vec<String>),
    json: bool,
) -> i32 {
    let (checkouts, caps) = filters;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let checkouts = match checkouts
        .iter()
        .map(|d| normalize_checkout(d, home.as_deref()))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "fleet pick: {e}");
            return 2;
        }
    };
    if let Err(e) = crate::fleet_sessions::check_caps(&caps) {
        let _ = writeln!(std::io::stderr(), "fleet pick: {e}");
        return 2;
    }
    // The stale limit first, as an argument error is read before anything is: one line naming
    // the variable and the value.
    let stale = match stale_secs(std::env::var("CLAUDECAT_FLEET_STALE_MIN").ok().as_deref()) {
        Ok(secs) => secs,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "fleet pick: {e}");
            return 2;
        }
    };
    let (need, notice) = need_of(kind, need_mb, need_load);
    if let Some(notice) = notice {
        let _ = writeln!(std::io::stderr(), "{notice}");
    }
    let rows = match summaries(|| crate::fleet_settings::DEFAULT_REPORT_STALE_MIN * 60) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    // Which hosts can be reached: this machine needs no row, the rest as `fleet hosts` tells
    // them. A table that cannot be read tells no route -- never a guess of `no-route` -- and
    // `--routable`, which could not be honoured then, is an error.
    let mut host_caps = std::collections::HashMap::new();
    let routes = match open_store().and_then(|s| s.list_hosts()) {
        Ok(listed) => {
            for row in &listed {
                if let Some(row) = row.row() {
                    host_caps.insert(row.host, row.caps);
                }
            }
            Routes::known(
                crate::host::resolve_host(),
                listed
                    .iter()
                    .filter(|h| h.row().is_some())
                    .map(|h| h.host.clone()),
            )
        }
        Err(e) => {
            if !caps.is_empty() {
                return fail(&format!(
                    "fleet pick: --cap cannot be honoured: hosts table cannot be read: {e}"
                ));
            }
            if routable {
                return fail(&format!(
                    "fleet pick: --routable cannot be honoured: which hosts can be reached cannot be told: {e}"
                ));
            }
            let _ = writeln!(
                std::io::stderr(),
                "fleet pick: warning: which hosts can be reached cannot be told: {e}"
            );
            Routes::untold()
        }
    };
    let fit = pick(
        &rows,
        &PickAsk {
            checkouts,
            caps,
            host_caps,
            need,
            stale_secs: stale,
            routes,
            routable_only: routable,
            fresh_only: fresh,
        },
    );
    if fit.is_empty() {
        return fail(
            "fleet pick: no eligible host (every host is unknown, blocked, or has less memory or load headroom than asked for)",
        );
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&fit).unwrap_or_else(|_| "[]".into())
        );
    } else {
        for p in &fit {
            // The age after the figures it is the age of, then the two marks a coordinator
            // should know before dispatching.
            let mut line = format!(
                "{} load_headroom={:.2} mem_headroom_mb={} load={:.2}/{:.2} age={}",
                p.host,
                p.load_headroom,
                p.mem_headroom_mb,
                p.load_1m,
                p.max_load,
                format_age(p.age_secs)
            );
            if p.stale {
                line.push_str(" stale");
            }
            if p.no_route() {
                line.push_str(" no-route");
            }
            println!("{line}");
        }
    }
    0
}

/// A store for an explicit `fleet` command, with the default timeout.
pub(crate) fn open_store() -> Result<Store<'static, UreqHttp>, String> {
    Ok(Store {
        config: config()?,
        http: &UreqHttp,
        timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
    })
}

/// Run `f` against Turso. A config problem prints as it is (the NO_CONFIG message); a failing
/// statement prints as `fleet <what>: ...`.
pub(crate) fn with_store<T>(
    what: &str,
    f: impl FnOnce(&Store<'static, UreqHttp>) -> Result<T, String>,
) -> Result<T, String> {
    let store = open_store()?;
    f(&store).map_err(|e| format!("fleet {what}: {e}"))
}

/// The host a command names: `.` is this machine, anything else is stored as given.
pub(crate) fn host_arg(host: &str) -> Result<String, String> {
    if host == "." {
        crate::host::resolve_host()
            .ok_or_else(|| "cannot determine this machine's host name for `.`".to_owned())
    } else {
        check_key("host", host).map(|()| host.to_owned())
    }
}

/// `updated_at`, the same clock `fleet push` stamps `collected_at` with.
pub(crate) fn now() -> String {
    crate::fleet::rfc3339_utc(crate::gate::unix_now())
}

/// This machine's home directory: where `~` in a row leads, and where its allowlist is.
pub(crate) fn home() -> Result<String, String> {
    std::env::var("HOME")
        .ok()
        .filter(|h| h.starts_with('/'))
        .ok_or_else(|| "fleet: HOME is not set to an absolute path".to_owned())
}

/// This machine's allowlist (4.6). A file that is malformed, or that someone else could have
/// written, is an error: nothing is then checked against the defaults.
pub(crate) fn allow(home: &str) -> Result<Allow, String> {
    // SAFETY: `geteuid` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    load_allow(&allow_path(home), uid)
}

/// Every desired session, or only one host's, or one squad's: a table, or JSON, in squad order.
/// Every row is checked again against this machine's allowlist; one that fails is listed as
/// `invalid` with the reason. Each row is joined with its host's latest snapshot
/// (`claudecat_fleet`, the same read `fleet` uses), so the actual process state of the session
/// stands next to the desired one; the claudes the snapshots told of beyond the desired list
/// are appended as extra lines, and obey `--host` while `--squad` leaves them out.
/// The table has the columns a person reads first; with `wide`, all of them.
pub fn sessions_cmd(host: Option<String>, squad: Option<String>, wide: bool, json: bool) -> i32 {
    let what = "sessions";
    let host = match host.map(|h| host_arg(&h)).transpose() {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let context = home().and_then(|h| allow(&h).map(|a| (a, h)));
    let (allow, home) = match context {
        Ok(x) => x,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let me = crate::host::resolve_host();
    let (mut rows, old_table, doubled) = match with_store(what, |s| {
        s.list_sessions(host.as_deref(), &allow, &home, me.as_deref())
    }) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    warn_doubled(&format!("fleet {what}"), &doubled);
    if let Some(squad) = &squad {
        rows.retain(|r| r.squad.as_ref() == Some(squad));
    }
    if old_table {
        let _ = writeln!(
            std::io::stderr(),
            "fleet sessions: the old table `{OLD_SESSIONS_TABLE}` is still there; it is neither read nor written -- drop it once you have checked its rows"
        );
    }
    // each host's latest snapshot, the same read `fleet` uses: what actually runs where the
    // rows ask for it. A table that cannot be read costs the actual columns and one line on
    // stderr, never the listing.
    let snapshots = match with_store(what, |s| s.list()) {
        Ok(rows) => Some(rows),
        Err(e) => {
            let _ = writeln!(
                std::io::stderr(),
                "fleet sessions: the snapshots cannot be read ({e}); what actually runs is not shown"
            );
            None
        }
    };
    let now = crate::gate::unix_now();
    let stale_secs = report_stale_limit_secs();
    let (mut lines, mut undesired) = sessions_lines(&rows, snapshots.as_deref(), now, stale_secs);
    // the claudes beyond the desired list obey --host; a squad is a thing of rows, and they are
    // none of any squad's
    if squad.is_none() {
        if let Some(host) = &host {
            undesired.retain(|l| &l.host == host);
        }
        lines.extend(undesired);
    }
    // a tests' fake /proc where one is named, as for `gate` and `fleet push`
    let procs = crate::fleet_proc::ProcFs {
        root: std::env::var_os("CLAUDECAT_PROC_ROOT")
            .map_or_else(|| PathBuf::from("/proc"), PathBuf::from),
        // SAFETY: `geteuid` has no preconditions.
        uid: unsafe { libc::geteuid() },
    };
    note_aib(&mut lines, &home, me.as_deref(), &|pid, pid_start| {
        procs.claude_aib_name(pid, pid_start)
    });
    // no group hint here: it is said once, when the row is saved (`sessions_set`), not on
    // every listing of a row that has none
    // the supervisor's state, read once: a line above the table, or a `supervisor` object in
    // each row of the JSON (which stays the array it always was, like `fleet --json`)
    let supervisor = crate::fleet_afk::read_at(now);
    if json {
        println!(
            "{}",
            crate::fleet_sessions::render_sessions_json_with_supervisor(
                &lines,
                &supervisor.json(now)
            )
        );
    } else if lines.is_empty() {
        println!("{}", supervisor.line(now));
        let _ = writeln!(
            std::io::stderr(),
            "fleet sessions: none recorded; add one with `claudecat fleet sessions set <host> <session> --dir D --name N`"
        );
    } else {
        println!("{}", supervisor.line(now));
        let table = if wide {
            render_sessions_table
        } else {
            render_sessions_short
        };
        print!("{}", table(&lines, now));
        for line in &lines {
            if line.actual.as_ref().and_then(|a| a.program.as_deref()) == Some("codex")
                && line.row.is_some()
                && crate::fleet_inbox::safe_name(&line.session)
            {
                println!("  {}/{} Codex：在該主機核對收件名與待讀信 → claudecat fleet inbox --session {}",printable(&line.host),line.session,line.session);
            }
        }
    }
    0
}

/// What `fleet sessions set` was given. `filter` and `squad_filter` are the `--host` and
/// `--squad` of the listing, which have no meaning with `set`.
pub struct SessionSet {
    pub filter: Option<String>,
    pub squad_filter: Option<String>,
    pub host: String,
    pub session: String,
    pub dir: String,
    pub name: String,
    pub window: Option<String>,
    pub start: Start,
    pub launcher: String,
    pub args: Vec<String>,
    /// The `--env KEY=VALUE` values as given; the row's env once they are parsed.
    pub env: Vec<String>,
    /// The line typed to wake the session; `None` is the default one.
    pub nudge: Option<String>,
    /// `aib:<board>:<to>`; `None` is the log only.
    pub notify: Option<String>,
    /// `aib:<board>:<to>`; `None` is no board wake.
    pub wake_on: Option<String>,
    /// The repo group; `None` is none.
    pub group: Option<String>,
    /// The further aib names, in the order given.
    pub aib_aliases: Vec<String>,
    pub disable: bool,
    /// The squad, already held to its rule; `None` puts the row in none.
    pub squad: Option<String>,
    /// The row is its squad's flagship: given only with `squad`.
    pub flagship: bool,
}

/// Create or replace one desired session. The row is replaced whole, so a session disabled with
/// `--disable` is enabled again by a later `set` without it, and one given env is left with
/// none by a `set` without `--env` (and likewise without `--nudge`, `--notify`, `--wake-on`,
/// `--group` and `--aib-alias`). The row is held to the rules of 3.1, not to this machine's
/// allowlist: the machine that runs it holds it to its own when it reads the row. The squad
/// goes with the row: a `set` without `--squad` leaves it in none. A squad has one flagship at
/// most: a row is not made one while another row is.
pub fn sessions_set(given: SessionSet) -> i32 {
    let what = "sessions set";
    if given.filter.is_some() {
        return fail(
            "fleet sessions set: --host only narrows the list; it cannot be given with `set` (the host is `set`'s first argument)",
        );
    }
    if given.squad_filter.is_some() {
        return fail(
            "fleet sessions set: --squad only narrows the list when it comes before `set`; to put the row in a squad give it after `set`",
        );
    }
    let membership = Membership {
        flagship: given.flagship && given.squad.is_some(),
        squad: given.squad.clone(),
    };
    let valid = host_arg(&given.host).and_then(|h| {
        let row = SessionRow {
            host: h,
            session: given.session,
            window: given.window,
            dir: given.dir,
            name: given.name,
            start: given.start,
            launcher: given.launcher,
            args: given.args,
            env: parse_env(&given.env)?,
            nudge: given.nudge,
            notify: given.notify,
            wake_on: given.wake_on,
            group: given.group,
            aib_aliases: given.aib_aliases,
            enabled: !given.disable,
            updated_at: now(),
            squad: given.squad,
        };
        check_row(&row).map(|()| row)
    });
    let row = match valid {
        Ok(r) => r,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let home = match home() {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    match with_store(what, |s| s.dir_in_use(&row, &home)) {
        Ok(None) => {}
        Ok(Some(other)) => {
            return fail(&format!(
                "fleet {what}: dir `{}` on host {} is already session `{other}`'s directory (one row per host and directory)",
                row.dir, row.host
            ))
        }
        Err(e) => return fail(&e),
    }
    // The check before the write is for the message; the index holds the rule. When another
    // machine made a flagship between the two, the write is refused and the check run again.
    // While a squad has two flagships there is no index: no row is made a flagship then.
    let flagship_there = || match &membership.squad {
        Some(squad) if membership.flagship => {
            with_store(what, |s| s.flagship_of(squad, &row.host, &row.session)).map(
                |(found, doubled)| {
                    if !doubled.is_empty() {
                        return Some(format!("fleet {what}: {}", doubled_flagships(&doubled)));
                    }
                    found.map(|(host, session)| flagship_taken(what, squad, &host, &session))
                },
            )
        }
        _ => Ok(None),
    };
    match flagship_there() {
        Ok(None) => {}
        Ok(Some(taken)) => return fail(&taken),
        Err(e) => return fail(&e),
    }
    match with_store(what, |s| s.upsert_session(&row, &membership)) {
        Ok(doubled) => warn_doubled(&format!("fleet {what}"), &doubled),
        Err(e) => {
            if e.contains(UNIQUE_FAILED) {
                if let Ok(Some(taken)) = flagship_there() {
                    return fail(&taken);
                }
            }
            return fail(&e);
        }
    }
    // 3.1: a host no machine has pushed under is probably a misspelt name. The row is saved:
    // the machine may simply not be up yet.
    if let Ok(pushes) = with_store(what, |s| s.list()) {
        if !pushes.iter().any(|p| p.host == row.host) {
            let _ = writeln!(
                std::io::stderr(),
                "fleet {what}: warning: no machine has pushed under host `{}`; it must be that machine's own name",
                row.host
            );
        }
    }
    // a group is never guessed from the session's name: said once, here where the row is
    // saved without one, not on every listing
    if row.group.is_none() {
        let _ = writeln!(
            std::io::stderr(),
            "fleet sessions set: {}/{} has no group; give one with `claudecat fleet sessions set … --group <name>` (`set` replaces the whole row)",
            printable(&row.host),
            printable(&row.session)
        );
    }
    let window = row
        .window
        .as_deref()
        .map(|w| format!(" window={w}"))
        .unwrap_or_default();
    let squad = membership
        .squad
        .as_deref()
        .map(|squad| format!(" squad={squad} flagship={}", u8::from(membership.flagship)))
        .unwrap_or_default();
    // only what was given: a row with the default nudge, no notify, no wake_on, no group and no
    // alias is told as it always was
    let wake = format!(
        "{}{}{}{}{}",
        row.nudge
            .as_deref()
            .map(|n| format!(" nudge='{}'", printable(n)))
            .unwrap_or_default(),
        row.notify
            .as_deref()
            .map(|n| format!(" notify={}", printable(n)))
            .unwrap_or_default(),
        row.wake_on
            .as_deref()
            .map(|w| format!(" wake_on={}", printable(w)))
            .unwrap_or_default(),
        row.group
            .as_deref()
            .map(|g| format!(" group={g}"))
            .unwrap_or_default(),
        if row.aib_aliases.is_empty() {
            String::new()
        } else {
            format!(" aib_aliases={}", row.aib_aliases.join(","))
        }
    );
    println!(
        "saved: {} {}{window} start={} dir='{}' name='{}' launcher={} args={} env={} enabled={}{wake}{squad}",
        row.host,
        row.session,
        row.start.as_str(),
        row.dir,
        row.name,
        row.launcher,
        serde_json::to_string(&row.args).unwrap_or_else(|_| "[]".into()),
        serde_json::to_string(&crate::fleet_sessions::shown_env(&row.env))
            .unwrap_or_else(|_| "{}".into()),
        u8::from(row.enabled)
    );
    0
}

/// Why `set` refuses a second flagship of `squad`: the one it has, and what to do first.
pub(crate) fn flagship_taken(what: &str, squad: &str, host: &str, session: &str) -> String {
    let (host, session) = (printable(host), printable(session));
    format!(
        "fleet {what}: squad {squad} already has a flagship: {host}/{session}; make that row a member first (`claudecat fleet sessions set {host} {session} … --squad {squad}` without --flagship), then set this one"
    )
}

/// The `--host` and `--squad` of the listing, given before `rm` or `restart`: each only narrows
/// the listing, so each is refused before anything is read, sent or typed — the refusal `set`
/// makes (`sessions_set`), said for the subcommand it was given to.
pub(crate) fn refuse_session_filters(
    sub: &str,
    filter: Option<&str>,
    squad_filter: Option<&str>,
) -> Option<i32> {
    if filter.is_some() {
        return Some(fail(&format!(
            "fleet sessions {sub}: --host only narrows the list; it cannot be given with `{sub}` (the host is `{sub}`'s first argument)"
        )));
    }
    if squad_filter.is_some() {
        return Some(fail(&format!(
            "fleet sessions {sub}: --squad only narrows the list; it cannot be given with `{sub}` (a squad is put on the row with `set`)"
        )));
    }
    None
}

/// Delete one desired session. That stops future automatic starts only: a tmux session that is
/// running now keeps running. The key is taken as given, so a row that breaks a rule can go.
pub fn sessions_rm(
    filter: Option<&str>,
    squad_filter: Option<&str>,
    host: &str,
    session: &str,
) -> i32 {
    let what = "sessions rm";
    if let Some(code) = refuse_session_filters("rm", filter, squad_filter) {
        return code;
    }
    let host = match check_key("SESSION", session).and_then(|()| host_arg(host)) {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    match with_store(what, |s| s.remove_session(&host, session)) {
        Ok(true) => {
            println!("removed: {host} {session} (no future automatic start; a running session is not stopped)");
            0
        }
        Ok(false) => fail(&format!(
            "fleet {what}: no session {session} on host {host}"
        )),
        Err(e) => fail(&e),
    }
}

/// Restart one desired session on this machine: exit its idle claude (`/exit`) and let the
/// ordinary ensure path start it again under the row as it stands now (a changed env, args
/// or name). This machine only — `.` or this machine's own name; another host is refused
/// here, naming the machine to run it on. A busy claude or one with a dialog waiting is
/// refused under the ensure lock, with nothing typed (`fleet_ensure::restart_before_ensure`).
pub fn sessions_restart(
    filter: Option<&str>,
    squad_filter: Option<&str>,
    host: &str,
    session: &str,
) -> i32 {
    let what = "sessions restart";
    if let Some(code) = refuse_session_filters("restart", filter, squad_filter) {
        return code;
    }
    let host = match check_key("SESSION", session).and_then(|()| host_arg(host)) {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    crate::fleet_ensure::restart_cmd(host, session.to_owned())
}

/// Every known host and how it is reached: a table, or JSON.
pub fn hosts_cmd(json: bool) -> i32 {
    let rows = match with_store("hosts", |s| s.list_hosts()) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    if json {
        println!("{}", render_hosts_json(&rows));
    } else if rows.is_empty() {
        return fail(
            "fleet hosts: none recorded; add one with `claudecat fleet hosts set <host> user@addr[:port]`",
        );
    } else {
        print!("{}", render_hosts_table(&rows));
    }
    0
}

pub fn cort_rollout(action: crate::fleet_cort::Rollout) -> i32 {
    if !action.valid() {
        return fail("expected lowercase full commit and skill SHA256");
    }
    if let Some(dir) = &action.apply {
        return action.install(dir);
    }
    let rows = match summaries(report_stale_limit_secs) {
        Ok(rows) => with_asleep(rows),
        Err(e) => return fail(&e),
    };
    println!("target={} skill={}", action.target, action.skill);
    let mut incomplete = rows.is_empty();
    for row in rows {
        let c = row.tools.as_ref().and_then(|t| t.cort.as_ref());
        let status = action.status(
            c,
            matches!(row.state, State::Stale | State::Idle),
            row.asleep_expected,
        );
        println!("{} {}", row.host, status);
        incomplete |= !status.starts_with("Verified ") && status != "pending-asleep";
    }
    i32::from(incomplete)
}

/// Whether one shown row makes `fleet tools` exit nonzero: the host is stale past the report
/// limit, or its tools are all unknown -- a row that told no tools at all, or one where no
/// tool's version was told (absent, untold and probe-failed all count alike here: nothing of
/// the tools is known). An expected-asleep host is exempt from both -- asleep is itself the
/// reason there is no fresh row, and its AGE carries the marking -- but only while the whole
/// fleet is shown (`filtered` false): a host named with `--host` is answered for as asked,
/// asleep or not, so it stays red on either count.
fn tools_row_is_red(row: &Summary, filtered: bool) -> bool {
    if !filtered && row.asleep_expected {
        return false;
    }
    let stale_red = row.state == State::Stale && (filtered || !row.asleep_expected);
    let all_unknown = match &row.tools {
        None => true,
        Some(tools) => {
            let told = |info: &Option<crate::fleet_tools::ToolInfo>| {
                info.as_ref()
                    .and_then(|info| info.version.as_deref())
                    .is_some()
            };
            tools.cort.as_ref().is_none_or(|c| c.version.is_none())
                && !told(&tools.codex)
                && !told(&tools.turso)
                && !told(&tools.wrangler)
                && !matches!(&tools.agy, Some(Some(info)) if info.version.is_some())
        }
    };
    stale_red || all_unknown
}

/// Show `rows` as the tools table or JSON, then the exit code: 1 where any shown row is red
/// (`tools_row_is_red`), else 0. The showing is the same either way; only the code differs.
/// `filtered` is whether one host was named (`--host`, `.` included): it lifts the
/// expected-asleep exemption described there.
fn show_tools(rows: &[Summary], json: bool, filtered: bool) -> i32 {
    if json {
        let now = crate::gate::unix_now();
        let rendered: Vec<_> = rows
            .iter()
            .map(|row| {
                let mut value = serde_json::json!(row);
                use crate::fleet_wrangler::LoginNote;
                match crate::fleet_wrangler::expiry(row.tools.as_ref(), now) {
                    Some(LoginNote::Attention(note)) => value["wrangler_attention"] = note.into(),
                    Some(LoginNote::Unverified(note)) => value["wrangler_unverified"] = note.into(),
                    None => {}
                }
                value
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rendered).unwrap_or_else(|_| "[]".into())
        );
    } else {
        print!("{}", render_tools_table(rows));
    }
    if rows.iter().any(|row| {
        tools_row_is_red(row, filtered)
            || row
                .ssh_check
                .as_ref()
                .is_some_and(crate::fleet_tools::SshCheck::is_red)
    }) {
        1
    } else {
        0
    }
}

/// Every machine's codex, turso, wrangler and agy versions and login states (agy's login is
/// never probed), or only one host's: a table, or JSON.
///
/// `--host .` collects this machine now -- the same collect `fleet push` runs
/// (`fleet::collect_within`, under push's own deadline), summarized as a pushed row is -- so it
/// answers though this machine has never pushed, and needs no Turso config for the reading.
/// Any other host is read from the last row it pushed; a host that has not pushed, or no
/// machine at all, is exit 1 with the remedy, as `hosts` answers an empty store.
///
/// Exit 1 also where a shown host is red (see `tools_row_is_red`): stale, or its tools all
/// unknown -- except that an expected-asleep host counts neither way while the whole fleet is
/// shown, and counts both ways once it is named with `--host`. The table/JSON prints either way.
///
/// `--check-ssh` asks one more thing of the one host named with `--host` (`.` included): can
/// it be reached and its tools run over a non-interactive ssh, the dispatch a coordinator
/// would make? It is refused without `--host` -- given, it makes exactly one ssh to that host;
/// not given, this command makes none, as it never did. The host's address is read from the
/// hosts table, the same row the patrol reaches it by; a host with no usable row there is an
/// error naming the host, never a guessed address. The answer rides in the row's `ssh_check`
/// (beside `tools`, never over it), and `unreachable`/`timeout`, or any tool `missing` or
/// `failed` over ssh, is red on top of the rules above.
pub fn tools_cmd(host: Option<String>, json: bool, check_ssh: bool) -> i32 {
    let is_local = matches!(host.as_deref(), Some("."));
    let host = match host.map(|h| host_arg(&h)).transpose() {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet tools: {e}")),
    };
    if check_ssh && host.is_none() {
        return fail(
            "fleet tools: --check-ssh needs --host <HOST> (`.` for this machine): it probes one host over ssh",
        );
    }
    if is_local {
        let snapshot = match crate::fleet::collect_within(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        {
            Ok(snap) => snap,
            Err(e) => return fail(&format!("fleet tools: {e}")),
        };
        let row = Row {
            host: snapshot.host.clone(),
            updated_at: snapshot.collected_at.clone(),
            snapshot,
        };
        let mut rows = vec![summarize(&row, crate::gate::unix_now())];
        if check_ssh {
            // `.` resolved to this machine's host name above (the snapshot's); the address
            // it is reached by still comes from the hosts table, or there is no check.
            let target = rows[0].host.clone();
            match ssh_address_for(&target) {
                Ok(ssh) => {
                    rows[0].ssh_check = Some(crate::fleet_tools::check_ssh(
                        &target,
                        &ssh,
                        ssh_check_budget(),
                    ));
                }
                Err(e) => return fail(&e),
            }
        }
        return show_tools(&rows, json, true);
    }
    let filtered = host.is_some();
    let rows = match summaries(report_stale_limit_secs) {
        Ok(mut r) => {
            if let Some(host) = &host {
                r.retain(|s| &s.host == host);
            }
            r
        }
        Err(e) => return fail(&e),
    };
    if rows.is_empty() {
        return fail(&match &host {
            Some(host) => format!(
                "fleet tools: no such host: {host}; run `claudecat fleet` to see the machines that have pushed"
            ),
            None => "fleet tools: no machine has pushed yet; run `claudecat fleet push` on each machine"
                .to_owned(),
        });
    }
    // the expected-asleep marks, as `fleet`'s own showing reads them (`with_asleep`): an
    // unfiltered showing neither counts a marked host's stale row nor its all-unknown tools
    // red; naming the host (`filtered`) answers for it as asked either way
    let mut rows = with_asleep(rows);
    if check_ssh {
        let target = rows[0].host.clone();
        match ssh_address_for(&target) {
            Ok(ssh) => {
                let check = crate::fleet_tools::check_ssh(&target, &ssh, ssh_check_budget());
                for row in &mut rows {
                    if row.host == target {
                        row.ssh_check = Some(check.clone());
                    }
                }
            }
            Err(e) => return fail(&e),
        }
    }
    show_tools(&rows, json, filtered)
}

/// How long one `--check-ssh` probe may take: `SSH_CHECK_BUDGET`, or the tests' seam
/// (`CLAUDECAT_TOOLS_SSH_CHECK_TIMEOUT_MS`, only under the tests' gate, as the patrol's own
/// timeouts are told) -- so a test of the timeout need not wait out the real bound.
fn ssh_check_budget() -> Duration {
    if std::env::var("CLAUDECAT_TEST_SEAMS").as_deref() == Ok("1") {
        if let Ok(ms) = std::env::var("CLAUDECAT_TOOLS_SSH_CHECK_TIMEOUT_MS") {
            if let Ok(ms) = ms.parse::<u64>() {
                return Duration::from_millis(ms);
            }
        }
    }
    crate::fleet_tools::SSH_CHECK_BUDGET
}

/// The address `host` is reached by, from the hosts table: the row the listing calls usable
/// (`ListedHost::row`), whole. No such row is an error naming the host -- a check over ssh
/// is never aimed at a guessed address.
fn ssh_address_for(host: &str) -> Result<String, String> {
    let rows = with_store("hosts", |s| s.list_hosts())?;
    match rows
        .iter()
        .find(|row| row.host == host)
        .and_then(|row| row.row())
    {
        Some(row) => Ok(row.ssh),
        None => Err(format!(
            "fleet tools: --check-ssh: no ssh address recorded for host {host} in the hosts table; add one with `claudecat fleet hosts set {host} user@addr[:port]`"
        )),
    }
}

/// An owner `HOST/SESSION` as given: exactly one `/`, both sides non-empty, the
/// host held to `host_arg`'s rule (`.` is this machine, normalized to its name).
pub(crate) fn coordinator_owner(owner: &str) -> Result<String, String> {
    let parts: Vec<&str> = owner.split('/').collect();
    let [host, session] = parts.as_slice() else {
        return Err(format!(
            "owner `{}` must be HOST/SESSION (exactly one `/`)",
            printable(owner)
        ));
    };
    if host.is_empty() || session.is_empty() {
        return Err(format!(
            "owner `{}` must be HOST/SESSION (both sides non-empty)",
            printable(owner)
        ));
    }
    let host = host_arg(host)?;
    check_key("owner session", session)?;
    Ok(format!("{host}/{session}"))
}

/// A `--due` as given: empty clears it, else epoch seconds.
fn coordinator_due(due: &str) -> Result<Option<i64>, String> {
    if due.is_empty() {
        return Ok(None);
    }
    due.parse::<i64>()
        .map(Some)
        .map_err(|_| format!("--due `{}` is not epoch seconds", printable(due)))
}

fn coordinator_item_line(item: &crate::fleet_coordinator::CoordinatorItem) -> String {
    format!(
        "{}/{} [{}] {} owner={} next={} due={} evidence={}",
        item.source,
        item.source_ref,
        item.status.as_str(),
        item.title,
        item.owner,
        item.next_step.as_deref().unwrap_or("-"),
        item.due_at
            .map_or_else(|| "-".to_owned(), |d| d.to_string()),
        item.evidence.as_deref().unwrap_or("-")
    )
}

/// `fleet coordinator set`: publish a runbook file and/or change the backup and
/// role name of a squad. At least one field must be given; an empty
/// `--backup`/`--role` clears that field.
pub fn coordinator_set(
    squad: String,
    file: Option<PathBuf>,
    backup: Option<String>,
    role: Option<String>,
) -> i32 {
    let what = "coordinator set";
    if let Some(backup) = backup.as_deref().filter(|b| !b.is_empty()) {
        if crate::fleet_sessions::parse_notify(backup).is_err() {
            return fail(&format!("fleet {what}: backup {NOTIFY_RULE}"));
        }
    }
    let runbook = match &file {
        Some(path) => {
            let bytes = match std::fs::read(path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return fail(&format!(
                        "fleet {what}: cannot read {}: {e}",
                        path.display()
                    ))
                }
            };
            if bytes.is_empty() {
                return fail(&format!(
                    "fleet {what}: runbook file {} is empty; nothing to publish",
                    path.display()
                ));
            }
            if bytes.len() > crate::fleet_coordinator::RUNBOOK_MAX_BYTES {
                return fail(&format!(
                    "fleet {what}: runbook file {} is larger than 1 MiB ({} bytes)",
                    path.display(),
                    bytes.len()
                ));
            }
            match String::from_utf8(bytes) {
                Ok(text) => Some(text),
                Err(_) => {
                    return fail(&format!(
                        "fleet {what}: runbook file {} is not valid UTF-8",
                        path.display()
                    ))
                }
            }
        }
        None => None,
    };
    let clearable = |value: Option<String>| value.map(|v| (!v.is_empty()).then_some(v));
    let patch = crate::fleet_coordinator::CoordinatorPatch {
        runbook_text: runbook.clone().map(Some),
        backup: clearable(backup),
        role: clearable(role),
    };
    if patch.runbook_text.is_none() && patch.backup.is_none() && patch.role.is_none() {
        return fail(&format!(
            "fleet {what}: give at least one of --file, --backup or --role"
        ));
    }
    let by_host = crate::host::resolve_host().unwrap_or_else(|| "unknown".to_owned());
    let now = crate::gate::unix_now() as i64;
    if let Err(e) = with_store(what, |s| {
        crate::fleet_coordinator::put_coordinator(s, &squad, &patch, now, &by_host)
    }) {
        return fail(&e);
    }
    match &runbook {
        Some(text) => println!(
            "squad {squad} coordinator updated (runbook hash {})",
            crate::fleet_coordinator::runbook_hash(text)
        ),
        None => println!("squad {squad} coordinator updated"),
    }
    0
}

/// `fleet coordinator source set`: say a source of a squad answered, or failed.
pub fn coordinator_source_set(
    squad: String,
    source: String,
    ok: bool,
    error: Option<String>,
) -> i32 {
    let what = "coordinator source set";
    let now = crate::gate::unix_now() as i64;
    let outcome = match (ok, error.as_deref()) {
        (true, None) => with_store(what, |s| {
            crate::fleet_coordinator::record_source_ok(s, &squad, &source, now)
        })
        .map(|()| format!("squad {squad} source {source}: ok")),
        (false, Some(kind)) if !kind.is_empty() => with_store(what, |s| {
            crate::fleet_coordinator::record_source_error(s, &squad, &source, kind, now)
        })
        .map(|()| format!("squad {squad} source {source}: error {kind}")),
        (true, Some(_)) => {
            return fail(&format!("fleet {what}: give only one of --ok and --error"))
        }
        (false, Some(_)) => return fail(&format!("fleet {what}: --error needs a kind")),
        (false, None) => return fail(&format!("fleet {what}: give --ok or --error KIND")),
    };
    match outcome {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(e) => fail(&e),
    }
}

/// `fleet coordinator items add`: record an item of a squad. A repeated
/// (source, ref) reports the stored row — refreshed in `last_seen_at` only —
/// instead of assigning the item twice. The owner defaults to the flagship.
#[allow(clippy::too_many_arguments)]
pub fn coordinator_items_add(
    squad: String,
    source: String,
    source_ref: String,
    title: String,
    owner: Option<String>,
    next: Option<String>,
    due: Option<String>,
) -> i32 {
    let what = "coordinator items add";
    let given_owner = match owner.as_deref().map(coordinator_owner).transpose() {
        Ok(owner) => owner,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let due_at = match due.as_deref().map(coordinator_due).transpose() {
        Ok(due) => due.flatten(),
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let now = crate::gate::unix_now() as i64;
    let next_step = next.filter(|n| !n.is_empty());
    let outcome = with_store(what, |s| {
        let owner = match &given_owner {
            Some(owner) => owner.clone(),
            None => {
                let (rows, _doubled) = s.squad_rows()?;
                rows.iter()
                    .find(|r| r.squad.as_deref() == Some(squad.as_str()) && r.flagship)
                    .map(|r| format!("{}/{}", r.host, r.session))
                    .ok_or_else(|| {
                        format!("squad {squad} has no flagship; give --owner HOST/SESSION")
                    })?
            }
        };
        let existed =
            crate::fleet_coordinator::get_item(s, &squad, &source, &source_ref)?.is_some();
        let item = crate::fleet_coordinator::CoordinatorItem {
            squad: squad.clone(),
            source: source.clone(),
            source_ref: source_ref.clone(),
            title: title.clone(),
            owner,
            status: crate::fleet_coordinator::ItemStatus::Received,
            next_step: next_step.clone(),
            due_at,
            evidence: None,
            last_seen_at: now,
            created_at: now,
            updated_at: now,
        };
        let stored = crate::fleet_coordinator::add_item(s, &item)?;
        Ok((stored, existed))
    });
    match outcome {
        Ok((stored, existed)) => {
            if existed {
                println!(
                    "already existed: {} (last_seen_at refreshed)",
                    coordinator_item_line(&stored)
                );
            } else {
                println!("added: {}", coordinator_item_line(&stored));
            }
            0
        }
        Err(e) => fail(&e),
    }
}

/// `fleet coordinator items list`: a squad's items, accepted ones only with `all`.
pub fn coordinator_items_list(squad: String, all: bool) -> i32 {
    let what = "coordinator items list";
    match with_store(what, |s| {
        crate::fleet_coordinator::list_items(s, &squad, all)
    }) {
        Ok(items) => {
            if items.is_empty() {
                println!("squad {squad}: no {}items", if all { "" } else { "open " });
            } else {
                for item in &items {
                    println!("{}", coordinator_item_line(item));
                }
            }
            0
        }
        Err(e) => fail(&e),
    }
}

#[allow(clippy::too_many_arguments)]
fn coordinator_item_patch(
    status: Option<String>,
    next: Option<String>,
    evidence: Option<String>,
    due: Option<String>,
    owner: Option<String>,
) -> Result<crate::fleet_coordinator::ItemPatch, String> {
    let parsed_status = match &status {
        Some(s) => Some(
            crate::fleet_coordinator::ItemStatus::parse(s).ok_or_else(|| {
                format!(
                    "unknown status `{}` (received, read, working, waiting-evidence, accepted)",
                    printable(s)
                )
            })?,
        ),
        None => None,
    };
    let any = parsed_status.is_some()
        || next.is_some()
        || evidence.is_some()
        || due.is_some()
        || owner.is_some();
    if !any {
        return Err(
            "give at least one of --status, --next, --evidence, --due or --owner".to_owned(),
        );
    }
    Ok(crate::fleet_coordinator::ItemPatch {
        status: parsed_status,
        title: None,
        next_step: next.map(|n| (!n.is_empty()).then_some(n)),
        due_at: due.as_deref().map(coordinator_due).transpose()?,
        evidence,
        owner: owner.as_deref().map(coordinator_owner).transpose()?,
        last_seen_at: None,
    })
}

/// `fleet coordinator items update`: change an item. An empty `--next`/`--due`
/// clears that field; turning an item `accepted` needs evidence.
#[allow(clippy::too_many_arguments)]
pub fn coordinator_items_update(
    squad: String,
    source: String,
    source_ref: String,
    status: Option<String>,
    next: Option<String>,
    evidence: Option<String>,
    due: Option<String>,
    owner: Option<String>,
) -> i32 {
    let what = "coordinator items update";
    let patch = match coordinator_item_patch(status, next, evidence, due, owner) {
        Ok(patch) => patch,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let now = crate::gate::unix_now() as i64;
    match with_store(what, |s| {
        crate::fleet_coordinator::update_item(s, &squad, &source, &source_ref, &patch, now)
    }) {
        Ok(item) => {
            println!("updated: {}", coordinator_item_line(&item));
            0
        }
        Err(e) => fail(&e),
    }
}

/// `fleet coordinator items accept`: `update --status accepted`.
pub fn coordinator_items_accept(
    squad: String,
    source: String,
    source_ref: String,
    evidence: Option<String>,
) -> i32 {
    let what = "coordinator items accept";
    let patch = crate::fleet_coordinator::ItemPatch {
        status: Some(crate::fleet_coordinator::ItemStatus::Accepted),
        evidence,
        ..crate::fleet_coordinator::ItemPatch::default()
    };
    let now = crate::gate::unix_now() as i64;
    match with_store(what, |s| {
        crate::fleet_coordinator::update_item(s, &squad, &source, &source_ref, &patch, now)
    }) {
        Ok(item) => {
            println!("accepted: {}", coordinator_item_line(&item));
            0
        }
        Err(e) => fail(&e),
    }
}

/// `fleet coordinator show`: one view of a squad — flagship and wake capability
/// (its snapshot's actual program, marked `*` where the snapshot is stale),
/// the flagship host's tools, the runbook, source health and open items.
pub fn coordinator_show(squad: String, full: bool, json: bool, cort_root: Option<&str>) -> i32 {
    let what = "coordinator show";
    let stale_secs = report_stale_limit_secs();
    let now_secs = crate::gate::unix_now();
    let outcome = with_store(what, |s| {
        let mut coordinator = crate::fleet_coordinator::get_coordinator(s, &squad)?;
        if let Some(state) = crate::fleet_coordinator::get_return_state(s, &squad)? {
            if let Some(c) = coordinator.as_mut() {
                c.last_return_event_id = Some(state.event_id);
                c.last_return_at = Some(state.event_at);
                c.last_return_summary = Some(state.summary);
                c.last_return_summary_at = Some(state.summary_at);
                c.last_return_status = Some(state.status);
            }
        }
        let (rows, _doubled) = s.squad_rows()?;
        let mine: Vec<_> = rows
            .into_iter()
            .filter(|r| r.squad.as_deref() == Some(squad.as_str()))
            .collect();
        let flagship_row = mine.iter().find(|r| r.flagship);
        let snapshots = s.list().unwrap_or_default();
        let (flagship, tools) = match flagship_row {
            Some(row) => {
                let snap = snapshots.iter().find(|r| r.host == row.host);
                let told_at = snap.map(|r| crate::fleet_view::parse_rfc3339_utc(&r.updated_at));
                let fresh = told_at
                    .flatten()
                    .is_some_and(|t| now_secs.abs_diff(t) <= stale_secs);
                let program = snap.and_then(|r| {
                    r.snapshot.desired_sessions.as_ref().and_then(|rows| {
                        rows.iter()
                            .find(|d| {
                                d.session == row.session
                                    && d.window.as_deref() == row.window.as_deref()
                            })
                            .and_then(|d| d.program.clone())
                    })
                });
                (
                    Some(crate::fleet_coordinator::FlagshipView {
                        host: row.host.clone(),
                        session: row.session.clone(),
                        launcher: row.launcher.clone(),
                        actual_program: program,
                        actual_fresh: fresh,
                        snapshot_age_secs: told_at.flatten().map(|t| now_secs.abs_diff(t)),
                        snapshot_at: snap.map(|r| r.updated_at.clone()),
                        notify: row.notify.clone(),
                        enabled: row.enabled,
                    }),
                    snap.and_then(|r| r.snapshot.tools.clone()),
                )
            }
            None => (None, None),
        };
        let members: Vec<crate::fleet_coordinator::MemberView> = mine
            .iter()
            .filter(|r| flagship_row.is_none_or(|f| !(r.host == f.host && r.session == f.session)))
            .map(|r| crate::fleet_coordinator::MemberView {
                host: r.host.clone(),
                session: r.session.clone(),
                enabled: r.enabled,
            })
            .collect();
        let sources = crate::fleet_coordinator::list_sources(s, &squad)?;
        let items = crate::fleet_coordinator::list_items(s, &squad, true)?;
        // Roles that cannot be read leave the captain untold, not the view unshown.
        let label = crate::fleet_role_cmd::squad_captain_label(s, &squad)
            .map_err(|e| eprintln!("fleet {what}: warning: cannot read the roles: {e}"))
            .ok();
        Ok((
            coordinator,
            flagship,
            members,
            sources,
            items,
            tools,
            mine,
            label,
        ))
    });
    let (coordinator, flagship, members, sources, items, tools, mine, label) = match outcome {
        Ok(outcome) => outcome,
        Err(e) => return fail(&e),
    };
    let inferred = cort_root
        .is_none()
        .then(|| crate::fleet_lease::project(&mine, &squad, &crate::host::resolve_host()?))
        .flatten();
    let lease = cort_root.or(inferred.as_deref()).map(|root| {
        crate::fleet_lease::read(
            root,
            "coordinator",
            flagship.as_ref().map(|f| f.host.as_str()),
            Duration::from_secs(5),
        )
    });
    let stale = flagship
        .as_ref()
        .is_some_and(|f| f.snapshot_age_secs.is_some_and(|age| age > stale_secs));
    let warning = squads(&mine)
        .first()
        .and_then(|group| crate::fleet_lease::warning(group, stale, lease.as_ref()));
    if json {
        let mut value = crate::fleet_coordinator::render_show_json(
            &squad,
            coordinator.as_ref(),
            flagship.as_ref(),
            &members,
            &sources,
            &items,
            tools.as_ref(),
            full,
        );
        crate::fleet_role_cmd::add_captain_label(&mut value, label.as_deref());
        if let Some(warning) = warning {
            value["flagship_warning"] = warning.into();
        }
        if let Some(lease) = lease {
            value["cort_lease"] = serde_json::json!(lease);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into())
        );
    } else {
        let shown = crate::fleet_coordinator::render_show(
            &squad,
            coordinator.as_ref(),
            flagship.as_ref(),
            &members,
            &sources,
            &items,
            tools.as_ref(),
            full,
        );
        print!(
            "{}",
            crate::fleet_role_cmd::with_captain_line(&shown, label.as_deref())
        );
        if let Some(lease) = lease {
            println!("{}", lease.line());
        }
        if let Some(warning) = warning {
            println!("{warning}");
        }
    }
    0
}

/// `fleet coordinator transfer`: hand a squad's flagship to another of its rows
/// (a surgical flagship switch — no other column of any row moves) and reassign
/// its open items. A rerun completes a handover a failure stopped halfway.
pub fn coordinator_transfer(squad: String, to: String, note: Option<String>) -> i32 {
    let what = "coordinator transfer";
    let owner = match coordinator_owner(&to) {
        Ok(owner) => owner,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let (to_host, to_session) = owner.split_once('/').unwrap();
    let now = crate::gate::unix_now() as i64;
    let outcome = with_store(what, |s| {
        let doubled = s.sessions_ready()?;
        if doubled.iter().any(|d| d.squad == squad) {
            return Err(doubled_flagships(&doubled));
        }
        crate::fleet_coordinator::transfer(s, &squad, to_host, to_session, now)
    });
    match outcome {
        Ok(report) => {
            match &report.from {
                Some(from) => println!(
                    "transfer: flagship {from} -> {}; reassigned {} open items",
                    report.to, report.reassigned
                ),
                None => println!(
                    "transfer: {} is already the flagship; reassigned {} open items",
                    report.to, report.reassigned
                ),
            }
            if let Some(note) = &note {
                println!("note: {note}");
            }
            0
        }
        Err(e) => fail(&e),
    }
}

/// The facts a return summary is built from: the squad's coordinator items
/// (accepted included, for what completed) and source health.
fn return_facts<H: crate::fleet_store::Http>(
    s: &Store<'_, H>,
    squad: &str,
) -> Result<crate::fleet_return::ReturnFacts, String> {
    Ok((
        crate::fleet_coordinator::list_items(s, squad, true)?,
        crate::fleet_coordinator::list_sources(s, squad)?,
    ))
}

/// The production typer of `return-watch`: type the summary into the
/// squad's flagship pane on this machine, through `fleet_wake`'s claude /
/// codex delivery paths. The flagship row is re-read on every attempt (a
/// handover is picked up), and a flagship elsewhere is refused — never
/// typed into from the wrong machine.
fn make_return_typer(
    squad: String,
    home: String,
    self_host: String,
) -> impl Fn(&str) -> Result<(), String> {
    move |text: &str| {
        let store = open_store()?;
        let (rows, _doubled) = store.squad_rows()?;
        let listed = rows
            .iter()
            .find(|r| r.squad.as_deref() == Some(squad.as_str()) && r.flagship)
            .ok_or_else(|| format!("squad {squad} has no flagship"))?;
        if listed.host != self_host {
            return Err(format!(
                "flagship {}/{} is not on this host {self_host}",
                listed.host, listed.session
            ));
        }
        let row = listed
            .row()
            .ok_or_else(|| "the flagship row cannot be read whole".to_owned())?;
        // SAFETY: `geteuid` has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let allow = load_allow(&allow_path(&home), uid)?;
        let procs = crate::fleet_proc::ProcFs {
            root: PathBuf::from("/proc"),
            uid,
        };
        let clock = crate::fleet_ensure::SystemClock::starting_at(None);
        let systemd =
            crate::fleet_tmux::SystemdHost::new("systemctl".into(), PathBuf::from("/run"));
        let scope = crate::fleet_ensure::scope_runner(
            crate::fleet_tmux::Systemd::present(&systemd),
            PathBuf::from("systemd-run"),
        );
        let tmux = crate::fleet_tmux::RealTmux {
            program: PathBuf::from("tmux"),
            socket: Vec::new(),
            scope: scope.as_ref(),
            child: crate::fleet_tmux::ChildWatch::new(),
        };
        let board = crate::fleet_wake::Llm4cc {
            program: PathBuf::from(crate::fleet_wake::LLM4CC),
            search: vec![
                PathBuf::from(&home).join(".local/bin"),
                PathBuf::from(&home).join(".cargo/bin"),
            ],
        };
        let state_dir = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| Path::new(&home).join(".local/state"))
            .join("claudecat");
        let paths = crate::fleet_ensure::Paths {
            runtime_base: PathBuf::from("/run/user"),
            uid,
            wsl_boot: None,
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute()),
            data_dir: crate::data_dir::data_dir(),
            state_dir,
            claude_json: PathBuf::from(&home).join(".claude.json"),
            claude_sessions: crate::fleet_ensure::claude_sessions_dir(
                &home,
                std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
            ),
        };
        let no_rows = || -> Result<Vec<Vec<serde_json::Value>>, String> { Ok(Vec::new()) };
        let no_patrol = || -> Result<Option<String>, String> { Ok(None) };
        let no_wsl_boot = || None;
        let no_board_sync = |_: &crate::fleet_coordinator::BoardSync| Ok(());
        let env = crate::fleet_ensure::Env {
            os: std::env::consts::OS,
            boot: false,
            dry_run: false,
            include_disabled: false,
            hold: None,
            release: None,
            retry: None,
            restart: None,
            paths,
            home: home.clone(),
            allow: &allow,
            self_host: Some(self_host.clone()),
            procs: &procs,
            tmux: &tmux,
            systemd: &systemd,
            clock: &clock,
            timing: crate::fleet_ensure::Timing::default(),
            rows: &no_rows,
            patrol_notify: &no_patrol,
            wsl_boot: &no_wsl_boot,
            push: None,
            keys: None,
            say: &|line: &str| println!("{line}"),
            wake: crate::fleet_wake::WakeConfig::from_env(&|k| std::env::var(k).ok(), &|line| {
                eprintln!("{line}")
            }),
            board: &board,
            dispatch_delivery: &|_| Ok(()),
            coordinator_board: &no_board_sync,
            squads: &|| Err("not read here".to_owned()),
            supervisor: crate::fleet_afk::Supervisor::Present,
        };
        crate::fleet_wake::deliver_return_text(&env, &row, text)
    }
}

/// `fleet coordinator return-watch`: the foreground supervisor-return watch
/// on this machine (Windows+WSL, opt-in via `fleet-return.toml`). With
/// `--simulate-return` it injects one return event instead of sampling —
/// a test entry point, not a detection result.
pub fn coordinator_return_watch(squad: Option<String>, simulate_return: bool) -> i32 {
    let what = "coordinator return-watch";
    let home = match home() {
        Ok(home) => home,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let path = crate::fleet_return::config_path(&home);
    let config = match crate::fleet_return::load_config(&path) {
        Ok(Some(config)) => config,
        Ok(None) => {
            println!(
                "fleet coordinator return-watch: 未啟用（無 {}；建立 enable=true 的設定後啟用）",
                path.display()
            );
            return 1;
        }
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    if !config.enable {
        println!(
            "fleet coordinator return-watch: 未啟用（{} 的 enable=false）",
            path.display()
        );
        return 1;
    }
    let Some(self_host) = crate::host::resolve_host() else {
        return fail(&format!(
            "fleet {what}: this machine's host name cannot be determined"
        ));
    };
    let squad = match squad.or_else(|| config.squad.clone()) {
        Some(squad) => squad,
        None => {
            return fail(&format!(
                "fleet {what}: needs --squad or a squad in {}",
                path.display()
            ))
        }
    };
    let store = match open_store() {
        Ok(store) => store,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    let typer = make_return_typer(squad.clone(), home.clone(), self_host.clone());
    let simulate = simulate_return;
    let outcome = (|| -> Result<(), String> {
        if simulate {
            let now = crate::gate::unix_now() as i64;
            let (items, sources) = return_facts(&store, &squad)?;
            let cort = crate::fleet_return::read_cort_open();
            let supervisor = crate::fleet_afk::read_at(now.max(0) as u64);
            let mut local =
                crate::fleet_return::load_watch_state(&crate::fleet_return::state_path());
            let event = crate::fleet_return::simulated_event(now.max(0) as u64);
            let result = crate::fleet_return::handle_event(
                &store,
                &squad,
                &event,
                &items,
                &sources,
                &cort,
                &supervisor,
                &typer,
                now,
                now - config.threshold_secs() as i64,
                &mut local,
                &crate::fleet_return::state_path(),
            )?;
            println!(
                "return-watch --simulate-return (測試注入，非偵測結果): squad {squad} event {} -> {}",
                event.event_id,
                match result {
                    crate::fleet_return::ReturnOutcome::Duplicate => "duplicate（同一事件已處理）",
                    crate::fleet_return::ReturnOutcome::Pending => "pending（已排隊待交付）",
                    crate::fleet_return::ReturnOutcome::Delivered => "delivered（已打字進旗艦 pane）",
                }
            );
            return Ok(());
        }
        let sampler_obj = crate::fleet_return::live_sampler()?;
        let deps = crate::fleet_return::WatchDeps {
            sampler: &|| sampler_obj.sample(),
            typer: &typer,
            supervisor: &|| crate::fleet_afk::read_at(crate::gate::unix_now()),
            cort_open: &crate::fleet_return::read_cort_open,
            facts: &|squad: &str| return_facts(&store, squad),
            sleep: &|d: Duration| std::thread::sleep(d),
            now: &crate::gate::unix_now,
        };
        println!(
            "fleet coordinator return-watch: 監督回來監看中（squad {squad}，idle 門檻 {} 分鐘，poll {} 秒，Ctrl-C 離開）",
            config.idle_threshold_minutes, config.poll_interval_secs
        );
        let handled = crate::fleet_return::watch_loop(
            &store,
            &squad,
            &config,
            &deps,
            &crate::fleet_return::state_path(),
            None,
        )?;
        println!("fleet coordinator return-watch: 結束，共處理 {handled} 次回來事件");
        Ok(())
    })();
    match outcome {
        Ok(()) => 0,
        Err(e) => fail(&format!("fleet {what}: {e}")),
    }
}

/// `fleet coordinator return-preview`: assemble and print the summary for
/// the squad. Reads only — no state is written and nothing is marked delivered.
pub fn coordinator_return_preview(squad: String) -> i32 {
    let what = "coordinator return-preview";
    let now = crate::gate::unix_now() as i64;
    let outcome = with_store(what, |s| {
        let (items, sources) = return_facts(s, &squad)?;
        let cort = crate::fleet_return::read_cort_open();
        let supervisor = crate::fleet_afk::read_at(crate::gate::unix_now());
        let threshold_secs = home()
            .ok()
            .and_then(|home| {
                crate::fleet_return::load_config(&crate::fleet_return::config_path(&home)).ok()
            })
            .flatten()
            .map_or(
                crate::fleet_return::DEFAULT_IDLE_THRESHOLD_MINUTES * 60,
                |config| config.threshold_secs(),
            );
        let fallback_since = now - threshold_secs as i64;
        crate::fleet_return::preview_summary(
            s,
            &squad,
            &items,
            &sources,
            &cort,
            &supervisor,
            now,
            fallback_since,
        )
    });
    match outcome {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) => fail(&e),
    }
}

/// `fleet coordinator return-ack`: the flagship agent confirms it reported
/// the delivered return summary.
pub fn coordinator_return_ack(squad: String) -> i32 {
    let what = "coordinator return-ack";
    let now = crate::gate::unix_now() as i64;
    let outcome = with_store(what, |s| crate::fleet_return::ack_return(s, &squad, now));
    match outcome {
        Ok(true) => {
            println!("squad {squad} 回來摘要已確認（acked）");
            0
        }
        Ok(false) => {
            println!("squad {squad} 無回來事件摘要");
            0
        }
        Err(e) => fail(&format!("fleet {what}: {e}")),
    }
}

/// `fleet config install`: write the `CLAUDE.md`, fleet-agent, CODER workflow and claudecat skill
/// copies built into claudecat (`fleet_config::FILES`) into this machine's claude config
/// directory. A file that differs is backed up under
/// `backups/claudecat-config-<timestamp>/` first; `settings.json`, `settings.local.json`,
/// `projects/` and the hooks (cort's) are never touched.
pub fn config_install() -> i32 {
    crate::fleet_config::cmd_install()
}

/// `fleet config status`: read-only comparison of those files against the embedded copies;
/// exit `fleet_config::DRIFT_EXIT` on any drift or missing file.
pub fn config_status() -> i32 {
    crate::fleet_config::cmd_status()
}

/// Turn a checkout argument under HOME into its reported `~/` form.
pub fn normalize_checkout(dir: &str, home: Option<&std::path::Path>) -> Result<String, String> {
    let relative = if let Some(rest) = dir.strip_prefix("~/") {
        std::path::Path::new(rest)
    } else {
        let path = std::path::Path::new(dir);
        let Some(home) = home else {
            return Err("checkout must be ~/... or an absolute path under HOME".into());
        };
        if !path.is_absolute() {
            return Err("checkout must be ~/... or an absolute path under HOME".into());
        }
        path.strip_prefix(home)
            .map_err(|_| "checkout must be ~/... or an absolute path under HOME")?
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err("checkout must be ~/... or an absolute path under HOME".into());
    }
    // Rebuilt from its parts, as the scan writes it: `~/c/repo/` and `~/c//repo` name `~/c/repo`.
    let parts: Vec<String> = relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Ok(format!("~/{}", parts.join("/")))
}

/// Record how a host is reached: `user@host[:port]`.
pub fn hosts_set(host: &str, ssh: &str, caps: Vec<String>) -> i32 {
    let what = "hosts set";
    if let Err(e) = crate::fleet_sessions::check_caps(&caps) {
        return fail(&format!("fleet {what}: {e}"));
    }
    let row = HostRow {
        caps,
        host: match check_ssh(ssh).and_then(|()| host_arg(host)) {
            Ok(h) => h,
            Err(e) => return fail(&format!("fleet {what}: {e}")),
        },
        ssh: ssh.to_owned(),
        updated_at: now(),
    };
    if let Err(e) = with_store(what, |s| s.upsert_host(&row)) {
        return fail(&e);
    }
    println!("saved: {} ssh={}", row.host, row.ssh);
    0
}

/// Forget how a host is reached.
pub fn hosts_rm(host: &str) -> i32 {
    let what = "hosts rm";
    let host = match host_arg(host) {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet {what}: {e}")),
    };
    match with_store(what, |s| s.remove_host(&host)) {
        Ok(true) => {
            println!("removed: {host}");
            0
        }
        Ok(false) => fail(&format!("fleet {what}: no such host: {host}")),
        Err(e) => fail(&e),
    }
}

/// Whether the last push (unix seconds, from the stamp file) is old enough to push again. A stamp
/// in the future (clock change) counts as due, so it can never block pushing forever.
pub fn due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|t| t > now || now - t >= AUTOPUSH_INTERVAL_SECS)
}

/// The stamp file recording when this machine last started an automatic push.
pub fn stamp_path() -> PathBuf {
    crate::data_dir::data_dir().join("fleet-last-push")
}

/// Best-effort refresh of this machine's fleet row from `gate` and `status`: at most once per
/// `AUTOPUSH_INTERVAL_SECS`, in a detached child so the caller never waits and never fails.
pub fn maybe_push_background() {
    // A fake /proc means a test fixture: the snapshot would describe the fixture, not the machine.
    if std::env::var_os("CLAUDECAT_PROC_ROOT").is_some()
        || std::env::var("CLAUDECAT_FLEET_AUTOPUSH").is_ok_and(|v| v == "0")
    {
        return;
    }
    let stamp = stamp_path();
    let now = crate::gate::unix_now();
    let last = std::fs::read_to_string(&stamp)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    if !due(last, now) {
        return;
    }
    // No config at all (`NO_CONFIG`) means this machine is not part of the fleet: do not
    // even fork, and leave neither stamp nor note. Every other config error -- a broken
    // config file, a missing field, only one env var set, a refused URL or token -- still
    // forks: the child re-reads the config, fails with that error, and writes the note
    // (kind `config_broken`), which is what makes a broken config visible instead of a
    // host silently going IDLE. The two are told apart by the shared `NO_CONFIG`
    // constant, never by a copied sentence.
    if matches!(config(), Err(e) if e == NO_CONFIG) {
        return;
    }
    // Stamp before spawning, so a failing push is retried a minute later, not on every command.
    let _ = crate::data_dir::write_atomic(&stamp, &format!("{now}\n"));
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let spawned = std::process::Command::new(exe)
        // The child itself writes the note if this push fails: this parent may be gone by then.
        // The same mark keeps it from retaking the Windows sleep reading.
        .env(AUTOMATIC_PUSH_ENV, "1")
        .args([
            "fleet",
            "push",
            "--timeout-secs",
            &AUTOPUSH_TIMEOUT_SECS.to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut child) = spawned {
        // Reap it without making the caller wait.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_when_never_pushed_or_old_enough() {
        assert!(due(None, 100));
        assert!(due(Some(40), 100)); // exactly 60 s ago
        assert!(!due(Some(41), 100)); // 59 s ago
    }

    #[test]
    fn a_stamp_in_the_future_is_due() {
        assert!(due(Some(200), 100));
    }

    #[test]
    fn a_background_push_never_retakes_the_sleep_reading_and_an_asked_one_does() {
        // the gate's automatic background push, marked at its spawn: never
        assert!(!effective_refresh(false, true));
        // `fleet ensure`'s in-process push: always allowed to (the stamp still gates it)
        assert!(effective_refresh(true, true));
        assert!(effective_refresh(true, false));
        // an explicit `fleet push` -- the patrol asking a host it did not reach to
        // report, or a person asking -- carries no mark and retakes it when due
        assert!(effective_refresh(false, false));
    }

    #[test]
    fn a_sleep_reading_is_due_only_after_the_interval() {
        // never taken, or stamped in the future: due
        assert!(sleep_due(None, 100));
        assert!(sleep_due(Some(200), 100));
        // exactly one interval ago: due; one second short of it: not -- so the gate's
        // per-minute pushes do not each start PowerShell
        assert!(sleep_due(
            Some(100_000 - SLEEP_REFRESH_INTERVAL_SECS),
            100_000
        ));
        assert!(!sleep_due(
            Some(100_001 - SLEEP_REFRESH_INTERVAL_SECS),
            100_000
        ));
        assert!(!sleep_due(Some(100_000), 100_000));
    }

    fn dummy_config() -> Config {
        Config {
            url: "http://127.0.0.1:9".into(),
            token: "test-token".into(),
        }
    }

    // ---- the sleep refresh, through its seam: no Windows, no Turso ----

    const SLEEP_NOW: u64 = 1_800_000_000;

    /// Windows as scripted for the sleep refresh: one reply, and the stamp file's content
    /// as it stood when PowerShell was (allegedly) started.
    struct FakeSleepWindows {
        reply: Result<String, String>,
        calls: std::cell::Cell<usize>,
        stamp_at_call: std::cell::RefCell<Option<String>>,
        stamp: PathBuf,
    }

    impl crate::fleet_wsl::Windows for FakeSleepWindows {
        fn powershell(&self, _args: &[&str], _budget: Duration) -> Result<String, String> {
            self.calls.set(self.calls.get() + 1);
            *self.stamp_at_call.borrow_mut() = std::fs::read_to_string(&self.stamp).ok();
            self.reply.clone()
        }

        fn unix_path(&self, _windows: &str) -> Result<PathBuf, String> {
            Err("not used".into())
        }

        fn windows_path(&self, _unix: &std::path::Path) -> Result<String, String> {
            Err("not used".into())
        }
    }

    /// Turso as scripted: the pipeline answered, or it could not be reached.
    struct FakeSleepHttp {
        err: Option<String>,
        calls: std::cell::RefCell<Vec<serde_json::Value>>,
    }

    impl crate::fleet_store::Http for FakeSleepHttp {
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
            if let Some(e) = &self.err {
                return Err(e.clone());
            }
            Ok(serde_json::json!({"results":[
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"close"}}
            ]})
            .to_string())
        }
    }

    struct SleepRig {
        _dir: tempfile::TempDir,
        stamp: PathBuf,
        win: FakeSleepWindows,
        http: FakeSleepHttp,
    }

    impl SleepRig {
        fn new(reply: Result<String, String>) -> SleepRig {
            let dir = tempfile::tempdir().unwrap();
            let stamp = dir.path().join("fleet-sleep-read");
            SleepRig {
                win: FakeSleepWindows {
                    reply,
                    calls: Default::default(),
                    stamp_at_call: Default::default(),
                    stamp: stamp.clone(),
                },
                http: FakeSleepHttp {
                    err: None,
                    calls: Default::default(),
                },
                stamp,
                _dir: dir,
            }
        }

        fn run(
            &self,
            wsl: bool,
            began: Instant,
            now: u64,
            budget: Duration,
            host: Option<String>,
        ) -> Result<(), String> {
            let record = |reading: &crate::fleet_store::SleepReading, timeout: Duration| {
                Store {
                    config: dummy_config(),
                    http: &self.http,
                    timeout,
                }
                .upsert_sleep_reading(reading)
            };
            refresh_sleep_reading_with(
                wsl,
                &self.win,
                &self.stamp,
                now,
                began,
                budget,
                &move || host.clone(),
                &record,
            )
        }

        fn stamped(&self) -> Option<String> {
            std::fs::read_to_string(&self.stamp).ok()
        }
    }

    fn sleep_reply(sleep: Option<u64>, hibernate: Option<u64>) -> Result<String, String> {
        Ok(
            serde_json::json!({"sleep_secs": sleep, "hibernate_secs": hibernate,
                              "unattended_sleep_secs": null})
            .to_string(),
        )
    }

    #[test]
    fn the_sleep_stamp_is_there_before_powershell_starts() {
        let rig = SleepRig::new(sleep_reply(Some(900), Some(0)));
        let out = rig.run(
            true,
            Instant::now(),
            SLEEP_NOW,
            Duration::from_secs(10),
            Some("mgpu".into()),
        );
        assert_eq!(out, Ok(()));
        assert_eq!(rig.win.calls.get(), 1);
        // the stamp stood before PowerShell started -- that is what bars a second start
        // within the hour whatever failed after it
        assert_eq!(
            *rig.win.stamp_at_call.borrow(),
            Some(format!("{SLEEP_NOW}\n"))
        );
        assert_eq!(rig.stamped(), Some(format!("{SLEEP_NOW}\n")));
        let calls = rig.http.calls.borrow();
        assert_eq!(
            calls.len(),
            1,
            "the recording alone: no unattended-column check before it"
        );
        let stmt = &calls[0]["requests"][1]["stmt"];
        assert_eq!(stmt["sql"], crate::fleet_store::UPSERT_SLEEP_SQL);
        assert_eq!(
            stmt["args"],
            serde_json::json!([
                {"type":"text","value":"mgpu"},
                {"type":"integer","value":"900"},
                {"type":"integer","value":"0"},
                {"type":"text","value": crate::fleet::rfc3339_utc(SLEEP_NOW)},
                {"type":"null"}
            ])
        );
    }

    #[test]
    fn a_partial_sleep_reading_records_what_it_read_only() {
        let rig = SleepRig::new(sleep_reply(Some(900), None));
        assert_eq!(
            rig.run(
                true,
                Instant::now(),
                SLEEP_NOW,
                Duration::from_secs(10),
                Some("mgpu".into()),
            ),
            Ok(())
        );
        let calls = rig.http.calls.borrow();
        let stmt = &calls.last().unwrap()["requests"][1]["stmt"];
        assert_eq!(
            stmt["args"][1],
            serde_json::json!({"type":"integer","value":"900"})
        );
        // hibernate not known is bound NULL -- and the upsert's COALESCE (tested in
        // `fleet_store`) is what keeps a stored hibernate timeout from being erased by it
        assert_eq!(stmt["args"][2], serde_json::json!({"type":"null"}));
        assert!(stmt["sql"]
            .as_str()
            .unwrap()
            .contains("COALESCE(excluded.hibernate_secs, claudecat_fleet_sleep.hibernate_secs)"));
    }

    #[test]
    fn a_sleep_reading_that_tells_only_the_unattended_timeout_records_it() {
        // sleep and hibernate both unread, unattended read: a partial reading that
        // records what it read, like any other value on its own
        let rig = SleepRig::new(Ok(serde_json::json!({
            "sleep_secs": null, "hibernate_secs": null, "unattended_sleep_secs": 120
        })
        .to_string()));
        assert_eq!(
            rig.run(
                true,
                Instant::now(),
                SLEEP_NOW,
                Duration::from_secs(10),
                Some("mgpu".into()),
            ),
            Ok(())
        );
        let calls = rig.http.calls.borrow();
        let stmt = &calls.last().unwrap()["requests"][1]["stmt"];
        assert_eq!(stmt["args"][1], serde_json::json!({"type": "null"}));
        assert_eq!(stmt["args"][2], serde_json::json!({"type": "null"}));
        assert_eq!(
            stmt["args"][4],
            serde_json::json!({"type": "integer", "value": "120"})
        );
    }

    #[test]
    fn no_wsl_starts_nothing_and_stamps_nothing() {
        let rig = SleepRig::new(sleep_reply(Some(900), Some(0)));
        assert_eq!(
            rig.run(
                false,
                Instant::now(),
                SLEEP_NOW,
                Duration::from_secs(10),
                Some("mgpu".into()),
            ),
            Ok(())
        );
        assert_eq!(rig.win.calls.get(), 0);
        assert_eq!(rig.stamped(), None);
        assert!(rig.http.calls.borrow().is_empty());
    }

    #[test]
    fn a_sleep_stamp_that_cannot_be_written_starts_nothing() {
        let rig = SleepRig::new(sleep_reply(Some(900), Some(0)));
        // a directory where the stamp file goes: the atomic rename onto it must fail
        std::fs::create_dir(&rig.stamp).unwrap();
        let err = rig
            .run(
                true,
                Instant::now(),
                SLEEP_NOW,
                Duration::from_secs(10),
                Some("mgpu".into()),
            )
            .unwrap_err();
        assert!(err.contains("stamp cannot be written"), "{err}");
        assert_eq!(rig.win.calls.get(), 0, "no stamp, no PowerShell start");
        assert!(rig.http.calls.borrow().is_empty());
    }

    #[test]
    fn too_little_time_left_starts_nothing_and_stamps_nothing() {
        let rig = SleepRig::new(sleep_reply(Some(900), Some(0)));
        let budget = SLEEP_PS_MINIMUM + SLEEP_STORE_RESERVE - Duration::from_secs(1);
        let err = rig
            .run(true, Instant::now(), SLEEP_NOW, budget, Some("mgpu".into()))
            .unwrap_err();
        assert!(err.contains("too little"), "{err}");
        assert_eq!(rig.win.calls.get(), 0);
        assert_eq!(rig.stamped(), None, "the next push must retry");
        assert!(rig.http.calls.borrow().is_empty());
    }

    #[test]
    fn every_sleep_failure_after_the_stamp_leaves_it_standing() {
        // (reply, host, store error, the Err's words) -- PowerShell failing, PowerShell
        // running out of time (the same `None` at `read_sleep_within`), no host name, and
        // the store write failing. Each is an `Err` for the caller to say on one stderr
        // line; the stamp written before PowerShell bars a retry within the hour.
        type SleepFailureCase = (
            Result<String, String>,
            Option<String>,
            Option<String>,
            &'static str,
        );
        let cases: Vec<SleepFailureCase> = vec![
            (
                Err("powershell.exe is not found".into()),
                Some("mgpu".into()),
                None,
                "could not be read",
            ),
            (
                Err("powershell.exe did not end within 8 s".into()),
                Some("mgpu".into()),
                None,
                "could not be read",
            ),
            (sleep_reply(Some(900), Some(0)), None, None, "host name"),
            (
                sleep_reply(Some(900), Some(0)),
                Some("mgpu".into()),
                Some("cannot reach Turso".into()),
                "cannot reach Turso",
            ),
        ];
        for (reply, host, store_err, words) in cases {
            let mut rig = SleepRig::new(reply);
            rig.http.err = store_err;
            let err = rig
                .run(
                    true,
                    Instant::now(),
                    SLEEP_NOW,
                    Duration::from_secs(10),
                    host,
                )
                .unwrap_err();
            assert!(err.contains(words), "{err}");
            assert_eq!(rig.win.calls.get(), 1, "{words}");
            assert_eq!(
                rig.stamped(),
                Some(format!("{SLEEP_NOW}\n")),
                "{words}: the stamp stands, so no push starts PowerShell again within the hour"
            );
        }
    }

    #[test]
    fn a_sleep_reading_that_tells_no_value_writes_nothing() {
        let rig = SleepRig::new(sleep_reply(None, None));
        assert_eq!(
            rig.run(
                true,
                Instant::now(),
                SLEEP_NOW,
                Duration::from_secs(10),
                Some("mgpu".into()),
            ),
            Ok(())
        );
        assert_eq!(rig.win.calls.get(), 1);
        assert!(rig.http.calls.borrow().is_empty(), "nothing written");
        assert_eq!(rig.stamped(), Some(format!("{SLEEP_NOW}\n")));
    }

    #[test]
    fn the_second_sleep_refresh_within_the_hour_reads_nothing() {
        let rig = SleepRig::new(sleep_reply(Some(900), Some(0)));
        for now in [SLEEP_NOW, SLEEP_NOW + 60] {
            assert_eq!(
                rig.run(
                    true,
                    Instant::now(),
                    now,
                    Duration::from_secs(10),
                    Some("mgpu".into()),
                ),
                Ok(())
            );
        }
        assert_eq!(rig.win.calls.get(), 1, "the second push read nothing");
        // the recording alone -- then silence within the hour
        assert_eq!(rig.http.calls.borrow().len(), 1);
    }

    #[test]
    fn a_failing_sleep_refresh_leaves_the_push_ok() {
        let rig = SleepRig::new(Err("powershell.exe did not end within 8 s".into()));
        let out = push_run_inner(
            10,
            |_allowance| {
                Ok(crate::fleet::assemble(
                    "h",
                    "linux",
                    0,
                    Err("no status".into()),
                    None,
                ))
            },
            |began, budget| rig.run(true, began, SLEEP_NOW, budget, Some("mgpu".into())),
            |_snap, _timeout| Ok(()),
        );
        assert_eq!(
            out,
            Ok(()),
            "the snapshot push succeeded; the refresh is stderr only"
        );
        assert_eq!(rig.stamped(), Some(format!("{SLEEP_NOW}\n")));
    }

    #[test]
    fn a_normal_ensure_push_leaves_time_for_a_sleep_reading() {
        // `fleet ensure`'s push runs under `DEFAULT_TIMEOUT_SECS`; measured whole pushes
        // take 0.6--1.5 s (`COLLECT_MARGIN`), so even the slowest measured push leaves the
        // 5 s PowerShell minimum and the store reserve -- a reading is normally taken.
        assert!(
            SLEEP_PS_MINIMUM >= Duration::from_secs(5),
            "{SLEEP_PS_MINIMUM:?}"
        );
        let budget = Duration::from_secs(DEFAULT_TIMEOUT_SECS);
        let spent = Duration::from_millis(1500);
        assert!(
            budget - spent >= SLEEP_PS_MINIMUM + SLEEP_STORE_RESERVE,
            "budget {budget:?} less a measured push's {spent:?} must still cover \
             {SLEEP_PS_MINIMUM:?} + {SLEEP_STORE_RESERVE:?}"
        );
    }

    #[test]
    fn the_autopush_deadline_sits_above_collects_own_bounds_and_below_the_interval() {
        // The bounds collecting's subprocesses carry of their own, summed as they run one
        // after another: if the autopush deadline were at or below this, a merely slow host
        // could never push (round 1's 2 s was exactly that).
        let own_bounds = crate::fleet_tools::TOTAL_BUDGET
            + crate::fleet::DESIRED_BUDGET
            + crate::fleet::TMUX_PANES_BUDGET
            + crate::host::HOSTNAME_BUDGET
            + crate::fleet::SESSION_SAMPLE
            // A cold `status_value` on macOS reads the CPU counters twice this far apart
            // (`host_macos::metrics`, through `gate::status_value` in `collect_inner`):
            // part of what collecting can take, on that platform.
            + crate::gate_cpu_busy::FRESH_SAMPLE;
        let autopush = Duration::from_secs(AUTOPUSH_TIMEOUT_SECS);
        assert!(
            autopush > own_bounds + COLLECT_MARGIN,
            "autopush ({autopush:?}) must cover collecting's own bounds ({own_bounds:?}) \
             with the margin ({COLLECT_MARGIN:?}) still left for the request"
        );
        assert!(
            collect_allowance(autopush) > own_bounds,
            "collecting's allowance under the autopush deadline must itself cover every \
             bound it hands its subprocesses"
        );
        let interval = Duration::from_secs(AUTOPUSH_INTERVAL_SECS);
        assert!(
            autopush < interval,
            "a hung autopush must be over before the next interval's is due"
        );
        // and the margin stays a margin: collecting is always told strictly less than the
        // whole budget, at any size a caller may pass.
        for secs in [1u64, 2, 10, 60] {
            let budget = Duration::from_secs(secs);
            assert!(collect_allowance(budget) < budget, "{budget:?}");
        }
    }

    #[test]
    fn a_collect_past_the_deadline_ends_the_push_saying_collect() {
        let began = Instant::now();
        let err = push_run(
            1,
            dummy_config(),
            |_allowance| {
                std::thread::sleep(Duration::from_secs(5));
                Ok(crate::fleet::assemble(
                    "h",
                    "linux",
                    0,
                    Err("no status".into()),
                    None,
                ))
            },
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind, FailKind::TimedOut, "{err:?}");
        assert!(err.text.contains("timed out during collect"), "{err:?}");
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "the deadline ends the push, not the collector: {:?}",
            began.elapsed()
        );
    }

    #[test]
    fn no_host_name_writes_no_row_and_says_so() {
        // The collector tells no host name (`fleet::collect_within`'s `Err`): the push ends
        // with that line and never reaches the request — had it tried, the error would name
        // the request phase instead, and a row would have been written under the
        // placeholder name the collector refused to invent.
        let err = push_run(
            1,
            dummy_config(),
            |_allowance| Err(crate::fleet::HOST_NAME_UNKNOWN.to_owned()),
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind, FailKind::HostUnknown, "{err:?}");
        assert_eq!(err.text, crate::fleet::HOST_NAME_UNKNOWN);
    }

    #[test]
    fn a_request_failure_names_its_phase() {
        // port 9: refused at once, or a connect the OS drops — either way the push ends at its
        // 1 s deadline (never the OS's ~30 s connect timeout) and says it was the request.
        let began = Instant::now();
        let err = push_run(
            1,
            dummy_config(),
            |_allowance| {
                Ok(crate::fleet::assemble(
                    "h",
                    "linux",
                    0,
                    Err("no status".into()),
                    None,
                ))
            },
            false,
        )
        .unwrap_err();
        assert!(err.text.contains("request"), "{err:?}");
        assert!(
            err.text.contains("timed out") || err.text.contains("cannot reach"),
            "{err:?}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(6),
            "{:?}",
            began.elapsed()
        );
    }

    /// The automatic mark is taken out of the environment (`take_automatic_push`, the first
    /// thing `push` does), so a child started from here on does not inherit it: the child
    /// finds no such variable at all, while the push keeps the verdict in its own bool.
    #[test]
    fn a_child_of_push_does_not_see_the_automatic_mark() {
        std::env::set_var(AUTOMATIC_PUSH_ENV, "1");
        assert!(take_automatic_push());
        assert!(std::env::var(AUTOMATIC_PUSH_ENV).is_err());
        let out = std::process::Command::new("sh")
            .args(["-c", "printenv CLAUDECAT_PUSH_IS_AUTOMATIC"])
            .output()
            .unwrap();
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "the child saw the mark: {:?} {}",
            out.status,
            String::from_utf8_lossy(&out.stdout)
        );
        // and it stays taken: a second push in this process is not automatic either
        assert!(!take_automatic_push());
    }

    /// The note file: a failure writes when and how many in a row, the next failure counts up
    /// onto it, a success's removal takes it whole, and a note that cannot be read starts the
    /// streak again at 1 rather than counting on a guess.
    #[test]
    fn the_note_counts_a_streak_and_a_clear_removes_it() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("fleet-push-failed");
        assert!(read_push_failed_at(&path).is_none());
        record_push_failed(&path, 100, FailKind::Http, Some(500));
        assert_eq!(
            read_push_failed_at(&path),
            Some(PushFailed {
                at_secs: 100,
                consecutive: 1,
                kind: FailKind::Http,
                http_status: Some(500),
            })
        );
        // only the newest is kept, and only our words: time, streak, the kind and --
        // for an HTTP answer -- its status number, never any text of an error
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "100\n1\nhttp\n500\n", "{text:?}");
        record_push_failed(&path, 160, FailKind::TimedOut, None);
        let note = read_push_failed_at(&path).unwrap();
        assert_eq!((note.at_secs, note.consecutive), (160, 2));
        assert_eq!((note.kind, note.http_status), (FailKind::TimedOut, None));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 3, "{text:?}");
        clear_push_failed(&path);
        assert!(read_push_failed_at(&path).is_none());
        assert!(!path.exists());
        // a malformed note (here: somebody else's stamp) tells nothing and counts from 1
        std::fs::write(&path, "123\n").unwrap();
        assert!(read_push_failed_at(&path).is_none());
        record_push_failed(&path, 200, FailKind::Other, None);
        assert_eq!(read_push_failed_at(&path).unwrap().consecutive, 1);
    }

    /// An unwritable data directory changes nothing: recording and clearing into a path whose
    /// parent is a plain file simply does not happen, and neither panics.
    #[test]
    fn an_unwritable_note_path_writes_and_clears_nothing() {
        let t = tempfile::tempdir().unwrap();
        let blocker = t.path().join("not-a-dir");
        std::fs::write(&blocker, "x").unwrap();
        let path = blocker.join("fleet-push-failed");
        record_push_failed(&path, 100, FailKind::Other, None);
        clear_push_failed(&path);
        assert!(read_push_failed_at(&path).is_none());
        assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "x");
    }

    /// A note file nobody honest wrote tells nothing, and reading it never waits: a FIFO
    /// (read on a thread under a timeout, so a regression fails instead of hanging), a
    /// symlink, and a file past the bound are refused; inside the bound, an unknown kind
    /// word, a bad number or too many lines is likewise no note.
    #[test]
    fn the_note_is_trusted_only_as_a_bounded_regular_file() {
        let t = tempfile::tempdir().unwrap();
        let valid = "100\n2\nhttp\n500\n";
        let path = t.path().join("fleet-push-failed");
        // a directory is no note
        std::fs::create_dir(&path).unwrap();
        assert!(read_push_failed_at(&path).is_none());
        std::fs::remove_dir(&path).unwrap();
        // a link to a good note is not followed
        let target = t.path().join("elsewhere");
        std::fs::write(&target, valid).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(
            read_push_failed_at(&path).is_none(),
            "a symlink tells nothing"
        );
        std::fs::remove_file(&path).unwrap();
        // a FIFO, read on a thread under a timeout (see the doc comment)
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo failed");
        let fifo_path = path.clone();
        let (sent, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sent.send(read_push_failed_at(&fifo_path));
        });
        let read = heard
            .recv_timeout(Duration::from_secs(2))
            .expect("reading a FIFO waited");
        assert!(read.is_none(), "a FIFO tells nothing");
        std::fs::remove_file(&path).unwrap();
        // past the bound: no note, though its first lines are a good note's
        std::fs::write(&path, format!("{valid}{}", "x".repeat(5000))).unwrap();
        assert!(
            read_push_failed_at(&path).is_none(),
            "an oversized file tells nothing"
        );
        // inside the bound, still no note: an unknown kind word, a bad number (the
        // streak, or an HTTP status), too many lines, a status where none belongs, and
        // an HTTP kind with no status line
        for bad in [
            "100\n1\nsomething_else\n",
            "100\nx\nhttp\n500\n",
            "100\n1\nhttp\nx\n",
            "100\n1\nhttp\n99999\n",
            "100\n1\nother\n500\n",
            "100\n1\nother\nextra\n",
            "100\n1\nhttp\n",
            "x\n1\nother\n",
            "100\n0\nother\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(read_push_failed_at(&path).is_none(), "{bad:?}");
        }
        // and the good one still reads
        std::fs::write(&path, valid).unwrap();
        let note = read_push_failed_at(&path).unwrap();
        assert_eq!(
            (note.kind, note.http_status, note.consecutive),
            (FailKind::Http, Some(500), 2)
        );
    }
}

#[cfg(test)]
mod checkout_argument_tests {
    use super::*;
    #[test]
    fn checkout_arguments_are_home_relative() {
        let home = std::path::Path::new("/home/test");
        assert_eq!(
            normalize_checkout("~/c/repo", Some(home)).unwrap(),
            "~/c/repo"
        );
        assert_eq!(
            normalize_checkout("/home/test/c/repo", Some(home)).unwrap(),
            "~/c/repo"
        );
        for spelled in [
            "~/c/repo/",
            "~/c//repo",
            "/home/test/c/repo/",
            "/home/test//c/repo",
        ] {
            assert_eq!(
                normalize_checkout(spelled, Some(home)).unwrap(),
                "~/c/repo",
                "{spelled}"
            );
        }
        for bad in [
            "repo",
            "/home/tester/repo",
            "~/../outside",
            "~",
            "/home/test",
        ] {
            assert!(normalize_checkout(bad, Some(home)).is_err(), "{bad}");
        }
    }
}
