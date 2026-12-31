//! `claudecat fleet wake-timer`: a machine allowed to sleep wakes itself on a schedule and
//! does one round. The fleet setting (`wake_timer:<host>` in `claudecat_fleet_settings`) is
//! written from any machine; `install` on the machine itself registers one Windows task
//! that wakes it at `from` on the chosen days and repeats every N minutes until `to`, and
//! runs `claudecat fleet wake-timer round` inside WSL, which records the last wake and
//! starts one `claudecat fleet ensure` round, directly when systemd is absent. Nothing keeps the machine awake and no power
//! setting is changed. Everything of Windows goes through `Windows` (`fleet_wsl`).
use crate::fleet_ensure::Clock;
use crate::fleet_report::local_time;
use crate::fleet_sessions::printable;
use crate::fleet_store::WakeRecord;
use crate::fleet_tmux::{Systemd, SystemdHost};
use crate::fleet_wsl::Windows;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// The task `install` registers and `uninstall` removes.
pub const TASK: &str = "claudecat-wake-timer";

/// The display words for a wake by our own scheduled task, as `last_wake_from_data`
/// reads it out of the event's `WakeSourceText` and as a stored record keeps it: only
/// where the text names exactly this task's path.
pub const OWN_TASK_SOURCE: &str = "claudecat 的排程";

/// Whether a live wake is proof that our own task woke the machine from sleep, and so
/// may bind or count the `own_task_wake_seen` fact: ALL must hold -- the words are
/// exactly `OWN_TASK_SOURCE` (which `last_wake_from_data` answers only where the event
/// text names exactly our task's path, never a name containing it, and never from the
/// owner/context alone: `計時器` by owner/context is never proof), and the state it
/// woke from is sleep (`睡眠`), not hibernation and not unknown. For a wake by our task
/// from hibernation the source still says ours; only the fact is not set.
fn own_sleep_wake(source: Option<&str>, from_state: Option<&str>) -> bool {
    source == Some(OWN_TASK_SOURCE) && from_state == Some("睡眠")
}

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
/// How long after a scheduled start `fleet` waits before saying it had no report: a round
/// may take this long to record (its total with the after-ensure stage, see those two).
pub const RECORD_GRACE: Duration = Duration::from_secs(15 * 60 + 2 * 60);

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
        // Before 08:00 Asia/Taipei the start boundary (`-At` a local time) is stored in
        // UTC on the day before (01:00 on Monday reads Sunday 17:00Z). Microsoft's
        // documentation shows a `Z`/offset boundary is used as written regardless of the
        // local time zone, but does not show on which day's week `DaysOfWeek` is then
        // evaluated, so a window starting earlier cannot be shown to run on the days
        // named; refusing it is the only honest reading (at and after 08:00 the UTC day
        // is the local day, on either reading).
        if from_min < 8 * 60 {
            return Err(format!(
                "from {} is before 08:00 (Asia/Taipei): its start boundary is stored in UTC on the day before, and how Windows evaluates DaysOfWeek there cannot be shown right",
                hhmm(from_min)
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
pub(crate) fn check_program(program: &str) -> Result<(), String> {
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

/// None runs the binary directly. Some names the systemd-run client.
type EnsureRun<'a> =
    &'a dyn Fn(Option<&str>, &str, &[(String, String)], Duration) -> Result<(), String>;

/// Record one round's wake, shared so a round's writing thread owns its writer.
type RecordWake = std::sync::Arc<dyn Fn(&WakeRecord) -> Result<(), String> + Send + Sync>;

/// Everything one subcommand is given.
#[cfg_attr(test, derive(Clone))]
pub struct Ctx<'a> {
    /// Whether this machine is a WSL.
    pub wsl: bool,
    /// Booted into systemd, irrespective of user manager reachability.
    pub systemd: bool,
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
    /// The stored wake record of a host (`status` reads it for whether our own task
    /// has ever woken this machine; `None` where no record stands).
    pub read_wake_record: &'a dyn Fn(&str) -> Result<Option<WakeRecord>, String>,
    /// Record one round's wake, shared: a round runs every write on a thread of its
    /// own (`fleet_cmd::run_phase`), so a write stuck in DNS resolution, which no
    /// timeout can interrupt, is abandoned at the stage's deadline instead of keeping
    /// the ensure from ever starting -- and the thread owns its share of the writer,
    /// so an abandoned write outlives nothing it borrows.
    pub record_wake: RecordWake,
    /// Run ensure once with the remaining budget.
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
                let mut why = answer
                    .error
                    .take()
                    .unwrap_or_else(|| "unknown error".to_owned());
                if answer.denied {
                    Err(denied_exit(ctx, what, script, &why))
                } else {
                    if what == "install" {
                        why = format!("{why}; {MAY_BE_THERE_NOTE}");
                    }
                    Err(failed(ctx, what, &why))
                }
            }
            Err(e) => Err(failed(ctx, what, &e)),
        },
        Err(e) => {
            // a call that itself failed (past its budget, say) may have registered
            // first and only then not answered: say so where registering was the point
            let why = if what == "install" {
                format!("{e}; {MAY_BE_THERE_NOTE}")
            } else {
                e
            };
            Err(failed(ctx, what, &why))
        }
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
    pub wake_timers_battery: Option<u64>,
    #[serde(default)]
    pub unattended_sleep_secs: Option<u64>,
}

/// The active scheme's values by GUID, as `QUERY_SLEEP` in `fleet_wsl`: no other
/// scheme's row counts. The sleep values are the AC (mains) rows; the battery wake-timers
/// value is its DC row, read so `install` can print it beside the mains one. No double
/// quote in it.
const QUERY_POWER: &str = r"$scheme = $null
$props = Get-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes' -ErrorAction SilentlyContinue
if ($props -and $props.ActivePowerScheme) { $scheme = [string]$props.ActivePowerScheme }
$sleep = $null; $hibernate = $null; $hybrid = $null; $wakeTimers = $null; $wakeTimersDc = $null; $unattended = $null
if ($scheme) {
    $rows = Get-CimInstance -Namespace 'root\cimv2\power' -ClassName Win32_PowerSettingDataIndex -ErrorAction SilentlyContinue
    foreach ($r in @($rows)) {
        $id = [string]$r.InstanceID
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@SLEEP@}')) { $sleep = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@HIBERNATE@}')) { $hibernate = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@HYBRID@}')) { $hybrid = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@WAKE@}')) { $wakeTimers = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\DC\{@WAKE@}')) { $wakeTimersDc = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@UNATTENDED@}')) { $unattended = $r.SettingIndexValue }
    }
}
$answer = @{ sleep_secs = $sleep; hibernate_secs = $hibernate; hybrid_sleep = $hybrid; wake_timers = $wakeTimers; wake_timers_battery = $wakeTimersDc; unattended_sleep_secs = $unattended }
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
/// such event answers `found = $false`: no wake event in the log, not an error -- and
/// only the error whose id begins `NoMatchingEventsFound` means that; any other error
/// answers `unreadable`, which `query_event` turns into an error ("cannot be read",
/// never "no wake event").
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

/// The scheduled task a timer wake's `WakeSourceText` names, read out of the one
/// untranslated part of the sentence: `'NT TASK\<path>'`. The sentence around it is
/// translated, so no word of it is ever read; the path is taken from exactly that
/// quoted part -- one match, no control characters, and bounded by `SHOWN_MAX`
/// characters (a longer or marked-up path is not a path we can vouch for, and the
/// caller falls back to what the owner/context tell). The path keeps its leading
/// backslash, as the task's full path is written there.
fn scheduled_task_path(text: &str) -> Option<String> {
    const OPENING: &str = "'NT TASK\\";
    let mut found: Option<String> = None;
    let mut at = 0;
    while let Some(rel) = text.get(at..)?.find(OPENING) {
        let start = at + rel + OPENING.len() - 1;
        let rest = text.get(start..)?;
        let close = rest.find('\'')?;
        if found.is_some() {
            return None;
        }
        found = Some(rest.get(..close)?.to_owned());
        at = start + close + 1;
    }
    let path = found?;
    if path.len() < 2 || path.chars().count() > SHOWN_MAX || path.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(path)
}

/// The last wake from one event's `Data` by name (every version has the same names for
/// what is read here, and a name a version lacks is simply not there): a timer wake
/// whose text names a scheduled task (`'NT TASK\<path>'`, see `scheduled_task_path`)
/// says which task -- ours, compared whole, as `claudecat 的排程`, any other as
/// `排程工作 <path>`; a timer whose text names no task is told apart by its non-empty
/// owner (versions 1-3) as before, ours only where owner or context holds this task's
/// name; a device is code 5 with its text; any other code is named by its code alone,
/// never guessed at. `TargetState` 4 is sleep, 5 hibernation.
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
    let task_path = filled("WakeSourceText").and_then(scheduled_task_path);
    let source = if let Some(path) = task_path {
        if path.eq_ignore_ascii_case(&format!("\\{TASK}")) {
            Some(OWN_TASK_SOURCE.to_owned())
        } else {
            Some(format!("排程工作 {}", shown(&path)))
        }
    } else if owner.is_some() || context.is_some() {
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

/// The by-hand path to the mains allow-wake-timers setting, as `install` tells it.
const WAKE_TIMERS_MANUAL: &str =
    "控制台 > 硬體和音效 > 電源選項 > 變更計畫設定 > 變更進階電源設定 > 睡眠 > 允許喚醒計時器";

/// Said of a mains allow-wake-timers value that is not `1`, in the words `install` uses
/// them (shared so `status` warns in the same words); `None` where the value is `1`.
fn wake_timers_warning(what: &str, value: Option<u64>) -> Option<String> {
    let manual = WAKE_TIMERS_MANUAL;
    match value {
        Some(1) => None,
        Some(0) => Some(format!(
            "fleet wake-timer {what}: warning: allow wake timers (mains) is off (0): this machine will not be woken. Change it by hand: {manual} -> 「啟用」. claudecat never changes a power setting."
        )),
        Some(2) => Some(format!(
            "fleet wake-timer {what}: warning: allow wake timers (mains) is important-only (2): this machine probably will not be woken. Change it by hand if you want it woken: {manual} -> 「啟用」. claudecat never changes a power setting."
        )),
        Some(other) => Some(format!(
            "fleet wake-timer {what}: warning: allow wake timers (mains) reads {other}, not 0, 1 or 2. Change it by hand if needed: {manual}. claudecat never changes a power setting."
        )),
        None => Some(format!(
            "fleet wake-timer {what}: warning: allow wake timers (mains) cannot be told (讀不到). Check it by hand: {manual} -> 「啟用」. claudecat never changes a power setting."
        )),
    }
}

/// What a failure after registering must add: the task may be there already.
const MAY_BE_THERE_NOTE: &str =
    "the task may be there now; run `claudecat fleet wake-timer uninstall` to remove it";

/// Whether the `claudecat-wsl-keepalive` task is there, read without elevation (the
/// same confirmed-not-found rule as the wake-timer task's own lookup).
const QUERY_KEEPALIVE: &str = r"$exists = $false; $unreadable = $false; $errorId = $null
try { $t = Get-ScheduledTask -TaskName 'claudecat-wsl-keepalive' -TaskPath '\' -ErrorAction Stop; if ($t) { $exists = $true } } catch { $errorId = [string]$_.FullyQualifiedErrorId; if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { $exists = $false } else { $unreadable = $true } }
$answer = @{ exists = $exists; unreadable = $unreadable; error_id = $errorId }
";

#[derive(Clone, Debug, Deserialize)]
struct KeepaliveRead {
    #[serde(default)]
    exists: bool,
    #[serde(default)]
    unreadable: bool,
    #[serde(default)]
    error_id: Option<String>,
}

fn query_keepalive(win: &dyn Windows) -> Result<bool, String> {
    let read: KeepaliveRead = crate::fleet_wsl::query(win, QUERY_KEEPALIVE, QUERY_TIMEOUT)?;
    if read.unreadable {
        return Err(format!(
            "the claudecat-wsl-keepalive task cannot be told: its lookup failed ({})",
            printable(read.error_id.as_deref().unwrap_or("讀不到"))
        ));
    }
    Ok(read.exists)
}

/// Whether anyone is logged on to Windows interactively, read without elevation from
/// the running `explorer` processes: at least one with `SessionId` above 0 means
/// someone is logged on (locked screen included), none means nobody is -- but only
/// where the process list itself could be read (it is not empty); a list that cannot
/// be read answers `readable = $false` and is "cannot be told", never "nobody".
///
/// Not `Win32_LogonSession`: on a machine where nobody is logged on, logon sessions
/// of type 2 started since boot still stand for Windows' own window manager and font
/// driver accounts, so that reading says "logged on" always. Measured limits of the
/// `explorer` reading, for whoever reads the answer: another user's desktop counts
/// too (the wake-timer task runs only for its own user, so a second desktop can say
/// "logged on" where this task still would not run), and an `explorer` that has just
/// crashed counts as nobody logged on for a moment, until it is restarted.
const QUERY_LOGON: &str = r"$sessions = @(); $readable = $false; $errorId = $null
try {
    $all = @(Get-Process -ErrorAction Stop)
    if ($all.Count -gt 0) {
        $readable = $true
        foreach ($p in $all) {
            if ($p.ProcessName -eq 'explorer') { $sessions += [int]$p.SessionId }
        }
    }
} catch { $errorId = [string]$_.FullyQualifiedErrorId }
$answer = @{ readable = $readable; explorer_sessions = $sessions; error_id = $errorId }
";

#[derive(Clone, Debug, Deserialize)]
struct LogonRead {
    #[serde(default)]
    readable: bool,
    #[serde(default)]
    explorer_sessions: Vec<i64>,
    #[serde(default)]
    error_id: Option<String>,
}

/// The logon reading from the script's answer, in the measured shapes: a readable
/// process list with an `explorer` in a session above 0 is logged on, a readable list
/// with none (or only session 0) is nobody logged on, and a list that could not be
/// read is an error ("cannot be told"), never either answer.
fn logged_on_from(read: &LogonRead) -> Result<Option<bool>, String> {
    if !read.readable {
        return Err(format!(
            "whether anyone is logged on to Windows cannot be told ({})",
            printable(read.error_id.as_deref().unwrap_or("讀不到"))
        ));
    }
    Ok(Some(read.explorer_sessions.iter().any(|id| *id > 0)))
}

fn query_logon(win: &dyn Windows) -> Result<Option<bool>, String> {
    query_logon_within(win, QUERY_TIMEOUT)
}

fn query_logon_within(win: &dyn Windows, budget: Duration) -> Result<Option<bool>, String> {
    let read: LogonRead = crate::fleet_wsl::query(win, QUERY_LOGON, budget)?;
    logged_on_from(&read)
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
    // trigger's wall times are Asia/Taipei)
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
                &format!(
                    "the task was registered but cannot be read back ({e}); {MAY_BE_THERE_NOTE}"
                ),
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
        (ctx.warn)(&format!("fleet wake-timer {what}: {MAY_BE_THERE_NOTE}"));
        return 1;
    }
    let task = read.task.as_ref().expect("present: no differences");
    (ctx.say)(&format!("registered: {TASK}"));
    (ctx.say)(&format!(
        "next start: {}",
        task.next_run_at
            .map_or_else(|| "讀不到".to_owned(), local_time)
    ));
    // allow wake timers of the active scheme: told (mains and battery), never changed by us
    let power = query_power(ctx.win).ok();
    match wake_timers_warning(what, power.and_then(|p| p.wake_timers)) {
        Some(warning) => (ctx.warn)(&warning),
        None => (ctx.say)("allow wake timers (mains): on (1)"),
    }
    match power.and_then(|p| p.wake_timers_battery) {
        Some(1) => (ctx.say)("allow wake timers (battery): on (1)"),
        Some(other) => (ctx.say)(&format!("allow wake timers (battery): {other}")),
        None => (ctx.say)("allow wake timers (battery): 讀不到"),
    }
    // without the keepalive task, this round's own wsl.exe is the only thing holding
    // WSL up, and the sessions a round brings back end when the round ends: told, by
    // warning, where the task is not there
    match query_keepalive(ctx.win) {
        Ok(true) => {}
        Ok(false) => (ctx.warn)(&format!(
            "fleet wake-timer {what}: warning: the claudecat-wsl-keepalive task is not there: without it, this round's own wsl.exe is the only thing holding WSL up, and the sessions a round brings back end when the round ends. Install it with `claudecat fleet wsl-keepalive install`."
        )),
        Err(e) => (ctx.warn)(&format!(
            "fleet wake-timer {what}: warning: whether the claudecat-wsl-keepalive task is there cannot be told ({e})"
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
    /// `found`, `none` (no wake event in the log) or `unreadable`: `last_wake: null`
    /// alone cannot tell `none` from `unreadable`.
    last_wake_event: &'static str,
    /// Whether anyone is logged on to Windows interactively; `null` where not told.
    interactive_logged_on: Option<bool>,
    /// Whether a wake by our own task has ever been recorded for this host (the
    /// stored record's monotonic fact; the live event read here, where it is ours,
    /// counts too, as the round that woke us records it). `null` where the stored
    /// record could not be read and the live event is not ours.
    own_task_wake_seen: Option<bool>,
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
    let (last_wake, last_wake_event) = match query_event(ctx.win) {
        Ok(ev) if ev.found => (Some(last_wake_from_data(&ev.data)), "found"),
        Ok(_) => (None, "none"),
        Err(e) => {
            unreadable.push(format!("the last wake event ({e})"));
            (None, "unreadable")
        }
    };
    let interactive_logged_on = match query_logon(ctx.win) {
        Ok(Some(v)) => Some(v),
        Ok(None) => {
            unreadable.push("whether anyone is logged on to Windows".to_owned());
            None
        }
        Err(e) => {
            unreadable.push(format!("whether anyone is logged on to Windows ({e})"));
            None
        }
    };
    // Whether our own task has ever woken this machine, from the stored record's
    // monotonic fact: the live event read here, where it is ours, counts too (the
    // round that woke us records it, perhaps not yet). A stored record that cannot
    // be read is unreadable, said as cannot-tell below -- never as "not seen".
    let live_own_wake = last_wake
        .as_ref()
        .is_some_and(|w| own_sleep_wake(w.source.as_deref(), w.from_state.as_deref()));
    let stored_own_seen: Option<bool> = match &ctx.host {
        Some(host) => match (ctx.read_wake_record)(host) {
            Ok(record) => Some(record.as_ref().is_some_and(|r| r.own_task_wake_seen)),
            Err(e) => {
                unreadable.push(format!(
                    "whether our own task has ever woken this machine ({e})"
                ));
                None
            }
        },
        None => {
            unreadable.push("whether our own task has ever woken this machine".to_owned());
            None
        }
    };
    let own_task_wake_seen = if live_own_wake {
        Some(true)
    } else {
        stored_own_seen
    };
    // allow wake timers (mains) not `1`: the same warning `install` gives, and not
    // exit 0 -- a readable value other than `1` needs a person to change it by hand
    // (exit 3 below); a value that cannot be read is unreadable (exit 1 there).
    let wake_timers_value = power.and_then(|p| p.wake_timers);
    let wake_needs_person = matches!(wake_timers_value, Some(v) if v != 1);
    if let Some(warning) = wake_timers_warning(what, wake_timers_value) {
        (ctx.warn)(&warning);
    }
    if wake_timers_value.is_none() {
        unreadable.push("allow wake timers (mains)".to_owned());
    }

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
        last_wake_event,
        interactive_logged_on,
        own_task_wake_seen,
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
        match status.interactive_logged_on {
            Some(true) => say("Windows logon: someone is logged on (interactive)".to_owned()),
            Some(false) => say(
                "沒有人登入 Windows，不會自己醒來跑 (no interactive logon session: the Interactive task will not run)"
                    .to_owned(),
            ),
            None => say("Windows logon: 讀不到".to_owned()),
        }
        // Until our own task has once woken this machine (the stored record's fact,
        // above), the wake line says so beside it; once seen, never again.
        let unmeasured = if status.own_task_wake_seen == Some(false) {
            "、尚未實測睡眠喚醒"
        } else {
            ""
        };
        match (&status.last_wake, status.last_wake_event) {
            (Some(w), _) => {
                say(format!(
                    "last wake: {}{}{unmeasured}",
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
            (None, "none") => say(format!(
                "last wake: no wake event in the log（系統紀錄裡沒有喚醒事件）{unmeasured}"
            )),
            (None, _) => say(format!("last wake: 讀不到{unmeasured}")),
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
                    "allow wake timers (mains): {}",
                    p.wake_timers
                        .map_or_else(|| "讀不到".to_owned(), |n| n.to_string())
                ));
                say(format!(
                    "allow wake timers (battery): {}",
                    p.wake_timers_battery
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
        || wake_needs_person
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
    run_ensure_process(Some(program), claudecat, envs, budget)
}

fn run_ensure_process(
    client: Option<&str>,
    claudecat: &str,
    envs: &[(String, String)],
    budget: Duration,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let program = client.unwrap_or(claudecat);
    if budget.is_zero() {
        return Err("timed out before it started".to_owned());
    }
    let mut command = std::process::Command::new(program);
    command
        .args(if client.is_some() {
            ensure_unit_args(claudecat)
        } else {
            vec!["fleet".into(), "ensure".into()]
        })
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("{program} is not found"))
        }
        Err(e) => return Err(format!("{program} cannot be run: {e}")),
    };
    // The first line of the client's stderr, read on a thread of its own (the pipe is
    // drained to its end there, so the client is never held by a full pipe; the thread
    // ends when the client and everything it spawned let go of the pipe).
    let (first_line_tx, first_line_rx) = std::sync::mpsc::channel::<String>();
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(stderr);
            let mut sent = false;
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if !sent {
                            sent = true;
                            let _ =
                                first_line_tx.send(line.trim_end_matches(['\r', '\n']).to_owned());
                        }
                    }
                }
            }
        });
    }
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
            Ok(Some(status)) if client.is_none() && matches!(status.code(), Some(3..=5)) => {
                return Ok(())
            }
            Ok(Some(status)) if client.is_none() && !status.success() => {
                // A direct ensure can print session details to stderr. Keep them out of the timer log.
                return Err(format!("direct `fleet ensure` ended with {status}"));
            }
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let first = first_line_rx
                    .recv_timeout(Duration::from_millis(200))
                    .ok()
                    .filter(|line| !line.trim().is_empty());
                return Err(match first {
                    Some(line) => format!(
                        "`fleet ensure` in a unit of its own ended with {status}: {}",
                        printable(&line)
                    ),
                    None => {
                        format!("`fleet ensure` in a unit of its own ended with {status}")
                    }
                });
            }
            Ok(None) => {}
            Err(e) => {
                kill_group(&mut child);
                return Err(format!("cannot wait for {program}: {e}"));
            }
        }
        if began.elapsed() >= budget {
            kill_group(&mut child);
            if client.is_none() {
                return Err(format!(
                    "timed out after {} s; direct fleet ensure was killed",
                    budget.as_secs()
                ));
            }
            return Err(format!(
                "timed out after {} s; the systemd-run client was killed (the unit itself was not stopped)",
                budget.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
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
    interactive_logged_on: Option<bool>,
}

fn snapshot_of(
    last_wake: Option<&LastWakeInfo>,
    next_at: Option<u64>,
    interactive_logged_on: Option<bool>,
) -> WakeSnapshot {
    let rfc = |secs: Option<u64>| secs.map(crate::fleet::rfc3339_utc);
    WakeSnapshot {
        woke_at: rfc(last_wake.and_then(|w| w.woke_at)),
        slept_at: rfc(last_wake.and_then(|w| w.slept_at)),
        source: last_wake.and_then(|w| w.source.clone()),
        from_state: last_wake.and_then(|w| w.from_state.clone()),
        next_at: rfc(next_at),
        interactive_logged_on,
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
        interactive_logged_on: snapshot.interactive_logged_on,
        // bound only where the wake is proof of ours from sleep (`own_sleep_wake`):
        // the text names exactly our task's path and the state woken from is sleep.
        // The fact must be bound here or the next record, of another task's wake,
        // takes it back.
        own_task_wake_seen: own_sleep_wake(
            snapshot.source.as_deref(),
            snapshot.from_state.as_deref(),
        ),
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

#[cfg(test)]
fn round_within(ctx: &Ctx, total: Duration, record_for: Duration, after_for: Duration) -> i32 {
    traced_round(ctx, total, record_for, after_for, &mut Default::default())
}

/// One round, in three stages, each with one deadline of its own (kept by
/// `ctx.steady`, never by the wall clock, which may be set right by hours just then):
/// - before the ensure, the two Windows readings, the record and its retries share
///   `record_for` (`RECORD_FOR`): each call gets what is left of that one deadline,
///   never a fresh one, and none starts once it is spent. A record failure there is
///   one line on stderr and never stops the ensure -- and every write runs through
///   `record_bounded`, so a stuck store cannot hold the stage either.
/// - the ensure process then gets the rest of `total` (`ROUND_TOTAL`), and nothing of the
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
/// taken as its `recorded_at`. The CLI checks SSH separately after this function returns.
fn traced_round(
    ctx: &Ctx,
    total: Duration,
    record_for: Duration,
    after_for: Duration,
    receipt: &mut crate::fleet_history::Receipt,
) -> i32 {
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
    // a wake that cannot be read is not "no wake event": nothing is recorded then, so the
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
    let interactive_logged_on = if left(ctx).is_zero() {
        (ctx.warn)(&format!(
            "fleet wake-timer {what}: whether anyone is logged on to Windows cannot be read: {}",
            spent()
        ));
        None
    } else {
        match query_logon_within(ctx.win, left(ctx)) {
            Ok(v) => v,
            Err(e) => {
                (ctx.warn)(&format!(
                    "fleet wake-timer {what}: whether anyone is logged on to Windows cannot be read: {}",
                    printable(&e)
                ));
                None
            }
        }
    };
    let first = snapshot_of(last_wake.as_ref(), next_at, interactive_logged_on);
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
    receipt.woke_at = record.woke_at.clone();
    receipt.recorded = !first_record_failed;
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
        // Never retry a failed unit directly. Only a distro booted without
        // systemd takes the direct path, and ensure owns its runtime selection.
        let client = ctx
            .systemd
            .then(|| systemd_run_program_in(ctx.path_env.as_deref()));
        let mut envs = Vec::new();
        if ctx.systemd {
            let xdg = (ctx.get_env)("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| format!("/run/user/{}", ctx.uid));
            envs.push(("XDG_RUNTIME_DIR".to_owned(), xdg));
        }
        match (ctx.run_ensure)(
            client.as_deref(),
            &claudecat,
            &envs,
            Duration::from_secs(remaining),
        ) {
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
    receipt.ensure = (remaining > 0).then_some(ensure_code);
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
                            interactive_logged_on,
                        )),
                        Err(e) => Err(format!("the task's next start ({e})")),
                    }
                }
            }
            Err(e) => Err(format!("the last wake ({e})")),
        }
    };
    // a wall clock set right since the first record: that one carried a time that was hours
    // behind, and the stored record may be newer than it (`UPSERT_WAKE_SQL`), so the
    // first record was refused and this one, on the right clock, replaces it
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
            receipt.woke_at = again.woke_at.clone();
            let failure = if after_left(ctx).is_zero() {
                Err(after_spent())
            } else {
                record_bounded(ctx, "record again", after_for, after_left(ctx), &again)
            };
            receipt.recorded = failure.is_ok();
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
    /// Whether anyone was logged on to Windows interactively at the last round's
    /// reading; `null` where that round could not tell.
    pub interactive_logged_on: Option<bool>,
    /// Whether a wake by our own task has ever been recorded for this host: the
    /// stored record's monotonic fact, kept back even where the last recorded wake
    /// was another's.
    pub own_task_wake_seen: bool,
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
        interactive_logged_on: record.and_then(|r| r.interactive_logged_on),
        own_task_wake_seen: record.is_some_and(|r| r.own_task_wake_seen),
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

/// How far before a scheduled start a host's report may be stamped and still count as
/// that start's report when a missed start is judged: a host clock a little behind the
/// patrol's clock stamps the round it ran for the start up to this long before the
/// start, and calling that start missed would tell of a start that was reported.
pub const MISSED_REPORT_GRACE_SECS: u64 = 60;

/// The most recent scheduled start of `setting` that was due at least one whole
/// repetition interval before `now` (epoch seconds), as an epoch second: a start on
/// one of the setting's days, at one of its start times (inside the `from`-`to`
/// window) -- never a time outside the window or on another day, and never a start at
/// or before `stored_at`, the moment the setting was stored (such a start was never
/// scheduled under it: a setting stored mid-window, or a window made longer since,
/// owes nothing for the starts before it). Only the Taipei day `now` falls on is ever
/// looked at: no start of an earlier day is a missed start under this rule (told after
/// the window's end on the same day is right: the last start is due one interval
/// later). `stored_at` is `None` where the stored moment cannot be read, and then
/// nothing is told. `None` also where today is not one of the setting's days, or no
/// start of today was due that long ago.
pub fn missed_start_due(
    setting: &WakeTimerSetting,
    now: u64,
    stored_at: Option<u64>,
) -> Option<u64> {
    let stored_at = stored_at?;
    let interval = u64::from(setting.every) * 60;
    let due_by = now.checked_sub(interval)?;
    let shifted = now + 8 * 3600;
    let today = i64::try_from(shifted / 86400).ok()?;
    // Monday first, as `Day::ordinal`: epoch day 0 (1970-01-01) was a Thursday.
    let weekday = (today + 3).rem_euclid(7);
    let day = [
        Day::Mon,
        Day::Tue,
        Day::Wed,
        Day::Thu,
        Day::Fri,
        Day::Sat,
        Day::Sun,
    ]
    .get(usize::try_from(weekday).ok()?)?;
    if !setting.days.contains(day) {
        return None;
    }
    let midnight = today * 86400 - 8 * 3600;
    for start in setting.starts().iter().rev() {
        let at = midnight + i64::from(*start) * 60;
        // at or before the moment the setting was stored: never a missed start
        // (every start before it is earlier still, so none of today's owes either)
        if u64::try_from(at).ok().is_none_or(|at| at <= stored_at) {
            continue;
        }
        if at <= i64::try_from(due_by).ok()? {
            return u64::try_from(at).ok();
        }
    }
    None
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
/// to have had no report only once a whole round (`RECORD_GRACE`) has had time to record
/// it, and until then as waited for, never shown as the next one while it is past. A
/// record whose reading recorded nobody logged on to Windows says so plainly, in place of
/// a next time alone: the `Interactive` task does not run then. A record without a wake
/// time still shows its known next start; 「尚無紀錄」 is only where there is no record
/// at all. Until a host's stored record has once been a wake by our own task, its part
/// ends with 「尚未實測睡眠喚醒」 beside the wake words; once seen, never again (the
/// record's monotonic fact, not its last source). `None` where no host has a setting.
/// The record is looked up by the host as stored; only the showing host is printable.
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
            parts.push(format!("{shown_host} 尚無紀錄、尚未實測睡眠喚醒"));
            continue;
        };
        let mut next_suffix = String::new();
        match record
            .next_at
            .as_deref()
            .and_then(crate::fleet_view::parse_rfc3339_utc)
        {
            Some(next) if next < now && now.saturating_sub(next) > RECORD_GRACE.as_secs() => {
                next_suffix.push_str("、下次時間已過，沒有回報")
            }
            Some(next) if next < now => next_suffix.push_str("、下次時間已到，等待回報"),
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
            None => format!("{shown_host} 沒有喚醒時間的紀錄{next_suffix}"),
        };
        let part = if record.interactive_logged_on == Some(false) {
            format!("{part}、沒有人登入 Windows，不會自己醒來跑")
        } else {
            part
        };
        let part = if record.own_task_wake_seen {
            part
        } else {
            format!("{part}、尚未實測睡眠喚醒")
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
        systemd: SystemdHost::new("systemctl".into(), "/run".into()).present(),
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
        read_wake_record: &|host| match &store {
            Some(store) => store.wake_record(host),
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
        run_ensure: &run_ensure_process,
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
/// every such line goes to the journal first and to stderr second, with one `started`
/// line before the round and one line saying how it ended:
/// `journalctl -t claudecat-wake-timer`.
pub fn cmd_round() -> i32 {
    cmd_round_at(Path::new(JOURNAL_SOCKET), |warn| {
        with_ctx(warn, |ctx| {
            let mut receipt = crate::fleet_history::Receipt {
                started: crate::fleet_cmd::now(),
                ..Default::default()
            };
            let code = traced_round(ctx, ROUND_TOTAL, RECORD_FOR, AFTER_ENSURE_FOR, &mut receipt);
            if ctx.wsl {
                if let Some(host) = ctx.host.clone() {
                    receipt.ssh = crate::fleet_ssh_health::after_round(host, warn);
                    receipt.ended = crate::fleet_cmd::now();
                    if let Err(e) =
                        crate::fleet_history::append(&crate::data_dir::data_dir(), receipt)
                    {
                        warn(&format!("fleet wake-timer history: {e}"));
                    }
                }
            }
            code
        })
    })
}

fn cmd_round_at(journal: &Path, run: impl FnOnce(&dyn Fn(&str)) -> i32) -> i32 {
    to_journal(journal, 6, "fleet wake-timer round: started");
    let warn = |line: &str| {
        to_journal(journal, 4, line);
        on_stderr(line);
    };
    let code = run(&warn);
    if code == 0 {
        to_journal(
            journal,
            6,
            "fleet wake-timer round: ensure ended without failure",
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
    let _ = writeln!(std::io::stderr(), "{line}");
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
        /// The stored wake record `status` reads, as a store would answer it.
        wake_record: RefCell<Result<Option<WakeRecord>, String>>,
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
                wake_record: RefCell::new(Ok(None)),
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
                systemd: true,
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
                read_wake_record: &|host| {
                    assert_eq!(host, "alpha");
                    self.wake_record.borrow().clone()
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
                        program.unwrap_or(claudecat).to_owned(),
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
               "wake_timers": wake, "wake_timers_battery": wake,
               "unattended_sleep_secs": 120})
    }

    /// The measured shape of the logon reading: the `SessionId`s of the running
    /// `explorer` processes on a readable process list (`[1]` where someone is
    /// logged on, `[]` where nobody is).
    fn logon_value(sessions: &[i64]) -> Value {
        json!({"readable": true, "explorer_sessions": sessions})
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
        let one = WakeTimerSetting::parse_args("sun", "08:00", "23:00", "900").unwrap();
        assert_eq!(*one.starts().last().unwrap(), 1380);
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
    fn a_from_before_0800_taipei_is_refused_and_0800_is_allowed() {
        // before 08:00 the boundary is stored in UTC on the day before, and how
        // Windows evaluates DaysOfWeek there cannot be shown right (see from_parts)
        for from in ["00:00", "01:00", "07:59"] {
            let err = WakeTimerSetting::parse_args("mon", from, "10:00", "60").unwrap_err();
            assert!(err.contains("before 08:00"), "{from}: {err}");
        }
        assert!(WakeTimerSetting::parse_args("mon", "08:00", "10:00", "60").is_ok());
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
            // and a stored from before 08:00 is refused the same way (see from_parts)
            r#"{"days":["mon"],"from":"07:59","to":"10:00","every":121}"#,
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
            QUERY_KEEPALIVE,
            QUERY_LOGON,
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
    fn a_timer_wake_names_the_task_in_its_text_not_the_owner() {
        // the measured shape on a Windows in Chinese: type 6, the owner a bare
        // `svchost.exe` every scheduled task shares, and the task's path in the one
        // untranslated part of the sentence
        let other = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "6"),
            (
                "WakeSourceText",
                "Windows 將執行 'NT TASK\\Microsoft\\Windows\\UpdateOrchestrator\\Schedule Wake To Work' 排定要求喚醒電腦的工作。",
            ),
            (
                "WakeTimerOwner",
                "\\Device\\HarddiskVolume4\\Windows\\System32\\svchost.exe",
            ),
            ("WakeTimerContext", "SystemEventsBroker"),
            ("TargetState", "4"),
        ]));
        assert_eq!(
            other.source.as_deref(),
            Some("排程工作 \\Microsoft\\Windows\\UpdateOrchestrator\\Schedule Wake To Work")
        );
        // our own task, compared whole, is ours
        let ours = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "6"),
            (
                "WakeSourceText",
                "Windows 將執行 'NT TASK\\claudecat-wake-timer' 排定要求喚醒電腦的工作。",
            ),
            (
                "WakeTimerOwner",
                "\\Device\\HarddiskVolume4\\Windows\\System32\\svchost.exe",
            ),
            ("WakeTimerContext", "SystemEventsBroker"),
            ("TargetState", "4"),
        ]));
        assert_eq!(ours.source.as_deref(), Some(OWN_TASK_SOURCE));
        // a longer name sharing our prefix is another task whole, never ours
        let prefixed = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "6"),
            (
                "WakeSourceText",
                "Windows 將執行 'NT TASK\\claudecat-wake-timer-extra' 排定要求喚醒電腦的工作。",
            ),
            ("TargetState", "4"),
        ]));
        assert_eq!(
            prefixed.source.as_deref(),
            Some("排程工作 \\claudecat-wake-timer-extra")
        );
        // a timer whose text names no task is as before: the owner is said
        let unnamed = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "6"),
            ("WakeSourceText", "Windows 排定的喚醒。"),
            ("WakeTimerOwner", "svchost.exe"),
            ("TargetState", "4"),
        ]));
        assert_eq!(unnamed.source.as_deref(), Some("計時器（svchost.exe）"));
        // two matches are not one match: nothing is taken from the sentence
        let twice = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "6"),
            (
                "WakeSourceText",
                "'NT TASK\\claudecat-wake-timer' 以及 'NT TASK\\Other'。",
            ),
            ("WakeTimerOwner", "svchost.exe"),
            ("TargetState", "4"),
        ]));
        assert_eq!(twice.source.as_deref(), Some("計時器（svchost.exe）"));
        // a control character or an overlong path in the one match: not vouched for
        for text in [
            "'NT TASK\\bad\u{7}path' x".to_owned(),
            format!("'NT TASK\\{}' x", "a".repeat(SHOWN_MAX)),
        ] {
            let w = last_wake_from_data(&event_data(&[
                ("WakeSourceType", "6"),
                ("WakeSourceText", &text),
                ("WakeTimerOwner", "svchost.exe"),
                ("TargetState", "4"),
            ]));
            assert_eq!(
                w.source.as_deref(),
                Some("計時器（svchost.exe）"),
                "{text:?}"
            );
        }
        // type 5 names its device and type 1 nothing, as before
        let acpi = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "5"),
            ("WakeSourceText", "ACPI Wake Alarm"),
            ("TargetState", "4"),
        ]));
        assert_eq!(acpi.source.as_deref(), Some("裝置（ACPI Wake Alarm）"));
        let silent = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "1"),
            ("WakeSourceText", ""),
            ("WakeTimerOwner", ""),
            ("WakeTimerContext", ""),
            ("TargetState", "4"),
        ]));
        assert_eq!(silent.source.as_deref(), Some("其他（代碼 1）"));
    }

    #[test]
    fn the_logon_reading_is_the_explorer_sessions_not_the_logon_sessions() {
        // the measured shapes: an `explorer` in session 1 where someone is logged on
        // (locked or not), none where nobody is, and an unreadable process list
        // that must never read as either
        for (sessions, want) in [
            (&[1][..], Some(true)),
            (&[][..], Some(false)),
            (&[0][..], Some(false)),
            (&[0, 2][..], Some(true)),
        ] {
            let win = FakeWindows::new();
            win.reply(&logon_value(sessions));
            assert_eq!(query_logon(&win).unwrap(), want, "{sessions:?}");
        }
        let win = FakeWindows::new();
        win.reply(&json!({"readable": false, "explorer_sessions": [], "error_id": "x"}));
        let err = query_logon(&win).unwrap_err();
        assert!(err.contains("cannot be told"), "{err}");
        // the script reads the process list, never a logon session or a boot time
        assert!(QUERY_LOGON.contains("Get-Process"), "{QUERY_LOGON}");
        assert!(
            QUERY_LOGON.contains("ProcessName -eq 'explorer'"),
            "{QUERY_LOGON}"
        );
        assert!(QUERY_LOGON.contains("SessionId"), "{QUERY_LOGON}");
        assert!(!QUERY_LOGON.contains("Win32_LogonSession"), "{QUERY_LOGON}");
        assert!(!QUERY_LOGON.contains("LastBootUpTime"), "{QUERY_LOGON}");
    }

    #[test]
    fn a_missed_start_is_the_latest_due_start_inside_the_window_on_its_days() {
        let setting = WakeTimerSetting::parse_args("mon", "09:00", "10:00", "30").unwrap();
        let at = |text: &str| crate::fleet_view::parse_rfc3339_utc(text).unwrap();
        // stored long before every start in play: the setting as it always was
        let stored = Some(at("2026-12-01T00:00:00Z"));
        // Monday 10:00 Taipei: one interval (30 min) after the 09:30 start, due
        assert_eq!(
            missed_start_due(&setting, at("2026-12-14T02:00:00Z"), stored),
            Some(at("2026-12-14T01:30:00Z")),
            "09:30 Taipei"
        );
        // Monday 09:15 Taipei: today's 09:00 start is not a whole interval past, and
        // no start of an earlier day is ever looked for -- nothing is due
        assert_eq!(
            missed_start_due(&setting, at("2026-12-14T01:15:00Z"), stored),
            None,
            "last Monday's starts are another day's, never looked for"
        );
        // Sunday: today is not a setting day, and Monday's start is not looked for
        // back a day either
        assert_eq!(
            missed_start_due(&setting, at("2026-12-13T02:00:00Z"), stored),
            None
        );
    }

    #[test]
    fn a_start_at_or_before_the_stored_setting_is_never_missed() {
        let at = |text: &str| crate::fleet_view::parse_rfc3339_utc(text).unwrap();
        // a new setting stored Monday 14:00 Taipei, window from 09:00: the 13:30 and
        // 14:00 starts were never scheduled under it, so at 14:31 nothing is missed --
        // and at 15:00 the 14:30 start (stored after a whole interval) is
        let setting = WakeTimerSetting::parse_args("mon", "09:00", "18:00", "30").unwrap();
        let stored = Some(at("2026-12-14T06:00:00Z")); // 14:00 Taipei
        assert_eq!(
            missed_start_due(&setting, at("2026-12-14T06:31:00Z"), stored),
            None,
            "13:30 (and 14:00) predate the storing"
        );
        assert_eq!(
            missed_start_due(&setting, at("2026-12-14T07:00:00Z"), stored),
            Some(at("2026-12-14T06:30:00Z")),
            "14:30 Taipei, scheduled under the stored setting"
        );
        // a window made longer at 20:00 (to 21:00): the 19:30 and 20:00 starts predate
        // or equal the storing, nothing is missed at 20:31; 20:30 is missed at 21:00
        let longer = WakeTimerSetting::parse_args("mon", "09:00", "21:00", "30").unwrap();
        let stored = Some(at("2026-12-14T12:00:00Z")); // 20:00 Taipei
        assert_eq!(
            missed_start_due(&longer, at("2026-12-14T12:31:00Z"), stored),
            None,
            "19:30 predates the longer window"
        );
        assert_eq!(
            missed_start_due(&longer, at("2026-12-14T13:00:00Z"), stored),
            Some(at("2026-12-14T12:30:00Z")),
            "20:30 Taipei"
        );
        // a window made shorter at 10:00 (to 11:00): starts before the storing are not
        // missed at 10:31, the 10:30 start under the shorter window is at 11:00
        let shorter = WakeTimerSetting::parse_args("mon", "09:00", "11:00", "30").unwrap();
        let stored = Some(at("2026-12-14T02:00:00Z")); // 10:00 Taipei
        assert_eq!(
            missed_start_due(&shorter, at("2026-12-14T02:31:00Z"), stored),
            None,
            "09:30 predates the shorter window"
        );
        assert_eq!(
            missed_start_due(&shorter, at("2026-12-14T03:00:00Z"), stored),
            Some(at("2026-12-14T02:30:00Z")),
            "10:30 Taipei, under the shorter window"
        );
        // stored moment cannot be read: nothing is told, whenever now is
        assert_eq!(
            missed_start_due(&setting, at("2026-12-14T10:00:00Z"), None),
            None
        );
        assert_eq!(MISSED_REPORT_GRACE_SECS, 60);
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
        h.win.reply(&json!({"exists": true}));
        h
    }

    #[test]
    fn install_registers_reads_back_and_tells_the_next_start() {
        let h = install_harness(Some(1));
        assert_eq!(h.run(|c| install(c, false)), 0, "{}", h.warned());
        let scripts = h.win.scripts();
        assert_eq!(scripts.len(), 5, "{scripts:?}");
        assert!(scripts.iter().all(|s| !s.contains("RunAs")), "{scripts:?}");
        assert!(
            h.said().contains("registered: claudecat-wake-timer"),
            "{}",
            h.said()
        );
        assert!(h.said().contains("next start: "), "{}", h.said());
        assert!(
            h.said().contains("allow wake timers (mains): on (1)"),
            "{}",
            h.said()
        );
        assert!(
            h.said().contains("allow wake timers (battery): on (1)"),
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
    fn install_is_refused_for_the_wrong_zone() {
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
            assert!(
                h.warned().contains("may be there") && h.warned().contains("uninstall"),
                "{want}: the task may be there and uninstall is named: {}",
                h.warned()
            );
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
    fn install_prints_the_battery_value_and_warns_without_the_keepalive() {
        let power = |battery: Option<u64>| {
            json!({"sleep_secs": 900, "hibernate_secs": 0, "hybrid_sleep": 1,
                   "wake_timers": 1, "wake_timers_battery": battery,
                   "unattended_sleep_secs": 120})
        };
        // battery prints beside the mains value, and a missing keepalive warns
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win.reply_text(r#"{"ok":true,"error":null}"#);
        h.win.reply(&task_value());
        h.win.reply(&power(Some(0)));
        h.win.reply(&json!({"exists": false}));
        assert_eq!(h.run(|c| install(c, false)), 0, "{}", h.warned());
        assert!(
            h.said().contains("allow wake timers (mains): on (1)"),
            "{}",
            h.said()
        );
        assert!(
            h.said().contains("allow wake timers (battery): 0"),
            "{}",
            h.said()
        );
        assert!(
            h.warned()
                .contains("claudecat-wsl-keepalive task is not there"),
            "{}",
            h.warned()
        );
        assert!(
            h.warned().contains("only thing holding WSL up"),
            "{}",
            h.warned()
        );
        // a keepalive that cannot be told is said as cannot-tell, not as not there
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win.reply_text(r#"{"ok":true,"error":null}"#);
        h.win.reply(&task_value());
        h.win.reply(&power(Some(1)));
        h.win
            .reply(&json!({"exists": false, "unreadable": true, "error_id": "x"}));
        assert_eq!(h.run(|c| install(c, false)), 0, "{}", h.warned());
        assert!(
            h.warned().contains("claudecat-wsl-keepalive") && h.warned().contains("cannot be told"),
            "{}",
            h.warned()
        );
        assert!(!h.warned().contains("task is not there"), "{}", h.warned());
    }

    #[test]
    fn install_says_the_task_may_be_there_when_it_fails_after_registering() {
        // registering times out: the task may be there, and uninstall is named
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win
            .replies
            .borrow_mut()
            .push_back(Err("powershell.exe did not end within 60 s".to_owned()));
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(
            h.warned().contains("may be there") && h.warned().contains("uninstall"),
            "{}",
            h.warned()
        );
        // registered, but the read-back cannot be read: the same note
        let h = H::new();
        h.win.reply(&tz_value(28800, false));
        h.win.reply_text(r#"{"ok":true,"error":null}"#);
        h.win
            .replies
            .borrow_mut()
            .push_back(Err("powershell.exe did not end within 60 s".to_owned()));
        assert_eq!(h.run(|c| install(c, false)), 1);
        assert!(h.warned().contains("cannot be read back"), "{}", h.warned());
        assert!(
            h.warned().contains("may be there") && h.warned().contains("uninstall"),
            "{}",
            h.warned()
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
        h.win.reply(&logon_value(&[1]));
        h
    }

    #[test]
    fn status_matching_is_0_and_shows_task_wake_and_power() {
        let h = status_harness(
            task_value(),
            power_value(Some(1)),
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
        assert!(said.contains("allow wake timers (mains): 1"), "{said}");
        assert!(said.contains("allow wake timers (battery): 1"), "{said}");
        assert!(said.contains("unattended sleep timeout: 120 秒"), "{said}");
        assert!(said.contains("someone is logged on"), "{said}");
        assert_eq!(
            h.warned(),
            "",
            "no warning where the value is 1: {}",
            h.warned()
        );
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
        assert!(said.contains("no wake event in the log"), "{said}");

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
        assert!(
            !h.said().contains("allow wake timers (mains): 0"),
            "{}",
            h.said()
        );
    }

    #[test]
    fn status_with_no_setting_and_no_task_claims_nothing() {
        let h = H::new();
        *h.setting.borrow_mut() = Ok(None);
        h.win.reply(&json!({"me": "EXAMPLE\\me", "task": null}));
        h.win.reply(&power_value(Some(1)));
        h.win.reply(&json!({"found": false, "data": {}}));
        h.win.reply(&logon_value(&[1]));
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
        h.win.reply(&logon_value(&[1]));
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
        h.win.reply(&logon_value(&[1]));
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
        assert!(!said.contains("no wake event in the log"), "{said}");
    }

    #[test]
    fn status_warns_and_is_not_0_when_allow_wake_timers_is_not_1() {
        for (value, want_exit, words) in [
            (Some(0u64), NEEDS_PERSON_EXIT, "will not be woken"),
            (Some(2), NEEDS_PERSON_EXIT, "probably will not be woken"),
            (Some(7), NEEDS_PERSON_EXIT, "reads 7"),
        ] {
            let h = status_harness(
                task_value(),
                power_value(value),
                json!({"found": false, "data": {}}),
            );
            assert_eq!(h.run(|c| status(c, false)), want_exit, "{value:?}");
            assert!(
                h.warned().contains("(mains)") && h.warned().contains(words),
                "{value:?}: {}",
                h.warned()
            );
            assert!(
                h.warned().contains("never changes a power setting"),
                "{value:?}: {}",
                h.warned()
            );
        }
        // a value that cannot be read: the same warning in its cannot-tell form, exit 1
        let h = status_harness(
            task_value(),
            power_value(None),
            json!({"found": false, "data": {}}),
        );
        assert_eq!(h.run(|c| status(c, false)), 1, "{}", h.said());
        assert!(
            h.warned().contains("(mains)") && h.warned().contains("讀不到"),
            "{}",
            h.warned()
        );
    }

    #[test]
    fn status_tells_no_wake_event_from_unreadable_and_says_nobody_logged_on_plainly() {
        // JSON: `none` (no wake event in the log) apart from `unreadable`
        let h = status_harness(
            task_value(),
            power_value(Some(1)),
            json!({"found": false, "data": {}}),
        );
        assert_eq!(h.run(|c| status(c, true)), 0, "{}", h.said());
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["last_wake_event"], "none", "{v}");
        assert_eq!(v["last_wake"], Value::Null);
        assert_eq!(v["interactive_logged_on"], true);
        // unreadable logon: null in JSON, exit 1, said as cannot-tell in text
        let h = H::new();
        h.win.reply(&task_value());
        h.win.reply(&power_value(Some(1)));
        h.win
            .reply(&json!({"found": true, "data": {}, "unreadable": true, "error_id": "x"}));
        h.win
            .reply(&json!({"readable": false, "explorer_sessions": [], "error_id": "x"}));
        assert_eq!(h.run(|c| status(c, true)), 1, "{}", h.said());
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["last_wake_event"], "unreadable", "{v}");
        assert_eq!(v["interactive_logged_on"], Value::Null);
        // nobody logged on: said plainly, in text and as false in JSON
        let h = H::new();
        h.win.reply(&task_value());
        h.win.reply(&power_value(Some(1)));
        h.win.reply(&json!({"found": false, "data": {}}));
        h.win.reply(&logon_value(&[]));
        assert_eq!(h.run(|c| status(c, false)), 0, "{}", h.said());
        assert!(
            h.said().contains("沒有人登入 Windows，不會自己醒來跑"),
            "{}",
            h.said()
        );
        let h = H::new();
        h.win.reply(&task_value());
        h.win.reply(&power_value(Some(1)));
        h.win.reply(&json!({"found": false, "data": {}}));
        h.win.reply(&logon_value(&[]));
        h.run(|c| status(c, true));
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["interactive_logged_on"], false, "{v}");
    }

    #[test]
    fn status_says_not_yet_measured_until_our_own_task_has_woken_the_machine() {
        // the live event is a device wake and no stored record stands: not yet
        // measured, beside the wake line, and false in JSON
        let device = event_value(json!({
            "SleepTime": "2026-11-01T06:13:25Z",
            "WakeTime": "2026-11-01T06:30:00Z",
            "WakeSourceType": "5",
            "WakeSourceText": "Example NIC",
            "TargetState": "4"
        }));
        let h = status_harness(task_value(), power_value(Some(1)), device.clone());
        assert_eq!(h.run(|c| status(c, false)), 0, "{}", h.said());
        assert!(h.said().contains("尚未實測睡眠喚醒"), "{}", h.said());
        let h = status_harness(task_value(), power_value(Some(1)), device.clone());
        assert_eq!(h.run(|c| status(c, true)), 0, "{}", h.said());
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["own_task_wake_seen"], false, "{v}");
        assert_eq!(v["last_wake"]["source"], "裝置（Example NIC）", "{v}");
        // the stored record says our task woke it once (its last source has since
        // been overwritten by the device wake): never said again
        let h = status_harness(task_value(), power_value(Some(1)), device.clone());
        *h.wake_record.borrow_mut() = Ok(Some(WakeRecord {
            host: "alpha".to_owned(),
            woke_at: Some("2026-11-01T06:30:00Z".to_owned()),
            slept_at: None,
            source: Some("裝置（Example NIC）".to_owned()),
            from_state: Some("睡眠".to_owned()),
            next_at: None,
            recorded_at: "2026-11-01T06:31:00Z".to_owned(),
            interactive_logged_on: None,
            own_task_wake_seen: true,
        }));
        assert_eq!(h.run(|c| status(c, false)), 0, "{}", h.said());
        assert!(!h.said().contains("尚未實測睡眠喚醒"), "{}", h.said());
        let h = status_harness(task_value(), power_value(Some(1)), device);
        *h.wake_record.borrow_mut() = Ok(Some(WakeRecord {
            host: "alpha".to_owned(),
            woke_at: None,
            slept_at: None,
            source: None,
            from_state: None,
            next_at: None,
            recorded_at: "2026-11-01T06:31:00Z".to_owned(),
            interactive_logged_on: None,
            own_task_wake_seen: true,
        }));
        assert_eq!(h.run(|c| status(c, true)), 0, "{}", h.said());
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["own_task_wake_seen"], true, "{v}");
        // the stored record cannot be read: null in JSON, exit 1, and the phrase is
        // not claimed either way
        let h = status_harness(
            task_value(),
            power_value(Some(1)),
            event_value(json!({
                "SleepTime": "2026-11-01T06:13:25Z",
                "WakeTime": "2026-11-01T06:30:00Z",
                "WakeSourceType": "5",
                "WakeSourceText": "Example NIC",
                "TargetState": "4"
            })),
        );
        *h.wake_record.borrow_mut() = Err("Turso configuration is missing".to_owned());
        assert_eq!(h.run(|c| status(c, true)), 1, "{}", h.said());
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["own_task_wake_seen"], Value::Null, "{v}");
    }

    /// `status` counts the live event toward the seen fact only where ALL hold:
    /// the text names exactly our task's path and the state woken from is sleep.
    /// Owner-only, hibernation and unknown state never count (the stored record
    /// here says nothing: default harness, no stored record).
    #[test]
    fn status_counts_a_live_wake_only_from_an_exact_path_and_from_sleep() {
        let seen_of = |data: Value| {
            let h = status_harness(task_value(), power_value(Some(1)), event_value(data));
            assert_eq!(h.run(|c| status(c, true)), 0, "{}", h.said());
            let v: Value = serde_json::from_str(&h.said()).unwrap();
            (
                v["own_task_wake_seen"].clone(),
                v["last_wake"]["source"].clone(),
            )
        };
        let named = |state: Option<&str>| {
            let mut data = json!({
                "SleepTime": "2026-11-01T06:13:25Z",
                "WakeTime": "2026-11-01T06:30:00Z",
                "WakeSourceType": "6",
                "WakeSourceText": "Windows 將執行 'NT TASK\\claudecat-wake-timer' 排定要求喚醒電腦的工作。"
            });
            if let Some(state) = state {
                data["TargetState"] = json!(state);
            }
            data
        };
        // the real shape: counted
        let (seen, source) = seen_of(named(Some("4")));
        assert_eq!(source, OWN_TASK_SOURCE, "{source}");
        assert_eq!(seen, true, "exact path from sleep counts");
        // hibernation: source still ours, not counted
        let (seen, source) = seen_of(named(Some("5")));
        assert_eq!(source, OWN_TASK_SOURCE, "{source}");
        assert_eq!(seen, false, "hibernation does not count");
        // unknown state: not counted
        let (seen, _) = seen_of(named(None));
        assert_eq!(seen, false, "unknown state does not count");
        // owner alone (no text naming a task): never counted
        let (seen, source) = seen_of(json!({
            "SleepTime": "2026-11-01T06:13:25Z",
            "WakeTime": "2026-11-01T06:30:00Z",
            "WakeTimerOwner": "\\claudecat-wake-timer",
            "TargetState": "4"
        }));
        assert_eq!(source, "計時器", "{source}");
        assert_eq!(seen, false, "owner alone does not count");
        // a name containing ours: not counted
        let (seen, source) = seen_of(json!({
            "SleepTime": "2026-11-01T06:13:25Z",
            "WakeTime": "2026-11-01T06:30:00Z",
            "WakeSourceType": "6",
            "WakeSourceText": "Windows 將執行 'NT TASK\\claudecat-wake-timer-extra' 排定要求喚醒電腦的工作。",
            "TargetState": "4"
        }));
        assert_ne!(source, OWN_TASK_SOURCE, "{source}");
        assert_eq!(seen, false, "a containing name does not count");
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
        h.win.reply(&logon_value(&[1]));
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
        h.win.reply(&logon_value(&[1]));
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h
    }

    #[test]
    fn a_round_that_our_own_task_woke_records_the_seen_fact() {
        // the measured type-6 shape naming our task: the record carries our words
        // and the monotonic fact set, although the owner is a shared `svchost.exe`
        let own_event = event_value(json!({
            "SleepTime": "2026-11-01T06:13:25Z",
            "WakeTime": "2026-11-01T06:30:00Z",
            "WakeSourceType": "6",
            "WakeSourceText": "Windows 將執行 'NT TASK\\claudecat-wake-timer' 排定要求喚醒電腦的工作。",
            "WakeTimerOwner": "\\Device\\HarddiskVolume4\\Windows\\System32\\svchost.exe",
            "WakeTimerContext": "SystemEventsBroker",
            "TargetState": "4"
        }));
        let h = H::new();
        h.win.reply(&own_event);
        h.win.reply(&task_value());
        h.win.reply(&logon_value(&[1]));
        h.win.reply(&own_event);
        h.win.reply(&task_value());
        assert_eq!(h.run(round), 0, "{}", h.warned());
        let attempts = h.record_attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1, "{attempts:?}");
        assert_eq!(attempts[0].source.as_deref(), Some(OWN_TASK_SOURCE));
        assert!(attempts[0].own_task_wake_seen);
        // the owner-only shape (a text that names no task) is never proof, however
        // clearly the owner names our task: the source says `計時器`, the fact is not set
        let h = round_harness();
        assert_eq!(h.run(round), 0, "{}", h.warned());
        let attempts = h.record_attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1, "{attempts:?}");
        assert_eq!(
            attempts[0].source.as_deref(),
            Some("計時器"),
            "{attempts:?}"
        );
        assert!(
            !attempts[0].own_task_wake_seen,
            "owner alone never binds the fact: {attempts:?}"
        );
    }

    /// Only the real shape binds the seen fact: the event text names exactly our
    /// task's path AND the state woken from is sleep. A name containing ours, the
    /// owner/context alone (`計時器`, never proof), hibernation and an unknown state
    /// each bind nothing -- for hibernation the source still says ours, only the fact
    /// is not set.
    #[test]
    fn only_an_exact_task_path_from_sleep_binds_the_seen_fact() {
        let bound = |pairs: &[(&str, &str)]| {
            let wake = last_wake_from_data(&event_data(pairs));
            let record = wake_record(
                "alpha",
                &snapshot_of(Some(&wake), None, Some(true)),
                1_796_900_000,
            );
            (wake, record.own_task_wake_seen)
        };
        let named =
            |path: &str| format!("Windows 將執行 'NT TASK\\{path}' 排定要求喚醒電腦的工作。");
        // the real shape: exactly our path, from sleep -- seen
        let text = named(TASK);
        let (wake, seen) = bound(&[
            ("WakeSourceText", text.as_str()),
            ("WakeSourceType", "6"),
            ("TargetState", "4"),
        ]);
        assert_eq!(wake.source.as_deref(), Some(OWN_TASK_SOURCE), "{wake:?}");
        assert_eq!(wake.from_state.as_deref(), Some("睡眠"), "{wake:?}");
        assert!(seen, "exact path from sleep binds the fact");
        // same path, from hibernation: source still ours, fact not set
        let (wake, seen) = bound(&[
            ("WakeSourceText", text.as_str()),
            ("WakeSourceType", "6"),
            ("TargetState", "5"),
        ]);
        assert_eq!(wake.source.as_deref(), Some(OWN_TASK_SOURCE), "{wake:?}");
        assert_eq!(wake.from_state.as_deref(), Some("休眠"), "{wake:?}");
        assert!(!seen, "hibernation never binds the fact");
        // same path, unknown state (no TargetState, and another code): not set
        for extra in [&[][..], &[("TargetState", "9")][..]] {
            let mut pairs: Vec<(&str, &str)> =
                vec![("WakeSourceText", text.as_str()), ("WakeSourceType", "6")];
            pairs.extend_from_slice(extra);
            let (wake, seen) = bound(&pairs);
            assert_eq!(wake.source.as_deref(), Some(OWN_TASK_SOURCE), "{wake:?}");
            assert!(!seen, "unknown state never binds the fact: {wake:?}");
        }
        // a name containing ours is another task: not set, source says so
        for path in ["claudecat-wake-timer-extra", "foo\\claudecat-wake-timer"] {
            let text = named(path);
            let (wake, seen) = bound(&[
                ("WakeSourceText", text.as_str()),
                ("WakeSourceType", "6"),
                ("TargetState", "4"),
            ]);
            assert!(
                wake.source.as_deref() != Some(OWN_TASK_SOURCE),
                "{path}: {wake:?}"
            );
            assert!(!seen, "a containing name never binds the fact: {wake:?}");
        }
        // owner/context alone, though it holds our name whole or as a substring:
        // `計時器` is never proof
        for owner in [r"\claudecat-wake-timer", r"x\claudecat-wake-timer-y"] {
            let (wake, seen) = bound(&[
                ("WakeTimerOwner", owner),
                ("WakeTime", "2026-12-11T01:30:00Z"),
                ("SleepTime", "2026-12-11T01:00:00Z"),
                ("TargetState", "4"),
            ]);
            assert!(
                wake.source
                    .as_deref()
                    .is_some_and(|s| s.starts_with("計時器")),
                "{owner}: {wake:?}"
            );
            assert!(!seen, "owner alone never binds the fact: {wake:?}");
        }
    }

    /// The monotonic fact, really executed on SQLite: an unnamed timer wake and
    /// another task's wake bind nothing, the real shape binds it, and a later wake
    /// by something else keeps it while its own record stands.
    #[test]
    fn a_real_sleep_wake_binds_the_fact_and_a_later_other_wake_keeps_it() {
        let at = |text: &str| crate::fleet_view::parse_rfc3339_utc(text).unwrap();
        let unnamed = last_wake_from_data(&event_data(&[
            ("WakeTimerOwner", r"\claudecat-wake-timer"),
            ("WakeTime", "2026-12-11T01:30:00Z"),
            ("SleepTime", "2026-12-11T01:00:00Z"),
            ("TargetState", "4"),
        ]));
        assert_eq!(unnamed.source.as_deref(), Some("計時器"));
        let real = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "6"),
            (
                "WakeSourceText",
                "Windows 將執行 'NT TASK\\claudecat-wake-timer' 排定要求喚醒電腦的工作。",
            ),
            ("WakeTime", "2026-12-11T03:30:00Z"),
            ("SleepTime", "2026-12-11T03:00:00Z"),
            ("TargetState", "4"),
        ]));
        assert_eq!(real.source.as_deref(), Some(OWN_TASK_SOURCE));
        let other_task = last_wake_from_data(&event_data(&[
            ("WakeSourceType", "6"),
            (
                "WakeSourceText",
                "Windows 將執行 'NT TASK\\Other' 排定要求喚醒電腦的工作。",
            ),
            ("WakeTime", "2026-12-11T08:30:00Z"),
            ("SleepTime", "2026-12-11T08:00:00Z"),
            ("TargetState", "4"),
        ]));
        assert_eq!(other_task.source.as_deref(), Some(r"排程工作 \Other"));
        let records = [
            wake_record(
                "alpha",
                &snapshot_of(Some(&unnamed), None, Some(true)),
                at("2026-12-11T01:31:00Z"),
            ),
            wake_record(
                "alpha",
                &snapshot_of(Some(&real), None, Some(true)),
                at("2026-12-11T03:31:00Z"),
            ),
            wake_record(
                "alpha",
                &snapshot_of(Some(&other_task), None, Some(true)),
                at("2026-12-11T08:31:00Z"),
            ),
        ];
        assert!(!records[0].own_task_wake_seen, "unnamed binds nothing");
        assert!(records[1].own_task_wake_seen, "the real shape binds it");
        assert!(!records[2].own_task_wake_seen);
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::fleet_store::CREATE_WAKE_SQL)
            .unwrap();
        for record in &records {
            let opt = |v: &Option<String>| match v {
                Some(text) => rusqlite::types::Value::Text(text.clone()),
                None => rusqlite::types::Value::Null,
            };
            let logged_on = match record.interactive_logged_on {
                Some(v) => rusqlite::types::Value::Integer(i64::from(v)),
                None => rusqlite::types::Value::Null,
            };
            conn.execute(
                crate::fleet_store::UPSERT_WAKE_SQL,
                rusqlite::params![
                    record.host,
                    opt(&record.woke_at),
                    opt(&record.slept_at),
                    opt(&record.source),
                    opt(&record.from_state),
                    opt(&record.next_at),
                    record.recorded_at,
                    logged_on,
                    i64::from(record.own_task_wake_seen),
                ],
            )
            .unwrap();
        }
        let (source, seen): (String, i64) = conn
            .query_row(
                "SELECT source, own_task_wake_seen FROM claudecat_fleet_wake WHERE host = 'alpha'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(source, r"排程工作 \Other", "the later record stands");
        assert_eq!(seen, 1, "and the own-wake fact with it");
    }

    /// False, then a reading that cannot tell the logon state: the stored record
    /// then reads NULL (see the `fleet_store` test on the same upsert), and the
    /// fleet line does not say nobody is logged on.
    #[test]
    fn a_logon_state_that_cannot_be_told_after_false_says_nothing_about_login() {
        let at = |text: &str| crate::fleet_view::parse_rfc3339_utc(text).unwrap();
        let wake = last_wake_from_data(&event_data(&[
            ("WakeTime", "2026-12-11T01:30:00Z"),
            ("SleepTime", "2026-12-11T01:00:00Z"),
            ("TargetState", "4"),
        ]));
        let first = wake_record(
            "alpha",
            &snapshot_of(Some(&wake), None, Some(false)),
            at("2026-12-11T01:31:00Z"),
        );
        let second = wake_record(
            "alpha",
            &snapshot_of(Some(&wake), None, None),
            at("2026-12-11T02:31:00Z"),
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::fleet_store::CREATE_WAKE_SQL)
            .unwrap();
        for record in [&first, &second] {
            let opt = |v: &Option<String>| match v {
                Some(text) => rusqlite::types::Value::Text(text.clone()),
                None => rusqlite::types::Value::Null,
            };
            let logged_on = match record.interactive_logged_on {
                Some(v) => rusqlite::types::Value::Integer(i64::from(v)),
                None => rusqlite::types::Value::Null,
            };
            conn.execute(
                crate::fleet_store::UPSERT_WAKE_SQL,
                rusqlite::params![
                    record.host,
                    opt(&record.woke_at),
                    opt(&record.slept_at),
                    opt(&record.source),
                    opt(&record.from_state),
                    opt(&record.next_at),
                    record.recorded_at,
                    logged_on,
                    i64::from(record.own_task_wake_seen),
                ],
            )
            .unwrap();
        }
        let logged_on: Option<i64> = conn
            .query_row(
                "SELECT interactive_logged_on FROM claudecat_fleet_wake WHERE host = 'alpha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(logged_on, None, "the unreadable reading stored NULL");
        let stored = WakeRecord {
            interactive_logged_on: logged_on.map(|v| v != 0),
            ..second.clone()
        };
        let line = wake_timer_line(
            &[("alpha".to_owned(), example_setting())],
            &[stored],
            at("2026-12-11T02:45:00Z"),
        )
        .unwrap();
        assert!(
            !line.contains("沒有人登入"),
            "no login claim from an unreadable reading: {line}"
        );
        // and the false it replaced did say so, so the difference is the NULL
        let line = wake_timer_line(
            &[("alpha".to_owned(), example_setting())],
            &[first],
            at("2026-12-11T02:45:00Z"),
        )
        .unwrap();
        assert!(line.contains("沒有人登入"), "{line}");
    }

    #[test]
    fn systemdless_wsl_round_records_then_executes_only_direct_ensure() {
        let h = round_harness();
        let exe = h.tmp.path().join("claudecat with spaces");
        let log = h.tmp.path().join("args");
        crate::fleet_tmux::write_program(
            &exe,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        *h.xdg.borrow_mut() = Some("/mnt/wslg/runtime-dir".into());
        let code = h.run(|ctx| {
            let direct = |client: Option<&str>, cmd: &str, envs: &[(String, String)], budget| {
                assert!(client.is_none() && envs.is_empty());
                assert_eq!(h.order.lock().unwrap().as_slice(), ["record:alpha"]);
                assert_eq!(budget, ROUND_TOTAL);
                run_ensure_process(client, cmd, envs, budget)
            };
            round(&Ctx {
                systemd: false,
                program: Some(exe.to_string_lossy().into_owned()),
                run_ensure: &direct,
                ..ctx.clone()
            })
        });
        assert_eq!(code, 0, "{}", h.warned());
        assert_eq!(std::fs::read_to_string(log).unwrap(), "fleet\nensure\n");
        assert_eq!(h.record_attempts.lock().unwrap().len(), 1);
    }

    #[test]
    fn systemdless_wsl_direct_exit_and_timeout_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for code in [0, 1, 2, 3, 4, 5, 6] {
            let path = dir.path().join(format!("exit-{code}"));
            crate::fleet_tmux::write_program(
                &path,
                &format!("#!/bin/sh\necho private >&2\nexit {code}\n"),
            );
            let result =
                run_ensure_process(None, path.to_str().unwrap(), &[], Duration::from_secs(5));
            assert_eq!(result.is_ok(), matches!(code, 0 | 3..=5), "{result:?}");
            if let Err(e) = result {
                assert!(!e.contains("private"));
            }
        }
        let path = dir.path().join("slow");
        crate::fleet_tmux::write_program(&path, "#!/bin/sh\nsleep 30\n");
        let e = run_ensure_process(
            None,
            path.to_str().unwrap(),
            &[],
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(e.contains("timed out") && e.contains("direct"), "{e}");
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
        // the core round never posts, the CLI runs the listener check separately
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
        h.win.reply(&logon_value(&[1]));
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
        h.win.reply(&logon_value(&[1]));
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
        h.win.reply(&logon_value(&[1]));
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
        h.win.reply(&logon_value(&[1]));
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
        h.win.reply(&logon_value(&[1]));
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
            ROUND_TOTAL
                + AFTER_ENSURE_FOR
                + crate::fleet_ssh_health::CHECK_LIMIT
                + Duration::from_secs(60)
                <= limit,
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
        h.win.reply(&logon_value(&[1]));
        h.win.reply(&wake_event_value("2026-11-01T06:30:00Z"));
        h.win.reply(&task_value());
        h.win.advance(&[45, 10, 0, 0, 0]);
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
                Duration::from_secs(5),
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
        h.win.advance(&[9 * 3600 + 2, 0, 0, 0, 0]);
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
            h.win.advance(&[0, 0, 0, step, 0]);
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
    fn a_round_journals_the_started_line_the_warnings_and_the_end() {
        let recv_kind = |journal: &std::os::unix::net::UnixDatagram| {
            let mut entry = [0u8; 1024];
            let n = journal.recv(&mut entry).unwrap();
            std::str::from_utf8(&entry[..n]).unwrap().to_owned()
        };
        for (code, end_words) in [(0, "ensure ended without failure"), (1, "ended with 1")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("socket");
            let journal = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
            journal
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let got = cmd_round_at(&path, |warn| {
                warn("fleet wake-timer round: cannot record the last wake: no network yet");
                code
            });
            assert_eq!(got, code);
            let entries: Vec<String> = (0..3).map(|_| recv_kind(&journal)).collect();
            assert!(
                entries[0].contains("PRIORITY=6")
                    && entries[0].ends_with("MESSAGE=fleet wake-timer round: started\n"),
                "{entries:?}"
            );
            assert!(
                entries[1].contains("PRIORITY=4")
                    && entries[1].contains("cannot record the last wake"),
                "{entries:?}"
            );
            assert!(entries[2].contains(end_words), "{entries:?}");
            assert_eq!(
                entries.iter().filter(|e| e.contains("started")).count(),
                1,
                "exactly one started line: {entries:?}"
            );
            if code == 0 {
                assert!(
                    !entries
                        .iter()
                        .any(|e| e.contains("done, the ensure finished")),
                    "{entries:?}"
                );
            }
        }
    }

    #[test]
    fn the_ensure_clients_first_stderr_line_is_kept_and_its_stdin_is_null() {
        let dir = tempfile::tempdir().unwrap();
        let noisy = dir.path().join("noisy");
        // Written by a child process, never by this one: see `fleet_tmux::write_program`
        // (`Text file busy` when a parallel test forks a writer).
        crate::fleet_tmux::write_program(
            &noisy,
            "#!/bin/sh\necho first boom >&2\necho second line >&2\nexit 3\n",
        );
        let err = run_ensure_unit(
            noisy.to_str().unwrap(),
            PROGRAM,
            &[],
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(err.contains("exit status: 3"), "{err}");
        assert!(err.contains("first boom"), "{err}");
        assert!(!err.contains("second line"), "{err}");
        // a client that reads its stdin gets nothing there: null, so a script fed to
        // the caller on stdin is not eaten by the client this round starts
        let eaten = dir.path().join("stdin.txt");
        let reader = dir.path().join("reader");
        crate::fleet_tmux::write_program(
            &reader,
            &format!("#!/bin/sh\ncat > {}\nexit 0\n", eaten.display()),
        );
        run_ensure_unit(
            reader.to_str().unwrap(),
            PROGRAM,
            &[],
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&eaten).unwrap(), "");
    }

    #[test]
    fn the_readme_says_a_windows_program_from_an_ssh_session_may_run_as_administrator() {
        let readme = include_str!("../README.md");
        for words in ["完整的管理員權限", "視為管理員權限執行", "S4U"] {
            assert!(readme.contains(words), "missing {words}");
        }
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
            interactive_logged_on: None,
            own_task_wake_seen: false,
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
            Some("定時喚醒：alpha 尚無紀錄、尚未實測睡眠喚醒、beta 尚無紀錄、尚未實測睡眠喚醒")
        );
        // one woke at 10:30 Taipei (02:30Z), its next at 11:00 Taipei still ahead
        let records = vec![record(
            "alpha",
            Some("2026-12-11T02:30:00Z"),
            Some("2026-12-11T03:00:00Z"),
        )];
        assert_eq!(
            wake_timer_line(&settings, &records, now).as_deref(),
            Some("定時喚醒：alpha 上次 12/11 10:30（計時器）、下次 12/11 11:00、尚未實測睡眠喚醒、beta 尚無紀錄、尚未實測睡眠喚醒")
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
                "定時喚醒：alpha 上次 12/11 10:30（計時器）、下次時間已過，沒有回報、尚未實測睡眠喚醒、beta 尚無紀錄、尚未實測睡眠喚醒"
            )
        );
        // a record without a wake time still shows its known next start; 尚無紀錄 is
        // only where there is no record at all
        let records = vec![record("alpha", None, Some("2026-12-11T03:00:00Z"))];
        assert_eq!(
            wake_timer_line(&settings, &records, now).as_deref(),
            Some("定時喚醒：alpha 沒有喚醒時間的紀錄、下次 12/11 11:00、尚未實測睡眠喚醒、beta 尚無紀錄、尚未實測睡眠喚醒")
        );
        let records = vec![record("alpha", None, Some("2026-12-11T02:00:00Z"))];
        assert_eq!(
            wake_timer_line(&settings, &records, now).as_deref(),
            Some("定時喚醒：alpha 沒有喚醒時間的紀錄、下次時間已過，沒有回報、尚未實測睡眠喚醒、beta 尚無紀錄、尚未實測睡眠喚醒")
        );
        // grace: a next time just past (within one round's recording time) is waited
        // for, not said to have had no report; one second past the grace is not
        let grace = RECORD_GRACE.as_secs();
        let just_past = wake_timer_line(
            &settings,
            &[record(
                "alpha",
                Some("2026-12-11T02:30:00Z"),
                Some(&crate::fleet::rfc3339_utc(now - grace)),
            )],
            now,
        )
        .unwrap();
        assert!(just_past.contains("等待回報"), "{just_past}");
        assert!(!just_past.contains("沒有回報"), "{just_past}");
        let past_grace = wake_timer_line(
            &settings,
            &[record(
                "alpha",
                Some("2026-12-11T02:30:00Z"),
                Some(&crate::fleet::rfc3339_utc(now - grace - 1)),
            )],
            now,
        )
        .unwrap();
        assert!(past_grace.contains("沒有回報"), "{past_grace}");
        // a record that read nobody logged on says so plainly, beside the next time
        let mut logged_out = record(
            "alpha",
            Some("2026-12-11T02:30:00Z"),
            Some("2026-12-11T03:00:00Z"),
        );
        logged_out.interactive_logged_on = Some(false);
        assert_eq!(
            wake_timer_line(&settings, &[logged_out], now).as_deref(),
            Some(
                "定時喚醒：alpha 上次 12/11 10:30（計時器）、下次 12/11 11:00、沒有人登入 Windows，不會自己醒來跑、尚未實測睡眠喚醒、beta 尚無紀錄、尚未實測睡眠喚醒"
            )
        );
        // until our own task has woken alpha once, its part ends with the
        // not-yet-measured words beside the wake words; the fact then stands even
        // where a later record's source is another task's wake
        let mut other_task = record(
            "alpha",
            Some("2026-12-11T02:30:00Z"),
            Some("2026-12-11T03:00:00Z"),
        );
        other_task.source = Some(
            "排程工作 \\Microsoft\\Windows\\UpdateOrchestrator\\Schedule Wake To Work".to_owned(),
        );
        let line = wake_timer_line(&settings, &[other_task.clone()], now).unwrap();
        assert!(
            line.contains("Schedule Wake To Work）、下次 12/11 11:00、尚未實測睡眠喚醒"),
            "alpha's own part carries the words: {line}"
        );
        other_task.own_task_wake_seen = true;
        let line = wake_timer_line(&settings, &[other_task], now).unwrap();
        assert!(
            line.starts_with("定時喚醒：alpha 上次 12/11 10:30（排程工作"),
            "{line}"
        );
        assert_eq!(
            line.matches("尚未實測睡眠喚醒").count(),
            1,
            "only beta (no record) still says it: {line}"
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
            Some("定時喚醒：a\\u{200b}b 上次 12/11 10:30（計時器）、下次 12/11 11:00、尚未實測睡眠喚醒")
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
            variants: None,
            build: None,
            tools: None,
            ssh_check: None,
            nick: None,
            asleep_expected: false,
            note: None,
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
        assert_eq!(
            v["wake_timer"]["own_task_wake_seen"], false,
            "a 計時器 source with no bound fact is not seen"
        );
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
