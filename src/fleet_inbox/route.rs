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
    fn matches(&self, other: &Self) -> bool {
        // Window names can change on focus. Only the tmux IDs are identities.
        let mut copy = self.clone();
        copy.window.clone_from(&other.window);
        copy == *other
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
/// `ambiguous`; `candidates` still lists them all.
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
    let _lock = if apply {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        Some(
            crate::fleet_ensure::take_lock(&file.with_extension("lock"))
                .map_err(|e| e.to_string())?
                .ok_or("target busy")?,
        )
    } else {
        None
    };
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
        _ => match fs::read(&file) {
            Ok(bytes) => Some(
                serde_json::from_slice(&bytes)
                    .map_err(|_| "invalid binding, use target --clear --apply")?,
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        },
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
            Mode::Patrol if binding.is_some() => {}
            _ => {
                if let Some(target) = route.target.clone() {
                    let b = Binding {
                        explicit: matches!(mode, Mode::Pin(_)),
                        target,
                    };
                    data_dir::write_atomic(
                        &file,
                        &serde_json::to_string(&b).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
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
        let binding = Binding {
            explicit: true,
            target: target.clone(),
        };
        let both = vec![other, target.clone()];
        assert_eq!(choose(both.clone(), &dir, None, None).reason, "ambiguous");
        assert_eq!(
            choose(both, &dir, None, Some(&binding)).target,
            Some(target.clone())
        );
        let renamed = Target {
            window: "zsh".into(),
            ..target.clone()
        };
        assert_eq!(
            choose(vec![renamed], &dir, None, Some(&binding)).reason,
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
        for changed in [
            moved,
            Target {
                pid: 99,
                ..target.clone()
            },
            Target {
                server: 99,
                ..target.clone()
            },
            Target {
                pane_pid: 99,
                ..target
            },
        ] {
            assert_eq!(
                choose(vec![changed], &dir, None, Some(&binding)).reason,
                "target-changed"
            )
        }
    }
}
