//! The warning for a squad whose flagship cannot do its work: its row is disabled or its
//! host's snapshot is old. Roles are claudecat's own; a cort lease is one project's and says
//! nothing of a squad's flagship, so none is read here.
use crate::fleet_sessions::{printable, Squad};

/// One line for `squad`, or `None` where its flagship is enabled and its host reports.
pub(crate) fn warning(squad: &Squad, stale: bool) -> Option<String> {
    let f = squad.flagship.as_ref()?;
    let mut reasons = Vec::new();
    if f.enabled == Some(false) {
        reasons.push("已停用");
    }
    if stale {
        reasons.push("主機快照過期 (stale)");
    }
    if reasons.is_empty() {
        return None;
    }
    Some(format!(
        "警示：小隊 {} 旗艦 {}/{} {}。請先核對目標：claudecat fleet sessions",
        printable(&squad.squad),
        printable(&f.host),
        printable(&f.session),
        reasons.join("，")
    ))
}

/// [`warning`] of each squad; `stale` says whether a host's snapshot is old.
pub(crate) fn warnings(squads: &[Squad], stale: impl Fn(&str) -> bool) -> Vec<String> {
    squads
        .iter()
        .filter_map(|s| warning(s, stale(&s.flagship.as_ref()?.host)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_sessions::Member;

    fn squad(enabled: Option<bool>) -> Squad {
        let member = |host: &str, enabled, flagship| Member {
            host: host.into(),
            session: "s".into(),
            enabled,
            flagship,
        };
        Squad {
            squad: "bsr".into(),
            flagship: Some(member("nuc", enabled, true)),
            members: vec![member("gpu", Some(true), false)],
        }
    }

    #[test]
    fn a_working_flagship_and_a_squad_without_one_are_not_warned_of() {
        assert_eq!(warning(&squad(Some(true)), false), None);
        // not told is not disabled
        assert_eq!(warning(&squad(None), false), None);
        let mut none = squad(Some(true));
        none.flagship = None;
        assert_eq!(warning(&none, true), None);
        assert!(warnings(&[none], |_| true).is_empty());
    }

    #[test]
    fn disabled_and_stale_are_each_said_and_said_together() {
        let disabled = warning(&squad(Some(false)), false).unwrap();
        assert!(disabled.contains("旗艦 nuc/s 已停用。"), "{disabled}");
        let stale = warnings(&[squad(Some(true))], |host| host == "nuc");
        assert_eq!(stale.len(), 1);
        assert!(stale[0].contains("旗艦 nuc/s 主機快照過期"), "{stale:?}");
        let both = warning(&squad(Some(false)), true).unwrap();
        assert!(both.contains("已停用，主機快照過期"), "{both}");
        assert!(warnings(&[squad(Some(true))], |host| host == "gpu").is_empty());
    }

    #[test]
    fn a_name_with_a_line_break_stays_on_one_line() {
        let mut odd = squad(Some(false));
        odd.flagship.as_mut().unwrap().session = "a\nb".into();
        assert_eq!(warning(&odd, false).unwrap().lines().count(), 1);
    }
}
