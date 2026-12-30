//! Which other machines have room, said where the gate denies a job on this one (#60). Read from
//! what each last reported, without ssh; a denial waits a few seconds for it at most.

use crate::fleet_store::{Store, UreqHttp};
use crate::fleet_view::{
    format_age, pick, summarize_with_report_stale, Pick, PickAsk, Pool, Routes,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(2);
const SHOWN: usize = 3;

/// The line to print; `None` on a machine that is in no fleet.
pub(crate) fn line(compiles: bool) -> Option<String> {
    let store = Store {
        config: crate::fleet_cmd::config().ok()?,
        http: &UreqHttp,
        timeout: TIMEOUT,
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let project = project_checkout(home.as_deref());
    let need = if compiles { Pool::Gradle } else { Pool::Other }.need();
    let me = crate::host::resolve_host();
    let found = store.list().and_then(|rows| {
        let hosts = store.list_hosts()?;
        let now = crate::gate::unix_now();
        let stale_secs = crate::fleet_settings::DEFAULT_REPORT_STALE_MIN * 60;
        let rows: Vec<_> = rows
            .iter()
            .map(|r| summarize_with_report_stale(r, now, stale_secs))
            .filter(|r| Some(&r.host) != me.as_ref())
            .collect();
        let ask = |checkouts: Vec<String>| PickAsk {
            checkouts,
            caps: Vec::new(),
            host_caps: Default::default(),
            need,
            stale_secs,
            routes: Routes::known(
                me.clone(),
                hosts
                    .iter()
                    .filter(|h| h.row().is_some())
                    .map(|h| h.host.clone()),
            ),
            routable_only: true,
            fresh_only: true,
        };
        let with_project = project
            .iter()
            .flat_map(|p| pick(&rows, &ask(vec![p.clone()])))
            .collect();
        Ok((with_project, pick(&rows, &ask(Vec::new()))))
    });
    Some(match found {
        Ok((with_project, all)) => render(project.as_deref(), with_project, all),
        Err(_) => "gate: whether another machine has room cannot be read".to_owned(),
    })
}

/// The hosts that have the project first, each by the order `fleet pick` gives.
fn render(project: Option<&str>, with_project: Vec<Pick>, all: Vec<Pick>) -> String {
    let has = |host: &str| with_project.iter().any(|p| p.host == host);
    let hosts: Vec<String> = with_project
        .iter()
        .chain(all.iter().filter(|p| !has(&p.host)))
        .take(SHOWN)
        .map(|p| {
            let project = project
                .filter(|_| has(&p.host))
                .map_or_else(String::new, |d| format!(", has {d}"));
            format!(
                "{} ({:.1} cores, {} MB, {} ago{project})",
                crate::fleet_sessions::printable(&p.host),
                p.load_headroom,
                p.mem_headroom_mb,
                format_age(p.age_secs)
            )
        })
        .collect();
    if hosts.is_empty() {
        return "gate: no other machine has room, as last reported".to_owned();
    }
    format!(
        "gate: room elsewhere, as last reported: {}",
        hosts.join("; ")
    )
}

/// The main checkout of the project in the current directory, as `~/...`: a worktree has its
/// project's, for that is what the other machines report.
fn project_checkout(home: Option<&Path>) -> Option<String> {
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let crate::fleet_tmux::BoundedOutcome::Ran(status, out) =
        crate::fleet_tmux::run_bounded("git", &args, TIMEOUT)
    else {
        return None;
    };
    let dir = Path::new(out.trim());
    if !status.success() || !dir.ends_with(".git") {
        return None;
    }
    crate::fleet_cmd::normalize_checkout(dir.parent()?.to_str()?, home).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str, load: f64) -> Pick {
        Pick {
            caps: None,
            checkouts_known: true,
            host: name.to_owned(),
            load_headroom: load,
            mem_headroom_mb: 9000,
            cpus: None,
            mem_total_mb: None,
            load_1m: 0.0,
            max_load: 8.0,
            blocked: Vec::new(),
            idle: false,
            age_secs: 60,
            stale: false,
            route: Some(true),
        }
    }

    #[test]
    fn a_host_with_the_project_comes_first_and_three_are_shown() {
        let all = ["a", "b", "c", "d"].map(|h| host(h, 5.0)).to_vec();
        assert_eq!(
            render(Some("~/a/p"), vec![host("d", 5.0)], all),
            "gate: room elsewhere, as last reported: d (5.0 cores, 9000 MB, 1m ago, has ~/a/p); \
             a (5.0 cores, 9000 MB, 1m ago); b (5.0 cores, 9000 MB, 1m ago)"
        );
    }

    #[test]
    fn no_host_with_room_is_said() {
        assert_eq!(
            render(None, vec![], vec![]),
            "gate: no other machine has room, as last reported"
        );
    }
}
