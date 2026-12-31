//! Fleet snapshot: what one machine reports about itself so a coordinator can pick where to
//! dispatch work. Holds the same data as `status --json` plus the running Claude Code sessions.
//! Nothing secret is collected: no environment, no command-line arguments, no file contents. The
//! tools report (`fleet_tools`) collects version first-lines and login bool/expiry dates only,
//! never credential values. The one exception an environment ever sees is the desired-sessions
//! report, which reads each claude's own `CLAUDE_CONFIG_DIR` (to find its own file under it);
//! that value itself never leaves the machine.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// One running `claude` process. Only these fields ever leave the machine.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub pid: u32,
    pub cwd: String,
    pub cpu_percent: f64,
    pub elapsed_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux: Option<String>,
    /// What Claude Code's own files say of it (`fleet_actual::ClaudeFiles`), told on macOS alone
    /// and there of a claude in a tmux pane: Linux tells it with the desired sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<String>,
    /// The id of its conversation, told as `activity_at` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_unknown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FleetSnapshot {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub inbox: std::collections::BTreeMap<String, crate::fleet_inbox::Pulse>,
    pub host: String,
    pub os: String,
    pub collected_at: String,
    pub claudecat_version: String,
    /// The commit the reporting binary was built from (`crate::BUILD_COMMIT`); None in a row of a
    /// build before it, which is not to be guessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The `status --json` document; None when the machine's resources could not be read.
    pub status: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_error: Option<String>,
    pub sessions: Vec<Session>,
    /// Whether what is needed to say `no` -- this session runs no claude -- was read whole:
    /// `true` only where the pane list was read whole (a server with no panes is an empty list
    /// it told; a list cut at the runner's cap is not whole, at a line end as much as inside a
    /// session name) and every claude found was walked to a pane or to the top of its chain,
    /// on macOS also only where the process listings themselves were whole. `false` where any
    /// of that could not be told (tmux not found, a run that failed or timed out, a line that
    /// did not parse, a chain that broke), so a `tmux: None` in `sessions` is told apart from
    /// a claude in no pane, and `false` is never read as "in no pane". `None` in a row of a
    /// build before it was told, which is not `false`; and on Linux where no claude was
    /// found, where tmux is not asked at all (as before this field) and the field is not
    /// written. On macOS it is always written, a claude found or not: there it is what says
    /// `no`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panes_told: Option<bool>,
    /// True where session scanning is not implemented (anything but Linux and macOS).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sessions_unsupported: bool,
    /// Each desired session of this host and how it is (4.7): None where that could not be told,
    /// which the table shows as `-`, never as 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_sessions: Option<Vec<DesiredSession>>,
    /// The claudes of this uid inside tmux sessions no row of this host names, as the same
    /// reading told them: what runs beyond the desired list. None wherever `desired_sessions`
    /// is None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undesired_sessions: Option<Vec<UndesiredSession>>,
    /// Why `desired_sessions` is None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_sessions_error: Option<String>,
    /// The tools this machine depends on (codex, turso, wrangler, claude, agy): their version
    /// first-lines and -- where probed, never for claude or agy -- login bool/expiry dates, never
    /// credential values. None in a row of a build before it told. Within them `agy` is `None`
    /// in a row of a build before agy was told, apart from `Some(None)`, not installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<crate::fleet_tools::Tools>,
    /// Checkout names reported by this machine; None when scanning cannot be completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkouts: Option<Vec<String>>,
}

/// Kernel clock ticks per second; 100 on every Linux target we run (USER_HZ is fixed by the ABI).
const CLK_TCK: f64 = 100.0;

/// The desired-sessions report's own bound (`desired` below): one tmux run and the process
/// reading around it, two seconds whole. A caller with a deadline of its own lowers it.
pub(crate) const DESIRED_BUDGET: Duration = Duration::from_secs(2);
/// One `tmux list-panes` run's own bound: normally milliseconds, so one second is already
/// generous for a loaded machine; the desired report's tmux run has its own two seconds above
/// for the whole report around it. A caller with a deadline lowers it to what is left.
pub(crate) const TMUX_PANES_BUDGET: Duration = Duration::from_secs(1);
/// The CPU sampling window of the session scan: a sleep, not a subprocess, but part of what
/// collecting can take, so it is named with the other bounds `fleet push`'s are summed from.
/// It is always taken whole, never shortened to what a caller's deadline has left: a tick's
/// worth of CPU over a few microseconds reads as a huge percentage, so a shortened sample
/// tells nonsense rather than less. It fits in `fleet push`'s margin (see `fleet_cmd`).
pub(crate) const SESSION_SAMPLE: Duration = Duration::from_millis(300);

/// How much time one `collect` has: `None` is a caller with no deadline of its own, so every
/// subprocess in it gets its own bound (what `collect` always did); `Some` is the deadline the
/// caller (`fleet push`, told by its whole-run budget less a margin) set, so every subprocess
/// gets at most `min(its own bound, what is left of the deadline when it starts)`. The one
/// exception is the session scan's sampling sleep above, always taken whole. What runs out of
/// time is "cannot be told" (`None` fields, empty pane names), never a guessed value: a tool
/// probe that timed out is present-but-unknown, not absent (see `fleet_tools`).
struct CollectBudget(Option<Instant>);

impl CollectBudget {
    fn allow(&self, own: Duration) -> Duration {
        match self.0 {
            Some(deadline) => own.min(deadline.saturating_duration_since(Instant::now())),
            None => own,
        }
    }
}

/// UTC RFC 3339, whole seconds.
pub fn rfc3339_utc(secs: u64) -> String {
    let (y, m, d) = crate::dates::civil_from_days(i64::try_from(secs / 86400).unwrap_or(0));
    let (hh, mm, ss) = ((secs % 86400) / 3600, (secs % 3600) / 60, secs % 60);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Average CPU use over a sample: tick delta at `CLK_TCK` ticks per second over `secs`.
#[allow(clippy::cast_precision_loss)]
pub fn cpu_percent(delta_ticks: u64, secs: f64) -> f64 {
    if secs <= 0.0 {
        return 0.0;
    }
    delta_ticks as f64 / CLK_TCK / secs * 100.0
}

/// How the walk from a process up its parents ended: at a pane (that pane's tmux session),
/// at the top (pid 1 or 0 reached: in no pane, and told so), or broken (a parent could not
/// be read, or the depth cap passed -- a cycle, or a chain longer than any pane sits below).
/// `Broken` says nothing about a pane: the process may be below one the walk never reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TmuxWalk {
    Pane(String),
    Top,
    Broken,
}

/// Walk from `pid` up `ppids` to a pane of `panes`, saying which of the three it was. The one
/// walk, on Linux and macOS alike: both tag their sessions with it (`tag_tmux_sessions`), so
/// what `panes_told: true` means is the same reading on both.
pub(crate) fn tmux_walk(pid: u32, ppids: &BTreeMap<u32, u32>, panes: &[(u32, String)]) -> TmuxWalk {
    let mut cur = pid;
    // The depth cap also ends a ppid cycle in a corrupt table.
    for _ in 0..64 {
        if let Some((_, name)) = panes.iter().find(|(p, _)| *p == cur) {
            return TmuxWalk::Pane(name.clone());
        }
        if cur <= 1 {
            return TmuxWalk::Top;
        }
        match ppids.get(&cur) {
            Some(&parent) => cur = parent,
            None => return TmuxWalk::Broken,
        }
    }
    TmuxWalk::Broken
}

/// The tmux session whose pane process is `pid` or one of its ancestors; `None` where the
/// walk (`tmux_walk`) ended at the top or broke, which this form does not tell apart.
pub fn tmux_session_for(
    pid: u32,
    ppids: &BTreeMap<u32, u32>,
    panes: &[(u32, String)],
) -> Option<String> {
    match tmux_walk(pid, ppids, panes) {
        TmuxWalk::Pane(name) => Some(name),
        TmuxWalk::Top | TmuxWalk::Broken => None,
    }
}

/// Tag each session with the tmux session its walk (`tmux_walk`) reached: a pane names it,
/// the top and a broken chain alike leave `tmux: None`, as they always did. Returns whether
/// any chain broke, which `panes_told` must then be `false` for: a claude whose walk broke
/// may run below a pane, so "no claude below this session" was not read whole. A pid reused
/// within the sample is walked as its new owner and not told apart; that race is not checked.
fn tag_tmux_sessions(
    sessions: &mut [Session],
    ppids: &BTreeMap<u32, u32>,
    panes: &[(u32, String)],
) -> bool {
    let mut broken = false;
    for session in sessions.iter_mut() {
        match tmux_walk(session.pid, ppids, panes) {
            TmuxWalk::Pane(name) => session.tmux = Some(name),
            TmuxWalk::Top => session.tmux = None,
            TmuxWalk::Broken => {
                session.tmux = None;
                broken = true;
            }
        }
    }
    broken
}

/// Fields of /proc/<pid>/stat after the `(comm)` part: state, ppid, ... utime, stime, ... starttime.
pub(crate) fn stat_fields(dir: &Path) -> Option<Vec<String>> {
    let stat = fs::read_to_string(dir.join("stat")).ok()?;
    let (_, tail) = stat.rsplit_once(") ")?;
    Some(tail.split_whitespace().map(str::to_owned).collect())
}

/// What is read of one process, behind a trait so that what changes between two readings can be
/// driven in memory; `ProcDir` is the real one. `None`: it cannot be read.
pub(crate) trait ProcRead {
    /// The owner of the process's directory.
    fn uid(&self) -> Option<u32>;
    /// `comm`, trimmed.
    fn comm(&self) -> Option<String>;
    /// `stat_fields`.
    fn stat(&self) -> Option<Vec<String>>;
    fn cwd(&self) -> Option<String>;
    fn cmdline(&self) -> Option<Vec<u8>>;
}

/// A `/proc/<pid>` (or a directory laid out like it).
pub(crate) struct ProcDir<'a>(pub &'a Path);

impl ProcRead for ProcDir<'_> {
    fn uid(&self) -> Option<u32> {
        fs::metadata(self.0).ok().map(|m| m.uid())
    }

    fn comm(&self) -> Option<String> {
        fs::read_to_string(self.0.join("comm"))
            .ok()
            .map(|c| c.trim().to_owned())
    }

    fn stat(&self) -> Option<Vec<String>> {
        stat_fields(self.0)
    }

    fn cwd(&self) -> Option<String> {
        fs::read_link(self.0.join("cwd"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn cmdline(&self) -> Option<Vec<u8>> {
        fs::read(self.0.join("cmdline")).ok()
    }
}

/// Whether `stat` says the process has exited: `Z`, waiting to be reaped, or `X`, gone. It runs
/// nothing.
pub(crate) fn has_exited(fields: &[String]) -> bool {
    fields
        .first()
        .is_some_and(|state| state == "Z" || state == "X")
}

/// The kernel's per-process flag for "getting shut down", as `include/linux/sched.h` defines it;
/// `stat` shows the flags as its field 9.
const PF_EXITING: u32 = 0x0000_0004;

/// Whether `stat` says the process has exited (`has_exited`) or is on its way out (`PF_EXITING`).
/// The state alone is too late: measured about 1 in 3000 exits, the directory could no longer be
/// read while the state was not yet `Z`, with the same start time.
fn is_leaving(fields: &[String]) -> bool {
    let exiting = fields
        .get(6)
        .and_then(|flags| flags.parse::<u32>().ok())
        .is_some_and(|flags| flags & PF_EXITING != 0);
    has_exited(fields) || exiting
}

/// The `stat` fields and the directory of a process the caller found to be a `claude` of `uid`;
/// `None`: it is no running claude. The one rule for `fleet ensure` and the session scan: a claude
/// that left must not pass for one whose directory cannot be read.
///
/// The directory is read before the `stat` whose fields are returned, so an exit before that
/// `stat` shows in it (`is_leaving`). Only where the directory could not be read, the
/// process is checked once more -- owner, `comm` and `stat` again -- and dropped if it cannot be
/// read, is leaving, is no longer a `claude` of `uid`, or started at another time (field 22:
/// another process on the same pid). What passes is a live claude whose directory is unknown.
/// Accepted as rare: with a readable directory, a pid reused between `comm` and `stat` goes unseen.
pub(crate) fn read_claude(p: &impl ProcRead, uid: u32) -> Option<(Vec<String>, Option<String>)> {
    let cwd = p.cwd();
    let fields = p.stat().filter(|f| !is_leaving(f))?;
    if cwd.is_none() {
        // no start time to compare: it cannot be told to be the same process
        let started = fields.get(19)?;
        let still_it = p.uid() == Some(uid)
            && p.comm().is_some_and(|c| is_claude_comm(&c))
            && p.stat()
                .is_some_and(|again| !is_leaving(&again) && again.get(19) == Some(started));
        if !still_it {
            return None;
        }
    }
    Some((fields, cwd))
}

/// What the session scan keeps of one `claude` of `uid`: cwd (`?` where it cannot be read), CPU
/// ticks and start time. `None` where `read_claude` finds none running, or `stat` has no such
/// numbers.
fn listed_claude(p: &impl ProcRead, uid: u32) -> Option<(String, u64, u64)> {
    let (fields, cwd) = read_claude(p, uid)?;
    let ticks = cpu_ticks(&fields)?;
    let start = fields.get(19)?.parse().ok()?;
    Some((cwd.unwrap_or_else(|| "?".into()), ticks, start))
}

fn cpu_ticks(fields: &[String]) -> Option<u64> {
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    utime.checked_add(stime)
}

/// Whether a process is Claude Code: its `comm` is exactly `claude`. The one rule for `fleet
/// ensure` (4.2) and for the fleet session scan, which on macOS adds `is_claude_executable`.
/// Not the executable's name, which a native install numbers, and not argv[0].
pub fn is_claude_comm(comm: &str) -> bool {
    comm == "claude"
}

/// Whether a process is Claude Code on macOS, from its kernel name and the path of the file it
/// ran (empty when that could not be read). A native install is a file numbered by version
/// (`2.1.334`) under `…/claude/versions/`, and macOS names a process after the file it ran, not
/// after the `claude` symlink it was started through. So the name alone tells nothing -- any
/// binary can be called `2.1.334` -- and only that folder does. A binary installed under the
/// name itself is Claude Code wherever it is, as on Linux.
pub fn is_claude_executable(name: &str, exe: &str) -> bool {
    if is_claude_comm(name) {
        return true;
    }
    // `…/claude/versions/<file>`: the file's folder is `versions`, and that folder's is `claude`.
    let file = Path::new(exe);
    file.file_name().is_some()
        && file.parent().is_some_and(|dir| {
            dir.file_name().is_some_and(|n| n == "versions")
                && dir
                    .parent()
                    .is_some_and(|above| above.file_name().is_some_and(|n| n == "claude"))
        })
}

/// Whether a process whose file could not be read may be a Claude Code all the same: one named
/// by a version (`2.1.334`), as a native install is. macOS cannot tell the path of a file that
/// was deleted under a running process, which an update does to the old version. Any other name
/// is not one, so a process that is never readable does not keep every answer open.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn named_like_a_version(name: &str) -> bool {
    let mut parts = 0;
    for part in name.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        parts += 1;
    }
    parts >= 2
}

/// Whole seconds a process has run, from its start to `now`, each in microseconds since the
/// epoch (a macOS start is seconds times 1e6 plus microseconds). Never below 0: a clock that
/// stepped back is not a process from the future.
pub fn elapsed_secs(start: u64, now: u64) -> u64 {
    now.saturating_sub(start) / 1_000_000
}

/// Now, in microseconds since the epoch.
#[cfg(target_os = "macos")]
fn unix_now_micros() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_micros()).ok())
        .unwrap_or(0)
}

/// Scan this machine's processes for this uid's Claude Code the way `scan_sessions` reads a
/// /proc tree: macOS only, which has none. CPU is sampled over `sample_ms` milliseconds, and a
/// process that left while it was, or whose pid was reused, reports 0%. Reads only each
/// process's kernel name, the path of the file it ran, its cwd and its CPU time: never argv or
/// environ.
#[cfg(target_os = "macos")]
pub fn scan_sessions_native(uid: u32, sample_ms: u64) -> Vec<Session> {
    scan_sessions_native_whole(uid, sample_ms).0
}

/// `scan_sessions_native`, and whether it can have missed no claude: the pid list was read
/// whole (`host_macos`: `all_pids_whole`: this process itself is in it, and the filling call
/// did not return a bufferful), every own process named by a version told its file
/// (`named_like_a_version`), and every claude found told its CPU time. Otherwise it cannot say
/// that no claude runs below a pane, however whole the pane list was. A claude that exits
/// during the sample is still listed, as one that exits just after it is.
#[cfg(target_os = "macos")]
fn scan_sessions_native_whole(uid: u32, sample_ms: u64) -> (Vec<Session>, bool) {
    use crate::host_macos as mac;
    let mut found: Vec<(u32, String, u64, u64)> = Vec::new(); // pid, cwd, ticks, start
    let (pids, mut whole) = mac::all_pids_whole();
    for pid in pids {
        // Another user's process is not read beyond this: neither the file it ran nor its cwd.
        let Some(info) = mac::proc_info(pid).filter(|p| p.uid == uid) else {
            continue;
        };
        let exe = mac::exe_path(pid).unwrap_or_default();
        if exe.is_empty() && named_like_a_version(&info.name) {
            whole = false;
        }
        if !is_claude_executable(&info.name, &exe) {
            continue;
        }
        let Some((ticks, start)) = mac::cpu_sample(pid) else {
            whole = false;
            continue;
        };
        let cwd = mac::cwd(pid).unwrap_or_else(|| "?".into());
        found.push((pid, cwd, ticks, start));
    }
    let started = Instant::now();
    if sample_ms > 0 && !found.is_empty() {
        std::thread::sleep(Duration::from_millis(sample_ms));
    }
    let wall = started.elapsed().as_secs_f64();
    let now = unix_now_micros();
    found.sort_by_key(|f| f.0);
    let sessions = found
        .into_iter()
        .map(|(pid, cwd, ticks, start)| {
            // A pid that exited or was reused during the sample reports 0%.
            let cpu = mac::cpu_sample(pid)
                .filter(|(_, later)| *later == start)
                .map_or(0.0, |(later, _)| {
                    cpu_percent(later.saturating_sub(ticks), wall)
                });
            Session {
                pid,
                cwd,
                cpu_percent: (cpu * 10.0).round() / 10.0,
                elapsed_secs: elapsed_secs(start, now),
                tmux: None,
                ..Session::default()
            }
        })
        .collect();
    (sessions, whole)
}

/// This machine's Claude sessions, each told of its tmux session, as `collect` reads them on
/// macOS: the same 300 ms sample as on Linux, the parent pids from the kernel. Its own bounds
/// (`CollectBudget(None)`), as the macOS test reads it; `collect_inner` goes through
/// `native_sessions_within` with its caller's deadline instead.
#[cfg(target_os = "macos")]
pub fn native_sessions() -> Vec<Session> {
    native_sessions_within(&CollectBudget(None), &tmux_program()).0
}

/// `native_sessions` under a caller's deadline: the pane list gets at most what of the deadline
/// is left (its own bound lowered, never raised); the sample is always `SESSION_SAMPLE` whole
/// (see there). The `bool` is `panes_told`: `true` only where what is needed to say `no` was
/// read whole -- the pane list read whole, both process listings whole (the scan's pid list
/// and the parent map: this process in each, and no filling call that may have missed
/// processes), and no claude's parent chain broken (`tag_tmux_sessions`). A claude found
/// below a pane is tagged wherever the pane list was read, whole listings or not: a `yes`
/// needs no wholeness, only a `no` does.
#[cfg(target_os = "macos")]
fn native_sessions_within(budget: &CollectBudget, tmux_program: &str) -> (Vec<Session>, bool) {
    use crate::host_macos as mac;
    let uid = crate::gate::own_uid().unwrap_or(u32::MAX);
    let sample_ms = u64::try_from(SESSION_SAMPLE.as_millis()).unwrap_or(u64::MAX);
    let (mut sessions, scan_whole) = scan_sessions_native_whole(uid, sample_ms);
    // The pane list is read however many claudes were found: whether it could be read whole
    // (`panes_told`) is part of what the snapshot tells, and a list that could not be read
    // must not read as every claude being in no pane.
    let (panes, panes_told) = tmux_panes_with(tmux_program, budget.allow(TMUX_PANES_BUDGET));
    let mut told = panes_told && scan_whole;
    if panes_told {
        let (ppids, map_whole) = mac::ppid_map_whole();
        let broken = tag_tmux_sessions(&mut sessions, &ppids, &panes);
        told = told && map_whole && !broken;
        tell_health(&mut sessions, &ppids);
    }
    (sessions, told)
}

/// Whether `pid` runs below another of `claudes`: started by it as a tool, or its own helper.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn nested(pid: u32, claudes: &[u32], ppids: &BTreeMap<u32, u32>) -> bool {
    let mut cur = pid;
    // the cap ends a cycle in a corrupt table, as in `tmux_walk`
    for _ in 0..64 {
        match ppids.get(&cur) {
            Some(&parent) if parent > 1 => cur = parent,
            _ => return false,
        }
        if claudes.contains(&cur) {
            return true;
        }
    }
    false
}

/// Put on each session in a tmux pane what Claude Code's own files say of it. No environment is
/// read: a claude whose files are not below `~/.claude` is told nothing of. Nor is one that runs
/// below another (`nested`): the outer one is the session's.
#[cfg(target_os = "macos")]
fn tell_health(sessions: &mut [Session], ppids: &BTreeMap<u32, u32>) {
    let Some(home) = std::env::var_os("HOME").filter(|h| Path::new(h).is_absolute()) else {
        return;
    };
    let config = Path::new(&home).join(".claude");
    let stuck = crate::fleet_actual::stuck_compact_minutes(&|k| std::env::var(k).ok(), &|line| {
        eprintln!("{line}")
    });
    let claudes: Vec<u32> = sessions.iter().map(|s| s.pid).collect();
    for session in sessions
        .iter_mut()
        .filter(|s| s.tmux.is_some() && !nested(s.pid, &claudes, ppids))
    {
        // a process younger than the one the scan saw has taken its pid since
        let Some(info) = crate::host_macos::proc_info(session.pid)
            .filter(|p| elapsed_secs(p.start, unix_now_micros()) >= session.elapsed_secs)
        else {
            continue;
        };
        let files = crate::fleet_actual::claude_files_by_date(
            &config,
            session.pid,
            info.start / 1_000_000,
            &|pid| crate::host_macos::proc_info(pid).map(|p| p.start / 1_000_000),
            crate::gate::unix_now(),
            stuck.saturating_mul(60),
        );
        session.health_unknown = crate::fleet_actual::unknown_status(&files);
        session.activity_at = files.activity_at;
        session.session_id = files.session_id;
        session.health = files.health;
        session.question = files.question;
    }
}

/// pid -> parent pid for every process under `root`.
pub fn ppid_map(root: &Path) -> BTreeMap<u32, u32> {
    let mut map = BTreeMap::new();
    let Ok(entries) = fs::read_dir(root) else {
        return map;
    };
    for item in entries.flatten() {
        let Some(pid) = item
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(ppid) =
            stat_fields(&item.path()).and_then(|f| f.get(1).and_then(|s| s.parse::<u32>().ok()))
        {
            map.insert(pid, ppid);
        }
    }
    map
}

/// Scan a /proc-shaped directory for this uid's running `claude` processes (`read_claude`),
/// sampling CPU for `sample_ms` milliseconds. Reads only comm, cwd, stat and uptime: never cmdline or environ.
pub fn scan_sessions(root: &Path, uid: u32, sample_ms: u64) -> Vec<Session> {
    let mut found: Vec<(u32, String, u64, u64)> = Vec::new(); // pid, cwd, ticks, start
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    for item in entries.flatten() {
        let Some(pid) = item
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = item.path();
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        if fs::read_to_string(dir.join("comm"))
            .map(|c| !is_claude_comm(c.trim()))
            .unwrap_or(true)
        {
            continue;
        }
        let Some((cwd, ticks, start)) = listed_claude(&ProcDir(&dir), uid) else {
            continue;
        };
        found.push((pid, cwd, ticks, start));
    }
    let started = Instant::now();
    if sample_ms > 0 && !found.is_empty() {
        std::thread::sleep(Duration::from_millis(sample_ms));
    }
    let wall = started.elapsed().as_secs_f64();
    let uptime = fs::read_to_string(root.join("uptime"))
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        })
        .unwrap_or(0.0);
    found.sort_by_key(|f| f.0);
    found
        .into_iter()
        .map(|(pid, cwd, ticks, start)| {
            // A pid that exited or was reused during the sample reports 0%.
            let later = fs::read_to_string(root.join(pid.to_string()).join("stat"))
                .ok()
                .and_then(|_| stat_fields(&root.join(pid.to_string())))
                .filter(|f| f.get(19).and_then(|s| s.parse::<u64>().ok()) == Some(start))
                .and_then(|f| cpu_ticks(&f));
            let cpu = later.map_or(0.0, |t| cpu_percent(t.saturating_sub(ticks), wall));
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let elapsed = (uptime - start as f64 / CLK_TCK).max(0.0) as u64;
            Session {
                pid,
                cwd,
                cpu_percent: (cpu * 10.0).round() / 10.0,
                elapsed_secs: elapsed,
                tmux: None,
                ..Session::default()
            }
        })
        .collect()
}

use crate::fleet_ensure::{DesiredSession, UndesiredSession};

/// Put a snapshot together from its parts; `sessions` None means scanning is unsupported here.
pub fn assemble(
    host: &str,
    os: &str,
    now_secs: u64,
    status: Result<serde_json::Value, String>,
    sessions: Option<Vec<Session>>,
) -> FleetSnapshot {
    let (status, status_error) = match status {
        Ok(v) => (Some(v), None),
        Err(e) => (None, Some(e)),
    };
    FleetSnapshot {
        inbox: Default::default(),
        host: host.to_owned(),
        os: os.to_owned(),
        collected_at: rfc3339_utc(now_secs),
        claudecat_version: env!("CARGO_PKG_VERSION").to_owned(),
        build: Some(crate::BUILD_COMMIT.to_owned()),
        status,
        status_error,
        sessions_unsupported: sessions.is_none(),
        sessions: sessions.unwrap_or_default(),
        panes_told: None,
        desired_sessions: None,
        undesired_sessions: None,
        desired_sessions_error: None,
        tools: None,
        checkouts: None,
    }
}

/// The directories a collect's tmux lookup falls back on where its `PATH` has no tmux: on
/// macOS Homebrew's places, on Linux `/usr/local/bin` -- the places a push, an ssh command or a
/// service's `PATH` often has not (see `fleet_tools::tmux_program`, whose lookup this feeds).
fn tmux_fallback_dirs() -> Vec<&'static Path> {
    #[cfg(target_os = "macos")]
    {
        vec![Path::new("/opt/homebrew/bin"), Path::new("/usr/local/bin")]
    }
    #[cfg(target_os = "linux")]
    {
        vec![Path::new("/usr/local/bin")]
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// The tmux program a collect runs: the one `fleet_tools::tmux_program` finds on the `PATH` in
/// effect, then this platform's fallback directories (`tmux_fallback_dirs`). A test names its
/// own program instead (`collect_inner`'s argument), so it never asks the host's tmux.
fn tmux_program() -> String {
    crate::fleet_tools::tmux_program(std::env::var_os("PATH").as_deref(), &tmux_fallback_dirs())
}

/// tmux's pane pid -> session name table, and whether the list could be read at all.
///
/// `told` is `false` wherever the list is not told whole -- tmux not found, a run that failed
/// for any other reason or timed out, a line that does not parse, or stdout cut at the
/// runner's cap (`run_bounded_with_stderr` says so: a list cut at a line end parses clean and
/// a list cut inside a session name parses as a shorter name, both lying) -- and `true` where
/// it was read, including a server with no panes, which tmux says in its own words (`no server
/// running on …`, `error connecting to … (No such file or directory)`) and which is an empty
/// list it told, never a failure. Keeping the two apart is the point: an empty list from a
/// read list says every claude is in no pane, and `told: false` says nothing of the kind.
///
/// Run through `fleet_tmux::run_bounded_with_stderr`: `fleet_tmux::run_bounded` drops stderr,
/// and the no-server words above are on stderr, so told apart from a failure they cannot be
/// read from it. The child runs in a process group of its own and the group is killed and
/// reaped past `budget` (its own bound, lowered to what a deadline caller has left), so a tmux
/// that hangs cannot outlive the collect that asked it, and a pipe a grandchild holds open
/// past the deadline is not read as a whole list. No socket is named: the program asks tmux's
/// default server, in `$TMUX_TMPDIR` where the collecting process has one, exactly as it did
/// before.
fn tmux_panes_with(program: &str, budget: Duration) -> (Vec<(u32, String)>, bool) {
    let Some((status, stdout, stderr, cut)) = crate::fleet_tmux::run_bounded_with_stderr(
        program,
        &["list-panes", "-a", "-F", "#{pane_pid} #{session_name}"],
        budget,
    ) else {
        return (Vec::new(), false);
    };
    if cut {
        return (Vec::new(), false);
    }
    match panes_from(status.success(), &stdout, &stderr) {
        Some(panes) => (panes, true),
        None => (Vec::new(), false),
    }
}

/// What a `list-panes` run told, apart: its exit success, its stdout and its stderr. `Some`
/// where the list was read -- a successful run whose every line parses, or a failed one in
/// tmux's own no-server words, an empty list a server with no panes is told by -- and `None`
/// where it was not told (failed otherwise, or a line that does not parse: a half-read list is
/// not read at all).
fn panes_from(success: bool, stdout: &str, stderr: &str) -> Option<Vec<(u32, String)>> {
    if success {
        let mut panes = Vec::new();
        for line in stdout.lines() {
            let (pid, name) = line.split_once(' ')?;
            if name.is_empty() {
                return None;
            }
            panes.push((pid.parse().ok()?, name.to_owned()));
        }
        return Some(panes);
    }
    // tmux's own words for a socket nothing listens on (3.x), as `fleet_tmux`'s listing reads
    // them: a server with no panes, told.
    if stderr.contains("no server running on")
        || (stderr.contains("error connecting to ")
            && stderr.contains("(No such file or directory)"))
    {
        return Some(Vec::new());
    }
    None
}

/// Linux's sessions, tagged with their tmux sessions, and the `panes_told` to write for them:
/// `None` where no claude was found, where tmux is not asked at all -- Linux spends nothing
/// new for the field, as before it had one, and its `no` is told by the desired report. Where
/// claudes were found the pane list is asked as it always was, and `Some(told)` says whether
/// it was read whole and no chain broke (`tag_tmux_sessions`), within the caller's deadline.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn linux_sessions_within(
    root: &Path,
    uid: u32,
    budget: &CollectBudget,
    program: &str,
) -> (Vec<Session>, Option<bool>) {
    // Always the whole sample, never what is left of the deadline (see `SESSION_SAMPLE`).
    let sample_ms = u64::try_from(SESSION_SAMPLE.as_millis()).unwrap_or(u64::MAX);
    let mut sessions = scan_sessions(root, uid, sample_ms);
    if sessions.is_empty() {
        return (sessions, None);
    }
    let (panes, told) = tmux_panes_with(program, budget.allow(TMUX_PANES_BUDGET));
    if !told {
        return (sessions, Some(false));
    }
    let ppids = ppid_map(root);
    let broken = tag_tmux_sessions(&mut sessions, &ppids, &panes);
    (sessions, Some(!broken))
}

/// The most checkouts a scan tells: a list this long may have been cut.
pub const MOST_CHECKOUTS: usize = 500;

/// First-level checkouts under the three workspace directories, in sorted order.
pub fn scan_checkouts(home: &Path) -> Option<Vec<String>> {
    let mut found = Vec::new();
    for parent in ["a", "b", "c"] {
        let entries = match fs::read_dir(home.join(parent)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            match fs::metadata(entry.path()) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            }
            match fs::metadata(entry.path().join(".git")) {
                Ok(metadata) if metadata.is_dir() || metadata.is_file() => {
                    found.push(format!("~/{parent}/{}", entry.file_name().to_str()?))
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
    }
    found.sort();
    found.truncate(MOST_CHECKOUTS);
    Some(found)
}

/// Collect this machine's snapshot now, with no deadline of the caller's own: every
/// subprocess gets its own bound, as `collect` always has (plus the named bounds the tmux
/// pane list and the host-name command now carry instead of running unbounded).
pub fn collect() -> FleetSnapshot {
    // A caller with no row of its own to write keeps today's output: a host name that cannot
    // be told is the placeholder "unknown", as it always was.
    collect_inner(None, Path::new("/proc"), &tmux_program(), false)
        .expect("without require_host, collect_inner always collects")
}

/// The collector's one line for a host name that cannot be told (`collect_within`'s
/// `require_host` rule below). The push tells this one failure apart from every other
/// collector error by matching it whole (`fleet_cmd::push_run_inner`), so the sentence
/// stands in this one place only: the collector, that check, the push-failed phrase for
/// the kind, and the tests all name this constant, and rewording it in one place cannot
/// silently turn the kind into `Other` in another.
pub const HOST_NAME_UNKNOWN: &str = "this machine's host name cannot be told";

/// `collect` under a deadline, for `fleet push`: told how much time it has, it gives every
/// subprocess in it at most `min(its own bound, what is left)` -- the host name's command, the
/// tmux pane list, the desired-sessions report and the tool probes -- so it ends by itself at
/// the deadline with its children killed and reaped, telling what ran out as "cannot be told".
/// The session sample is the one exception, always taken whole (see `SESSION_SAMPLE`). The
/// parts that run no subprocess (reading `/proc`, the checkout scan, `status_value`'s own
/// work) keep no bound of their own; they are file reads (and on macOS a cold CPU-busy sample
/// inside `status_value`, `gate_cpu_busy::FRESH_SAMPLE`, part of the summed bounds), and
/// `fleet push`'s thread deadline remains the backstop for them.
///
/// A host name that cannot be told is an `Err`, never a snapshot under the placeholder
/// "unknown": the row `fleet push` would write is keyed by host, so a placeholder name would
/// put this machine's snapshot under a name no machine has. The caller writes nothing then.
pub fn collect_within(budget: Duration) -> Result<FleetSnapshot, String> {
    let deadline = Instant::now().checked_add(budget);
    collect_inner(deadline, Path::new("/proc"), &tmux_program(), true)
}

/// `collect` with its machine readings named for a test: the `/proc` root the session scan
/// reads and the tmux program the pane list runs, so a test can hang either without touching
/// the host's own. `require_host` is `collect_within`'s rule above; `collect` passes false.
fn collect_inner(
    deadline: Option<Instant>,
    _proc_root: &Path,
    tmux_program: &str,
    require_host: bool,
) -> Result<FleetSnapshot, String> {
    let budget = CollectBudget(deadline);
    let host = match crate::host::resolve_host_within(budget.allow(crate::host::HOSTNAME_BUDGET)) {
        Some(host) => host,
        None if require_host => {
            return Err(HOST_NAME_UNKNOWN.to_owned());
        }
        None => "unknown".into(),
    };
    let sample = crate::fleet_resources::Sample::start();
    let mut status = crate::gate::status_value().map_err(|e| e.to_string());
    // On macOS the pane list is read however many claudes were found, and whether what is
    // needed to say `no` was read whole goes in the snapshot (`panes_told`): there it is
    // what says `no`. On Linux tmux is asked only where a claude was found, and with none
    // found nothing is written (`linux_sessions_within`); a build that reads no sessions at
    // all (another OS) tells neither.
    #[cfg(target_os = "macos")]
    let (sessions, panes_told) = {
        let (sessions, told) = native_sessions_within(&budget, tmux_program);
        (Some(sessions), Some(told))
    };
    #[cfg(not(target_os = "macos"))]
    let (sessions, panes_told) = if cfg!(target_os = "linux") {
        let uid = crate::gate::own_uid().unwrap_or(u32::MAX);
        let (sessions, panes_told) = linux_sessions_within(_proc_root, uid, &budget, tmux_program);
        (Some(sessions), panes_told)
    } else {
        (None, None)
    };
    let (desired_sessions, undesired_sessions, desired_sessions_error) = desired(&budget);
    // A fixture's `/proc` describes no machine, so its tools -- the developer's own binaries and
    // config files -- are not told either; there is no Linux-only gate here, as macOS hosts report
    // their tools too.
    let tools = if std::env::var_os("CLAUDECAT_PROC_ROOT").is_some() {
        None
    } else {
        crate::fleet_tools::collect_tools_within(budget.allow(crate::fleet_tools::TOTAL_BUDGET))
    };
    if let Ok(st) = &mut status {
        crate::fleet_resources::attach(st, sample, budget.allow(Duration::from_secs(1)));
    }
    Ok(FleetSnapshot {
        inbox: crate::fleet_inbox::snapshot(&host, desired_sessions.as_deref().unwrap_or_default()),
        panes_told,
        desired_sessions,
        undesired_sessions,
        desired_sessions_error,
        tools,
        // a HOME that is not absolute would scan below the current directory: none told
        checkouts: std::env::var_os("HOME")
            .filter(|h| Path::new(h).is_absolute())
            .and_then(|h| scan_checkouts(Path::new(&h))),
        ..assemble(
            &host,
            std::env::consts::OS,
            crate::gate::unix_now(),
            status,
            sessions,
        )
    })
}

/// The desired sessions of this host (4.7): from ensure's local copy and one tmux run, within
/// its own two seconds -- lowered to what a deadline caller has left, and not started at all
/// when nothing is left: out of time is "not told" (`desired_sessions_error`), never an
/// empty list. Nothing is told where there is nothing to tell it from: a fixture's `/proc`
/// describes no machine, and a machine that never ran ensure has no copy -- and asks tmux
/// nothing.
fn desired(
    budget: &CollectBudget,
) -> (
    Option<Vec<DesiredSession>>,
    Option<Vec<UndesiredSession>>,
    Option<String>,
) {
    if std::env::var_os("CLAUDECAT_PROC_ROOT").is_some() {
        return (None, None, None);
    }
    if !cfg!(target_os = "linux") {
        return (
            None,
            None,
            Some("no process tree to read on this OS".to_owned()),
        );
    }
    let allow = budget.allow(DESIRED_BUDGET);
    if allow.is_zero() {
        return (None, None, Some("not told within the time left".to_owned()));
    }
    match crate::fleet_ensure::collect_desired(crate::fleet_ensure::test_socket(), allow) {
        Ok((rows, undesired)) => (Some(rows), Some(undesired), None),
        Err(e) => (None, None, Some(e)),
    }
}

/// A process that changes between two readings, in memory: no race to win, nothing to block on.
#[cfg(test)]
pub(crate) mod changing_proc {
    use super::ProcRead;
    use std::cell::RefCell;

    pub(crate) const UID: u32 = 1000;

    /// The process on the pid at one instant; `state` None: there is none.
    #[derive(Clone)]
    pub(crate) struct Instant {
        pub uid: u32,
        pub comm: &'static str,
        pub state: Option<&'static str>,
        pub flags: u32,
        pub start: u64,
        pub cwd: Option<&'static str>,
    }

    /// A live `claude` of `UID`, started at tick 500, in `/work`.
    pub(crate) fn alive() -> Instant {
        Instant {
            uid: UID,
            comm: "claude",
            state: Some("S"),
            flags: 0,
            start: 500,
            cwd: Some("/work"),
        }
    }

    /// Alive, and its directory cannot be read.
    pub(crate) fn unreadable() -> Instant {
        Instant {
            cwd: None,
            ..alive()
        }
    }

    /// What can be on the pid of a `claude` that has left it.
    pub(crate) fn left() -> Vec<(&'static str, Instant)> {
        let gone = Instant {
            state: None,
            ..unreadable()
        };
        let in_state = |state| Instant {
            state: Some(state),
            ..unreadable()
        };
        vec![
            ("gone", gone),
            ("Z", in_state("Z")),
            ("X", in_state("X")),
            (
                "exiting, not yet Z",
                Instant {
                    // PF_EXITING among other flags, as a real stat has them
                    flags: 0x0040_0104,
                    ..unreadable()
                },
            ),
            (
                "the pid reused by another claude",
                Instant {
                    start: 900,
                    ..unreadable()
                },
            ),
            (
                "no longer a claude",
                Instant {
                    comm: "sleep",
                    ..unreadable()
                },
            ),
            (
                "another uid's",
                Instant {
                    uid: UID + 1,
                    ..unreadable()
                },
            ),
        ]
    }

    /// `now`, until the first reading named `after` has been answered; `then` from there on.
    pub(crate) struct Changing {
        now: RefCell<Instant>,
        after: &'static str,
        then: Instant,
    }

    impl Changing {
        pub(crate) fn new(now: Instant, after: &'static str, then: Instant) -> Changing {
            Changing {
                now: RefCell::new(now),
                after,
                then,
            }
        }

        fn read<T>(&self, name: &str, of: impl FnOnce(&Instant) -> Option<T>) -> Option<T> {
            let seen = {
                let now = self.now.borrow();
                now.state.is_some().then(|| of(&now)).flatten()
            };
            if name == self.after {
                *self.now.borrow_mut() = self.then.clone();
            }
            seen
        }
    }

    impl ProcRead for Changing {
        fn uid(&self) -> Option<u32> {
            self.read("uid", |p| Some(p.uid))
        }

        fn comm(&self) -> Option<String> {
            self.read("comm", |p| Some(p.comm.to_owned()))
        }

        fn stat(&self) -> Option<Vec<String>> {
            self.read("stat", |p| {
                // state ppid pgrp session tty_nr tpgid ... starttime (the 20th)
                let mut fields = vec!["0".to_owned(); 20];
                fields[0] = p.state?.to_owned();
                fields[1] = "1".to_owned();
                fields[2] = "20".to_owned();
                fields[5] = "20".to_owned();
                fields[6] = p.flags.to_string();
                fields[19] = p.start.to_string();
                Some(fields)
            })
        }

        fn cwd(&self) -> Option<String> {
            self.read("cwd", |p| p.cwd.map(str::to_owned))
        }

        fn cmdline(&self) -> Option<Vec<u8>> {
            self.read("cmdline", |p| Some(p.comm.as_bytes().to_vec()))
        }
    }
}

#[cfg(test)]
mod checkout_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[test]
    fn unreadable_checkout_parent_is_unknown() {
        use std::os::unix::fs::PermissionsExt;
        if crate::gate::own_uid().ok() == Some(0) {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let parent = home.path().join("a");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(scan_checkouts(home.path()), None);
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn scans_checkouts_and_limits_sorted_results() {
        let home = tempfile::tempdir().unwrap();
        let a = home.path().join("a");
        fs::create_dir(&a).unwrap();
        for name in ["dir", "file", "empty"] {
            fs::create_dir(a.join(name)).unwrap();
        }
        fs::create_dir(a.join("dir/.git")).unwrap();
        fs::write(a.join("file/.git"), "gitdir: elsewhere").unwrap();
        std::os::unix::fs::symlink(a.join("dir"), a.join("link")).unwrap();
        assert_eq!(
            scan_checkouts(home.path()).unwrap(),
            ["~/a/dir", "~/a/file", "~/a/link"]
        );
        for i in 0..501 {
            let path = a.join(format!("x{i:03}"));
            fs::create_dir(&path).unwrap();
            fs::write(path.join(".git"), "").unwrap();
        }
        let found = scan_checkouts(home.path()).unwrap();
        assert_eq!(found.len(), 500);
        assert_eq!(found[0], "~/a/dir");
        fs::write(home.path().join("b"), "not a directory").unwrap();
        assert_eq!(scan_checkouts(home.path()), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Kills the hung fake a test spawned, by the pid it wrote to `pid_file`, on every exit
    /// path, panic included: a test here must leave nothing running. The fake `exec`s its
    /// sleep, so the pid it writes is the sleeper itself (and its process group's leader):
    /// killing that one pid is killing the whole fake.
    #[cfg(target_os = "linux")]
    struct HungGuard(std::path::PathBuf);

    #[cfg(target_os = "linux")]
    impl Drop for HungGuard {
        fn drop(&mut self) {
            if let Ok(text) = fs::read_to_string(&self.0) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    let _ = std::process::Command::new("kill")
                        .args(["-9", &pid.to_string()])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn pid_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// A fake program that writes its pid to `pid_file` and then sleeps, so a test can tell
    /// whether it was killed. `exec sleep` keeps the one pid (and process group) throughout.
    #[cfg(target_os = "linux")]
    fn write_hung_program(dir: &Path, name: &str, pid_file: &Path) -> std::path::PathBuf {
        // Written by a child process, never by this one: see `fleet_tmux::write_program`
        // (`Text file busy` when a parallel test forks a writer).
        let program = dir.join(name);
        crate::fleet_tmux::write_program(
            &program,
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        );
        program
    }

    #[test]
    fn a_claude_below_another_is_nested_however_deep() {
        let ppids = BTreeMap::from([(10, 1), (20, 10), (30, 20), (40, 30), (50, 60), (60, 50)]);
        assert!(!nested(20, &[20, 40], &ppids));
        assert!(nested(40, &[20, 40], &ppids));
        // a parent that cannot be read, and a cycle
        assert!(!nested(99, &[20], &ppids));
        assert!(!nested(50, &[20], &ppids));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hung_tmux_panes_is_killed_and_tells_no_panes() {
        let t = tempfile::tempdir().unwrap();
        let pid_file = t.path().join("tmux.pid");
        let _guard = HungGuard(pid_file.clone());
        let program = write_hung_program(t.path(), "tmux", &pid_file);
        let began = Instant::now();
        // two seconds for a loaded machine to start the fake and have it write its pid; far
        // below the 30 s it would sleep
        let (panes, told) = tmux_panes_with(program.to_str().unwrap(), Duration::from_secs(2));
        assert!(
            panes.is_empty() && !told,
            "timed out tells no panes, not none"
        );
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_pid_gone(pid);
    }

    /// A fake tmux by `script` under `t`, asked for its pane list: what it told and whether the
    /// list could be read at all.
    fn panes_from_fake(t: &Path, script: &str) -> (Vec<(u32, String)>, bool) {
        let program = t.join("tmux");
        crate::fleet_tmux::write_program(&program, script);
        tmux_panes_with(program.to_str().unwrap(), Duration::from_secs(5))
    }

    #[test]
    fn the_pane_list_read_tells_its_panes_and_a_name_with_a_space() {
        let t = tempfile::tempdir().unwrap();
        let (panes, told) =
            panes_from_fake(t.path(), "#!/bin/sh\nprintf '10 bsr\\n20 wf gpu\\n'\n");
        assert!(told);
        assert_eq!(
            panes,
            vec![(10, "bsr".to_owned()), (20, "wf gpu".to_owned())]
        );
        // a server with panes told none of: a successful empty list is told, and empty
        let (panes, told) = panes_from_fake(t.path(), "#!/bin/sh\nexit 0\n");
        assert!(told && panes.is_empty());
    }

    #[test]
    fn no_server_in_tmuxs_own_words_is_told_and_empty() {
        let t = tempfile::tempdir().unwrap();
        for words in [
            "no server running on /tmp/tmux-1000/default",
            "error connecting to /tmp/tmux-1000/default (No such file or directory)",
        ] {
            let script = format!("#!/bin/sh\nprintf '%s\\n' '{words}' >&2\nexit 1\n");
            let (panes, told) = panes_from_fake(t.path(), &script);
            assert!(told && panes.is_empty(), "{words}: told empty, not failed");
        }
    }

    #[test]
    fn a_pane_list_that_cannot_be_told_is_not_told() {
        let t = tempfile::tempdir().unwrap();
        // failed otherwise
        let (panes, told) = panes_from_fake(
            t.path(),
            "#!/bin/sh\nprintf 'bogus failure\\n' >&2\nexit 1\n",
        );
        assert!(!told && panes.is_empty());
        // a line that does not parse: a half-read list is not read at all
        let (panes, told) =
            panes_from_fake(t.path(), "#!/bin/sh\nprintf '10 bsr\\nnotapid work\\n'\n");
        assert!(!told && panes.is_empty());
        let (panes, told) = panes_from_fake(t.path(), "#!/bin/sh\nprintf '10\\n'\n");
        assert!(!told && panes.is_empty());
        // not found at all
        let (panes, told) = tmux_panes_with(
            t.path().join("no-such-tmux").to_str().unwrap(),
            Duration::from_secs(5),
        );
        assert!(!told && panes.is_empty());
    }

    /// A pane list cut at the runner's cap is not told, though every kept line parses: at a
    /// line end, where the kept text is a whole prefix list; and inside a session name, where
    /// the kept text ends in a shorter name that is another row's session. The lines are
    /// 1024 bytes each, so 64 of them are exactly the 64 KiB cap.
    #[test]
    fn a_pane_list_cut_at_the_cap_is_not_told_at_a_line_end_or_inside_a_name() {
        let t = tempfile::tempdir().unwrap();
        // cut at a line end: 64 whole lines fill the cap, a 65th pane is dropped whole
        let script = "#!/bin/sh\ni=0\nwhile [ $i -lt 64 ]; do printf '10 %01020d\\n' 0; i=$((i+1)); done\nprintf '11 cut\\n'\n";
        let (panes, told) = panes_from_fake(t.path(), script);
        assert!(
            !told && panes.is_empty(),
            "cut at a line end told {panes:?}"
        );
        // cut inside a name: the kept tail is `20 alpha`, the first 8 bytes of a pane whose
        // session is `alpha-long-session` -- `alpha` being the kept first row's session, so
        // the cut line parses as a pane of that other session
        let script = "#!/bin/sh\nprintf '10 alpha\\n'\ni=0\nwhile [ $i -lt 62 ]; do printf '10 %01020d\\n' 0; i=$((i+1)); done\nprintf '99 %02027d\\n' 0\nprintf '20 alpha-long-session\\n'\n";
        let (panes, told) = panes_from_fake(t.path(), script);
        assert!(
            !told && panes.is_empty(),
            "cut inside a name told {panes:?}"
        );
        // and the same bytes, short enough to be whole, are told
        let (panes, told) = panes_from_fake(
            t.path(),
            "#!/bin/sh\nprintf '10 alpha\\n20 alpha-long-session\\n'\n",
        );
        assert!(told, "whole, the same names are told");
        assert_eq!(
            panes,
            vec![
                (10, "alpha".to_owned()),
                (20, "alpha-long-session".to_owned())
            ]
        );
    }

    #[test]
    fn panes_told_round_trips_and_an_older_row_has_none() {
        let payload = r#"{"host":"h","os":"linux","collected_at":"2026-11-20T10:11:12Z","claudecat_version":"2.1.0","sessions":[]}"#;
        let snap: FleetSnapshot = serde_json::from_str(payload).unwrap();
        assert!(
            snap.panes_told.is_none(),
            "a row of an older build has none"
        );
        let told_none = serde_json::to_value(&snap).unwrap();
        assert!(told_none.get("panes_told").is_none(), "{told_none}");
        for told in [true, false] {
            let snap = FleetSnapshot {
                panes_told: Some(told),
                ..snap.clone()
            };
            let v = serde_json::to_value(&snap).unwrap();
            assert_eq!(
                v["panes_told"],
                serde_json::json!(told),
                "not told is written, not absent"
            );
            let back: FleetSnapshot = serde_json::from_value(v).unwrap();
            assert_eq!(back.panes_told, Some(told));
        }
        // and as stored JSON, without the field, still reads
        let back: FleetSnapshot = serde_json::from_str(payload).unwrap();
        assert_eq!(back.panes_told, None);
    }

    #[cfg(target_os = "linux")]
    fn assert_pid_gone(pid: u32) {
        for _ in 0..40 {
            if !pid_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the hung fake ({pid}) is still running");
    }

    // The whole-collect version of the hung-pane-list test lives in
    // `tests/fleet_cli_test.rs` (`a_hung_tmux_panes_is_killed_inside_a_push_...`): there the
    // collect runs in the pushed binary with a fake HOME/PATH, while a unit test here would
    // run the host's real `status_value()` and desired report around a fake `/proc`.

    #[test]
    fn rfc3339_formats_utc() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(1_795_169_472), "2026-11-20T10:11:12Z");
        assert_eq!(rfc3339_utc(1_709_251_199), "2024-02-29T23:59:59Z");
    }

    #[test]
    fn cpu_percent_is_ticks_over_wall_time() {
        // 100 ticks/s: 30 ticks in 0.5 s is 60% of one CPU.
        assert!((cpu_percent(30, 0.5) - 60.0).abs() < 1e-9);
        assert_eq!(cpu_percent(5, 0.0), 0.0);
    }

    #[test]
    fn tmux_session_found_through_ancestors() {
        let ppids: BTreeMap<u32, u32> = [(30, 20), (20, 10), (10, 1)].into();
        let panes = vec![(10, "bsrnuc".to_owned()), (99, "other".to_owned())];
        assert_eq!(
            tmux_session_for(30, &ppids, &panes).as_deref(),
            Some("bsrnuc")
        );
        assert_eq!(
            tmux_session_for(10, &ppids, &panes).as_deref(),
            Some("bsrnuc")
        );
        assert_eq!(tmux_session_for(1, &ppids, &panes), None);
    }

    #[test]
    fn the_walk_to_a_pane_says_pane_top_or_broken_on_every_system() {
        let panes = vec![(10, "bsrnuc".to_owned()), (99, "other".to_owned())];
        // a pane at the claude itself and above it are both `Pane`
        let ppids: BTreeMap<u32, u32> = [(30, 20), (20, 10), (10, 1)].into();
        assert_eq!(
            tmux_walk(30, &ppids, &panes),
            TmuxWalk::Pane("bsrnuc".to_owned())
        );
        assert_eq!(
            tmux_walk(10, &ppids, &panes),
            TmuxWalk::Pane("bsrnuc".to_owned())
        );
        // and `tmux_session_for` is the pane arm of the same walk
        assert_eq!(
            tmux_session_for(30, &ppids, &panes).as_deref(),
            Some("bsrnuc")
        );
        // the top: pid 1 reached with no map entry of its own, pid 1 itself, and a parent of 0
        let to_one: BTreeMap<u32, u32> = [(42, 1)].into();
        assert_eq!(tmux_walk(42, &to_one, &panes), TmuxWalk::Top);
        assert_eq!(tmux_walk(1, &to_one, &panes), TmuxWalk::Top);
        let to_zero: BTreeMap<u32, u32> = [(43, 0)].into();
        assert_eq!(tmux_walk(43, &to_zero, &panes), TmuxWalk::Top);
        assert_eq!(tmux_session_for(42, &to_one, &panes), None);
        // a pane at pid 1 is a pane, not the top
        let init_pane = vec![(1, "initpane".to_owned())];
        assert_eq!(
            tmux_walk(42, &to_one, &init_pane),
            TmuxWalk::Pane("initpane".to_owned())
        );
        // broken: the claude itself unread, a parent unread, and a cycle the cap ends
        assert_eq!(tmux_walk(44, &to_one, &panes), TmuxWalk::Broken);
        let half: BTreeMap<u32, u32> = [(45, 46)].into();
        assert_eq!(tmux_walk(45, &half, &panes), TmuxWalk::Broken);
        let cycle: BTreeMap<u32, u32> = [(47, 48), (48, 47)].into();
        assert_eq!(tmux_walk(47, &cycle, &panes), TmuxWalk::Broken);
        let self_loop: BTreeMap<u32, u32> = [(5, 5)].into();
        assert_eq!(tmux_walk(5, &self_loop, &panes), TmuxWalk::Broken);
        assert_eq!(tmux_session_for(44, &to_one, &panes), None);
        // tagging leaves a broken chain untagged, as a top one, and says one broke
        let mut sessions = vec![
            Session {
                pid: 30,
                cwd: "/w".to_owned(),
                cpu_percent: 0.0,
                elapsed_secs: 0,
                tmux: None,
                ..Session::default()
            },
            Session {
                pid: 42,
                cwd: "/w".to_owned(),
                cpu_percent: 0.0,
                elapsed_secs: 0,
                tmux: None,
                ..Session::default()
            },
            Session {
                pid: 44,
                cwd: "/w".to_owned(),
                cpu_percent: 0.0,
                elapsed_secs: 0,
                tmux: None,
                ..Session::default()
            },
        ];
        let all: BTreeMap<u32, u32> = [(30, 20), (20, 10), (42, 1)].into();
        assert!(tag_tmux_sessions(&mut sessions, &all, &panes), "44 broke");
        assert_eq!(sessions[0].tmux.as_deref(), Some("bsrnuc"));
        assert_eq!(sessions[1].tmux, None);
        assert_eq!(
            sessions[2].tmux, None,
            "a broken chain is left untagged, as today"
        );
    }

    #[test]
    fn a_row_of_a_build_that_told_nothing_of_desired_sessions_still_reads_as_not_told() {
        let payload = r#"{"host":"h","os":"linux","collected_at":"2026-11-20T10:11:12Z","claudecat_version":"2.1.0","sessions":[]}"#;
        let snap: FleetSnapshot = serde_json::from_str(payload).unwrap();
        assert!(snap.desired_sessions.is_none() && snap.desired_sessions_error.is_none());
        // the claudes beyond the desired list are told by the same reading or not at all
        assert!(snap.undesired_sessions.is_none());
        // a build before the commit was carried tells none
        assert!(snap.build.is_none());
        // and nothing of tools, which a build before it told no more than it told of sessions
        assert!(snap.tools.is_none());
        // not told is not written, and 0 told is not the same as not told
        let told = FleetSnapshot {
            desired_sessions: Some(Vec::new()),
            undesired_sessions: Some(Vec::new()),
            ..snap
        };
        let v = serde_json::to_value(&told).unwrap();
        assert!(v.get("desired_sessions_error").is_none());
        assert_eq!(v["desired_sessions"], serde_json::json!([]));
        assert_eq!(v["undesired_sessions"], serde_json::json!([]));
        assert!(v.get("tools").is_none(), "{v}");
        // a desired row of a build before the actual fields still reads, each of them not told
        let with_row = FleetSnapshot {
            desired_sessions: Some(vec![serde_json::from_str(
                r#"{"session":"bsr","enabled":true,"state":"ok"}"#,
            )
            .unwrap()]),
            ..told
        };
        let v = serde_json::to_value(&with_row).unwrap();
        assert_eq!(
            v["desired_sessions"][0],
            serde_json::json!({"session": "bsr", "enabled": true, "state": "ok"}),
            "the fields a build before it does not know are not written"
        );
    }

    #[test]
    fn a_row_that_told_its_tools_reads_them_back() {
        use crate::fleet_tools::{ToolInfo, Tools};
        let payload = r#"{"host":"h","os":"linux","collected_at":"2026-11-20T10:11:12Z","claudecat_version":"2.1.0","sessions":[]}"#;
        let snap: FleetSnapshot = serde_json::from_str(payload).unwrap();
        let told = FleetSnapshot {
            tools: Some(Tools {
                codex: Some(ToolInfo {
                    version: Some("codex-cli 0.174.0".into()),
                    path: None,
                    logged_in: Some(true),
                    login_expires_at: None,
                    login_probe: None,
                }),
                turso: None,
                wrangler: Some(ToolInfo {
                    version: None,
                    path: None,
                    logged_in: None,
                    login_expires_at: None,
                    login_probe: None,
                }),
                cort: None,
                agy: Some(Some(ToolInfo {
                    version: Some("1.5.28".into()),
                    path: None,
                    logged_in: None,
                    login_expires_at: None,
                    login_probe: None,
                })),
                claude: None,
            }),
            ..snap
        };
        let v = serde_json::to_value(&told).unwrap();
        assert_eq!(v["tools"]["codex"]["version"], "codex-cli 0.174.0");
        assert_eq!(v["tools"]["codex"]["logged_in"], true);
        assert!(v["tools"]["codex"].get("login_expires_at").is_none(), "{v}");
        assert!(v["tools"]["turso"].is_null(), "{v}");
        // a tool that is there but whose probe failed is told as an empty object, not as absent
        assert_eq!(v["tools"]["wrangler"], serde_json::json!({}));
        assert_eq!(v["tools"]["agy"]["version"], "1.5.28");
        assert!(v["tools"]["agy"].get("logged_in").is_none(), "{v}");
        let back: FleetSnapshot =
            serde_json::from_str(&serde_json::to_string(&told).unwrap()).unwrap();
        assert_eq!(back.tools, told.tools);
    }

    #[test]
    fn a_row_before_agy_told_no_agy_and_reads_back_with_no_agy_key() {
        // a row of a build before `agy`: its tools have no `agy` key, which is not told -- not
        // the `null` of a machine agy is not installed on -- and writing it back writes none
        for (tools_json, agy) in [
            (r#"{"codex":null,"turso":null,"wrangler":null}"#, None),
            (
                r#"{"codex":null,"turso":null,"wrangler":null,"agy":null}"#,
                Some(None),
            ),
            (
                r#"{"codex":null,"turso":null,"wrangler":null,"agy":{}}"#,
                Some(Some(crate::fleet_tools::ToolInfo {
                    version: None,
                    path: None,
                    logged_in: None,
                    login_expires_at: None,
                    login_probe: None,
                })),
            ),
        ] {
            let payload = format!(
                r#"{{"host":"h","os":"linux","collected_at":"2026-11-20T10:11:12Z","claudecat_version":"2.1.0","sessions":[],"tools":{tools_json}}}"#
            );
            let snap: FleetSnapshot = serde_json::from_str(&payload).unwrap();
            assert_eq!(snap.tools.as_ref().unwrap().agy, agy, "{payload}");
            let v = serde_json::to_value(&snap).unwrap();
            match agy {
                None => assert!(v["tools"].get("agy").is_none(), "{v}"),
                Some(None) => assert!(v["tools"]["agy"].is_null(), "{v}"),
                Some(Some(_)) => assert_eq!(v["tools"]["agy"], serde_json::json!({}), "{v}"),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_tmux_lookup_falls_back_to_usr_local_bin() {
        // a Linux collect (an ssh command, a service) whose PATH has no tmux still finds one
        // in /usr/local/bin, where the pure lookup (`tmux_program` in fleet_tools, told by its
        // own test) then runs it
        assert!(
            tmux_fallback_dirs().contains(&Path::new("/usr/local/bin")),
            "{:?}",
            tmux_fallback_dirs()
        );
    }

    #[test]
    fn claude_is_told_by_its_comm_and_by_nothing_else() {
        for version in ["2.1.334", "2.1", "10.0.0.1"] {
            assert!(named_like_a_version(version), "{version:?}");
        }
        for other in [
            "claude",
            "",
            "2",
            ".",
            "2.",
            ".1",
            "2..1",
            "2.1.x",
            "python3.12",
        ] {
            assert!(!named_like_a_version(other), "{other:?}");
        }
        assert!(is_claude_comm("claude"));
        for other in [
            "claude-code",
            "claude2",
            "myclaude",
            "Claude",
            "claude\n",
            "",
            "node",
            "zcode",
        ] {
            assert!(!is_claude_comm(other), "{other:?}");
        }
    }

    #[test]
    fn claude_is_told_by_where_it_runs_or_by_its_name_and_by_nothing_else() {
        // a native install: macOS names the process after the file it ran, which the install numbers
        assert!(is_claude_executable(
            "2.1.334",
            "/Users/x/.local/share/claude/versions/2.1.334"
        ));
        // a binary installed under the name itself is Claude Code wherever it is, as on Linux
        for exe in ["", "/usr/local/bin/claude", "/Users/x/bin/claude"] {
            assert!(is_claude_executable("claude", exe), "{exe:?}");
        }
        for (name, exe) in [
            // the name says nothing by itself
            ("2.1.334", "/usr/bin/2.1.334"),
            ("2.1.334", ""),
            // nor does the folder: `versions` with no `claude` above it, and the other way round
            ("2.1.334", "/Users/x/.local/share/versions/2.1.334"),
            ("2.1.334", "/Users/x/.local/share/claude/2.1.334"),
            // the folder itself is not a file in it
            ("2.1.334", "/Users/x/.local/share/claude/versions"),
            // a name with `claude` in it
            ("cc_claude", "/usr/local/bin/cc_claude"),
            // the desktop app
            ("Claude", "/Applications/Claude.app/Contents/MacOS/Claude"),
            (
                "Claude Helper",
                "/Applications/Claude.app/Contents/Frameworks/Claude Helper.app/Contents/MacOS/Claude Helper",
            ),
        ] {
            assert!(!is_claude_executable(name, exe), "{name} {exe}");
        }
    }

    #[test]
    fn elapsed_is_whole_seconds_from_start_to_now() {
        // a start is seconds times 1e6 plus microseconds, and now is told the same way
        assert_eq!(
            elapsed_secs(1_793_000_000_500_000, 1_793_000_005_999_999),
            5
        );
        // a clock that stepped back is not a process from the future
        assert_eq!(elapsed_secs(10_000_000, 4_000_000), 0);
    }

    #[test]
    fn tmux_ancestor_loop_terminates() {
        let ppids: BTreeMap<u32, u32> = [(2, 3), (3, 2)].into();
        assert_eq!(tmux_session_for(2, &ppids, &[]), None);
    }

    fn proc_entry(
        root: &Path,
        pid: u32,
        comm: &str,
        args: &[&str],
        uid_dir_cwd: &Path,
        start: u64,
    ) {
        let dir = root.join(pid.to_string());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        fs::write(dir.join("cmdline"), args.join("\0")).unwrap();
        fs::write(dir.join("environ"), "ANTHROPIC_API_KEY=SECRET-ENV\0").unwrap();
        std::os::unix::fs::symlink(uid_dir_cwd, dir.join("cwd")).unwrap();
        // fields after "(comm) ": state ppid ... utime(14) stime(15) ... starttime(22)
        let tail: Vec<String> = (3..=22)
            .map(|n| match n {
                4 => "1".to_owned(),
                14 => "10".to_owned(),
                15 => "5".to_owned(),
                22 => start.to_string(),
                _ => "0".to_owned(),
            })
            .collect();
        fs::write(
            dir.join("stat"),
            format!("{pid} ({comm}) S {}\n", tail[1..].join(" ")),
        )
        .unwrap();
    }

    #[test]
    fn scan_finds_only_claude_and_leaks_nothing() {
        let t = tempfile::tempdir().unwrap();
        let work = t.path().join("work");
        fs::create_dir(&work).unwrap();
        let root = t.path().join("proc");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("uptime"), "1000.00 500.00\n").unwrap();
        proc_entry(
            &root,
            100,
            "claude",
            &["claude", "--token", "SECRET-ARG"],
            &work,
            50_000,
        );
        proc_entry(&root, 101, "node", &["node", "x.js"], &work, 50_000);
        let own_uid = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(root.join("100")).unwrap().uid()
        };
        let found = scan_sessions(&root, own_uid, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].pid, 100);
        assert_eq!(found[0].cwd, work.to_string_lossy());
        assert_eq!(found[0].elapsed_secs, 500);
        assert_eq!(found[0].tmux, None);
        let json = serde_json::to_string(&found).unwrap();
        assert!(!json.contains("SECRET"), "{json}");
        assert!(!json.contains("--token"), "{json}");
    }

    #[test]
    fn scan_skips_other_users_processes() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("uptime"), "1000.00 500.00\n").unwrap();
        proc_entry(&root, 100, "claude", &["claude"], t.path(), 50_000);
        assert!(scan_sessions(&root, u32::MAX, 0).is_empty());
    }

    /// A /proc fixture root with one entry of `comm` on pid 100, and its owner's uid.
    #[cfg(target_os = "linux")]
    fn fixture_proc(t: &Path, comm: &str) -> (std::path::PathBuf, u32) {
        let root = t.join("proc");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("uptime"), "1000.00 500.00\n").unwrap();
        proc_entry(&root, 100, comm, &[comm], t, 50_000);
        let uid = fs::metadata(root.join("100")).unwrap().uid();
        (root, uid)
    }

    /// A fake tmux by `script` under `t`, recording every run to `record`.
    #[cfg(target_os = "linux")]
    fn recording_tmux(t: &Path, script: &str) -> (String, std::path::PathBuf) {
        let record = t.join("tmux.ran");
        let program = t.join("tmux");
        crate::fleet_tmux::write_program(
            &program,
            &format!(
                "#!/bin/sh\nprintf 'ran\\n' >> {}\n{script}",
                crate::fleet_sessions::quote(&record.to_string_lossy())
            ),
        );
        (program.to_string_lossy().into_owned(), record)
    }

    /// No claude found on Linux: the tmux program is not started at all, and no `panes_told`
    /// is written (`None`) -- Linux spends nothing new for the field.
    #[cfg(target_os = "linux")]
    #[test]
    fn with_no_claude_found_on_linux_tmux_is_not_started_and_nothing_is_written() {
        let t = tempfile::tempdir().unwrap();
        let (root, uid) = fixture_proc(t.path(), "node");
        let (program, record) = recording_tmux(t.path(), "printf '100 bsr\\n'\n");
        let (sessions, told) = linux_sessions_within(&root, uid, &CollectBudget(None), &program);
        assert!(sessions.is_empty(), "{sessions:?}");
        assert_eq!(told, None, "no claude found writes no panes_told");
        assert!(!record.exists(), "tmux was started with no claude to tag");
    }

    /// A claude found on Linux is tagged through its pane, and `panes_told` is written: `true`
    /// where its chain reaches the pane (pid 1, its fixture parent, here a pane's process),
    /// `false` where the chain breaks (its parent pid 9999 is in no fixture entry), the
    /// session untagged either way it was not reached.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_found_on_linux_is_tagged_and_its_broken_chain_is_not_told() {
        let t = tempfile::tempdir().unwrap();
        let (root, uid) = fixture_proc(t.path(), "claude");
        let (program, record) = recording_tmux(t.path(), "printf '1 bsr\\n'\n");
        let (sessions, told) = linux_sessions_within(&root, uid, &CollectBudget(None), &program);
        assert_eq!(told, Some(true), "{sessions:?}");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].tmux.as_deref(), Some("bsr"));
        assert!(record.exists(), "tmux was not asked for a claude found");
        // the same claude, its parent now unread: untagged, and not told
        let stat = root.join("100/stat");
        let was = fs::read_to_string(&stat).unwrap();
        fs::write(&stat, was.replacen(") S 1 ", ") S 9999 ", 1)).unwrap();
        let (sessions, told) = linux_sessions_within(&root, uid, &CollectBudget(None), &program);
        assert_eq!(told, Some(false), "{sessions:?}");
        assert_eq!(sessions[0].tmux, None, "a broken chain stays untagged");
    }

    #[test]
    fn the_scan_lists_no_claude_that_left_while_it_was_read() {
        use super::changing_proc::{alive, left, unreadable, Changing, UID};
        // it left, or its pid went to another, between the reading of its stat and the re-check
        for (what, then) in left() {
            let p = Changing::new(unreadable(), "stat", then);
            assert_eq!(listed_claude(&p, UID), None, "{what}");
        }
        // it exited right after its directory was read: the stat read after that says so
        // the first four of `left()` are the exits (gone, Z, X, exiting); the rest are pid reuse
        for (what, then) in left().into_iter().take(4) {
            let p = Changing::new(alive(), "cwd", then);
            assert_eq!(listed_claude(&p, UID), None, "{what}");
        }
        // alive and the same process, with a directory that cannot be read: listed as `?`
        let p = Changing::new(unreadable(), "stat", unreadable());
        assert_eq!(listed_claude(&p, UID), Some(("?".to_owned(), 0, 500)));
        let p = Changing::new(alive(), "stat", alive());
        assert_eq!(listed_claude(&p, UID), Some(("/work".to_owned(), 0, 500)));
    }

    #[test]
    fn the_scan_leaves_out_a_claude_that_exited_unreaped() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("uptime"), "1000.00 500.00\n").unwrap();
        proc_entry(&root, 100, "claude", &["claude"], t.path(), 50_000);
        let dir = root.join("100");
        let stat = fs::read_to_string(dir.join("stat")).unwrap();
        fs::write(dir.join("stat"), stat.replacen(") S ", ") Z ", 1)).unwrap();
        fs::remove_file(dir.join("cwd")).unwrap();
        let uid = fs::metadata(&dir).unwrap().uid();
        assert_eq!(scan_sessions(&root, uid, 0), Vec::new());
    }

    #[test]
    fn assemble_marks_unsupported_and_unreadable() {
        let s = assemble("h1", "macos", 0, Err("no /proc".into()), None);
        assert_eq!(s.host, "h1");
        assert_eq!(s.os, "macos");
        assert_eq!(s.collected_at, "1970-01-01T00:00:00Z");
        assert_eq!(s.claudecat_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(s.build.as_deref(), Some(crate::BUILD_COMMIT));
        assert!(s.status.is_none());
        assert_eq!(s.status_error.as_deref(), Some("no /proc"));
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["sessions_unsupported"], true);
        assert_eq!(v["sessions"], serde_json::json!([]));
    }

    #[test]
    fn assemble_linux_omits_unsupported_flag_and_keeps_status() {
        let status = serde_json::json!({"load_1m": 0.5});
        let s = assemble("h", "linux", 0, Ok(status.clone()), Some(vec![]));
        let v = serde_json::to_value(&s).unwrap();
        assert!(v.get("sessions_unsupported").is_none());
        assert!(v.get("status_error").is_none());
        assert_eq!(v["status"], status);
    }
}
