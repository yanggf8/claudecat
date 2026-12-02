//! `fleet`'s session scan as it reads this Mac's own processes, with real children of the test
//! for the Claude Code to find. macOS only: nowhere else is there a scan here to run.
//!
//! A binary of its own, not unit tests of the library: each launch of a brand-new executable
//! sends this Mac's `syspolicyd` to work, and three of them in the first second of the unit suite
//! kept a neighbouring test's own child from starting within its 800 ms.
#![cfg(target_os = "macos")]

use claudecat::fleet::{native_sessions, scan_sessions_native, tmux_session_for};
use claudecat::host_macos;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Not a test of the code. The tests below start copies of this test binary as their children
/// and ask each, by name, to run this one: it uses one CPU for five seconds and exits, so that a
/// test which dies before it kills its child leaves nothing behind.
#[test]
#[ignore = "run by the tests below, in a copy of this binary"]
fn use_one_cpu_for_five_seconds() {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}

/// A child the test started: killed by its pid and reaped when the guard is dropped, panic or
/// not, so that nothing of the test is left behind.
struct Reap(Option<Child>);

impl Reap {
    fn pid(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    /// The test is done with its child: killed and reaped.
    fn kill(mut self) {
        let mut child = self.0.take().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A copy of this test binary at `file`, run from `work`. The child the scan has to find is
/// named like a numbered Claude Code build (`9.9.9`) and runs a file of that name under
/// `…/claude/versions/`, as a native install does. Not a copy of `/bin/sleep`: macOS kills a
/// copy of it at launch, away from the system volume (Launch Constraint Violation), so the file
/// is this binary, asked to run the one test above. Started with arguments and an environment of
/// its own, which the scan must not read.
fn start(file: &Path, work: &Path) -> Reap {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), file).unwrap();
    Reap(Some(
        Command::new(file)
            .args([
                "--exact",
                "--ignored",
                stringify!(use_one_cpu_for_five_seconds),
            ])
            .env("SESSION_SCAN_TEST_SECRET", "SECRET-ENV")
            .current_dir(work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    ))
}

#[test]
fn scan_finds_a_versioned_claude_by_where_it_runs_not_by_its_name() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let claude = t.path().join("claude/versions/9.9.9");
    let lookalike = t.path().join("bin/9.9.9");
    let child = start(&claude, &work);
    let other = start(&lookalike, &work);

    let found = scan_sessions_native(host_macos::uid(), 300);
    let pid = child.pid();
    let Some(s) = found.iter().find(|s| s.pid == pid) else {
        panic!(
            "pid {pid} runs {} and is not found: {found:?}",
            claude.display()
        );
    };
    assert_eq!(
        s.cwd,
        std::fs::canonicalize(&work).unwrap().to_string_lossy()
    );
    assert_eq!(s.tmux, None);
    // started this moment
    assert!(s.elapsed_secs < 120, "{}", s.elapsed_secs);
    // one CPU in use across the sample, in the ticks Linux's /proc counts
    assert!((0.0..200.0).contains(&s.cpu_percent), "{}", s.cpu_percent);
    // the same name under another folder is not Claude Code
    assert!(!found.iter().any(|s| s.pid == other.pid()), "{found:?}");
    // neither the arguments the child was started with nor its environment are in it
    let json = serde_json::to_string(&found).unwrap();
    assert!(
        !json.contains("SECRET-ENV") && !json.contains("--ignored"),
        "{json}"
    );
    child.kill();
    other.kill();
}

#[test]
fn scan_lists_no_process_of_another_user() {
    assert!(scan_sessions_native(u32::MAX, 0).is_empty());
}

#[test]
fn native_sessions_come_from_the_scan_and_tell_tmux_through_the_kernel_s_ppids() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let claude = t.path().join("claude/versions/9.9.9");
    let child = start(&claude, &work);

    let pid = child.pid();
    let found = native_sessions();
    let cwd = std::fs::canonicalize(&work)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        found.iter().any(|s| s.pid == pid && s.cwd == cwd),
        "pid {pid} is not among the sessions: {found:?}"
    );
    // the tmux session is told through the parent pids the kernel gives: this test's process
    // stands in for the pane's process, and the child is right below it
    let panes = [(std::process::id(), "work".to_owned())];
    assert_eq!(
        tmux_session_for(pid, &host_macos::ppid_map(), &panes).as_deref(),
        Some("work")
    );
    child.kill();
}
