//! The `claudecat fleet` subcommands.
use crate::fleet_sessions::{
    check_key, check_non_empty, check_ssh, render_hosts_table, render_sessions_table, HostRow,
    SessionRow, Start,
};
use crate::fleet_store::{resolve_config, Config, Store, UreqHttp};
use crate::fleet_view::{pick, render_table, summarize, Need, Pool, Summary};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// Gate and status push at most this often (seconds).
pub const AUTOPUSH_INTERVAL_SECS: u64 = 60;
/// HTTP timeout for the automatic background push.
pub const AUTOPUSH_TIMEOUT_SECS: u64 = 2;

/// Default HTTP timeout for an explicit `fleet` command.
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;

fn config() -> Result<Config, String> {
    resolve_config(&|k| std::env::var(k).ok())
}

fn fail(msg: &str) -> i32 {
    let _ = writeln!(std::io::stderr(), "{msg}");
    1
}

/// Collect this machine's snapshot and upsert its row.
pub fn push(timeout_secs: u64) -> i32 {
    let config = match config() {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let snap = crate::fleet::collect();
    let store = Store {
        config,
        http: &UreqHttp,
        timeout: Duration::from_secs(timeout_secs.max(1)),
    };
    match store.push(&snap) {
        Ok(()) => 0,
        Err(e) => fail(&format!("fleet push: {e}")),
    }
}

fn summaries() -> Result<Vec<Summary>, String> {
    let config = config()?;
    let store = Store {
        config,
        http: &UreqHttp,
        timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
    };
    let now = crate::gate::unix_now();
    let rows = store.list().map_err(|e| format!("fleet: {e}"))?;
    Ok(rows.iter().map(|r| summarize(r, now)).collect())
}

/// Every machine's latest snapshot: a table, or JSON.
pub fn show(json: bool) -> i32 {
    let rows = match summaries() {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
    } else if rows.is_empty() {
        return fail(
            "fleet: no machine has pushed yet; run `claudecat fleet push` on each machine",
        );
    } else {
        print!("{}", render_table(&rows));
    }
    0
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

/// Hosts ordered by fitness for a new job; exit 1 when none is fit.
pub fn pick_cmd(
    kind: Option<Pool>,
    need_mb: Option<u64>,
    need_load: Option<f64>,
    json: bool,
) -> i32 {
    let (need, notice) = need_of(kind, need_mb, need_load);
    if let Some(notice) = notice {
        let _ = writeln!(std::io::stderr(), "{notice}");
    }
    let rows = match summaries() {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let fit = pick(&rows, need);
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
            println!(
                "{} load_headroom={:.2} mem_headroom_mb={} load={:.2}/{:.2}",
                p.host, p.load_headroom, p.mem_headroom_mb, p.load_1m, p.max_load
            );
        }
    }
    0
}

/// A store for an explicit `fleet` command, with the default timeout.
fn open_store() -> Result<Store<'static, UreqHttp>, String> {
    Ok(Store {
        config: config()?,
        http: &UreqHttp,
        timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
    })
}

/// Run `f` against Turso. A config problem prints as it is (the NO_CONFIG message); a failing
/// statement prints as `fleet <what>: ...`.
fn with_store<T>(
    what: &str,
    f: impl FnOnce(&Store<'static, UreqHttp>) -> Result<T, String>,
) -> Result<T, String> {
    let store = open_store()?;
    f(&store).map_err(|e| format!("fleet {what}: {e}"))
}

/// The host a command names: `.` is this machine, anything else is stored as given.
fn host_arg(host: &str) -> Result<String, String> {
    if host == "." {
        crate::host::resolve_host()
            .ok_or_else(|| "cannot determine this machine's host name for `.`".to_owned())
    } else {
        check_key("host", host).map(|()| host.to_owned())
    }
}

/// `updated_at`, the same clock `fleet push` stamps `collected_at` with.
fn now() -> String {
    crate::fleet::rfc3339_utc(crate::gate::unix_now())
}

/// Every desired session, or only one host's: a table, or JSON.
pub fn sessions_cmd(host: Option<String>, json: bool) -> i32 {
    let host = match host.map(|h| host_arg(&h)).transpose() {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet sessions: {e}")),
    };
    let rows = match with_store("sessions", |s| s.list_sessions(host.as_deref())) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
    } else if rows.is_empty() {
        return fail(
            "fleet sessions: none recorded; add one with `claudecat fleet sessions set <host> <session> --dir D --name N`",
        );
    } else {
        print!("{}", render_sessions_table(&rows));
    }
    0
}

/// Create or replace one desired session. The row is replaced whole, so a session disabled with
/// `--disable` is enabled again by a later `set` without it.
pub fn sessions_set(
    host: &str,
    session: &str,
    dir: &str,
    name: &str,
    start: Start,
    extra: &str,
    disable: bool,
) -> i32 {
    let what = "sessions set";
    let valid = check_key("SESSION", session)
        .and_then(|()| check_non_empty("--name", name))
        .and_then(|()| check_non_empty("--dir", dir))
        .and_then(|()| host_arg(host));
    let row = SessionRow {
        host: match valid {
            Ok(h) => h,
            Err(e) => return fail(&format!("fleet {what}: {e}")),
        },
        session: session.to_owned(),
        dir: dir.to_owned(),
        name: name.to_owned(),
        start,
        extra: extra.to_owned(),
        enabled: !disable,
        updated_at: now(),
    };
    if let Err(e) = with_store(what, |s| s.upsert_session(&row)) {
        return fail(&e);
    }
    let extra = if row.extra.is_empty() {
        String::new()
    } else {
        format!(" extra='{}'", row.extra)
    };
    println!(
        "saved: {} {} start={} dir='{}' name='{}'{extra} enabled={}",
        row.host,
        row.session,
        row.start.as_str(),
        row.dir,
        row.name,
        u8::from(row.enabled)
    );
    0
}

/// Delete one desired session. That stops future automatic starts only: a tmux session that is
/// running now keeps running.
pub fn sessions_rm(host: &str, session: &str) -> i32 {
    let what = "sessions rm";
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

/// Every known host and how it is reached: a table, or JSON.
pub fn hosts_cmd(json: bool) -> i32 {
    let rows = match with_store("hosts", |s| s.list_hosts()) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
    } else if rows.is_empty() {
        return fail(
            "fleet hosts: none recorded; add one with `claudecat fleet hosts set <host> local`",
        );
    } else {
        print!("{}", render_hosts_table(&rows));
    }
    0
}

/// Record how a host is reached: `local`, or `user@host[:port]`.
pub fn hosts_set(host: &str, ssh: &str) -> i32 {
    let what = "hosts set";
    let row = HostRow {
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
    // No config means this machine is not part of the fleet: do not even fork.
    if !due(last, now) || config().is_err() {
        return;
    }
    // Stamp before spawning, so a failing push is retried a minute later, not on every command.
    let _ = crate::data_dir::write_atomic(&stamp, &format!("{now}\n"));
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let spawned = std::process::Command::new(exe)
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
}
