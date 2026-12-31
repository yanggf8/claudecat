//! `claudecat fleet wsl-keepalive display` (#68): a WSL started at Windows' startup, in session
//! 0, has the display client of WSLg (`msrdc.exe`) there too, where it never gets through. After
//! about 100 s weston crashes over it and is started again, without end (microsoft/WSL#41110),
//! and whatever talks to `DISPLAY=:0` waits. A second client in the desktop session takes over at
//! the next crash (microsoft/wslg#1514). A task that runs only on that desktop looks every few
//! minutes and starts one where it is needed. WSL is not restarted and nobody's process is ended.
use crate::fleet_sessions::printable;
use crate::fleet_wsl::{check_word, query, Windows};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// The task `install` registers and `uninstall` removes.
pub const TASK: &str = "claudecat-wslg-display";
pub const LOG: &str = "/mnt/wslg/stderr.log";
const STATE_FILE: &str = "wslg-display.json";

/// weston crashes about every 105 s: this many in this long is no accident.
const RECENT_SECS: u64 = 10 * 60;
const LOOPING: usize = 3;
/// A client that was started takes over at the next crash: no other one before that.
const SETTLE_SECS: u64 = 4 * 60;
/// The hour, and what the asking and starting after a time was noted may take.
const HOUR_SECS: u64 = 3600 + 3 * 60;
const STARTS_PER_HOUR: usize = 3;
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);

/// What WSLg's own log says of weston.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Crashes {
    pub looping: bool,
    /// In the last ten minutes.
    pub recent: usize,
    /// Since this WSL started.
    pub total: usize,
    /// The time of day of the last one, as logged.
    pub last: Option<String>,
}

/// The time of day at the start of a line, `[HH:MM:SS.mmm]`, and it in seconds.
fn time_of(line: &str) -> Option<(&str, u64)> {
    let text = line.strip_prefix('[')?.get(..8)?;
    let mut parts = text.split(':').map(|p| p.parse::<u64>().ok());
    let (h, m, s) = (parts.next()??, parts.next()??, parts.next()??);
    (h < 24 && m < 60 && s < 60).then_some((text, h * 3600 + m * 60 + s))
}

/// The crashes in `log`, whose last line is `age` seconds old. Its lines have no date: how old
/// one is, is told by the steps back from the last. A pause of a whole day in it goes unseen: at
/// worst one client more is started.
fn crashes_in(log: &str, age: u64) -> Crashes {
    let crash = |l: &str| l.contains("terminated with signal 11") && l.contains("/usr/bin/weston ");
    let mut found = Crashes {
        looping: false,
        recent: 0,
        total: 0,
        last: None,
    };
    let (mut age, mut after) = (age, None);
    for line in log.lines().rev() {
        let Some((text, at)) = time_of(line) else {
            continue;
        };
        age += after.map_or(0, |after: u64| (after + 86400 - at) % 86400);
        after = Some(at);
        if crash(line) {
            found.total += 1;
            found.last.get_or_insert_with(|| text.to_owned());
            found.recent += usize::from(age <= RECENT_SECS);
        }
    }
    found.looping = found.recent >= LOOPING;
    found
}

fn read_log(log: &Path, now: u64) -> Result<(String, Crashes), String> {
    let why = |e: std::io::Error| format!("{}: {e}", log.display());
    let written = fs::metadata(log).and_then(|m| m.modified()).map_err(why)?;
    let written = written.duration_since(UNIX_EPOCH).unwrap_or_default();
    let text = String::from_utf8_lossy(&fs::read(log).map_err(why)?).into_owned();
    let crashes = crashes_in(&text, now.saturating_sub(written.as_secs()));
    Ok((text, crashes))
}

pub fn crashes(log: &Path, now: u64) -> Option<Crashes> {
    read_log(log, now).ok().map(|(_, crashes)| crashes)
}

/// What a client needs to reach this WSLg: the id of the VM and the service it listens at.
#[derive(Debug, PartialEq)]
struct Target<'a> {
    vm: &'a str,
    service: &'a str,
}

/// As WSLg started its own client last. Both go into a script: nothing but an id does.
fn target(log: &str) -> Option<Target<'_>> {
    let line = log.lines().rev().find(|l| l.contains("msrdc.exe /wslg "))?;
    let id = |name: &str| {
        let id = line.split_once(name)?.1.split(' ').next()?;
        let lengths: Vec<usize> = id.split('-').map(str::len).collect();
        let hex = id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit());
        (hex && lengths == [8, 4, 4, 4, 12]).then_some(id)
    };
    Some(Target {
        vm: id(" /v:")?,
        service: id(" /hvsocketserviceid:")?,
    })
}

/// The session this runs in, and those of the WSLg clients. From the desktop, without elevation,
/// the path of a process of session 0 cannot be read: an msrdc there is WSLg's, a person's own
/// Remote Desktop runs in the person's session.
const CLIENTS: &str = r"$me = (Get-Process -Id $PID).SessionId
$dir = $env:ProgramFiles + '\WSL'
$clients = @(Get-Process -Name msrdc -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq ($dir + '\msrdc.exe') -or ($_.SessionId -eq 0 -and -not $_.Path) } | ForEach-Object { $_.SessionId })
$stuck = $me -ne 0 -and $clients.Count -gt 0 -and @($clients | Where-Object { $_ -ne 0 }).Count -eq 0
$answer = @{ me = $me; stuck = $stuck; session = $null }
";

/// After `CLIENTS`, which it goes by: a client with the words WSLg gives its own.
const START: &str = r"if ($stuck) {
    $q = [string][char]34
    $words = '/wslg /silent /v:@VM@ /hvsocketserviceid:@SERVICE@ /plugin:WSLDVC_PACKAGE /wslgsharedmemorypath:WSL\@VM@\wslg ' + $q + $dir + '\wslg.rdp' + $q
    $answer.session = (Start-Process -FilePath ($dir + '\msrdc.exe') -ArgumentList $words -PassThru).SessionId
}
";

/// One task of this user, without elevation: every five minutes, only while the user is logged
/// on, and in that desktop's session. Another program's task that does the same is left to it.
const REGISTER: &str = r"$answer = @{ error = $null }
try {
    if (Get-ScheduledTask | Where-Object { $_.TaskName -eq 'WSLg Session1 Client' }) { throw 'this machine has the task WSLg Session1 Client, which does the same' }
    $action = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument '@ARGUMENTS@'
    $trigger = New-ScheduledTaskTrigger -Once -At (Get-Date).Date -RepetitionInterval (New-TimeSpan -Minutes 5)
    $principal = New-ScheduledTaskPrincipal -UserId ($env:USERDOMAIN + '\' + $env:USERNAME) -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Minutes 4)
    Register-ScheduledTask -TaskName '@TASK@' -TaskPath '\' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
} catch { $answer.error = [string]$_.Exception.Message }
";

const UNREGISTER: &str = r"$answer = @{ error = $null; removed = $false }
try {
    if (Get-ScheduledTask | Where-Object { $_.TaskPath -eq '\' -and $_.TaskName -eq '@TASK@' }) {
        Stop-ScheduledTask -TaskName '@TASK@' -TaskPath '\'
        Unregister-ScheduledTask -TaskName '@TASK@' -TaskPath '\' -Confirm:$false
        $answer.removed = $true
    }
} catch { $answer.error = [string]$_.Exception.Message }
";

#[derive(Deserialize)]
struct Clients {
    me: u32,
    /// This is a desktop session, there are clients, and all are in session 0.
    stuck: bool,
    /// Where the one that was started runs.
    session: Option<u32>,
}

#[derive(Deserialize)]
struct Done {
    error: Option<String>,
    #[serde(default)]
    removed: bool,
}

/// When a client was started, in the last hour.
#[derive(Default, Serialize, Deserialize)]
struct State {
    started: Vec<u64>,
}

/// What a command goes by.
pub struct Host<'a> {
    pub wsl: bool,
    pub distro: Option<String>,
    pub user: Option<String>,
    /// The absolute path of this claudecat, which the task runs.
    pub program: Option<String>,
    pub log: PathBuf,
    pub data: PathBuf,
    pub win: &'a dyn Windows,
    pub now: u64,
}

#[derive(Clone, Copy)]
pub enum Action {
    Install { print: bool },
    Uninstall,
    Round,
}

fn arguments(host: &Host) -> Result<String, String> {
    let distro = host.distro.as_deref().ok_or("cannot tell this distro")?;
    let user = host.user.as_deref().ok_or("cannot tell this user")?;
    let program = host.program.as_deref().ok_or("cannot tell this program")?;
    check_word("distro", distro)?;
    check_word("user", user)?;
    crate::fleet_wake_timer::check_program(program)?;
    Ok(format!(
        "--headless wsl.exe -d {distro} -u {user} -e {program} fleet wsl-keepalive display round"
    ))
}

/// Starts a client where weston crashes over and over, this is a desktop session, and all the
/// clients there are, are in session 0. With none at all weston stands, and nothing is done.
fn round(host: &Host) -> Result<String, String> {
    let (log, crashes) = read_log(&host.log, host.now)?;
    if !crashes.looping {
        return Ok("weston is not crashing over and over: nothing to do".to_owned());
    }
    let to = target(&log).ok_or("WSLg's log does not tell how its client is started")?;
    let path = host.data.join(STATE_FILE);
    let say = |e: std::io::Error| format!("{}: {e}", path.display());
    // one round at a time, from what was started before to starting the next
    fs::create_dir_all(&host.data).map_err(say)?;
    let lock = fs::File::create(path.with_extension("lock")).map_err(say)?;
    let Some(_held) = crate::fleet_ensure::Lock::of(lock).map_err(say)? else {
        return Ok("another round is at it".to_owned());
    };
    let mut state: State = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} cannot be read: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
        Err(e) => return Err(say(e)),
    };
    let since = |at: u64| host.now.saturating_sub(at);
    state.started.retain(|at| since(*at) < HOUR_SECS);
    if state.started.iter().any(|at| since(*at) < SETTLE_SECS) {
        return Ok("a client was started just now: waiting for it to take over".to_owned());
    }
    if state.started.len() >= STARTS_PER_HOUR {
        return Err(format!(
            "started {STARTS_PER_HOUR} clients in the last hour and weston still crashes: no more for now"
        ));
    }
    let seen: Clients = query(host.win, CLIENTS, QUERY_TIMEOUT)?;
    if seen.me == 0 {
        return Ok("this is not a desktop session: nothing is started".to_owned());
    }
    let none = "no client is stuck in session 0 alone: nothing is started";
    if !seen.stuck {
        return Ok(none.to_owned());
    }
    // noted first: one that cannot be noted would be started again each time
    state.started.push(host.now);
    let text = serde_json::to_string(&state).map_err(|e| e.to_string())?;
    crate::data_dir::write_atomic(&path, &text).map_err(say)?;
    let script = START
        .replace("@VM@", to.vm)
        .replace("@SERVICE@", to.service);
    let after: Clients = query(host.win, &format!("{CLIENTS}{script}"), QUERY_TIMEOUT)?;
    match after.session {
        _ if !after.stuck => Ok(none.to_owned()),
        Some(0) | None => Err("the client that was started is in no desktop session".to_owned()),
        Some(session) => Ok(format!("started a client in session {session}")),
    }
}

pub fn run(host: &Host, action: Action) -> Result<String, String> {
    if !host.wsl {
        return Err("this machine is no WSL".to_owned());
    }
    let task = |script: &str| -> Result<Done, String> {
        let done: Done = query(host.win, script, QUERY_TIMEOUT)?;
        match done.error {
            Some(why) => Err(printable(&why)),
            None => Ok(done),
        }
    };
    match action {
        Action::Round => round(host),
        Action::Install { print } => {
            let script = REGISTER
                .replace("@TASK@", TASK)
                .replace("@ARGUMENTS@", &arguments(host)?);
            if print {
                return Ok(script);
            }
            task(&script)?;
            Ok(format!(
                "installed: {TASK}, every 5 minutes while you are logged on; WSL goes on as it is"
            ))
        }
        Action::Uninstall => Ok(if task(&UNREGISTER.replace("@TASK@", TASK))?.removed {
            format!("removed: {TASK}; a client that runs is left")
        } else {
            format!("the task {TASK} is not there: nothing is removed")
        }),
    }
}

pub fn cmd(action: Action) -> i32 {
    let said = crate::fleet_wsl::with_host(|wsl, distro, user, win| {
        run(
            &Host {
                wsl,
                distro,
                user,
                program: std::env::current_exe()
                    .ok()
                    .and_then(|p| p.to_str().map(str::to_owned)),
                log: PathBuf::from(LOG),
                data: crate::data_dir::data_dir(),
                win,
                now: crate::gate::unix_now(),
            },
            action,
        )
    });
    match said {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err(why) => {
            eprintln!("fleet wsl-keepalive display: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const NOW: u64 = 1_796_900_000;
    const VM: &str = "FAB49495-CF41-4128-96A3-E1A7B8B08643";

    struct Fake {
        calls: RefCell<Vec<String>>,
        clients: String,
        after: String,
    }

    impl Windows for Fake {
        fn powershell(&self, args: &[&str], _: Duration) -> Result<String, String> {
            let script = args.last().unwrap().to_string();
            // it goes as one argument
            assert!(!script.contains('"'), "{script}");
            let answer = if script.contains("Start-Process") {
                self.after.clone()
            } else if script.contains("Get-Process") {
                self.clients.clone()
            } else {
                r#"{"error":null,"removed":true}"#.to_owned()
            };
            self.calls.borrow_mut().push(script);
            Ok(answer)
        }
        fn unix_path(&self, _: &str) -> Result<PathBuf, String> {
            unreachable!()
        }
        fn windows_path(&self, _: &Path) -> Result<String, String> {
            unreachable!()
        }
    }

    fn crash(at: &str) -> String {
        format!("[{at}.840] <5>WSLGd: Run:110: pid 47 terminated with signal 11, /usr/bin/sh -c /usr/bin/weston --backend=rdp-backend.so\n[{at}.990] <5>WSLGd: Run:108: pid 48 exited with status 0, /init /mnt/c/Program Files/WSL/msrdc.exe msrdc.exe /wslg /silent /v:{VM} /hvsocketserviceid:00000002-FACB-11E6-BD58-64006A7986D3 /plugin:WSLDVC_PACKAGE\n")
    }

    fn looping() -> String {
        // over midnight
        ["12:00:00", "23:57:00", "23:58:45", "00:00:30"]
            .map(crash)
            .concat()
    }

    /// The clients asked after, on the log and what was started before; what was said and how
    /// often Windows was asked to start one.
    fn rounds(log: &str, clients: &str, started: &[u64]) -> (Result<String, String>, usize, usize) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("log"), log).unwrap();
        let state = serde_json::json!({ "started": started }).to_string();
        fs::write(dir.path().join(STATE_FILE), state).unwrap();
        let win = Fake {
            calls: RefCell::default(),
            clients: clients.to_owned(),
            after: r#"{"me":1,"stuck":true,"session":1}"#.to_owned(),
        };
        let now = crate::gate::unix_now();
        let host = Host {
            wsl: true,
            distro: Some("Ubuntu".to_owned()),
            user: Some("me".to_owned()),
            program: Some("/home/me/claudecat".to_owned()),
            log: dir.path().join("log"),
            data: dir.path().to_path_buf(),
            win: &win,
            now,
        };
        let said = run(&host, Action::Round);
        let calls = win.calls.borrow();
        let start: Vec<&String> = calls
            .iter()
            .filter(|c| c.contains("Start-Process"))
            .collect();
        if let [script] = start[..] {
            let words = format!("/v:{VM} /hvsocketserviceid:00000002-FACB-");
            assert!(script.contains(&words), "{script}");
            // from the desktop the path of session 0's client reads as nothing
            assert!(script.contains("-or ($_.SessionId -eq 0 -and -not $_.Path)"));
            // it looks once more itself
            assert!(script.contains("$stuck = ") && script.contains("if ($stuck)"));
            // the next one waits for it
            let again = run(&host, Action::Round).unwrap();
            assert!(again.contains("just now"), "{again}");
        }
        (said, calls.len(), start.len())
    }

    #[test]
    fn crashes_are_counted_back_from_the_end_of_the_log() {
        let found = crashes_in(&looping(), 60);
        assert_eq!((found.recent, found.total, found.looping), (3, 4, true));
        assert_eq!(found.last.as_deref(), Some("00:00:30"));
        // the same log, written to an hour ago
        assert_eq!(crashes_in(&looping(), 3600).recent, 0);
        assert!(!crashes_in(&looping(), 3600).looping);
        let other = "[10:00:00.000] pid 9 terminated with signal 11, /usr/bin/other\nno time\n";
        assert_eq!(crashes_in(other, 0).total, 0);
        assert_eq!(crashes(Path::new("/nowhere/log"), NOW), None);
    }

    #[test]
    fn a_client_is_started_only_where_those_of_session_0_are_stuck() {
        let stuck = r#"{"me":1,"stuck":true,"session":null}"#;
        let (said, _, started) = rounds(&looping(), stuck, &[]);
        assert_eq!(started, 1, "{said:?}");
        assert_eq!(said.unwrap(), "started a client in session 1");
        // Windows is not even asked
        let calm = crash("10:00:00");
        for log in [calm.as_str(), ""] {
            let (said, asked, _) = rounds(log, stuck, &[]);
            assert!(said.is_ok() && asked == 0, "{said:?}");
        }
        // nobody's desktop; one is there already, or WSLg gave up and weston stands
        for clients in [
            r#"{"me":0,"stuck":false,"session":null}"#,
            r#"{"me":1,"stuck":false,"session":null}"#,
        ] {
            let (said, _, started) = rounds(&looping(), clients, &[]);
            assert!(said.is_ok() && started == 0, "{clients}: {said:?}");
        }
        assert_eq!(rounds(&looping(), "no JSON", &[]).2, 0);
        // the id goes into a script: nothing else may
        let odd = looping().replace(VM, "FAB49495-CF41-4128-96A3-E1A7B8B08643'");
        assert!(rounds(&odd, stuck, &[]).0.is_err());
    }

    #[test]
    fn no_more_than_three_are_started_in_an_hour() {
        let stuck = r#"{"me":1,"stuck":true,"session":null}"#;
        let now = crate::gate::unix_now();
        let ago = |mins: &[u64]| mins.iter().map(|m| now - m * 60).collect::<Vec<_>>();
        assert_eq!(rounds(&looping(), stuck, &ago(&[70, 50, 30])).2, 1);
        assert_eq!(rounds(&looping(), stuck, &ago(&[61, 50, 30])).2, 0);
        let (said, asked, _) = rounds(&looping(), stuck, &ago(&[50, 30, 10]));
        assert!(said.is_err() && asked == 0);
        assert_eq!(rounds(&looping(), stuck, &ago(&[2])).1, 0);
    }

    #[test]
    fn the_task_is_one_of_the_desktop_without_elevation() {
        let win = Fake {
            calls: RefCell::default(),
            clients: String::new(),
            after: String::new(),
        };
        let mut host = Host {
            wsl: true,
            distro: Some("Ubuntu-20.04".to_owned()),
            user: Some("me".to_owned()),
            program: Some("/home/me/.cargo/bin/claudecat".to_owned()),
            log: PathBuf::new(),
            data: PathBuf::new(),
            win: &win,
            now: NOW,
        };
        let script = run(&host, Action::Install { print: true }).unwrap();
        assert!(win.calls.borrow().is_empty());
        for words in [
            "'--headless wsl.exe -d Ubuntu-20.04 -u me -e /home/me/.cargo/bin/claudecat fleet wsl-keepalive display round'",
            "-LogonType Interactive -RunLevel Limited",
            "Register-ScheduledTask -TaskName 'claudecat-wslg-display'",
            "-RepetitionInterval (New-TimeSpan -Minutes 5)",
            "-Trigger $trigger",
        ] {
            assert!(script.contains(words), "{script}");
        }
        run(&host, Action::Install { print: false }).unwrap();
        assert!(win.calls.borrow()[0].contains(&script));
        assert!(run(&host, Action::Uninstall)
            .unwrap()
            .starts_with("removed"));
        let removal = win.calls.borrow().last().unwrap().clone();
        let place = |words: &str| removal.find(words).expect(words);
        assert!(
            place("Stop-ScheduledTask -TaskName 'claudecat-wslg-display'")
                < place("Unregister-ScheduledTask"),
            "{removal}"
        );
        host.distro = Some("a'b".to_owned());
        assert!(run(&host, Action::Install { print: true }).is_err());
        host.wsl = false;
        assert!(run(&host, Action::Uninstall).is_err());
    }
}
