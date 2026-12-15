//! Read-only project lease for coordinator show. A cort session ID is
//! independent of the tmux session name, even on the same host.
use crate::fleet_sessions::{printable, Listed, Squad};
use crate::fleet_tmux::{run_bounded, BoundedOutcome};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Deserialize)]
struct Report {
    project_id: String,
    holders: Vec<Holder>,
}

#[derive(Deserialize, Serialize)]
struct Holder {
    role: String,
    state: String,
    session: String,
    host: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    expires_at: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Lease<'a> {
    role: &'a str,
    status: &'static str,
    project_id: Option<String>,
    holder: Option<Holder>,
    flagship_host_match: Option<bool>,
}

impl Lease<'_> {
    pub(crate) fn line(&self) -> String {
        let mut line = format!("cort 租約 {}: {}", printable(self.role), self.status);
        if let Some(h) = &self.holder {
            let relation = match self.flagship_host_match {
                Some(true) => "與旗艦同機，pane 未確認",
                Some(false) => "與旗艦不同機",
                None => "無法比對旗艦主機",
            };
            line.push_str(&format!(
                " {} host={} session={} ({relation})",
                printable(&h.state),
                printable(h.host.as_deref().unwrap_or("-")),
                printable(&h.session)
            ));
        }
        line
    }
}

fn parse<'a>(out: &str, role: &'a str, flagship: Option<&str>) -> Option<Lease<'a>> {
    let report: Report = serde_json::from_str(out).ok()?;
    if report.project_id.is_empty() {
        return None;
    }
    let mut candidates = report.holders.into_iter().filter(|h| h.role == role);
    let holder = candidates.next();
    if candidates.next().is_some()
        || holder
            .as_ref()
            .is_some_and(|h| h.session.is_empty() || h.state.is_empty())
    {
        return None;
    }
    let host = holder
        .as_ref()
        .and_then(|h| h.host.as_deref())
        .filter(|s| !s.is_empty());
    Some(Lease {
        role,
        status: if holder.is_some() {
            "reported"
        } else {
            "unheld"
        },
        project_id: Some(report.project_id),
        flagship_host_match: host.zip(flagship).map(|(a, b)| a == b),
        holder,
    })
}

pub(crate) fn read<'a>(
    root: &str,
    role: &'a str,
    flagship: Option<&str>,
    budget: Duration,
) -> Lease<'a> {
    let program = crate::gate::cort_program();
    let result = run_bounded(
        &program.to_string_lossy(),
        &["role", "who", "--root", root, "--format", "json"],
        budget,
    );
    let status = match result {
        BoundedOutcome::Ran(code, out) if code.success() => {
            if let Some(lease) = parse(&out, role, flagship) {
                return lease;
            }
            "invalid-response"
        }
        BoundedOutcome::NotFound => "not-installed",
        _ => "probe-failed",
    };
    Lease {
        role,
        status,
        project_id: None,
        holder: None,
        flagship_host_match: None,
    }
}

// Never fall back to the caller's cwd. Patrol often runs outside any squad repo.
pub(crate) fn project(rows: &[Listed], squad: &str, me: &str) -> Option<String> {
    let mut roots = std::collections::BTreeSet::new();
    for row in rows
        .iter()
        .filter(|r| r.host == me && r.squad.as_deref() == Some(squad))
    {
        let dir = row.dir.as_deref()?;
        let path = std::path::PathBuf::from(crate::fleet_sessions::expand(
            dir,
            &crate::fleet_cmd::home().ok()?,
        ));
        if !path.is_absolute() || !path.is_dir() {
            return None;
        }
        roots.insert(path.canonicalize().ok()?);
    }
    if roots.len() != 1 {
        return None;
    }
    roots.pop_first()?.into_os_string().into_string().ok()
}

pub(crate) fn warning(squad: &Squad, stale: bool, lease: Option<&Lease<'_>>) -> Option<String> {
    let f = squad.flagship.as_ref()?;
    let live = lease.and_then(|l| {
        let h = l.holder.as_ref()?;
        let host = h.host.as_deref().filter(|s| !s.is_empty())?;
        (h.state == "live").then_some((l.role, host))
    });
    let mut reasons = Vec::new();
    if f.enabled == Some(false) {
        reasons.push("已停用".to_owned());
    }
    if stale {
        reasons.push("主機快照過期 (stale)".to_owned());
    }
    if let Some((role, host)) = live {
        if host != f.host {
            reasons.push(format!(
                "與 cort {} 所在主機 {} 不一致",
                printable(role),
                printable(host)
            ));
        }
    }
    if reasons.is_empty() {
        return None;
    }
    let mut line = format!(
        "警示：小隊 {} 旗艦 {}/{} {}",
        printable(&squad.squad),
        printable(&f.host),
        printable(&f.session),
        reasons.join("，")
    );
    // Only print a pasteable command for an unambiguous, enabled destination.
    let safe = |s: &str| {
        !s.is_empty()
            && !s.starts_with('-')
            && s != "."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if let Some((_, host)) = live {
        let mut targets = squad
            .members
            .iter()
            .filter(|m| m.host == host && m.enabled == Some(true));
        if let (Some(m), None) = (targets.next(), targets.next()) {
            if (host != f.host || (f.enabled == Some(false) && !stale))
                && !squad.members.iter().any(|m| m.flagship)
                && safe(host)
                && safe(&m.session)
                && safe(&squad.squad)
                && crate::fleet_sessions::parse_squad(&squad.squad).is_ok()
            {
                line.push_str(&format!(
                    " → claudecat fleet coordinator transfer --squad {} --to {}/{}",
                    squad.squad, host, m.session
                ));
                return Some(line);
            }
        }
    }
    line.push_str("。請先核對目標：claudecat fleet sessions");
    Some(line)
}

pub(crate) fn warnings(
    rows: &[Listed],
    squads: &[Squad],
    stale: impl Fn(&str) -> bool,
) -> Vec<String> {
    let me = crate::host::resolve_host().unwrap_or_default();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    squads
        .iter()
        .filter_map(|s| {
            let host = &s.flagship.as_ref()?.host;
            let lease = project(rows, &s.squad, &me).and_then(|root| {
                let budget = deadline.checked_duration_since(std::time::Instant::now())?;
                Some(read(&root, "coordinator", Some(host), budget))
            });
            warning(s, stale(host), lease.as_ref())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_role_is_distinct_from_invalid_or_ambiguous_data() {
        let row = serde_json::json!({"role":"dev","session":"abc","state":"live","host":null});
        let out = serde_json::json!({"project_id":"p","holders":[row]}).to_string();
        assert_eq!(parse(&out, "coordinator", None).unwrap().status, "unheld");
        assert_eq!(
            parse(&out, "dev", Some("gpu")).unwrap().flagship_host_match,
            None
        );
        let duplicate = serde_json::json!({"project_id":"p","holders":[row,row]}).to_string();
        for bad in ["{}", "not json", &duplicate] {
            assert!(parse(bad, "dev", None).is_none());
        }
    }

    #[test]
    fn different_host_and_control_characters_are_visible_safely() {
        let out = serde_json::json!({"project_id":"p","holders":[
            {"role":"dev","session":"abc\nxyz","state":"live","host":"gpu"}
        ]})
        .to_string();
        let lease = parse(&out, "dev", Some("nuc")).unwrap();
        assert_eq!(lease.flagship_host_match, Some(false));
        assert_eq!(lease.line().lines().count(), 1);
        assert!(lease.line().contains("與旗艦不同機"));
    }
}
