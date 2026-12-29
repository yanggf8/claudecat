//! How the captains are shown: the labels, and the one reading of the sessions and the captains
//! that the CLI prints and hands to cort as JSON. claudecat judges who leads; a reader only shows
//! it.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use super::{
    ensure_role_columns, read_role_row, RoleRow, BASIS_ACTING, BASIS_SELF, BASIS_SUPERVISOR,
    SELECT_CAPTAINS_SQL,
};
use crate::fleet_sessions::{cell, rows_of, Cell, CREATE_SESSIONS_SQL};
use crate::fleet_store::{execute, Http, Store};

/// Every session row, for who is in which squad.
const SELECT_MEMBERS_SQL: &str =
    "SELECT squad, host, session, flagship, enabled FROM claudecat_fleet_sessions_v2 ORDER BY host, session";

/// What a squad's captain is called. A flagship alone is no captain.
pub fn captain_label(captain: Option<&RoleRow>) -> &'static str {
    match captain.map(|row| row.basis.as_str()) {
        None => "沒有人在帶",
        Some(BASIS_SUPERVISOR) => "隊長（監督指定）",
        Some(BASIS_SELF) => "隊長（自己出來帶）",
        Some(BASIS_ACTING) => "代理隊長",
        // written by another build
        Some(_) => "隊長",
    }
}

/// One squad as it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquadRole {
    pub squad: String,
    /// The flagship row as `HOST/SESSION`.
    pub flagship: Option<String>,
    pub captain: Option<RoleRow>,
    pub label: &'static str,
    /// The distinct hosts of the squad's enabled rows.
    pub hosts: usize,
    /// The distinct hosts of all the squad's rows, enabled or not.
    pub all_hosts: usize,
}

/// Every squad as it is shown, by name: each one a session row or a captain row names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolesView {
    pub squads: Vec<SquadRole>,
}

impl RolesView {
    /// The shape cort reads: the keys are fixed, and what is not there is `null`.
    pub fn to_json(&self) -> Value {
        let squads: Vec<Value> = self
            .squads
            .iter()
            .map(|s| {
                let captain = s.captain.as_ref().map(|c| {
                    json!({"host": c.host, "session": c.session, "state": c.state,
                        "basis": c.basis, "quote": c.quote, "by": c.by})
                });
                json!({"squad": s.squad, "flagship": s.flagship, "label": s.label,
                    "hosts": s.hosts, "all_hosts": s.all_hosts, "captain": captain})
            })
            .collect();
        // roles there are no more; the keys stay for who reads them
        json!({"squads": squads, "host_coordinators": [], "steward": null})
    }
}

/// What the session rows say of one squad.
#[derive(Default)]
struct Members {
    flagship: Option<String>,
    hosts: BTreeSet<String>,
    all_hosts: BTreeSet<String>,
}

/// Read the squads and the captains in one pipeline. A squad that is not text is no squad and a
/// flagship that is not the integer 1 is none, as the session list reads them; a row of a squad
/// or a captain that cannot be read is an error, not a row left out.
pub fn roles_view<H: Http>(store: &Store<'_, H>) -> Result<RolesView, String> {
    ensure_role_columns(store)?;
    let results = store.pipeline(vec![
        execute(CREATE_SESSIONS_SQL),
        execute(SELECT_MEMBERS_SQL),
        execute(SELECT_CAPTAINS_SQL),
    ])?;

    let mut squads: BTreeMap<String, Members> = BTreeMap::new();
    for row in rows_of(&results[1]) {
        let Cell::Text(squad) = cell(row, 0) else {
            continue;
        };
        let (Cell::Text(host), Cell::Text(session)) = (cell(row, 1), cell(row, 2)) else {
            return Err(format!(
                "fleet roles: a session row of squad {squad:?} has no readable host and session"
            ));
        };
        let members = squads.entry(squad).or_default();
        members.all_hosts.insert(host.clone());
        if cell(row, 3) == Cell::Integer(1) {
            members.flagship = Some(format!("{host}/{session}"));
        }
        match cell(row, 4) {
            Cell::Integer(1) => {
                members.hosts.insert(host);
            }
            Cell::Integer(0) => {}
            _ => {
                return Err(format!(
                    "fleet roles: enabled of session row {host:?}/{session:?} is not 0 or 1"
                ))
            }
        }
    }

    let mut captains = BTreeMap::new();
    for row in rows_of(&results[2]) {
        let Some(captain) = read_role_row(row) else {
            return Err(format!(
                "fleet roles: cannot read the captain row of squad {:?}",
                cell(row, 0).text()
            ));
        };
        squads.entry(captain.scope.clone()).or_default();
        captains.insert(captain.scope.clone(), captain);
    }

    let squads = squads
        .into_iter()
        .map(|(squad, members)| {
            let captain = captains.remove(&squad);
            SquadRole {
                label: captain_label(captain.as_ref()),
                squad,
                flagship: members.flagship,
                captain,
                hosts: members.hosts.len(),
                all_hosts: members.all_hosts.len(),
            }
        })
        .collect();
    Ok(RolesView { squads })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::ensure_tables;
    use crate::fleet_test_turso::Sqlite;

    fn db() -> Sqlite {
        let db = Sqlite::new();
        ensure_tables(&db.store()).unwrap();
        db
    }

    fn session(db: &Sqlite, host: &str, session: &str, squad: &str, flagship: u8, enabled: u8) {
        db.exec(&format!(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad, flagship, enabled) VALUES ('{host}', '{session}', '/d', 'n', 't', {squad}, {flagship}, {enabled})"
        ));
    }

    fn captain(db: &Sqlite, squad: &str, basis: &str) {
        db.exec(&format!("INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, by, created_at, updated_at) VALUES ('{squad}', 'captain', 'nuc', 'persona', 'captain', '{basis}', 'nuc/persona', 1, 1)"));
    }

    #[test]
    fn each_basis_has_its_label() {
        for (basis, label) in [
            ("supervisor", "隊長（監督指定）"),
            ("self", "隊長（自己出來帶）"),
            ("acting", "代理隊長"),
            ("elected", "隊長"),
        ] {
            let db = db();
            captain(&db, "tools", basis);
            assert_eq!(roles_view(&db.store()).unwrap().squads[0].label, label);
        }
        assert_eq!(captain_label(None), "沒有人在帶");
    }

    #[test]
    fn view_squads_and_hosts() {
        let db = db();
        session(&db, "nuc", "persona", "'tools'", 1, 1);
        session(&db, "nuc", "second", "'tools'", 0, 1);
        session(&db, "gpu", "ccgpu", "'tools'", 0, 1);
        session(&db, "mac", "off", "'tools'", 0, 0);
        session(&db, "think", "bsr", "'bsr'", 1, 1);
        session(&db, "think", "loose", "NULL", 0, 1);
        // a squad only its captain row names is shown too
        captain(&db, "new", "self");
        captain(&db, "tools", "supervisor");
        // a role there is no more is nobody's captain
        db.exec("INSERT INTO claudecat_fleet_roles (scope, role, host, session, state, basis, by, created_at, updated_at) VALUES ('fleet', 'steward', 'nuc', 'persona', 'held', 'supervisor', 'supervisor', 1, 1)");

        let view = roles_view(&db.store()).unwrap();
        let seen: Vec<_> = view
            .squads
            .iter()
            .map(|s| {
                (
                    s.squad.as_str(),
                    s.flagship.as_deref(),
                    s.hosts,
                    s.all_hosts,
                    s.label,
                )
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                // a flagship is no captain
                ("bsr", Some("think/bsr"), 1, 1, "沒有人在帶"),
                ("new", None, 0, 0, "隊長（自己出來帶）"),
                // mac's row is disabled: counted in all, not in the enabled
                ("tools", Some("nuc/persona"), 2, 3, "隊長（監督指定）"),
            ]
        );
    }

    #[test]
    fn view_of_an_empty_database() {
        let db = Sqlite::new();
        assert_eq!(roles_view(&db.store()), Ok(RolesView { squads: vec![] }));
    }

    #[test]
    fn view_refuses_what_it_cannot_read() {
        let bad_role = db();
        captain(&bad_role, "tools", "self");
        bad_role.exec("UPDATE claudecat_fleet_roles SET updated_at = 'later'");
        let e = roles_view(&bad_role.store()).unwrap_err();
        assert!(e.contains("\"tools\""), "{e}");

        let bad_enabled = db();
        session(&bad_enabled, "h", "s", "'tools'", 0, 2);
        let e = roles_view(&bad_enabled.store()).unwrap_err();
        assert!(e.contains("enabled"), "{e}");
    }

    #[test]
    fn view_json_keeps_its_shape() {
        let db = db();
        session(&db, "nuc", "persona", "'tools'", 1, 1);
        session(&db, "think", "bsr", "'bsr'", 0, 1);
        captain(&db, "tools", "self");
        assert_eq!(
            roles_view(&db.store()).unwrap().to_json(),
            json!({
                "squads": [
                    {"squad": "bsr", "flagship": null, "label": "沒有人在帶", "hosts": 1,
                        "all_hosts": 1, "captain": null},
                    {"squad": "tools", "flagship": "nuc/persona", "label": "隊長（自己出來帶）",
                        "hosts": 1, "all_hosts": 1,
                        "captain": {"host": "nuc", "session": "persona", "state": "captain",
                            "basis": "self", "quote": null, "by": "nuc/persona"}},
                ],
                "host_coordinators": [],
                "steward": null,
            })
        );
    }
}
