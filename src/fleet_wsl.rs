//! `claudecat fleet wsl-keepalive`: WSL keeps its VM only while a `wsl.exe` of the Windows side
//! runs -- what runs inside WSL, tmux and claude included, does not count -- so after Windows
//! Update restarts a machine nobody logs on to, everything on it stops. A scheduled task at
//! Windows' startup that holds one `wsl.exe … sleep infinity` keeps it. Registering such a task
//! needs one elevation, which is the owner's to approve on that machine's desktop: nothing here
//! types into a window or handles a password. Everything of Windows goes through `Windows`.
use crate::fleet_ensure::Clock;
use crate::fleet_report::local_time;
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded, BoundedOutcome};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The task `install` registers and `rm` removes.
pub const TASK: &str = "claudecat-wsl-keepalive";
/// The task of the measurement this command was made from: reported, and removed by
/// `install` (when present) and by `rm`.
pub const PROBE_TASK: &str = "claudecat-wsl-keepalive-probe";
/// Under the Windows user's profile: everything written is in it.
const DIR: &str = "claudecat";
const LOOP_FILE: &str = "wsl-keepalive.ps1";
const REGISTER_FILE: &str = "wsl-keepalive-register.ps1";
const UNREGISTER_FILE: &str = "wsl-keepalive-unregister.ps1";
const RESULT_FILE: &str = "wsl-keepalive-result.json";
const LOG_FILE: &str = "wsl-keepalive.log";
/// How much of the log the loop keeps at each of its starts -- and, every `LOG_TRIM_EVERY`
/// rounds while it runs, so a `wsl.exe` failing every 10 s cannot grow the log until the next
/// restart -- and how much `status` shows.
const LOG_KEEP: u32 = 1000;
const LOG_TRIM_EVERY: u32 = 60;
const LOG_SHOWN: usize = 10;

/// WSL's starts are counted over this long, and this many of them is a distro that is being torn
/// down and started again.
pub const BOOTS_WINDOW: Duration = Duration::from_secs(10 * 60);
pub const BOOTS_REPEATED: u32 = 3;
/// Windows up this long before this WSL is a WSL that did not come with Windows.
pub const WINDOWS_AHEAD: Duration = Duration::from_secs(10 * 60);
/// How long the UAC prompt and the elevated script have to leave their result.
pub const ELEVATION_WAIT: Duration = Duration::from_secs(5 * 60);
const RESULT_POLL: Duration = Duration::from_secs(1);
/// One reading of the tasks and processes.
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
/// The whole reading a `--boot` report waits for -- finding `powershell.exe`, asking it, and
/// reading `last`, together: past it the answer is "unknown".
pub const BOOT_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// `wslpath`, and `last` where no total budget is being shared.
const SMALL_TIMEOUT: Duration = Duration::from_secs(10);

/// `status`: something needs a person.
pub const NEEDS_PERSON_EXIT: i32 = 3;
/// Every subcommand on a machine that is no WSL.
pub const NOT_WSL_EXIT: i32 = 2;

/// What a `--boot` report tells of a WSL machine. `None` in a field: it could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootFacts {
    pub windows_booted_at: Option<u64>,
    pub wsl_boots: Option<u32>,
}

/// How long after going idle this WSL's Windows falls asleep on mains power, how long
/// until it hibernates, and how long until it sleeps unattended: the active power
/// scheme's AC timeouts in seconds (`0` is never). `None` in a field: it could not be
/// read -- never 0 for that. On a machine that is no WSL there is no reading at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepTimeouts {
    pub sleep_secs: Option<u64>,
    pub hibernate_secs: Option<u64>,
    pub unattended_sleep_secs: Option<u64>,
}

/// The automatic sleep setting (`STANDBYIDLE`) and the hibernate setting (`HIBERNATEIDLE`),
/// by the GUIDs their CIM rows carry: `powercfg`'s text is in the machine's language and
/// code page, so nothing here is read by a translated word.
const SLEEP_SETTING: &str = "29f6c1db-86da-48c5-9fdb-f2b67b1f44da";
const HIBERNATE_SETTING: &str = "9d7815a6-7ee4-497e-8888-515a05f02364";
/// The unattended sleep timeout setting (hidden in `powercfg` without `/qh`), read by
/// GUID like the other two.
const UNATTENDED_SLEEP_SETTING: &str = "7bc4a2f9-d8fc-4469-b07b-33eb785aaca0";
/// How long one reading of the timeouts may take: finding `powershell.exe` and asking it,
/// together. Measured at under a second; this bound only ends a reading that hangs.
pub const SLEEP_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// The programs of the Windows side and the translation of its paths.
pub trait Windows {
    /// PowerShell with `args`, at most `budget`: its stdout.
    fn powershell(&self, args: &[&str], budget: Duration) -> Result<String, String>;
    /// The Linux path of a Windows one.
    fn unix_path(&self, windows: &str) -> Result<PathBuf, String>;
    /// The Windows path of a Linux one.
    fn windows_path(&self, unix: &Path) -> Result<String, String>;
}

/// Everything one subcommand is given.
pub struct Ctx<'a> {
    /// Whether this machine is a WSL.
    pub wsl: bool,
    /// `$WSL_DISTRO_NAME`.
    pub distro_env: Option<String>,
    /// The Linux user this runs as.
    pub user: Option<String>,
    /// The `/proc` this run reads: the Linux side of this distro.
    pub proc_root: PathBuf,
    /// The uid this runs as: whose `sleep infinity` the keepalive's is.
    pub uid: u32,
    pub win: &'a dyn Windows,
    /// The log of WSLg.
    pub wslg_log: PathBuf,
    pub clock: &'a dyn Clock,
    /// The output of `last -x --time-format iso reboot`, given the time it may take.
    pub reboots: &'a dyn Fn(Duration) -> Result<String, String>,
    /// When this distro started (its pid 1).
    pub wsl_booted_at: Option<u64>,
    pub say: &'a dyn Fn(&str),
    /// An error, one line.
    pub warn: &'a dyn Fn(&str),
    /// Reads the supervisor's AFK state (`fleet_afk`) where a command needs it:
    /// `install` without `--print` calls this once, because it acts on the state (it
    /// refuses while AFK or unknown), and `status` calls it once only where its report
    /// needs a person, to add the AFK line to those reasons then. Creating it runs
    /// nothing: `rm`, `install --print` and a `status` that needs no person never
    /// call it, so they never start cort at all.
    pub read_supervisor: &'a dyn Fn() -> crate::fleet_afk::Supervisor,
}

/// The loop the task runs. The one `wsl.exe` it holds is what keeps the VM; only space-free
/// arguments go to it, since PowerShell 5 splits a quoted one with spaces. The distro and the
/// user are the only things written in, and only as plain words.
const LOOP_SCRIPT: &str = r#"# Written by `claudecat fleet wsl-keepalive install`, which writes it again each time.
# This script stays a file: the task runs it non-elevated as the user, so changing it gains
# nothing (it can only ever do what that user can do anyway), unlike the elevated scripts.
$distro = '@DISTRO@'
$user = '@USER@'
$log = Join-Path $PSScriptRoot '@LOG@'
function Trim-Log {
    if (Test-Path -LiteralPath $log) {
        $kept = @(Get-Content -LiteralPath $log -Tail @KEEP@)
        Set-Content -LiteralPath $log -Value $kept
    }
}
Trim-Log
$round = 0
while ($true) {
    & "$env:SystemRoot\System32\wsl.exe" -d $distro -u $user -e sleep infinity
    "$(Get-Date -Format o) wsl.exe ended rc=$LASTEXITCODE" | Add-Content -LiteralPath $log
    $round += 1
    if ($round % @TRIM_EVERY@ -eq 0) { Trim-Log }
    Start-Sleep -Seconds 10
}
"#;

/// The elevated part of `install`: the task as measured -- S4U (no password stored), at startup,
/// not elevated itself. A task already there is stopped first, so that the loop that runs
/// afterwards is the one just written. It is passed to PowerShell as `-EncodedCommand`, never
/// read from a file at elevation time, so the loop and result files are named by the absolute
/// paths written into it (`@RESULT_PATH@` / `@LOOP_PATH@`, from `%USERPROFILE%`), not by
/// `$PSScriptRoot` of a copy someone could have changed between writing and the UAC approval.
/// It also unregisters the probe task (`@PROBE@`, the measurement this command was made from)
/// when one is there -- silently when it is not, and in its own `try`, so removing it can
/// never fail the registration; nothing else is changed.
const REGISTER_SCRIPT: &str = r#"# Written by `claudecat fleet wsl-keepalive install`. Run elevated, passed as -EncodedCommand
# (never read from a file): it registers the task @TASK@ and starts it, and unregisters the
# probe task @PROBE@ when one is there. Nothing else is changed.
$ErrorActionPreference = 'Stop'
$name = '@TASK@'
$result = '@RESULT_PATH@'
$removed = @()
try {
    $loop = '@LOOP_PATH@'
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument ('-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File "{0}"' -f $loop)
    $trigger = New-ScheduledTaskTrigger -AtStartup
    $principal = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType S4U -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0 -MultipleInstances IgnoreNew -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -StartWhenAvailable
    Register-ScheduledTask -TaskName $name -TaskPath '\' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
    Stop-ScheduledTask -TaskName $name -TaskPath '\'
    Start-ScheduledTask -TaskName $name -TaskPath '\'
    # The probe task is no longer used: remove it when it is there, say nothing when it is
    # not -- and in its own try, so a failure here never fails the registration above.
    try {
        $existing = $null
        try { $existing = Get-ScheduledTask -TaskName '@PROBE@' -TaskPath '\' -ErrorAction Stop } catch { if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { $existing = $null } else { throw } }
        if ($existing) {
            Stop-ScheduledTask -TaskName '@PROBE@' -TaskPath '\'
            Unregister-ScheduledTask -TaskName '@PROBE@' -TaskPath '\' -Confirm:$false
            $removed += '@PROBE@'
        }
    } catch {
        # absent, or could not be removed: silent either way -- the probe is not the keepalive
    }
    $answer = @{ ok = $true; removed = @($removed); error = $null }
} catch {
    $answer = @{ ok = $false; removed = @($removed); error = [string]$_.Exception.Message }
}
@ANSWER@
"#;

/// The elevated part of `rm`: the two tasks of claudecat by their exact names, no other. Passed
/// as `-EncodedCommand` like the register script, with the result file named by its absolute
/// path (`@RESULT_PATH@`).
const UNREGISTER_SCRIPT: &str = r#"# Written by `claudecat fleet wsl-keepalive rm`. Run elevated, passed as -EncodedCommand
# (never read from a file): it stops and unregisters the tasks named below. Nothing else is
# changed.
$ErrorActionPreference = 'Stop'
$result = '@RESULT_PATH@'
$removed = @()
try {
    foreach ($name in @('@TASK@', '@PROBE@')) {
        $existing = $null
        try { $existing = Get-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction Stop } catch { if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { $existing = $null } else { throw } }
        if ($existing) {
            Stop-ScheduledTask -TaskName $name -TaskPath '\'
            Unregister-ScheduledTask -TaskName $name -TaskPath '\' -Confirm:$false
            $removed += $name
        }
    }
    $answer = @{ ok = $true; removed = @($removed); error = $null }
} catch {
    $answer = @{ ok = $false; removed = @($removed); error = [string]$_.Exception.Message }
}
@ANSWER@
"#;

/// The end of both elevated scripts: the result as ASCII JSON, then the window stays until the
/// person has read it.
const ANSWER: &str = r#"$json = ConvertTo-Json -InputObject $answer -Compress
$json = [regex]::Replace($json, '[^\x00-\x7f]', { param($m) '\u{0:x4}' -f [int][char]$m.Value })
Set-Content -LiteralPath $result -Value $json -Encoding ASCII
Write-Host $json
Read-Host 'Press Enter to close this window'"#;

/// Every query: errors end it, nothing of progress is written.
const QUERY_HEAD: &str =
    "$ErrorActionPreference = 'Stop'\n$ProgressPreference = 'SilentlyContinue'\n";

/// Every query ends with its `$answer` as JSON in ASCII: what Windows writes otherwise is in the
/// console's code page.
const QUERY_TAIL: &str = r"$json = ConvertTo-Json -InputObject $answer -Compress -Depth 4
[regex]::Replace($json, '[^\x00-\x7f]', { param($m) '\u{0:x4}' -f [int][char]$m.Value })";

/// The boot time, guarded: casting a missing `LastBootUpTime` throws under
/// `$ErrorActionPreference='Stop'` and would take the whole answer with it, so a CIM answer
/// without it (or no answer) reads as `null` -- `windows_booted_at` unknown, never a failure.
/// The same guard is written in `QUERY_MACHINE`, where the rest of the answer must survive it too.
const QUERY_BOOT: &str = concat!(
    "$os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue; $booted = $null; if ($os -and $os.LastBootUpTime) { $booted = ([DateTimeOffset]$os.LastBootUpTime).ToUnixTimeSeconds() }\n",
    "$answer = @{ windows_booted_at = $booted }\n"
);

/// The AC sleep and hibernate timeouts of the active power scheme, read without elevation.
/// The scheme is the registry's `ActivePowerScheme`; each value is the `SettingIndexValue`
/// (seconds) of the CIM row `Microsoft:PowerSettingDataIndex\{scheme}\AC\{setting}` for the
/// setting's GUID -- no other scheme's row counts, and CS/DC rows are never read. Every step
/// is guarded like `QUERY_BOOT`: a missing scheme or row leaves its value `null` (not known),
/// never 0, and never takes the other value with it. No double quote in it, as in
/// `QUERY_MACHINE`.
const QUERY_SLEEP: &str = r"$scheme = $null
$props = Get-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes' -ErrorAction SilentlyContinue
if ($props -and $props.ActivePowerScheme) { $scheme = [string]$props.ActivePowerScheme }
$sleep = $null; $hibernate = $null; $unattended = $null
if ($scheme) {
    $rows = Get-CimInstance -Namespace 'root\cimv2\power' -ClassName Win32_PowerSettingDataIndex -ErrorAction SilentlyContinue
    foreach ($r in @($rows)) {
        $id = [string]$r.InstanceID
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@SLEEP@}')) { $sleep = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@HIBERNATE@}')) { $hibernate = $r.SettingIndexValue }
        if ($id -eq ('Microsoft:PowerSettingDataIndex\{' + $scheme + '}\AC\{@UNATTENDED@}')) { $unattended = $r.SettingIndexValue }
    }
}
$answer = @{ sleep_secs = $sleep; hibernate_secs = $hibernate; unattended_sleep_secs = $unattended }
";

/// The whole state, read without elevation. No double quote in it: it goes as one argument of
/// `-Command`. A command line that Windows does not show this user is `null`. The task
/// lookup is not silenced: only the confirmed not-found (`ObjectNotFound`) reads as "the
/// task is not there"; any other error fails the query rather than claiming absence.
const QUERY_MACHINE: &str = r"$task = $null
$t = $null
try { $t = Get-ScheduledTask -TaskName '@TASK@' -TaskPath '\' -ErrorAction Stop } catch { if ($_.CategoryInfo.Category -eq 'ObjectNotFound') { $t = $null } else { throw } }
if ($t) {
    $i = Get-ScheduledTaskInfo -TaskName '@TASK@' -TaskPath '\'
    $ran = $null
    if ($i.LastRunTime -and $i.LastRunTime.Year -ge 2000) { $ran = ([DateTimeOffset]$i.LastRunTime).ToUnixTimeSeconds() }
    $task = @{
        state = [string]$t.State
        user_id = [string]$t.Principal.UserId
        logon_type = [string]$t.Principal.LogonType
        run_level = [string]$t.Principal.RunLevel
        triggers = @($t.Triggers | ForEach-Object { [string]$_.CimClass.CimClassName })
        last_run_at = $ran
        last_result = $i.LastTaskResult
    }
}
$others = @(Get-ScheduledTask | Where-Object {
        -not ($_.TaskPath -eq '\' -and $_.TaskName -eq '@TASK@') -and (
            $_.TaskName -eq 'WSLup' -or $_.TaskName -eq '@PROBE@' -or
            @($_.Actions | Where-Object { ([string]$_.Execute + ' ' + [string]$_.Arguments) -match 'wsl' }).Count -gt 0)
    } | ForEach-Object { @{ name = $_.TaskPath + $_.TaskName; state = [string]$_.State; logon_type = [string]$_.Principal.LogonType } })
$processes = @(Get-CimInstance Win32_Process | Where-Object { $_.Name -eq 'wsl.exe' } |
    ForEach-Object { @{ session = $_.SessionId; command = $_.CommandLine } })
$displays = $null
try { $displays = @(Get-Process -Name msrdc -ErrorAction SilentlyContinue | ForEach-Object { $_.SessionId }) } catch { }
$os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue; $booted = $null; if ($os -and $os.LastBootUpTime) { $booted = ([DateTimeOffset]$os.LastBootUpTime).ToUnixTimeSeconds() }
$answer = @{
    displays = $displays
    profile = $env:USERPROFILE
    me = $env:USERDOMAIN + '\' + $env:USERNAME
    windows_booted_at = $booted
    task = $task
    others = $others
    processes = $processes
}
";

#[derive(Deserialize)]
struct Machine {
    profile: String,
    /// The user the query runs as (`DOMAIN\name`): the one the task must run as. `None` where
    /// the answer carries none -- then whose the task is cannot be told against it.
    #[serde(default)]
    me: Option<String>,
    windows_booted_at: Option<u64>,
    task: Option<Task>,
    others: Vec<OtherTask>,
    processes: Vec<Process>,
    /// The sessions the `msrdc.exe` run in.
    #[serde(default)]
    displays: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
struct Task {
    state: String,
    /// Whose the task is: its principal, as `DOMAIN\name` or a bare name. `None` (or empty,
    /// where Windows says so): it cannot be told whose the task is.
    #[serde(default)]
    user_id: Option<String>,
    logon_type: String,
    run_level: String,
    triggers: Vec<String>,
    last_run_at: Option<u64>,
    last_result: Option<i64>,
}

/// Another task that has to do with WSL: told (its state and logon type), never changed.
#[derive(Serialize, Deserialize)]
struct OtherTask {
    name: String,
    /// The task's state (`Running`, `Ready`, `Disabled`, …) as Windows reports it; empty
    /// where the answer carried none, shown `-`.
    #[serde(default)]
    state: String,
    logon_type: String,
}

#[derive(Deserialize)]
struct Process {
    session: u32,
    command: Option<String>,
}

#[derive(Deserialize)]
struct Booted {
    windows_booted_at: Option<u64>,
}

#[derive(Deserialize)]
struct SleepAnswer {
    #[serde(default)]
    sleep_secs: Option<u64>,
    #[serde(default)]
    hibernate_secs: Option<u64>,
    #[serde(default)]
    unattended_sleep_secs: Option<u64>,
}

/// What an elevated script left.
#[derive(Deserialize)]
struct Elevated {
    ok: bool,
    #[serde(default)]
    removed: Vec<String>,
}

pub(crate) fn query<T: serde::de::DeserializeOwned>(
    win: &dyn Windows,
    body: &str,
    budget: Duration,
) -> Result<T, String> {
    let script = format!("{QUERY_HEAD}{body}{QUERY_TAIL}");
    let out = win.powershell(
        &["-NoProfile", "-NonInteractive", "-Command", &script],
        budget,
    )?;
    serde_json::from_str(out.trim_start_matches('\u{feff}').trim())
        .map_err(|e| format!("the answer of powershell is not the JSON asked for ({e})"))
}

fn machine(win: &dyn Windows) -> Result<Machine, String> {
    let body = QUERY_MACHINE
        .replace("@TASK@", TASK)
        .replace("@PROBE@", PROBE_TASK);
    query(win, &body, QUERY_TIMEOUT)
}

/// A distro or user name that may be written into a script: `[A-Za-z0-9._-]+`, and no leading
/// `-`, which `wsl.exe` would read as an option.
pub(crate) fn check_word(what: &str, word: &str) -> Result<(), String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    if word.is_empty() || word.starts_with('-') || !word.bytes().all(plain) {
        return Err(format!(
            "the {what} name `{}` is not of A-Z a-z 0-9 . _ - (and not starting with -)",
            printable(word)
        ));
    }
    Ok(())
}

pub fn loop_script(distro: &str, user: &str) -> Result<String, String> {
    check_word("distro", distro)?;
    check_word("user", user)?;
    Ok(LOOP_SCRIPT
        .replace("@LOG@", LOG_FILE)
        .replace("@KEEP@", &LOG_KEEP.to_string())
        .replace("@TRIM_EVERY@", &LOG_TRIM_EVERY.to_string())
        .replace("@DISTRO@", distro)
        .replace("@USER@", user))
}

/// Whether `path` may be written into a script as a PowerShell single-quoted literal: no
/// control character, no `'`, and no typographic quote (which PowerShell reads as a quote too);
/// and no `"`, which would end the `-File "{0}"` of the task's action.
fn check_path(path: &str) -> Result<(), String> {
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '\'' | '"' | '\u{2018}'..='\u{201d}'))
    {
        return Err(format!(
            "the path `{}` holds a character that cannot be quoted for PowerShell",
            printable(path)
        ));
    }
    Ok(())
}

/// `%USERPROFILE%\<DIR>\<name>`, validated to be written into an elevated script as a
/// single-quoted literal.
fn profile_path(profile: &str, name: &str) -> Result<String, String> {
    let path = format!("{}\\{DIR}\\{name}", profile.trim_end_matches('\\'));
    check_path(&path)?;
    Ok(path)
}

fn elevated_script(template: &str, profile: &str) -> Result<String, String> {
    Ok(template
        .replace("@ANSWER@", ANSWER)
        .replace("@TASK@", TASK)
        .replace("@PROBE@", PROBE_TASK)
        .replace("@RESULT_PATH@", &profile_path(profile, RESULT_FILE)?)
        .replace("@LOOP_PATH@", &profile_path(profile, LOOP_FILE)?))
}

pub fn register_script(profile: &str) -> Result<String, String> {
    elevated_script(REGISTER_SCRIPT, profile)
}

pub fn unregister_script(profile: &str) -> Result<String, String> {
    elevated_script(UNREGISTER_SCRIPT, profile)
}

/// Standard base64 of `bytes`, with padding.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let triple = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i < n + 1 {
                out.push(ALPHABET[(triple >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What of Windows' 32767-character command line (its terminating NUL included) the elevation
/// command may take: the rest is for what wraps it -- the absolute path of `powershell.exe`,
/// `-NoProfile -Command` and the quotes interop adds -- with room to spare.
const COMMAND_LINE_ROOM: usize = 32767 - 1024;

/// The PowerShell command that asks for the elevation of `script`\'s text: the script goes as
/// `-EncodedCommand` (base64 of its UTF-16LE bytes, as PowerShell 5 expects), never as `-File`
/// of a path the user can change between writing it and approving the UAC prompt. A command
/// line at or past Windows\' 32767-character limit is refused instead of truncated by Windows.
pub fn elevation_command(script: &str) -> Result<String, String> {
    let utf16: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    // no -NonInteractive: the script ends with `Read-Host`, which that mode refuses, and the
    // window would close before the person has read the result
    let command = format!(
        "Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-EncodedCommand','{}'",
        base64_encode(&utf16)
    );
    if command.chars().count() > COMMAND_LINE_ROOM {
        return Err(format!(
            "the elevation command is {} characters, more than the {COMMAND_LINE_ROOM} left of Windows' 32767-character command line for it",
            command.chars().count()
        ));
    }
    Ok(command)
}

/// `s` as one POSIX-shell single-quoted word: a `'` in it becomes `'\''`, so `$` and backticks
/// inside are not expanded when the line is pasted into bash.
fn shell_single_quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The `--print` elevation line: `powershell.exe` asked to run `command`, single-quoted for a
/// POSIX shell so pasting it expands nothing in it.
fn elevation_line(command: &str) -> String {
    format!(
        "powershell.exe -NoProfile -Command {}",
        shell_single_quoted(command)
    )
}

/// The readable copy of an elevated script kept in the profile directory for the record: what
/// ran was the `-EncodedCommand` text, not this file.
const COPY_NOTICE: &str = "# This is a readable copy, kept for the record. It is not what ran: the elevated script was\n# passed to PowerShell with -EncodedCommand, so no file was read at elevation time.\n";

/// The epoch second of `YYYY-MM-DDTHH:MM:SS±HH:MM`.
fn iso_secs(s: &str) -> Option<u64> {
    let (time, zone) = (s.get(..19)?, s.get(19..)?);
    let utc = crate::fleet_view::parse_rfc3339_utc(&format!("{time}Z"))?;
    let sign = match zone.get(..1)? {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let (hours, minutes) = zone.get(1..)?.split_once(':')?;
    let offset: i64 = hours.parse::<i64>().ok()? * 3600 + minutes.parse::<i64>().ok()? * 60;
    u64::try_from(i64::try_from(utc).ok()? - sign * offset).ok()
}

/// The distro's starts in the last `BOOTS_WINDOW`, of `last`'s `reboot` records: systemd writes
/// one each time the distro starts, also on a kernel that did not (which `journalctl
/// --list-boots` does not see). `None`: a record without a time, or a distro that started inside
/// the window and has none -- records are then not written here, and 0 would be made up.
pub fn count_boots(last: &str, now: u64, wsl_booted_at: Option<u64>) -> Option<u32> {
    let since = now.saturating_sub(BOOTS_WINDOW.as_secs());
    let mut count = 0;
    for line in last.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some("reboot") {
            continue;
        }
        if words.find_map(iso_secs)? >= since {
            count += 1;
        }
    }
    if count == 0 && wsl_booted_at.is_some_and(|at| at > since) {
        return None;
    }
    Some(count)
}

/// When the process of `pid_stat` (`/proc/<pid>/stat`) started, of `proc_stat`'s `btime`.
/// `hz` is the kernel's clock ticks a second (`sysconf(_SC_CLK_TCK)`); one that is not positive
/// tells nothing, so the answer is `None`.
pub fn started_at(proc_stat: &str, pid_stat: &str, hz: i64) -> Option<u64> {
    let btime: u64 = proc_stat
        .lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // field 22, counted from field 3, the first after the name
    let after = pid_stat.rsplit_once(')')?.1;
    let ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
    let hz = u64::try_from(hz).ok().filter(|hz| *hz > 0)?;
    Some(btime + ticks / hz)
}

/// `/proc/mounts` writes a space in a path as `\040`, a backslash as `\134`.
fn unescape(field: &str) -> String {
    field
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\134", "\\")
}

/// `powershell.exe` on the mounted Windows drive that has it: interop does not put it on every
/// PATH (a systemd unit's), and the drive's mount point is the machine's own choice.
pub fn powershell_in(mounts: &str, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    mounts.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (_, at, kind) = (fields.next()?, fields.next()?, fields.next()?);
        if !matches!(kind, "9p" | "drvfs" | "virtiofs") {
            return None;
        }
        let program =
            Path::new(&unescape(at)).join("Windows/System32/WindowsPowerShell/v1.0/powershell.exe");
        exists(&program).then_some(program)
    })
}

/// Whether the keepalive's `sleep infinity` runs, read of the Linux side of this distro
/// (`proc_root`, laid out like `/proc`): a process of this user whose argv is exactly
/// `sleep infinity`, whose parent's `comm` is WSL's `Relay(<pid>)` and whose grandparent's is
/// its `SessionLeader` -- the shape WSL gives a command a Windows-side `wsl.exe -e` started; a
/// `sleep infinity` under tmux or a shell has other parents, and Windows hides the S4U task's
/// `wsl.exe` command line from a reader without elevation, so the Linux side is what can be
/// told. `Some(false)`: the root was read and no such process is in it. `None`: it cannot be
/// read.
pub fn keepalive_sleeps(proc_root: &Path, uid: u32) -> Option<bool> {
    let entries = fs::read_dir(proc_root).ok()?.flatten();
    let comm = |pid: u32| {
        fs::read_to_string(proc_root.join(pid.to_string()).join("comm"))
            .ok()
            .map(|c| c.trim().to_owned())
    };
    for item in entries {
        let Some(pid) = item
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = proc_root.join(pid.to_string());
        if fs::metadata(&dir).map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Ok(cmdline) = fs::read(dir.join("cmdline")) else {
            continue;
        };
        let argv: Vec<&[u8]> = cmdline
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .collect();
        let (sleep, infinity) = (b"sleep".as_slice(), b"infinity".as_slice());
        if argv != [sleep, infinity] {
            continue;
        }
        let Some(ppid) = crate::fleet::stat_fields(&dir)
            .and_then(|f| f.get(1).and_then(|s| s.parse::<u32>().ok()))
        else {
            continue;
        };
        let under_relay = comm(ppid).is_some_and(|c| {
            c.strip_prefix("Relay(")
                .and_then(|n| n.strip_suffix(')'))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        let grand = under_relay
            .then(|| {
                crate::fleet::stat_fields(&proc_root.join(ppid.to_string()))
                    .and_then(|f| f.get(1).and_then(|s| s.parse::<u32>().ok()))
            })
            .flatten()
            .and_then(comm);
        if grand.as_deref() == Some("SessionLeader") {
            return Some(true);
        }
    }
    Some(false)
}

/// Windows booted more than `WINDOWS_AHEAD` before this distro started.
fn windows_ahead(windows: Option<u64>, wsl: Option<u64>) -> bool {
    matches!((windows, wsl), (Some(windows), Some(wsl))
        if wsl.saturating_sub(windows) > WINDOWS_AHEAD.as_secs())
}

impl BootFacts {
    /// The lines of a `--boot` report. `wsl_booted_at` is when this WSL started.
    pub fn lines(&self, wsl_booted_at: Option<u64>) -> Vec<String> {
        let unknown = || "unknown".to_owned();
        let minutes = BOOTS_WINDOW.as_secs() / 60;
        let mut lines = vec![
            format!(
                "Windows 開機時間：{}",
                self.windows_booted_at.map_or_else(unknown, local_time)
            ),
            format!(
                "WSL 近 {minutes} 分鐘開機次數：{}",
                self.wsl_boots.map_or_else(unknown, |n| n.to_string())
            ),
        ];
        if let Some(n) = self.wsl_boots.filter(|n| *n >= BOOTS_REPEATED) {
            lines.push(format!(
                "注意：WSL 在 {minutes} 分鐘內開機 {n} 次，可能一直被關掉又起來"
            ));
        }
        if windows_ahead(self.windows_booted_at, wsl_booted_at) {
            lines.push(format!(
                "注意：Windows 比這個 WSL 早開機超過 {} 分鐘，WSL 沒有跟著 Windows 起來（或之後重啟過）",
                WINDOWS_AHEAD.as_secs() / 60
            ));
        }
        lines
    }
}

/// `work`, on a thread of its own, given at most `budget` in all: the answer, or why it did not
/// come in time. The thread itself is left to finish (what it does is bounded by the budgets it
/// was given, as in `fleet_wake`'s reader thread); the caller is not held past `budget`.
fn within<T: Send + 'static>(
    budget: Duration,
    what: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    match receiver.recv_timeout(budget) {
        Ok(answer) => Ok(answer),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("{what} did not end within {} s", budget.as_secs()))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(format!("{what} did not answer"))
        }
    }
}

/// What a `--boot` report is told, within one total `budget` shared by both readings (the
/// Windows query and `last`): each is given only what is left, and a reading left no time is
/// not started. What cannot be read is unknown.
fn read_boot_facts_within(
    win: &dyn Windows,
    reboots: &dyn Fn(Duration) -> Result<String, String>,
    now: u64,
    wsl_booted_at: Option<u64>,
    budget: Duration,
) -> BootFacts {
    let began = Instant::now();
    let left = || budget.saturating_sub(began.elapsed());
    let windows_booted_at = match left() {
        d if d.is_zero() => None,
        d => query::<Booted>(win, QUERY_BOOT, d)
            .ok()
            .and_then(|b| b.windows_booted_at),
    };
    let wsl_boots = match left() {
        d if d.is_zero() => None,
        d => reboots(d)
            .ok()
            .and_then(|last| count_boots(&last, now, wsl_booted_at)),
    };
    BootFacts {
        windows_booted_at,
        wsl_boots,
    }
}

/// What a `--boot` report is told, within `BOOT_READ_TIMEOUT` in all; what cannot be read is
/// unknown.
pub fn read_boot_facts(
    win: &dyn Windows,
    reboots: &dyn Fn(Duration) -> Result<String, String>,
    now: u64,
    wsl_booted_at: Option<u64>,
) -> BootFacts {
    read_boot_facts_within(win, reboots, now, wsl_booted_at, BOOT_READ_TIMEOUT)
}

/// This machine's AC sleep and hibernate timeouts, within `budget` in all; `None` where the
/// reading could not be taken at all (no answer, or none that is the JSON asked for): what
/// cannot be read is not known, never 0. A reading taken with a value missing still answers,
/// with that value `None`.
pub fn read_sleep_within(win: &dyn Windows, budget: Duration) -> Option<SleepTimeouts> {
    if budget.is_zero() {
        return None;
    }
    let body = QUERY_SLEEP
        .replace("@SLEEP@", SLEEP_SETTING)
        .replace("@HIBERNATE@", HIBERNATE_SETTING)
        .replace("@UNATTENDED@", UNATTENDED_SLEEP_SETTING);
    query::<SleepAnswer>(win, &body, budget)
        .ok()
        .map(|a| SleepTimeouts {
            sleep_secs: a.sleep_secs,
            hibernate_secs: a.hibernate_secs,
            unattended_sleep_secs: a.unattended_sleep_secs,
        })
}

/// Whether this machine is a WSL: only there is Windows' sleep told.
pub(crate) fn is_wsl_this_machine() -> bool {
    this_is_wsl()
}

/// This machine's AC sleep and hibernate timeouts, within `budget`; `None` where this machine
/// is no WSL or the reading could not be taken. Behind the tests' seams gate no program of
/// Windows runs, as at boot.
pub fn sleep_timeouts_this_machine(budget: Duration) -> Option<SleepTimeouts> {
    (this_is_wsl() && reads_windows_at_boot(&|k| std::env::var(k).ok()))
        .then(|| read_sleep_within(&Interop, budget))
        .flatten()
}

/// A run behind the gate of the tests' seams runs no program of Windows.
pub fn reads_windows_at_boot(get: &dyn Fn(&str) -> Option<String>) -> bool {
    get("CLAUDECAT_TEST_SEAMS").as_deref() != Some("1")
}

fn not_wsl(ctx: &Ctx, what: &str) -> i32 {
    (ctx.warn)(&format!(
        "fleet wsl-keepalive {what}: this machine is not a WSL: nothing is done."
    ));
    NOT_WSL_EXIT
}

fn failed(ctx: &Ctx, what: &str, why: &str) -> i32 {
    (ctx.warn)(&format!("fleet wsl-keepalive {what}: {}", printable(why)));
    1
}

fn say_others(ctx: &Ctx, others: &[OtherTask]) {
    for other in others {
        let state = other.state.trim();
        let state = if state.is_empty() {
            "-".to_owned()
        } else {
            printable(state)
        };
        (ctx.say)(&format!(
            "other task: {} (state {}, logon {}) -- only reported, never changed here",
            printable(&other.name),
            state,
            printable(&other.logon_type)
        ));
    }
}

/// The Linux path of `%USERPROFILE%\claudecat`.
fn profile_dir(ctx: &Ctx, machine: &Machine) -> Result<PathBuf, String> {
    Ok(ctx.win.unix_path(&machine.profile)?.join(DIR))
}

/// The end of `install` and `rm`: with `print`, the scripts in full (the readable text, not
/// base64) and the exact elevation command and nothing else. Otherwise the files are written --
/// the loop script, which the task runs non-elevated as the user, so changing it gains nothing,
/// stays a file; the elevated script is written too, but only as a readable copy for the record
/// (`COPY_NOTICE`): what elevation runs is its text as `-EncodedCommand`, never that file -- the
/// elevation asked for, and the result the elevated script leaves waited for.
fn elevate(
    ctx: &Ctx,
    what: &str,
    machine: &Machine,
    files: &[(&str, String)],
    print: bool,
) -> Result<Option<(Elevated, String)>, String> {
    let dir = profile_dir(ctx, machine)?;
    let Some((_, script)) = files.last() else {
        return Err("no script to run".to_owned());
    };
    let command = elevation_command(script)?;
    if print {
        for (name, text) in files {
            (ctx.say)(&format!(
                "----- {} -----",
                printable(&format!("{}\\{DIR}\\{name}", machine.profile))
            ));
            (ctx.say)(text);
        }
        (ctx.say)("----- elevation -----");
        (ctx.say)(&printable(&elevation_line(&command)));
        return Ok(None);
    }
    let io = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
    let last = files.len() - 1;
    for (i, (name, text)) in files.iter().enumerate() {
        let path = dir.join(name);
        let written = if i == last {
            format!("{COPY_NOTICE}{text}")
        } else {
            text.clone()
        };
        fs::write(&path, &written).map_err(|e| io(&path, e))?;
        if i == last {
            (ctx.say)(&format!(
                "written (a copy for the record, not what runs): {}",
                path.display()
            ));
        } else {
            (ctx.say)(&format!("written: {}", path.display()));
        }
    }
    // the result of an earlier run is no answer to this one
    let result = dir.join(RESULT_FILE);
    match fs::remove_file(&result) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(&result, e)),
        _ => {}
    }
    (ctx.say)(&format!(
        "fleet wsl-keepalive {what}: asking for elevation. Approve the UAC prompt on this machine's desktop, then press Enter in the window it opens."
    ));
    let deadline = ctx.clock.now() + ELEVATION_WAIT.as_secs();
    ctx.win
        .powershell(&["-NoProfile", "-Command", &command], ELEVATION_WAIT)
        .map_err(|e| format!("the elevation was not started ({e})"))?;
    loop {
        // one half written does not parse yet and is read again
        let read = fs::read_to_string(&result).ok().and_then(|text| {
            let text = text.trim_start_matches('\u{feff}').trim().to_owned();
            serde_json::from_str::<Elevated>(&text)
                .ok()
                .map(|answer| (answer, text))
        });
        if let Some(read) = read {
            (ctx.say)(&format!("result: {}", printable(&read.1)));
            return Ok(Some(read));
        }
        if ctx.clock.now() >= deadline {
            return Err(format!(
                "no result in {} min ({}): whether the elevated script ran cannot be told",
                ELEVATION_WAIT.as_secs() / 60,
                result.display()
            ));
        }
        ctx.clock.sleep(RESULT_POLL);
    }
}

pub fn install(ctx: &Ctx, distro: Option<&str>, print: bool) -> i32 {
    let what = "install";
    // the state is read first, and only here: while the supervisor is AFK, or cannot be
    // told present, the UAC prompt of an install has nobody to press it, so nothing is
    // written or elevated and no flag gets around it -- `--print` alone still shows the
    // scripts, as it writes nothing, and never reads the state (never starts cort)
    if !print {
        if let Some(line) = (ctx.read_supervisor)().install_refusal_line() {
            (ctx.warn)(&line);
            return NEEDS_PERSON_EXIT;
        }
    }
    if !ctx.wsl {
        return not_wsl(ctx, what);
    }
    // `this_distro` reads the environment first, then the Windows path of `/`: a tmux started at
    // boot by `su -` has no WSL_DISTRO_NAME, and only when neither tells it is a person asked.
    let Some(distro) = distro.map(str::to_owned).or_else(|| this_distro(ctx)) else {
        return failed(
            ctx,
            what,
            "neither $WSL_DISTRO_NAME nor the Windows path of / tells the distro: name it with --distro",
        );
    };
    let Some(user) = ctx.user.as_deref() else {
        return failed(ctx, what, "the current user's name cannot be determined");
    };
    let script = match loop_script(&distro, user) {
        Ok(s) => s,
        Err(e) => return failed(ctx, what, &e),
    };
    let machine = match machine(ctx.win) {
        Ok(m) => m,
        Err(e) => return failed(ctx, what, &e),
    };
    say_others(ctx, &machine.others);
    let register = match register_script(&machine.profile) {
        Ok(s) => s,
        Err(e) => return failed(ctx, what, &e),
    };
    let files = [(LOOP_FILE, script), (REGISTER_FILE, register)];
    match elevate(ctx, what, &machine, &files, print) {
        Ok(None) => 0,
        Ok(Some((answer, _))) if answer.ok => {
            (ctx.say)("registered and started; check with `claudecat fleet wsl-keepalive status`.");
            0
        }
        Ok(Some(_)) => failed(ctx, what, "the elevated script did not succeed"),
        Err(e) => failed(ctx, what, &e),
    }
}

pub fn rm(ctx: &Ctx, print: bool) -> i32 {
    let what = "rm";
    if !ctx.wsl {
        return not_wsl(ctx, what);
    }
    let machine = match machine(ctx.win) {
        Ok(m) => m,
        Err(e) => return failed(ctx, what, &e),
    };
    let unregister = match unregister_script(&machine.profile) {
        Ok(s) => s,
        Err(e) => return failed(ctx, what, &e),
    };
    let files = [(UNREGISTER_FILE, unregister)];
    match elevate(ctx, what, &machine, &files, print) {
        Ok(None) => 0,
        Ok(Some((answer, _))) => {
            for name in &answer.removed {
                (ctx.say)(&format!("removed: {}", printable(name)));
            }
            if !answer.ok {
                return failed(ctx, what, "the elevated script did not succeed");
            }
            if answer.removed.is_empty() {
                (ctx.say)("neither task was there: nothing was removed.");
            }
            0
        }
        Err(e) => failed(ctx, what, &e),
    }
}

/// The name after the last `\` of a Windows user id: the id itself where it has none.
fn user_name_part(id: &str) -> &str {
    id.rsplit('\\').next().unwrap_or(id)
}

/// The reading user (`me`) where it can be told: a `\` form with an empty side (`\name`,
/// `DOMAIN\`, `\` -- an empty `USERDOMAIN` or `USERNAME`) is unknown, like a missing `me`.
pub(crate) fn known_reading_user(me: &str) -> Option<&str> {
    let me = me.trim();
    if me.is_empty() {
        return None;
    }
    if let Some((domain, name)) = me.split_once('\\') {
        if domain.trim().is_empty() || name.trim().is_empty() {
            return None;
        }
    }
    Some(me)
}

/// Whether a task user id is a SID (`S-1-…`, in either case): by SID it cannot be compared
/// by name with the reading user, so the caller says it cannot tell whose the task is.
fn is_sid(id: &str) -> bool {
    id.trim()
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case("s-1-"))
}

/// Whether the task's `user_id` and the reading user (`me`) are the same user, compared
/// case-insensitively. Windows gives a `UserId` with or without the `DOMAIN\` part, so where
/// either side has no `\` only the names after the last `\` are compared; where both have one
/// the whole ids are. A leading `.\` is the local machine, not a domain, so it compares by
/// name too (`.\name` is `PC\name` on that PC). A `user@domain` (UPN) form has no `\` and
/// compares as a bare name: `name@domain` is another user than `PC\name` -- acceptable, no
/// such form has been seen in the fleet. An empty side is no match -- the caller says it
/// cannot tell.
pub(crate) fn same_user(task_user: &str, me: &str) -> bool {
    let (task_user, me) = (task_user.trim(), me.trim());
    if task_user.is_empty() || me.is_empty() {
        return false;
    }
    let local = |id: &str| {
        id.split_once('\\')
            .is_some_and(|(domain, _)| domain.trim() == ".")
    };
    let (task_user, me) = if local(task_user) || local(me) {
        (user_name_part(task_user), user_name_part(me))
    } else if task_user.contains('\\') && me.contains('\\') {
        (task_user, me)
    } else {
        (user_name_part(task_user), user_name_part(me))
    };
    task_user.to_lowercase() == me.to_lowercase()
}

/// Whether `command` is a `wsl.exe` holding `distro`.
fn holds(command: &str, distro: &str) -> bool {
    let words: Vec<&str> = command
        .split_whitespace()
        .map(|w| w.trim_matches('"'))
        .collect();
    words
        .windows(2)
        .any(|w| w[0] == "-d" && w[1].eq_ignore_ascii_case(distro))
        && words.ends_with(&["sleep", "infinity"])
}

/// This distro: `$WSL_DISTRO_NAME`, else (a systemd unit and an ssh login have none) the name in
/// the Windows path of `/`, `\\wsl.localhost\<distro>\`.
fn this_distro(ctx: &Ctx) -> Option<String> {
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

/// What `status` tells. `None` (`null`): it cannot be told -- except `task`, where it is no task.
#[derive(Serialize)]
struct Status {
    distro: Option<String>,
    task: Option<Task>,
    /// The keepalive's `sleep infinity` runs, read of the Linux side of this distro.
    running: Option<bool>,
    /// The Windows session it runs in, told only where Windows shows a matching command line --
    /// of the S4U task's `wsl.exe` it does not.
    session: Option<u32>,
    other_tasks: Vec<OtherTask>,
    log: Option<Vec<String>>,
    windows_booted_at: Option<u64>,
    wsl_booted_at: Option<u64>,
    wsl_boots: Option<u32>,
    /// Whether WSLg's weston crashes over and over, and the sessions its clients run in. Told
    /// only: WSL is kept all the same.
    weston: Option<crate::fleet_wslg::Crashes>,
    msrdc_sessions: Option<Vec<u32>>,
    needs_person: Vec<String>,
    cannot_tell: Vec<String>,
}

fn read_status(ctx: &Ctx, mut machine: Machine) -> Status {
    let log = profile_dir(ctx, &machine)
        .ok()
        .and_then(|dir| fs::read(dir.join(LOG_FILE)).ok())
        .map(|bytes| {
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(LOG_SHOWN)..]
                .iter()
                .map(|l| (*l).to_owned())
                .collect()
        });
    let distro = this_distro(ctx);
    // Windows hides the command line of the S4U task's `wsl.exe` from a reader without
    // elevation (`null`), so whether it runs is read of the Linux side of this distro; the
    // Windows list only tells the session number where a matching command line is visible.
    let running = keepalive_sleeps(&ctx.proc_root, ctx.uid);
    let session = distro.as_deref().and_then(|d| {
        machine
            .processes
            .iter()
            .find(|p| p.command.as_deref().is_some_and(|c| holds(c, d)))
            .map(|p| p.session)
    });
    let wsl_boots = (ctx.reboots)(SMALL_TIMEOUT)
        .ok()
        .and_then(|last| count_boots(&last, ctx.clock.now(), ctx.wsl_booted_at));

    let mut needs = Vec::new();
    // what about the user comparison cannot be told (an unknown reading user, a SID): the
    // cannot-tell path below, exit 1 -- not a thing that needs a person
    let mut user_cannot_tell: Vec<String> = Vec::new();
    match &machine.task {
        None => needs.push(format!("the task {TASK} is not installed")),
        Some(task) => {
            // The register script takes its principal from whoever approves the UAC: another
            // administrator approving leaves the S4U task running as that account, not as the
            // user this query runs as -- the one the keepalive's `sleep infinity` is.
            let task_user = task
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty());
            let me = machine.me.as_deref().and_then(known_reading_user);
            match (task_user, me) {
                (None, _) => needs.push("cannot tell whose the task is".to_owned()),
                (Some(task_user), _) if is_sid(task_user) => {
                    user_cannot_tell.push("cannot tell whose the task is (a SID)".to_owned())
                }
                (Some(_), None) => user_cannot_tell.push(
                    "cannot tell whether the task runs as this user: the reading user is unknown"
                        .to_owned(),
                ),
                (Some(task_user), Some(me)) if !same_user(task_user, me) => {
                    needs.push(format!(
                        "the task runs as {task_user}, not {me}: rm and install again, approving the UAC as {me}"
                    ));
                }
                _ => {}
            }
            if task.logon_type != "S4U" {
                needs.push(format!(
                    "the task's logon type is {}, not S4U",
                    task.logon_type
                ));
            }
            if task.run_level != "Limited" {
                needs.push(format!(
                    "the task's run level is {}, not Limited",
                    task.run_level
                ));
            }
            if !task.triggers.iter().any(|t| t == "MSFT_TaskBootTrigger") {
                needs.push("the task has no AtStartup trigger".to_owned());
            }
            if task.state != "Running" {
                needs.push(format!("the task is not running (state {})", task.state));
            }
        }
    }
    if running == Some(false) {
        needs.push("no wsl.exe … sleep infinity of this distro is running".to_owned());
    }
    if let Some(n) = wsl_boots.filter(|n| *n >= BOOTS_REPEATED) {
        needs.push(format!(
            "WSL is booting repeatedly ({n} times in {} min)",
            BOOTS_WINDOW.as_secs() / 60
        ));
    }
    if windows_ahead(machine.windows_booted_at, ctx.wsl_booted_at) {
        needs.push(format!(
            "Windows booted more than {} min before this WSL",
            WINDOWS_AHEAD.as_secs() / 60
        ));
    }
    let mut cannot_tell: Vec<String> = [
        (
            running.is_none(),
            "whether wsl.exe sleep infinity is running",
        ),
        (machine.windows_booted_at.is_none(), "when Windows booted"),
        (ctx.wsl_booted_at.is_none(), "when this WSL booted"),
        (wsl_boots.is_none(), "how often WSL booted"),
    ]
    .into_iter()
    .filter(|(unknown, _)| *unknown)
    .map(|(_, what)| what.to_owned())
    .collect();
    cannot_tell.extend(user_cannot_tell);

    // an empty user id is no user id: `null` in `--json` and `-` in the text, like every
    // other thing that cannot be told
    if let Some(task) = &mut machine.task {
        task.user_id = task
            .user_id
            .take()
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty());
    }

    Status {
        distro,
        task: machine.task,
        running,
        session,
        other_tasks: machine.others,
        log,
        windows_booted_at: machine.windows_booted_at,
        wsl_booted_at: ctx.wsl_booted_at,
        wsl_boots,
        weston: crate::fleet_wslg::crashes(&ctx.wslg_log, ctx.clock.now()),
        msrdc_sessions: machine
            .displays
            .and_then(|v| serde_json::from_value(v).ok()),
        needs_person: needs,
        cannot_tell,
    }
}

fn say_status(ctx: &Ctx, s: &Status) {
    let say = |line: String| (ctx.say)(&line);
    let or_dash = |v: Option<String>| v.unwrap_or_else(|| "-".to_owned());
    match &s.task {
        None => say(format!("task: {TASK} is not installed")),
        Some(t) => {
            say(format!(
                "task: {}, logon {}, run level {}",
                printable(&t.state),
                printable(&t.logon_type),
                printable(&t.run_level)
            ));
            let task_user = t
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty());
            say(format!(
                "task user: {}",
                task_user.map_or_else(|| "-".to_owned(), printable)
            ));
            let triggers: Vec<String> = t
                .triggers
                .iter()
                .map(|t| match t.as_str() {
                    "MSFT_TaskBootTrigger" => "AtStartup".to_owned(),
                    other => printable(other),
                })
                .collect();
            say(format!("trigger: {}", triggers.join(", ")));
            say(format!(
                "last run: {}, last result {}",
                or_dash(t.last_run_at.map(local_time)),
                or_dash(t.last_result.map(|r| r.to_string()))
            ));
        }
    }
    let process = match (s.running, s.session) {
        (Some(true), Some(session)) => format!("running in session {session}"),
        // the session number is a Windows secret of the S4U task; the running is not
        (Some(true), None) => "running".to_owned(),
        (Some(false), _) => "not running".to_owned(),
        _ => "-".to_owned(),
    };
    say(format!(
        "wsl.exe sleep infinity for {}: {process}",
        printable(&or_dash(s.distro.clone()))
    ));
    say_others(ctx, &s.other_tasks);
    say(format!(
        "Windows booted: {}",
        or_dash(s.windows_booted_at.map(local_time))
    ));
    say(format!(
        "WSL booted: {}",
        or_dash(s.wsl_booted_at.map(local_time))
    ));
    say(format!(
        "WSL boots in the last {} min: {}",
        BOOTS_WINDOW.as_secs() / 60,
        or_dash(s.wsl_boots.map(|n| n.to_string()))
    ));
    let weston = s.weston.as_ref().map(|w| {
        let total = match &w.last {
            Some(last) => format!("{} times since WSL started, last at {last}", w.total),
            None => "never since WSL started".to_owned(),
        };
        if w.looping {
            format!(
                "crashing over and over, {} times in the last 10 min ({total}); claudecat fleet wsl-keepalive display install mends it",
                w.recent
            )
        } else {
            format!("not crashing over and over ({total})")
        }
    });
    say(format!("WSLg's weston: {}", or_dash(weston)));
    let sessions = s.msrdc_sessions.as_ref().map(|all| {
        let all: Vec<String> = all.iter().map(u32::to_string).collect();
        if all.is_empty() {
            "not running".to_owned()
        } else {
            format!("in session {}", all.join(", "))
        }
    });
    say(format!("WSLg's msrdc.exe: {}", or_dash(sessions)));
    match &s.log {
        None => say("log: -".to_owned()),
        Some(lines) => {
            say("log:".to_owned());
            for line in lines {
                say(format!("  {}", printable(line)));
            }
        }
    }
    for what in &s.needs_person {
        say(format!("needs a person: {}", printable(what)));
    }
    for what in &s.cannot_tell {
        say(format!("cannot tell: {what}"));
    }
}

/// Exit 0 healthy; `NEEDS_PERSON_EXIT` when something needs a person; 1 when it cannot be read.
pub fn status(ctx: &Ctx, json: bool) -> i32 {
    let what = "status";
    if !ctx.wsl {
        return not_wsl(ctx, what);
    }
    let mut status = match machine(ctx.win) {
        Ok(m) => read_status(ctx, m),
        Err(e) => return failed(ctx, what, &e),
    };
    // a status that needs a person gains the AFK line while the supervisor is away;
    // the state is read only then, once -- a status that needs no person never
    // starts cort, and claudecat writes no cort question either way
    if !status.needs_person.is_empty() {
        let suffix = (ctx.read_supervisor)().notice_suffix();
        if !suffix.is_empty() {
            for need in &mut status.needs_person {
                need.push_str(suffix);
            }
        }
    }
    if json {
        (ctx.say)(&crate::fleet_sessions::shown_value(&status).to_string());
    } else {
        say_status(ctx, &status);
    }
    if !status.needs_person.is_empty() {
        NEEDS_PERSON_EXIT
    } else if !status.cannot_tell.is_empty() {
        1
    } else {
        0
    }
}

// ---- this machine ----

/// The Windows of this machine, through WSL's interop.
pub struct Interop;

/// One bounded run of a program of this machine: its stdout when it ended well. Its
/// stdin is null there (`run_bounded`): a Windows program started from a script that
/// itself came in on stdin (`ssh host bash -s`) would otherwise eat the rest of the
/// script, which is nobody's input to read.
fn output(program: &str, args: &[&str], budget: Duration) -> Result<String, String> {
    match run_bounded(program, args, budget) {
        BoundedOutcome::Ran(status, out) if status.success() => Ok(out),
        BoundedOutcome::Ran(status, _) => Err(format!("{program} ended with {status}")),
        BoundedOutcome::NotFound => Err(format!("{program} is not found")),
        BoundedOutcome::Failed => Err(format!(
            "{program} could not be run or did not end in {} s",
            budget.as_secs()
        )),
    }
}

/// `wslpath -u` / `-w` of one path.
fn wslpath(flag: &str, path: &str) -> Result<String, String> {
    let out = output("wslpath", &[flag, path], SMALL_TIMEOUT)?;
    let out = out.trim_end_matches(['\r', '\n']);
    if out.is_empty() {
        return Err("wslpath said nothing".to_owned());
    }
    Ok(out.to_owned())
}

/// Finding `powershell.exe` (reading `/proc/mounts` and statting each candidate on a mounted
/// Windows drive) and running it, within `budget` in all: the search counts against the same
/// budget as the run, so the run gets only what the search left.
fn powershell_discovered(args: Vec<String>, budget: Duration) -> Result<String, String> {
    let began = Instant::now();
    let mounts = fs::read_to_string("/proc/mounts").map_err(|e| format!("/proc/mounts: {e}"))?;
    let program = powershell_in(&mounts, &|p| p.is_file())
        .ok_or("powershell.exe is on none of the mounted Windows drives")?;
    let program = program
        .to_str()
        .ok_or("the path of powershell.exe is not UTF-8")?;
    let left = budget.saturating_sub(began.elapsed());
    if left.is_zero() {
        return Err(format!(
            "powershell.exe did not end within {} s",
            budget.as_secs()
        ));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    output(program, &args, left)
}

impl Windows for Interop {
    fn powershell(&self, args: &[&str], budget: Duration) -> Result<String, String> {
        // the stat of the candidate paths is inside the bound: the discovery and the run
        // together are given `budget`, on a thread (a stat that hangs holds the thread, not
        // the caller past the budget, as in `fleet_wake`'s reader thread)
        let owned: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        within(budget, "powershell.exe", move || {
            powershell_discovered(owned, budget)
        })?
    }

    fn unix_path(&self, windows: &str) -> Result<PathBuf, String> {
        wslpath("-u", windows).map(PathBuf::from)
    }

    fn windows_path(&self, unix: &Path) -> Result<String, String> {
        wslpath("-w", unix.to_str().ok_or("the path is not UTF-8")?)
    }
}

fn this_is_wsl() -> bool {
    Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        || std::env::var_os("WSL_DISTRO_NAME").is_some()
}

fn last_reboots(budget: Duration) -> Result<String, String> {
    output("last", &["-x", "--time-format", "iso", "reboot"], budget)
}

/// PID 1 restarts with the distro, whereas WSL2's kernel may be shared.
/// Keep the wall-clock estimate out of the identity: sleep can shift btime.
pub(crate) fn distro_boot() -> Option<(String, u64)> {
    let kernel = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let pid = fs::read_to_string("/proc/1/stat").ok()?;
    let ticks: u64 = pid
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    let at = distro_started_at()?;
    Some((format!("wsl-{}-{ticks}", kernel.trim()), at))
}

fn distro_started_at() -> Option<u64> {
    // SAFETY: `sysconf` reads a constant of the system; it has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as i64;
    started_at(
        &fs::read_to_string("/proc/stat").ok()?,
        &fs::read_to_string("/proc/1/stat").ok()?,
        hz,
    )
}

pub(crate) fn user_name() -> Option<String> {
    // SAFETY: `geteuid` has no preconditions; `getpwuid` returns null or a record that stays
    // valid until the next such call, and this program makes no other.
    let record = unsafe { libc::getpwuid(libc::geteuid()) };
    if record.is_null() {
        return None;
    }
    // SAFETY: as above; `pw_name` of a record is a C string.
    let name = unsafe { std::ffi::CStr::from_ptr((*record).pw_name) };
    name.to_str().ok().map(str::to_owned)
}

/// What the `--boot` report of this machine is told: `None` where it is no WSL.
pub fn boot_facts() -> Option<BootFacts> {
    (this_is_wsl() && reads_windows_at_boot(&|k| std::env::var(k).ok())).then(|| {
        read_boot_facts(
            &Interop,
            &last_reboots,
            crate::gate::unix_now(),
            distro_started_at(),
        )
    })
}

/// Whether this is a WSL, its distro and user, and Windows: what `fleet_wslg` goes by.
pub(crate) fn with_host<T>(
    f: impl FnOnce(bool, Option<String>, Option<String>, &dyn Windows) -> T,
) -> T {
    let mut said = None;
    with_ctx(|ctx| {
        said = Some(f(ctx.wsl, this_distro(ctx), ctx.user.clone(), ctx.win));
        0
    });
    said.expect("with_ctx calls it once")
}

fn with_ctx(f: impl FnOnce(&Ctx) -> i32) -> i32 {
    let clock = crate::fleet_ensure::SystemClock::starting_at(None);
    f(&Ctx {
        wsl: this_is_wsl(),
        distro_env: std::env::var("WSL_DISTRO_NAME")
            .ok()
            .filter(|d| !d.is_empty()),
        user: user_name(),
        proc_root: PathBuf::from("/proc"),
        // SAFETY: `geteuid` has no preconditions.
        uid: unsafe { libc::geteuid() },
        win: &Interop,
        wslg_log: PathBuf::from(crate::fleet_wslg::LOG),
        clock: &clock,
        reboots: &last_reboots,
        wsl_booted_at: distro_started_at(),
        say: &|line| println!("{line}"),
        warn: &|line| eprintln!("{line}"),
        // read on demand only: building this closure starts nothing -- only `install`
        // without `--print`, and a `status` that needs a person, call it, so `rm`,
        // `install --print` and a status that needs no person never run cort at all
        read_supervisor: &|| crate::fleet_afk::read_at(crate::gate::unix_now()),
    })
}

pub fn cmd_install(distro: Option<String>, print: bool) -> i32 {
    with_ctx(|ctx| install(ctx, distro.as_deref(), print))
}

pub fn cmd_status(json: bool) -> i32 {
    with_ctx(|ctx| status(ctx, json))
}

pub fn cmd_rm(print: bool) -> i32 {
    with_ctx(|ctx| rm(ctx, print))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    const NOW: u64 = 1_796_900_000;
    const PROFILE: &str = r"C:\Users\Some One";

    struct FakeClock(Cell<u64>);

    impl Clock for FakeClock {
        fn now(&self) -> u64 {
            self.0.get()
        }
        fn sleep(&self, d: Duration) {
            self.0.set(self.0.get() + d.as_secs().max(1));
        }
    }

    /// Windows as scripted: replies to the queries in order, and what the elevation leaves.
    struct FakeWindows {
        profile_dir: PathBuf,
        /// Every command line asked of PowerShell.
        calls: RefCell<Vec<Vec<String>>>,
        replies: RefCell<VecDeque<Result<String, String>>>,
        /// What the elevated script writes as its result; `None`: it writes nothing.
        elevated: RefCell<Option<String>>,
        /// The elevation itself fails (the prompt was refused).
        refused: Cell<bool>,
        /// The Windows path of `/`: where `this_distro` looks when the environment says nothing.
        root: RefCell<Result<String, String>>,
    }

    impl Windows for FakeWindows {
        fn powershell(&self, args: &[&str], _budget: Duration) -> Result<String, String> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|a| (*a).to_owned()).collect());
            if args.last().is_some_and(|a| a.starts_with("Start-Process")) {
                if self.refused.get() {
                    return Err("powershell exited with 1".to_owned());
                }
                if let Some(result) = self.elevated.borrow().as_ref() {
                    fs::write(self.profile_dir.join(DIR).join(RESULT_FILE), result).unwrap();
                }
                return Ok(String::new());
            }
            self.replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err("no reply".to_owned()))
        }

        fn unix_path(&self, windows: &str) -> Result<PathBuf, String> {
            assert_eq!(windows, PROFILE);
            Ok(self.profile_dir.clone())
        }

        fn windows_path(&self, unix: &Path) -> Result<String, String> {
            if unix == Path::new("/") {
                return self.root.borrow().clone();
            }
            let rest = unix.strip_prefix(&self.profile_dir).unwrap();
            Ok(format!(
                "{PROFILE}\\{}",
                rest.to_string_lossy().replace('/', "\\")
            ))
        }
    }

    struct H {
        tmp: tempfile::TempDir,
        win: FakeWindows,
        clock: FakeClock,
        wsl: Cell<bool>,
        distro_env: RefCell<Option<String>>,
        /// The `/proc` the run reads, and the uid it reads as.
        proc: RefCell<PathBuf>,
        uid: Cell<u32>,
        reboots: RefCell<Result<String, String>>,
        booted: Cell<Option<u64>>,
        said: RefCell<Vec<String>>,
        warned: RefCell<Vec<String>>,
        /// The supervisor state a run is given; present unless a test says otherwise.
        supervisor: RefCell<crate::fleet_afk::Supervisor>,
        /// How often the run read that state through `Ctx::read_supervisor`.
        supervisor_reads: Cell<usize>,
    }

    impl H {
        fn new() -> H {
            let tmp = tempfile::tempdir().unwrap();
            let proc = tmp.path().join("proc");
            linux_keepalive(&proc);
            let win = FakeWindows {
                profile_dir: tmp.path().to_path_buf(),
                calls: RefCell::default(),
                replies: RefCell::default(),
                elevated: RefCell::new(Some(r#"{"ok":true,"removed":[],"error":null}"#.to_owned())),
                refused: Cell::new(false),
                root: RefCell::new(Ok(r"\\wsl.localhost\Ubuntu\".to_owned())),
            };
            H {
                uid: Cell::new(fs::metadata(tmp.path()).unwrap().uid()),
                proc: RefCell::new(proc),
                tmp,
                win,
                clock: FakeClock(Cell::new(NOW)),
                wsl: Cell::new(true),
                distro_env: RefCell::new(Some("Ubuntu".to_owned())),
                reboots: RefCell::new(Ok(reboot_lines(&[NOW - 3600]))),
                booted: Cell::new(Some(NOW - 3600)),
                said: RefCell::default(),
                warned: RefCell::default(),
                supervisor: RefCell::new(crate::fleet_afk::Supervisor::Present),
                supervisor_reads: Cell::new(0),
            }
        }

        /// The keepalive's `sleep infinity` is gone from the Linux side.
        fn no_keepalive(&self) {
            fs::remove_dir_all(self.tmp.path().join("proc").join(SLEEP_PID.to_string())).unwrap();
        }

        /// The `/proc` the run reads is not there at all.
        fn unreadable_proc(&self) {
            *self.proc.borrow_mut() = self.tmp.path().join("no-proc");
        }

        fn run(&self, f: impl Fn(&Ctx) -> i32) -> i32 {
            let ctx = Ctx {
                wsl: self.wsl.get(),
                distro_env: self.distro_env.borrow().clone(),
                user: Some("me".to_owned()),
                proc_root: self.proc.borrow().clone(),
                uid: self.uid.get(),
                win: &self.win,
                wslg_log: self.tmp.path().join("wslg.log"),
                clock: &self.clock,
                reboots: &|_budget: Duration| self.reboots.borrow().clone(),
                wsl_booted_at: self.booted.get(),
                say: &|l| self.said.borrow_mut().push(l.to_owned()),
                warn: &|l| self.warned.borrow_mut().push(l.to_owned()),
                read_supervisor: &|| {
                    self.supervisor_reads.set(self.supervisor_reads.get() + 1);
                    self.supervisor.borrow().clone()
                },
            };
            f(&ctx)
        }

        fn reply(&self, v: &Value) {
            self.win.replies.borrow_mut().push_back(Ok(v.to_string()));
        }

        fn said(&self) -> String {
            self.said.borrow().join("\n")
        }

        fn warned(&self) -> String {
            self.warned.borrow().join("\n")
        }

        fn dir(&self) -> PathBuf {
            self.tmp.path().join(DIR)
        }

        fn elevations(&self) -> Vec<Vec<String>> {
            self.win
                .calls
                .borrow()
                .iter()
                .filter(|c| c.last().is_some_and(|a| a.starts_with("Start-Process")))
                .cloned()
                .collect()
        }
    }

    /// `YYYY-MM-DDTHH:MM:SS+08:00` of an epoch second.
    fn iso8(secs: u64) -> String {
        let utc = crate::fleet::rfc3339_utc(secs + 8 * 3600);
        format!("{}+08:00", utc.strip_suffix('Z').unwrap())
    }

    fn reboot_lines(at: &[u64]) -> String {
        let mut text: String = at
            .iter()
            .map(|t| {
                format!(
                    "reboot   system boot  6.18.0-micros {}   still running\n",
                    iso8(*t)
                )
            })
            .collect();
        text.push_str("\nwtmp begins 2026-12-10T00:32:03+08:00\n");
        text
    }

    fn machine() -> Value {
        json!({
            "profile": PROFILE,
            "me": "EXAMPLE\\me",
            "windows_booted_at": NOW - 3700,
            "task": {"state": "Running", "user_id": "EXAMPLE\\me", "logon_type": "S4U", "run_level": "Limited",
                     "triggers": ["MSFT_TaskBootTrigger"], "last_run_at": NOW - 3600,
                     "last_result": 267009},
            "others": [{"name": "\\WSLup", "state": "Ready", "logon_type": "Interactive"}],
            "processes": [{"session": 0,
                "command": r#""C:\Windows\System32\wsl.exe" -d Ubuntu -u me -e sleep infinity"#}],
        })
    }

    /// One `/proc/<pid>` of a fake tree: `comm`, `stat` (of which the parent is read) and
    /// `cmdline`, each argument ended by a NUL as the kernel writes them.
    fn linux_proc(root: &Path, pid: u32, comm: &str, ppid: u32, cmdline: &str) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        fs::write(
            dir.join("stat"),
            format!("{pid} ({comm}) S {ppid} 0 0 0 -1\n"),
        )
        .unwrap();
        fs::write(dir.join("cmdline"), format!("{cmdline}\0")).unwrap();
    }

    /// The `sleep` of the fake keepalive tree, by its pid.
    const SLEEP_PID: u32 = 62;

    /// The Linux side as the keepalive leaves it: `SessionLeader` ← `Relay(<pid>)` ← `sleep
    /// infinity` of this user, the shape WSL gives a command a Windows-side `wsl.exe -e` started.
    fn linux_keepalive(root: &Path) {
        linux_proc(root, 60, "SessionLeader", 2, "SessionLeader");
        linux_proc(root, 61, "Relay(60)", 60, "Relay");
        linux_proc(root, SLEEP_PID, "sleep", 61, "sleep\0infinity");
    }

    /// A three-level chain `grand` ← `parent` ← `sleep infinity`, all of this user.
    fn linux_chain(root: &Path, grand: &str, parent: &str) {
        linux_proc(root, 80, grand, 2, grand);
        linux_proc(root, 81, parent, 80, parent);
        linux_proc(root, 82, "sleep", 81, "sleep\0infinity");
    }

    // ---- the scripts, as text ----

    #[test]
    fn the_loop_script_holds_one_wsl_with_only_space_free_arguments_and_trims_its_log() {
        let s = loop_script("Ubuntu-24.04", "some_one").unwrap();
        assert!(s.contains("$distro = 'Ubuntu-24.04'\n"), "{s}");
        assert!(s.contains("$user = 'some_one'\n"), "{s}");
        assert!(
            s.contains(
                "& \"$env:SystemRoot\\System32\\wsl.exe\" -d $distro -u $user -e sleep infinity\n"
            ),
            "{s}"
        );
        assert_eq!(s.matches("wsl.exe\" ").count(), 1, "{s}");
        assert!(s.contains("while ($true) {"), "{s}");
        assert!(s.contains("Start-Sleep -Seconds 10"), "{s}");
        assert!(s.contains("wsl.exe ended rc=$LASTEXITCODE"), "{s}");
        // trimmed at each start: the one trim, in a function, called before the loop
        let trim = s.find("-Tail 1000").unwrap();
        assert!(trim < s.find("while ($true)").unwrap(), "{s}");
        assert_eq!(s.matches("function Trim-Log {").count(), 1, "{s}");
        assert_eq!(s.matches("-Tail 1000").count(), 1, "{s}");
        assert!(s.contains("\nTrim-Log\n$round = 0\nwhile ($true) {"), "{s}");
        // and again while running, every LOG_TRIM_EVERY rounds, so a wsl.exe failing every
        // 10 s cannot grow the log until the next restart; the number comes from the Rust
        // constant, never written straight into the script text
        assert!(!s.contains("@TRIM_EVERY@"), "{s}");
        assert!(!s.contains("@KEEP@"), "{s}");
        let every = format!("if ($round % {LOG_TRIM_EVERY} -eq 0) {{ Trim-Log }}");
        assert!(s.contains(&every), "{s}");
        let in_loop = s.find(&every).unwrap();
        assert!(in_loop > s.find("while ($true)").unwrap(), "{s}");
        assert!(
            in_loop > s.find("wsl.exe ended rc=$LASTEXITCODE").unwrap(),
            "{s}"
        );
        assert!(s.contains("$round += 1"), "{s}");
        assert!(
            s.contains("Join-Path $PSScriptRoot 'wsl-keepalive.log'"),
            "{s}"
        );
        // it stays a file because it runs non-elevated as the user: changing it gains nothing
        assert!(s.contains("runs it non-elevated as the user"), "{s}");
        assert!(
            s.is_ascii(),
            "PowerShell 5 reads a file without BOM as ANSI"
        );
    }

    #[test]
    fn a_distro_or_user_that_is_no_plain_word_is_never_written_into_a_script() {
        for bad in [
            "",
            "a b",
            "x';calc;'",
            "a\"b",
            "$(x)",
            "a\nb",
            "-u",
            "中",
            "a\\b",
        ] {
            assert!(loop_script(bad, "me").is_err(), "distro {bad:?}");
            assert!(loop_script("Ubuntu", bad).is_err(), "user {bad:?}");
        }
    }

    #[test]
    fn the_register_script_registers_the_task_as_measured() {
        let s = register_script(PROFILE).unwrap();
        for part in [
            "$name = 'claudecat-wsl-keepalive'\n",
            "New-ScheduledTaskPrincipal -UserId \"$env:USERDOMAIN\\$env:USERNAME\" -LogonType S4U -RunLevel Limited",
            "New-ScheduledTaskTrigger -AtStartup",
            "-AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0 -MultipleInstances IgnoreNew -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -StartWhenAvailable",
            "-Execute 'powershell.exe'",
            "-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File \"{0}\"",
            // the loop and result files by absolute path, from %USERPROFILE% at generation time
            &format!("$result = '{PROFILE}\\claudecat\\wsl-keepalive-result.json'\n"),
            &format!("$loop = '{PROFILE}\\claudecat\\wsl-keepalive.ps1'\n"),
            "Register-ScheduledTask -TaskName $name",
            "-Force",
            "Start-ScheduledTask -TaskName $name",
        ] {
            assert!(s.contains(part), "missing {part}\n{s}");
        }
        // never found by $PSScriptRoot: the copy in the profile dir is not what runs
        assert!(!s.contains("$PSScriptRoot"), "{s}");
        assert!(s.contains("passed as -EncodedCommand"), "{s}");
        let lower = s.to_lowercase();
        for never in ["-password", "get-credential", "securestring"] {
            assert!(!lower.contains(never), "{never}\n{s}");
        }
        // the probe task is unregistered when present (its one place in this script, by its
        // exact name), under the same ObjectNotFound guard as `rm`'s lookup: absent is
        // silent, and the cleanup can never fail the registration
        assert!(
            s.contains(&format!(
                "Get-ScheduledTask -TaskName '{PROBE_TASK}' -TaskPath '\\' -ErrorAction Stop"
            )),
            "{s}"
        );
        assert!(
            s.contains(&format!(
                "Unregister-ScheduledTask -TaskName '{PROBE_TASK}' -TaskPath '\\' -Confirm:$false"
            )),
            "{s}"
        );
        assert_eq!(s.matches("Unregister-ScheduledTask").count(), 1, "{s}");
        assert!(
            s.contains("$_.CategoryInfo.Category -eq 'ObjectNotFound'"),
            "{s}"
        );
        let cleanup = s.find(&format!("'{PROBE_TASK}'")).unwrap();
        assert!(
            cleanup > s.find("Start-ScheduledTask -TaskName $name").unwrap(),
            "the probe is cleaned up after the registration, in its own try:\n{s}"
        );
        // the window stays until the person presses Enter, after the result is written
        let last = s.trim_end().lines().last().unwrap();
        assert!(last.starts_with("Read-Host"), "{s}");
        assert!(s.is_ascii());
    }

    #[test]
    fn the_unregister_script_removes_only_the_two_tasks_of_claudecat() {
        let s = unregister_script(PROFILE).unwrap();
        assert!(
            s.contains(&format!(
                "$result = '{PROFILE}\\claudecat\\wsl-keepalive-result.json'\n"
            )),
            "{s}"
        );
        assert!(!s.contains("$PSScriptRoot"), "{s}");
        assert!(
            s.contains("@('claudecat-wsl-keepalive', 'claudecat-wsl-keepalive-probe')"),
            "{s}"
        );
        assert_eq!(s.matches("Unregister-ScheduledTask").count(), 1, "{s}");
        assert!(
            s.contains("Unregister-ScheduledTask -TaskName $name -TaskPath '\\' -Confirm:$false"),
            "{s}"
        );
        assert!(!s.contains('*'), "{s}");
        assert!(s
            .trim_end()
            .lines()
            .last()
            .unwrap()
            .starts_with("Read-Host"));
        assert!(s.is_ascii());
    }

    #[test]
    fn a_profile_that_cannot_be_a_single_quoted_literal_is_never_written_into_a_script() {
        for bad in [
            r"C:\Users\O'Neil",
            "C:\\a\u{2019};calc",
            "C:\\a\u{201c}b",
            "C:\\a\nb",
            "C:\\a\u{1}b",
        ] {
            assert!(register_script(bad).is_err(), "{bad:?}");
            assert!(unregister_script(bad).is_err(), "{bad:?}");
        }
        // `$` and a backtick are literal inside a PowerShell single-quoted string: allowed here
        // (the POSIX-shell quoting of the elevation line is tested separately)
        assert!(register_script(r"C:\Users\a$b`c").is_ok());
    }

    #[test]
    fn the_elevation_command_passes_the_script_as_encoded_command_not_a_file() {
        // UTF-16LE "A" is [0x41, 0x00], whose base64 is "QQA="
        assert_eq!(base64_encode(&[]), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(
            elevation_command("A").unwrap(),
            "Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-EncodedCommand','QQA='"
        );
        let script = register_script(PROFILE).unwrap();
        let command = elevation_command(&script).unwrap();
        assert!(!command.contains("-File"), "{command}");
        assert!(command.contains("'-EncodedCommand','"), "{command}");
        // well under Windows' 32767-character command line limit
        assert!(command.len() < 32767, "{}", command.len());
        assert!(command.len() < 8192, "{}", command.len());
        // a script that would not fit is refused, not truncated
        assert!(elevation_command(&"x".repeat(20000)).is_err());
        // the longest that is accepted leaves Windows room for what wraps it
        let (mut fits, mut too_long) = (1usize, 20000usize);
        while fits + 1 < too_long {
            let mid = (fits + too_long) / 2;
            if elevation_command(&"x".repeat(mid)).is_ok() {
                fits = mid;
            } else {
                too_long = mid;
            }
        }
        let longest = elevation_command(&"x".repeat(fits)).unwrap();
        assert!(longest.chars().count() <= COMMAND_LINE_ROOM);
        assert!(
            longest.chars().count() + 1024 <= 32767,
            "{}",
            longest.chars().count()
        );
        // a double quote would end the `-File "…"` of the task's action
        assert!(register_script(r#"C:\Users\a"b"#).is_err());
    }

    #[test]
    fn the_printed_elevation_line_is_safe_to_paste_into_bash() {
        // a path with `$` and a backtick: inside the shell single quotes nothing expands
        assert_eq!(shell_single_quoted("a$b`c`d'e"), r"'a$b`c`d'\''e'");
        let command = elevation_command(&register_script(r"C:\Users\a$b`c").unwrap()).unwrap();
        let line = elevation_line(&command);
        assert!(
            line.starts_with(
                "powershell.exe -NoProfile -Command 'Start-Process powershell -Verb RunAs"
            ),
            "{line}"
        );
        assert!(line.ends_with('\''), "{line}");
        assert!(!line.contains("-Command \""), "{line}");
        // the `'`s of the command itself are escaped for the shell as '\'' between the quotes
        assert!(line.contains(r"'\''"), "{line}");
    }

    #[test]
    fn a_missing_boot_time_does_not_throw_away_the_whole_answer() {
        for query in [QUERY_BOOT, QUERY_MACHINE] {
            assert!(
                query.contains(
                    "$os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue; $booted = $null; if ($os -and $os.LastBootUpTime) { $booted = ([DateTimeOffset]$os.LastBootUpTime).ToUnixTimeSeconds() }"
                ),
                "{query}"
            );
            assert!(
                !query.contains("([DateTimeOffset](Get-CimInstance"),
                "{query}"
            );
            assert!(query.contains("windows_booted_at = $booted"), "{query}");
        }
    }

    #[test]
    fn a_task_lookup_error_other_than_not_found_is_not_silenced_into_absence() {
        // only a confirmed not-found (`CategoryInfo.Category` `ObjectNotFound`) may read
        // as "not there": every other error of the lookup fails the query/script instead
        // of being swallowed by `SilentlyContinue`
        for body in [QUERY_MACHINE, UNREGISTER_SCRIPT, REGISTER_SCRIPT] {
            assert!(
                body.contains("$_.CategoryInfo.Category -eq 'ObjectNotFound'"),
                "{body}"
            );
            assert!(
                !body.contains("Get-ScheduledTask -TaskName $name -TaskPath '\\' -ErrorAction SilentlyContinue")
                    && !body.contains("Get-ScheduledTask -TaskName '@TASK@' -TaskPath '\\' -ErrorAction SilentlyContinue"),
                "{body}"
            );
            assert!(
                body.contains("-ErrorAction Stop } catch { if ($_.CategoryInfo.Category -eq 'ObjectNotFound')"),
                "{body}"
            );
        }
    }

    #[test]
    fn work_past_its_budget_is_given_up_on_in_time() {
        let began = Instant::now();
        let slow = within(Duration::from_millis(50), "the work", || {
            std::thread::sleep(Duration::from_secs(2));
            "done".to_owned()
        });
        assert_eq!(slow, Err("the work did not end within 0 s".to_owned()));
        assert!(
            began.elapsed() < Duration::from_secs(1),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(
            within(Duration::from_secs(5), "the work", || "done".to_owned()),
            Ok("done".to_owned())
        );
    }

    // ---- what is read of the Linux side ----

    #[test]
    fn boots_are_counted_over_ten_minutes_and_unknown_is_not_zero() {
        let old = NOW - 3600;
        let some = reboot_lines(&[NOW - 30, NOW - 90, NOW - 600, NOW - 601, old]);
        assert_eq!(count_boots(&some, NOW, Some(NOW - 30)), Some(3));
        assert_eq!(count_boots(&reboot_lines(&[old]), NOW, Some(old)), Some(0));
        // started inside the window and no record of it: records are not written here
        assert_eq!(
            count_boots(&reboot_lines(&[old]), NOW, Some(NOW - 30)),
            None
        );
        assert_eq!(
            count_boots("reboot system boot whenever\n", NOW, None),
            None
        );
        let west = "reboot   system boot  x 2026-12-10T00:00:00-02:30   still running\n";
        let at = crate::fleet_view::parse_rfc3339_utc("2026-12-10T02:30:00Z").unwrap();
        assert_eq!(count_boots(west, at + 600, None), Some(1));
        assert_eq!(count_boots(west, at + 601, None), Some(0));
    }

    #[test]
    fn the_distro_started_when_its_pid_one_did_by_the_kernels_own_ticks_a_second() {
        let stat = "cpu 1 2\nbtime 1000\n";
        // the name may hold spaces and parentheses: the fields are counted after the last one
        let pid = "1 (sys) temd) S 0 1 1 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 700 9 9";
        assert_eq!(started_at(stat, pid, 100), Some(1007));
        // the ticks a second are the kernel's own, not always 100
        assert_eq!(started_at(stat, pid, 250), Some(1002));
        // one that is not positive tells nothing: no answer, not a guess
        assert_eq!(started_at(stat, pid, 0), None);
        assert_eq!(started_at(stat, pid, -1), None);
        assert_eq!(started_at("cpu 1\n", pid, 100), None);
        assert_eq!(started_at(stat, "1 (x) S", 100), None);
    }

    #[test]
    fn powershell_is_found_on_the_windows_drive_wherever_it_is_mounted() {
        let mounts = "drivers /usr/lib/wsl/drivers 9p ro 0 0\n\
                      D:\\134 /mnt/d 9p rw 0 0\n\
                      /dev/sdc / ext4 rw 0 0\n\
                      C:\\134 /win\\040c 9p rw 0 0\n";
        let want = Path::new("/win c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe");
        assert_eq!(
            powershell_in(mounts, &|p| p == want),
            Some(want.to_path_buf())
        );
        assert_eq!(powershell_in(mounts, &|_| false), None);
        // only a Windows drive is looked at
        assert_eq!(powershell_in("/dev/sdc / ext4 rw 0 0\n", &|_| true), None);
    }

    #[test]
    fn the_keepalive_sleep_is_told_by_its_argv_its_parents_and_its_user() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("proc");
        fs::create_dir_all(&root).unwrap();
        let uid = fs::metadata(&root).unwrap().uid();
        linux_keepalive(&root);
        assert_eq!(keepalive_sleeps(&root, uid), Some(true));
        // /proc was read and no such process is in it: it does not run, it is not unknown
        fs::remove_dir_all(root.join(SLEEP_PID.to_string())).unwrap();
        assert_eq!(keepalive_sleeps(&root, uid), Some(false));
        // /proc itself cannot be read
        assert_eq!(keepalive_sleeps(&t.path().join("not-there"), uid), None);

        // a sleep infinity under tmux or a shell has other parents: it is not the keepalive's
        linux_proc(&root, 70, "tmux", 1, "tmux");
        linux_proc(&root, 71, "zsh", 70, "zsh");
        linux_proc(&root, SLEEP_PID, "sleep", 71, "sleep\0infinity");
        assert_eq!(keepalive_sleeps(&root, uid), Some(false));

        // the parent must be WSL's Relay(<pid>) and the grandparent its SessionLeader
        let shapes = |root: PathBuf| {
            fs::create_dir_all(&root).unwrap();
            let uid = fs::metadata(&root).unwrap().uid();
            (root, uid)
        };
        let (root, uid) = shapes(t.path().join("s1"));
        linux_chain(&root, "SessionLeader", "Relay(80)");
        assert_eq!(keepalive_sleeps(&root, uid), Some(true), "{root:?}");
        for (i, (grand, parent)) in [
            ("SessionLeader", "Relay"),
            ("SessionLeader", "relay(80)"),
            ("SessionLeader", "Relay(80"),
            ("systemd", "Relay(80)"),
        ]
        .into_iter()
        .enumerate()
        {
            let (root, uid) = shapes(t.path().join(format!("p{i}")));
            linux_chain(&root, grand, parent);
            assert_eq!(
                keepalive_sleeps(&root, uid),
                Some(false),
                "{grand} <- {parent}"
            );
        }

        // the argv must be exactly `sleep infinity`
        for (i, argv) in [
            "sleep\0infinity\0extra",
            "sleep\u{0}60",
            "sleep",
            "my sleep\0infinity",
        ]
        .into_iter()
        .enumerate()
        {
            let (root, uid) = shapes(t.path().join(format!("a{i}")));
            linux_chain(&root, "SessionLeader", "Relay(80)");
            fs::write(root.join("82").join("cmdline"), format!("{argv}\0")).unwrap();
            assert_eq!(keepalive_sleeps(&root, uid), Some(false), "{argv:?}");
        }

        // another user's is not this one's
        let (root, _) = shapes(t.path().join("u"));
        linux_keepalive(&root);
        assert_eq!(keepalive_sleeps(&root, uid + 1), Some(false));
    }

    // ---- the boot report's lines ----

    #[test]
    fn the_boot_lines_say_when_wsl_restarts_or_came_late() {
        let facts = |windows, boots| BootFacts {
            windows_booted_at: windows,
            wsl_boots: boots,
        };
        let quiet = facts(Some(NOW - 600), Some(2)).lines(Some(NOW));
        assert_eq!(
            quiet,
            [
                format!("Windows 開機時間：{}", local_time(NOW - 600)),
                "WSL 近 10 分鐘開機次數：2".to_owned()
            ]
        );
        let often = facts(Some(NOW), Some(3)).lines(Some(NOW));
        assert_eq!(often.len(), 3, "{often:?}");
        assert!(often[2].contains("10 分鐘內開機 3 次"), "{often:?}");
        let late = facts(Some(NOW - 601), Some(1)).lines(Some(NOW));
        assert_eq!(late.len(), 3, "{late:?}");
        assert!(late[2].contains("Windows 比這個 WSL 早開機"), "{late:?}");
        assert_eq!(
            facts(None, None).lines(Some(NOW)),
            [
                "Windows 開機時間：unknown",
                "WSL 近 10 分鐘開機次數：unknown"
            ]
        );
        assert_eq!(facts(Some(NOW - 9999), None).lines(None).len(), 2);
    }

    #[test]
    fn the_boot_reading_is_unknown_where_windows_does_not_answer() {
        let h = H::new();
        h.reply(&json!({"windows_booted_at": NOW - 5}));
        let last = |_budget: Duration| Ok(reboot_lines(&[NOW - 30]));
        let read = read_boot_facts(&h.win, &last, NOW, Some(NOW - 30));
        assert_eq!(read.windows_booted_at, Some(NOW - 5));
        assert_eq!(read.wsl_boots, Some(1));
        let gone = |_budget: Duration| Err("no last".to_owned());
        let read = read_boot_facts(&h.win, &gone, NOW, Some(NOW));
        assert_eq!(
            read,
            BootFacts {
                windows_booted_at: None,
                wsl_boots: None
            }
        );
    }

    /// Windows that answers slowly, ignoring its budget as a hanging stat would.
    struct SlowWindows;
    impl Windows for SlowWindows {
        fn powershell(&self, _args: &[&str], _budget: Duration) -> Result<String, String> {
            std::thread::sleep(Duration::from_millis(120));
            Ok(json!({"windows_booted_at": NOW - 5}).to_string())
        }
        fn unix_path(&self, _windows: &str) -> Result<PathBuf, String> {
            unreachable!()
        }
        fn windows_path(&self, _unix: &Path) -> Result<String, String> {
            unreachable!()
        }
    }

    #[test]
    fn the_boot_readings_share_one_total_budget() {
        // the Windows reading used the whole budget: `last` is not started at all
        let seen: RefCell<Option<Duration>> = RefCell::new(None);
        let last = |budget: Duration| {
            *seen.borrow_mut() = Some(budget);
            Ok(reboot_lines(&[NOW - 30]))
        };
        let read = read_boot_facts_within(
            &SlowWindows,
            &last,
            NOW,
            Some(NOW - 30),
            Duration::from_millis(50),
        );
        assert_eq!(read.wsl_boots, None);
        assert_eq!(*seen.borrow(), None, "no time left, so no second reading");
        // with time to spare, `last` gets only what the Windows reading left of the same budget
        let read = read_boot_facts_within(
            &SlowWindows,
            &last,
            NOW,
            Some(NOW - 30),
            Duration::from_secs(30),
        );
        assert_eq!(read.wsl_boots, Some(1));
        let left = seen.borrow().expect("last was read");
        assert!(
            left < Duration::from_secs(30) && left > Duration::from_secs(29),
            "{left:?}"
        );
    }

    #[test]
    fn the_sleep_reading_takes_the_active_schemes_ac_values_by_guid() {
        let h = H::new();
        h.reply(&json!({"sleep_secs": 900, "hibernate_secs": 0, "unattended_sleep_secs": 120}));
        let read = read_sleep_within(&h.win, Duration::from_secs(5));
        assert_eq!(
            read,
            Some(SleepTimeouts {
                sleep_secs: Some(900),
                hibernate_secs: Some(0),
                unattended_sleep_secs: Some(120),
            })
        );
        let calls = h.win.calls.borrow();
        let script = calls[0].last().unwrap();
        // by GUID and the active scheme: never a translated word of `powercfg`, never DC
        assert!(
            script.contains("29f6c1db-86da-48c5-9fdb-f2b67b1f44da"),
            "{script}"
        );
        assert!(
            script.contains("9d7815a6-7ee4-497e-8888-515a05f02364"),
            "{script}"
        );
        assert!(
            script.contains("7bc4a2f9-d8fc-4469-b07b-33eb785aaca0"),
            "{script}"
        );
        assert!(script.contains("ActivePowerScheme"), "{script}");
        assert!(script.contains("Win32_PowerSettingDataIndex"), "{script}");
        assert!(script.contains(r"}\AC\{"), "{script}");
        assert!(!script.contains("powercfg"), "{script}");
        assert!(!script.contains(r"}\DC\{"), "{script}");
    }

    #[test]
    fn the_sleep_reading_keeps_each_value_separate_where_one_cannot_be_told() {
        let h = H::new();
        // only hibernate set: sleep unknown is `None`, never 0
        h.reply(&json!({"sleep_secs": null, "hibernate_secs": 1800}));
        assert_eq!(
            read_sleep_within(&h.win, Duration::from_secs(5)),
            Some(SleepTimeouts {
                sleep_secs: None,
                hibernate_secs: Some(1800),
                unattended_sleep_secs: None,
            })
        );
        // 0/0: never sleeps, never hibernates -- both read, both zero
        h.reply(&json!({"sleep_secs": 0, "hibernate_secs": 0}));
        assert_eq!(
            read_sleep_within(&h.win, Duration::from_secs(5)),
            Some(SleepTimeouts {
                sleep_secs: Some(0),
                hibernate_secs: Some(0),
                unattended_sleep_secs: None,
            })
        );
        // no scheme / no rows: both unknown, and the reading itself still answers
        h.reply(&json!({"sleep_secs": null, "hibernate_secs": null}));
        assert_eq!(
            read_sleep_within(&h.win, Duration::from_secs(5)),
            Some(SleepTimeouts {
                sleep_secs: None,
                hibernate_secs: None,
                unattended_sleep_secs: None,
            })
        );
    }

    #[test]
    fn a_windows_program_gets_a_null_stdin_so_it_cannot_eat_a_script_fed_on_stdin() {
        // the fake program copies whatever is on its stdin to a file: with a null
        // stdin that is nothing, and the run answers at once instead of reading on --
        // as it would eat the rest of a script fed to the caller on stdin. This is the
        // path every Windows program here takes (`output` -> `run_bounded`).
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("powershell.exe");
        let eaten = dir.path().join("stdin.txt");
        // Written by a child process, never by this one: see `fleet_tmux::write_program`
        // (`Text file busy` when a parallel test forks a writer).
        crate::fleet_tmux::write_program(
            &program,
            &format!("#!/bin/sh\ncat > {}\necho answered\n", eaten.display()),
        );
        let out = output(program.to_str().unwrap(), &[], Duration::from_secs(10)).unwrap();
        assert_eq!(out, "answered\n", "{out:?}");
        assert_eq!(std::fs::read_to_string(&eaten).unwrap(), "");
    }

    #[test]
    fn a_localised_or_garbled_answer_is_not_known_never_zero() {
        let h = H::new();
        h.win
            .replies
            .borrow_mut()
            .push_back(Ok("睡眠與休眠逾時設定".to_owned()));
        assert_eq!(read_sleep_within(&h.win, Duration::from_secs(5)), None);
        h.win
            .replies
            .borrow_mut()
            .push_back(Ok(r#"{"sleep_secs":"900"}"#.to_owned()));
        assert_eq!(read_sleep_within(&h.win, Duration::from_secs(5)), None);
        h.win
            .replies
            .borrow_mut()
            .push_back(Err("powershell.exe did not end within 5 s".to_owned()));
        assert_eq!(read_sleep_within(&h.win, Duration::from_secs(5)), None);
    }

    #[test]
    fn the_sleep_query_holds_no_double_quote() {
        // as `QUERY_MACHINE`: it goes as one argument of `-Command`, and a `"` in it is
        // what interop mangles on the way to PowerShell
        assert!(!QUERY_SLEEP.contains('"'), "{QUERY_SLEEP}");
    }

    #[test]
    fn a_sleep_reading_with_no_time_is_not_started() {
        let h = H::new();
        assert_eq!(read_sleep_within(&h.win, Duration::ZERO), None);
        assert!(
            h.win.calls.borrow().is_empty(),
            "no budget, no PowerShell start"
        );
    }

    #[test]
    fn a_run_of_the_tests_never_reads_windows_at_boot() {
        assert!(!reads_windows_at_boot(
            &|k| (k == "CLAUDECAT_TEST_SEAMS").then(|| "1".to_owned())
        ));
        assert!(reads_windows_at_boot(&|_| None));
    }

    // ---- the subcommands ----

    #[test]
    fn a_machine_that_is_no_wsl_is_told_so_with_exit_2() {
        let h = H::new();
        h.wsl.set(false);
        assert_eq!(h.run(|c| install(c, None, false)), 2);
        assert_eq!(h.run(|c| install(c, None, true)), 2);
        assert_eq!(h.run(|c| status(c, false)), 2);
        assert_eq!(h.run(|c| rm(c, false)), 2);
        assert_eq!(h.warned.borrow().len(), 4);
        assert!(h.warned().contains("not a WSL"), "{}", h.warned());
        assert!(h.win.calls.borrow().is_empty());
    }

    #[test]
    fn install_print_shows_both_scripts_and_the_elevation_and_writes_and_starts_nothing() {
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, true)), 0, "{}", h.warned());
        let said = h.said();
        assert!(
            said.contains(&loop_script("Ubuntu", "me").unwrap()),
            "{said}"
        );
        assert!(said.contains(&register_script(PROFILE).unwrap()), "{said}");
        assert!(
            said.contains(r"claudecat\wsl-keepalive-register.ps1"),
            "{said}"
        );
        assert!(said.contains("-Verb RunAs"), "{said}");
        // the exact command, and the line single-quoted for a POSIX shell
        let command = elevation_command(&register_script(PROFILE).unwrap()).unwrap();
        assert!(said.contains(&elevation_line(&command)), "{said}");
        assert!(!h.dir().exists());
        assert!(h.elevations().is_empty());
    }

    #[test]
    fn install_is_refused_while_afk_or_unknown_and_runs_while_present() {
        // AFK: exit 3, the one line, nothing written and nothing elevated -- not even the
        // machine is asked
        let h = H::new();
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 3, "{}", h.warned());
        assert_eq!(h.warned.borrow().len(), 1, "{}", h.warned());
        assert!(
            h.warned()
                .starts_with("wsl-keepalive install: 監督 AFK，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝"),
            "{}",
            h.warned()
        );
        assert!(!h.dir().exists());
        assert!(h.elevations().is_empty());
        assert!(
            h.win.calls.borrow().is_empty(),
            "{:?}",
            h.win.calls.borrow()
        );
        // `--print` writes nothing either, so it is not refused
        assert_eq!(h.run(|c| install(c, None, true)), 0, "{}", h.warned());
        // Unknown refuses the same way, with its reason in the line
        let h = H::new();
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Unknown {
            reason: "cort not found".to_owned(),
        };
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 3, "{}", h.warned());
        assert!(
            h.warned()
                .starts_with("wsl-keepalive install: 不知道監督在不在：cort not found，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝"),
            "{}",
            h.warned()
        );
        assert!(!h.dir().exists());
        assert!(h.win.calls.borrow().is_empty());
        // Present: install runs as it always did (asserted in full by the next test)
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 0, "{}", h.warned());
        assert_eq!(h.elevations().len(), 1);
    }

    #[test]
    fn a_status_needing_a_person_gains_the_afk_line_while_afk() {
        let h = H::new();
        h.no_keepalive();
        h.reply(&machine());
        // present: the needs are the reasons alone -- but a status that needs a
        // person reads the state once to tell present from AFK
        assert_eq!(h.run(|c| status(c, true)), 3, "{}", h.warned());
        assert_eq!(h.supervisor_reads.get(), 1, "status read the state once");
        let present = h.said();
        h.said.borrow_mut().clear();
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        h.reply(&machine());
        assert_eq!(h.run(|c| status(c, true)), 3, "{}", h.warned());
        assert_eq!(
            h.supervisor_reads.get(),
            2,
            "status needing a person read the state once more"
        );
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        let needs = v["needs_person"].as_array().unwrap();
        assert!(!needs.is_empty(), "{v}");
        for need in needs {
            assert!(
                need.as_str()
                    .unwrap()
                    .ends_with("（監督 AFK，請改放 cort question）"),
                "{need}"
            );
        }
        let present: Value = serde_json::from_str(&present).unwrap();
        assert!(
            present["needs_person"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| !n.as_str().unwrap().contains("監督 AFK")),
            "{present}"
        );
    }

    #[test]
    fn only_install_and_a_status_needing_a_person_read_the_supervisor_state() {
        // `rm` and `install --print` never read the state, nor does a `status` that
        // needs no person, so in a real run they never start cort at all;
        // `install` without `--print` and a `status` that needs a person each read
        // it once
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, true)), 0, "{}", h.warned());
        assert_eq!(
            h.supervisor_reads.get(),
            0,
            "install --print read the state"
        );
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| rm(c, true)), 0, "{}", h.warned());
        assert_eq!(h.supervisor_reads.get(), 0, "rm --print read the state");
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| rm(c, false)), 0, "{}", h.warned());
        assert_eq!(h.supervisor_reads.get(), 0, "rm read the state");
        // healthy: no person needed, so no read
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| status(c, false)), 0, "{}", h.warned());
        assert_eq!(h.supervisor_reads.get(), 0, "status read the state");
        // cannot tell (exit 1), still no person needed: no read either
        let h = H::new();
        h.booted.set(None);
        h.reply(&machine());
        assert_eq!(h.run(|c| status(c, false)), 1, "{}", h.said());
        assert!(!h.said().contains("needs a person: "), "{}", h.said());
        assert_eq!(
            h.supervisor_reads.get(),
            0,
            "a status that cannot tell read the state"
        );
        // needs a person: read once (the AFK tail itself is the test above)
        let h = H::new();
        h.no_keepalive();
        h.reply(&machine());
        assert_eq!(h.run(|c| status(c, false)), 3, "{}", h.said());
        assert_eq!(
            h.supervisor_reads.get(),
            1,
            "status needing a person read the state once"
        );
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 0, "{}", h.warned());
        assert_eq!(h.supervisor_reads.get(), 1, "install read the state once");
    }

    #[test]
    fn install_writes_the_scripts_elevates_waits_for_the_result_and_reports_other_tasks() {
        let h = H::new();
        fs::create_dir_all(h.dir()).unwrap();
        // a result of an earlier run is no answer to this one
        fs::write(h.dir().join(RESULT_FILE), r#"{"ok":false,"error":"old"}"#).unwrap();
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 0, "{}", h.warned());
        let read = |f: &str| fs::read_to_string(h.dir().join(f)).unwrap();
        assert_eq!(read(LOOP_FILE), loop_script("Ubuntu", "me").unwrap());
        // the register file on disk is a readable copy for the record, not what ran
        let register = register_script(PROFILE).unwrap();
        assert_eq!(read(REGISTER_FILE), format!("{COPY_NOTICE}{register}"));
        assert!(read(REGISTER_FILE).contains("not what ran"));
        assert_eq!(
            h.elevations(),
            [vec![
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                elevation_command(&register).unwrap()
            ]]
        );
        let said = h.said();
        assert!(
            said.contains("\\WSLup (state Ready, logon Interactive)"),
            "{said}"
        );
        assert!(said.contains(r#""ok":true"#), "{said}");
        // again: the same files, registered again
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 0, "{}", h.warned());
        assert_eq!(h.elevations().len(), 2);
    }

    #[test]
    fn install_is_exit_1_when_no_result_comes_the_script_failed_or_the_prompt_was_refused() {
        let h = H::new();
        h.win.elevated.replace(None);
        fs::create_dir_all(h.dir()).unwrap();
        fs::write(h.dir().join(RESULT_FILE), r#"{"ok":true}"#).unwrap();
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 1);
        assert!(h.warned().contains("no result"), "{}", h.warned());
        assert_eq!(h.clock.now() - NOW, ELEVATION_WAIT.as_secs());

        let h = H::new();
        h.win
            .elevated
            .replace(Some(r#"{"ok":false,"error":"denied"}"#.to_owned()));
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 1);
        assert!(h.said().contains("denied"), "{}", h.said());

        let h = H::new();
        h.win.refused.set(true);
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, false)), 1);
        assert!(h.warned().contains("elevation"), "{}", h.warned());
        assert_eq!(h.clock.now(), NOW, "nothing to wait for");
    }

    #[test]
    fn the_distro_is_the_flag_else_the_environment_else_the_windows_path_of_root() {
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, Some("Other"), true)), 0);
        assert!(h.said().contains("$distro = 'Other'"));
        // the environment wins over the Windows path of /
        let h = H::new();
        let _ = h
            .win
            .root
            .replace(Ok(r"\\wsl.localhost\Debian\".to_owned()));
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, true)), 0, "{}", h.warned());
        assert!(h.said().contains("$distro = 'Ubuntu'"), "{}", h.said());
        // a tmux started at boot by `su -` has no WSL_DISTRO_NAME: the path of / names it
        let h = H::new();
        h.distro_env.replace(None);
        let _ = h
            .win
            .root
            .replace(Ok(r"\\wsl.localhost\Ubuntu-24.04\".to_owned()));
        h.reply(&machine());
        assert_eq!(h.run(|c| install(c, None, true)), 0, "{}", h.warned());
        assert!(
            h.said().contains("$distro = 'Ubuntu-24.04'"),
            "{}",
            h.said()
        );
        // neither tells it: ask for --distro, and nothing of Windows is asked
        let h = H::new();
        h.distro_env.replace(None);
        let _ = h.win.root.replace(Err("wslpath failed".to_owned()));
        assert_eq!(h.run(|c| install(c, None, false)), 1);
        assert!(h.warned().contains("--distro"), "{}", h.warned());
        assert!(h.win.calls.borrow().is_empty());
        let h = H::new();
        assert_eq!(h.run(|c| install(c, Some("a b"), false)), 1);
        assert!(h.win.calls.borrow().is_empty());
    }

    #[test]
    fn rm_print_shows_the_script_and_rm_elevates_it_and_says_what_was_removed() {
        let h = H::new();
        h.reply(&machine());
        assert_eq!(h.run(|c| rm(c, true)), 0, "{}", h.warned());
        assert!(h.said().contains(&unregister_script(PROFILE).unwrap()));
        assert!(h.said().contains("-Verb RunAs"));
        assert!(!h.dir().exists());
        assert!(h.elevations().is_empty());

        let h = H::new();
        h.win.elevated.replace(Some(
            json!({"ok": true, "removed": [TASK, PROBE_TASK], "error": null}).to_string(),
        ));
        h.reply(&machine());
        assert_eq!(h.run(|c| rm(c, false)), 0, "{}", h.warned());
        let unregister = unregister_script(PROFILE).unwrap();
        assert_eq!(
            fs::read_to_string(h.dir().join(UNREGISTER_FILE)).unwrap(),
            format!("{COPY_NOTICE}{unregister}")
        );
        assert_eq!(h.elevations().len(), 1);
        // the elevation carries the script as EncodedCommand; the file name is in the copy only
        assert_eq!(
            h.elevations()[0][2],
            elevation_command(&unregister).unwrap()
        );
        assert!(h.elevations()[0][2].contains("'-EncodedCommand','"));
        assert!(h.said().contains(PROBE_TASK), "{}", h.said());
    }

    #[test]
    fn the_queries_have_no_double_quote_for_interop_to_mangle() {
        let h = H::new();
        h.reply(&machine());
        h.run(|c| status(c, false));
        h.reply(&json!({"windows_booted_at": 1}));
        read_boot_facts(&h.win, &|_budget: Duration| Ok(String::new()), NOW, None);
        let calls = h.win.calls.borrow();
        assert_eq!(calls.len(), 2);
        for call in calls.iter() {
            assert_eq!(call[..3], ["-NoProfile", "-NonInteractive", "-Command"]);
            assert!(!call[3].contains('"'), "{}", call[3]);
            assert!(call[3].is_ascii(), "{}", call[3]);
            assert!(
                call[3].contains("ConvertTo-Json -InputObject $answer -Compress"),
                "{}",
                call[3]
            );
        }
        assert!(calls[0][3].contains("Win32_Process"));
        // whose the task is, and whose the reading is: built without a double quote, as the
        // whole query must be for `-Command`
        assert!(
            calls[0][3].contains("user_id = [string]$t.Principal.UserId"),
            "{}",
            calls[0][3]
        );
        assert!(
            calls[0][3].contains(r"me = $env:USERDOMAIN + '\' + $env:USERNAME"),
            "{}",
            calls[0][3]
        );
        // another task's state rides along with its logon type, for the status line
        assert!(
            calls[0][3].contains("state = [string]$_.State"),
            "{}",
            calls[0][3]
        );
        // reading only
        for verb in ["Register-", "Unregister-", "Start-Sch", "Stop-Sch", "Set-"] {
            assert!(!calls[0][3].contains(verb), "{verb}");
        }
    }

    /// One scripted change of the machine's answer.
    type Change = fn(&mut Value, &H);

    fn status_of(change: impl Fn(&mut Value, &H)) -> (i32, H) {
        let h = H::new();
        let mut m = machine();
        change(&mut m, &h);
        h.reply(&m);
        let code = h.run(|c| status(c, false));
        (code, h)
    }

    #[test]
    fn status_of_a_healthy_machine_is_0_and_shows_what_it_read() {
        fn log(h: &H) {
            fs::create_dir_all(h.dir()).unwrap();
            let lines: String = (1..=12).map(|n| format!("line{n}\r\n")).collect();
            fs::write(h.dir().join(LOG_FILE), lines).unwrap();
        }
        let (code, h) = status_of(|_, h| log(h));
        let said = h.said();
        assert_eq!(code, 0, "{said}");
        for part in [
            "task: Running, logon S4U, run level Limited",
            "task user: EXAMPLE\\me",
            "trigger: AtStartup",
            "last result 267009",
            "wsl.exe sleep infinity for Ubuntu: running in session 0",
            "other task: \\WSLup (state Ready, logon Interactive)",
            "WSL boots in the last 10 min: 0",
            "line12",
        ] {
            assert!(said.contains(part), "missing {part}\n{said}");
        }
        assert!(!said.contains("line2\n"), "only the last lines: {said}");
        assert!(said.contains(&local_time(NOW - 3700)), "{said}");
        assert!(said.contains(&local_time(NOW - 3600)), "{said}");
    }

    #[test]
    fn status_is_3_when_something_needs_a_person() {
        let cases: [(&str, Change); 8] = [
            ("not installed", |m, _| m["task"] = Value::Null),
            ("not S4U", |m, _| {
                m["task"]["logon_type"] = "Interactive".into()
            }),
            ("run level is Highest, not Limited", |m, _| {
                m["task"]["run_level"] = "Highest".into()
            }),
            ("no AtStartup trigger", |m, _| {
                m["task"]["triggers"] = json!(["MSFT_TaskLogonTrigger"])
            }),
            ("the task is not running", |m, _| {
                m["task"]["state"] = "Ready".into()
            }),
            // Windows shows its wsl.exe; the Linux side has no keepalive `sleep infinity`
            ("no wsl.exe", |_, h| h.no_keepalive()),
            ("booting repeatedly", |_, h| {
                let _ = h
                    .reboots
                    .replace(Ok(reboot_lines(&[NOW - 60, NOW - 120, NOW - 180])));
            }),
            ("Windows booted", |m, _| {
                m["windows_booted_at"] = (NOW - 3600 - 601).into()
            }),
        ];
        for (want, change) in cases {
            let (code, h) = status_of(change);
            assert_eq!(code, NEEDS_PERSON_EXIT, "{want}: {}", h.said());
            assert!(
                h.said()
                    .lines()
                    .any(|l| l.starts_with("needs a person: ") && l.contains(want)),
                "{want}: {}",
                h.said()
            );
        }
    }

    #[test]
    fn the_task_user_and_the_reading_user_are_compared_by_name_and_case_insensitively() {
        // the comparison itself: a `UserId` with or without its `DOMAIN\` part
        for (task_user, me) in [
            (r"EXAMPLE\me", r"EXAMPLE\me"),
            ("me", r"EXAMPLE\me"),
            (r"EXAMPLE\me", "me"),
            (r"example\ME", r"EXAMPLE\me"),
            ("ME", r"EXAMPLE\me"),
            (r"OTHER\EXAMPLE\me", "me"),
            (" me ", r"EXAMPLE\me"),
            // measured on a real machine: an S4U task registered with
            // `"$env:USERDOMAIN\$env:USERNAME"` reads back the bare name, where the
            // reading user is `<computer>\name` (a neutral name here, not the real one)
            ("worker", r"TESTPC\worker"),
            // `.\` is the local machine, not a domain: by name, either side
            (r".\me", r"EXAMPLE\me"),
            (r"EXAMPLE\me", r".\me"),
            (r".\ME", "me"),
            (r"MicrosoftAccount\me", r"MicrosoftAccount\me"),
            (r"AzureAD\me", r"azuread\ME"),
        ] {
            assert!(same_user(task_user, me), "{task_user:?} vs {me:?}");
        }
        for (task_user, me) in [
            (r"EXAMPLE\other", r"EXAMPLE\me"),
            (r"OTHER\me", r"EXAMPLE\me"),
            ("other", r"EXAMPLE\me"),
            ("", r"EXAMPLE\me"),
            (r"EXAMPLE\me", ""),
            ("", ""),
            // a UPN form compares as a bare name: `name@domain` is another user than
            // `PC\name` -- acceptable, no such form has been seen in the fleet
            ("me@EXAMPLE", r"EXAMPLE\me"),
            (r"MicrosoftAccount\me", r"EXAMPLE\me"),
            (r"AzureAD\me", r"EXAMPLE\me"),
            (r".\other", r"EXAMPLE\me"),
        ] {
            assert!(!same_user(task_user, me), "{task_user:?} vs {me:?}");
        }
        // a SID, in either case, is not a name to compare
        for sid in ["S-1-5-21-1-2-3-1001", "s-1-5-18", " S-1-5-21-1-2-3-1001 "] {
            assert!(is_sid(sid), "{sid:?}");
        }
        for not_sid in [r"EXAMPLE\me", "me", "S-2-5-18", "sirit"] {
            assert!(!is_sid(not_sid), "{not_sid:?}");
        }
        // the reading user with an empty side is unknown, like a missing one
        for unknown in [r"\me", r"EXAMPLE\", "\\", "  ", r"EXAMPLE\  "] {
            assert_eq!(known_reading_user(unknown), None, "{unknown:?}");
        }
        assert_eq!(known_reading_user(r"EXAMPLE\me"), Some(r"EXAMPLE\me"));
        assert_eq!(known_reading_user("me"), Some("me"));

        // the same user, with and without the domain and in another case: healthy, and the
        // task's user on its own line
        let same: [Change; 6] = [
            |m, _| m["task"]["user_id"] = "me".into(),
            |m, _| m["me"] = "me".into(),
            |m, _| m["task"]["user_id"] = r"example\ME".into(),
            |m, _| {
                m["task"]["user_id"] = "ME".into();
                m["me"] = "me".into();
            },
            // the measured shape: a bare task user against `<computer>\name`
            |m, _| {
                m["task"]["user_id"] = "worker".into();
                m["me"] = r"TESTPC\worker".into();
            },
            // `.\name` is this PC's `name`
            |m, _| m["task"]["user_id"] = r".\me".into(),
        ];
        for change in same {
            let (code, h) = status_of(change);
            assert_eq!(code, 0, "{}", h.said());
            assert!(h.said().contains("task user: "), "{}", h.said());
            assert!(!h.said().contains("needs a person: "), "{}", h.said());
        }

        // another user: needs a person (exit 3), naming both and the way back -- `rm` and
        // `install` again, approving the UAC as the reading user
        let (code, h) = status_of(|m, _| m["task"]["user_id"] = r"OTHER\other".into());
        let said = h.said();
        assert_eq!(code, NEEDS_PERSON_EXIT, "{said}");
        assert!(said.contains("task user: OTHER\\other"), "{said}");
        assert!(
            said.lines().any(|l| l.starts_with("needs a person: ")
                && l.contains(r"OTHER\other")
                && l.contains(r"EXAMPLE\me")
                && l.contains("rm and install again")
                && l.contains(r"approving the UAC as EXAMPLE\me")),
            "{said}"
        );
        // the same name under another domain is another user, both sides having one
        let (code, h) = status_of(|m, _| m["task"]["user_id"] = r"OTHER\me".into());
        assert_eq!(code, NEEDS_PERSON_EXIT, "{}", h.said());
        // other forms keep the name comparison: a UPN `name@domain` and a
        // `MicrosoftAccount\`/`AzureAD\` principal are another user than `PC\name`
        for other_form in ["me@EXAMPLE", r"MicrosoftAccount\me", r"AzureAD\me"] {
            let (code, h) = status_of(|m, _| m["task"]["user_id"] = other_form.into());
            let said = h.said();
            assert_eq!(code, NEEDS_PERSON_EXIT, "{other_form}: {said}");
            assert!(
                said.lines().any(|l| l.starts_with("needs a person: ")
                    && l.contains("the task runs as ")
                    && l.contains(other_form)
                    && l.contains(r"EXAMPLE\me")),
                "{other_form}: {said}"
            );
        }

        // an unknown reading user -- absent, null, empty, whitespace, or a `\` form with
        // an empty side: cannot tell (exit 1), never needs a person
        let unknown_me: [Change; 8] = [
            |m, _| {
                m.as_object_mut().unwrap().remove("me");
            },
            |m, _| m["me"] = Value::Null,
            |m, _| m["me"] = "".into(),
            |m, _| m["me"] = "   ".into(),
            |m, _| m["me"] = r"\me".into(),
            |m, _| m["me"] = r"EXAMPLE\".into(),
            |m, _| m["me"] = "\\".into(),
            |m, _| m["me"] = r"EXAMPLE\  ".into(),
        ];
        for change in unknown_me {
            let (code, h) = status_of(change);
            let said = h.said();
            assert_eq!(code, 1, "{said}");
            assert!(
                said.lines().any(|l| l.starts_with("cannot tell: ")
                    && l.contains(
                        "cannot tell whether the task runs as this user: the reading user is unknown"
                    )),
                "{said}"
            );
            assert!(!said.contains("needs a person: "), "{said}");
        }

        // the task's user as a SID, either case: cannot tell whose the task is (a SID),
        // exit 1 -- never "the task runs as … not …"
        for sid in ["S-1-5-21-1-2-3-1001", "s-1-5-18"] {
            let (code, h) = status_of(|m, _| m["task"]["user_id"] = sid.into());
            let said = h.said();
            assert_eq!(code, 1, "{sid}: {said}");
            assert!(
                said.contains("cannot tell whose the task is (a SID)"),
                "{sid}: {said}"
            );
            assert!(!said.contains("needs a person: "), "{sid}: {said}");
            assert!(!said.contains("the task runs as "), "{sid}: {said}");
        }

        // no user id -- null, absent, empty, whitespace: cannot tell whose the task is,
        // exit 3, `-` shown
        let missing: [Change; 4] = [
            |m, _| m["task"]["user_id"] = Value::Null,
            |m, _| {
                m["task"].as_object_mut().unwrap().remove("user_id");
            },
            |m, _| m["task"]["user_id"] = "".into(),
            |m, _| m["task"]["user_id"] = "   ".into(),
        ];
        for change in missing {
            let (code, h) = status_of(change);
            let said = h.said();
            assert_eq!(code, NEEDS_PERSON_EXIT, "{said}");
            assert!(said.contains("task user: -\n"), "{said}");
            assert!(
                said.lines().any(|l| l.starts_with("needs a person: ")
                    && l.contains("cannot tell whose the task is")),
                "{said}"
            );
            assert!(!said.contains("cannot tell: "), "{said}");
        }
    }

    #[test]
    fn status_is_1_when_it_cannot_be_read() {
        let h = H::new();
        assert_eq!(h.run(|c| status(c, false)), 1);
        assert!(h.warned().contains("no reply"), "{}", h.warned());
        let h = H::new();
        h.win.replies.borrow_mut().push_back(Ok("亂碼".to_owned()));
        assert_eq!(h.run(|c| status(c, false)), 1);

        let cases: [Change; 4] = [
            |m, _| m["windows_booted_at"] = Value::Null,
            |_, h| h.booted.set(None),
            |_, h| {
                let _ = h.reboots.replace(Err("no last".to_owned()));
            },
            // /proc itself cannot be read: whether the keepalive runs cannot be told
            |_, h| h.unreadable_proc(),
        ];
        for change in cases {
            let (code, h) = status_of(change);
            assert_eq!(code, 1, "{}", h.said());
            assert!(h.said().contains("cannot tell: "), "{}", h.said());
        }
        // what needs a person is told as that, whatever else is unknown
        let (code, _) = status_of(|m, _| {
            m["task"] = Value::Null;
            m["windows_booted_at"] = Value::Null;
        });
        assert_eq!(code, NEEDS_PERSON_EXIT);
    }

    #[test]
    fn running_is_read_of_the_linux_side_and_a_hidden_command_line_only_hides_the_session() {
        // the S4U task's command line is hidden from a reader without elevation: the keepalive
        // still runs, only its Windows session is not told
        let (code, h) = status_of(|m, _| m["processes"] = json!([{"session": 0, "command": null}]));
        let said = h.said();
        assert_eq!(code, 0, "{said}");
        assert!(
            said.contains("wsl.exe sleep infinity for Ubuntu: running\n"),
            "{said}"
        );
        assert!(!said.contains("cannot tell"), "{said}");
        // another distro's command line is not this one's: the session is not told either
        let (code, h) = status_of(|m, _| {
            m["processes"][0]["command"] = "wsl.exe -d Debian -u me -e sleep infinity".into()
        });
        let said = h.said();
        assert_eq!(code, 0, "{said}");
        assert!(
            said.contains("wsl.exe sleep infinity for Ubuntu: running\n"),
            "{said}"
        );
    }

    #[test]
    fn status_json_has_null_for_what_cannot_be_told_and_the_distro_without_the_environment() {
        let h = H::new();
        h.distro_env.replace(None);
        let _ = h.reboots.replace(Err("no last".to_owned()));
        h.reply(&machine());
        assert_eq!(h.run(|c| status(c, true)), 1);
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["distro"], "Ubuntu");
        assert_eq!(v["running"], true);
        assert_eq!(v["session"], 0);
        assert_eq!(v["task"]["logon_type"], "S4U");
        assert_eq!(v["other_tasks"][0]["name"], "\\WSLup", "{v}");
        assert_eq!(v["other_tasks"][0]["state"], "Ready", "{v}");
        assert_eq!(v["other_tasks"][0]["logon_type"], "Interactive", "{v}");
        assert_eq!(v["task"]["user_id"], r"EXAMPLE\me");
        assert_eq!(v["wsl_boots"], Value::Null);
        assert_eq!(v["log"], Value::Null);
        assert_eq!(v["needs_person"], json!([]));
        // a hidden command line: `running` still told of the Linux side, the session not
        let h = H::new();
        h.distro_env.replace(None);
        let _ = h.reboots.replace(Err("no last".to_owned()));
        let mut m = machine();
        m["processes"] = json!([{"session": 0, "command": null}]);
        h.reply(&m);
        assert_eq!(h.run(|c| status(c, true)), 1);
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["running"], true);
        assert_eq!(v["session"], Value::Null);
        // a task whose user Windows does not give: `null`, and the reason in needs_person
        let h = H::new();
        let mut m = machine();
        m["task"]["user_id"] = Value::Null;
        h.reply(&m);
        assert_eq!(h.run(|c| status(c, true)), NEEDS_PERSON_EXIT);
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["task"]["user_id"], Value::Null);
        assert!(
            v["needs_person"].as_array().unwrap().iter().any(|r| r
                .as_str()
                .unwrap()
                .contains("cannot tell whose the task is")),
            "{v}"
        );
        // an empty or whitespace-only user id is `null` too, with the same reason, exit 3
        for blank in ["", "   "] {
            let h = H::new();
            let mut m = machine();
            m["task"]["user_id"] = blank.into();
            h.reply(&m);
            assert_eq!(h.run(|c| status(c, true)), NEEDS_PERSON_EXIT, "{blank:?}");
            let v: Value = serde_json::from_str(&h.said()).unwrap();
            assert_eq!(v["task"]["user_id"], Value::Null, "{blank:?}: {v}");
            assert!(
                v["needs_person"].as_array().unwrap().iter().any(|r| r
                    .as_str()
                    .unwrap()
                    .contains("cannot tell whose the task is")),
                "{blank:?}: {v}"
            );
        }
        // another user: the reason in `needs_person`, naming both, exit 3
        let h = H::new();
        let mut m = machine();
        m["task"]["user_id"] = r"OTHER\other".into();
        h.reply(&m);
        assert_eq!(h.run(|c| status(c, true)), NEEDS_PERSON_EXIT);
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["task"]["user_id"], r"OTHER\other");
        assert!(
            v["needs_person"].as_array().unwrap().iter().any(|r| {
                let r = r.as_str().unwrap();
                r.contains(r"the task runs as OTHER\other, not EXAMPLE\me")
                    && r.contains("rm and install again")
            }),
            "{v}"
        );
        assert_eq!(v["cannot_tell"], json!([]), "{v}");
        // an unknown reading user: `cannot_tell`, not `needs_person`, exit 1
        let unknown_me: [fn(&mut Value); 3] = [
            |m| {
                m.as_object_mut().unwrap().remove("me");
            },
            |m| m["me"] = "   ".into(),
            |m| m["me"] = r"\me".into(),
        ];
        for change in unknown_me {
            let h = H::new();
            let mut m = machine();
            change(&mut m);
            h.reply(&m);
            assert_eq!(h.run(|c| status(c, true)), 1);
            let v: Value = serde_json::from_str(&h.said()).unwrap();
            assert_eq!(v["needs_person"], json!([]), "{v}");
            assert!(
                v["cannot_tell"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r.as_str().unwrap().contains("the reading user is unknown")),
                "{v}"
            );
        }
        // the task's user as a SID: `cannot_tell` in so many words, exit 1
        let h = H::new();
        let mut m = machine();
        m["task"]["user_id"] = "S-1-5-21-1-2-3-1001".into();
        h.reply(&m);
        assert_eq!(h.run(|c| status(c, true)), 1);
        let v: Value = serde_json::from_str(&h.said()).unwrap();
        assert_eq!(v["needs_person"], json!([]), "{v}");
        assert!(
            v["cannot_tell"].as_array().unwrap().iter().any(|r| r
                .as_str()
                .unwrap()
                .contains("cannot tell whose the task is (a SID)")),
            "{v}"
        );
    }

    #[test]
    fn status_tells_of_a_weston_that_crashes_and_stays_healthy() {
        let h = H::new();
        let mut m = machine();
        // no more than told: what cannot be read of it fails nothing
        m["displays"] = json!([null]);
        h.reply(&m);
        assert_eq!(h.run(|c| status(c, false)), 0);
        assert!(h.said().contains("WSLg's msrdc.exe: -"), "{}", h.said());
        m["displays"] = json!([0]);
        h.reply(&m);
        assert_eq!(h.run(|c| status(c, false)), 0);
        assert!(h.said().contains("WSLg's weston: -"), "{}", h.said());
        assert!(h.said().contains("WSLg's msrdc.exe: in session 0"));
        let line = "[10:00:00.000] terminated with signal 11, /usr/bin/weston --x\n";
        let log = h.tmp.path().join("wslg.log");
        fs::write(&log, line.repeat(3)).unwrap();
        let at = std::time::UNIX_EPOCH + Duration::from_secs(NOW - 5);
        fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(at)
            .unwrap();
        h.reply(&m);
        assert_eq!(h.run(|c| status(c, false)), 0);
        let said = h.said();
        assert!(
            said.contains("crashing over and over, 3 times in the last 10 min (3 times since WSL started, last at 10:00:00)"),
            "{said}"
        );
    }
}
