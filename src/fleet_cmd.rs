//! The `claudecat fleet` subcommands.
use crate::fleet_allow::{allow_path, load_allow, Allow};
use crate::fleet_sessions::{
    check_key, check_row, check_ssh, doubled_flagships, note_aib, parse_env, printable,
    render_hosts_json, render_hosts_table, render_sessions_table, sessions_lines, squad_lines,
    squads, Doubled, HostRow, Membership, SessionRow, Start, OLD_SESSIONS_TABLE, UNIQUE_FAILED,
};
use crate::fleet_store::{resolve_config, Config, Store, UreqHttp};
use crate::fleet_view::{
    format_age, pick, render_table, render_tools_table, stale_secs, summarize, Need, PickAsk, Pool,
    Routes, Summary,
};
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

pub(crate) fn fail(msg: &str) -> i32 {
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
fn fleet_squads() -> Vec<crate::fleet_sessions::Squad> {
    match with_store("squads", |s| s.squad_rows()) {
        Ok((rows, doubled)) => {
            warn_doubled("fleet", &doubled);
            squads(&rows)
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

/// Every machine's latest snapshot: a table, or JSON. The JSON is the array of hosts it always
/// was, each row gaining a `supervisor` object; the squads are in the table's lines only, and
/// in `fleet sessions --json`. Above the table stands the supervisor line (`fleet_afk`).
pub fn show(json: bool) -> i32 {
    let rows = match summaries() {
        Ok(r) if r.is_empty() => r,
        Ok(r) => with_nicks(r),
        Err(e) => return fail(&e),
    };
    if json {
        let now = crate::gate::unix_now();
        let supervisor = crate::fleet_afk::read_at(now);
        println!("{}", fleet_json(&rows, &supervisor, now));
    } else if rows.is_empty() {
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
        for line in squad_lines(&fleet_squads()) {
            println!("{line}");
        }
        print!("{}", render_table(&rows));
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
    let rows = match summaries() {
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
fn now() -> String {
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
fn allow(home: &str) -> Result<Allow, String> {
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
pub fn sessions_cmd(host: Option<String>, squad: Option<String>, json: bool) -> i32 {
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
    let (mut lines, mut undesired) = sessions_lines(&rows, snapshots.as_deref());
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
    // a group is never guessed from the session's name: an enabled, valid row without one is
    // said. An invalid row is not: ensure would not start it, so it has no group to miss.
    for row in rows
        .iter()
        .filter(|r| r.state == "ok" && r.enabled == Some(true))
    {
        if row.group.is_none() {
            let _ = writeln!(
                std::io::stderr(),
                "fleet sessions: {}/{} has no group; give one with `claudecat fleet sessions set … --group <name>` (`set` replaces the whole row)",
                printable(&row.host),
                printable(&row.session)
            );
        }
    }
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
        print!("{}", render_sessions_table(&lines, now));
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
        squad: given.squad,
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
fn flagship_taken(what: &str, squad: &str, host: &str, session: &str) -> String {
    let (host, session) = (printable(host), printable(session));
    format!(
        "fleet {what}: squad {squad} already has a flagship: {host}/{session}; make that row a member first (`claudecat fleet sessions set {host} {session} … --squad {squad}` without --flagship), then set this one"
    )
}

/// Delete one desired session. That stops future automatic starts only: a tmux session that is
/// running now keeps running. The key is taken as given, so a row that breaks a rule can go.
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

/// Every machine's codex, turso and wrangler versions and login states, or only one host's
/// (`.` is this machine): a table, or JSON. A host that has not pushed, or no machine at all, is
/// exit 1 with the remedy, as `hosts` answers an empty store.
pub fn tools_cmd(host: Option<String>, json: bool) -> i32 {
    let host = match host.map(|h| host_arg(&h)).transpose() {
        Ok(h) => h,
        Err(e) => return fail(&format!("fleet tools: {e}")),
    };
    let rows = match summaries() {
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
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
    } else {
        print!("{}", render_tools_table(&rows));
    }
    0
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
