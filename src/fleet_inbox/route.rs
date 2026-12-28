//! Local delivery identity, independent of the launch window and attached client.
use crate::{
    data_dir,
    fleet_actual::pane_program,
    fleet_proc::{ProcSnapshot, ProcTree},
    fleet_sessions::{expand, SessionRow},
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) const FORMAT:&str="#{pid}|#{session_created}|#{session_name}|#{session_id}|#{window_id}|#{pane_id}|#{pane_pid}|#{pane_dead}|#{pane_current_command}|#{pane_current_path}|#{window_name}";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Target {
    host: String,
    session: String,
    server: u32,
    created: u64,
    session_id: String,
    window_id: String,
    pub pane: String,
    pub pane_pid: u32,
    pub program: String,
    pub pid: u32,
    pub cwd: PathBuf,
    pub window: String,
}
impl Target {
    /// The same seat: the program in the pane it was chosen in. A claude restarted there is another
    /// process (`pid`) and still the one that was chosen; the pane made again is not.
    fn matches(&self, other: &Self) -> bool {
        // Window names can change on focus. Only the tmux IDs are identities.
        let mut copy = self.clone();
        copy.window.clone_from(&other.window);
        copy.pid = other.pid;
        copy == *other
    }

    /// Whether the pane, the shell in it with it, is not among `panes` (id, `pane_pid`), all those of
    /// the server `server`. After a reboot the server's pid and the ids are often those of before.
    fn gone(&self, server: u32, panes: &[(&str, u32)]) -> bool {
        self.server != server || !panes.contains(&(self.pane.as_str(), self.pane_pid))
    }

    /// Whether a binding of this target gives way to `new`, the row's claude as ensure has just
    /// started it: only where its pane is gone, and it was of the row's own window and of the
    /// program ensure starts. Any other is a person's choice, and is left.
    fn replaced_by(&self, new: &Self, row: &SessionRow, panes: &[(&str, u32)]) -> bool {
        self.host == new.host
            && self.session == new.session
            && self.program == new.program
            && row.window.as_ref().is_none_or(|w| *w == self.window)
            && self.gone(new.server, panes)
    }
}
#[derive(Serialize, Deserialize)]
struct Binding {
    explicit: bool,
    target: Target,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Route {
    pub candidates: Vec<Target>,
    pub target: Option<Target>,
    pub reason: String,
}

fn inventory(
    raw: &str,
    row: &SessionRow,
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
) -> Result<Vec<Target>, String> {
    let mut found = vec![];
    let bad = "invalid tmux inventory";
    for line in raw.lines() {
        let f: Vec<_> = line.split('|').collect();
        if f.len() != 11 || f[2] != row.session || line.chars().any(char::is_control) {
            return Err(bad.into());
        }
        if f[7] == "1" || !matches!(f[8], "codex" | "claude" | "node") {
            continue;
        }
        let pane_pid = f[6].parse().map_err(|_| bad)?;
        let program = pane_program(tree, procs, &[pane_pid]);
        let Some(program) = program.filter(|p| matches!(p.as_str(), "claude" | "codex")) else {
            if f[8] == "node"
                && procs
                    .foreground_pid(pane_pid)
                    .is_some_and(|pid| tree.program_hint(pid).is_some())
            {
                continue;
            }
            return Err("foreground identity unknown".into());
        };
        let pid = procs.foreground_pid(pane_pid).unwrap_or(pane_pid);
        if f[7] != "0" || procs.comm(pid) != Some(f[8]) || !procs.is_foreground(pid) {
            return Err("foreground changed".into());
        }
        found.push(Target {
            host: row.host.clone(),
            session: row.session.clone(),
            server: f[0].parse().map_err(|_| bad)?,
            created: f[1].parse().map_err(|_| bad)?,
            session_id: f[3].into(),
            window_id: f[4].into(),
            pane: f[5].into(),
            pane_pid,
            program,
            pid,
            cwd: f[9].into(),
            window: f[10].into(),
        });
    }
    Ok(found)
}

pub(crate) fn path(dir: &Path, session: &str) -> PathBuf {
    dir.join(format!("inbox-target-{session}.json"))
}

pub(super) fn bound_label(dir: &Path, row: &SessionRow) -> Option<String> {
    let b: Binding = super::ops::read_file(&path(dir, &row.session))?;
    let t = b.target;
    (t.host == row.host
        && t.session == row.session
        && matches!(t.program.as_str(), "codex" | "claude")
        && t.pane.strip_prefix('%')?.parse::<u32>().is_ok())
    .then(|| format!("{}/{}", t.pane, t.program))
}

/// The one delivery target of `candidates`. An explicit binding may be of any window. Without
/// one, a row that names a `window` chooses among that window's candidates alone, so that a
/// claude somebody started in another window neither takes the delivery nor makes it
/// `ambiguous`; `candidates` still lists them all. The target is the process there now: whoever
/// read the pane before compares its `pid` before typing.
fn choose(
    candidates: Vec<Target>,
    project: &Path,
    window: Option<&str>,
    binding: Option<&Binding>,
) -> Route {
    let mut result = Route {
        candidates,
        target: None,
        reason: "no-candidate".into(),
    };
    let pick = match binding {
        Some(b) if b.explicit => result.candidates.iter().find(|p| p.matches(&b.target)),
        _ => {
            let mut own = result
                .candidates
                .iter()
                .filter(|p| window.is_none_or(|w| w == p.window));
            match (own.next(), own.next()) {
                (one, None) => one,
                _ => {
                    result.reason = "ambiguous".into();
                    return result;
                }
            }
        }
    };
    if binding.is_some_and(|b| pick.is_none_or(|p| !p.matches(&b.target))) {
        result.reason = "target-changed".into();
    } else if let Some(p) = pick {
        if !project.is_absolute() || p.cwd.canonicalize().ok().as_deref() != Some(project) {
            result.reason = "project-mismatch".into()
        } else {
            result.target = Some(p.clone());
            result.reason = if binding.is_some_and(|b| b.explicit) {
                "explicit"
            } else {
                "unique"
            }
            .into()
        }
    }
    result
}
pub(super) enum Mode<'a> {
    Inspect,
    Pin(&'a str),
    Clear,
    Patrol,
}

/// The lock every change of the binding `file` is made under.
fn lock(dir: &Path, file: &Path) -> Result<crate::fleet_ensure::Lock, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    crate::fleet_ensure::take_lock(&file.with_extension("lock"))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "target busy".into())
}
fn stored(file: &Path) -> Result<Option<Binding>, String> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| "invalid binding, use target --clear --apply".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}
fn store(file: &Path, b: &Binding) -> Result<(), String> {
    data_dir::write_atomic(file, &serde_json::to_string(b).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

/// `apply` is what may write: a pin, a clearing, the first target a patrol sees, and the new
/// `pid` of a bound target that was restarted in its pane.
pub(super) fn resolve(
    row: &SessionRow,
    home: &str,
    dir: &Path,
    candidates: Vec<Target>,
    mode: Mode,
    apply: bool,
) -> Result<Route, String> {
    if !super::safe_name(&row.session) {
        return Err("invalid session".into());
    }
    let file = path(dir, &row.session);
    let _lock = if apply { Some(lock(dir, &file)?) } else { None };
    let project = match PathBuf::from(expand(&row.dir, home)).canonicalize() {
        Ok(dir) => dir,
        Err(_) if matches!(mode, Mode::Clear) => PathBuf::new(),
        Err(_) => return Err("project unavailable".into()),
    };
    let binding = match mode {
        Mode::Pin(id) => Some(Binding {
            explicit: true,
            target: candidates
                .iter()
                .find(|p| p.pane == id)
                .ok_or("no matching foreground Claude/Codex pane")?
                .clone(),
        }),
        Mode::Clear => None,
        _ => stored(&file)?,
    };
    if matches!(mode, Mode::Patrol) && !apply && binding.is_none() {
        return Err("binding changed while reading board".into());
    }
    // a binding nobody pinned, of a window that is not the row's, is as though not there
    let binding = binding.filter(|b| {
        b.explicit || matches!(mode, Mode::Pin(_)) || {
            row.window.as_ref().is_none_or(|w| *w == b.target.window)
        }
    });
    let route = choose(
        candidates,
        &project,
        row.window.as_deref(),
        binding.as_ref(),
    );
    if apply {
        match mode {
            Mode::Clear => match fs::remove_file(file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
                _ => {}
            },
            Mode::Inspect => {}
            Mode::Patrol if binding.is_some() => {
                if let (Some(mut b), Some(now)) = (binding, &route.target) {
                    if b.target.pid != now.pid {
                        b.target.pid = now.pid;
                        store(&file, &b)?;
                    }
                }
            }
            _ => {
                if let Some(target) = route.target.clone() {
                    let b = Binding {
                        explicit: matches!(mode, Mode::Pin(_)),
                        target,
                    };
                    store(&file, &b)?;
                } else if matches!(mode, Mode::Pin(_)) {
                    return Err(route.reason);
                }
            }
        }
    }
    Ok(route)
}
/// tmux answered and has no such session.
pub(super) const NO_SESSION: &str = "tmux session unavailable";

pub(super) fn local(row: &SessionRow, mode: Mode, apply: bool) -> Result<Route, String> {
    use crate::fleet_tmux::{run_bounded, BoundedOutcome};
    let raw = match run_bounded(
        "tmux",
        &[
            "list-panes",
            "-s",
            "-t",
            &format!("={}", row.session),
            "-F",
            FORMAT,
        ],
        std::time::Duration::from_secs(3),
    ) {
        BoundedOutcome::Ran(s, out) if s.success() => out,
        _ if matches!(mode, Mode::Clear) => String::new(),
        BoundedOutcome::Ran(..) => return Err(NO_SESSION.into()),
        _ => return Err("tmux gives no answer".into()),
    };
    // SAFETY: geteuid has no preconditions.
    let tree = crate::fleet_proc::ProcFs {
        root: "/proc".into(),
        uid: unsafe { libc::geteuid() },
    };
    let candidates = inventory(&raw, row, &tree, &tree.snapshot())?;
    resolve(
        row,
        &crate::fleet_cmd::home()?,
        &data_dir::data_dir(),
        candidates,
        mode,
        apply,
    )
}

pub(crate) fn patrol(
    env: &crate::fleet_ensure::Env,
    row: &SessionRow,
    procs: &ProcSnapshot,
    initial: bool,
) -> Result<Option<Target>, String> {
    let Some(raw) = env.tmux.inbox_inventory(&row.session)? else {
        return Ok(None);
    };
    if env.self_host.as_deref() != Some(&row.host) {
        return Err("host mismatch".into());
    }
    let candidates = inventory(&raw, row, env.procs, procs)?;
    let r = resolve(
        row,
        &env.home,
        &env.paths.data_dir,
        candidates,
        Mode::Patrol,
        initial,
    )?;
    r.target.map(Some).ok_or_else(|| {
        format!(
            "{}; use fleet inbox target --session {} --pane %ID",
            r.reason, row.session
        )
    })
}

/// Why a patrol skipped the row, where it is one that lasts until somebody chooses a pane
/// (`patrol`'s `Err`); `None` for any other, which says nothing of the target.
pub(crate) fn needs_choice(why: &str) -> Option<&'static str> {
    ["target-changed", "ambiguous", "project-mismatch"]
        .into_iter()
        .find(|reason| why.split(';').next() == Some(reason))
}

/// The binding of `row` moved to the pane ensure has just started the claude `pid` in, where the
/// one stored is stale (`Target::replaced_by`), `explicit` kept: the pane, or `None` where there
/// was nothing to move. A binding of a pane that is still there is never looked at further.
pub(crate) fn follow_start(
    env: &crate::fleet_ensure::Env,
    row: &SessionRow,
    pid: u32,
) -> Result<Option<String>, String> {
    if !super::safe_name(&row.session) {
        return Err("invalid session".into());
    }
    let dir = &env.paths.data_dir;
    let file = path(dir, &row.session);
    if stored(&file)?.is_none() {
        return Ok(None);
    }
    // everything is read under the lock: a pin made meanwhile is of a pane these readings may lack
    let _lock = lock(dir, &file)?;
    let Some(old) = stored(&file)? else {
        return Ok(None);
    };
    let server = env.tmux.server_pid()?.ok_or("tmux gives no answer")?;
    let panes = env.tmux.panes()?;
    let panes: Vec<(&str, u32)> = panes
        .iter()
        .map(|p| (p.pane_id.as_str(), p.pane_pid))
        .collect();
    if !old.target.gone(server, &panes) {
        return Ok(None);
    }
    let Some(raw) = env.tmux.inbox_inventory(&row.session)? else {
        return Ok(None);
    };
    let procs = env.procs.snapshot();
    let mut own = inventory(&raw, row, env.procs, &procs)?
        .into_iter()
        .filter(|t| procs.is_below(pid, t.pane_pid));
    let (Some(new), None) = (own.next(), own.next()) else {
        return Err("the started pane cannot be told".into());
    };
    // a reading of the panes that lacks the new one cannot say that the old one is gone
    if new.gone(server, &panes) {
        return Err("tmux panes changed".into());
    }
    if !old.target.replaced_by(&new, row, &panes) {
        return Ok(None);
    }
    let project = PathBuf::from(expand(&row.dir, &env.home));
    if new.cwd.canonicalize().ok() != Some(project.canonicalize().map_err(|e| e.to_string())?) {
        return Err("project-mismatch".into());
    }
    let pane = new.pane.clone();
    store(
        &file,
        &Binding {
            explicit: old.explicit,
            target: new,
        },
    )?;
    Ok(Some(pane))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_choice_checks_project_server_and_process_even_with_identical_window_names() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let target = Target {
            host: "gpu".into(),
            session: "ccgpu".into(),
            server: 1,
            created: 2,
            session_id: "$1".into(),
            window_id: "@2".into(),
            pane: "%6".into(),
            pane_pid: 3,
            program: "codex".into(),
            pid: 4,
            cwd: dir.clone(),
            window: "claude".into(),
        };
        let other = Target {
            pane: "%7".into(),
            window_id: "@3".into(),
            program: "claude".into(),
            ..target.clone()
        };
        let pinned = Binding {
            explicit: true,
            target: target.clone(),
        };
        let both = vec![other, target.clone()];
        assert_eq!(choose(both.clone(), &dir, None, None).reason, "ambiguous");
        assert_eq!(
            choose(both, &dir, None, Some(&pinned)).target,
            Some(target.clone())
        );
        let renamed = Target {
            window: "zsh".into(),
            ..target.clone()
        };
        assert_eq!(
            choose(vec![renamed], &dir, None, Some(&pinned)).reason,
            "explicit"
        );
        let moved = Target {
            cwd: dir.parent().unwrap().to_path_buf(),
            ..target.clone()
        };
        assert_eq!(
            choose(vec![moved.clone()], &dir, None, None).reason,
            "project-mismatch"
        );
        let binding = |explicit| Binding {
            explicit,
            target: target.clone(),
        };
        // the same seat with another process: restarted, chosen or only remembered
        for (explicit, reason) in [(true, "explicit"), (false, "unique")] {
            let restarted = Target {
                pid: 99,
                ..target.clone()
            };
            let r = choose(
                vec![restarted.clone()],
                &dir,
                None,
                Some(&binding(explicit)),
            );
            assert_eq!((r.target, r.reason.as_str()), (Some(restarted), reason));
        }
        let t = || target.clone();
        #[rustfmt::skip]
        let others = [
            ("cwd", moved),
            ("host", Target { host: "red".into(), ..t() }),
            ("session", Target { session: "other".into(), ..t() }),
            ("server", Target { server: 99, ..t() }),
            ("created", Target { created: 99, ..t() }),
            ("session_id", Target { session_id: "$9".into(), ..t() }),
            ("window_id", Target { window_id: "@9".into(), ..t() }),
            ("pane", Target { pane: "%9".into(), ..t() }),
            ("pane_pid", Target { pane_pid: 99, ..t() }),
            ("program", Target { program: "claude".into(), ..t() }),
        ];
        for (field, changed) in others {
            for explicit in [true, false] {
                let r = choose(vec![changed.clone()], &dir, None, Some(&binding(explicit)));
                assert_eq!(
                    (r.reason.as_str(), r.target),
                    ("target-changed", None),
                    "{field}"
                );
            }
        }
    }

    fn row(dir: &Path, window: Option<&str>) -> SessionRow {
        SessionRow {
            host: "gpu".into(),
            session: "ccgpu".into(),
            window: window.map(str::to_owned),
            dir: dir.to_str().unwrap().into(),
            name: "n".into(),
            start: crate::fleet_sessions::Start::Continue,
            launcher: "claude".into(),
            args: vec![],
            env: Default::default(),
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: vec![],
            on_demand: false,
            enabled: true,
            updated_at: "2026-11-29T00:00:00Z".into(),
            squad: None,
        }
    }
    fn target(dir: &Path) -> Target {
        Target {
            host: "gpu".into(),
            session: "ccgpu".into(),
            server: 1,
            created: 2,
            session_id: "$1".into(),
            window_id: "@2".into(),
            pane: "%6".into(),
            pane_pid: 3,
            program: "claude".into(),
            pid: 4,
            cwd: dir.into(),
            window: "claude".into(),
        }
    }

    #[test]
    fn only_a_patrol_that_may_write_stores_the_pid_of_a_restarted_target() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        for explicit in [true, false] {
            let file = path(&dir, "ccgpu");
            let bound = Binding {
                explicit,
                target: target(&dir),
            };
            store(&file, &bound).unwrap();
            let before = fs::read(&file).unwrap();
            let now = Target {
                pid: 99,
                window: "zsh".into(),
                ..target(&dir)
            };
            let ask = |mode, apply| {
                let r = resolve(&row(&dir, None), "/", &dir, vec![now.clone()], mode, apply);
                assert_eq!(r.unwrap().target, Some(now.clone()));
            };
            ask(Mode::Inspect, false);
            ask(Mode::Patrol, false);
            assert_eq!(fs::read(&file).unwrap(), before);
            ask(Mode::Patrol, true);
            let after = stored(&file).unwrap().unwrap();
            assert_eq!(after.explicit, explicit);
            let expected = Target {
                pid: 99,
                ..target(&dir)
            };
            assert_eq!(after.target, expected, "nothing but the pid");
        }
    }

    #[test]
    fn a_binding_gives_way_to_a_start_only_from_a_lost_pane_of_the_rows_window_and_program() {
        let dir = Path::new("/work");
        let new = Target {
            pane: "%9".into(),
            window_id: "@9".into(),
            pane_pid: 30,
            pid: 40,
            ..target(dir)
        };
        let own = row(dir, Some("claude"));
        let old = target(dir);
        assert!(old.replaced_by(&new, &own, &[("%9", 30)]));
        assert!(
            !old.replaced_by(&new, &own, &[("%6", 3), ("%9", 30)]),
            "still there"
        );
        // a reboot that gave the server and the pane the numbers of before, with another shell
        assert!(old.replaced_by(&new, &own, &[("%6", 5), ("%9", 30)]));
        let rebooted = Target {
            server: 7,
            ..new.clone()
        };
        assert!(old.replaced_by(&rebooted, &own, &[("%6", 3), ("%9", 30)]));
        let dev = Target {
            window: "dev".into(),
            ..target(dir)
        };
        assert!(!dev.replaced_by(&new, &own, &[("%9", 30)]));
        assert!(dev.replaced_by(&new, &row(dir, None), &[("%9", 30)]));
        let t = || target(dir);
        #[rustfmt::skip]
        let others = [
            Target { program: "codex".into(), ..t() },
            Target { host: "red".into(), ..t() },
            Target { session: "other".into(), ..t() },
        ];
        for other in others {
            assert!(!other.replaced_by(&new, &own, &[("%9", 30)]), "{other:?}");
        }
    }

    #[test]
    fn only_a_reason_that_waits_for_a_choice_is_told_of() {
        for (why, found) in [
            ("target-changed; use x", Some("target-changed")),
            ("ambiguous; use x", Some("ambiguous")),
            ("project-mismatch; use x", Some("project-mismatch")),
            ("no-candidate; use x", None),
            ("foreground changed", None),
            ("target busy", None),
        ] {
            assert_eq!(needs_choice(why), found);
        }
    }
}
