//! The supervisor-return watch (#16): when the supervisor comes back to the
//! workstation this machine watches, produce ONE return event and deliver a
//! short facts-only summary to the squad's flagship pane (or queue it pending
//! in the coordinator row until the flagship can safely be typed into).
//!
//! Detection is local and opt-in: `~/.config/claudecat/fleet-return.toml`
//! (never in Turso; no file = not enabled, nothing changes). On a
//! Windows+WSL host a sampler reads `GetLastInputInfo`'s tick through
//! `powershell.exe` (idle seconds only — never key contents, mouse position
//! or screen images) and a pure state machine over the sample sequence
//! decides the return. Scheduled wakes, SSH, background tests and the
//! fleet's own automated typing never reset `GetLastInputInfo`, so they are
//! never a return. claudecat does detection, routing, delivery and dedup;
//! project meaning stays with the flagship agent in the pane.
//!
//! Dedup keys on the last-input instant (the event id is its unix time):
//! a local watcher state file (same machine, across watcher restarts) and
//! the coordinator row's `last_return_event_id` (across flagship handovers).
//! AFK is read-only from cort (`cort afk status --format json`, the
//! `fleet_afk` reader): while AFK is in effect nothing is delivered (the
//! summary queues pending); an unknown AFK answer never blocks delivery but
//! is said in the summary. claudecat never writes cort's AFK state.
use crate::fleet_afk::Supervisor;
use crate::fleet_coordinator::{
    CoordinatorItem, ItemStatus, ReturnState, SourceHealth, RETURN_ACKED, RETURN_DELIVERED,
    RETURN_PENDING,
};
use crate::fleet_sessions::printable;
use crate::fleet_store::{Http, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The idle threshold of the local config when the file sets none (minutes).
pub const DEFAULT_IDLE_THRESHOLD_MINUTES: u64 = 10;
/// The poll interval of the local config when the file sets none (seconds).
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 15;
/// How near zero the idle reading must fall to count as resuming, when the
/// config sets none (seconds): well above one poll, far below the threshold
/// a scheduled wake's idle reading never reaches.
pub const DEFAULT_RESUME_IDLE_SECS: u64 = 60;
/// A source whose last success is older than this is called out as stale in
/// the summary (seconds).
pub const SOURCE_STALE_SECS: i64 = 3600;
/// How long one powershell sampling may take.
pub const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one `cort question list` may take.
pub const CORT_READ_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Local config (`fleet-allow.toml`'s precedent: this machine only, never Turso)
// ---------------------------------------------------------------------------

/// `~/.config/claudecat/fleet-return.toml`: whether this machine watches for
/// the supervisor's return, for which squad, and at what idle threshold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnConfig {
    pub enable: bool,
    pub squad: Option<String>,
    pub idle_threshold_minutes: u64,
    pub poll_interval_secs: u64,
    pub resume_idle_secs: u64,
}

impl Default for ReturnConfig {
    fn default() -> Self {
        ReturnConfig {
            enable: false,
            squad: None,
            idle_threshold_minutes: DEFAULT_IDLE_THRESHOLD_MINUTES,
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            resume_idle_secs: DEFAULT_RESUME_IDLE_SECS,
        }
    }
}

impl ReturnConfig {
    pub fn threshold_secs(&self) -> u64 {
        self.idle_threshold_minutes.saturating_mul(60)
    }

    pub fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.poll_interval_secs.max(1))
    }
}

/// Where this machine keeps its return-watch config.
pub fn config_path(home: &str) -> PathBuf {
    PathBuf::from(home).join(".config/claudecat/fleet-return.toml")
}

/// Parse the config file's text. A field the file does not have keeps its
/// default; anything malformed (unknown keys included) is an error.
pub fn parse_config(text: &str) -> Result<ReturnConfig, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        enable: Option<bool>,
        squad: Option<String>,
        idle_threshold_minutes: Option<u64>,
        poll_interval_secs: Option<u64>,
        resume_idle_secs: Option<u64>,
    }
    let malformed = |what: &str| format!("fleet-return.toml is malformed ({what})");
    let file: File = toml::from_str(text).map_err(|e| {
        malformed(&format!(
            "not the expected TOML: {}",
            e.to_string()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        ))
    })?;
    let config = ReturnConfig {
        enable: file.enable.unwrap_or(false),
        squad: file.squad,
        idle_threshold_minutes: file
            .idle_threshold_minutes
            .unwrap_or(DEFAULT_IDLE_THRESHOLD_MINUTES),
        poll_interval_secs: file
            .poll_interval_secs
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
        resume_idle_secs: file.resume_idle_secs.unwrap_or(DEFAULT_RESUME_IDLE_SECS),
    };
    if config.idle_threshold_minutes == 0 {
        return Err(malformed("`idle_threshold_minutes` is 0"));
    }
    if config.poll_interval_secs == 0 {
        return Err(malformed("`poll_interval_secs` is 0"));
    }
    if config.resume_idle_secs >= config.threshold_secs() {
        return Err(malformed(
            "`resume_idle_secs` must be below the idle threshold",
        ));
    }
    if let Some(squad) = &config.squad {
        crate::fleet_sessions::parse_squad(squad).map_err(|e| malformed(&e))?;
    }
    Ok(config)
}

/// The config at `path`: `Ok(None)` where there is no file (not enabled —
/// behaviour is then exactly as before), `Err` where there is one but it
/// cannot be read as meant.
pub fn load_config(path: &Path) -> Result<Option<ReturnConfig>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_config(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!(
            "fleet-return.toml cannot be read ({}): {e}",
            path.display()
        )),
    }
}

// ---------------------------------------------------------------------------
// The watcher state file (same-machine dedup across watcher restarts)
// ---------------------------------------------------------------------------

/// What the local watcher remembers: the last return event it handled, by
/// its natural key. Beside the other per-machine data (`data_dir`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_id: Option<String>,
}

/// The watcher state file in `dir` (the data directory in production).
pub fn state_path_in(dir: &Path) -> PathBuf {
    dir.join("fleet-return-state.json")
}

/// The watcher state file in this machine's data directory.
pub fn state_path() -> PathBuf {
    state_path_in(&crate::data_dir::data_dir())
}

/// The stored watcher state: a missing or unreadable file is a fresh state
/// (the Turso row still dedups across machines and handovers).
pub fn load_watch_state(path: &Path) -> WatchState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Write the watcher state (atomically, in its own directory).
pub fn save_watch_state(path: &Path, state: &WatchState) -> Result<(), String> {
    let text = serde_json::to_string(state).map_err(|e| e.to_string())?;
    crate::data_dir::write_atomic(path, &text).map_err(|e| {
        format!(
            "the return watcher state {} cannot be written ({e})",
            path.display()
        )
    })
}

// ---------------------------------------------------------------------------
// Detection: a pure state machine over the sample sequence
// ---------------------------------------------------------------------------

/// One idle reading: when it was taken (unix seconds), how long the
/// workstation had seen no input then (seconds, from `GetLastInputInfo`'s
/// wrapping tick difference), and that tick itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub at_unix: u64,
    pub idle_secs: u64,
    pub last_input_tick: u32,
}

/// One supervisor return: its natural key is the last-input instant (unix
/// seconds, as a string) — the same physical return always yields the same
/// key, on this machine and in Turso alike.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnEvent {
    pub event_id: String,
    pub event_at_unix: u64,
    /// The last-input tick, unwrapped past the 32-bit wrap.
    pub ext_tick: u64,
}

/// The return detector: a pure function of the sample sequence (and its own
/// state). Armed once the idle reading has reached the threshold — including
/// a watcher that starts while the supervisor is already long gone — it
/// fires once when the idle reading falls back to near zero with a NEW
/// last-input tick (a real input: unlocking counts the same way, and an
/// unlock plus a first action in the same gap is still one tick change, one
/// event). Continuous operating after the return never re-fires: firing
/// disarms until the idle reading reaches the threshold again.
#[derive(Clone, Debug)]
pub struct Detector {
    threshold_secs: u64,
    resume_idle_secs: u64,
    prev_raw: Option<u32>,
    prev_ext: u64,
    away: bool,
    away_tick: Option<u64>,
    emitted_ext: Option<u64>,
}

impl Detector {
    pub fn new(threshold_secs: u64, resume_idle_secs: u64) -> Detector {
        Detector {
            threshold_secs,
            resume_idle_secs,
            prev_raw: None,
            prev_ext: 0,
            away: false,
            away_tick: None,
            emitted_ext: None,
        }
    }

    /// The tick `raw` unwrapped against the previous sample's: the wrapping
    /// delta added to the previous extended tick, so a 32-bit wrap (about
    /// every 49.7 days of uptime) is one continuous count.
    fn unwrap(&mut self, raw: u32) -> u64 {
        let ext = match self.prev_raw {
            None => u64::from(raw),
            Some(prev) => self.prev_ext + u64::from(raw.wrapping_sub(prev)),
        };
        self.prev_raw = Some(raw);
        self.prev_ext = ext;
        ext
    }

    /// Feed one sample; `Some(event)` exactly on the return it completes.
    pub fn step(&mut self, sample: &Sample) -> Option<ReturnEvent> {
        let ext = self.unwrap(sample.last_input_tick);
        if sample.idle_secs >= self.threshold_secs && !self.away {
            self.away = true;
            self.away_tick = Some(ext);
        }
        if self.away
            && sample.idle_secs <= self.resume_idle_secs
            && self.away_tick.is_some_and(|tick| ext > tick)
            && self.emitted_ext != Some(ext)
        {
            self.away = false;
            self.emitted_ext = Some(ext);
            let event_at_unix = sample.at_unix.saturating_sub(sample.idle_secs);
            return Some(ReturnEvent {
                event_id: event_at_unix.to_string(),
                event_at_unix,
                ext_tick: ext,
            });
        }
        None
    }
}

/// The event an explicit `--simulate-return` injects: keyed on `now`, like a
/// detected return keyed on its last-input instant. A test entry point only
/// — it says nothing about detection having seen anything.
pub fn simulated_event(now_unix: u64) -> ReturnEvent {
    ReturnEvent {
        event_id: now_unix.to_string(),
        event_at_unix: now_unix,
        ext_tick: 0,
    }
}

// ---------------------------------------------------------------------------
// Sampling (Windows + WSL only), behind a closure seam
// ---------------------------------------------------------------------------

const POWERSHELL_SCRIPT: &str = r#"
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class LastInput { [StructLayout(LayoutKind.Sequential)] public struct INFO { public uint cbSize; public uint dwTime; } [DllImport("user32.dll")] public static extern bool GetLastInputInfo(ref INFO plii); [DllImport("kernel32.dll")] public static extern uint GetTickCount(); }'
$info = New-Object LastInput+INFO
$info.cbSize = [Runtime.InteropServices.Marshal]::SizeOf($info)
[void][LastInput]::GetLastInputInfo([ref]$info)
$idle = [uint32]([LastInput]::GetTickCount() - $info.dwTime)
Write-Output ("{0} {1}" -f $info.dwTime, $idle)
"#;

/// One powershell answer (`<tick> <idle_ms>`, the wrapping difference
/// computed in powershell) as a sample taken at `at_unix`.
pub fn parse_sample_output(out: &str, at_unix: u64) -> Result<Sample, String> {
    let mut fields = out.split_whitespace();
    let (Some(tick), Some(idle_ms)) = (fields.next(), fields.next()) else {
        return Err("powershell did not answer the last-input tick".to_owned());
    };
    let tick: u32 = tick
        .parse()
        .map_err(|_| "powershell answered a tick that is not a number".to_owned())?;
    let idle_ms: u64 = idle_ms
        .parse()
        .map_err(|_| "powershell answered idle that is not a number".to_owned())?;
    Ok(Sample {
        at_unix,
        idle_secs: idle_ms / 1000,
        last_input_tick: tick,
    })
}

/// The live sampler: `powershell.exe` on this WSL machine, found the way
/// `fleet_wsl` finds it. Only idle seconds are read — no key contents, mouse
/// position or screen image is ever collected.
pub struct PowershellSampler {
    program: PathBuf,
}

impl PowershellSampler {
    pub fn sample(&self) -> Result<Sample, String> {
        let program = self
            .program
            .to_str()
            .ok_or_else(|| "the path of powershell.exe is not UTF-8".to_owned())?;
        match crate::fleet_tmux::run_bounded(
            program,
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                POWERSHELL_SCRIPT,
            ],
            SAMPLE_TIMEOUT,
        ) {
            crate::fleet_tmux::BoundedOutcome::NotFound => {
                Err("powershell.exe is not found".to_owned())
            }
            crate::fleet_tmux::BoundedOutcome::Failed => Err(format!(
                "powershell.exe did not end within {} s",
                SAMPLE_TIMEOUT.as_secs()
            )),
            crate::fleet_tmux::BoundedOutcome::Ran(status, out) => {
                if !status.success() {
                    return Err(match status.code() {
                        Some(code) => format!("powershell.exe exited {code}"),
                        None => "powershell.exe was killed by a signal".to_owned(),
                    });
                }
                parse_sample_output(&out, crate::gate::unix_now())
            }
        }
    }
}

/// The live sampler where this machine can have one: a WSL host with a
/// `powershell.exe` on a mounted Windows drive. `Err` says plainly that the
/// watch is unsupported here — it never pretends to detect.
pub fn live_sampler() -> Result<PowershellSampler, String> {
    if !crate::fleet_wsl::is_wsl_this_machine() {
        return Err(
            "return-watch is unsupported on this host (not Windows+WSL); no detection is faked"
                .to_owned(),
        );
    }
    let mounts = std::fs::read_to_string("/proc/mounts")
        .map_err(|e| format!("cannot read /proc/mounts ({e}): return-watch unsupported"))?;
    let program = crate::fleet_wsl::powershell_in(&mounts, &|p| p.is_file()).ok_or_else(|| {
        "return-watch is unsupported on this host (powershell.exe is on none of the mounted Windows drives); no detection is faked"
            .to_owned()
    })?;
    Ok(PowershellSampler { program })
}

// ---------------------------------------------------------------------------
// cort open questions (read-only; never written)
// ---------------------------------------------------------------------------

/// cort's open questions for this project (`cort question list --open
/// --format json`, the agreed read): their texts, in answer order. Any
/// failure — cort missing, a bad exit, an answer of another shape — is
/// `Err`, and the summary says cort 未決事項未接入 rather than guessing.
pub fn read_cort_open() -> Result<Vec<String>, String> {
    let program = crate::gate::cort_program().to_string_lossy().into_owned();
    match crate::fleet_tmux::run_bounded(
        &program,
        &["question", "list", "--open", "--format", "json"],
        CORT_READ_TIMEOUT,
    ) {
        crate::fleet_tmux::BoundedOutcome::NotFound => Err("cort not found".to_owned()),
        crate::fleet_tmux::BoundedOutcome::Failed => {
            Err("cort did not answer in time or could not be run".to_owned())
        }
        crate::fleet_tmux::BoundedOutcome::Ran(status, _) if !status.success() => {
            Err(match status.code() {
                Some(code) => format!("cort exited {code}"),
                None => "cort was killed by a signal".to_owned(),
            })
        }
        crate::fleet_tmux::BoundedOutcome::Ran(_, out) => parse_cort_open(&out),
    }
}

/// The questions of a `cort question list --open --format json` answer: the
/// `text` (or, where cort spells it so, `question`/`title`) of each entry.
pub fn parse_cort_open(out: &str) -> Result<Vec<String>, String> {
    let wrong = || "cort question list did not answer its questions".to_owned();
    let reply: Value = serde_json::from_str(out).map_err(|_| wrong())?;
    let questions = reply["questions"].as_array().ok_or_else(wrong)?;
    let mut texts = Vec::with_capacity(questions.len());
    for question in questions {
        let text = ["text", "question", "title", "summary"]
            .iter()
            .find_map(|key| question[key].as_str());
        let Some(text) = text else {
            return Err(wrong());
        };
        texts.push(one_line(text));
    }
    Ok(texts)
}

/// `text` on one line: control characters and the summary's own separators
/// (`｜`) become spaces, so a title can never break the one-line summary.
fn one_line(text: &str) -> String {
    printable(text).replace(['\n', '\r', '｜'], " ")
}

fn fmt_time(at: i64) -> String {
    if at >= 0 {
        crate::fleet::rfc3339_utc(at as u64)
    } else {
        at.to_string()
    }
}

// ---------------------------------------------------------------------------
// The summary: facts only, priority first, one line (it is typed into a pane)
// ---------------------------------------------------------------------------

/// What a summary is made of: the squad's coordinator facts at `now`, the
/// cort answer as read, and the AFK note where the supervisor's state could
/// not be told as present.
pub struct SummaryFacts<'a> {
    pub squad: &'a str,
    pub now: i64,
    /// Accepted items updated after this instant count as completed since
    /// the last summary (the last return's time, or the absence window's
    /// start where there was no last summary).
    pub completed_since: i64,
    pub items: &'a [CoordinatorItem],
    pub sources: &'a [SourceHealth],
    pub cort_open: &'a Result<Vec<String>, String>,
    pub afk_note: Option<String>,
}

fn item_title(item: &CoordinatorItem) -> String {
    format!(
        "{}/{} {}",
        item.source,
        item.source_ref,
        one_line(&item.title)
    )
}

/// Build the one-line return summary from facts alone (the flagship agent in
/// the pane supplies the project meaning). Priority first: what needs a
/// person's decision (an overdue due, a waiting-evidence item, a source in
/// error), then what completed since the last summary, then open work by
/// status and what is in progress, then unhealthy sources, then cort's open
/// questions. Missing data is said as missing — never as "no work".
pub fn build_summary(facts: &SummaryFacts) -> String {
    let now = facts.now;
    let mut segments: Vec<String> = vec![format!(
        "監督回來摘要（{}，{}）",
        printable(facts.squad),
        fmt_time(now)
    )];
    // 需要人決定
    let mut decision: Vec<String> = Vec::new();
    for item in facts.items {
        if item.status == ItemStatus::Accepted {
            continue;
        }
        let overdue = item.due_at.is_some_and(|due| due <= now);
        if overdue || item.status == ItemStatus::WaitingEvidence {
            decision.push(item_title(item));
        }
    }
    for source in facts.sources {
        if source.last_error_at.is_some() {
            decision.push(format!(
                "來源 {} error{}",
                printable(&source.source),
                source
                    .last_error_kind
                    .as_ref()
                    .map_or_else(String::new, |kind| format!("（kind={}）", printable(kind)))
            ));
        }
    }
    if !decision.is_empty() {
        segments.push(format!("需要人決定：{}", decision.join("；")));
    }
    // 離席後新完成
    let completed: Vec<String> = facts
        .items
        .iter()
        .filter(|i| i.status == ItemStatus::Accepted && i.updated_at > facts.completed_since)
        .map(item_title)
        .collect();
    if !completed.is_empty() {
        segments.push(format!("離席後新完成：{}", completed.join("；")));
    }
    // 仍未結（依 status），進行中者單列
    for status in [
        ItemStatus::WaitingEvidence,
        ItemStatus::Received,
        ItemStatus::Read,
    ] {
        let titles: Vec<String> = facts
            .items
            .iter()
            .filter(|i| i.status == status)
            .map(item_title)
            .collect();
        if !titles.is_empty() {
            segments.push(format!(
                "未結（{}）：{}",
                status.as_str(),
                titles.join("；")
            ));
        }
    }
    let working: Vec<String> = facts
        .items
        .iter()
        .filter(|i| i.status == ItemStatus::Working)
        .map(item_title)
        .collect();
    if !working.is_empty() {
        segments.push(format!("進行中：{}", working.join("；")));
    }
    // 來源健康：只列有 error 或過舊者；沒有來源就明說無資料
    if facts.sources.is_empty() {
        segments.push("來源：無資料（尚無來源回報）".to_owned());
    } else {
        let mut unhealthy: Vec<String> = Vec::new();
        for source in facts.sources {
            let last_ok = match source.last_ok_at {
                Some(at) => format!("最後成功 {}", fmt_time(at)),
                None => "未曾回報".to_owned(),
            };
            if source.last_error_at.is_some() {
                unhealthy.push(format!(
                    "來源 {} 有 error（{}，{}）",
                    printable(&source.source),
                    source.last_error_kind.as_deref().unwrap_or("-"),
                    last_ok
                ));
            } else if source.last_ok_at.is_none() {
                unhealthy.push(format!(
                    "來源 {} 無資料（未曾回報）",
                    printable(&source.source)
                ));
            } else if source
                .last_ok_at
                .is_some_and(|at| now.saturating_sub(at) > SOURCE_STALE_SECS)
            {
                unhealthy.push(format!(
                    "來源 {} 過舊（{}）",
                    printable(&source.source),
                    last_ok
                ));
            }
        }
        if !unhealthy.is_empty() {
            segments.push(unhealthy.join("；"));
        }
    }
    // cort 未決事項（唯讀）
    match facts.cort_open {
        Ok(questions) if !questions.is_empty() => {
            segments.push(format!(
                "cort 未決事項：{}",
                questions
                    .iter()
                    .map(|q| one_line(q))
                    .collect::<Vec<_>>()
                    .join("；")
            ));
        }
        Ok(_) => segments.push("cort 未決事項：無".to_owned()),
        Err(why) => segments.push(format!("cort 未決事項：未接入（{}）", one_line(why))),
    }
    if let Some(note) = &facts.afk_note {
        segments.push(one_line(note));
    }
    // 無變化時只剩表頭、進行中與尾行；尾行請總管確認已回報
    segments.push(format!(
        "回報後請跑：fleet coordinator return-ack --squad {}",
        printable(facts.squad)
    ));
    segments.join("｜")
}

/// The AFK sentence a summary carries: while AFK is in effect the summary
/// queues (saying so), while it cannot be told it is delivered anyway but
/// said plainly, and while the supervisor is present there is nothing to say.
pub fn afk_note(supervisor: &Supervisor) -> Option<String> {
    match supervisor {
        Supervisor::Afk { .. } => {
            Some("監督 AFK 中，摘要排隊，待明確解除（cort afk off）後交付".to_owned())
        }
        Supervisor::Unknown { reason } => {
            Some(format!("監督 AFK 無法確認（{}）", one_line(reason)))
        }
        Supervisor::Present => None,
    }
}

// ---------------------------------------------------------------------------
// Delivery state machine over the coordinator row (Turso-backed in production)
// ---------------------------------------------------------------------------

/// The return-state store the delivery steps need. Production is the Turso
/// coordinator row (`fleet_coordinator`'s return functions); tests are a
/// fake in memory.
pub trait ReturnStore {
    fn get_return(&self, squad: &str) -> Result<Option<ReturnState>, String>;
    fn record_return(&self, squad: &str, state: &ReturnState, now: i64) -> Result<(), String>;
    fn mark_return(
        &self,
        squad: &str,
        event_id: &str,
        status: &str,
        now: i64,
    ) -> Result<bool, String>;
}

impl<H: Http> ReturnStore for Store<'_, H> {
    fn get_return(&self, squad: &str) -> Result<Option<ReturnState>, String> {
        crate::fleet_coordinator::get_return_state(self, squad)
    }

    fn record_return(&self, squad: &str, state: &ReturnState, now: i64) -> Result<(), String> {
        crate::fleet_coordinator::record_return_state(self, squad, state, now)
    }

    fn mark_return(
        &self,
        squad: &str,
        event_id: &str,
        status: &str,
        now: i64,
    ) -> Result<bool, String> {
        crate::fleet_coordinator::mark_return_status(self, squad, event_id, status, now)
    }
}

/// What handling one return event came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnOutcome {
    /// This event was already the squad's last one (delivered, acked or
    /// pending): nothing typed, nothing written.
    Duplicate,
    /// Recorded pending: AFK in effect, the flagship busy/unwakeable, or the
    /// typer refused. A later tick retries delivery (`try_deliver_pending`).
    Pending,
    /// Typed into the flagship pane: delivered （已通知）.
    Delivered,
}

/// Handle one fresh return event: dedup against the coordinator row, record
/// it pending, then deliver unless AFK is in effect. The summary text is
/// the caller's (`build_summary`); `typer` types it into the flagship pane
/// where that is safe and refuses otherwise.
#[allow(clippy::too_many_arguments)]
pub fn process_event<S: ReturnStore>(
    store: &S,
    squad: &str,
    event: &ReturnEvent,
    summary: &str,
    supervisor: &Supervisor,
    typer: &dyn Fn(&str) -> Result<(), String>,
    now: i64,
) -> Result<ReturnOutcome, String> {
    match store.get_return(squad)? {
        Some(existing) if existing.event_id == event.event_id => {
            return Ok(ReturnOutcome::Duplicate)
        }
        _ => {}
    }
    store.record_return(
        squad,
        &ReturnState {
            event_id: event.event_id.clone(),
            event_at: event.event_at_unix as i64,
            summary: summary.to_owned(),
            summary_at: now,
            status: RETURN_PENDING.to_owned(),
        },
        now,
    )?;
    if supervisor.is_afk() {
        return Ok(ReturnOutcome::Pending);
    }
    match typer(summary) {
        Ok(()) => {
            store.mark_return(squad, &event.event_id, RETURN_DELIVERED, now)?;
            Ok(ReturnOutcome::Delivered)
        }
        Err(_) => Ok(ReturnOutcome::Pending),
    }
}

/// Retry delivery of the squad's pending summary, if one stands and AFK is
/// not in effect: `Some(outcome)` where a pending summary stands, `None`
/// where there is nothing pending (never typed, delivered or acked summaries
/// are not typed again — the handover dedup).
pub fn try_deliver_pending<S: ReturnStore>(
    store: &S,
    squad: &str,
    supervisor: &Supervisor,
    typer: &dyn Fn(&str) -> Result<(), String>,
    now: i64,
) -> Result<Option<ReturnOutcome>, String> {
    let Some(state) = store.get_return(squad)? else {
        return Ok(None);
    };
    if state.status != RETURN_PENDING {
        return Ok(None);
    }
    if supervisor.is_afk() {
        return Ok(Some(ReturnOutcome::Pending));
    }
    match typer(&state.summary) {
        Ok(()) => {
            store.mark_return(squad, &state.event_id, RETURN_DELIVERED, now)?;
            Ok(Some(ReturnOutcome::Delivered))
        }
        Err(_) => Ok(Some(ReturnOutcome::Pending)),
    }
}

/// `fleet coordinator return-ack`: the flagship agent confirms it reported
/// the delivered summary. `Ok(true)` where acked (or already acked — a rerun
/// is a no-op), `Ok(false)` where the squad has no return summary, `Err`
/// where one stands pending (not yet delivered, so nothing to confirm).
pub fn ack_return<S: ReturnStore>(store: &S, squad: &str, now: i64) -> Result<bool, String> {
    let Some(state) = store.get_return(squad)? else {
        return Ok(false);
    };
    match state.status.as_str() {
        RETURN_ACKED => Ok(true),
        RETURN_DELIVERED => {
            store.mark_return(squad, &state.event_id, RETURN_ACKED, now)?;
            Ok(true)
        }
        _ => Err(format!(
            "squad {squad} 的回來摘要尚未交付（pending），無可確認的已回報事項"
        )),
    }
}

/// Assemble a summary for preview (`return-preview`): reads the stored
/// state for the completed-since bound and writes nothing — no record, no
/// mark, no typer. `fallback_since` bounds "newly completed" where there is
/// no last summary (the caller passes the absence window's start).
#[allow(clippy::too_many_arguments)]
pub fn preview_summary<S: ReturnStore>(
    store: &S,
    squad: &str,
    items: &[CoordinatorItem],
    sources: &[SourceHealth],
    cort_open: &Result<Vec<String>, String>,
    supervisor: &Supervisor,
    now: i64,
    fallback_since: i64,
) -> Result<String, String> {
    let completed_since = match store.get_return(squad)? {
        Some(state) => state.event_at,
        None => fallback_since,
    };
    Ok(build_summary(&SummaryFacts {
        squad,
        now,
        completed_since,
        items,
        sources,
        cort_open,
        afk_note: afk_note(supervisor),
    }))
}

// ---------------------------------------------------------------------------
// One event end to end, and the watch loop
// ---------------------------------------------------------------------------

/// Handle one detected (or simulated) event end to end: local dedup first
/// (the watcher state file), then the coordinator-row handling, then the
/// local state saved — so a watcher restart re-detecting the same physical
/// return types nothing, and a pending retry still finds its summary in
/// Turso. The facts are the caller's latest reading.
#[allow(clippy::too_many_arguments)]
pub fn handle_event<S: ReturnStore>(
    store: &S,
    squad: &str,
    event: &ReturnEvent,
    items: &[CoordinatorItem],
    sources: &[SourceHealth],
    cort_open: &Result<Vec<String>, String>,
    supervisor: &Supervisor,
    typer: &dyn Fn(&str) -> Result<(), String>,
    now: i64,
    fallback_since: i64,
    local: &mut WatchState,
    local_path: &Path,
) -> Result<ReturnOutcome, String> {
    if local.last_event_id.as_deref() == Some(event.event_id.as_str()) {
        return Ok(ReturnOutcome::Duplicate);
    }
    let completed_since = match store.get_return(squad)? {
        Some(state) if state.event_id == event.event_id => return Ok(ReturnOutcome::Duplicate),
        Some(state) => state.event_at,
        None => fallback_since,
    };
    let summary = build_summary(&SummaryFacts {
        squad,
        now,
        completed_since,
        items,
        sources,
        cort_open,
        afk_note: afk_note(supervisor),
    });
    let outcome = process_event(store, squad, event, &summary, supervisor, typer, now)?;
    local.last_event_id = Some(event.event_id.clone());
    save_watch_state(local_path, local)?;
    Ok(outcome)
}

/// The facts a return summary is built from: the squad's coordinator items
/// (accepted included) and its source health.
pub type ReturnFacts = (Vec<CoordinatorItem>, Vec<SourceHealth>);

/// What one watch-loop run is given: every machine touch behind a closure,
/// so the loop runs on fakes in tests. `max_ticks: None` loops until killed
/// (Ctrl-C); `Some(n)` stops after `n` ticks (tests).
pub struct WatchDeps<'a> {
    pub sampler: &'a dyn Fn() -> Result<Sample, String>,
    pub typer: &'a dyn Fn(&str) -> Result<(), String>,
    pub supervisor: &'a dyn Fn() -> Supervisor,
    pub cort_open: &'a dyn Fn() -> Result<Vec<String>, String>,
    pub facts: &'a dyn Fn(&str) -> Result<ReturnFacts, String>,
    pub sleep: &'a dyn Fn(Duration),
    pub now: &'a dyn Fn() -> u64,
}

/// The foreground watch loop: sample, detect, handle a return once, and on
/// every tick retry a pending delivery whose conditions may have recovered
/// (the dedup key never changes). Sampling failures are skipped ticks, said
/// on stderr by the caller-shaped `sleep` seam's companion — here they are
/// simply missed polls, retried next tick.
pub fn watch_loop<S: ReturnStore>(
    store: &S,
    squad: &str,
    config: &ReturnConfig,
    deps: &WatchDeps,
    local_path: &Path,
    max_ticks: Option<usize>,
) -> Result<usize, String> {
    let mut detector = Detector::new(config.threshold_secs(), config.resume_idle_secs);
    let mut local = load_watch_state(local_path);
    let mut handled = 0usize;
    let mut tick = 0usize;
    loop {
        tick += 1;
        match (deps.sampler)() {
            Err(e) => {
                eprintln!("fleet coordinator return-watch: 本次取樣失敗（{e}），下一 tick 重試");
            }
            Ok(sample) => {
                if let Some(event) = detector.step(&sample) {
                    let now = (deps.now)() as i64;
                    let (items, sources) = (deps.facts)(squad)?;
                    let cort = (deps.cort_open)();
                    let outcome = handle_event(
                        store,
                        squad,
                        &event,
                        &items,
                        &sources,
                        &cort,
                        &(deps.supervisor)(),
                        deps.typer,
                        now,
                        event.event_at_unix as i64 - config.threshold_secs() as i64,
                        &mut local,
                        local_path,
                    )?;
                    if outcome != ReturnOutcome::Duplicate {
                        handled += 1;
                    }
                }
            }
        }
        if let Err(e) = try_deliver_pending(
            store,
            squad,
            &(deps.supervisor)(),
            deps.typer,
            (deps.now)() as i64,
        ) {
            eprintln!(
                "fleet coordinator return-watch: pending 交付檢查失敗（{e}），下一 tick 重試"
            );
        }
        if max_ticks.is_some_and(|max| tick >= max) {
            break;
        }
        (deps.sleep)(config.poll_interval());
    }
    Ok(handled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_coordinator::ReturnState;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    fn sample(at: u64, idle: u64, tick: u32) -> Sample {
        Sample {
            at_unix: at,
            idle_secs: idle,
            last_input_tick: tick,
        }
    }

    fn run(detector: &mut Detector, samples: &[Sample]) -> Vec<ReturnEvent> {
        samples.iter().filter_map(|s| detector.step(s)).collect()
    }

    #[test]
    fn a_short_absence_is_no_return() {
        // 1: idle never reaches the 10-minute threshold, then activity resumes
        let mut d = Detector::new(600, 60);
        let events = run(
            &mut d,
            &[
                sample(1000, 0, 10),
                sample(1300, 300, 10),
                sample(1400, 0, 400),
                sample(1500, 0, 500),
            ],
        );
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_long_absence_return_fires_once_and_continued_work_never_refires() {
        // 2: idle crosses the threshold, activity resumes, work continues
        let mut d = Detector::new(600, 60);
        let events = run(
            &mut d,
            &[
                sample(1000, 0, 10),
                sample(2000, 700, 10),
                sample(3000, 1200, 10),
                sample(3100, 2, 2000),
                sample(3200, 1, 2100),
                sample(3300, 3, 2200),
            ],
        );
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].event_at_unix, 3098);
        assert_eq!(
            events[0].event_id, "3098",
            "the natural key is the last-input instant"
        );
    }

    #[test]
    fn unlock_and_first_action_together_are_one_event() {
        // 3: unlock (idle resets) and the first action land in one gap
        let mut d = Detector::new(600, 60);
        let events = run(
            &mut d,
            &[
                sample(1000, 3600, 10),
                sample(5000, 0, 2000),
                sample(5001, 1, 2100),
            ],
        );
        assert_eq!(events.len(), 1, "{events:?}");
    }

    #[test]
    fn a_scheduled_wake_ssh_and_background_work_alone_are_no_return() {
        // 4: the machine wakes on a schedule and idle keeps counting (the
        // tick never moves: no local input at all) — no event ever
        let mut d = Detector::new(600, 60);
        let events = run(
            &mut d,
            &[
                sample(1000, 3600, 10),
                sample(2000, 4600, 10),
                sample(5000, 7600, 10),
                sample(9000, 11600, 10),
            ],
        );
        assert!(events.is_empty(), "{events:?}");
        // and a wake whose idle counting merely continues past several polls
        // comes back with a moved tick but never a near-zero idle: still none
        let mut d = Detector::new(600, 60);
        let events = run(
            &mut d,
            &[
                sample(1000, 3600, 10),
                sample(2000, 4600, 500),
                sample(3000, 5600, 900),
            ],
        );
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_watcher_starting_during_a_long_absence_arms_on_its_first_sample() {
        let mut d = Detector::new(600, 60);
        let events = run(&mut d, &[sample(5000, 3600, 10), sample(6000, 5, 3000)]);
        assert_eq!(events.len(), 1, "{events:?}");
    }

    #[test]
    fn the_tick_wrap_is_one_continuous_count() {
        let mut d = Detector::new(600, 60);
        let hi = u32::MAX - 1000;
        let events = run(
            &mut d,
            &[
                sample(1000, 0, hi),
                sample(2000, 3600, hi),
                // the tick wrapped between the polls; activity resumed after it
                sample(3000, 1, 500),
                sample(3100, 2, 700),
            ],
        );
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            events[0].ext_tick,
            u64::from(hi) + 1501,
            "unwrapped past the wrap"
        );
    }

    #[test]
    fn a_second_absence_after_a_return_fires_again() {
        let mut d = Detector::new(600, 60);
        let events = run(
            &mut d,
            &[
                sample(1000, 3600, 10),
                sample(2000, 0, 100),
                sample(3000, 3600, 100),
                sample(4000, 0, 200),
            ],
        );
        assert_eq!(events.len(), 2, "{events:?}");
        assert_ne!(events[0].event_id, events[1].event_id);
    }

    #[test]
    fn config_defaults_missing_file_and_malformed_file() {
        let config = parse_config("enable = true\nsquad = \"bsr\"\n").unwrap();
        assert!(config.enable);
        assert_eq!(config.squad.as_deref(), Some("bsr"));
        assert_eq!(config.idle_threshold_minutes, 10, "the default threshold");
        assert_eq!(config.poll_interval_secs, 15, "the default poll");
        assert!(
            parse_config("nope = 1\n").is_err(),
            "unknown keys are refused"
        );
        assert!(parse_config("idle_threshold_minutes = 0\n").is_err());
        assert!(
            parse_config("idle_threshold_minutes = 1\nresume_idle_secs = 120\n").is_err(),
            "resume at or above the threshold is refused"
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load_config(&config_path(dir.path().to_str().unwrap())).unwrap(),
            None,
            "no file = not enabled"
        );
        assert_eq!(
            config_path("/home/x"),
            PathBuf::from("/home/x/.config/claudecat/fleet-return.toml")
        );
    }

    #[test]
    fn a_powershell_answer_parses_and_garbage_does_not() {
        let s = parse_sample_output("12345 61500\n", 2000).unwrap();
        assert_eq!(s.last_input_tick, 12345);
        assert_eq!(s.idle_secs, 61);
        assert_eq!(s.at_unix, 2000);
        assert!(parse_sample_output("hello\n", 0).is_err());
        assert!(parse_sample_output("1 x\n", 0).is_err());
    }

    #[test]
    fn cort_open_questions_parse_and_other_shapes_do_not() {
        assert_eq!(
            parse_cort_open(r#"{"questions":[{"text":"要選 A 還是 B？"}]}"#).unwrap(),
            ["要選 A 還是 B？"]
        );
        assert_eq!(
            parse_cort_open(r#"{"questions":[]}"#).unwrap(),
            Vec::<String>::new()
        );
        assert!(parse_cort_open("{}").is_err());
        assert!(parse_cort_open("not json").is_err());
        assert!(parse_cort_open(r#"{"questions":[{}]}"#).is_err());
    }

    fn item(
        status: ItemStatus,
        source_ref: &str,
        updated_at: i64,
        due_at: Option<i64>,
    ) -> CoordinatorItem {
        CoordinatorItem {
            squad: "bsr".into(),
            source: "jira".into(),
            source_ref: source_ref.into(),
            title: format!("title {source_ref}"),
            owner: "gpu/main".into(),
            status,
            next_step: None,
            due_at,
            evidence: None,
            last_seen_at: updated_at,
            created_at: updated_at,
            updated_at,
        }
    }

    fn source(name: &str, last_ok: Option<i64>, last_err: Option<i64>) -> SourceHealth {
        SourceHealth {
            source: name.into(),
            last_ok_at: last_ok,
            last_error_at: last_err,
            last_error_kind: last_err.map(|_| "login_expired".into()),
        }
    }

    #[test]
    fn the_summary_leads_with_decisions_then_completion_then_work() {
        let now = 1_700_000_000;
        let items = vec![
            item(ItemStatus::Accepted, "T-done-new", now - 100, None),
            item(ItemStatus::Accepted, "T-done-old", now - 100_000, None),
            item(ItemStatus::WaitingEvidence, "T-wait", now - 100, None),
            item(ItemStatus::Received, "T-overdue", now - 100, Some(now - 10)),
            item(ItemStatus::Working, "T-work", now - 100, None),
            item(ItemStatus::Read, "T-read", now - 100, None),
        ];
        let sources = vec![
            source("jira", Some(now - 7200), None),
            source("aib:x", None, Some(now - 60)),
        ];
        let cort = Ok(vec!["要選 A 還是 B？".to_owned()]);
        let facts = SummaryFacts {
            squad: "bsr",
            now,
            completed_since: now - 3600,
            items: &items,
            sources: &sources,
            cort_open: &cort,
            afk_note: None,
        };
        let text = build_summary(&facts);
        assert!(!text.contains('\n'), "one line, typed into a pane: {text}");
        let need = text.find("需要人決定").expect("the decision segment");
        let done = text.find("離席後新完成").expect("the completion segment");
        let work = text.find("進行中").expect("the working segment");
        assert!(need < done && done < work, "priority order: {text}");
        assert!(
            text.contains("T-wait") && text.contains("T-overdue"),
            "{text}"
        );
        assert!(
            text.contains("T-done-new") && !text.contains("T-done-old"),
            "{text}"
        );
        assert!(text.contains("T-work") && text.contains("T-read"), "{text}");
        assert!(
            text.contains("jira") && text.contains("過舊"),
            "stale source named: {text}"
        );
        assert!(
            text.contains("aib:x") && text.contains("未曾回報"),
            "missing data said plainly: {text}"
        );
        assert!(text.contains("要選 A 還是 B？"), "{text}");
        assert!(
            text.ends_with("fleet coordinator return-ack --squad bsr"),
            "the ack instruction tails the summary: {text}"
        );
    }

    #[test]
    fn the_summary_says_missing_cort_and_missing_sources_and_stays_short_when_nothing_changed() {
        let now = 1_700_000_000;
        let items = vec![item(ItemStatus::Working, "T-work", now - 100, None)];
        let cort = Err("cort not found".to_owned());
        let facts = SummaryFacts {
            squad: "bsr",
            now,
            completed_since: now - 3600,
            items: &items,
            sources: &[],
            cort_open: &cort,
            afk_note: afk_note(&Supervisor::Unknown {
                reason: "cort not found".to_owned(),
            }),
        };
        let text = build_summary(&facts);
        assert!(text.contains("cort 未決事項：未接入"), "{text}");
        assert!(text.contains("來源：無資料（尚無來源回報）"), "{text}");
        assert!(text.contains("AFK 無法確認"), "unknown AFK is said: {text}");
        assert!(
            !text.contains("離席後新完成"),
            "no completion, no segment: {text}"
        );
        assert!(!text.contains("需要人決定"), "{text}");
        assert!(
            text.contains("進行中：jira/T-work"),
            "only the running work: {text}"
        );
    }

    #[derive(Default)]
    struct FakeStore {
        state: RefCell<Option<ReturnState>>,
        records: Cell<usize>,
        marks: Cell<usize>,
    }

    impl FakeStore {
        fn seed(&self, state: ReturnState) {
            *self.state.borrow_mut() = Some(state);
        }
    }

    impl ReturnStore for FakeStore {
        fn get_return(&self, _squad: &str) -> Result<Option<ReturnState>, String> {
            Ok(self.state.borrow().clone())
        }

        fn record_return(
            &self,
            _squad: &str,
            state: &ReturnState,
            _now: i64,
        ) -> Result<(), String> {
            self.records.set(self.records.get() + 1);
            *self.state.borrow_mut() = Some(state.clone());
            Ok(())
        }

        fn mark_return(
            &self,
            _squad: &str,
            event_id: &str,
            status: &str,
            _now: i64,
        ) -> Result<bool, String> {
            self.marks.set(self.marks.get() + 1);
            let mut state = self.state.borrow_mut();
            match state.as_mut() {
                Some(s) if s.event_id == event_id => {
                    s.status = status.to_owned();
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
    }

    fn event(id: &str, at: u64) -> ReturnEvent {
        ReturnEvent {
            event_id: id.to_owned(),
            event_at_unix: at,
            ext_tick: 7,
        }
    }

    #[test]
    fn a_busy_flagship_queues_pending_then_a_later_tick_delivers_once() {
        // 6: busy → nothing typed, pending stands; idle later → delivered once
        let store = FakeStore::default();
        let typed = RefCell::new(Vec::<String>::new());
        let busy: &dyn Fn(&str) -> Result<(), String> = &|_| Err("skip:codex-busy".to_owned());
        let outcome = process_event(
            &store,
            "bsr",
            &event("100", 100),
            "summary",
            &Supervisor::Present,
            busy,
            200,
        )
        .unwrap();
        assert_eq!(outcome, ReturnOutcome::Pending);
        assert_eq!(
            store.state.borrow().as_ref().unwrap().status,
            RETURN_PENDING
        );
        assert!(typed.borrow().is_empty());
        // still busy: another tick tries and stays pending
        assert_eq!(
            try_deliver_pending(&store, "bsr", &Supervisor::Present, busy, 300).unwrap(),
            Some(ReturnOutcome::Pending)
        );
        // idle now: delivered, and never typed again afterwards
        let idle: &dyn Fn(&str) -> Result<(), String> = &|text| {
            typed.borrow_mut().push(text.to_owned());
            Ok(())
        };
        assert_eq!(
            try_deliver_pending(&store, "bsr", &Supervisor::Present, idle, 400).unwrap(),
            Some(ReturnOutcome::Delivered)
        );
        assert_eq!(typed.borrow().as_slice(), ["summary"]);
        assert_eq!(
            try_deliver_pending(&store, "bsr", &Supervisor::Present, idle, 500).unwrap(),
            None,
            "delivered is not re-typed"
        );
        assert_eq!(typed.borrow().len(), 1);
    }

    #[test]
    fn afk_queues_without_typing_and_delivery_waits_for_the_explicit_off() {
        // 8: AFK in effect → queued, no typing; only a present reading delivers.
        // Unknown AFK never blocks, but is the summary's to say (tested above).
        let store = FakeStore::default();
        let typed = Cell::new(0usize);
        let typer: &dyn Fn(&str) -> Result<(), String> = &|_| {
            typed.set(typed.get() + 1);
            Ok(())
        };
        let afk = Supervisor::Afk {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        let outcome = process_event(
            &store,
            "bsr",
            &event("100", 100),
            "summary",
            &afk,
            typer,
            200,
        )
        .unwrap();
        assert_eq!(outcome, ReturnOutcome::Pending);
        assert_eq!(typed.get(), 0, "nothing typed while AFK");
        assert_eq!(
            try_deliver_pending(&store, "bsr", &afk, typer, 300).unwrap(),
            Some(ReturnOutcome::Pending)
        );
        assert_eq!(typed.get(), 0);
        assert_eq!(
            try_deliver_pending(&store, "bsr", &Supervisor::Present, typer, 400).unwrap(),
            Some(ReturnOutcome::Delivered)
        );
        assert_eq!(typed.get(), 1);
        // unknown AFK: delivery goes ahead on a fresh event
        let store2 = FakeStore::default();
        let unknown = Supervisor::Unknown {
            reason: "cort not found".to_owned(),
        };
        assert_eq!(
            process_event(&store2, "bsr", &event("9", 9), "s", &unknown, typer, 100).unwrap(),
            ReturnOutcome::Delivered
        );
    }

    #[test]
    fn a_delivered_event_is_not_resent_after_a_flagship_handover() {
        // 7: delivered under one flagship; the flagship changes; neither a
        // fresh process attempt nor a pending retry types it again.
        let store = FakeStore::default();
        let first = Cell::new(0usize);
        let second = Cell::new(0usize);
        let typer1: &dyn Fn(&str) -> Result<(), String> = &|_| {
            first.set(first.get() + 1);
            Ok(())
        };
        let typer2: &dyn Fn(&str) -> Result<(), String> = &|_| {
            second.set(second.get() + 1);
            Ok(())
        };
        assert_eq!(
            process_event(
                &store,
                "bsr",
                &event("100", 100),
                "summary",
                &Supervisor::Present,
                typer1,
                200
            )
            .unwrap(),
            ReturnOutcome::Delivered
        );
        assert_eq!(
            process_event(
                &store,
                "bsr",
                &event("100", 100),
                "summary",
                &Supervisor::Present,
                typer2,
                300
            )
            .unwrap(),
            ReturnOutcome::Duplicate
        );
        assert_eq!(
            try_deliver_pending(&store, "bsr", &Supervisor::Present, typer2, 400).unwrap(),
            None
        );
        assert_eq!(first.get(), 1);
        assert_eq!(
            second.get(),
            0,
            "the new flagship is never sent the same event"
        );
    }

    #[test]
    fn ack_moves_delivered_to_acked_and_a_pending_summary_cannot_be_acked() {
        let store = FakeStore::default();
        store.seed(ReturnState {
            event_id: "100".into(),
            event_at: 100,
            summary: "summary".into(),
            summary_at: 200,
            status: RETURN_PENDING.into(),
        });
        assert!(
            ack_return(&store, "bsr", 300).is_err(),
            "pending is not ackable"
        );
        let mut delivered = store.state.borrow().clone().unwrap();
        delivered.status = RETURN_DELIVERED.into();
        store.seed(delivered);
        assert!(ack_return(&store, "bsr", 400).unwrap());
        assert_eq!(store.state.borrow().as_ref().unwrap().status, RETURN_ACKED);
        assert!(
            ack_return(&store, "bsr", 500).unwrap(),
            "a rerun is a no-op"
        );
        let empty = FakeStore::default();
        assert!(!ack_return(&empty, "bsr", 600).unwrap());
    }

    #[test]
    fn preview_assembles_without_touching_any_state() {
        // 9: return-preview reads and builds; it writes nothing and types nothing
        let store = FakeStore::default();
        store.seed(ReturnState {
            event_id: "100".into(),
            event_at: 100,
            summary: "old".into(),
            summary_at: 100,
            status: RETURN_DELIVERED.into(),
        });
        let items = vec![item(ItemStatus::Working, "T-1", 150, None)];
        let cort = Ok(Vec::new());
        let text = preview_summary(
            &store,
            "bsr",
            &items,
            &[],
            &cort,
            &Supervisor::Present,
            1000,
            0,
        )
        .unwrap();
        assert!(text.contains("T-1"), "{text}");
        assert_eq!(store.records.get(), 0, "preview records nothing");
        assert_eq!(store.marks.get(), 0, "preview marks nothing");
        assert_eq!(
            store.state.borrow().as_ref().unwrap().event_id,
            "100",
            "the stored state stands"
        );
    }

    #[test]
    fn the_watch_loop_queues_while_busy_delivers_when_idle_and_dedups_a_restart() {
        // 6 + local dedup, end to end over fake samples
        let dir = tempfile::tempdir().unwrap();
        let path = state_path_in(dir.path());
        let store = FakeStore::default();
        let config = ReturnConfig {
            enable: true,
            squad: Some("bsr".into()),
            idle_threshold_minutes: 10,
            poll_interval_secs: 15,
            resume_idle_secs: 60,
        };
        let samples = RefCell::new(VecDeque::from([
            sample(1000, 3600, 10),
            sample(2000, 1, 500),
            sample(2100, 2, 600),
            sample(2200, 3, 700),
        ]));
        let sampler: &dyn Fn() -> Result<Sample, String> = &|| {
            samples
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| "no more samples".to_owned())
        };
        let fail_first = Cell::new(true);
        let typed = RefCell::new(Vec::<String>::new());
        let typer: &dyn Fn(&str) -> Result<(), String> = &|text| {
            if fail_first.replace(false) {
                return Err("skip:codex-busy".to_owned());
            }
            typed.borrow_mut().push(text.to_owned());
            Ok(())
        };
        let deps = WatchDeps {
            sampler,
            typer,
            supervisor: &|| Supervisor::Present,
            cort_open: &|| Ok(Vec::new()),
            facts: &|_squad| Ok((Vec::new(), Vec::new())),
            sleep: &|_| {},
            now: &|| 5000,
        };
        let handled = watch_loop(&store, "bsr", &config, &deps, &path, Some(4)).unwrap();
        assert_eq!(handled, 1);
        assert_eq!(typed.borrow().len(), 1, "the retry typed it exactly once");
        assert_eq!(
            store.state.borrow().as_ref().unwrap().status,
            RETURN_DELIVERED
        );
        assert_eq!(
            load_watch_state(&path).last_event_id.as_deref(),
            Some("1999"),
            "the local state remembers the event"
        );
        // a watcher restart re-detecting the same physical return: nothing typed
        let samples2 = RefCell::new(VecDeque::from([
            sample(1000, 3600, 10),
            sample(2000, 1, 500),
        ]));
        let sampler2: &dyn Fn() -> Result<Sample, String> = &|| {
            samples2
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| "no more samples".to_owned())
        };
        let typed2 = Cell::new(0usize);
        let typer2: &dyn Fn(&str) -> Result<(), String> = &|_| {
            typed2.set(typed2.get() + 1);
            Ok(())
        };
        let deps2 = WatchDeps {
            sampler: sampler2,
            typer: typer2,
            supervisor: &|| Supervisor::Present,
            cort_open: &|| Ok(Vec::new()),
            facts: &|_squad| Ok((Vec::new(), Vec::new())),
            sleep: &|_| {},
            now: &|| 5000,
        };
        let handled = watch_loop(&store, "bsr", &config, &deps2, &path, Some(2)).unwrap();
        assert_eq!(handled, 0, "the same return is not handled twice");
        assert_eq!(typed2.get(), 0);
    }

    #[test]
    fn the_watch_loop_never_types_while_afk() {
        // 8, in the loop: samples return, AFK stands, nothing is typed and
        // the summary waits pending; a later present reading delivers it.
        let dir = tempfile::tempdir().unwrap();
        let path = state_path_in(dir.path());
        let store = FakeStore::default();
        let config = ReturnConfig::default();
        let samples = RefCell::new(VecDeque::from([
            sample(1000, 3600, 10),
            sample(2000, 1, 500),
            sample(2100, 2, 600),
        ]));
        let sampler: &dyn Fn() -> Result<Sample, String> = &|| {
            samples
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| "no more samples".to_owned())
        };
        let typed = Cell::new(0usize);
        let typer: &dyn Fn(&str) -> Result<(), String> = &|_| {
            typed.set(typed.get() + 1);
            Ok(())
        };
        let afk = || Supervisor::Afk {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        let deps = WatchDeps {
            sampler,
            typer,
            supervisor: &afk,
            cort_open: &|| Ok(Vec::new()),
            facts: &|_squad| Ok((Vec::new(), Vec::new())),
            sleep: &|_| {},
            now: &|| 5000,
        };
        watch_loop(&store, "bsr", &config, &deps, &path, Some(3)).unwrap();
        assert_eq!(typed.get(), 0);
        assert_eq!(
            store.state.borrow().as_ref().unwrap().status,
            RETURN_PENDING
        );
        assert_eq!(
            try_deliver_pending(&store, "bsr", &Supervisor::Present, typer, 9000).unwrap(),
            Some(ReturnOutcome::Delivered)
        );
        assert_eq!(typed.get(), 1);
    }
}
