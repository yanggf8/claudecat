//! How the roles are shown (#47): the labels, and the one reading of the sessions and roles that
//! the CLI prints and hands to cort as JSON. claudecat judges the roles; a reader only shows them.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use super::{
    parse_role_row, RoleRow, BASIS_ELECTED, BASIS_SUPERVISOR, CREATE_ROLES_SQL, ROLE_CAPTAIN,
    ROLE_HOST_COORDINATOR, ROLE_STEWARD, SCOPE_FLEET, STATE_CAPTAIN,
};
use crate::fleet_sessions::{cell, rows_of, Cell, CREATE_SESSIONS_SQL};
use crate::fleet_store::{execute, Http, Store};

/// Every session row, for who is in which squad.
const SELECT_MEMBERS_SQL: &str =
    "SELECT squad, host, session, flagship, enabled FROM claudecat_fleet_sessions_v2 ORDER BY host, session";
/// Every role, the columns in the order `parse_role_row` reads them.
const SELECT_ROLES_SQL: &str = "SELECT scope, role, host, session, state, basis, quote, by, updated_at FROM claudecat_fleet_roles ORDER BY scope, role";

const RESERVE_LABEL: &str = "預備隊長（未經指定或選出）";

/// What a squad's captain is called. Only a `captain` row whose basis is the supervisor's
/// appointment or the agents' election makes a captain; a flagship alone, a reserve row or any
/// other row is a reserve captain.
pub fn captain_label(flagship: Option<&str>, captain: Option<&RoleRow>) -> String {
    let label = match captain {
        Some(row) if row.state == STATE_CAPTAIN && row.basis == BASIS_SUPERVISOR => {
            "隊長（監督指定）"
        }
        Some(row) if row.state == STATE_CAPTAIN && row.basis == BASIS_ELECTED => {
            "隊長（Agent 選出）"
        }
        Some(_) => RESERVE_LABEL,
        None if flagship.is_some() => RESERVE_LABEL,
        None => "無隊長",
    };
    label.to_owned()
}

/// One squad as it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquadRole {
    pub squad: String,
    /// The flagship row as `HOST/SESSION`.
    pub flagship: Option<String>,
    pub captain: Option<RoleRow>,
    pub label: String,
    /// The distinct hosts of the squad's enabled rows.
    pub hosts: usize,
    /// The distinct hosts of all the squad's rows, enabled or not.
    pub all_hosts: usize,
}

/// Every role in the fleet as it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolesView {
    /// By name: each squad a session row or a captain row names.
    pub squads: Vec<SquadRole>,
    pub host_coordinators: Vec<RoleRow>,
    pub steward: Option<RoleRow>,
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
        let host_coordinators: Vec<Value> = self
            .host_coordinators
            .iter()
            .map(|r| json!({"host": r.host, "session": r.session, "basis": r.basis}))
            .collect();
        let steward = self
            .steward
            .as_ref()
            .map(|r| json!({"host": r.host, "session": r.session, "quote": r.quote}));
        json!({"squads": squads, "host_coordinators": host_coordinators, "steward": steward})
    }
}

/// Who the steward is, and the supervisor's words for what it looks after. Without one, each
/// squad's captain does that work; a part the row does not hold is `-`.
pub fn steward_text(steward: Option<&RoleRow>) -> String {
    let Some(row) = steward else {
        return "由各隊長兼任".to_owned();
    };
    let part = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_owned());
    format!(
        "{}/{}：{}",
        part(&row.host),
        part(&row.session),
        part(&row.quote)
    )
}

/// What the session rows say of one squad.
#[derive(Default)]
struct Members {
    flagship: Option<String>,
    hosts: BTreeSet<String>,
    all_hosts: BTreeSet<String>,
}

/// Read the squads and the roles in one pipeline. A squad that is not text is no squad and a
/// flagship that is not the integer 1 is none, as the session list reads them; a row of a squad
/// or a role that cannot be read is an error, not a row left out.
pub fn roles_view<H: Http>(store: &Store<'_, H>) -> Result<RolesView, String> {
    let results = store.pipeline(vec![
        execute(CREATE_SESSIONS_SQL),
        execute(CREATE_ROLES_SQL),
        execute(SELECT_MEMBERS_SQL),
        execute(SELECT_ROLES_SQL),
    ])?;

    let mut squads: BTreeMap<String, Members> = BTreeMap::new();
    for row in rows_of(&results[2]) {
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
    let mut host_coordinators = Vec::new();
    let mut steward = None;
    for row in rows_of(&results[3]) {
        let cells: Vec<Cell> = (0..9).map(|i| cell(row, i)).collect();
        let Some(role) = parse_role_row(&cells) else {
            return Err(format!(
                "fleet roles: cannot read the role row of scope {:?}, role {:?}",
                cells[0].text(),
                cells[1].text()
            ));
        };
        match role.role.as_str() {
            ROLE_CAPTAIN => {
                squads.entry(role.scope.clone()).or_default();
                captains.insert(role.scope.clone(), role);
            }
            ROLE_HOST_COORDINATOR => host_coordinators.push(role),
            ROLE_STEWARD if role.scope == SCOPE_FLEET => steward = Some(role),
            _ => {}
        }
    }

    let squads = squads
        .into_iter()
        .map(|(squad, members)| {
            let captain = captains.remove(&squad);
            SquadRole {
                label: captain_label(members.flagship.as_deref(), captain.as_ref()),
                squad,
                flagship: members.flagship,
                captain,
                hosts: members.hosts.len(),
                all_hosts: members.all_hosts.len(),
            }
        })
        .collect();
    Ok(RolesView {
        squads,
        host_coordinators,
        steward,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::{ensure_tables, BASIS_REGISTERED, STATE_RESERVE};
    use crate::fleet_test_turso::Sqlite;

    fn captain(state: &str, basis: &str) -> RoleRow {
        RoleRow {
            scope: "tools".into(),
            role: ROLE_CAPTAIN.into(),
            host: Some("nuc".into()),
            session: Some("persona".into()),
            state: state.into(),
            basis: basis.into(),
            quote: None,
            by: "nuc/persona".into(),
            updated_at: 1,
        }
    }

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

    #[test]
    fn label_reserve_when_flagship_without_row() {
        assert_eq!(
            captain_label(Some("NUC11i5/persona"), None),
            "預備隊長（未經指定或選出）"
        );
    }

    #[test]
    fn label_reserve_row() {
        let row = captain(STATE_RESERVE, BASIS_REGISTERED);
        assert_eq!(
            captain_label(None, Some(&row)),
            "預備隊長（未經指定或選出）"
        );
        // the state decides before the basis does
        let row = captain(STATE_RESERVE, BASIS_SUPERVISOR);
        assert_eq!(
            captain_label(None, Some(&row)),
            "預備隊長（未經指定或選出）"
        );
    }

    #[test]
    fn label_supervisor() {
        let row = captain(STATE_CAPTAIN, BASIS_SUPERVISOR);
        assert_eq!(
            captain_label(Some("nuc/persona"), Some(&row)),
            "隊長（監督指定）"
        );
    }

    #[test]
    fn label_elected() {
        let row = captain(STATE_CAPTAIN, BASIS_ELECTED);
        assert_eq!(captain_label(None, Some(&row)), "隊長（Agent 選出）");
    }

    #[test]
    fn label_none() {
        assert_eq!(captain_label(None, None), "無隊長");
    }

    #[test]
    fn view_squads_and_hosts() {
        let db = db();
        session(&db, "nuc", "persona", "'tools'", 1, 1);
        session(&db, "nuc", "second", "'tools'", 0, 1);
        session(&db, "gpu", "ccgpu", "'tools'", 0, 1);
        session(&db, "mac", "off", "'tools'", 0, 0);
        session(&db, "think", "bsr", "'bsr'", 0, 1);
        session(&db, "think", "loose", "NULL", 0, 1);
        // a squad only its captain row names is shown too
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('new', 'captain', 'h', 's', 'reserve', 'registered', NULL, 'h/s', 1, 1)");
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('tools', 'captain', 'nuc', 'persona', 'captain', 'supervisor', 'lead', 'supervisor', 1, 1)");
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('gpu', 'host-coordinator', 'gpu', 'ccgpu', 'held', 'claimed', NULL, 'gpu/ccgpu', 1, 1)");
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('fleet', 'steward', 'nuc', 'persona', 'held', 'supervisor', 'the tools', 'supervisor', 1, 1)");

        let view = roles_view(&db.store()).unwrap();
        let seen: Vec<(&str, Option<&str>, usize, usize, &str)> = view
            .squads
            .iter()
            .map(|s| {
                (
                    s.squad.as_str(),
                    s.flagship.as_deref(),
                    s.hosts,
                    s.all_hosts,
                    s.label.as_str(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                ("bsr", None, 1, 1, "無隊長"),
                ("new", None, 0, 0, "預備隊長（未經指定或選出）"),
                // mac's row is disabled: counted in all, not in the enabled
                ("tools", Some("nuc/persona"), 2, 3, "隊長（監督指定）"),
            ]
        );
        assert_eq!(view.host_coordinators.len(), 1);
        assert_eq!(view.host_coordinators[0].session.as_deref(), Some("ccgpu"));
        assert_eq!(
            steward_text(view.steward.as_ref()),
            "nuc/persona：the tools"
        );
    }

    #[test]
    fn view_of_an_empty_database() {
        let db = Sqlite::new();
        assert_eq!(
            roles_view(&db.store()),
            Ok(RolesView {
                squads: vec![],
                host_coordinators: vec![],
                steward: None,
            })
        );
    }

    #[test]
    fn view_refuses_what_it_cannot_read() {
        let bad_role = db();
        bad_role.exec("INSERT INTO claudecat_fleet_roles VALUES ('tools', 'captain', 'h', 's', 'captain', 'elected', NULL, 'h/s', 1, 'later')");
        let e = roles_view(&bad_role.store()).unwrap_err();
        assert!(e.contains("\"tools\""), "{e}");

        let bad_enabled = db();
        session(&bad_enabled, "h", "s", "'tools'", 0, 2);
        let e = roles_view(&bad_enabled.store()).unwrap_err();
        assert!(e.contains("enabled"), "{e}");
    }

    #[test]
    fn view_steward_default() {
        assert_eq!(steward_text(None), "由各隊長兼任");
        let db = db();
        assert_eq!(roles_view(&db.store()).unwrap().steward, None);
    }

    #[test]
    fn view_json_keys() {
        fn keys(v: &Value) -> Vec<&str> {
            let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys
        }
        let db = db();
        session(&db, "nuc", "persona", "'tools'", 1, 1);
        session(&db, "think", "bsr", "'bsr'", 0, 1);
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('tools', 'captain', 'nuc', 'persona', 'captain', 'elected', NULL, 'nuc/persona', 1, 1)");
        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('nuc', 'host-coordinator', 'nuc', 'persona', 'held', 'claimed', NULL, 'nuc/persona', 1, 1)");

        let json = roles_view(&db.store()).unwrap().to_json();
        assert_eq!(keys(&json), ["host_coordinators", "squads", "steward"]);
        for squad in json["squads"].as_array().unwrap() {
            assert_eq!(
                keys(squad),
                [
                    "all_hosts",
                    "captain",
                    "flagship",
                    "hosts",
                    "label",
                    "squad"
                ]
            );
        }
        assert_eq!(json["squads"][0]["captain"], Value::Null);
        assert_eq!(json["squads"][0]["flagship"], Value::Null);
        assert_eq!(
            json["squads"][1]["captain"],
            json!({"host": "nuc", "session": "persona", "state": "captain",
                "basis": "elected", "quote": null, "by": "nuc/persona"})
        );
        assert_eq!(
            json["host_coordinators"],
            json!([{"host": "nuc", "session": "persona", "basis": "claimed"}])
        );
        assert_eq!(json["steward"], Value::Null);

        db.exec("INSERT INTO claudecat_fleet_roles VALUES ('fleet', 'steward', 'nuc', 'persona', 'held', 'supervisor', 'q', 'supervisor', 1, 1)");
        let json = roles_view(&db.store()).unwrap().to_json();
        assert_eq!(
            json["steward"],
            json!({"host": "nuc", "session": "persona", "quote": "q"})
        );
    }
}
