//! `claudecat fleet wake-timer`: a machine allowed to sleep wakes itself on a schedule and
//! does one round. The fleet setting (`wake_timer:<host>` in `claudecat_fleet_settings`) is
//! written from any machine; `install` on the machine itself registers one Windows task
//! that wakes it at `from` on the chosen days and repeats every N minutes until `to`, and
//! runs `claudecat fleet wake-timer round` inside WSL, which records the last wake and
//! starts one `claudecat-fleet-ensure` round. Nothing keeps the machine awake and no power
//! setting is changed. Everything of Windows goes through `Windows` (`fleet_wsl`).
use crate::fleet_ensure::Clock;
use crate::fleet_report::local_time;
use crate::fleet_sessions::printable;
use crate::fleet_store::WakeRecord;
use crate::fleet_wsl::Windows;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// The task `install` registers and `uninstall` removes.
pub const TASK: &str = "claudecat-wake-timer";

/// What a round has the user's manager run, in a transient unit of its own and waited for:
/// `claudecat fleet ensure`, the one the patrol runs. Not `claudecat-fleet-ensure.service`:
/// that one is for a boot (`--boot`), and each start of it posts a boot report and may tell the
/// sessions that the machine has just restarted, which a machine that only slept has not.
/// 3, 4 and 5 are answers that ask for a person, not failures (as in the README's unit);
/// `RuntimeMaxSec` ends one that hangs, at the round's own total.
fn ensure_unit_args(claudecat: &str) -> Vec<String> {
    [
        "--user",
        "--quiet",
        "--wait",
        "--collect",
        "--description=claudecat wake-timer: fleet ensure",
        "--property=SuccessExitStatus=3 4 5",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([format!(
        "--property=RuntimeMaxSec={}",
        ROUND_TOTAL.as_secs()
    )])
    .chain(["--", claudecat, "fleet", "ensure"].map(str::to_owned))
    .collect()
}
/// `status`/`install`/`uninstall`: something needs a person (the same exit as wsl-keepalive).
pub const NEEDS_PERSON_EXIT: i32 = 3;
/// Every subcommand on a machine that is no WSL (macOS, plain Linux).
pub const NOT_WSL_EXIT: i32 = 2;
/// One reading of Windows outside a round (`install`/`status`/`uninstall`).
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
/// A round waits for its ensure at most this long in all, the record before it included:
/// the readings and the record share the first `RECORD_FOR` of it (one deadline, see
/// `round_within`), and the ensure gets what is left of this.
pub const ROUND_TOTAL: Duration = Duration::from_secs(15 * 60);
/// The first stage of a round -- the two Windows readings, the record and its retries --
/// shares this one deadline: each call gets what is left of it, never a fresh one, and
/// none starts once it is spent. Inside `ROUND_TOTAL`.
pub const RECORD_FOR: Duration = Duration::from_secs(60);
/// The stage after the ensure: the second reading and the record it may write share this
/// one deadline of their own. `ROUND_TOTAL + AFTER_ENSURE_FOR` (17 minutes) stays below
/// the task's execution time limit (`EXECUTION_LIMIT_MINS`, 20 minutes) with room to
/// spare, so a round runs out its own budgets rather than being cut off by Windows.
pub const AFTER_ENSURE_FOR: Duration = Duration::from_secs(2 * 60);

/// How far the wall clock must have gone apart from the time that passed, between a round's
/// two records, to count as set right in between. Less than that cannot put a record before
/// the one of the round before it; one record too many costs nothing.
const CLOCK_STEP_SECS: u64 = 30;
const RECORD_POLL: Duration = Duration::from_secs(5);
/// The task's execution time limit.
const EXECUTION_LIMIT_MINS: u64 = 20;
/// How much of a Windows string (a device name, a timer owner) is shown.
const SHOWN_MAX: usize = 80;

const HYBRID_SLEEP_SETTING: &str = "94ac6d29-73ce-41a6-809f-6363ba21b47e";
const WAKE_TIMERS_SETTING: &str = "bd3b718a-0680-4d9d-8ab2-e1d2b4ac806d";
const UNATTENDED_SLEEP_SETTING: &str = "7bc4a2f9-d8fc-4469-b07b-33eb785aaca0";
const SLEEP_SETTING: &str = "29f6c1db-86da-48c5-9fdb-f2b67b1f44da";
const HIBERNATE_SETTING: &str = "9d7815a6-7ee4-497e-8888-515a05f02364";

/// The setting key of `host` in `claudecat_fleet_settings`.
pub fn setting_key(host: &str) -> String {
    format!("wake_timer:{host}")
}

/// A day of the week, Monday first: the order ranges expand in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Day {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Day {
    fn parse(word: &str) -> Option<Day> {
        match word.to_ascii_lowercase().as_str() {
            "mon" => Some(Day::Mon),
            "tue" => Some(Day::Tue),
            "wed" => Some(Day::Wed),
            "thu" => Some(Day::Thu),
            "fri" => Some(Day::Fri),
            "sat" => Some(Day::Sat),
            "sun" => Some(Day::Sun),
            _ => None,
        }
    }

    /// The stored/displayed word.
    pub fn name(self) -> &'static str {
        match self {
            Day::Mon => "mon",
            Day::Tue => "tue",
            Day::Wed => "wed",
            Day::Thu => "thu",
            Day::Fri => "fri",
            Day::Sat => "sat",
            Day::Sun => "sun",
        }
    }

    fn ps_name(self) -> &'static str {
        match self {
            Day::Mon => "Monday",
            Day::Tue => "Tuesday",
            Day::Wed => "Wednesday",
            Day::Thu => "Thursday",
            Day::Fri => "Friday",
            Day::Sat => "Saturday",
            Day::Sun => "Sunday",
        }
    }

    /// Its bit in a weekly trigger's `DaysOfWeek` flags (Sunday is 1).
    fn mask(self) -> u64 {
        match self {
            Day::Mon => 2,
            Day::Tue => 4,
            Day::Wed => 8,
            Day::Thu => 16,
            Day::Fri => 32,
            Day::Sat => 64,
            Day::Sun => 1,
        }
    }

    fn ordinal(self) -> u64 {
        match self {
            Day::Mon => 0,
            Day::Tue => 1,
            Day::Wed => 2,
            Day::Thu => 3,
            Day::Fri => 4,
            Day::Sat => 5,
            Day::Sun => 6,
        }
    }

    fn from_ordinal(n: u64) -> Day {
        match n {
            0 => Day::Mon,
            1 => Day::Tue,
            2 => Day::Wed,
            3 => Day::Thu,
            4 => Day::Fri,
            5 => Day::Sat,
            _ => Day::Sun,
        }
    }
}

/// The days as given: `mon-fri`, `mon,wed,fri`, or one day; each comma item a day or a
/// `lo-hi` range in week order. An empty item, an unknown word, a backwards range or a day
/// named twice is refused.
pub fn parse_days_arg(given: &str) -> Result<Vec<Day>, String> {
    let refuse = |why: &str| format!("the days `{}` {why}", printable(given));
    if given.is_empty() {
        return Err(refuse("are empty"));
    }
    let mut days: Vec<Day> = Vec::new();
    for item in given.split(',') {
        if item.is_empty() {
            return Err(refuse("hold an empty item"));
        }
        let mut add = |day: Day| -> Result<(), String> {
            if days.contains(&day) {
                return Err(refuse(&format!("name {} twice", printable(day.name()))));
            }
            days.push(day);
            Ok(())
        };
        if let Some((lo, hi)) = item.split_once('-') {
            if hi.contains('-') {
                return Err(refuse("are not a day or a lo-hi range"));
            }
            let (Some(lo), Some(hi)) = (Day::parse(lo), Day::parse(hi)) else {
                return Err(refuse(
                    "hold a word that is no day (mon tue wed thu fri sat sun)",
                ));
            };
            if lo.ordinal() > hi.ordinal() {
                return Err(refuse("hold a range backwards"));
            }
            for n in lo.ordinal()..=hi.ordinal() {
                add(Day::from_ordinal(n))?;
            }
        } else {
            let Some(day) = Day::parse(item) else {
                return Err(refuse(
                    "hold a word that is no day (mon tue wed thu fri sat sun)",
                ));
            };
            add(day)?;
        }
    }
    days.sort();
    Ok(days)
}

/// `HH:MM` strict (two digits, colon, two digits), as minutes after midnight.
pub fn parse_hhmm(given: &str, what: &str) -> Result<u16, String> {
    let refuse = || {
        format!(
            "the {what} `{}` is not HH:MM (00:00-23:59)",
            printable(given)
        )
    };
    let b = given.as_bytes();
    if b.len() != 5
        || b[2] != b':'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 2 || c.is_ascii_digit())
    {
        return Err(refuse());
    }
    let hours: u16 = given[..2].parse().map_err(|_| refuse())?;
    let minutes: u16 = given[3..].parse().map_err(|_| refuse())?;
    if hours > 23 || minutes > 59 {
        return Err(refuse());
    }
    Ok(hours * 60 + minutes)
}

fn hhmm(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// One host's scheduled-wake setting. All four parts are required; there is no default
/// anywhere: the days, the window `from`-`to` (Asia/Taipei) and the repetition `every`
/// minutes, at least 5, no more than the window and dividing it exactly, so the last
/// start is at `to` -- a last start before `to` would silently shorten the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeTimerSetting {
    pub days: Vec<Day>,
    pub from_min: u16,
    pub to_min: u16,
    pub every: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSetting {
    days: Vec<String>,
    from: String,
    to: String,
    every: u32,
}

impl WakeTimerSetting {
    /// As `set` takes them: every part validated, nothing defaulted.
    pub fn parse_args(
        days: &str,
        from: &str,
        to: &str,
        every: &str,
    ) -> Result<WakeTimerSetting, String> {
        let days = parse_days_arg(days)?;
        let from_min = parse_hhmm(from, "from")?;
        let to_min = parse_hhmm(to, "to")?;
        let every: u32 = every
            .parse()
            .map_err(|_| format!("every `{}` is not a number of minutes", printable(every)))?;
        WakeTimerSetting::from_parts(days, from_min, to_min, every)
    }

    fn from_parts(
        days: Vec<Day>,
        from_min: u16,
        to_min: u16,
        every: u32,
    ) -> Result<WakeTimerSetting, String> {
        if days.is_empty() {
            return Err("no day is given".to_owned());
        }
        let mut sorted = days.clone();
        sorted.sort();
        sorted.dedup();
        if sorted.len() != days.len() {
            return Err("a day is named twice".to_owned());
        }
        if from_min >= to_min {
            return Err(format!(
                "from {} must be before to {}",
                hhmm(from_min),
                hhmm(to_min)
            ));
        }
        let window = u32::from(to_min - from_min);
        if every < 5 {
            return Err(format!("every {every} is below 5 minutes"));
        }
        if every > window {
            return Err(format!(
                "every {every} is more than the from-to window of {window} minutes"
            ));
        }
        if window % every != 0 {
            let last = from_min + ((window / every) * every) as u16;
            return Err(format!(
                "every {every} does not divide the {}-{} window of {window} minutes: the last start would be {}, not to {}",
                hhmm(from_min),
                hhmm(to_min),
                hhmm(last),
                hhmm(to_min)
            ));
        }
        Ok(WakeTimerSetting {
            days: sorted,
            from_min,
            to_min,
            every,
        })
    }

    /// The stored value parsed, held to the same rules as `set` took it by.
    pub fn from_value(value: &str) -> Result<WakeTimerSetting, String> {
        let stored: StoredSetting = serde_json::from_str(value)
            .map_err(|_| "the stored wake-timer value is not the JSON of a setting".to_owned())?;
        let mut days = Vec::new();
        for word in &stored.days {
            let Some(day) = Day::parse(word) else {
                return Err(format!(
                    "the stored wake-timer value holds `{}` which is no day",
                    printable(word)
                ));
            };
            days.push(day);
        }
        let from_min = parse_hhmm(&stored.from, "from")?;
        let to_min = parse_hhmm(&stored.to, "to")?;
        WakeTimerSetting::from_parts(days, from_min, to_min, stored.every)
            .map_err(|e| format!("the stored wake-timer value is not usable: {e}"))
    }

    /// The setting as the JSON value stored under its key.
    pub fn to_value(&self) -> Value {
        json!({
            "days": self.days.iter().map(|d| d.name()).collect::<Vec<_>>(),
            "from": hhmm(self.from_min),
            "to": hhmm(self.to_min),
            "every": self.every,
        })
    }

    pub fn to_json_string(&self) -> String {
        self.to_value().to_string()
    }

    pub fn from_hhmm(&self) -> String {
        hhmm(self.from_min)
    }

    pub fn to_hhmm(&self) -> String {
        hhmm(self.to_min)
    }

    /// The days compressed: a run of two or more as `mon-fri`, a lone day alone.
    pub fn display_days(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut i = 0;
        while i < self.days.len() {
            let mut j = i;
            while j + 1 < self.days.len()
                && self.days[j + 1].ordinal() == self.days[j].ordinal() + 1
            {
                j += 1;
            }
            if j > i {
                parts.push(format!("{}-{}", self.days[i].name(), self.days[j].name()));
            } else {
                parts.push(self.days[i].name().to_owned());
            }
            i = j + 1;
        }
        parts.join(",")
    }

    /// The window in minutes.
    pub fn window_minutes(&self) -> u32 {
        u32::from(self.to_min - self.from_min)
    }

    /// The repetition duration of the weekly trigger, in minutes: one past `to`, so the
    /// repetition that starts at `to` is inside it (one ending exactly at `to` would lose it).
    pub fn repetition_duration_minutes(&self) -> u32 {
        self.window_minutes() + 1
    }

    /// Every start of a day, in minutes after midnight, from `from` to `to` inclusive.
    pub fn starts(&self) -> Vec<u16> {
        let mut out = Vec::new();
        let mut at = self.from_min;
        while at <= self.to_min {
            out.push(at);
            match at.checked_add(u16::try_from(self.every).unwrap_or(u16::MAX)) {
                Some(next) if next > at => at = next,
                _ => break,
            }
        }
        out
    }

    /// The `DaysOfWeek` flags of the weekly trigger.
    pub fn days_mask(&self) -> u64 {
        self.days.iter().map(|d| d.mask()).sum()
    }
}

/// The argument of the task's action: `conhost.exe` runs it headless, and every word in it
/// is space-free (PowerShell 5 splits a quoted argument with spaces at `wsl.exe`).
pub fn action_arguments(distro: &str, user: &str, program: &str) -> String {
    format!("--headless wsl.exe -d {distro} -u {user} -e {program} fleet wake-timer round")
}

/// Whether `program` may be written into the task: an absolute path of nothing but
/// `[A-Za-z0-9._/-]`.
fn check_program(program: &str) -> Result<(), String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-');
    if !program.starts_with('/') || program.is_empty() || !program.bytes().all(plain) {
        return Err(format!(
            "the claudecat path `{}` is not an absolute path of A-Z a-z 0-9 . _ / -",
            printable(program)
        ));
    }
    Ok(())
}

/// The elevated-free registration script of `install`: one task, `WakeToRun` on, an
/// interactive limited principal as the current user, a weekly trigger at `from` on the
/// days repeated every N minutes for the window plus one minute. The repetition is built
/// on a one-off trigger and copied onto the weekly one (`-Weekly` with repetition is an
/// ambiguous parameter set in PowerShell 5), and its `StopAtDurationEnd` is turned off so
/// a round still running when the window ends is not cut off. Whether Windows refused as
/// an administrator would be asked is told by the script itself (`denied`), never by the
/// words of a message, which need not be English. No double quote in it: it goes as one
/// `-Command` argument, and no elevation is ever asked.
const REGISTER_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$name = 'claudecat-wake-timer'
$answer = @{ ok = $false; error = $null; denied = $false }
try {
    $action = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument '@ARGUMENTS@'
    $at = Get-Date -Hour @HOUR@ -Minute @MINUTE@ -Second 0
    $trigger = New-ScheduledTaskTrigger -Weekly -DaysOfWeek @DAYS@ -At $at
    $trigger.Repetition = (New-ScheduledTaskTrigger -Once -At $at -RepetitionInterval (New-TimeSpan -Minutes @EVERY@) -RepetitionDuration (New-TimeSpan -Minutes @DURATION@)).Repetition
    $trigger.Repetition.StopAtDurationEnd = $false
    $principal = New-ScheduledTaskPrincipal -UserId ($env:USERDOMAIN + '\' + $env:USERNAME) -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -WakeToRun -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Minutes 20)
    Register-ScheduledTask -TaskName $name -TaskPath '\' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
    $answer = @{ ok = $true; error = $null; denied = $false }
} catch {
    $denied = ($_.CategoryInfo.Category -eq 'PermissionDenied' -or $_.FullyQualifiedErrorId -like '*0x80070005*')
    $answer = @{ ok = $false; error = [string]$_.Exception.Message; denied = $denied }
}
$json = ConvertTo-Json -InputObject $answer -Compress
[regex]::Replace($json, '[^\x00-\x7f]', { param($m) '\u{0:x4}' -f [int][char]$m.Value })
"#;

/// The unregister script of `uninstall`: exactly that task, no other. The lookup of the
/// task is not silenced: only the confirmed not-found (`ObjectNotFound`) reads as "not
/// there", and any other error fails the script (`ok = $false` through the outer catch)
/// rather than claiming nothing was removed.
const UNREGISTER_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$name = 'claudecat-wake-timer'
$answer = @{ ok = $false; error = $null; denied = $false }
try {
    $existing = $null
    try { $existing = Get-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction Stop } catch { if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { $existing = $null } else { throw } }
    if ($existing) {
        Stop-ScheduledTask -TaskName $name -TaskPath '\'
        Unregister-ScheduledTask -TaskName $name -TaskPath '\' -Confirm:$false
    }
    $answer = @{ ok = $true; error = $null; denied = $false }
} catch {
    $denied = ($_.CategoryInfo.Category -eq 'PermissionDenied' -or $_.FullyQualifiedErrorId -like '*0x80070005*')
    $answer = @{ ok = $false; error = [string]$_.Exception.Message; denied = $denied }
}
$json = ConvertTo-Json -InputObject $answer -Compress
[regex]::Replace($json, '[^\x00-\x7f]', { param($m) '\u{0:x4}' -f [int][char]$m.Value })
"#;

/// The script `install` runs (and `--print` shows) for this setting, distro, user and
/// claudecat path. The distro and user are plain words (`fleet_wsl::check_word`) and the
/// path is refused anything but `[A-Za-z0-9._/-]`: only plain words are written in.
pub fn install_script(
    setting: &WakeTimerSetting,
    distro: &str,
    user: &str,
    program: &str,
) -> Result<String, String> {
    crate::fleet_wsl::check_word("distro", distro)?;
    crate::fleet_wsl::check_word("user", user)?;
    check_program(program)?;
    let days: Vec<&str> = setting.days.iter().map(|d| d.ps_name()).collect();
    Ok(REGISTER_SCRIPT
        .replace("@ARGUMENTS@", &action_arguments(distro, user, program))
        .replace("@HOUR@", &u64::from(setting.from_min / 60).to_string())
        .replace("@MINUTE@", &u64::from(setting.from_min % 60).to_string())
        .replace("@DAYS@", &days.join(","))
        .replace("@EVERY@", &setting.every.to_string())
        .replace(
            "@DURATION@",
            &setting.repetition_duration_minutes().to_string(),
        ))
}

/// The script `uninstall` runs.
pub fn uninstall_script() -> &'static str {
    UNREGISTER_SCRIPT
}

#[derive(Deserialize)]
struct ScriptAnswer {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    /// Told by the script from the error's category/id, as `run_script` reads it.
    #[serde(default)]
    denied: bool,
}

/// The last line of `text` as a script answer: what the script printed is its last line.
fn script_answer(text: &str) -> Result<ScriptAnswer, String> {
    let line = text
        .trim_start_matches('\u{feff}')
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    serde_json::from_str(line.trim())
        .map_err(|e| format!("the answer of the script is not the JSON asked for ({e})"))
}

/// Run the ensure in its unit and wait: `systemd-run`, the claudecat to run, the extra env, at
/// most the budget.
type EnsureRun<'a> = &'a dyn Fn(&str, &str, &[(String, String)], Duration) -> Result<(), String>;

/// Record one round's wake, shared so a round's writing thread owns its writer.
type RecordWake = std::sync::Arc<dyn Fn(&WakeRecord) -> Result<(), String> + Send + Sync>;

/// Everything one subcommand is given.
pub struct Ctx<'a> {
    /// Whether this machine is a WSL.
    pub wsl: bool,
    /// This machine's host name.
    pub host: Option<String>,
    /// `$WSL_DISTRO_NAME`.
    pub distro_env: Option<String>,
    /// The Linux user this runs as.
    pub user: Option<String>,
    /// The absolute path of this claudecat (the task's action), as given.
    pub program: Option<String>,
    pub win: &'a dyn Windows,
    /// The wall clock: what time a reading was taken at. Never a deadline (see `steady`).
    pub clock: &'a dyn Clock,
    /// The time since this command began, which no step of the wall clock changes. A round
    /// begins just as the machine woke, when the distro's wall clock may still be hours
    /// behind and is then set right in one step: deadlines kept by the wall clock would all
    /// be past at once, and the ensure would not start.
    pub steady: &'a dyn crate::fleet_patrol::Clock,
    /// The uid this runs as: whose `/run/user/<uid>` a round sets.
    pub uid: u32,
    /// The `PATH` in effect, for finding `systemd-run` the way a service does.
    pub path_env: Option<std::ffi::OsString>,
    /// An environment variable, `None` where unset or empty-valued by the caller.
    pub get_env: &'a dyn Fn(&str) -> Option<String>,
    /// The stored setting value under a key.
    pub read_setting: &'a dyn Fn(&str) -> Result<Option<String>, String>,
    /// Record one round's wake, shared: a round runs every write on a thread of its
    /// own (`fleet_cmd::run_phase`), so a write stuck in DNS resolution, which no
    /// timeout can interrupt, is abandoned at the stage's deadline instead of keeping
    /// the ensure from ever starting -- and the thread owns its share of the writer,
    /// so an abandoned write outlives nothing it borrows.
    pub record_wake: RecordWake,
    /// Run the ensure in its unit and wait (`run_ensure_unit`).
    /// `Err` on a failure or on time up (the client killed and reaped, never the unit).
    pub run_ensure: EnsureRun<'a>,
    pub say: &'a dyn Fn(&str),
    pub warn: &'a dyn Fn(&str),
}

fn not_wsl(ctx: &Ctx, what: &str) -> i32 {
    (ctx.warn)(&format!(
        "fleet wake-timer {what}: this machine is not a WSL (macOS and plain Linux have no Windows task): nothing is done."
    ));
    NOT_WSL_EXIT
}

fn failed(ctx: &Ctx, what: &str, why: &str) -> i32 {
    (ctx.warn)(&format!("fleet wake-timer {what}: {}", printable(why)));
    1
}

/// This distro: `$WSL_DISTRO_NAME`, else the name in the Windows path of `/`.
fn distro_of(ctx: &Ctx) -> Option<String> {
    if let Some(name) = &ctx.distro_env {
        return Some(name.clone());
    }
    let root = ctx.win.windows_path(Path::new("/")).ok()?;
    let mut parts = root.strip_prefix("\\\\")?.split('\\');
    let server = parts.next()?;
    if !matches!(server, "wsl.localhost" | "wsl$") {
        return None;
    }
    parts.next().filter(|d| !d.is_empty()).map(str::to_owned)
}

/// The setting of this host, as `install`/`status` read it: a stored value that does not
/// parse is named here as unreadable and counts as not set.
fn this_setting(ctx: &Ctx) -> Result<Option<WakeTimerSetting>, String> {
    let Some(host) = &ctx.host else {
        return Err("this machine's host name cannot be told".to_owned());
    };
    match (ctx.read_setting)(&setting_key(host))? {
        None => Ok(None),
        Some(value) => match WakeTimerSetting::from_value(&value) {
            Ok(setting) => Ok(Some(setting)),
            Err(e) => Err(format!(
                "the wake-timer setting of {} cannot be read ({e}); it counts as not set",
                printable(host)
            )),
        },
    }
}

/// Windows refused as an administrator would be asked: said, the whole script printed,
/// `NEEDS_PERSON_EXIT`. Elevation is never asked for.
fn denied_exit(ctx: &Ctx, what: &str, script: &str, why: &str) -> i32 {
    (ctx.warn)(&format!(
        "fleet wake-timer {what}: Windows refused ({}) -- this needs an administrator; run the script below as an administrator yourself. claudecat never asks for elevation.",
        printable(why)
    ));
    (ctx.say)("----- the script -----");
    (ctx.say)(script);
    NEEDS_PERSON_EXIT
}

/// Run a mutating script and read its answer: access denied is the script's own
/// `denied` (from the error's category/id), never a word of its message, which need
/// not be English. A PowerShell call that itself fails is an ordinary failure.
fn run_script(ctx: &Ctx, what: &str, script: &str) -> Result<ScriptAnswer, i32> {
    match ctx.win.powershell(
        &["-NoProfile", "-NonInteractive", "-Command", script],
        QUERY_TIMEOUT,
    ) {
        Ok(text) => match script_answer(&text) {
            Ok(answer) if answer.ok => Ok(answer),
            Ok(mut answer) => {
                let why = answer
                    .error
                    .take()
                    .unwrap_or_else(|| "unknown error".to_owned());
                if answer.denied {
                    Err(denied_exit(ctx, what, script, &why))
                } else {
                    Err(failed(ctx, what, &why))
                }
            }
            Err(e) => Err(failed(ctx, what, &e)),
        },
        Err(e) => Err(failed(ctx, what, &e)),
    }
}

// ---- reading Windows ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskInfo {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub next_run_at: Option<u64>,
    #[serde(default)]
    pub last_run_at: Option<u64>,
    #[serde(default)]
    pub last_result: Option<i64>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub logon_type: Option<String>,
    #[serde(default)]
    pub run_level: Option<String>,
    #[serde(default)]
    pub multiple_instances: Option<String>,
    #[serde(default)]
    pub wake_to_run: Option<bool>,
    /// As the settings object names them (the `-AllowStartIfOnBatteries` /
    /// `-DontStopIfGoingOnBatteries` switches of the registering cmdlet read back as
    /// these two being false); both are asked false.
    #[serde(default)]
    pub disallow_start_if_on_batteries: Option<bool>,
    #[serde(default)]
    pub stop_if_going_on_batteries: Option<bool>,
    /// The execution time limit as Windows told it: a number of seconds where it could be
    /// read as one, else the text of it.
    #[serde(default)]
    pub execution_time_limit: Option<Value>,
    #[serde(default)]
    pub start_when_available: Option<bool>,
    /// How many triggers the task carries, where it could be told.
    #[serde(default)]
    pub triggers_count: Option<u64>,
    /// How many actions the task carries, where it could be told.
    #[serde(default)]
    pub actions_count: Option<u64>,
    #[serde(default)]
    pub trigger_class: Option<String>,
    /// The (first) trigger's own `Enabled`, as distinct from the settings' above.
    #[serde(default)]
    pub trigger_enabled: Option<bool>,
    /// The (first) weekly trigger's `WeeksInterval`: every how many weeks it fires.
    #[serde(default)]
    pub trigger_weeks_interval: Option<u64>,
    /// The (first) trigger's `EndBoundary` as text: `Some("")` where the trigger has
    /// none (confirmed), `None` where it could not be told.
    #[serde(default)]
    pub trigger_end: Option<String>,
    /// The trigger's start boundary as text; its time of day is read out of it.
    #[serde(default)]
    pub trigger_start: Option<String>,
    #[serde(default)]
    pub trigger_days: Option<u64>,
    #[serde(default)]
    pub repetition_interval: Option<String>,
    #[serde(default)]
    pub repetition_duration: Option<String>,
    #[serde(default)]
    pub repetition_stop_at_duration_end: Option<bool>,
    #[serde(default)]
    pub action_execute: Option<String>,
    #[serde(default)]
    pub action_arguments: Option<String>,
}

impl TaskInfo {
    /// The execution time limit in seconds, where it could be told.
    fn execution_limit_secs(&self) -> Option<u64> {
        match &self.execution_time_limit {
            Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f.round() as u64)),
            Some(Value::String(text)) => {
                parse_iso_duration_secs(text).or_else(|| text.trim().parse::<u64>().ok())
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct TaskRead {
    #[serde(default)]
    me: Option<String>,
    #[serde(default)]
    task: Option<TaskInfo>,
    /// The lookup of the task itself could not be read (as against `task = $null`: the
    /// task is confirmed not there). `query_task` turns this into an error.
    #[serde(default)]
    unreadable: bool,
    #[serde(default)]
    error_id: Option<String>,
}

/// The task, its info, settings, trigger and action, read without elevation. `Enabled`
/// and the battery flags are read off `Settings` under the names the settings object
/// really has (`DisallowStartIfOnBatteries`, `StopIfGoingOnBatteries`; the registering
/// cmdlet's `-AllowStartIfOnBatteries`/`-DontStopIfGoingOnBatteries` switches exist only
/// there), `ExecutionTimeLimit` arrives as text such as `PT20M`, and the principal's
/// `UserId` is a bare name without a domain. No double quote in it, as every query here.
/// A field Windows does not give is `null` -- except the trigger's `EndBoundary`, where
/// an empty string says "confirmed, there is none" and `null` says "could not be told".
/// The lookup itself is not silenced: only the confirmed not-found
/// (`CategoryInfo.Category` `ObjectNotFound`) reads as "the task is not there"; any
/// other error answers `unreadable`, which `query_task` turns into an error.
const QUERY_TASK: &str = r"$task = $null
$execLimit = $null; $ran = $null; $next = $null; $lastResult = $null
$enabled = $null; $wake = $null; $disallowBatt = $null; $stopBatt = $null; $multiple = $null; $startWhen = $null
$trigCount = $null; $actCount = $null
$trigClass = $null; $trigStart = $null; $trigDays = $null; $trigEnabled = $null; $trigWeeks = $null; $trigEnd = $null; $repInt = $null; $repDur = $null; $repStop = $null
$actExec = $null; $actArgs = $null; $state = $null; $userId = $null; $logon = $null; $runLevel = $null
$unreadable = $false; $errorId = $null; $t = $null
try { $t = Get-ScheduledTask -TaskName '@TASK@' -TaskPath '\' -ErrorAction Stop } catch { $errorId = [string]$_.FullyQualifiedErrorId; if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { $t = $null } else { $unreadable = $true; $t = $null } }
if ($t) {
    $i = Get-ScheduledTaskInfo -TaskName '@TASK@' -TaskPath '\'
    if ($i.LastRunTime -and $i.LastRunTime.Year -ge 2000) { $ran = ([DateTimeOffset]$i.LastRunTime).ToUnixTimeSeconds() }
    if ($i.NextRunTime -and $i.NextRunTime.Year -ge 2000) { $next = ([DateTimeOffset]$i.NextRunTime).ToUnixTimeSeconds() }
    if ($null -ne $i.LastTaskResult) { $lastResult = $i.LastTaskResult }
    $state = [string]$t.State
    if ($t.Principal) {
        if ($t.Principal.UserId) { $userId = [string]$t.Principal.UserId }
        $logon = [string]$t.Principal.LogonType
        $runLevel = [string]$t.Principal.RunLevel
    }
    $set = $t.Settings
    if ($set) {
        if ($null -ne $set.Enabled) { $enabled = [bool]$set.Enabled }
        if ($null -ne $set.WakeToRun) { $wake = [bool]$set.WakeToRun }
        if ($null -ne $set.DisallowStartIfOnBatteries) { $disallowBatt = [bool]$set.DisallowStartIfOnBatteries }
        if ($null -ne $set.StopIfGoingOnBatteries) { $stopBatt = [bool]$set.StopIfGoingOnBatteries }
        if ($set.MultipleInstances) { $multiple = [string]$set.MultipleInstances }
        if ($null -ne $set.StartWhenAvailable) { $startWhen = [bool]$set.StartWhenAvailable }
        $el = $set.ExecutionTimeLimit
        if ($null -ne $el) {
            if ($el -is [timespan]) { $execLimit = $el.TotalSeconds } else { $execLimit = [string]$el }
        }
    }
    $trigCount = @($t.Triggers).Count; $actCount = @($t.Actions).Count
    $trig = $null
    if (@($t.Triggers).Count -gt 0) { $trig = @($t.Triggers)[0] }
    if ($trig) {
        $trigClass = [string]$trig.CimClass.CimClassName
        if ($trig.StartBoundary) { $trigStart = [string]$trig.StartBoundary }
        if ($null -ne $trig.DaysOfWeek) { $trigDays = [int]$trig.DaysOfWeek }
        if ($null -ne $trig.Enabled) { $trigEnabled = [bool]$trig.Enabled }
        if ($null -ne $trig.WeeksInterval) { $trigWeeks = [int]$trig.WeeksInterval }
        $trigEnd = ''
        if ($trig.EndBoundary) { $trigEnd = [string]$trig.EndBoundary }
        $rep = $trig.Repetition
        if ($rep) {
            if ($rep.Interval) { $repInt = [string]$rep.Interval }
            if ($rep.Duration) { $repDur = [string]$rep.Duration }
            if ($null -ne $rep.StopAtDurationEnd) { $repStop = [bool]$rep.StopAtDurationEnd }
        }
    }
    $act = $null
    if (@($t.Actions).Count -gt 0) { $act = @($t.Actions)[0] }
    if ($act) {
        if ($act.Execute) { $actExec = [string]$act.Execute }
        if ($act.Arguments) { $actArgs = [string]$act.Arguments }
    }
    $task = @{
        state = $state; enabled = $enabled; next_run_at = $next; last_run_at = $ran; last_result = $lastResult
        user_id = $userId; logon_type = $logon; run_level = $runLevel; multiple_instances = $multiple
        wake_to_run = $wake; disallow_start_if_on_batteries = $disallowBatt; stop_if_going_on_batteries = $stopBatt
        execution_time_limit = $execLimit; start_when_available = $startWhen
        triggers_count = $trigCount; actions_count = $actCount
        trigger_class = $trigClass; trigger_start = $trigStart; trigger_days = $trigDays; trigger_enabled = $trigEnabled; trigger_weeks_interval = $trigWeeks; trigger_end = $trigEnd
        repetition_interval = $repInt; repetition_duration = $repDur; repetition_stop_at_duration_end = $repStop; action_execute = $actExec; action_arguments = $actArgs
    }
}
$answer = @{ me = $env:USERDOMAIN + '\' + $env:USERNAME; task = $task; unreadable = $unreadable; error_id = $errorId }
";

fn query_task(win: &dyn Windows) -> Result<TaskRead, String> {
    query_task_within(win, QUERY_TIMEOUT)
}

/// `query_task` with the budget the caller has left: inside a round the readings share
/// the stage's one deadline, so this call gets what is left of it, never a fresh one.
/// A lookup that failed for any reason but the confirmed not-found is an error here
/// ("cannot be told"), never a task that is not there.
fn query_task_within(win: &dyn Windows, budget: Duration) -> Result<TaskRead, String> {
    let read: TaskRead = crate::fleet_wsl::query(win, &QUERY_TASK.replace("@TASK@", TASK), budget)?;
    if read.unreadable {
        return Err(format!(
            "the task cannot be told: its lookup failed ({})",
            printable(read.error_id.as_deref().unwrap_or("讀不到"))
        ));
    }
    Ok(read)
}

/// An ISO 8601 duration (`PT30M`, `PT9H1M`, `P1D`) in seconds.
pub fn parse_iso_duration_secs(text: &str) -> Option<u64> {
    let body = text.trim().strip_prefix('P')?;
    let (dates, times) = match body.split_once('T') {
        Some((d, t)) => (d, t),
        None => (body, ""),
    };
    let mut total: u64 = 0;
    let scan = |part: &str, units: &[char], scale: &[u64]| -> Option<u64> {
        let mut sum = 0u64;
        let mut num = String::new();
        for c in part.chars() {
            if c.is_ascii_digit() {
                num.push(c);
            } else {
                let at = units.iter().position(|u| *u == c)?;
                let n: u64 = num.parse().ok()?;
                num.clear();
                sum = sum.checked_add(n.checked_mul(scale[at])?)?;
            }
        }
        if num.is_empty() {
            Some(sum)
        } else {
            None
        }
    };
    let days_secs = scan(dates, &['D'], &[86400])?;
    let time_secs = scan(times, &['H', 'M', 'S'], &[3600, 60, 1])?;
    if dates.is_empty() && times.is_empty() {
        return None;
    }
    total = total.checked_add(days_secs)?;
    total = total.checked_add(time_secs)?;
    Some(total)
}

/// The trigger's start boundary as a time of day in Asia/Taipei (UTC+8): a boundary
/// with `Z` or an offset is converted into UTC+8 (one made from `-At` here reads
/// `2026-12-11T01:00:00Z` for 09:00), and one without a zone is already local time,
/// taken as written. Anything else cannot be told.
fn trigger_start_taipei_hhmm(text: &str) -> Option<String> {
    let text = text.trim();
    let naive = text.get(11..16)?;
    if parse_hhmm(naive, "trigger start").is_err() {
        return None;
    }
    match text.get(19..) {
        None | Some("") => Some(naive.to_owned()),
        Some(rest)
            if rest.starts_with('.')
                || rest.starts_with('Z')
                || rest.starts_with('+')
                || rest.starts_with('-') =>
        {
            let epoch = event_time(text)?;
            let within = (epoch + 8 * 3600) % 86400;
            Some(format!("{:02}:{:02}", within / 3600, (within % 3600) / 60))
        }
        Some(_) => None,
    }
}

/// The ways the task differs from what was asked, each naming its property. `me` is the
/// reading user (`DOMAIN\name`) the principal is compared with.
fn task_differences(
    task: Option<&TaskInfo>,
    me: Option<&str>,
    setting: &WakeTimerSetting,
    distro: &str,
    user: &str,
    program: &str,
) -> Vec<String> {
    let Some(task) = task else {
        return vec![format!(
            "the task {TASK} is not there; run `claudecat fleet wake-timer install`"
        )];
    };
    let mut diffs: Vec<String> = Vec::new();
    let want_bool = |what: &str, got: Option<bool>, want: bool, diffs: &mut Vec<String>| {
        if got != Some(want) {
            diffs.push(match got {
                None => format!("{what} cannot be told (want {want})"),
                Some(g) => format!("{what} is {g}, not {want}"),
            });
        }
    };
    want_bool("enabled", task.enabled, true, &mut diffs);
    // exactly one trigger and one action: a second of either runs beside what was
    // asked, and a count that cannot be told is a difference, not a match
    match task.triggers_count {
        Some(1) => {}
        Some(n) => diffs.push(format!("there are {n} triggers, not exactly one")),
        None => diffs.push("the number of triggers cannot be told (want exactly one)".to_owned()),
    }
    match task.actions_count {
        Some(1) => {}
        Some(n) => diffs.push(format!("there are {n} actions, not exactly one")),
        None => diffs.push("the number of actions cannot be told (want exactly one)".to_owned()),
    }
    want_bool(
        "wake_to_run (WakeToRun)",
        task.wake_to_run,
        true,
        &mut diffs,
    );
    want_bool(
        "disallow_start_if_on_batteries (DisallowStartIfOnBatteries)",
        task.disallow_start_if_on_batteries,
        false,
        &mut diffs,
    );
    want_bool(
        "stop_if_going_on_batteries (StopIfGoingOnBatteries)",
        task.stop_if_going_on_batteries,
        false,
        &mut diffs,
    );
    want_bool(
        "start_when_available (StartWhenAvailable)",
        task.start_when_available,
        false,
        &mut diffs,
    );
    if task.multiple_instances.as_deref() != Some("IgnoreNew") {
        diffs.push(format!(
            "multiple_instances is {}, not IgnoreNew",
            task.multiple_instances.as_deref().unwrap_or("讀不到")
        ));
    }
    if task.execution_limit_secs() != Some(EXECUTION_LIMIT_MINS * 60) {
        diffs.push(format!(
            "execution_time_limit is {}, not {} minutes",
            task.execution_time_limit
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "讀不到".to_owned()),
            EXECUTION_LIMIT_MINS
        ));
    }
    if task.logon_type.as_deref() != Some("Interactive") {
        diffs.push(format!(
            "logon_type is {}, not Interactive",
            task.logon_type.as_deref().unwrap_or("讀不到")
        ));
    }
    if task.run_level.as_deref() != Some("Limited") {
        diffs.push(format!(
            "run_level is {}, not Limited",
            task.run_level.as_deref().unwrap_or("讀不到")
        ));
    }
    match (
        task.user_id
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty()),
        me.and_then(crate::fleet_wsl::known_reading_user),
    ) {
        (None, _) => diffs.push("the principal's user cannot be told".to_owned()),
        (Some(uid), _) if uid.get(..4).is_some_and(|h| h.eq_ignore_ascii_case("s-1-")) => {
            diffs.push("the principal's user is a SID: cannot tell whose it is".to_owned())
        }
        (_, None) => diffs.push(
            "cannot tell whether the task runs as this user: the reading user is unknown"
                .to_owned(),
        ),
        (Some(uid), Some(me)) if !crate::fleet_wsl::same_user(uid, me) => {
            diffs.push(format!("the principal is {uid}, not the current user {me}"))
        }
        _ => {}
    }
    if task.trigger_class.as_deref() != Some("MSFT_TaskWeeklyTrigger") {
        diffs.push(format!(
            "the trigger is {}, not MSFT_TaskWeeklyTrigger (weekly)",
            task.trigger_class.as_deref().unwrap_or("讀不到")
        ));
    }
    want_bool(
        "the trigger's enabled (Enabled)",
        task.trigger_enabled,
        true,
        &mut diffs,
    );
    match task.trigger_weeks_interval {
        Some(1) => {}
        Some(n) => diffs.push(format!(
            "the trigger's WeeksInterval is {n}, not 1 (every 1 week)"
        )),
        None => diffs
            .push("the trigger's WeeksInterval cannot be told (want 1, every 1 week)".to_owned()),
    }
    match task.trigger_end.as_deref() {
        Some("") => {}
        Some(end) => diffs.push(format!(
            "the trigger has an EndBoundary ({}), not none",
            printable(end)
        )),
        None => diffs.push("the trigger's EndBoundary cannot be told (want none)".to_owned()),
    }
    let start_hhmm = task
        .trigger_start
        .as_deref()
        .and_then(trigger_start_taipei_hhmm);
    if start_hhmm.as_deref() != Some(setting.from_hhmm().as_str()) {
        diffs.push(format!(
            "the trigger starts at {}, not from {}",
            start_hhmm.as_deref().unwrap_or("讀不到"),
            setting.from_hhmm()
        ));
    }
    if task.trigger_days != Some(setting.days_mask()) {
        diffs.push(format!(
            "the trigger's days are {}, not {} ({})",
            task.trigger_days
                .map(|n| n.to_string())
                .unwrap_or_else(|| "讀不到".to_owned()),
            setting.days_mask(),
            setting.display_days()
        ));
    }
    let interval = task
        .repetition_interval
        .as_deref()
        .and_then(parse_iso_duration_secs);
    if interval != Some(u64::from(setting.every) * 60) {
        diffs.push(format!(
            "repetition_interval is {}, not {} minutes",
            task.repetition_interval.as_deref().unwrap_or("讀不到"),
            setting.every
        ));
    }
    let duration = task
        .repetition_duration
        .as_deref()
        .and_then(parse_iso_duration_secs);
    if duration != Some(u64::from(setting.repetition_duration_minutes()) * 60) {
        diffs.push(format!(
            "repetition_duration is {}, not {} minutes (to {} plus one)",
            task.repetition_duration.as_deref().unwrap_or("讀不到"),
            setting.repetition_duration_minutes(),
            setting.to_hhmm()
        ));
    }
    want_bool(
        "stop_at_duration_end (StopAtDurationEnd)",
        task.repetition_stop_at_duration_end,
        false,
        &mut diffs,
    );
    let execute_ok = task.action_execute.as_deref().is_some_and(|e| {
        let e = e.trim().to_ascii_lowercase();
        e == "conhost.exe" || e.ends_with("\\conhost.exe")
    });
    if !execute_ok {
        diffs.push(format!(
            "the action's execute is {}, not conhost.exe",
            task.action_execute.as_deref().unwrap_or("讀不到")
        ));
    }
    let want_args = action_arguments(distro, user, program);
    if task.action_arguments.as_deref() != Some(want_args.as_str()) {
        diffs.push(format!(
            "the action's arguments are `{}`, not `{want_args}`",
            printable(task.action_arguments.as_deref().unwrap_or("讀不到"))
        ));
    }
    diffs
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct TimezoneRead {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    base_offset_secs: Option<i64>,
    #[serde(default)]
    supports_dst: Option<bool>,
}

/// Windows' time zone: its id, base UTC offset in seconds and whether it has daylight
/// saving. No double quote in it, as every query here.
const QUERY_TIMEZONE: &str = r"$tz = Get-TimeZone -ErrorAction SilentlyContinue
$id = $null; $offset = $null; $dst = $null
if ($tz) {
    $id = [string]$tz.Id
    if ($null -ne $tz.BaseUtcOffset) { $offset = [int64]$tz.BaseUtcOffset.TotalSeconds }
    $dst = [bool]$tz.SupportsDaylightSavingTime
}
$answer = @{ id = $id; base_offset_secs = $offset; supports_dst = $dst }
";

fn query_timezone(win: &dyn Windows) -> Result<TimezoneRead, String> {
    crate::fleet_wsl::query(win, QUERY_TIMEZONE, QUERY_TIMEOUT)
}

/// Whether the zone is UTC+8 without daylight saving; `Err` says which it is.
fn timezone_ok(tz: &TimezoneRead) -> Result<(), String> {
    if tz.base_offset_secs == Some(8 * 3600) && tz.supports_dst == Some(false) {
        return Ok(());
    }
    let offset = match tz.base_offset_secs {
        Some(secs) => {
            let sign = if secs < 0 { '-' } else { '+' };
            let a = secs.abs();
            format!("UTC{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60)
        }
        None => "讀不到".to_owned(),
    };
    let dst = match tz.supports_dst {
        Some(true) => "with daylight saving",
        Some(false) => "without daylight saving",
        None => "daylight saving 讀不到",
    };
    Err(format!(
        "the Windows time zone is {} ({offset}, {dst}), not UTC+8 without daylight saving",
        tz.id.as_deref().unwrap_or("讀不到")
    ))
}

/// The mains-power values of the active scheme: sleep, hibernate, hybrid sleep, allow
/// wake timers, unattended sleep, in seconds or the setting's own number where those are
/// not seconds. `None` in a field: it could not be read -- never 0 for that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerInfo {
    #[serde(default)]
    pub sleep_secs: Option<u64>,
    #[serde(default)]
    pub hibernate_secs: Option<u64>,
    #[serde(default)]
    pub hybrid_sleep: Option<u64>,
    #[serde(default)]
    pub wake_timers: Option<u64>,
    #[serde(default)]
    pub unattended_sleep_secs: Option<u64>,
}

/// The active scheme's AC values by GUID, as `QUERY_SLEEP` in `fleet_wsl`: no other
/// scheme's row counts, and CS/DC rows are never read. No double quote in it.
const QUERY_POWER: &str = r"$scheme = $null
$props = Get-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes' -ErrorAction SilentlyContinue
if ($props -and $props.ActivePowerScheme) { $scheme = [string]$props.ActivePowerScheme }
$sleep = $null; $hibernate = $null; $hybrid = $null; $wakeTimers = $null; $unattended = $null
if ($scheme) {
    $rows = Get-CimInstance -Namespace 'root\cimv2\power' -ClassName Win32_PowerSettingDataIndex -ErrorAction SilentlyContinue
    foreach ($r in @($rows)) {
        $id = [string]$r.InstanceID
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@SLEEP@}')) { $sleep = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@HIBERNATE@}')) { $hibernate = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@HYBRID@}')) { $hybrid = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@WAKE@}')) { $wakeTimers = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@UNATTENDED@}')) { $unattended = $r.SettingIndexValue }
    }
}
$answer = @{ sleep_secs = $sleep; hibernate_secs = $hibernate; hybrid_sleep = $hybrid; wake_timers = $wakeTimers; unattended_sleep_secs = $unattended }
";

fn query_power(win: &dyn Windows) -> Result<PowerInfo, String> {
    crate::fleet_wsl::query(
        win,
        &QUERY_POWER
            .replace("@SLEEP@", SLEEP_SETTING)
            .replace("@HIBERNATE@", HIBERNATE_SETTING)
            .replace("@HYBRID@", HYBRID_SLEEP_SETTING)
            .replace("@WAKE@", WAKE_TIMERS_SETTING)
            .replace("@UNATTENDED@", UNATTENDED_SLEEP_SETTING),
        QUERY_TIMEOUT,
    )
}

/// The last wake, as displayed: when it woke, when it went to sleep (epoch seconds), what
/// woke it and from which state, in the words `last_wake_from_data` reads of the event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LastWakeInfo {
    pub woke_at: Option<u64>,
    pub slept_at: Option<u64>,
    pub source: Option<String>,
    pub from_state: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct EventRead {
    #[serde(default)]
    found: bool,
    #[serde(default)]
    data: BTreeMap<String, String>,
    /// The script could not read the event (as against `found = $false`: no such event).
    #[serde(default)]
    unreadable: bool,
    #[serde(default)]
    error_id: Option<String>,
}

/// The newest System-log Power-Troubleshooter event 1, its `Data` by NAME as a map. No
/// such event answers `found = $false`: never slept since the log began, not an error --
/// and only the error whose id begins `NoMatchingEventsFound` means that; any other error
/// answers `unreadable`, which `query_event` turns into an error ("cannot be read", never
/// "never slept").
const QUERY_EVENT: &str = r"$found = $false
$data = @{}
$unreadable = $false
$errorId = $null
try {
    $evs = Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Microsoft-Windows-Power-Troubleshooter'; Id = 1 } -MaxEvents 1 -ErrorAction Stop
    $ev = @($evs)[0]
    $x = [xml]$ev.ToXml()
    foreach ($d in @($x.Event.EventData.Data)) {
        $n = [string]$d.Name
        if ($n) { $data[$n] = [string]$d.InnerText }
    }
    $found = $true
} catch {
    $errorId = [string]$_.FullyQualifiedErrorId
    if ($errorId -like 'NoMatchingEventsFound*') {
        $found = $false
    } else {
        $unreadable = $true
    }
}
$answer = @{ found = $found; data = $data; unreadable = $unreadable; error_id = $errorId }
";

fn query_event(win: &dyn Windows) -> Result<EventRead, String> {
    query_event_within(win, QUERY_TIMEOUT)
}

/// `query_event` with the budget the caller has left (a round's stages share one
/// deadline each: see `query_task_within`).
fn query_event_within(win: &dyn Windows, budget: Duration) -> Result<EventRead, String> {
    let read: EventRead = crate::fleet_wsl::query(win, QUERY_EVENT, budget)?;
    if read.unreadable {
        return Err(format!(
            "the last wake event cannot be read ({})",
            printable(read.error_id.as_deref().unwrap_or("讀不到"))
        ));
    }
    Ok(read)
}

/// `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)` in epoch seconds.
fn event_time(text: &str) -> Option<u64> {
    if let Some(v) = crate::fleet_view::parse_rfc3339_utc(text) {
        return Some(v);
    }
    let naive = crate::fleet_view::parse_rfc3339_utc(&format!("{}Z", text.get(..19)?))?;
    let rest = text.get(19..)?;
    let zone = if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac
            .strip_suffix('Z')
            .or_else(|| frac.get(..frac.find(['+', '-'])?))?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if frac.ends_with('Z') {
            "Z"
        } else {
            &frac[digits.len()..]
        }
    } else {
        rest
    };
    if zone == "Z" {
        return Some(naive);
    }
    let sign: i64 = match zone.get(..1) {
        Some("+") => 1,
        Some("-") => -1,
        _ => return None,
    };
    let (hours, minutes) = zone.get(1..)?.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let offset: i64 = hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60;
    u64::try_from(i64::try_from(naive).ok()? - sign * offset).ok()
}

fn shown(text: &str) -> String {
    printable(&text.chars().take(SHOWN_MAX).collect::<String>())
}

/// The last wake from one event's `Data` by name (every version has the same names for
/// what is read here, and a name a version lacks is simply not there): a timer is told
/// apart by its non-empty owner (versions 1-3), ours only where owner or context holds
/// this task's name; a device is code 5 with its text; any other code is named by its
/// code alone, never guessed at. `TargetState` 4 is sleep, 5 hibernation.
pub fn last_wake_from_data(data: &BTreeMap<String, String>) -> LastWakeInfo {
    let get = |name: &str| data.get(name).map(String::as_str);
    let filled = |name: &str| get(name).filter(|s| !s.trim().is_empty());
    let code = |name: &str| filled(name).and_then(|s| s.trim().parse::<i64>().ok());
    let owner = filled("WakeTimerOwner");
    let context = filled("WakeTimerContext");
    let ours = [owner, context]
        .into_iter()
        .flatten()
        .any(|s| s.to_ascii_lowercase().contains(TASK));
    let source = if owner.is_some() || context.is_some() {
        if ours {
            Some("計時器".to_owned())
        } else {
            match owner.or(context) {
                Some(who) => Some(format!("計時器（{}）", shown(who))),
                None => Some("計時器".to_owned()),
            }
        }
    } else {
        match code("WakeSourceType") {
            Some(5) => Some(match filled("WakeSourceText") {
                Some(text) => format!("裝置（{}）", shown(text)),
                None => "裝置".to_owned(),
            }),
            Some(n) => Some(format!("其他（代碼 {n}）")),
            None => None,
        }
    };
    let from_state = match code("TargetState") {
        Some(4) => Some("睡眠".to_owned()),
        Some(5) => Some("休眠".to_owned()),
        Some(n) => Some(format!("其他（代碼 {n}）")),
        None => None,
    };
    LastWakeInfo {
        woke_at: filled("WakeTime").and_then(event_time),
        slept_at: filled("SleepTime").and_then(event_time),
        source,
        from_state,
    }
}

// ---- install / uninstall ----

fn install(ctx: &Ctx, print: bool) -> i32 {
    let what = "install";
    if !ctx.wsl {
        return not_wsl(ctx, what);
    }
    let setting = match this_setting(ctx) {
        Ok(Some(setting)) => setting,
        Ok(None) => {
            let host = ctx.host.as_deref().unwrap_or("讀不到");
            return failed(
                ctx,
                what,
                &format!(
                    "no wake-timer setting for {host}: set one first with `claudecat fleet wake-timer set {host} --days mon-fri --from HH:MM --to HH:MM --every MINUTES`; nothing is registered"
                ),
            );
        }
        Err(e) => return failed(ctx, what, &e),
    };
    let Some(distro) = distro_of(ctx) else {
        return failed(
            ctx,
            what,
            "neither $WSL_DISTRO_NAME nor the Windows path of / tells the distro",
        );
    };
    let Some(user) = ctx.user.as_deref() else {
        return failed(ctx, what, "the current user's name cannot be determined");
    };
    let Some(program) = ctx.program.as_deref() else {
        return failed(
            ctx,
            what,
            "the absolute path of this claudecat cannot be told",
        );
    };
    let script = match install_script(&setting, &distro, user, program) {
        Ok(s) => s,
        Err(e) => return failed(ctx, what, &e),
    };
    if print {
        (ctx.say)(&script);
        return 0;
    }
    // refused before registering: the zone must be UTC+8 without daylight saving (the
    // trigger's wall times are Asia/Taipei), and the round's unit must be there
    let tz = match query_timezone(ctx.win) {
        Ok(tz) => tz,
        Err(e) => {
            return failed(
                ctx,
                what,
                &format!("the Windows time zone cannot be read ({e}); nothing is registered"),
            )
        }
    };
    if let Err(e) = timezone_ok(&tz) {
        return failed(ctx, what, &format!("{e}; nothing is registered"));
    }
    if let Err(code) = run_script(ctx, what, &script) {
        return code;
    }
    // read the task back and compare every property asked for
    let read = match query_task(ctx.win) {
        Ok(r) => r,
        Err(e) => {
            return failed(
                ctx,
                what,
                &format!("the task was registered but cannot be read back ({e})"),
            )
        }
    };
    let diffs = task_differences(
        read.task.as_ref(),
        read.me.as_deref(),
        &setting,
        &distro,
        user,
        program,
    );
    if !diffs.is_empty() {
        (ctx.warn)(&format!(
            "fleet wake-timer {what}: registered, but the task read back differs:"
        ));
        for diff in &diffs {
            (ctx.warn)(&format!("fleet wake-timer {what}:   {diff}"));
        }
        return 1;
    }
    let task = read.task.as_ref().expect("present: no differences");
    (ctx.say)(&format!("registered: {TASK}"));
    (ctx.say)(&format!(
        "next start: {}",
        task.next_run_at
            .map_or_else(|| "讀不到".to_owned(), local_time)
    ));
    // allow wake timers of the active scheme: told, never changed by us
    let wake_timers = query_power(ctx.win).ok().and_then(|p| p.wake_timers);
    let manual =
        "控制台 > 硬體和音效 > 電源選項 > 變更計畫設定 > 變更進階電源設定 > 睡眠 > 允許喚醒計時器";
    match wake_timers {
        Some(1) => (ctx.say)("allow wake timers: on (1)"),
        Some(0) => (ctx.warn)(&format!(
            "fleet wake-timer {what}: warning: allow wake timers is off (0): this machine will not be woken. Change it by hand: {manual} -> 「啟用」. claudecat never changes a power setting."
        )),
        Some(2) => (ctx.warn)(&format!(
            "fleet wake-timer {what}: warning: allow wake timers is important-only (2): this machine probably will not be woken. Change it by hand if you want it woken: {manual} -> 「啟用」. claudecat never changes a power setting."
        )),
        Some(other) => (ctx.warn)(&format!(
            "fleet wake-timer {what}: warning: allow wake timers reads {other}, not 0, 1 or 2. Change it by hand if needed: {manual}. claudecat never changes a power setting."
        )),
        None => (ctx.warn)(&format!(
            "fleet wake-timer {what}: warning: allow wake timers cannot be told (讀不到). Check it by hand: {manual} -> 「啟用」. claudecat never changes a power setting."
        )),
    }
    (ctx.say)(
        "hibernation: waking from hibernation depends on the board's firmware and is not verified by this command. If it does not wake, taking away the mains hibernate timeout and keeping sleep is one way; a person decides.",
    );
    0
}

fn uninstall(ctx: &Ctx) -> i32 {
    let what = "uninstall";
    if !ctx.wsl {
        return not_wsl(ctx, what);
    }
    let read = match query_task(ctx.win) {
        Ok(r) => r,
        Err(e) => return failed(ctx, what, &e),
    };
    if read.task.is_none() {
        (ctx.say)(&format!(
            "the task {TASK} is not there: nothing is removed."
        ));
        return 0;
    }
    if let Err(code) = run_script(ctx, what, uninstall_script()) {
        return code;
    }
    match query_task(ctx.win) {
        Ok(r) if r.task.is_none() => {
            (ctx.say)(&format!("removed: {TASK}"));
            0
        }
        Ok(_) => failed(
            ctx,
            what,
            &format!("the task {TASK} is still there after unregistering"),
        ),
        Err(e) => failed(
            ctx,
            what,
            &format!("the task was unregistered but cannot be read back ({e})"),
        ),
    }
}

// ---- status ----

#[derive(Serialize)]
struct WakeStatus {
    host: Option<String>,
    setting: Option<Value>,
    /// The setting could not be read at all (missing/unreachable configuration or an
    /// unreadable stored value), as against read and not set.
    setting_unreadable: bool,
    task: Option<TaskInfo>,
    /// The task could not be read at all (as against: read, and not there).
    task_unreadable: bool,
    matches: Option<bool>,
    differences: Vec<String>,
    last_wake: Option<LastWakeInfo>,
    power: Option<PowerInfo>,
    unreadable: Vec<String>,
}

fn secs_text(secs: Option<u64>) -> String {
    match secs {
        None => "讀不到".to_owned(),
        Some(0) => "從不".to_owned(),
        Some(n) => format!("{n} 秒"),
    }
}

fn status(ctx: &Ctx, json: bool) -> i32 {
    let what = "status";
    if !ctx.wsl {
        return not_wsl(ctx, what);
    }
    let mut unreadable: Vec<String> = Vec::new();
    let mut setting_unreadable = false;
    let setting = match this_setting(ctx) {
        Ok(setting) => setting,
        Err(e) => {
            unreadable.push(e);
            setting_unreadable = true;
            None
        }
    };
    let (task_read, task_unreadable) = match query_task(ctx.win) {
        Ok(r) => (Some(r), false),
        Err(e) => {
            unreadable.push(format!("the task ({e})"));
            (None, true)
        }
    };
    let task = task_read.as_ref().and_then(|r| r.task.clone());
    let power = match query_power(ctx.win) {
        Ok(p) => Some(p),
        Err(e) => {
            unreadable.push(format!("the power scheme ({e})"));
            None
        }
    };
    let (last_wake, never_slept) = match query_event(ctx.win) {
        Ok(ev) if ev.found => (Some(last_wake_from_data(&ev.data)), false),
        Ok(_) => (None, true),
        Err(e) => {
            unreadable.push(format!("the last wake event ({e})"));
            (None, false)
        }
    };

    let mut differences: Vec<String> = Vec::new();
    let mut matches: Option<bool> = None;
    if let Some(setting) = &setting {
        if let Some(read) = &task_read {
            match (
                distro_of(ctx),
                ctx.user.as_deref(),
                ctx.program.as_deref(),
            ) {
                (Some(distro), Some(user), Some(program)) => {
                    differences = task_differences(
                        task.as_ref(),
                        read.me.as_deref(),
                        setting,
                        &distro,
                        user,
                        program,
                    );
                    matches = Some(differences.is_empty());
                }
                _ => unreadable.push(
                    "whether the task matches the setting (the distro, user or claudecat path is unknown)"
                        .to_owned(),
                ),
            }
        }
        // task unreadable: nothing is claimed either way
    } else if !setting_unreadable && task.is_some() {
        differences.push(
            "there is a wake-timer task but no setting for this host; set one or run `claudecat fleet wake-timer uninstall`"
                .to_owned(),
        );
    }

    let status = WakeStatus {
        host: ctx.host.clone(),
        setting: setting.as_ref().map(|s| s.to_value()),
        setting_unreadable,
        task,
        task_unreadable,
        matches,
        differences,
        last_wake,
        power,
        unreadable,
    };
    if json {
        (ctx.say)(&crate::fleet_sessions::shown_value(&status).to_string());
    } else {
        let say = |line: String| (ctx.say)(&line);
        let host = status.host.as_deref().unwrap_or("讀不到");
        match &status.setting {
            Some(s) => say(format!(
                "setting ({host}): days={} from={} to={} every={}",
                s["days"]
                    .as_array()
                    .map(|d| d
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(","))
                    .unwrap_or_default(),
                s["from"].as_str().unwrap_or("-"),
                s["to"].as_str().unwrap_or("-"),
                s["every"]
            )),
            None if status.setting_unreadable => say(format!("setting ({host}): 讀不到")),
            None => say(format!("setting ({host}): none")),
        }
        match (&status.task, status.task_unreadable) {
            (Some(t), _) => {
                say(format!(
                    "task: {} (enabled {}), next {}, last {} (result {})",
                    t.state.as_deref().unwrap_or("讀不到"),
                    t.enabled
                        .map_or_else(|| "讀不到".to_owned(), |b| b.to_string()),
                    t.next_run_at
                        .map_or_else(|| "讀不到".to_owned(), local_time),
                    t.last_run_at
                        .map_or_else(|| "讀不到".to_owned(), local_time),
                    t.last_result
                        .map_or_else(|| "讀不到".to_owned(), |r| r.to_string())
                ));
                for diff in &status.differences {
                    say(format!("differs: {diff}"));
                }
                match status.matches {
                    Some(true) => say("matches the setting".to_owned()),
                    Some(false) => say(
                        "does not match the setting; run `claudecat fleet wake-timer install`"
                            .to_owned(),
                    ),
                    None => {}
                }
            }
            (None, true) => say("task: 讀不到".to_owned()),
            (None, false) => say(format!("task: {TASK} is not installed")),
        }
        match (&status.last_wake, never_slept) {
            (Some(w), _) => {
                say(format!(
                    "last wake: {}{}",
                    w.woke_at.map_or_else(|| "讀不到".to_owned(), local_time),
                    w.source
                        .as_deref()
                        .map_or_else(String::new, |s| format!("（{}）", printable(s)))
                ));
                say(format!(
                    "from: {} (slept since {})",
                    w.from_state.as_deref().unwrap_or("讀不到"),
                    w.slept_at.map_or_else(|| "讀不到".to_owned(), local_time)
                ));
            }
            (None, true) => say(
                "last wake: never slept since the log began（系統紀錄開始以來沒有睡過）".to_owned(),
            ),
            (None, false) => say("last wake: 讀不到".to_owned()),
        }
        match &status.power {
            Some(p) => {
                say(format!(
                    "sleep timeout (mains): {}",
                    secs_text(p.sleep_secs)
                ));
                say(format!(
                    "hibernate timeout (mains): {}",
                    secs_text(p.hibernate_secs)
                ));
                say(format!(
                    "hybrid sleep: {}",
                    p.hybrid_sleep
                        .map_or_else(|| "讀不到".to_owned(), |n| n.to_string())
                ));
                say(format!(
                    "allow wake timers: {}",
                    p.wake_timers
                        .map_or_else(|| "讀不到".to_owned(), |n| n.to_string())
                ));
                say(format!(
                    "unattended sleep timeout: {}",
                    secs_text(p.unattended_sleep_secs)
                ));
            }
            None => say("power (mains): 讀不到".to_owned()),
        }
        for what in &status.unreadable {
            say(format!("cannot tell: {}", printable(what)));
        }
    }
    if status.matches == Some(false)
        || (!status.setting_unreadable && status.setting.is_none() && status.task.is_some())
    {
        NEEDS_PERSON_EXIT
    } else if !status.unreadable.is_empty() {
        1
    } else {
        0
    }
}

// ---- round ----

/// Where `systemd-run` is run from, given the `PATH` in effect: on that `PATH` first (the
/// way `cort` and `agy` are found for a service, whose `PATH` is not a login shell's),
/// else the usual places, else the bare name for the PATH to answer.
pub fn systemd_run_program_in(path: Option<&std::ffi::OsStr>) -> String {
    if let Some(found) = crate::gate::find_executable_on_path("systemd-run", path) {
        return found.to_string_lossy().into_owned();
    }
    for candidate in ["/usr/bin/systemd-run", "/bin/systemd-run"] {
        if Path::new(candidate).is_file() {
            return candidate.to_owned();
        }
    }
    "systemd-run".to_owned()
}

/// `fleet ensure` in a transient unit (`ensure_unit_args`) with `envs` set, waited at most
/// `budget`: past it only this `systemd-run` client is killed and reaped -- never the unit,
/// which goes on without it. Every exit path kills and reaps what was started here.
pub fn run_ensure_unit(
    program: &str,
    claudecat: &str,
    envs: &[(String, String)],
    budget: Duration,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    if budget.is_zero() {
        return Err("timed out before it started".to_owned());
    }
    let mut command = std::process::Command::new(program);
    command
        .args(ensure_unit_args(claudecat))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("{program} is not found"))
        }
        Err(e) => return Err(format!("{program} cannot be run: {e}")),
    };
    let kill_group = |child: &mut std::process::Child| {
        if let Ok(pid) = i32::try_from(child.id()) {
            if pid > 0 {
                // SAFETY: kill(2) takes a process group; the child was started in a group
                // of its own, whose id is its pid.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let began = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!(
                    "`fleet ensure` in a unit of its own ended with {status}"
                ))
            }
            Ok(None) => {}
            Err(e) => {
                kill_group(&mut child);
                return Err(format!("cannot wait for {program}: {e}"));
            }
        }
        if began.elapsed() >= budget {
            kill_group(&mut child);
            return Err(format!(
                "timed out after {} s; the systemd-run client was killed (the unit itself was not stopped)",
                budget.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn round(ctx: &Ctx) -> i32 {
    round_within(ctx, ROUND_TOTAL, RECORD_FOR, AFTER_ENSURE_FOR)
}

/// One reading of the last wake and the task's next start, as a wake record's fields
/// (without the host and when it was recorded).
#[derive(Clone, Debug, PartialEq, Eq)]
struct WakeSnapshot {
    woke_at: Option<String>,
    slept_at: Option<String>,
    source: Option<String>,
    from_state: Option<String>,
    next_at: Option<String>,
}

fn snapshot_of(last_wake: Option<&LastWakeInfo>, next_at: Option<u64>) -> WakeSnapshot {
    let rfc = |secs: Option<u64>| secs.map(crate::fleet::rfc3339_utc);
    WakeSnapshot {
        woke_at: rfc(last_wake.and_then(|w| w.woke_at)),
        slept_at: rfc(last_wake.and_then(|w| w.slept_at)),
        source: last_wake.and_then(|w| w.source.clone()),
        from_state: last_wake.and_then(|w| w.from_state.clone()),
        next_at: rfc(next_at),
    }
}

/// A wake record of one reading: `read_at` is the time (epoch seconds) that reading was
/// taken, and becomes `recorded_at` -- not the time of the write, which retries and a
/// slow network can delay. `UPSERT_WAKE_SQL` compares these times (fixed-width RFC 3339
/// UTC text, see `fleet_store`) so a delayed older record cannot replace a newer one.
fn wake_record(host: &str, snapshot: &WakeSnapshot, read_at: u64) -> WakeRecord {
    WakeRecord {
        host: host.to_owned(),
        woke_at: snapshot.woke_at.clone(),
        slept_at: snapshot.slept_at.clone(),
        source: snapshot.source.clone(),
        from_state: snapshot.from_state.clone(),
        next_at: snapshot.next_at.clone(),
        recorded_at: crate::fleet::rfc3339_utc(read_at),
    }
}

/// One write of one wake record, on a thread of its own at most `budget` long, through
/// `fleet_cmd::run_phase` (the one such pattern, shared): past the budget the write is
/// an ordinary failed record -- one stderr line from the caller, never a reason to keep
/// waiting. That matters because the store call's DNS resolution has no deadline of
/// its own (`fleet_store`): run synchronously it could keep the ensure from ever
/// starting. The abandoned thread is left to its own bound (ureq's timeouts end its
/// socket), exactly as `run_phase` documents for a push.
fn record_bounded(
    ctx: &Ctx,
    phase: &'static str,
    stage_total: Duration,
    budget: Duration,
    record: &WakeRecord,
) -> Result<(), String> {
    let record_wake = std::sync::Arc::clone(&ctx.record_wake);
    let record = record.clone();
    match crate::fleet_cmd::run_phase(phase, stage_total, budget, move || record_wake(&record)) {
        Ok(result) => result,
        Err(e) => Err(e.text),
    }
}

/// One round, in three stages, each with one deadline of its own (kept by
/// `ctx.steady`, never by the wall clock, which may be set right by hours just then):
/// - before the ensure, the two Windows readings, the record and its retries share
///   `record_for` (`RECORD_FOR`): each call gets what is left of that one deadline,
///   never a fresh one, and none starts once it is spent. A record failure there is
///   one line on stderr and never stops the ensure -- and every write runs through
///   `record_bounded`, so a stuck store cannot hold the stage either.
/// - the ensure unit then gets the rest of `total` (`ROUND_TOTAL`), and nothing of the
///   first stage beyond it.
/// - after the ensure -- also when it failed or its time was up -- the last wake and
///   next start are read once more (the wake event is written a few seconds after the
///   wake, so a round that starts at once may have read too early) and, where anything
///   differs from what was recorded, the first record failed or the wall clock was set
///   right since, recorded again (one
///   try, one line on stderr where that fails, the exit code unchanged): the second
///   reading and that write share `after_for` (`AFTER_ENSURE_FOR`), one deadline of
///   their own. A second reading that fails replaces nothing. `total + after_for`
///   stays below the task's execution time limit with room to spare (see the constants).
///
/// The first record before the ensure stays either way, with the time its reading was
/// taken as its `recorded_at`. This command itself never posts to the board.
fn round_within(ctx: &Ctx, total: Duration, record_for: Duration, after_for: Duration) -> i32 {
    let what = "round";
    if !ctx.wsl {
        return not_wsl(ctx, what);
    }
    let Some(host) = ctx.host.clone() else {
        return failed(ctx, what, "this machine's host name cannot be told");
    };
    let Some(claudecat) = ctx.program.clone() else {
        return failed(ctx, what, "the path of this claudecat cannot be told");
    };
    let ticks = |ctx: &Ctx| ctx.steady.elapsed().as_secs();
    let began = ticks(ctx);
    let deadline = began.saturating_add(record_for.as_secs());
    // what is left of this stage's one deadline, in whole seconds: every call of
    // the stage is given this and no more, and none starts once it is spent
    let left = |ctx: &Ctx| Duration::from_secs(deadline.saturating_sub(ticks(ctx)));
    let spent = || {
        format!(
            "no time left in the {} s record window",
            record_for.as_secs()
        )
    };
    // a wake that cannot be read is not "never slept": nothing is recorded then, so the
    // record there was stands until the second reading
    let (last_wake, wake_readable) = if left(ctx).is_zero() {
        (ctx.warn)(&format!(
            "fleet wake-timer {what}: the last wake cannot be read: {}",
            spent()
        ));
        (None, false)
    } else {
        match query_event_within(ctx.win, left(ctx)) {
            Ok(ev) if ev.found => (Some(last_wake_from_data(&ev.data)), true),
            Ok(_) => (None, true),
            Err(e) => {
                (ctx.warn)(&format!(
                    "fleet wake-timer {what}: the last wake cannot be read: {}",
                    printable(&e)
                ));
                (None, false)
            }
        }
    };
    let next_at = if left(ctx).is_zero() {
        (ctx.warn)(&format!(
            "fleet wake-timer {what}: the task's next start cannot be read: {}",
            spent()
        ));
        None
    } else {
        match query_task_within(ctx.win, left(ctx)) {
            Ok(read) => read.task.and_then(|t| t.next_run_at),
            Err(e) => {
                (ctx.warn)(&format!(
                    "fleet wake-timer {what}: the task's next start cannot be read: {}",
                    printable(&e)
                ));
                None
            }
        }
    };
    let first = snapshot_of(last_wake.as_ref(), next_at);
    // the record's `recorded_at` is when this reading was taken (now, its retries run
    // under the same record), not when a retry finally writes it
    let (first_at, first_tick) = (ctx.clock.now(), ticks(ctx));
    let record = wake_record(&host, &first, first_at);
    let failure: Option<String> = if !wake_readable {
        None
    } else {
        loop {
            let budget = left(ctx);
            if budget.is_zero() {
                break Some(spent());
            }
            match record_bounded(ctx, "record", record_for, budget, &record) {
                Ok(()) => break None,
                Err(e) => {
                    // a write abandoned at its budget has spent what was left of the
                    // stage: trying again would only wait past the deadline again
                    if e.starts_with("timed out during record") {
                        break Some(e);
                    }
                    let budget = left(ctx);
                    if budget.is_zero() {
                        break Some(e);
                    }
                    ctx.clock.sleep(RECORD_POLL.min(budget));
                }
            }
        }
    };
    let first_record_failed = failure.is_some() || !wake_readable;
    if let Some(e) = &failure {
        (ctx.warn)(&format!(
            "fleet wake-timer {what}: cannot record the last wake: {}",
            printable(e)
        ));
    }
    let elapsed = ticks(ctx).saturating_sub(began);
    let remaining = total.as_secs().saturating_sub(elapsed);
    let ensure_code = if remaining == 0 {
        (ctx.warn)(&format!(
            "fleet wake-timer {what}: time is up after {} s; the ensure was not started",
            total.as_secs()
        ));
        1
    } else {
        // `wsl.exe -e` has no login environment: without an XDG_RUNTIME_DIR the user
        // manager cannot be reached, so it is set for this call (and only this call)
        // from the uid.
        let xdg = (ctx.get_env)("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| format!("/run/user/{}", ctx.uid));
        let envs = vec![("XDG_RUNTIME_DIR".to_owned(), xdg)];
        let program = systemd_run_program_in(ctx.path_env.as_deref());
        match (ctx.run_ensure)(&program, &claudecat, &envs, Duration::from_secs(remaining)) {
            Ok(()) => 0,
            Err(e) => {
                (ctx.warn)(&format!(
                    "fleet wake-timer {what}: the ensure did not finish: {}",
                    printable(&e)
                ));
                1
            }
        }
    };
    // The second reading, after the ensure whatever its outcome: the wake event may
    // only have been written by now. It and the write it may cause share this stage's
    // one deadline (`after_for`), each call given what is left of it and none starting
    // once it is spent. A reading that fails replaces nothing.
    let after_deadline = ticks(ctx).saturating_add(after_for.as_secs());
    let after_left = |ctx: &Ctx| Duration::from_secs(after_deadline.saturating_sub(ticks(ctx)));
    let after_spent = || {
        format!(
            "no time left in the {} s after-ensure window",
            after_for.as_secs()
        )
    };
    let second = if after_left(ctx).is_zero() {
        Err(after_spent())
    } else {
        match query_event_within(ctx.win, after_left(ctx)) {
            Ok(ev) => {
                let second_wake = if ev.found {
                    Some(last_wake_from_data(&ev.data))
                } else {
                    None
                };
                if after_left(ctx).is_zero() {
                    Err(after_spent())
                } else {
                    match query_task_within(ctx.win, after_left(ctx)) {
                        Ok(read) => Ok(snapshot_of(
                            second_wake.as_ref(),
                            read.task.and_then(|t| t.next_run_at),
                        )),
                        Err(e) => Err(format!("the task's next start ({e})")),
                    }
                }
            }
            Err(e) => Err(format!("the last wake ({e})")),
        }
    };
    // a wall clock set right since the first record: that one carried a time that was hours
    // behind, and the store may have turned it down as older than what it had
    // (`UPSERT_WAKE_SQL`) without an error
    let clock_stepped = ctx
        .clock
        .now()
        .abs_diff(first_at + ticks(ctx).saturating_sub(first_tick))
        >= CLOCK_STEP_SECS;
    match second {
        Err(e) => {
            (ctx.warn)(&format!(
                "fleet wake-timer {what}: the last wake cannot be read again after the ensure: {}",
                printable(&e)
            ));
        }
        Ok(second) if first_record_failed || second != first || clock_stepped => {
            // again the record of a reading: its `recorded_at` is when that reading
            // was taken, before this one write of it
            let again = wake_record(&host, &second, ctx.clock.now());
            let failure = if after_left(ctx).is_zero() {
                Err(after_spent())
            } else {
                record_bounded(ctx, "record again", after_for, after_left(ctx), &again)
            };
            if let Err(e) = failure {
                (ctx.warn)(&format!(
                    "fleet wake-timer {what}: cannot record the last wake again: {}",
                    printable(&e)
                ));
            }
        }
        Ok(_) => {}
    }
    ensure_code
}

// ---- the fleet line ----

/// One host's wake-timer as `fleet --json` writes it on that host's own row: the setting
/// and its last recorded wake (`null` where none is recorded).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WakeTimerInfo {
    pub days: Vec<String>,
    pub from: String,
    pub to: String,
    pub every: u32,
    pub last_wake_at: Option<String>,
    pub last_source: Option<String>,
    pub next_at: Option<String>,
}

fn info_of(setting: &WakeTimerSetting, record: Option<&WakeRecord>) -> WakeTimerInfo {
    let woke_ok = record.is_some_and(|r| {
        r.woke_at
            .as_deref()
            .is_some_and(|t| crate::fleet_view::parse_rfc3339_utc(t).is_some())
    });
    WakeTimerInfo {
        days: setting.days.iter().map(|d| d.name().to_owned()).collect(),
        from: setting.from_hhmm(),
        to: setting.to_hhmm(),
        every: setting.every,
        last_wake_at: if woke_ok {
            record.and_then(|r| r.woke_at.clone())
        } else {
            None
        },
        last_source: if woke_ok {
            record.and_then(|r| r.source.clone())
        } else {
            None
        },
        next_at: record
            .and_then(|r| r.next_at.clone())
            .filter(|t| crate::fleet_view::parse_rfc3339_utc(t).is_some()),
    }
}

/// `M/D HH:MM` in Asia/Taipei (UTC+8, no daylight saving) of an epoch second.
pub fn taipei_md_hm(secs: u64) -> String {
    let shifted = secs + 8 * 3600;
    let days = i64::try_from(shifted / 86400).unwrap_or(0);
    let (_, month, day) = crate::dates::civil_from_days(days);
    let within = shifted % 86400;
    format!(
        "{month}/{day} {:02}:{:02}",
        within / 3600,
        (within % 3600) / 60
    )
}

/// The `wake_timer` field of every host with a setting, from its last wake record.
pub fn attach_wake_timers(
    rows: &mut [crate::fleet_view::Summary],
    settings: &[(String, WakeTimerSetting)],
    records: &[WakeRecord],
) {
    for row in rows {
        if let Some((_, setting)) = settings.iter().find(|(h, _)| h == &row.host) {
            let record = records.iter().find(|r| r.host == row.host);
            row.wake_timer = Some(info_of(setting, record));
        }
    }
}

/// The line `claudecat fleet` puts above its table for the hosts with a setting: the last
/// wake and the next one, where the next is still ahead; a next time already past is said
/// to have had no report, never shown as the next one. A record without a wake (the
/// machine never slept) still shows its known next start; 「尚無紀錄」 is only where there
/// is no record at all. `None` where no host has a setting. The record is looked up by
/// the host as stored; only the showing host is printable.
pub fn wake_timer_line(
    settings: &[(String, WakeTimerSetting)],
    records: &[WakeRecord],
    now: u64,
) -> Option<String> {
    if settings.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for (host, _setting) in settings {
        let shown_host = printable(host);
        let Some(record) = records.iter().find(|r| r.host == *host) else {
            parts.push(format!("{shown_host} 尚無紀錄"));
            continue;
        };
        let mut next_suffix = String::new();
        match record
            .next_at
            .as_deref()
            .and_then(crate::fleet_view::parse_rfc3339_utc)
        {
            Some(next) if next < now => next_suffix.push_str("、下次時間已過，沒有回報"),
            Some(next) => next_suffix.push_str(&format!("、下次 {}", taipei_md_hm(next))),
            None => {}
        }
        let woke = record
            .woke_at
            .as_deref()
            .and_then(crate::fleet_view::parse_rfc3339_utc);
        let part = match woke {
            Some(woke) => {
                let mut part = format!("{shown_host} 上次 {}", taipei_md_hm(woke));
                if let Some(source) = record.source.as_deref().filter(|s| !s.is_empty()) {
                    part.push_str(&format!("（{}）", printable(source)));
                }
                part.push_str(&next_suffix);
                part
            }
            None => format!("{shown_host} 沒有睡過的紀錄{next_suffix}"),
        };
        parts.push(part);
    }
    Some(format!("定時喚醒：{}", parts.join("、")))
}

// ---- the setting commands (any machine) ----

/// `fleet wake-timer show [host] [--json]`: every host's setting, or one host's. A stored
/// value that does not parse is named on stderr and counts as not set.
pub fn cmd_show(host: Option<String>, json: bool) -> i32 {
    let what = "wake-timer show";
    let host = match host.map(|h| crate::fleet_cmd::host_arg(&h)).transpose() {
        Ok(h) => h,
        Err(e) => return crate::fleet_cmd::fail(&format!("fleet {what}: {e}")),
    };
    let line = |host: &str, setting: &WakeTimerSetting| {
        format!(
            "{} days={} from={} to={} every={}",
            printable(host),
            setting.display_days(),
            setting.from_hhmm(),
            setting.to_hhmm(),
            setting.every
        )
    };
    if let Some(host) = &host {
        let value = match crate::fleet_cmd::with_store(what, |s| s.setting(&setting_key(host))) {
            Ok(v) => v,
            Err(e) => return crate::fleet_cmd::fail(&e),
        };
        let setting = match &value {
            None => None,
            Some(v) => match WakeTimerSetting::from_value(v) {
                Ok(s) => Some(s),
                Err(e) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "fleet {what}: the setting of {} cannot be read ({e}); it counts as not set",
                        printable(host)
                    );
                    None
                }
            },
        };
        let Some(setting) = setting else {
            return crate::fleet_cmd::fail(&format!(
                "fleet {what}: {host} has no wake-timer setting"
            ));
        };
        if json {
            let shown =
                crate::fleet_sessions::shown_value(&serde_json::json!({host: setting.to_value()}));
            println!("{shown}");
        } else {
            println!("{}", line(host, &setting));
        }
        return 0;
    }
    let stored = match crate::fleet_cmd::with_store(what, |s| s.wake_timer_settings()) {
        Ok(v) => v,
        Err(e) => return crate::fleet_cmd::fail(&e),
    };
    let mut parsed: BTreeMap<String, WakeTimerSetting> = BTreeMap::new();
    for (key, value) in &stored {
        let Some(host) = key.strip_prefix("wake_timer:") else {
            continue;
        };
        match WakeTimerSetting::from_value(value) {
            Ok(setting) => {
                parsed.insert(host.to_owned(), setting);
            }
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fleet {what}: the setting of {} cannot be read ({e}); it counts as not set",
                    printable(host)
                );
            }
        }
    }
    if json {
        let object: serde_json::Map<String, Value> = parsed
            .iter()
            .map(|(h, s)| (h.clone(), s.to_value()))
            .collect();
        println!(
            "{}",
            crate::fleet_sessions::shown_value(&Value::Object(object))
        );
    } else if parsed.is_empty() {
        println!("-");
    } else {
        for (host, setting) in &parsed {
            println!("{}", line(host, setting));
        }
    }
    0
}

/// `fleet wake-timer set <host> --days ... --from HH:MM --to HH:MM --every MINUTES`:
/// all four required, no default anywhere.
pub fn cmd_set(host: &str, days: &str, from: &str, to: &str, every: &str) -> i32 {
    let what = "wake-timer set";
    let host = match crate::fleet_cmd::host_arg(host) {
        Ok(h) => h,
        Err(e) => return crate::fleet_cmd::fail(&format!("fleet {what}: {e}")),
    };
    let setting = match WakeTimerSetting::parse_args(days, from, to, every) {
        Ok(s) => s,
        Err(e) => return crate::fleet_cmd::fail(&format!("fleet {what}: {e}")),
    };
    let now = crate::fleet::rfc3339_utc(crate::gate::unix_now());
    if let Err(e) = crate::fleet_cmd::with_store(what, |s| {
        s.set_setting(&setting_key(&host), &setting.to_json_string(), &now)
    }) {
        return crate::fleet_cmd::fail(&e);
    }
    println!(
        "saved: {} wake_timer days={} from={} to={} every={}",
        host,
        setting.display_days(),
        setting.from_hhmm(),
        setting.to_hhmm(),
        setting.every
    );
    0
}

/// `fleet wake-timer rm <host>`: what is not set is exit 1, as `patrol notify rm`. A
/// stored value that does not parse is named on stderr and counts as not set for every
/// reader; the key itself is still taken away, as `patrol notify rm` takes its own.
pub fn cmd_rm(host: &str) -> i32 {
    let what = "wake-timer rm";
    let host = match crate::fleet_cmd::host_arg(host) {
        Ok(h) => h,
        Err(e) => return crate::fleet_cmd::fail(&format!("fleet {what}: {e}")),
    };
    let key = setting_key(&host);
    let value = match crate::fleet_cmd::with_store(what, |s| s.setting(&key)) {
        Ok(v) => v,
        Err(e) => return crate::fleet_cmd::fail(&e),
    };
    let Some(value) = value else {
        return crate::fleet_cmd::fail(&format!("fleet {what}: {host} has no wake-timer setting"));
    };
    if let Err(e) = WakeTimerSetting::from_value(&value) {
        let _ = writeln!(
            std::io::stderr(),
            "fleet {what}: the setting of {} cannot be read ({e}); it counts as not set",
            printable(&host)
        );
    }
    match crate::fleet_cmd::with_store(what, |s| s.remove_setting(&key)) {
        Ok(true) => {
            println!("removed: {host}");
            0
        }
        Ok(false) => {
            crate::fleet_cmd::fail(&format!("fleet {what}: {host} has no wake-timer setting"))
        }
        Err(e) => crate::fleet_cmd::fail(&e),
    }
}

// ---- this machine ----

/// The store where there is one: a missing or unreachable Turso configuration must not
/// stop `uninstall` (which never reads it), `status` (which shows the setting as
/// 讀不到 and the rest), or `round` (whose record then fails without stopping the
/// ensure). Only `install` needs the setting, and it already fails on an unreadable one.
fn with_ctx(warn: &dyn Fn(&str), f: impl FnOnce(&Ctx) -> i32) -> i32 {
    let (store, store_error) = match crate::fleet_cmd::open_store() {
        Ok(s) => (Some(std::sync::Arc::new(s)), String::new()),
        Err(e) => (None, e),
    };
    let clock = crate::fleet_ensure::SystemClock::starting_at(None);
    let steady = crate::fleet_patrol::SystemClock(Instant::now());
    let ctx = Ctx {
        wsl: crate::fleet_wsl::is_wsl_this_machine(),
        host: crate::host::resolve_host(),
        distro_env: std::env::var("WSL_DISTRO_NAME")
            .ok()
            .filter(|d| !d.is_empty()),
        user: crate::fleet_wsl::user_name(),
        program: std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned)),
        win: &crate::fleet_wsl::Interop,
        clock: &clock,
        steady: &steady,
        // SAFETY: `geteuid` has no preconditions.
        uid: unsafe { libc::geteuid() },
        path_env: std::env::var_os("PATH"),
        get_env: &|k| std::env::var(k).ok(),
        read_setting: &|key| match &store {
            Some(store) => store.setting(key),
            None => Err(store_error.clone()),
        },
        // shared (see `Ctx::record_wake`): the closure owns its store, so a write a
        // round abandons on its thread keeps nothing borrowed from this frame
        record_wake: std::sync::Arc::new({
            let store = store.clone();
            let store_error = store_error.clone();
            move |record| match &store {
                Some(store) => store.upsert_wake_record(record),
                None => Err(store_error.clone()),
            }
        }),
        run_ensure: &run_ensure_unit,
        say: &|line| println!("{line}"),
        warn,
    };
    f(&ctx)
}

pub fn cmd_install(print: bool) -> i32 {
    with_ctx(&on_stderr, |ctx| install(ctx, print))
}

pub fn cmd_uninstall() -> i32 {
    with_ctx(&on_stderr, uninstall)
}

pub fn cmd_status(json: bool) -> i32 {
    with_ctx(&on_stderr, |ctx| status(ctx, json))
}

/// The scheduled task has no window, and what its round says on stderr is seen by nobody, so
/// every such line goes to the journal too, and how the round ended:
/// `journalctl -t claudecat-wake-timer`.
pub fn cmd_round() -> i32 {
    let journal = Path::new(JOURNAL_SOCKET);
    let warn = |line: &str| {
        on_stderr(line);
        to_journal(journal, 4, line);
    };
    let code = with_ctx(&warn, round);
    if code == 0 {
        to_journal(
            journal,
            6,
            "fleet wake-timer round: done, the ensure finished",
        );
    } else {
        to_journal(
            journal,
            4,
            &format!("fleet wake-timer round: ended with {code}"),
        );
    }
    code
}

fn on_stderr(line: &str) {
    eprintln!("{line}");
}

/// Where the journal takes entries in its own protocol, from any user.
const JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";

/// One entry of the journal: best-effort, as a round is never to fail over it. A line break
/// would begin another field of the entry, so there is none in `line`.
fn to_journal(socket: &Path, priority: u8, line: &str) {
    let entry = format!(
        "SYSLOG_IDENTIFIER={TASK}\nPRIORITY={priority}\nMESSAGE={}\n",
        line.replace(['\n', '\r'], " ")
    );
    if let Ok(from) = std::os::unix::net::UnixDatagram::unbound() {
        let _ = from.set_nonblocking(true);
        let _ = from.send_to(entry.as_bytes(), socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::os::unix::fs::PermissionsExt;

    const NOW: u64 = 1_796_900_000;
    const PROGRAM: &str = "/home/example/.cargo/bin/claudecat";
    const ARGS: &str =
        "--headless wsl.exe -d Ubuntu -u me -e /home/example/.cargo/bin/claudecat fleet wake-timer round";

    fn example_setting() -> WakeTimerSetting {
        WakeTimerSetting::parse_args("mon-fri", "09:00", "18:00", "30").unwrap()
    }

    struct FakeClock(std::sync::Arc<std::sync::atomic::AtomicU64>);
    impl Clock for FakeClock {
        fn now(&self) -> u64 {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn sleep(&self, d: Duration) {
            self.0
                .fetch_add(d.as_secs().max(1), std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The time since the command began: the fake wall clock's, less the seconds of it that
    /// were a step of the wall clock and not time that passed.
    struct FakeSteady {
        wall: std::sync::Arc<std::sync::atomic::AtomicU64>,
        stepped: Cell<u64>,
    }
    impl crate::fleet_patrol::Clock for FakeSteady {
        fn elapsed(&self) -> Duration {
            let wall = self.wall.load(std::sync::atomic::Ordering::SeqCst);
            Duration::from_secs((wall - NOW).saturating_sub(self.stepped.get()))
        }
    }

    struct FakeWindows {
        calls: RefCell<Vec<Vec<String>>>,
        /// The budget each PowerShell call was given, in order.
        budgets: RefCell<Vec<Duration>>,
        /// Fake seconds each call uses up before answering, in order.
        advance: RefCell<VecDeque<u64>>,
        clock: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
        replies: RefCell<VecDeque<Result<String, String>>>,
        root: RefCell<Result<String, String>>,
    }
    impl FakeWindows {
        fn new() -> FakeWindows {
            FakeWindows {
                calls: RefCell::new(Vec::new()),
                budgets: RefCell::new(Vec::new()),
                advance: RefCell::default(),
                clock: None,
                replies: RefCell::default(),
                root: RefCell::new(Ok(r"\\wsl.localhost\Ubuntu\".to_owned())),
            }
        }
        fn with_clock(clock: std::sync::Arc<std::sync::atomic::AtomicU64>) -> FakeWindows {
            let mut win = FakeWindows::new();
            win.clock = Some(clock);
            win
        }
        /// Each following PowerShell call uses up this many fake seconds before answering.
        fn advance(&self, secs: &[u64]) {
            self.advance.borrow_mut().extend(secs.iter().copied());
        }
        fn budgets(&self) -> Vec<Duration> {
            self.budgets.borrow().clone()
        }
        fn reply(&self, v: &Value) {
            self.replies.borrow_mut().push_back(Ok(v.to_string()));
        }
        fn reply_text(&self, text: &str) {
            self.replies.borrow_mut().push_back(Ok(text.to_owned()));
        }
        fn scripts(&self) -> Vec<String> {
            self.calls
                .borrow()
                .iter()
                .filter_map(|c| c.last().cloned())
                .collect()
        }
    }
    impl Windows for FakeWindows {
        fn powershell(&self, args: &[&str], budget: Duration) -> Result<String, String> {
            self.budgets.borrow_mut().push(budget);
            if let Some(secs) = self.advance.borrow_mut().pop_front() {
                if let Some(clock) = &self.clock {
                    clock.fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
                }
            }
            self.calls
                .borrow_mut()
                .push(args.iter().map(|a| (*a).to_owned()).collect());
            self.replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err("no reply".to_owned()))
        }
        fn unix_path(&self, _windows: &str) -> Result<std::path::PathBuf, String> {
            Err("not used".to_owned())
        }
        fn windows_path(&self, unix: &Path) -> Result<String, String> {
            assert_eq!(unix, Path::new("/"));
            self.root.borrow().clone()
        }
    }

    /// What one run of the ensure starter was given: program, env, budget.
    type EnsuredCall = (String, Vec<(String, String)>, Duration);

    /// A store write that blocks: while `block` stands, every record attempt first
    /// uses up `advance_secs` of the fake clock, then waits until `release`. The
    /// attempt counts itself finished on its way out, so a test can reap what its
    /// abandoned thread started before ending.
    struct RecordGate {
        released: std::sync::Mutex<bool>,
        released_cv: std::sync::Condvar,
        entered: std::sync::atomic::AtomicUsize,
        finished: std::sync::atomic::AtomicUsize,
        block: std::sync::atomic::AtomicBool,
        advance_secs: std::sync::atomic::AtomicU64,
        clock: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }
    impl RecordGate {
        fn new(clock: std::sync::Arc<std::sync::atomic::AtomicU64>) -> RecordGate {
            RecordGate {
                released: std::sync::Mutex::new(false),
                released_cv: std::sync::Condvar::new(),
                entered: std::sync::atomic::AtomicUsize::new(0),
                finished: std::sync::atomic::AtomicUsize::new(0),
                block: std::sync::atomic::AtomicBool::new(false),
                advance_secs: std::sync::atomic::AtomicU64::new(0),
                clock,
            }
        }
        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.released_cv.notify_all();
        }
        fn wait(&self) {
            self.entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let secs = self.advance_secs.load(std::sync::atomic::Ordering::SeqCst);
            if secs > 0 {
                self.clock
                    .fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
            }
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.released_cv.wait(released).unwrap();
            }
            self.finished
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        /// Poll until `n` blocked attempts have finished (they were released first).
        fn wait_finished(&self, n: usize) -> bool {
            let began = Instant::now();
            while began.elapsed() < Duration::from_secs(5) {
                if self.finished.load(std::sync::atomic::Ordering::SeqCst) >= n {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }
    }

    struct H {
        tmp: tempfile::TempDir,
        win: FakeWindows,
        clock: FakeClock,
        steady: FakeSteady,
        wsl: Cell<bool>,
        host: RefCell<Option<String>>,
        distro_env: RefCell<Option<String>>,
        user: RefCell<Option<String>>,
        program: RefCell<Option<String>>,
        uid: Cell<u32>,
        path_env: RefCell<Option<std::ffi::OsString>>,
        xdg: RefCell<Option<String>>,
        setting: RefCell<Result<Option<String>, String>>,
        /// Every record attempt made, in order, whatever its outcome. Behind a mutex
        /// with the other record state: a round writes on a thread of its own
        /// (`record_bounded`), so the fake store must be `Send + Sync` like the real one.
        record_attempts: std::sync::Arc<std::sync::Mutex<Vec<WakeRecord>>>,
        /// Fail this many record attempts, then go by `record_result`.
        record_failures: std::sync::Arc<std::sync::Mutex<u32>>,
        record_result: std::sync::Arc<std::sync::Mutex<Result<(), String>>>,
        /// A store write that blocks until released (see `RecordGate`).
        record_gate: std::sync::Arc<RecordGate>,
        ensure_result: RefCell<Result<(), String>>,
        said: RefCell<Vec<String>>,
        warned: RefCell<Vec<String>>,
        order: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        ensured_with: RefCell<Vec<EnsuredCall>>,
    }

    impl H {
        fn new() -> H {
            let tmp = tempfile::tempdir().unwrap();
            let clock_secs = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(NOW));
            let gate = RecordGate::new(std::sync::Arc::clone(&clock_secs));
            H {
                tmp,
                win: FakeWindows::with_clock(std::sync::Arc::clone(&clock_secs)),
                steady: FakeSteady {
                    wall: std::sync::Arc::clone(&clock_secs),
                    stepped: Cell::new(0),
                },
                clock: FakeClock(clock_secs),
                wsl: Cell::new(true),
                host: RefCell::new(Some("alpha".to_owned())),
                distro_env: RefCell::new(Some("Ubuntu".to_owned())),
                user: RefCell::new(Some("me".to_owned())),
                program: RefCell::new(Some(PROGRAM.to_owned())),
                uid: Cell::new(4242),
                path_env: RefCell::new(None),
                xdg: RefCell::new(None),
                record_attempts: std::sync::Arc::default(),
                setting: RefCell::new(Ok(Some(example_setting().to_json_string()))),
                record_failures: std::sync::Arc::new(std::sync::Mutex::new(0)),
                record_result: std::sync::Arc::new(std::sync::Mutex::new(Ok(()))),
                record_gate: std::sync::Arc::new(gate),
                ensure_result: RefCell::new(Ok(())),
                said: RefCell::default(),
                warned: RefCell::default(),
                order: std::sync::Arc::default(),
                ensured_with: RefCell::default(),
            }
        }
        fn run(&self, f: impl Fn(&Ctx) -> i32) -> i32 {
            let ctx = Ctx {
                wsl: self.wsl.get(),
                host: self.host.borrow().clone(),
                distro_env: self.distro_env.borrow().clone(),
                user: self.user.borrow().clone(),
                program: self.program.borrow().clone(),
                win: &self.win,
                clock: &self.clock,
                steady: &self.steady,
                uid: self.uid.get(),
                path_env: self.path_env.borrow().clone(),
                get_env: &|k| {
                    if k == "XDG_RUNTIME_DIR" {
                        self.xdg.borrow().clone()
                    } else {
                        None
                    }
                },
                read_setting: &|key| {
                    assert_eq!(key, "wake_timer:alpha");
                    self.setting.borrow().clone()
                },
                record_wake: std::sync::Arc::new({
                    let attempts = std::sync::Arc::clone(&self.record_attempts);
                    let failures = std::sync::Arc::clone(&self.record_failures);
                    let result = std::sync::Arc::clone(&self.record_result);
                    let gate = std::sync::Arc::clone(&self.record_gate);
                    let order = std::sync::Arc::clone(&self.order);
                    move |record| {
                        attempts.lock().unwrap().push(record.clone());
                        order
                            .lock()
                            .unwrap()
                            .push(format!("record:{}", record.host));
                        if gate.block.load(std::sync::atomic::Ordering::SeqCst) {
                            gate.wait();
                            return Err("the blocked store answered at last".to_owned());
                        }
                        let mut failures = failures.lock().unwrap();
                        if *failures > 0 {
                            *failures -= 1;
                            return Err("no network yet".to_owned());
                        }
                        drop(failures);
                        result.lock().unwrap().clone()
                    }
                }),
                run_ensure: &|program, claudecat, envs, budget| {
                    assert_eq!(claudecat, PROGRAM);
                    self.order.lock().unwrap().push("ensure".to_owned());
                    self.ensured_with.borrow_mut().push((
                        program.to_owned(),
                        envs.to_vec(),
                        budget,
                    ));
                    self.ensure_result.borrow().clone()
                },
                say: &|l| self.said.borrow_mut().push(l.to_owned()),
                warn: &|l| self.warned.borrow_mut().push(l.to_owned()),
            };
            f(&ctx)
        }
        fn said(&self) -> String {
            self.said.borrow().join("\n")
        }
        fn warned(&self) -> String {
            self.warned.borrow().join("\n")
        }
    }

    fn tz_value(offset: i64, dst: bool) -> Value {
        json!({"id": "Taipei Standard Time", "base_offset_secs": offset, "supports_dst": dst})
    }

    fn task_value() -> Value {
        json!({
            "me": "EXAMPLE\\me",
            "task": {
                "state": "Ready", "enabled": true, "next_run_at": 1_797_000_000,
                "last_run_at": 1_796_800_000, "last_result": 0,
                "user_id": "me", "logon_type": "Interactive", "run_level": "Limited",
                "multiple_instances": "IgnoreNew", "wake_to_run": true,
                "disallow_start_if_on_batteries": false, "stop_if_going_on_batteries": false,
                "execution_time_limit": "PT20M", "start_when_available": false,
                "triggers_count": 1, "actions_count": 1,
                "trigger_class": "MSFT_TaskWeeklyTrigger", "trigger_start": "2026-12-11T01:00:00Z",
                "trigger_days": 62, "trigger_enabled": true, "trigger_weeks_interval": 1, "trigger_end": "",
                "repetition_interval": "PT30M", "repetition_duration": "PT9H1M",
                "repetition_stop_at_duration_end": false,
                "action_execute": "conhost.exe", "action_arguments": ARGS
            }
        })
    }

    fn power_value(wake: Option<u64>) -> Value {
        json!({"sleep_secs": 900, "hibernate_secs": 0, "hybrid_sleep": 1,
               "wake_timers": wake, "unattended_sleep_secs": 120})
    }

    fn event_value(data: Value) -> Value {
        json!({"found": true, "data": data})
    }

    fn event_data(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut data: BTreeMap<String, String> = [
            ("SleepTime", "2026-11-01T06:13:25.4748218Z"),
            ("WakeTime", "2026-11-01T06:30:00.123Z"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        for (k, v) in extra {
            data.insert((*k).to_owned(), (*v).to_owned());
        }
        data
    }

    // ---- the setting ----

    #[test]
    fn the_setting_takes_the_forms_named_and_the_last_start_is_at_to() {
        let s = example_setting();
        assert_eq!(s.days.len(), 5);
        assert_eq!(s.display_days(), "mon-fri");
        assert_eq!(s.starts().first(), Some(&540));
        assert_eq!(
            *s.starts().last().unwrap(),
            1080,
            "the last start is at to (18:00)"
        );
        assert_eq!(
            s.repetition_duration_minutes(),
            s.window_minutes() + 1,
            "the duration reaches one minute past to"
        );
        let listed = WakeTimerSetting::parse_args("mon,wed,fri", "09:00", "10:00", "5").unwrap();
        assert_eq!(listed.display_days(), "mon,wed,fri");
        let one = WakeTimerSetting::parse_args("sun", "00:00", "23:59", "1439").unwrap();
        assert_eq!(*one.starts().last().unwrap(), 1439);
        let round_trip: WakeTimerSetting =
            WakeTimerSetting::from_value(&s.to_json_string()).unwrap();
        assert_eq!(round_trip, s);
    }

    #[test]
    fn each_bad_form_of_the_setting_is_refused() {
        for days in [
            "",
            "monday",
            "fri-mon",
            "mon-",
            "-fri",
            "mon,,tue",
            "mon,mon",
            "mon-fri-x",
            "mo",
            "mon tue",
        ] {
            assert!(
                WakeTimerSetting::parse_args(days, "09:00", "18:00", "30").is_err(),
                "days {days:?}"
            );
        }
        for from in [
            "9:00", "24:00", "09:60", "09-00", "0900", "09:0", "ab:cd", "",
        ] {
            assert!(
                WakeTimerSetting::parse_args("mon", from, "18:00", "30").is_err(),
                "from {from:?}"
            );
        }
        for to in ["9:00", "24:00", "18:60", ""] {
            assert!(
                WakeTimerSetting::parse_args("mon", "09:00", to, "30").is_err(),
                "to {to:?}"
            );
        }
        // from must be before to
        for (from, to) in [("18:00", "09:00"), ("09:00", "09:00")] {
            assert!(
                WakeTimerSetting::parse_args("mon", from, to, "5").is_err(),
                "{from}-{to}"
            );
        }
        for every in ["", "0", "4", "-5", "abc", "1.5", " 30"] {
            assert!(
                WakeTimerSetting::parse_args("mon", "09:00", "10:00", every).is_err(),
                "every {every:?}"
            );
        }
        assert!(
            WakeTimerSetting::parse_args("mon", "09:00", "10:00", "61").is_err(),
            "every past the window"
        );
        assert!(
            WakeTimerSetting::parse_args("mon", "09:00", "10:00", "60").is_ok(),
            "every exactly the window"
        );
        // every must divide the window, so the last start is at `to`: 09:00-10:00 every
        // 40 would last start at 09:40 and silently shorten the window, and is refused
        // naming that last start
        for (from, to, every, last) in [
            ("09:00", "10:00", "40", "09:40"),
            ("09:00", "18:00", "50", "17:20"),
            ("09:00", "09:30", "7", "09:28"),
        ] {
            let err = WakeTimerSetting::parse_args("mon", from, to, every).unwrap_err();
            assert!(
                err.contains("does not divide"),
                "{from}-{to}/{every}: {err}"
            );
            assert!(err.contains(last), "{from}-{to}/{every}: {err}");
            assert!(err.contains(to), "{from}-{to}/{every}: {err}");
        }
        assert!(
            WakeTimerSetting::parse_args("mon", "09:00", "18:00", "30").is_ok(),
            "09:00-18:00 every 30 divides the window and stays valid"
        );
    }

    #[test]
    fn a_stored_value_that_does_not_parse_is_refused_as_unreadable() {
        for bad in [
            "",
            "not json",
            "{}",
            r#"{"days":"mon-fri","from":"09:00","to":"18:00","every":30}"#,
            r#"{"days":["monday"],"from":"09:00","to":"18:00","every":30}"#,
            r#"{"days":["mon","mon"],"from":"09:00","to":"18:00","every":30}"#,
            r#"{"days":[],"from":"09:00","to":"18:00","every":30}"#,
            r#"{"days":["mon"],"from":"9:00","to":"18:00","every":30}"#,
            r#"{"days":["mon"],"from":"18:00","to":"09:00","every":30}"#,
            r#"{"days":["mon"],"from":"09:00","to":"18:00","every":4}"#,
            r#"{"days":["mon"],"from":"09:00","to":"18:00","every":"30"}"#,
            r#"{"days":["mon"],"from":"09:00","to":"18:00"}"#,
            r#"{"days":["mon"],"from":"09:00","to":"18:00","every":30,"extra":1}"#,
            // a stored value whose every does not divide its window is held to the
            // same rule as `set`
            r#"{"days":["mon"],"from":"09:00","to":"10:00","every":40}"#,
        ] {
            assert!(WakeTimerSetting::from_value(bad).is_err(), "{bad}");
        }
    }

    // ---- the scripts ----

    #[test]
    fn the_install_script_is_the_task_as_named_and_asks_for_no_elevation() {
        let s = install_script(&example_setting(), "Ubuntu", "me", PROGRAM).unwrap();
        for part in [
            "$name = 'claudecat-wake-timer'\n",
            &format!("-Execute 'conhost.exe' -Argument '{ARGS}'"),
            "$at = Get-Date -Hour 9 -Minute 0 -Second 0",
            "$trigger = New-ScheduledTaskTrigger -Weekly -DaysOfWeek Monday,Tuesday,Wednesday,Thursday,Friday -At $at\n",
            "$trigger.Repetition = (New-ScheduledTaskTrigger -Once -At $at -RepetitionInterval (New-TimeSpan -Minutes 30) -RepetitionDuration (New-TimeSpan -Minutes 541)).Repetition\n",
            "$trigger.Repetition.StopAtDurationEnd = $false\n",
            "-UserId ($env:USERDOMAIN + '\\' + $env:USERNAME) -LogonType Interactive -RunLevel Limited",
            "-WakeToRun -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Minutes 20)",
            "Register-ScheduledTask -TaskName $name -TaskPath '\\'",
            "-Force",
            "$denied = ($_.CategoryInfo.Category -eq 'PermissionDenied' -or $_.FullyQualifiedErrorId -like '*0x80070005*')",
        ] {
            assert!(s.contains(part), "missing {part}\n{s}");
        }
        assert!(
            !s.contains(
                "-Weekly -DaysOfWeek Monday,Tuesday,Wednesday,Thursday,Friday -At $at -RepetitionInterval"
            ),
            "the weekly trigger takes no repetition of its own (ambiguous parameter set):\n{s}"
        );
        assert!(!s.contains("RunAs"), "{s}");
        assert!(!s.contains('"'), "{s}");
        assert!(!s.contains("StartWhenAvailable"), "{s}");
        assert!(s.is_ascii(), "{s}");
        let u = uninstall_script();
        assert!(
            u.contains("Unregister-ScheduledTask -TaskName $name -TaskPath '\\' -Confirm:$false"),
            "{u}"
        );
        assert!(!u.contains("RunAs"), "{u}");
        assert!(!u.contains('"'), "{u}");
    }

    #[test]
    fn an_odd_distro_user_or_path_is_never_written_into_the_script() {
        let setting = example_setting();
        for bad in ["", "a b", "x';calc", "-d", "a\"b", "$(x)", "中"] {
            assert!(
                install_script(&setting, bad, "me", PROGRAM).is_err(),
                "distro {bad:?}"
            );
            assert!(
                install_script(&setting, "Ubuntu", bad, PROGRAM).is_err(),
                "user {bad:?}"
            );
        }
        for bad in [
            "",
            "relative/claudecat",
            "/home/a b/claudecat",
            "/home/a'; claudecat",
            "/home/a\"b/claudecat",
            "/home/a$b/claudecat",
            "/home/a`b/claudecat",
            "/home/a:b/claudecat",
            "/home/a\\b/claudecat",
        ] {
            assert!(
                install_script(&setting, "Ubuntu", "me", bad).is_err(),
                "path {bad:?}"
            );
        }
        assert!(install_script(&setting, "Ubuntu", "me", "/opt/x-y_z.1/claudecat").is_ok());
    }

    #[test]
    fn durations_read_back_in_seconds() {
        assert_eq!(parse_iso_duration_secs("PT30M"), Some(1800));
        assert_eq!(parse_iso_duration_secs("PT9H1M"), Some(9 * 3600 + 60));
        assert_eq!(parse_iso_duration_secs("PT20M0S"), Some(1200));
        assert_eq!(parse_iso_duration_secs("P1D"), Some(86400));
        assert_eq!(parse_iso_duration_secs("P1DT2H"), Some(86400 + 7200));
        for bad in ["", "PT", "30M", "PT30X", "PTM30", "P1Y"] {
            assert_eq!(parse_iso_duration_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_trigger_start_is_compared_as_a_time_of_day_in_utc8() {
        // Z: 09:00 in Taipei is 01:00 UTC, as a boundary made from -At reads here
        assert_eq!(
            trigger_start_taipei_hhmm("2026-12-11T01:00:00Z").as_deref(),
            Some("09:00")
        );
        assert_eq!(
            trigger_start_taipei_hhmm("2026-12-11T01:00:00.500Z").as_deref(),
            Some("09:00")
        );
        // an offset is converted into UTC+8
        assert_eq!(
            trigger_start_taipei_hhmm("2026-12-11T09:00:00+08:00").as_deref(),
            Some("09:00")
        );
        assert_eq!(
            trigger_start_taipei_hhmm("2026-12-11T10:00:00+09:00").as_deref(),
            Some("09:00")
        );
        assert_eq!(
            trigger_start_taipei_hhmm("2026-12-11T06:00:00-03:00").as_deref(),
            Some("17:00")
        );
        // no zone: local time as written
        assert_eq!(
            trigger_start_taipei_hhmm("2010-12-16T09:00:00").as_deref(),
            Some("09:00")
        );
        assert_eq!(
            trigger_start_taipei_hhmm("2010-12-16T03:00:00").as_deref(),
            Some("03:00")
        );
        for bad in ["", "09:00", "2026-12-11", "2026-12-11T25:00:00Z", "x"] {
            assert_eq!(trigger_start_taipei_hhmm(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_script_and_query_of_this_file_has_no_double_quote() {
        // as sent: the two mutating scripts as built, and every read-only query body
        let installed = install_script(&example_setting(), "Ubuntu", "me", PROGRAM).unwrap();
        let task_query = QUERY_TASK.replace("@TASK@", TASK);
        let power_query = QUERY_POWER
            .replace("@SLEEP@", SLEEP_SETTING)
            .replace("@HIBERNATE@", HIBERNATE_SETTING)
            .replace("@HYBRID@", HYBRID_SLEEP_SETTING)
            .replace("@WAKE@", WAKE_TIMERS_SETTING)
            .replace("@UNATTENDED@", UNATTENDED_SLEEP_SETTING);
        for body in [
            installed.as_str(),
            UNREGISTER_SCRIPT,
            task_query.as_str(),
            QUERY_TIMEZONE,
            power_query.as_str(),
            QUERY_EVENT,
        ] {
            assert!(!body.contains('"'), "{body}");
            assert!(body.is_ascii(), "{body}");
            assert!(!body.contains("RunAs"), "{body}");
        }
        assert!(
            QUERY_EVENT.contains(
                "Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Microsoft-Windows-Power-Troubleshooter'; Id = 1 }"
            ),
            "{QUERY_EVENT}"
        );
        assert!(
            !QUERY_EVENT.contains("-LogName"),
            "no second parameter set beside the filter hashtable: {QUERY_EVENT}"
        );
        assert!(
            QUERY_EVENT.contains("[string]$_.FullyQualifiedErrorId")
                && QUERY_EVENT.contains("$errorId -like 'NoMatchingEventsFound*'"),
            "{QUERY_EVENT}"
        );
        let power = QUERY_POWER
            .replace("@HYBRID@", HYBRID_SLEEP_SETTING)
            .replace("@WAKE@", WAKE_TIMERS_SETTING)
            .replace("@UNATTENDED@", UNATTENDED_SLEEP_SETTING);
        assert!(power.contains(HYBRID_SLEEP_SETTING));
        assert!(power.contains(WAKE_TIMERS_SETTING));
        assert!(power.contains(UNATTENDED_SLEEP_SETTING));
        assert!(QUERY_POWER.contains(r"}\AC\{"));
        // QUERY_TASK reads each compared property from the object's real property
        // name: the trigger/action counts off the task, and Enabled, WeeksInterval
        // and EndBoundary off the trigger itself
        for part in [
            "$trigCount = @($t.Triggers).Count; $actCount = @($t.Actions).Count",
            "$trig.Enabled",
            "$trig.WeeksInterval",
            "$trig.EndBoundary",
            "triggers_count = $trigCount; actions_count = $actCount",
            "trigger_enabled = $trigEnabled; trigger_weeks_interval = $trigWeeks; trigger_end = $trigEnd",
        ] {
            assert!(QUERY_TASK.contains(part), "missing {part}\n{QUERY_TASK}");
        }
        // and the lookup of the task is never silenced into absence: only the
        // confirmed not-found (`ObjectNotFound`) may read as "not there", in the
        // query and in the uninstall script alike
        for body in [QUERY_TASK, UNREGISTER_SCRIPT] {
            assert!(body.contains("-ErrorAction Stop } catch { "), "{body}");
            assert!(
                body.contains("$_.CategoryInfo.Category -eq 'ObjectNotFound'"),
                "{body}"
            );
            assert!(
                !body.contains("Get-ScheduledTask -TaskName $name -TaskPath '\\' -ErrorAction SilentlyContinue")
                    && !body.contains("Get-ScheduledTask -TaskName '@TASK@' -TaskPath '\\' -ErrorAction SilentlyContinue"),
                "{body}"
            );
        }
    }

    // ---- the event ----

    #[test]
    fn the_event_in_version_0_is_a_device_without_any_timer_words() {
        let w = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "5"),
            ("WakeSourceText", "Example NIC"),
            ("TargetState", "4"),
        ]));
        assert_eq!(w.source.as_deref(), Some("裝置（Example NIC）"));
        assert_eq!(w.from_state.as_deref(), Some("睡眠"));
        assert_eq!(
            w.woke_at,
            crate::fleet_view::parse_rfc3339_utc("2026-11-01T06:30:00Z")
        );
        assert_eq!(
            w.slept_at,
            crate::fleet_view::parse_rfc3339_utc("2026-11-01T06:13:25Z")
        );
    }

    #[test]
    fn the_event_in_version_3_names_ours_only_where_our_name_is() {
        let ours = last_wake_from_data(&event_data(&[
            ("WakeTimerOwner", r"\claudecat-wake-timer"),
            ("WakeTimerContext", "x"),
            ("TargetState", "4"),
        ]));
        assert_eq!(ours.source.as_deref(), Some("計時器"));
        let ours_by_context = last_wake_from_data(&event_data(&[
            ("WakeTimerOwner", "TaskScheduler"),
            ("WakeTimerContext", "claudecat-wake-timer"),
            ("TargetState", "5"),
        ]));
        assert_eq!(ours_by_context.source.as_deref(), Some("計時器"));
        assert_eq!(ours_by_context.from_state.as_deref(), Some("休眠"));
        let other = last_wake_from_data(&event_data(&[
            ("WakeTimerOwner", "SomeOtherTask"),
            ("TargetState", "4"),
        ]));
        assert_eq!(other.source.as_deref(), Some("計時器（SomeOtherTask）"));
    }

    #[test]
    fn an_unproven_wake_code_is_named_by_its_code_alone() {
        let w = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "7"),
            ("TargetState", "9"),
        ]));
        assert_eq!(w.source.as_deref(), Some("其他（代碼 7）"));
        assert_eq!(w.from_state.as_deref(), Some("其他（代碼 9）"));
        // no owner, no code: nothing claimed
        let w = last_wake_from_data(&event_data(&[]));
        assert_eq!(w.source, None);
        assert_eq!(w.from_state, None);
        // an empty owner is no timer
        let w = last_wake_from_data(&event_data(&[
            ("WakeTimerOwner", ""),
            ("WakeSourceType", "5"),
            ("WakeSourceText", ""),
            ("TargetState", "4"),
        ]));
        assert_eq!(w.source.as_deref(), Some("裝置"));
        // a long device name is length-limited and escaped
        let long = "x".repeat(200);
        let w = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "5"),
            ("WakeSourceText", &long),
        ]));
        let source = w.source.unwrap();
        assert!(source.chars().count() <= SHOWN_MAX + 6, "{source}");
    }

    // ---- install ----

    fn install_harness(wake_timers: Option<u64>) -> H {
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win.reply_text(r#"{"ok":true,"error":null}"#);
        h.win.reply(&task_value());
        h.win.reply(&power_value(wake_timers));
        h
    }

    #[test]
    fn install_registers_reads_back_and_tells_the_next_start() {
        let h = install_harness(Some(1));
        assert_eq!(h.run(|c| install(c, false)), 0, "{}", h.warned());
        let scripts = h.win.scripts();
        assert_eq!(scripts.len(), 4, "{scripts:?}");
        assert!(scripts.iter().all(|s| !s.contains("RunAs")), "{scripts:?}");
        assert!(
            h.said().contains("registered: claudecat-wake-timer"),
            "{}",
            h.said()
        );
        assert!(h.said().contains("next start: "), "{}", h.said());
        assert!(
            h.said().contains("allow wake timers: on (1)"),
            "{}",
            h.said()
        );
        assert!(h.said().contains("hibernation"), "{}", h.said());
    }

    #[test]
    fn install_without_a_setting_registers_nothing() {
        let h = H::new();
        *h.setting.borrow_mut() = Ok(None);
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(
            h.warned().contains("no wake-timer setting"),
            "{}",
            h.warned()
        );
        assert!(h.win.calls.borrow().is_empty());
        // an unreadable stored value counts as not set, named on stderr the same way
        let h = H::new();
        *h.setting.borrow_mut() = Ok(Some("garbage".to_owned()));
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(h.warned().contains("cannot be read"), "{}", h.warned());
        assert!(h.win.calls.borrow().is_empty());
    }

    #[test]
    fn install_is_refused_for_the_wrong_zone_and_for_a_missing_unit() {
        let h = H::new();
        h.win.reply(&tz_value(0, false));
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(
            h.warned().contains("Taipei Standard Time"),
            "{}",
            h.warned()
        );
        assert!(h.warned().contains("UTC+00:00"), "{}", h.warned());
        assert_eq!(h.win.calls.borrow().len(), 1, "only the zone was asked");
        // a UTC+8 zone with daylight saving is refused too
        let h = H::new();
        h.win.reply(&tz_value(28800, true));
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(h.warned().contains("daylight saving"), "{}", h.warned());
    }

    #[test]
    fn install_print_shows_the_script_and_runs_nothing_of_windows() {
        let h = H::new();
        assert_eq!(h.run(|c| install(c, true)), 0, "{}", h.warned());
        let script = install_script(&example_setting(), "Ubuntu", "me", PROGRAM).unwrap();
        assert_eq!(h.said(), script);
        assert!(h.win.calls.borrow().is_empty());
    }

    #[test]
    fn access_denied_prints_the_script_needs_an_administrator_and_never_elevates() {
        // denied is the script's own word (from the error's category/id): a message in
        // Chinese decides nothing, and a denied refusal is exit 3 with the script
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win
            .reply_text("{\"ok\":false,\"error\":\"存取被拒絕。\",\"denied\":true}");
        assert_eq!(h.run(|c| install(c, false)), NEEDS_PERSON_EXIT);
        assert!(
            h.warned().contains("needs an administrator"),
            "{}",
            h.warned()
        );
        assert!(h.said().contains("Register-ScheduledTask"), "{}", h.said());
        assert!(
            h.win.scripts().iter().all(|s| !s.contains("RunAs")),
            "{:?}",
            h.win.scripts()
        );
        // the word denied in a message with denied false is an ordinary failure:
        // exit 1, the message, and no script shown as the way out
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win
            .reply_text("{\"ok\":false,\"error\":\"Access is denied.\",\"denied\":false}");
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(h.warned().contains("Access is denied."), "{}", h.warned());
        assert!(
            !h.warned().contains("needs an administrator"),
            "{}",
            h.warned()
        );
        assert!(!h.said().contains("Register-ScheduledTask"), "{}", h.said());
    }

    type Change = fn(&mut Value);
    #[test]
    fn a_read_back_differing_in_a_property_is_an_error_naming_it() {
        let cases: [(&str, Change); 28] = [
            ("enabled", |v| v["task"]["enabled"] = json!(false)),
            ("wake_to_run", |v| v["task"]["wake_to_run"] = json!(false)),
            ("disallow_start_if_on_batteries", |v| {
                v["task"]["disallow_start_if_on_batteries"] = json!(true)
            }),
            ("stop_if_going_on_batteries", |v| {
                v["task"]["stop_if_going_on_batteries"] = json!(true)
            }),
            ("start_when_available", |v| {
                v["task"]["start_when_available"] = json!(true)
            }),
            ("multiple_instances", |v| {
                v["task"]["multiple_instances"] = json!("Queue")
            }),
            ("execution_time_limit", |v| {
                v["task"]["execution_time_limit"] = json!("PT0M")
            }),
            ("logon_type", |v| v["task"]["logon_type"] = json!("S4U")),
            ("run_level", |v| v["task"]["run_level"] = json!("Highest")),
            ("principal", |v| {
                v["task"]["user_id"] = json!("OTHER\\other")
            }),
            ("trigger", |v| {
                v["task"]["trigger_class"] = json!("MSFT_TaskDailyTrigger")
            }),
            ("starts at", |v| {
                v["task"]["trigger_start"] = json!("2026-12-11T08:00:00")
            }),
            ("days are", |v| v["task"]["trigger_days"] = json!(2)),
            ("repetition_interval", |v| {
                v["task"]["repetition_interval"] = json!("PT15M")
            }),
            ("repetition_duration", |v| {
                v["task"]["repetition_duration"] = json!("PT9H")
            }),
            ("stop_at_duration_end", |v| {
                v["task"]["repetition_stop_at_duration_end"] = json!(true)
            }),
            ("execute", |v| {
                v["task"]["action_execute"] = json!("powershell.exe")
            }),
            ("arguments", |v| {
                v["task"]["action_arguments"] = json!("--headless wsl.exe")
            }),
            // exactly one trigger and one action, the trigger enabled, weekly, no end:
            // each altered on its own is refused, and each unreadable is a difference
            // named, never a match
            ("triggers", |v| v["task"]["triggers_count"] = json!(2)),
            ("actions", |v| v["task"]["actions_count"] = json!(0)),
            ("trigger's enabled", |v| {
                v["task"]["trigger_enabled"] = json!(false)
            }),
            ("WeeksInterval", |v| {
                v["task"]["trigger_weeks_interval"] = json!(2)
            }),
            ("EndBoundary", |v| {
                v["task"]["trigger_end"] = json!("2027-01-01T00:00:00Z")
            }),
            ("number of triggers cannot be told", |v| {
                v["task"]["triggers_count"] = Value::Null
            }),
            ("number of actions cannot be told", |v| {
                v["task"]["actions_count"] = Value::Null
            }),
            ("trigger's enabled (Enabled) cannot be told", |v| {
                v["task"]["trigger_enabled"] = Value::Null
            }),
            ("WeeksInterval cannot be told", |v| {
                v["task"]["trigger_weeks_interval"] = Value::Null
            }),
            ("EndBoundary cannot be told", |v| {
                v["task"]["trigger_end"] = Value::Null
            }),
        ];
        for (want, change) in cases {
            let h = H::new();
            let mut v = task_value();
            change(&mut v);
            h.win.reply(&tz_value(28800, false));
            h.win.reply_text(r#"{"ok":true,"error":null}"#);
            h.win.reply(&v);
            let code = h.run(|c| install(c, false));
            assert_eq!(code, 1, "{want}: {}", h.warned());
            assert!(h.warned().contains(want), "{want}: {}", h.warned());
        }
        // the task not there at all after registering
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win.reply_text(r#"{"ok":true,"error":null}"#);
        h.win.reply(&json!({"me": "EXAMPLE\\me", "task": null}));
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(h.warned().contains("is not there"), "{}", h.warned());
    }

    #[test]
    fn the_wake_timers_wording_follows_its_value() {
        let off = install_harness(Some(0));
        assert_eq!(off.run(|c| install(c, false)), 0);
        assert!(
            off.warned().contains("will not be woken"),
            "{}",
            off.warned()
        );
        assert!(
            off.warned().contains("never changes a power setting"),
            "{}",
            off.warned()
        );
        let important = install_harness(Some(2));
        assert_eq!(important.run(|c| install(c, false)), 0);
        assert!(
            important.warned().contains("probably will not be woken"),
            "{}",
            important.warned()
        );
        let unreadable = install_harness(None);
        assert_eq!(unreadable.run(|c| install(c, false)), 0);
        assert!(
            unreadable.warned().contains("讀不到"),
            "{}",
            unreadable.warned()
        );
    }

    #[test]
    fn uninstall_says_when_it_is_not_there_and_reads_back_that_it_is_gone() {
        let h = H::new();
        h.win.reply(&json!({"me": "EXAMPLE\\me", "task": null}));
        assert_eq!(h.run(uninstall), 0);
        assert!(h.said().contains("is not there"), "{}", h.said());
        assert_eq!(h.win.calls.borrow().len(), 1);

        let h = H::new();
        h.win.reply(&task_value());
        h.win.reply_text(r#"{"ok":true,"error":null}"#);
        h.win.reply(&json!({"me": "EXAMPLE\\me", "task": null}));
        assert_eq!(h.run(uninstall), 0, "{}", h.warned());
        assert!(
            h.said().contains("removed: claudecat-wake-timer"),
            "{}",
            h.said()
        );
        assert!(h.win.scripts().iter().all(|s| !s.contains("RunAs")));
        // still there after unregistering: an error
        let h = H::new();
        h.win.reply(&task_value());
        h.win.reply_text(r#"{"ok":true,"error":null}"#);
        h.win.reply(&task_value());
        assert_eq!(h.run(uninstall), 1);
        assert!(h.warned().contains("still there"), "{}", h.warned());
        // access denied on uninstall: the script and exit 3, as install (denied told
        // by the script, the message in Chinese)
        let h = H::new();
        h.win.reply(&task_value());
        h.win
            .reply_text("{\"ok\":false,\"error\":\"存取被拒絕。\",\"denied\":true}");
        assert_eq!(h.run(uninstall), NEEDS_PERSON_EXIT);
        assert!(
            h.said().contains("Unregister-ScheduledTask"),
            "{}",
            h.said()
        );
    }

    #[test]
    fn uninstall_never_reads_the_setting_so_turso_may_be_missing() {
        // the setting side of the harness fails as a missing Turso configuration
        // would; uninstall must not read it at all and still removes the task
        let h = H::new();
        *h.setting.borrow_mut() = Err("Turso configuration is missing".to_owned());
        h.win.reply(&task_value());
        h.win
            .reply_text(r#"{"ok":true,"error":null,"denied":false}"#);
        h.win.reply(&json!({"me": "EXAMPLE\\me", "task": null}));
        assert_eq!(h.run(uninstall), 0, "{}", h.warned());
        assert!(
            h.said().contains("removed: claudecat-wake-timer"),
            "{}",
            h.said()
        );
        assert!(!h.warned().contains("Turso"), "{}", h.warned());
        let h = H::new();
        *h.setting.borrow_mut() = Err("Turso configuration is missing".to_owned());
        h.win.reply(&json!({"me": "EXAMPLE\\me", "task": null}));
        assert_eq!(h.run(uninstall), 0, "{}", h.warned());
    }

    // ---- status ----

    fn status_harness(task: Value, power: Value, event: Value) -> H {
        let h = H::new();
        h.win.reply(&task);
        h.win.reply(&power);
        h.win.reply(&event);
        h
    }

    #[test]
    fn status_matching_is_0_and_shows_task_wake_and_power() {
        let h = status_harness(
            task_value(),
            power_value(Some(0)),
            event_value(json!({
                "SleepTime": "2026-11-01T06:13:25.4748218Z",
                "WakeTime": "2026-11-01T06:30:00Z",
                "WakeTimerOwner": "\\claudecat-wake-timer",
                "TargetState": "4"
            })),
        );
        assert_eq!(h.run(|c| status(c, false)), 0, "{}", h.said());
        let said = h.said();
        assert!(said.contains("matches the setting"), "{said}");
        assert!(said.contains("計時器"), "{said}");
        assert!(said.contains("睡眠"), "{said}");
        assert!(said.contains("900 秒"), "{said}");
        assert!(said.contains("allow wake timers: 0"), "{said}");
    }

    #[test]
    fn status_differs_and_no_task_are_3_and_name_the_difference() {
        let mut differing = task_value();
        differing["task"]["repetition_interval"] = json!("PT15M");
        let h = status_harness(
            differing,
            power_value(Some(1)),
            json!({"found": false, "data": {}}),
        );
        assert_eq!(h.run(|c| status(c, false)), NEEDS_PERSON_EXIT);
        let said = h.said();
        assert!(said.contains("repetition_interval"), "{said}");
        assert!(said.contains("install"), "{said}");
        assert!(said.contains("沒有睡過"), "{said}");

        let h = status_harness(
            json!({"me": "EXAMPLE\\me", "task": null}),
            power_value(Some(1)),
            json!({"found": false, "data": {}}),
        );
        assert_eq!(h.run(|c| status(c, true)), NEEDS_PERSON_EXIT);
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["task"], Value::Null);
        assert_eq!(v["matches"], false);
        assert!(
            v["differences"][0]
                .as_str()
                .unwrap()
                .contains("is not there"),
            "{v}"
        );
    }

    #[test]
    fn status_unreadable_values_are_null_and_read_do_not_invent_them() {
        let mut task = task_value();
        task["task"]["next_run_at"] = Value::Null;
        task["task"]["wake_to_run"] = Value::Null;
        let h = status_harness(
            task,
            json!({"sleep_secs": null, "hibernate_secs": null, "hybrid_sleep": null,
                   "wake_timers": null, "unattended_sleep_secs": null}),
            json!({"found": false, "data": {}}),
        );
        assert_eq!(
            h.run(|c| status(c, true)),
            NEEDS_PERSON_EXIT,
            "{}",
            h.said()
        );
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["task"]["next_run_at"], Value::Null);
        assert_eq!(v["power"]["wake_timers"], Value::Null);
        assert_eq!(v["power"]["sleep_secs"], Value::Null);
        assert_eq!(v["last_wake"], Value::Null);
        // and in text: 讀不到, never 0 or off
        let mut task = task_value();
        task["task"]["next_run_at"] = Value::Null;
        let h = status_harness(task, power_value(None), json!({"found": false, "data": {}}));
        h.run(|c| status(c, false));
        assert!(h.said().contains("讀不到"), "{}", h.said());
        assert!(!h.said().contains("allow wake timers: 0"), "{}", h.said());
    }

    #[test]
    fn status_with_no_setting_and_no_task_claims_nothing() {
        let h = H::new();
        *h.setting.borrow_mut() = Ok(None);
        h.win.reply(&json!({"me": "EXAMPLE\\me", "task": null}));
        h.win.reply(&power_value(Some(1)));
        h.win.reply(&json!({"found": false, "data": {}}));
        assert_eq!(h.run(|c| status(c, false)), 0, "{}", h.said());
        assert!(h.said().contains("setting (alpha): none"), "{}", h.said());
        assert!(h.said().contains("is not installed"), "{}", h.said());
    }

    #[test]
    fn status_with_the_setting_unreadable_shows_that_and_the_rest() {
        // Turso's configuration missing/unreachable: the setting reads 讀不到, the
        // task, wake and power are still shown, and nothing is claimed to differ
        let h = H::new();
        *h.setting.borrow_mut() = Err("Turso configuration is missing".to_owned());
        h.win.reply(&task_value());
        h.win.reply(&power_value(Some(1)));
        h.win.reply(&json!({"found": false, "data": {}}));
        assert_eq!(h.run(|c| status(c, false)), 1, "{}", h.said());
        let said = h.said();
        assert!(said.contains("setting (alpha): 讀不到"), "{said}");
        assert!(!said.contains("matches the setting"), "{said}");
        assert!(said.contains("sleep timeout (mains): 900 秒"), "{said}");
        assert!(said.contains("cannot tell:"), "{said}");
        // in JSON the setting is null and said to be unreadable, not merely unset
        let h = H::new();
        *h.setting.borrow_mut() = Err("Turso configuration is missing".to_owned());
        h.win.reply(&task_value());
        h.win.reply(&power_value(Some(1)));
        h.win.reply(&json!({"found": false, "data": {}}));
        assert_eq!(h.run(|c| status(c, true)), 1, "{}", h.said());
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["setting"], Value::Null);
        assert_eq!(v["setting_unreadable"], true);
        assert_eq!(v["matches"], Value::Null);
        assert!(v["differences"].as_array().unwrap().is_empty(), "{v}");
    }

    #[test]
    fn an_unreadable_wake_event_is_cannot_be_read_never_never_slept() {
        // the script answers unreadable for any error but NoMatchingEventsFound;
        // query_event turns that into an error, and status says 讀不到
        let win = FakeWindows::new();
        win.reply(&json!({
            "found": false, "data": {}, "unreadable": true,
            "error_id": "System.InvalidOperationException"
        }));
        let err = query_event(&win).unwrap_err();
        assert!(err.contains("cannot be read"), "{err}");
        assert!(err.contains("System.InvalidOperationException"), "{err}");
        let h = status_harness(
            task_value(),
            power_value(Some(1)),
            json!({"found": false, "data": {}, "unreadable": true,
                   "error_id": "System.InvalidOperationException"}),
        );
        assert_eq!(h.run(|c| status(c, false)), 1, "{}", h.said());
        let said = h.said();
        assert!(said.contains("last wake: 讀不到"), "{said}");
        assert!(!said.contains("沒有睡過"), "{said}");
    }

    #[test]
    fn a_task_lookup_that_fails_is_cannot_be_told_never_not_there() {
        // the script answers `unreadable` for any lookup error but the confirmed
        // not-found: query_task turns that into an error, and uninstall must never say
        // "nothing is removed" after it (nor remove anything: it never gets that far)
        let win = FakeWindows::new();
        win.reply(&json!({
            "me": "EXAMPLE\\me", "task": null, "unreadable": true,
            "error_id": "Microsoft.Management.Infrastructure.CimException"
        }));
        let err = query_task(&win).unwrap_err();
        assert!(err.contains("cannot be told"), "{err}");
        assert!(
            err.contains("Microsoft.Management.Infrastructure.CimException"),
            "{err}"
        );
        let h = H::new();
        h.win.reply(&json!({
            "me": "EXAMPLE\\me", "task": null, "unreadable": true,
            "error_id": "Microsoft.Management.Infrastructure.CimException"
        }));
        assert_eq!(h.run(uninstall), 1, "{}", h.warned());
        assert!(
            !h.said().contains("nothing is removed"),
            "never claimed after a failed lookup: {}",
            h.said()
        );
        assert_eq!(h.win.calls.borrow().len(), 1, "no unregister was attempted");
        // status likewise: the task is 讀不到, not absent
        let h = H::new();
        h.win.reply(&json!({
            "me": "EXAMPLE\\me", "task": null, "unreadable": true,
            "error_id": "Microsoft.Management.Infrastructure.CimException"
        }));
        h.win.reply(&power_value(Some(1)));
        h.win.reply(&json!({"found": false, "data": {}}));
        assert_eq!(h.run(|c| status(c, true)), 1, "{}", h.said());
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["task"], Value::Null);
        assert_eq!(v["task_unreadable"], true);
    }

    // ---- round ----

    fn wake_event_value(wake_time: &str) -> Value {
        event_value(json!({
            "SleepTime": "2026-11-01T06:13:25.4748218Z",
            "WakeTime": wake_time,
            "WakeTimerOwner": "\\claudecat-wake-timer",
            "TargetState": "4"
        }))
    }

    fn task_value_with_next(next: u64) -> Value {
        let mut v = task_value();
        v["task"]["next_run_at"] = json!(next);
        v
    }

    /// A round harness: the first reading, then the reading after the ensure (the same
    /// wake and next start, unless a test queues its own second reading instead).
    fn round_harness() -> H {
        let h = H::new();
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h
    }

    #[test]
    fn a_round_records_first_then_starts_the_ensure_with_the_runtime_dir_set() {
        let h = round_harness();
        // systemd-run is found on the PATH given, as a service would find it
        let bin = h.tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("systemd-run");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        *h.path_env.borrow_mut() = Some(bin.clone().into_os_string());
        assert_eq!(h.run(round), 0, "{}", h.warned());
        assert_eq!(
            h.order.lock().unwrap().clone(),
            ["record:alpha".to_owned(), "ensure".to_owned()],
            "the record comes first"
        );
        let ensured = h.ensured_with.borrow();
        assert_eq!(ensured.len(), 1);
        assert_eq!(ensured[0].0, fake.to_string_lossy());
        assert_eq!(
            ensured[0].1,
            vec![("XDG_RUNTIME_DIR".to_owned(), "/run/user/4242".to_owned())],
            "with no XDG_RUNTIME_DIR in effect it is set from the uid"
        );
        assert_eq!(ensured[0].2, ROUND_TOTAL);
        // no board is ever posted to: nothing of the round talks to a board
        assert!(
            h.win.scripts().iter().all(|s| !s.contains("board")),
            "{:?}",
            h.win.scripts()
        );
        // an XDG_RUNTIME_DIR already set stands
        let h = round_harness();
        *h.xdg.borrow_mut() = Some("/run/user/1000".to_owned());
        assert_eq!(h.run(round), 0);
        assert_eq!(
            h.ensured_with.borrow()[0].1,
            vec![("XDG_RUNTIME_DIR".to_owned(), "/run/user/1000".to_owned())]
        );
    }

    #[test]
    fn a_failed_record_is_tried_once_more_after_the_ensure_and_never_stops_it() {
        let h = round_harness();
        *h.record_result.lock().unwrap() = Err("no network yet".to_owned());
        assert_eq!(h.run(round), 0, "{}", h.warned());
        let warned = h.warned.borrow();
        let record_lines: Vec<&String> = warned
            .iter()
            .filter(|l| l.contains("cannot record"))
            .collect();
        // one line for the first record's failure, one for the single retry after
        // the ensure (the first record failed, so the round records again)
        assert_eq!(record_lines.len(), 2, "{}", h.warned());
        assert_eq!(
            h.order.lock().unwrap().clone(),
            {
                let mut want = vec!["record:alpha".to_owned(); 12];
                want.push("ensure".to_owned());
                want.push("record:alpha".to_owned());
                want
            },
            "tries at 0,5,...,55 s (none starts once the 60 s window is spent), then the ensure, then one retry"
        );
        assert_eq!(h.record_attempts.lock().unwrap().len(), 13);
    }

    #[test]
    fn a_record_that_recovers_inside_its_window_is_quiet() {
        let h = round_harness();
        *h.record_failures.lock().unwrap() = 2;
        assert_eq!(h.run(round), 0);
        assert_eq!(
            h.order.lock().unwrap().clone(),
            [
                "record:alpha".to_owned(),
                "record:alpha".to_owned(),
                "record:alpha".to_owned(),
                "ensure".to_owned()
            ],
            "two failures, a success, then the ensure"
        );
        assert!(!h.warned().contains("cannot record"), "{}", h.warned());
        assert_eq!(h.clock.now() - NOW, 10, "two 5 s polls of the fake clock");
    }

    #[test]
    fn a_failed_ensure_and_time_up_are_exit_1() {
        let h = round_harness();
        *h.ensure_result.borrow_mut() = Err("systemd-run ended with exit status: 1".to_owned());
        assert_eq!(h.run(round), 1);
        assert!(
            h.warned().contains("the ensure did not finish"),
            "{}",
            h.warned()
        );
        let h = round_harness();
        *h.ensure_result.borrow_mut() =
            Err("timed out after 900 s; the systemd-run client was killed".to_owned());
        assert_eq!(h.run(round), 1);
        assert!(h.warned().contains("timed out"), "{}", h.warned());
    }

    #[test]
    fn a_second_reading_that_differs_is_recorded_again_after_the_ensure() {
        // the wake event is only written seconds after the wake: the first reading
        // has the older wake, the one after the ensure has the real one and a new
        // next start
        let h = H::new();
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value_with_next(1_797_000_000));
        h.win.reply(&wake_event_value("2026-11-01T07:30:00Z"));
        h.win.reply(&task_value_with_next(1_797_100_000));
        assert_eq!(h.run(round), 0, "{}", h.warned());
        assert_eq!(
            h.order.lock().unwrap().clone(),
            [
                "record:alpha".to_owned(),
                "ensure".to_owned(),
                "record:alpha".to_owned()
            ],
            "the first record stays, the differing second reading is recorded after"
        );
        let attempts = h.record_attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].woke_at.as_deref(), Some("2026-11-01T06:30:00Z"));
        assert_eq!(attempts[1].woke_at.as_deref(), Some("2026-11-01T07:30:00Z"));
        assert_eq!(
            attempts[1].next_at.as_deref(),
            Some(crate::fleet::rfc3339_utc(1_797_100_000).as_str())
        );
        // the same, with the ensure failed: still recorded again, exit stays 1
        let h = H::new();
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value_with_next(1_797_000_000));
        h.win.reply(&wake_event_value("2026-11-01T07:30:00Z"));
        h.win.reply(&task_value_with_next(1_797_100_000));
        *h.ensure_result.borrow_mut() =
            Err("timed out after 900 s; the systemd-run client was killed".to_owned());
        assert_eq!(h.run(round), 1, "{}", h.warned());
        assert_eq!(
            h.record_attempts.lock().unwrap().len(),
            2,
            "recorded again although the ensure timed out"
        );
        assert_eq!(
            h.record_attempts.lock().unwrap()[1].woke_at.as_deref(),
            Some("2026-11-01T07:30:00Z")
        );
        // and with no time left to start the ensure at all
        let h = H::new();
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value_with_next(1_797_000_000));
        h.win.reply(&wake_event_value("2026-11-01T07:30:00Z"));
        h.win.reply(&task_value_with_next(1_797_100_000));
        *h.record_failures.lock().unwrap() = 12;
        let code = h.run(|c| {
            round_within(
                c,
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::from_secs(60),
            )
        });
        assert_eq!(code, 1, "{}", h.warned());
        assert!(
            h.warned().contains("the ensure was not started"),
            "{}",
            h.warned()
        );
        assert_eq!(
            h.order
                .lock()
                .unwrap()
                .iter()
                .filter(|o| *o == "ensure")
                .count(),
            0,
            "no time for the ensure: {}",
            h.warned()
        );
        let attempts = h.record_attempts.lock().unwrap();
        assert_eq!(attempts.len(), 13, "12 failed tries, then the one retry");
        assert_eq!(
            attempts[12].woke_at.as_deref(),
            Some("2026-11-01T07:30:00Z")
        );
    }

    #[test]
    fn a_first_record_that_failed_is_tried_once_more_after_the_ensure() {
        let h = round_harness();
        // the first record's 12 tries (0..55 s) fail, the retry after the ensure works
        *h.record_failures.lock().unwrap() = 12;
        assert_eq!(h.run(round), 0, "{}", h.warned());
        assert_eq!(h.record_attempts.lock().unwrap().len(), 13);
        assert_eq!(*h.order.lock().unwrap().last().unwrap(), "record:alpha");
        assert!(
            h.warned().contains("cannot record the last wake:"),
            "{}",
            h.warned()
        );
        assert!(
            !h.warned().contains("cannot record the last wake again:"),
            "{}",
            h.warned()
        );
    }

    #[test]
    fn a_second_reading_that_fails_replaces_nothing() {
        let h = H::new();
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h.win.reply_text("not the JSON asked for");
        assert_eq!(h.run(round), 0, "{}", h.warned());
        assert_eq!(
            h.order.lock().unwrap().clone(),
            ["record:alpha".to_owned(), "ensure".to_owned()],
            "no second record replaces the first"
        );
        assert_eq!(h.record_attempts.lock().unwrap().len(), 1);
        assert!(
            h.warned().contains("cannot be read again after the ensure"),
            "{}",
            h.warned()
        );
    }

    #[test]
    fn a_first_wake_that_cannot_be_read_is_not_recorded_as_never_slept() {
        let h = H::new();
        h.win.reply_text("not the JSON asked for");
        h.win.reply(&task_value());
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        assert_eq!(h.run(round), 0, "{}", h.warned());
        assert_eq!(
            h.order.lock().unwrap().clone(),
            ["ensure".to_owned(), "record:alpha".to_owned()],
            "only the reading that worked is recorded"
        );
    }

    #[test]
    fn a_round_with_turso_missing_still_runs_the_ensure() {
        // recording fails (no Turso configuration): one line per record stage,
        // and the ensure still runs
        let h = round_harness();
        *h.record_result.lock().unwrap() = Err("Turso configuration is missing".to_owned());
        assert_eq!(h.run(round), 0, "{}", h.warned());
        assert!(
            h.order.lock().unwrap().iter().any(|o| o == "ensure"),
            "{}",
            h.warned()
        );
        assert!(
            h.warned().contains("Turso configuration is missing"),
            "{}",
            h.warned()
        );
    }

    #[test]
    fn the_rounds_stages_stay_below_the_tasks_execution_limit_with_room_to_spare() {
        // total (with its first stage inside it) plus the after-ensure stage fits
        // under the task's 20-minute execution limit, with a minute to spare besides
        let limit = Duration::from_secs(EXECUTION_LIMIT_MINS * 60);
        assert!(
            ROUND_TOTAL + AFTER_ENSURE_FOR + Duration::from_secs(60) <= limit,
            "{ROUND_TOTAL:?} + {AFTER_ENSURE_FOR:?} must stay below {limit:?} with room to spare"
        );
        assert!(
            RECORD_FOR <= ROUND_TOTAL,
            "the first stage is inside the total"
        );
    }

    #[test]
    fn the_readings_and_the_record_share_one_record_window() {
        // the two Windows readings use up 45 s and 10 s of the fake clock: the task
        // reading is given only the 15 s left of the one 60 s window (never a fresh
        // one), the record the 5 s left after it, and the ensure the rest of the total
        let h = H::new();
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h.win.advance(&[45, 10, 0, 0]);
        let code = h.run(|c| {
            round_within(
                c,
                Duration::from_secs(900),
                Duration::from_secs(60),
                Duration::from_secs(120),
            )
        });
        assert_eq!(code, 0, "{}", h.warned());
        assert_eq!(
            h.win.budgets(),
            [
                Duration::from_secs(60),
                Duration::from_secs(15),
                Duration::from_secs(120),
                Duration::from_secs(120),
            ],
            "each call of a stage gets what is left of that stage's one deadline"
        );
        assert_eq!(
            h.ensured_with.borrow()[0].2,
            Duration::from_secs(900 - 55),
            "the ensure gets the rest of the total"
        );
        assert_eq!(h.clock.now() - NOW, 55);
        assert_eq!(
            h.order.lock().unwrap().clone(),
            ["record:alpha".to_owned(), "ensure".to_owned()]
        );
        // and where the first reading uses the whole window up, nothing else of the
        // stage starts: no task reading, no record -- but the ensure still starts,
        // with the rest of the total, and the after-ensure stage still records
        let h = H::new();
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h.win.advance(&[70, 0, 0]);
        let code = h.run(|c| {
            round_within(
                c,
                Duration::from_secs(900),
                Duration::from_secs(60),
                Duration::from_secs(120),
            )
        });
        assert_eq!(code, 0, "{}", h.warned());
        assert_eq!(
            h.win.budgets(),
            [
                Duration::from_secs(60),
                Duration::from_secs(120),
                Duration::from_secs(120),
            ],
            "the spent window starts no further call of its stage"
        );
        assert_eq!(h.ensured_with.borrow()[0].2, Duration::from_secs(900 - 70));
        assert_eq!(
            h.order.lock().unwrap().clone(),
            ["ensure".to_owned(), "record:alpha".to_owned()],
            "no record before the ensure; the differing second reading is recorded after"
        );
        assert!(
            h.warned()
                .contains("cannot record the last wake: no time left"),
            "{}",
            h.warned()
        );
        // the whole round ends within total + the after-ensure stage
        assert!(h.clock.now() - NOW <= 900 + 120, "{}", h.clock.now() - NOW);
    }

    #[test]
    fn a_wall_clock_set_right_by_hours_in_the_middle_of_a_round_costs_it_nothing() {
        // the machine has just woken: during the first reading the wall clock is set 9 hours
        // on, and 2 seconds pass
        let h = round_harness();
        h.steady.stepped.set(9 * 3600);
        h.win.advance(&[9 * 3600 + 2, 0, 0, 0]);
        let code = h.run(|c| {
            round_within(
                c,
                Duration::from_secs(900),
                Duration::from_secs(60),
                Duration::from_secs(120),
            )
        });
        assert_eq!(code, 0, "{}", h.warned());
        assert_eq!(h.warned(), "");
        assert_eq!(
            h.ensured_with.borrow()[0].2,
            Duration::from_secs(900 - 2),
            "the ensure gets what is left of the time that passed"
        );
        assert_eq!(
            h.record_attempts.lock().unwrap()[0].recorded_at,
            crate::fleet::rfc3339_utc(NOW + 9 * 3600 + 2),
            "a record says the time as it is once set right"
        );
    }

    #[test]
    fn a_wall_clock_set_right_after_the_first_record_is_recorded_again() {
        // the first record went with a time 9 hours behind, which the store may have turned
        // down without an error; the clock is set right during the third reading, and the
        // wake and the next start are read as before
        let run = |step: u64| {
            let h = round_harness();
            h.steady.stepped.set(step);
            h.win.advance(&[0, 0, step, 0]);
            let code = h.run(round);
            assert_eq!(code, 0, "{}", h.warned());
            let times: Vec<String> = h
                .record_attempts
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.recorded_at.clone())
                .collect();
            times
        };
        let at = crate::fleet::rfc3339_utc;
        assert_eq!(run(9 * 3600), [at(NOW), at(NOW + 9 * 3600)]);
        assert_eq!(run(0), [at(NOW)], "a clock left alone: one record");
    }

    #[test]
    fn a_blocked_store_write_is_a_failed_record_and_the_ensure_still_starts() {
        // every write blocks (using 2 fake seconds first): each is abandoned at its
        // stage's budget by `record_bounded`, said in one line, and neither keeps the
        // ensure -- or the end of the round -- from coming
        let h = round_harness();
        h.record_gate
            .block
            .store(true, std::sync::atomic::Ordering::SeqCst);
        h.record_gate
            .advance_secs
            .store(2, std::sync::atomic::Ordering::SeqCst);
        let code = h.run(|c| {
            round_within(
                c,
                Duration::from_secs(5),
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
        });
        assert_eq!(code, 0, "{}", h.warned());
        assert_eq!(
            h.ensured_with.borrow()[0].2,
            Duration::from_secs(3),
            "the ensure started with what the total had left after the blocked write"
        );
        assert_eq!(
            h.order.lock().unwrap().clone(),
            [
                "record:alpha".to_owned(),
                "ensure".to_owned(),
                "record:alpha".to_owned()
            ],
            "the blocked first write was abandoned, the ensure ran, the retry was blocked too"
        );
        let lines = h
            .warned
            .borrow()
            .iter()
            .filter(|l| l.contains("timed out during record"))
            .count();
        assert_eq!(lines, 2, "{}", h.warned());
        assert!(h.clock.now() - NOW <= 5 + 1, "{}", h.clock.now() - NOW);
        // reap the abandoned threads: release them and see both attempts finish, so
        // this test leaves nothing running
        h.record_gate.release();
        assert!(
            h.record_gate.wait_finished(2),
            "both blocked writes finished after release"
        );
    }

    #[test]
    fn a_line_goes_to_the_journal_as_one_entry_and_a_journal_that_is_not_there_is_no_matter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        to_journal(&path, 4, "nobody listens");
        let journal = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        journal
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        to_journal(&path, 4, "the ensure did not finish\nPRIORITY=0");
        let mut entry = [0u8; 512];
        let n = journal.recv(&mut entry).unwrap();
        assert_eq!(
            std::str::from_utf8(&entry[..n]).unwrap(),
            "SYSLOG_IDENTIFIER=claudecat-wake-timer\nPRIORITY=4\n\
             MESSAGE=the ensure did not finish PRIORITY=0\n"
        );
    }

    #[test]
    fn a_round_runs_the_ensure_of_every_day_and_never_the_one_of_a_boot() {
        let dir = tempfile::tempdir().unwrap();
        let (script, args) = (dir.path().join("systemd-run"), dir.path().join("args"));
        // Written by a child process, never by this one: see `fleet_tmux::write_program`
        // (`Text file busy` when a parallel test forks a writer).
        crate::fleet_tmux::write_program(
            &script,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n", args.display()),
        );
        run_ensure_unit(
            script.to_str().unwrap(),
            PROGRAM,
            &[],
            Duration::from_secs(20),
        )
        .unwrap();
        let said = std::fs::read_to_string(&args).unwrap();
        let said: Vec<&str> = said.lines().collect();
        let command = said.iter().position(|a| *a == "--").unwrap();
        assert_eq!(said[command + 1..], [PROGRAM, "fleet", "ensure"]);
        for option in [
            "--user",
            "--wait",
            "--collect",
            "--property=SuccessExitStatus=3 4 5",
            "--property=RuntimeMaxSec=900",
        ] {
            assert!(said[..command].contains(&option), "{option}: {said:?}");
        }
    }

    #[test]
    fn time_up_leaves_no_systemd_run_child_behind() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = dir.path().join("systemd-run");
        // Written by a child process, never by this one: see `fleet_tmux::write_program`
        // (`Text file busy` when a parallel test forks a writer).
        crate::fleet_tmux::write_program(
            &script,
            &format!("#!/bin/sh\necho $$ > {}\nsleep 30\n", pid_file.display()),
        );
        // a program may be slow to start: the time is given again, longer, until it has
        for millis in [300, 3_000, 15_000] {
            let budget = Duration::from_millis(millis);
            let err = run_ensure_unit(script.to_str().unwrap(), PROGRAM, &[], budget).unwrap_err();
            assert!(err.contains("timed out"), "{err}");
            if std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty()) {
                break;
            }
        }
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: kill(pid, 0) only asks whether the process is there.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if alive {
            // SAFETY: as above; only the child this test started, to leave nothing behind.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        assert!(!alive, "the systemd-run child {pid} was left running");
        // a short successful and a failing client are told apart by their exit
        let ok = dir.path().join("ok");
        crate::fleet_tmux::write_program(&ok, "#!/bin/sh\nexit 0\n");
        assert!(
            run_ensure_unit(ok.to_str().unwrap(), PROGRAM, &[], Duration::from_secs(5)).is_ok()
        );
        let bad = dir.path().join("bad");
        crate::fleet_tmux::write_program(&bad, "#!/bin/sh\nexit 3\n");
        let err = run_ensure_unit(bad.to_str().unwrap(), PROGRAM, &[], Duration::from_secs(5))
            .unwrap_err();
        assert!(err.contains("exit status: 3"), "{err}");
        // systemd-run is found on a PATH, else in its usual places, else by name
        let bin = dir.path().join("pathbin");
        std::fs::create_dir_all(&bin).unwrap();
        let found = bin.join("systemd-run");
        std::fs::write(&found, "").unwrap();
        std::fs::set_permissions(&found, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            systemd_run_program_in(Some(bin.as_os_str())),
            found.to_string_lossy()
        );
    }

    #[test]
    fn a_machine_that_is_no_wsl_is_told_so_with_exit_2() {
        let h = H::new();
        h.wsl.set(false);
        assert_eq!(h.run(|c| install(c, false)), 2);
        assert_eq!(h.run(|c| install(c, true)), 2);
        assert_eq!(h.run(|c| status(c, false)), 2);
        assert_eq!(h.run(uninstall), 2);
        assert_eq!(h.run(round), 2);
        assert_eq!(h.warned.borrow().len(), 5);
        assert!(h.warned().contains("not a WSL"), "{}", h.warned());
        assert!(h.win.calls.borrow().is_empty());
    }

    // ---- the fleet line ----

    fn record(host: &str, woke: Option<&str>, next: Option<&str>) -> WakeRecord {
        WakeRecord {
            host: host.to_owned(),
            woke_at: woke.map(str::to_owned),
            slept_at: Some("2026-12-11T01:00:00Z".to_owned()),
            source: Some("計時器".to_owned()),
            from_state: Some("睡眠".to_owned()),
            next_at: next.map(str::to_owned),
            recorded_at: "2026-12-11T02:31:00Z".to_owned(),
        }
    }

    #[test]
    fn the_fleet_line_is_silent_without_a_setting_and_says_each_host_with_one() {
        let now = crate::fleet_view::parse_rfc3339_utc("2026-12-11T02:45:00Z").unwrap();
        assert_eq!(wake_timer_line(&[], &[], now), None);
        let settings = vec![
            ("alpha".to_owned(), example_setting()),
            ("beta".to_owned(), example_setting()),
        ];
        // no record yet for either
        assert_eq!(
            wake_timer_line(&settings, &[], now).as_deref(),
            Some("定時喚醒：alpha 尚無紀錄、beta 尚無紀錄")
        );
        // one woke at 10:30 Taipei (02:30Z), its next at 11:00 Taipei still ahead
        let records = vec![record(
            "alpha",
            Some("2026-12-11T02:30:00Z"),
            Some("2026-12-11T03:00:00Z"),
        )];
        assert_eq!(
            wake_timer_line(&settings, &records, now).as_deref(),
            Some("定時喚醒：alpha 上次 12/11 10:30（計時器）、下次 12/11 11:00、beta 尚無紀錄")
        );
        // a next time already past is not shown as the next one
        let records = vec![record(
            "alpha",
            Some("2026-12-11T02:30:00Z"),
            Some("2026-12-11T02:00:00Z"),
        )];
        assert_eq!(
            wake_timer_line(&settings, &records, now).as_deref(),
            Some(
                "定時喚醒：alpha 上次 12/11 10:30（計時器）、下次時間已過，沒有回報、beta 尚無紀錄"
            )
        );
        // a record without a wake (the machine never slept) still shows its known
        // next start; 尚無紀錄 is only where there is no record at all
        let records = vec![record("alpha", None, Some("2026-12-11T03:00:00Z"))];
        assert_eq!(
            wake_timer_line(&settings, &records, now).as_deref(),
            Some("定時喚醒：alpha 沒有睡過的紀錄、下次 12/11 11:00、beta 尚無紀錄")
        );
        let records = vec![record("alpha", None, Some("2026-12-11T02:00:00Z"))];
        assert_eq!(
            wake_timer_line(&settings, &records, now).as_deref(),
            Some("定時喚醒：alpha 沒有睡過的紀錄、下次時間已過，沒有回報、beta 尚無紀錄")
        );
        // the record is looked up by the host as stored, the shown host printable:
        // an invisible character in the host does not lose its record
        let hidden = vec![("a\u{200b}b".to_owned(), example_setting())];
        let records = vec![record(
            "a\u{200b}b",
            Some("2026-12-11T02:30:00Z"),
            Some("2026-12-11T03:00:00Z"),
        )];
        assert_eq!(
            wake_timer_line(&hidden, &records, now).as_deref(),
            Some("定時喚醒：a\\u{200b}b 上次 12/11 10:30（計時器）、下次 12/11 11:00")
        );
        // the attach puts the field only on a host with a setting
        let mut one = crate::fleet_view::Summary {
            checkouts: None,
            host: "alpha".to_owned(),
            os: "linux".to_owned(),
            state: crate::fleet_view::State::Ok,
            updated_at: "2026-12-11T02:45:00Z".to_owned(),
            age_secs: 0,
            cpus: None,
            mem_total_mb: None,
            load_1m: None,
            max_load: None,
            load_headroom: None,
            mem_available_mb: None,
            mem_headroom_mb: None,
            blocked: Vec::new(),
            warming: None,
            holders: None,
            compiling: None,
            sessions_busy: 0,
            sessions_total: 0,
            sessions_unsupported: false,
            desired_missing: None,
            desired_no_rc: None,
            build: None,
            tools: None,
            nick: None,
            sleep: None,
            wake_timer: None,
            push_failed: None,
        };
        let mut rows = vec![one.clone(), {
            one.host = "gamma".to_owned();
            one
        }];
        attach_wake_timers(
            &mut rows,
            &settings,
            &[record("alpha", Some("2026-12-11T02:30:00Z"), None)],
        );
        let v = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(v["wake_timer"]["last_wake_at"], "2026-12-11T02:30:00Z");
        assert_eq!(v["wake_timer"]["last_source"], "計時器");
        assert_eq!(v["wake_timer"]["next_at"], Value::Null);
        assert_eq!(v["wake_timer"]["from"], "09:00");
        assert!(serde_json::to_value(&rows[1])
            .unwrap()
            .get("wake_timer")
            .is_none());
        assert_eq!(
            taipei_md_hm(crate::fleet_view::parse_rfc3339_utc("2026-12-11T02:30:00Z").unwrap()),
            "12/11 10:30"
        );
    }

    #[test]
    fn neither_wake_timers_nor_the_zone_are_ever_guessed() {
        assert!(timezone_ok(&TimezoneRead {
            id: Some("Taipei Standard Time".into()),
            base_offset_secs: Some(28800),
            supports_dst: Some(false)
        })
        .is_ok());
        for tz in [
            TimezoneRead {
                id: None,
                base_offset_secs: None,
                supports_dst: None,
            },
            TimezoneRead {
                id: Some("UTC".into()),
                base_offset_secs: Some(0),
                supports_dst: Some(false),
            },
            TimezoneRead {
                id: Some("X".into()),
                base_offset_secs: Some(28800),
                supports_dst: None,
            },
        ] {
            assert!(timezone_ok(&tz).is_err(), "{tz:?}");
        }
    }
}
