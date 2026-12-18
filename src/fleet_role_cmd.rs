//! The commands on projects and roles (#47): `fleet project`, `fleet join`, `fleet role` and
//! `fleet whoami`, and the captain line of `fleet coordinator show`.
//!
//! Each command is in two parts: a function over a `Store` that answers with the text to print
//! and the exit code, and a shell that reads this machine (its name, its directory, its home,
//! the clock) and prints. A role command tells the squad on the board; the board is a seam.

use crate::fleet_afk::Supervisor;
use crate::fleet_cmd::{coordinator_owner, fail, home, host_arg, with_store};
use crate::fleet_project::{self, BackfillPlan, ProjectRow, Registered};
use crate::fleet_roles::captain::{self, CandidateOutcome, ElectOutcome};
use crate::fleet_roles::host::{self, ClaimOutcome};
use crate::fleet_roles::join::JoinOutcome;
use crate::fleet_roles::objection::{self, ObjectOutcome};
use crate::fleet_roles::view::{captain_label, roles_view, steward_text, RolesView};
use crate::fleet_roles::{
    ensure_tables, Actor, Notice, RoleRow, BASIS_ELECTED, BASIS_SUPERVISOR, ROLE_HOST_COORDINATOR,
    ROLE_STEWARD, SCOPE_FLEET, STATE_CAPTAIN,
};
use crate::fleet_sessions::{doubled_flagships, expand, printable, Doubled};
use crate::fleet_store::{Http, Store};
use crate::fleet_wake::{Board, Llm4cc, LLM4CC};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// What a command came to: the lines to print and the exit code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) text: String,
    pub(crate) code: i32,
}

fn ok(text: String) -> Reply {
    Reply { text, code: 0 }
}

/// The sessions table as this build reads it, before anything else goes to Turso: an old table
/// gets the columns it lacks. Squads with two flagships are warned of; nothing here touches one.
fn ready<H: Http>(store: &Store<'_, H>) -> Result<(), String> {
    warn(&store.sessions_ready()?);
    Ok(())
}

fn warn(doubled: &[Doubled]) {
    if !doubled.is_empty() {
        let _ = writeln!(
            std::io::stderr(),
            "fleet: warning: {}",
            doubled_flagships(doubled)
        );
    }
}

fn project_show<H: Http>(
    store: &Store<'_, H>,
    project: &str,
    as_json: bool,
) -> Result<Reply, String> {
    ready(store)?;
    let row = fleet_project::lookup(store, project)?;
    let row = row.as_ref();
    Ok(ok(if as_json {
        json!({
            "project": project,
            "squad": row.map(|r| &r.squad),
            "source": row.map(|r| &r.source),
        })
        .to_string()
    } else {
        format!(
            "專案：{}\n小隊：{}",
            printable(project),
            row.map_or_else(|| "未登記".to_owned(), |r| printable(&r.squad))
        )
    }))
}

/// The one line a registration of `project` to `squad` came to. `Taken` is exit code 1.
fn registered_reply(project: &str, squad: &str, outcome: &Registered) -> Reply {
    let (project, squad) = (printable(project), printable(squad));
    match outcome {
        Registered::New => ok(format!("已登記專案 {project} 屬小隊 {squad}")),
        Registered::Same => ok(format!("專案 {project} 已屬小隊 {squad}，沒有變更")),
        Registered::Taken(old) => Reply {
            text: format!(
                "專案 {project} 已屬小隊 {}（{} 登記），不改",
                printable(&old.squad),
                printable(&old.registered_by)
            ),
            code: 1,
        },
        Registered::Replaced(old) => ok(format!(
            "專案 {project} 改屬小隊 {squad}（原小隊 {}）",
            printable(&old.squad)
        )),
    }
}

/// Register by hand. Writing over another squad's registration is the supervisor's alone, and
/// what is the supervisor's carries their words: either lacking is exit code 2, with nothing
/// sent to Turso.
fn project_register<H: Http>(
    store: &Store<'_, H>,
    project: &str,
    squad: &str,
    who: &Actor,
    replace: bool,
    now: i64,
) -> Result<Reply, String> {
    let quote = match who {
        Actor::Supervisor { quote } => Some(quote),
        Actor::Agent { .. } => None,
    };
    let refusal = if replace && quote.is_none() {
        Some("--replace 要改掉已登記的小隊，只能由監督：加 --by supervisor --quote 監督原話")
    } else if quote.is_some_and(|q| q.trim().is_empty()) {
        Some("--quote 要有監督原話，不能是空的")
    } else {
        None
    };
    if let Some(why) = refusal {
        return Ok(Reply {
            text: why.to_owned(),
            code: 2,
        });
    }
    ready(store)?;
    let row = ProjectRow {
        project: project.to_owned(),
        squad: squad.to_owned(),
        source: "manual".to_owned(),
        registered_by: who.by(),
        quote: quote.cloned(),
        created_at: now,
    };
    let outcome = fleet_project::register(store, &row, replace)?;
    Ok(registered_reply(project, squad, &outcome))
}

/// The project a row's directory is, `None` where it cannot be told. A directory that is not
/// absolute once `~` is expanded would be read from wherever this command runs: no project.
fn row_project(dir: &str, home: &str) -> Option<String> {
    let dir = PathBuf::from(expand(dir, home));
    if !dir.is_absolute() {
        return None;
    }
    fleet_project::project_key(&dir, Path::new(home)).ok()
}

/// Plan, and with `apply` write, the registrations the session rows of `host` (this machine,
/// whose directories alone can be read here) speak for. A registration that stands is never
/// written over.
fn backfill<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    key: &dyn Fn(&str) -> Option<String>,
    apply: bool,
    now: i64,
) -> Result<Reply, String> {
    let (mut rows, doubled) = store.squad_rows()?;
    warn(&doubled);
    rows.retain(|r| r.host == host);
    // each directory asked once: a key is a run of git
    let mut keys: BTreeMap<&str, Option<String>> = BTreeMap::new();
    let mut skipped = Vec::new();
    for row in &rows {
        let (Some(_), Some(dir)) = (&row.squad, &row.dir) else {
            continue;
        };
        if keys.entry(dir).or_insert_with(|| key(dir)).is_none() {
            skipped.push(format!(
                "略過：{}/{} 的目錄 {} 說不出專案",
                printable(&row.host),
                printable(&row.session),
                printable(dir)
            ));
        }
    }
    let BackfillPlan { writes, conflicts } =
        fleet_project::backfill_plan(&rows, &|dir| keys.get(dir).cloned().flatten());
    let mut lines: Vec<String> = writes
        .iter()
        .filter(|_| !apply)
        .map(|(project, squad)| format!("將寫入：{} → {}", printable(project), printable(squad)))
        .collect();
    if writes.is_empty() {
        lines.push("沒有可寫入的專案".to_owned());
    }
    lines.extend(conflicts.iter().map(|(project, squads)| {
        format!(
            "衝突：{} 的 session 列分屬小隊 {}，不寫",
            printable(project),
            printable(&squads.join("、"))
        )
    }));
    lines.extend(skipped);
    let mut code = 0;
    if !apply {
        lines.push("預覽：加 --apply 才寫入".to_owned());
    } else {
        // a project left unwritten for want of one squad is not a job done
        code = i32::from(!conflicts.is_empty());
        for (project, squad) in writes {
            let row = ProjectRow {
                project,
                squad,
                source: "backfill".to_owned(),
                registered_by: host.to_owned(),
                quote: None,
                created_at: now,
            };
            match fleet_project::register(store, &row, false) {
                Ok(outcome) => {
                    let name = printable(&row.project);
                    lines.push(match outcome {
                        Registered::New => format!("{name}：已登記"),
                        // `Replaced` cannot come of a write that does not replace
                        Registered::Same | Registered::Replaced(_) => {
                            format!("{name}：未變更（已是同一小隊）")
                        }
                        Registered::Taken(old) => {
                            code = 1;
                            format!("{name}：已屬其他小隊：{}", printable(&old.squad))
                        }
                    });
                }
                // what was written before it stays written, and is still told
                Err(e) => {
                    lines.push(format!(
                        "{}：失敗：{}（之後的沒有寫）",
                        printable(&row.project),
                        printable(&e)
                    ));
                    code = 1;
                    break;
                }
            }
        }
    }
    Ok(Reply {
        text: lines.join("\n"),
        code,
    })
}

fn join<H: Http>(
    store: &Store<'_, H>,
    project: &str,
    host: &str,
    session: &str,
    as_json: bool,
    now: i64,
) -> Result<Reply, String> {
    ready(store)?;
    let outcome = crate::fleet_roles::join::join(store, project, host, session, now)?;
    let (name, squad, code) = match &outcome {
        JoinOutcome::Joined { squad } => ("joined", Some(squad), 0),
        JoinOutcome::AlreadyIn { squad } => ("already-in", Some(squad), 0),
        JoinOutcome::OtherSquad { project_squad, .. } => ("other-squad", Some(project_squad), 1),
        JoinOutcome::NoRow { squad } => ("no-row", Some(squad), 1),
        JoinOutcome::NoSquad => ("no-squad", None, 0),
    };
    if as_json {
        let text = json!({"project": project, "outcome": name, "squad": squad}).to_string();
        return Ok(Reply { text, code });
    }
    let (project, owner) = (printable(project), printable(&format!("{host}/{session}")));
    let text = match &outcome {
        JoinOutcome::Joined { squad } => format!("已加入小隊 {}", printable(squad)),
        JoinOutcome::AlreadyIn { squad } => format!("已在小隊 {}", printable(squad)),
        JoinOutcome::OtherSquad {
            mine,
            project_squad,
        } => format!(
            "這個 session 在小隊 {}，專案 {project} 屬小隊 {}；不改，請自行處理",
            printable(mine),
            printable(project_squad)
        ),
        JoinOutcome::NoRow { squad } => format!(
            "專案屬小隊 {}，但本機沒有 {owner} 的 session 列；先用 claudecat fleet sessions set 建立",
            printable(squad)
        ),
        JoinOutcome::NoSquad => format!(
            "沒有負責 {project} 的小隊；可登記預備隊長：claudecat fleet role candidate --squad <名稱> --as {owner}"
        ),
    };
    Ok(Reply { text, code })
}

/// Tell `squad` on its board, `by` as the author: the board and addressee it went to.
fn announce<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    squad: &str,
    by: &str,
    body: &str,
) -> Result<Notice, String> {
    let notice = objection::squad_notice(store, squad)?;
    board.post(&notice.board, &notice.to, by, body)?;
    Ok(notice)
}

/// The supervisor's words are the ground of what is done in their name: none is a usage error.
fn no_words(quote: &str) -> Option<Reply> {
    quote.trim().is_empty().then(|| Reply {
        text: "--quote 不能是空的".to_owned(),
        code: 2,
    })
}

fn refused(text: String) -> Reply {
    Reply { text, code: 1 }
}

/// Register the reserve captain and tell the squad. The registration stands whether or not the
/// notice goes out.
fn role_candidate<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    project: &str,
    squad: &str,
    host: &str,
    session: &str,
    now: i64,
) -> Result<Reply, String> {
    ready(store)?;
    let outcome = captain::candidate(store, project, squad, host, session, now)?;
    let by = format!("{host}/{session}");
    let (key, name, owner) = (printable(project), printable(squad), printable(&by));
    Ok(match outcome {
        CandidateOutcome::Registered => {
            let mut text = format!("已登記 {owner} 為 {name} 的預備隊長（專案 {key}）");
            let body = format!(
                "預備隊長登記：{owner} 登記為 {name}（專案 {key}）的預備隊長。先到先得，可提出異議：claudecat fleet role object --squad {name} --as <你的 H/S> --quote \"<理由>\""
            );
            if let Err(e) = announce(store, board, squad, &by, &body) {
                text.push_str(&format!("\n已登記，但公告失敗：{}", printable(&e)));
            }
            ok(text)
        }
        CandidateOutcome::AlreadyReserve => ok(format!("你已是 {name} 的預備隊長")),
        CandidateOutcome::NoRow => refused(format!(
            "沒有 {owner} 的 session 列；先用 claudecat fleet sessions set 建立"
        )),
        CandidateOutcome::OtherSquad { mine } => refused(format!(
            "{owner} 在小隊 {}，不能登記為 {name} 的預備隊長",
            printable(&mine)
        )),
        CandidateOutcome::ProjectTaken(row) => refused(format!(
            "專案 {key} 已屬小隊 {}（{} 登記）；改用 claudecat fleet join --as {owner} 加入",
            printable(&row.squad),
            printable(&row.registered_by)
        )),
        CandidateOutcome::SquadHasCaptain(row) => {
            let label = captain_label(None, Some(&row));
            let held = format!(
                "{}/{}",
                row.host.as_deref().unwrap_or("-"),
                row.session.as_deref().unwrap_or("-")
            );
            if held != by {
                refused(format!("小隊 {name} 已有 {}：{label}", printable(&held)))
            } else if row.state == STATE_CAPTAIN {
                ok(format!("你已是 {name} 的{label}"))
            } else {
                ok(format!("你已是 {name} 的預備隊長"))
            }
        }
    })
}

/// The reserve captain's election, told to the squad. The election stands whether or not the
/// notice goes out.
fn role_elect<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    squad: &str,
    host: &str,
    session: &str,
    now: i64,
) -> Result<Reply, String> {
    ready(store)?;
    let outcome = captain::elect(store, squad, host, session, now)?;
    let (name, owner) = (printable(squad), printable(&format!("{host}/{session}")));
    Ok(match outcome {
        ElectOutcome::Elected => {
            let mut text = format!("{owner} 當選 {name} 的隊長");
            let body = format!(
                "隊長當選：{owner} 經 Agent 選出為 {name} 的隊長（先到先得，可提出異議）。"
            );
            if let Err(e) = announce(store, board, squad, &format!("{host}/{session}"), &body) {
                text.push_str(&format!("\n已當選，但公告失敗：{}", printable(&e)));
            }
            ok(text)
        }
        ElectOutcome::NotReserve => {
            refused(format!("{owner} 不是 {name} 的預備隊長，不能申請當選"))
        }
        ElectOutcome::SingleHost { hosts } => refused(format!(
            "小隊 {name} 目前只在 {hosts} 台機器上，跨兩台以上才能申請當選"
        )),
        ElectOutcome::NoRow => refused(format!(
            "小隊 {name} 沒有預備隊長；先用 claudecat fleet role candidate 登記"
        )),
    })
}

fn role_appoint<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    squad: &str,
    host: &str,
    session: &str,
    quote: &str,
    now: i64,
) -> Result<Reply, String> {
    if let Some(reply) = no_words(quote) {
        return Ok(reply);
    }
    ready(store)?;
    captain::appoint(store, squad, host, session, quote, now)?;
    let (name, to) = (printable(squad), printable(&format!("{host}/{session}")));
    let mut text = format!("已指定 {to} 為 {name} 的隊長");
    let body = format!("監督指定 {to} 為 {name} 的隊長。");
    if let Err(e) = announce(store, board, squad, "supervisor", &body) {
        text.push_str(&format!("\n已指定，但公告失敗：{}", printable(&e)));
    }
    Ok(ok(text))
}

fn role_object<H: Http, B: Board>(
    store: &Store<'_, H>,
    board: &B,
    supervisor: &Supervisor,
    squad: &str,
    who: &Actor,
    quote: &str,
    now: i64,
) -> Result<Reply, String> {
    if let Some(reply) = no_words(quote) {
        return Ok(reply);
    }
    ready(store)?;
    // A notice target that cannot be read is a failed post, which `object` weighs itself.
    let notice = objection::squad_notice(store, squad);
    let outcome = objection::object(
        store,
        board,
        notice.as_ref().map_err(String::as_str),
        supervisor,
        squad,
        who,
        quote,
        now,
    )?;
    let name = printable(squad);
    Ok(match outcome {
        ObjectOutcome::Revoked {
            row,
            posted,
            told_on_return,
        } => {
            let held = format!(
                "{}/{}",
                row.host.as_deref().unwrap_or("-"),
                row.session.as_deref().unwrap_or("-")
            );
            let mut text = format!(
                "已撤銷 {name} 的隊長 {}（{}）\n",
                printable(&held),
                captain_label(None, Some(&row))
            );
            text.push_str(&match posted.and(notice.as_ref().map_err(String::clone)) {
                Ok(notice) => format!(
                    "公告：已發到 {}（To: {}）",
                    printable(&notice.board),
                    printable(&notice.to)
                ),
                Err(e) => format!("公告失敗：{}", printable(&e)),
            });
            if told_on_return {
                text.push_str("\n監督不在，已排進監督回來的摘要");
            }
            ok(text)
        }
        ObjectOutcome::NoCaptain => refused(format!("小隊 {name} 沒有隊長登記；沒有任何更動")),
        ObjectOutcome::NotMember => refused(format!(
            "{} 不是小隊 {name} 的隊員，不能提出異議；沒有任何更動",
            printable(&who.by())
        )),
        ObjectOutcome::NotAnnounced(e) => refused(format!(
            "監督指定的隊長要先在隊內公告才能撤銷；公告失敗：{}；沒有任何更動",
            printable(&e)
        )),
    })
}

/// `H/S` of a role row, a part the row does not hold as `-`.
fn holder(row: &RoleRow) -> String {
    printable(&format!(
        "{}/{}",
        row.host.as_deref().unwrap_or("-"),
        row.session.as_deref().unwrap_or("-")
    ))
}

/// Claim the coordinator of `host` for `session` of `of`, the host `--as` names: a session
/// coordinates only the machine it is on. Another holder is exit code 1.
fn host_claim<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    of: &str,
    session: &str,
    quote: Option<&str>,
    now: i64,
) -> Result<Reply, String> {
    if let Some(reply) = quote.and_then(no_words) {
        return Ok(reply);
    }
    if host != of {
        return Ok(Reply {
            text: format!(
                "--as 的主機 {} 和 --host {} 不同；session 只能當自己那台的同機協調員",
                printable(of),
                printable(host)
            ),
            code: 2,
        });
    }
    ready(store)?;
    let actor = match quote {
        Some(quote) => Actor::Supervisor {
            quote: quote.to_owned(),
        },
        None => Actor::Agent {
            host: of.to_owned(),
            session: session.to_owned(),
        },
    };
    let outcome = host::host_coordinator_claim(store, host, session, &actor, now)?;
    let (name, owner) = (printable(host), printable(&format!("{of}/{session}")));
    Ok(match outcome {
        ClaimOutcome::Claimed => ok(format!("{owner} 成為 {name} 的同機協調員")),
        ClaimOutcome::AlreadyMine => ok(format!("{owner} 已是 {name} 的同機協調員")),
        ClaimOutcome::HeldBy(row) => refused(format!(
            "{name} 的同機協調員是 {}；沒有任何更動",
            holder(&row)
        )),
    })
}

fn host_release<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    now: i64,
) -> Result<Reply, String> {
    ready(store)?;
    let (name, owner) = (printable(host), printable(&format!("{host}/{session}")));
    Ok(
        if host::host_coordinator_release(store, host, session, now)? {
            ok(format!("{owner} 已放掉 {name} 的同機協調員"))
        } else {
            refused(format!("{owner} 不是 {name} 的同機協調員；沒有任何更動"))
        },
    )
}

fn host_show<H: Http>(store: &Store<'_, H>, host: &str) -> Result<Reply, String> {
    ensure_tables(store)?;
    let row = host::role(store, host, ROLE_HOST_COORDINATOR)?;
    Ok(ok(format!(
        "{} 的同機協調員：{}",
        printable(host),
        row.as_ref().map_or_else(|| "-".to_owned(), holder)
    )))
}

fn steward_appoint<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    quote: &str,
    now: i64,
) -> Result<Reply, String> {
    if let Some(reply) = no_words(quote) {
        return Ok(reply);
    }
    ready(store)?;
    host::steward_set(store, host, session, quote, now)?;
    Ok(ok(format!(
        "已指定 {} 為總管",
        printable(&format!("{host}/{session}"))
    )))
}

fn steward_show<H: Http>(store: &Store<'_, H>) -> Result<Reply, String> {
    ensure_tables(store)?;
    let row = host::role(store, SCOPE_FLEET, ROLE_STEWARD)?;
    Ok(ok(format!(
        "總管：{}",
        printable(&steward_text(row.as_ref()))
    )))
}

fn role_show<H: Http>(store: &Store<'_, H>, as_json: bool) -> Result<Reply, String> {
    ready(store)?;
    let view = roles_view(store)?;
    Ok(ok(if as_json {
        view.to_json().to_string()
    } else {
        view_text(&view)
    }))
}

/// Every squad in a line, then the host coordinators and the steward.
fn view_text(view: &RolesView) -> String {
    let mut lines: Vec<String> = view
        .squads
        .iter()
        .map(|s| {
            format!(
                "{}  {}  旗艦 {}  啟用 {} 台／共 {} 台",
                printable(&s.squad),
                s.label,
                printable(s.flagship.as_deref().unwrap_or("-")),
                s.hosts,
                s.all_hosts
            )
        })
        .collect();
    lines.extend(
        view.host_coordinators
            .iter()
            .map(|r| format!("同機協調員：{}", holder(r))),
    );
    if view.host_coordinators.is_empty() {
        lines.push("同機協調員：-".to_owned());
    }
    lines.push(format!(
        "總管：{}",
        printable(&steward_text(view.steward.as_ref()))
    ));
    lines.join("\n")
}

/// What one session is: its squad, that squad's captain, whether it is the captain itself, the
/// coordinator of its host and the steward. The JSON keys are fixed, cort shows them.
fn whoami<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    as_json: bool,
) -> Result<Reply, String> {
    ready(store)?;
    let view = roles_view(store)?;
    let (rows, doubled) = store.squad_rows()?;
    warn(&doubled);
    let row = rows
        .into_iter()
        .find(|r| r.host == host && r.session == session);
    let known = row.is_some();
    // a session with no row is not the same as one in no squad
    let code = i32::from(!known);
    let squad = row.and_then(|r| r.squad);
    let shown = squad
        .as_deref()
        .and_then(|name| view.squads.iter().find(|s| s.squad == name));
    // A flagship with no role row is a reserve captain: who it is is told, how is `null`.
    let captain = shown.and_then(|s| match (&s.captain, &s.flagship) {
        (Some(c), _) => Some(
            json!({"label": s.label, "host": c.host, "session": c.session,
            "state": c.state, "basis": c.basis, "quote": c.quote, "by": c.by}),
        ),
        (None, Some(flagship)) => {
            let (h, sn) = flagship.split_once('/')?;
            Some(json!({"label": s.label, "host": h, "session": sn,
                "state": null, "basis": null, "quote": null, "by": null}))
        }
        (None, None) => None,
    });
    let is_captain = shown.and_then(|s| s.captain.as_ref()).is_some_and(|c| {
        c.state == STATE_CAPTAIN
            && (c.basis == BASIS_SUPERVISOR || c.basis == BASIS_ELECTED)
            && c.host.as_deref() == Some(host)
            && c.session.as_deref() == Some(session)
    });
    let coordinator = view
        .host_coordinators
        .iter()
        .find(|r| r.host.as_deref() == Some(host));
    let me = format!("{host}/{session}");
    if as_json {
        let all = view.to_json();
        let coordinator =
            coordinator.map(|r| json!({"host": r.host, "session": r.session, "basis": r.basis}));
        let value = json!({"session": me, "known": known, "squad": squad, "captain": captain,
            "is_captain": is_captain, "host_coordinator": coordinator,
            "steward": all["steward"]});
        let text = value.to_string();
        return Ok(Reply { text, code });
    }
    if !known {
        return Ok(refused(format!("沒有 {} 的 session 列", printable(&me))));
    }
    let captain_text = captain.as_ref().map_or_else(
        || "-".to_owned(),
        |c| {
            let part = |key: &str| c[key].as_str().unwrap_or("-").to_owned();
            printable(&format!(
                "{} {}/{}",
                part("label"),
                part("host"),
                part("session")
            ))
        },
    );
    Ok(ok(format!(
        "session：{}\n小隊：{}\n隊長：{captain_text}\n本 session 是隊長：{}\n同機協調員：{}\n總管：{}",
        printable(&me),
        printable(squad.as_deref().unwrap_or("-")),
        if is_captain { "是" } else { "否" },
        coordinator.map_or_else(|| "-".to_owned(), holder),
        printable(&steward_text(view.steward.as_ref()))
    )))
}

/// The captain label of `squad` for `coordinator show`.
pub(crate) fn squad_captain_label<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
) -> Result<String, String> {
    let view = roles_view(store)?;
    Ok(view
        .squads
        .into_iter()
        .find(|s| s.squad == squad)
        .map_or_else(|| captain_label(None, None), |s| s.label))
}

/// `coordinator show`'s text with the captain's line, under the flagship's where the squad has
/// one and otherwise under the first (`squad:`); `-` where the roles could not be read.
pub(crate) fn with_captain_line(shown: &str, label: Option<&str>) -> String {
    let mut lines: Vec<&str> = shown.split_inclusive('\n').collect();
    // `render_show` says `旗艦: 此隊無旗艦` where there is none
    let at = lines
        .iter()
        .position(|l| l.starts_with("旗艦: ") && l.trim_end() != "旗艦: 此隊無旗艦")
        .map_or(1, |i| i + 1)
        .min(lines.len());
    let captain = format!("隊長：{}\n", label.unwrap_or("-"));
    lines.insert(at, &captain);
    lines.concat()
}

/// `coordinator show --json` with `captain_label`, `null` where the roles could not be read.
pub(crate) fn add_captain_label(value: &mut Value, label: Option<&str>) {
    value["captain_label"] = json!(label);
}

/// The project key a `--project` value names. A directory key (`dir:…`) stands as given: read
/// as a remote, `dir:~/x` would be scp-like, host `dir`. A remote URL given as the key is keyed
/// as a checkout of it would be, and anything else stands as given.
fn project_arg(given: &str) -> String {
    if given.starts_with("dir:") {
        return given.to_owned();
    }
    fleet_project::normalize_remote(given).unwrap_or_else(|| given.to_owned())
}

/// The project of `dir`, or of the directory this command runs in.
fn project_here(dir: Option<&Path>) -> Result<String, String> {
    let dir = match dir {
        Some(dir) => dir.to_owned(),
        None => std::env::current_dir()
            .map_err(|e| format!("fleet: cannot tell the current directory: {e}"))?,
    };
    fleet_project::project_key(&dir, Path::new(&home()?))
}

/// An identity argument that does not read (`--as`, `--to`, `--host`) is a usage error like any
/// other: exit code 2.
fn usage(what: &str, why: &str) -> i32 {
    finish(
        what,
        Ok(Reply {
            text: why.to_owned(),
            code: 2,
        }),
    )
}

/// `--as HOST/SESSION` in its two parts, `.` this machine's name.
fn owner_arg(owner: &str) -> Result<(String, String), String> {
    let owner = coordinator_owner(owner)?;
    let (host, session) = owner
        .split_once('/')
        .ok_or_else(|| "owner must be HOST/SESSION".to_owned())?;
    Ok((host.to_owned(), session.to_owned()))
}

/// Print what a command came to: a usage error (exit code 2) and a failure on stderr.
fn finish(what: &str, reply: Result<Reply, String>) -> i32 {
    match reply {
        Ok(reply) if reply.code == 2 => {
            fail(&format!("fleet {what}: {}", reply.text));
            2
        }
        Ok(reply) => {
            println!("{}", reply.text);
            reply.code
        }
        // `with_store` has led with `fleet <what>: ` already
        Err(e) if e.starts_with("fleet") => fail(&e),
        Err(e) => fail(&format!("fleet {what}: {e}")),
    }
}

fn now() -> i64 {
    crate::gate::unix_now() as i64
}

/// `fleet project show`
pub fn show(dir: Option<PathBuf>, as_json: bool) -> i32 {
    let what = "project show";
    let reply = project_here(dir.as_deref())
        .and_then(|project| with_store(what, |s| project_show(s, &project, as_json)));
    finish(what, reply)
}

/// `fleet project register`. `quote` is given where the supervisor registers, `owner`
/// (`--as`) where an agent does; clap holds the command to one of the two.
pub fn register(
    squad: String,
    project: Option<String>,
    dir: Option<PathBuf>,
    owner: Option<String>,
    quote: Option<String>,
    replace: bool,
) -> i32 {
    let what = "project register";
    let who = match (quote, owner) {
        (Some(quote), _) => Actor::Supervisor { quote },
        (None, Some(owner)) => match owner_arg(&owner) {
            Ok((host, session)) => Actor::Agent { host, session },
            Err(e) => return usage(what, &e),
        },
        (None, None) => return usage(what, "give --as HOST/SESSION or --by supervisor --quote"),
    };
    let project = match project {
        Some(project) => Ok(project_arg(&project)),
        None => project_here(dir.as_deref()),
    };
    let reply = project.and_then(|project| {
        with_store(what, |s| {
            project_register(s, &project, &squad, &who, replace, now())
        })
    });
    finish(what, reply)
}

/// `fleet project backfill`
pub fn backfill_cmd(apply: bool) -> i32 {
    let what = "project backfill";
    let reply = host_arg(".").and_then(|host| {
        let home = home()?;
        with_store(what, |s| {
            backfill(s, &host, &|dir| row_project(dir, &home), apply, now())
        })
    });
    finish(what, reply)
}

/// `fleet join`
pub fn join_cmd(dir: Option<PathBuf>, owner: String, as_json: bool) -> i32 {
    let what = "join";
    let (host, session) = match owner_arg(&owner) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let reply = (|| {
        let project = project_here(dir.as_deref())?;
        with_store(what, |s| join(s, &project, &host, &session, as_json, now()))
    })();
    finish(what, reply)
}

/// The board as this machine posts to it.
fn llm4cc(home: &str) -> Llm4cc {
    Llm4cc {
        program: PathBuf::from(LLM4CC),
        search: vec![
            PathBuf::from(home).join(".local/bin"),
            PathBuf::from(home).join(".cargo/bin"),
        ],
    }
}

/// `fleet role candidate`
pub fn candidate_cmd(squad: String, dir: Option<PathBuf>, owner: String) -> i32 {
    let what = "role candidate";
    let (host, session) = match owner_arg(&owner) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let reply = (|| {
        let project = project_here(dir.as_deref())?;
        let board = llm4cc(&home()?);
        with_store(what, |s| {
            role_candidate(s, &board, &project, &squad, &host, &session, now())
        })
    })();
    finish(what, reply)
}

/// `fleet role elect`
pub fn elect_cmd(squad: String, owner: String) -> i32 {
    let what = "role elect";
    let (host, session) = match owner_arg(&owner) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let reply = (|| {
        let board = llm4cc(&home()?);
        with_store(what, |s| {
            role_elect(s, &board, &squad, &host, &session, now())
        })
    })();
    finish(what, reply)
}

/// `fleet role appoint`: clap holds the command to `--by supervisor`.
pub fn appoint_cmd(squad: String, to: String, quote: String) -> i32 {
    let what = "role appoint";
    let (host, session) = match owner_arg(&to) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let reply = (|| {
        let board = llm4cc(&home()?);
        with_store(what, |s| {
            role_appoint(s, &board, &squad, &host, &session, &quote, now())
        })
    })();
    finish(what, reply)
}

/// `fleet role object`. `owner` (`--as`) is given where an agent objects, none where the
/// supervisor does; clap holds the command to one of the two.
pub fn object_cmd(squad: String, owner: Option<String>, quote: String) -> i32 {
    let what = "role object";
    let who = match owner {
        Some(owner) => match owner_arg(&owner) {
            Ok((host, session)) => Actor::Agent { host, session },
            Err(e) => return usage(what, &e),
        },
        None => Actor::Supervisor {
            quote: quote.clone(),
        },
    };
    let reply = home().and_then(|home| {
        let board = llm4cc(&home);
        let at = now();
        let supervisor = crate::fleet_afk::read_at(crate::gate::unix_now());
        with_store(what, |s| {
            role_object(s, &board, &supervisor, &squad, &who, &quote, at)
        })
    });
    finish(what, reply)
}

/// The host a `--host` names, this machine's when not given.
fn host_or_here(host: Option<String>) -> Result<String, String> {
    host_arg(host.as_deref().unwrap_or("."))
}

/// `fleet role host-coordinator claim`. `quote` is given where the supervisor claims.
pub fn host_claim_cmd(host: Option<String>, owner: String, quote: Option<String>) -> i32 {
    let what = "role host-coordinator claim";
    let parsed = owner_arg(&owner).and_then(|owner| Ok((owner, host_or_here(host)?)));
    let ((of, session), host) = match parsed {
        Ok(parsed) => parsed,
        Err(e) => return usage(what, &e),
    };
    let reply = with_store(what, |s| {
        host_claim(s, &host, &of, &session, quote.as_deref(), now())
    });
    finish(what, reply)
}

/// `fleet role host-coordinator release`: the host is the one `--as` names.
pub fn host_release_cmd(owner: String) -> i32 {
    let what = "role host-coordinator release";
    let (host, session) = match owner_arg(&owner) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let reply = with_store(what, |s| host_release(s, &host, &session, now()));
    finish(what, reply)
}

/// `fleet role host-coordinator show`
pub fn host_show_cmd(host: Option<String>) -> i32 {
    let what = "role host-coordinator show";
    let host = match host_or_here(host) {
        Ok(host) => host,
        Err(e) => return usage(what, &e),
    };
    let reply = with_store(what, |s| host_show(s, &host));
    finish(what, reply)
}

/// `fleet role steward set`: clap holds the command to `--by supervisor`.
pub fn steward_set_cmd(to: String, quote: String) -> i32 {
    let what = "role steward set";
    let (host, session) = match owner_arg(&to) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let reply = with_store(what, |s| steward_appoint(s, &host, &session, &quote, now()));
    finish(what, reply)
}

/// `fleet role steward show`
pub fn steward_show_cmd() -> i32 {
    let what = "role steward show";
    finish(what, with_store(what, steward_show))
}

/// `fleet role show`
pub fn role_show_cmd(as_json: bool) -> i32 {
    let what = "role show";
    finish(what, with_store(what, |s| role_show(s, as_json)))
}

/// `fleet whoami`
pub fn whoami_cmd(owner: String, as_json: bool) -> i32 {
    let what = "whoami";
    let (host, session) = match owner_arg(&owner) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let reply = with_store(what, |s| whoami(s, &host, &session, as_json));
    finish(what, reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_test_turso::Sqlite;
    use crate::fleet_wake::BoardMessage;
    use std::cell::RefCell;

    fn some(v: &str) -> Option<String> {
        Some(v.to_owned())
    }

    fn agent() -> Actor {
        Actor::Agent {
            host: "h".into(),
            session: "s".into(),
        }
    }

    fn supervisor() -> Actor {
        Actor::Supervisor {
            quote: "改給 bsr".into(),
        }
    }

    /// A database with every table, and project `k` registered to `tools`.
    fn db() -> Sqlite {
        let db = Sqlite::new();
        db.store().sessions_ready().unwrap();
        crate::fleet_roles::ensure_tables(&db.store()).unwrap();
        project_register(&db.store(), "k", "tools", &agent(), false, 1).unwrap();
        db
    }

    fn add_row(db: &Sqlite, host: &str, session: &str, dir: &str, squad: &str) {
        db.exec(&format!(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad) VALUES ('{host}', '{session}', '{dir}', 'n', 't', {squad})"
        ));
    }

    fn projects(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings(
            "SELECT project, squad, source, registered_by, quote FROM claudecat_fleet_projects ORDER BY project",
        )
    }

    fn registered(project: &str, squad: &str, source: &str, by: &str) -> Vec<Option<String>> {
        vec![some(project), some(squad), some(source), some(by), None]
    }

    #[derive(Default)]
    struct FakeBoard {
        down: bool,
        /// (board, to, author, body) of every post tried.
        posts: RefCell<Vec<[String; 4]>>,
    }

    impl Board for FakeBoard {
        fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String> {
            self.posts
                .borrow_mut()
                .push([board, to, author, body].map(str::to_owned));
            if self.down {
                Err("board unreachable".to_owned())
            } else {
                Ok(())
            }
        }

        fn read(&self, _: &str, _: Option<u64>) -> Result<Vec<BoardMessage>, String> {
            unreachable!("a role command reads no board")
        }

        fn pending(&self, _: &str, _: &str) -> Result<Option<u64>, String> {
            unreachable!("a role command reads no board")
        }
    }

    fn down() -> FakeBoard {
        FakeBoard {
            down: true,
            ..FakeBoard::default()
        }
    }

    fn reply(code: i32, text: &str) -> Reply {
        Reply {
            text: text.to_owned(),
            code,
        }
    }

    fn roles(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings("SELECT scope, host, session, state FROM claudecat_fleet_roles")
    }

    /// `h/s` and `g/t` are in no squad yet.
    fn role_db() -> Sqlite {
        let db = db();
        add_row(&db, "h", "s", "/d", "NULL");
        add_row(&db, "g", "t", "/d", "NULL");
        db
    }

    fn candidacy(db: &Sqlite, board: &FakeBoard, project: &str, host: &str, name: &str) -> Reply {
        role_candidate(&db.store(), board, project, "tools", host, name, 7).unwrap()
    }

    fn objection(db: &Sqlite, board: &FakeBoard, supervisor: &Supervisor, who: &Actor) -> Reply {
        role_object(&db.store(), board, supervisor, "tools", who, "換人", 9).unwrap()
    }

    fn away() -> Supervisor {
        Supervisor::Afk {
            since: "2026-12-18T00:00:00Z".into(),
            until: None,
            note: None,
            maybe_back_at: None,
        }
    }

    #[test]
    fn candidate_posts_once() {
        let db = role_db();
        let board = FakeBoard::default();
        assert_eq!(
            candidacy(&db, &board, "k", "h", "s"),
            reply(0, "已登記 h/s 為 tools 的預備隊長（專案 k）")
        );
        assert_eq!(
            *board.posts.borrow(),
            vec![[
                "claude-code",
                "tools",
                "h/s",
                "預備隊長登記：h/s 登記為 tools（專案 k）的預備隊長。先到先得，可提出異議：claudecat fleet role object --squad tools --as <你的 H/S> --quote \"<理由>\"",
            ]
            .map(str::to_owned)]
        );
    }

    #[test]
    fn candidate_taken_posts_nothing() {
        let db = role_db();
        let board = FakeBoard::default();
        let taken = role_candidate(&db.store(), &board, "k", "bsr", "h", "s", 7).unwrap();
        assert_eq!(
            taken,
            reply(
                1,
                "專案 k 已屬小隊 tools（h/s 登記）；改用 claudecat fleet join --as h/s 加入"
            )
        );
        assert!(board.posts.borrow().is_empty());
        assert!(roles(&db).is_empty());
    }

    #[test]
    fn candidate_board_down_still_registered() {
        let db = role_db();
        assert_eq!(
            candidacy(&db, &down(), "k", "h", "s"),
            reply(
                0,
                "已登記 h/s 為 tools 的預備隊長（專案 k）\n已登記，但公告失敗：board unreachable"
            )
        );
        assert_eq!(
            roles(&db),
            vec![vec![some("tools"), some("h"), some("s"), some("reserve")]]
        );
    }

    #[test]
    fn candidate_again_is_already_reserve() {
        let db = role_db();
        let board = FakeBoard::default();
        candidacy(&db, &board, "k", "h", "s");
        assert_eq!(
            candidacy(&db, &board, "k", "h", "s"),
            reply(0, "你已是 tools 的預備隊長")
        );
        assert_eq!(board.posts.borrow().len(), 1);
    }

    #[test]
    fn candidate_refusals_each_say_why() {
        let db = role_db();
        add_row(&db, "h", "b", "/d", "'bsr'");
        let board = FakeBoard::default();
        assert_eq!(
            candidacy(&db, &board, "k", "h", "gone"),
            reply(
                1,
                "沒有 h/gone 的 session 列；先用 claudecat fleet sessions set 建立"
            )
        );
        assert_eq!(
            candidacy(&db, &board, "k", "h", "b"),
            reply(1, "h/b 在小隊 bsr，不能登記為 tools 的預備隊長")
        );
        assert!(board.posts.borrow().is_empty());
        candidacy(&db, &board, "k", "h", "s");
        assert_eq!(
            candidacy(&db, &board, "k", "g", "t"),
            reply(1, "小隊 tools 已有 h/s：預備隊長（未經指定或選出）")
        );
        assert_eq!(board.posts.borrow().len(), 1);
    }

    #[test]
    fn candidate_who_is_captain_is_not_called_reserve() {
        let db = role_db();
        add_row(&db, "h", "c", "/d", "'tools'");
        role_appoint(
            &db.store(),
            &FakeBoard::default(),
            "tools",
            "h",
            "c",
            "你帶",
            5,
        )
        .unwrap();
        assert_eq!(
            candidacy(&db, &FakeBoard::default(), "k", "h", "c"),
            reply(0, "你已是 tools 的隊長（監督指定）")
        );
    }

    #[test]
    fn elect_single_host_says_why() {
        let db = role_db();
        candidacy(&db, &FakeBoard::default(), "k", "h", "s");
        let elect = |host: &str, name: &str| {
            role_elect(&db.store(), &FakeBoard::default(), "tools", host, name, 8).unwrap()
        };
        assert_eq!(
            elect("h", "s"),
            reply(1, "小隊 tools 目前只在 1 台機器上，跨兩台以上才能申請當選")
        );
        assert_eq!(
            elect("g", "t"),
            reply(1, "g/t 不是 tools 的預備隊長，不能申請當選")
        );
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET squad = 'tools' WHERE session = 't'");
        assert_eq!(elect("h", "s"), reply(0, "h/s 當選 tools 的隊長"));
        assert_eq!(
            role_elect(&db.store(), &FakeBoard::default(), "bsr", "h", "s", 8).unwrap(),
            reply(
                1,
                "小隊 bsr 沒有預備隊長；先用 claudecat fleet role candidate 登記"
            )
        );
    }

    #[test]
    fn appoint_announces_to_the_squad() {
        let db = role_db();
        add_row(&db, "h", "c", "/d", "'tools'");
        let board = FakeBoard::default();
        let done = role_appoint(&db.store(), &board, "tools", "h", "c", "你帶", 5).unwrap();
        assert_eq!(done, reply(0, "已指定 h/c 為 tools 的隊長"));
        assert_eq!(
            *board.posts.borrow(),
            vec![[
                "claude-code",
                "tools",
                "supervisor",
                "監督指定 h/c 為 tools 的隊長。"
            ]
            .map(str::to_owned)]
        );
        let unheard = role_appoint(&db.store(), &down(), "tools", "h", "c", "你帶", 6).unwrap();
        assert_eq!(
            unheard,
            reply(
                0,
                "已指定 h/c 為 tools 的隊長\n已指定，但公告失敗：board unreachable"
            )
        );
    }

    #[test]
    fn appoint_and_object_refuse_an_empty_quote() {
        let db = role_db();
        add_row(&db, "h", "c", "/d", "'tools'");
        let board = FakeBoard::default();
        let done = role_appoint(&db.store(), &board, "tools", "h", "c", " ", 5).unwrap();
        assert_eq!(done.code, 2);
        let who = Actor::Supervisor { quote: " ".into() };
        let done = role_object(&db.store(), &board, &away(), "tools", &who, " ", 9).unwrap();
        assert_eq!(done.code, 2);
        assert!(board.posts.borrow().is_empty());
        assert!(roles(&db).is_empty());
    }

    /// `h/c` is appointed captain of tools, `h/m` sails in it.
    fn appointed_db() -> Sqlite {
        let db = role_db();
        add_row(&db, "h", "c", "/d", "'tools'");
        add_row(&db, "h", "m", "/d", "'tools'");
        role_appoint(
            &db.store(),
            &FakeBoard::default(),
            "tools",
            "h",
            "c",
            "你帶",
            5,
        )
        .unwrap();
        db
    }

    fn member() -> Actor {
        Actor::Agent {
            host: "h".into(),
            session: "m".into(),
        }
    }

    const REVOKED: &str =
        "已撤銷 tools 的隊長 h/c（隊長（監督指定））\n公告：已發到 claude-code（To: tools）";

    #[test]
    fn object_told_on_return_line() {
        let db = appointed_db();
        assert_eq!(
            objection(&db, &FakeBoard::default(), &away(), &member()),
            reply(0, &format!("{REVOKED}\n監督不在，已排進監督回來的摘要"))
        );
        let db = appointed_db();
        assert_eq!(
            objection(&db, &FakeBoard::default(), &Supervisor::Present, &member()),
            reply(0, REVOKED)
        );
    }

    #[test]
    fn object_that_changes_nothing_says_so() {
        let db = appointed_db();
        assert_eq!(
            objection(&db, &down(), &away(), &member()),
            reply(
                1,
                "監督指定的隊長要先在隊內公告才能撤銷；公告失敗：board unreachable；沒有任何更動"
            )
        );
        assert_eq!(roles(&db).len(), 1);
        let outsider = Actor::Agent {
            host: "g".into(),
            session: "t".into(),
        };
        assert_eq!(
            objection(&db, &FakeBoard::default(), &away(), &outsider),
            reply(1, "g/t 不是小隊 tools 的隊員，不能提出異議；沒有任何更動")
        );
        let none = role_object(
            &db.store(),
            &FakeBoard::default(),
            &away(),
            "bsr",
            &supervisor(),
            "換人",
            9,
        )
        .unwrap();
        assert_eq!(none, reply(1, "小隊 bsr 沒有隊長登記；沒有任何更動"));
    }

    #[test]
    fn object_with_an_unreadable_notice_target_is_a_failed_post() {
        let db = appointed_db();
        db.exec("INSERT INTO claudecat_fleet_coordinators (squad, backup, created_at, updated_at) VALUES ('tools', 'ops', 1, 1) ON CONFLICT(squad) DO UPDATE SET backup = excluded.backup");
        let board = FakeBoard::default();
        assert_eq!(
            objection(&db, &board, &Supervisor::Present, &supervisor()),
            reply(
                0,
                "已撤銷 tools 的隊長 h/c（隊長（監督指定））\n公告失敗：the backup of squad tools is not aib:BOARD:TO"
            )
        );
        assert!(board.posts.borrow().is_empty());
        assert!(roles(&db).is_empty());
    }

    #[test]
    fn object_revokes_and_tells_a_failed_post() {
        let db = appointed_db();
        assert_eq!(
            objection(&db, &down(), &Supervisor::Present, &supervisor()),
            reply(
                0,
                "已撤銷 tools 的隊長 h/c（隊長（監督指定））\n公告失敗：board unreachable"
            )
        );
        assert!(roles(&db).is_empty());
    }

    #[test]
    fn join_text_no_squad_suggests_candidate() {
        let db = db();
        let reply = join(&db.store(), "other", "h", "s", false, 7).unwrap();
        assert_eq!(reply.code, 0);
        assert_eq!(
            reply.text,
            "沒有負責 other 的小隊；可登記預備隊長：claudecat fleet role candidate --squad <名稱> --as h/s"
        );
    }

    #[test]
    fn join_text_other_squad_exit_1() {
        let db = db();
        add_row(&db, "h", "s", "/d", "'bsr'");
        let reply = join(&db.store(), "k", "h", "s", false, 7).unwrap();
        assert_eq!(reply.code, 1);
        assert_eq!(
            reply.text,
            "這個 session 在小隊 bsr，專案 k 屬小隊 tools；不改，請自行處理"
        );
    }

    #[test]
    fn join_text_joined_already_in_and_no_row() {
        let db = db();
        let none = join(&db.store(), "k", "h", "s", false, 7).unwrap();
        assert_eq!(
            (none.code, none.text.as_str()),
            (1, "專案屬小隊 tools，但本機沒有 h/s 的 session 列；先用 claudecat fleet sessions set 建立")
        );
        add_row(&db, "h", "s", "/d", "NULL");
        let joined = join(&db.store(), "k", "h", "s", false, 7).unwrap();
        assert_eq!((joined.code, joined.text.as_str()), (0, "已加入小隊 tools"));
        let again = join(&db.store(), "k", "h", "s", false, 7).unwrap();
        assert_eq!((again.code, again.text.as_str()), (0, "已在小隊 tools"));
    }

    #[test]
    fn join_json_shape() {
        let db = db();
        add_row(&db, "h", "s", "/d", "'bsr'");
        add_row(&db, "h", "free", "/e", "NULL");
        let ask = |project: &str, session: &str| {
            let reply = join(&db.store(), project, "h", session, true, 7).unwrap();
            let value: serde_json::Value = serde_json::from_str(&reply.text).unwrap();
            (reply.code, value)
        };
        for (project, session, code, outcome, squad) in [
            ("k", "free", 0, "joined", json!("tools")),
            ("k", "free", 0, "already-in", json!("tools")),
            ("k", "s", 1, "other-squad", json!("tools")),
            ("k", "gone", 1, "no-row", json!("tools")),
            ("x", "s", 0, "no-squad", json!(null)),
        ] {
            assert_eq!(
                ask(project, session),
                (
                    code,
                    json!({"project": project, "outcome": outcome, "squad": squad})
                )
            );
        }
    }

    #[test]
    fn project_show_text_and_json() {
        let db = db();
        let shown = project_show(&db.store(), "k", false).unwrap();
        assert_eq!(
            (shown.code, shown.text.as_str()),
            (0, "專案：k\n小隊：tools")
        );
        let shown = project_show(&db.store(), "k", true).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&shown.text).unwrap(),
            json!({"project": "k", "squad": "tools", "source": "manual"})
        );
    }

    #[test]
    fn project_show_json_unregistered() {
        let db = db();
        let shown = project_show(&db.store(), "x", true).unwrap();
        assert_eq!(shown.code, 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&shown.text).unwrap(),
            json!({"project": "x", "squad": null, "source": null})
        );
        assert_eq!(
            project_show(&db.store(), "x", false).unwrap().text,
            "專案：x\n小隊：未登記"
        );
    }

    #[test]
    fn project_register_four_outcomes() {
        let db = db();
        let store = db.store();
        let new = project_register(&store, "j", "tools", &agent(), false, 2).unwrap();
        assert_eq!(
            (new.code, new.text.as_str()),
            (0, "已登記專案 j 屬小隊 tools")
        );
        let same = project_register(&store, "k", "tools", &agent(), false, 2).unwrap();
        assert_eq!(
            (same.code, same.text.as_str()),
            (0, "專案 k 已屬小隊 tools，沒有變更")
        );
        let taken = project_register(&store, "k", "bsr", &agent(), false, 2).unwrap();
        assert_eq!(
            (taken.code, taken.text.as_str()),
            (1, "專案 k 已屬小隊 tools（h/s 登記），不改")
        );
        let replaced = project_register(&store, "k", "bsr", &supervisor(), true, 2).unwrap();
        assert_eq!(
            (replaced.code, replaced.text.as_str()),
            (0, "專案 k 改屬小隊 bsr（原小隊 tools）")
        );
        assert_eq!(
            projects(&db),
            vec![
                registered("j", "tools", "manual", "h/s"),
                vec![
                    some("k"),
                    some("bsr"),
                    some("manual"),
                    some("supervisor"),
                    some("改給 bsr")
                ],
            ]
        );
    }

    #[test]
    fn project_register_replace_needs_supervisor() {
        let db = db();
        let reply = project_register(&db.store(), "k", "bsr", &agent(), true, 2).unwrap();
        assert_eq!(reply.code, 2);
        assert!(reply.text.contains("--by supervisor"), "{}", reply.text);
        assert_eq!(
            projects(&db),
            vec![registered("k", "tools", "manual", "h/s")]
        );
    }

    #[test]
    fn project_register_refuses_an_empty_quote() {
        let db = db();
        let who = Actor::Supervisor { quote: " ".into() };
        let reply = project_register(&db.store(), "k", "bsr", &who, true, 2).unwrap();
        assert_eq!(reply.code, 2);
        assert_eq!(
            projects(&db),
            vec![registered("k", "tools", "manual", "h/s")]
        );
    }

    /// `/a` and `/b` are the projects `k` (tools' already) and `n`; `/c` two squads'; `/gone`
    /// no project at all.
    fn backfill_db() -> Sqlite {
        let db = db();
        add_row(&db, "h", "a", "/a", "'bsr'");
        add_row(&db, "h", "b", "/b", "'bsr'");
        add_row(&db, "h", "c1", "/c", "'bsr'");
        add_row(&db, "h", "c2", "/c", "'tools'");
        add_row(&db, "h", "g", "/gone", "'bsr'");
        add_row(&db, "elsewhere", "e", "/e", "'bsr'");
        db
    }

    fn key(dir: &str) -> Option<String> {
        match dir {
            "/a" => some("k"),
            "/b" => some("n"),
            "/c" => some("two"),
            "/e" => some("far"),
            _ => None,
        }
    }

    const LEFT: &str =
        "衝突：two 的 session 列分屬小隊 bsr、tools，不寫\n略過：h/g 的目錄 /gone 說不出專案";

    #[test]
    fn backfill_preview_writes_nothing() {
        let db = backfill_db();
        let reply = backfill(&db.store(), "h", &key, false, 9).unwrap();
        assert_eq!(reply.code, 0);
        assert_eq!(
            reply.text,
            format!("將寫入：k → bsr\n將寫入：n → bsr\n{LEFT}\n預覽：加 --apply 才寫入")
        );
        assert_eq!(
            projects(&db),
            vec![registered("k", "tools", "manual", "h/s")]
        );
    }

    #[test]
    fn backfill_apply_writes_and_reports_taken() {
        let db = backfill_db();
        let reply = backfill(&db.store(), "h", &key, true, 9).unwrap();
        assert_eq!(reply.code, 1);
        assert_eq!(
            reply.text,
            format!("{LEFT}\nk：已屬其他小隊：tools\nn：已登記")
        );
        assert_eq!(
            projects(&db),
            vec![
                registered("k", "tools", "manual", "h/s"),
                registered("n", "bsr", "backfill", "h"),
            ]
        );
    }

    #[test]
    fn backfill_apply_exit_1_for_a_conflict_alone() {
        let db = db();
        add_row(&db, "h", "c1", "/c", "'bsr'");
        add_row(&db, "h", "c2", "/c", "'tools'");
        assert_eq!(backfill(&db.store(), "h", &key, false, 9).unwrap().code, 0);
        assert_eq!(backfill(&db.store(), "h", &key, true, 9).unwrap().code, 1);
    }

    #[test]
    fn backfill_apply_exit_1_for_a_taken_alone() {
        let db = db();
        add_row(&db, "h", "a", "/a", "'bsr'");
        assert_eq!(
            backfill(&db.store(), "h", &key, true, 9).unwrap(),
            reply(1, "k：已屬其他小隊：tools")
        );
    }

    #[test]
    fn backfill_apply_tells_same_and_failed() {
        let db = db();
        add_row(&db, "h", "a", "/a", "'tools'");
        assert_eq!(
            backfill(&db.store(), "h", &key, true, 9).unwrap(),
            reply(0, "k：未變更（已是同一小隊）")
        );
        add_row(&db, "h", "b", "/b", "'bsr'");
        db.exec("CREATE TRIGGER no_write BEFORE INSERT ON claudecat_fleet_projects BEGIN SELECT RAISE(ABORT, 'refused'); END");
        let failed = backfill(&db.store(), "h", &key, true, 9).unwrap();
        assert_eq!(failed.code, 1);
        assert!(failed.text.contains("：失敗："), "{}", failed.text);
        assert!(!failed.text.contains("寫入："), "{}", failed.text);
    }

    #[test]
    fn project_arg_keeps_dir_keys() {
        for key in ["dir:~/.claude-code-router", "dir:~/ainews", "dir:/abs/path"] {
            assert_eq!(project_arg(key), key);
        }
    }

    #[test]
    fn project_arg_normalizes_urls() {
        assert_eq!(project_arg("https://github.com/a/b.git"), "github.com/a/b");
    }

    #[test]
    fn backfill_with_nothing_to_write_says_so() {
        let db = db();
        let reply = backfill(&db.store(), "h", &key, false, 9).unwrap();
        assert_eq!(reply.text, "沒有可寫入的專案\n預覽：加 --apply 才寫入");
    }

    #[test]
    fn row_dir_that_is_not_absolute_names_no_project() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("p")).unwrap();
        let home = home.path().to_str().unwrap();
        assert_eq!(row_project("~/p", home), some("dir:~/p"));
        // relative: it would be read from wherever the command happens to run
        assert_eq!(row_project("src", home), None);
    }

    /// `h/s` is reserve of tools, which `g/t` sails in too: two hosts.
    fn electable_db() -> Sqlite {
        let db = role_db();
        candidacy(&db, &FakeBoard::default(), "k", "h", "s");
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET squad = 'tools' WHERE session = 't'");
        db
    }

    #[test]
    fn elect_announces_to_the_squad() {
        let db = electable_db();
        let board = FakeBoard::default();
        let done = role_elect(&db.store(), &board, "tools", "h", "s", 8).unwrap();
        assert_eq!(done, reply(0, "h/s 當選 tools 的隊長"));
        assert_eq!(
            *board.posts.borrow(),
            vec![[
                "claude-code",
                "tools",
                "h/s",
                "隊長當選：h/s 經 Agent 選出為 tools 的隊長（先到先得，可提出異議）。"
            ]
            .map(str::to_owned)]
        );
    }

    #[test]
    fn elect_board_down_still_elected() {
        let db = electable_db();
        let done = role_elect(&db.store(), &down(), "tools", "h", "s", 8).unwrap();
        assert_eq!(
            done,
            reply(
                0,
                "h/s 當選 tools 的隊長\n已當選，但公告失敗：board unreachable"
            )
        );
        assert_eq!(
            roles(&db),
            vec![vec![some("tools"), some("h"), some("s"), some("captain")]]
        );
    }

    /// `h/c` captain of tools and coordinator of `h`, `h/m` in it, `g/t` in no squad.
    fn shown_db() -> Sqlite {
        let db = appointed_db();
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET flagship = 1 WHERE session = 'c'");
        host_claim(&db.store(), "h", "h", "c", None, 6).unwrap();
        steward_appoint(&db.store(), "h", "c", "工具", 6).unwrap();
        db
    }

    #[test]
    fn role_show_text_lines() {
        let db = shown_db();
        assert_eq!(
            role_show(&db.store(), false).unwrap(),
            reply(
                0,
                "tools  隊長（監督指定）  旗艦 h/c  啟用 1 台／共 1 台\n同機協調員：h/c\n總管：h/c：工具"
            )
        );
        let empty = Sqlite::new();
        assert_eq!(
            role_show(&empty.store(), false).unwrap(),
            reply(0, "同機協調員：-\n總管：由各隊長兼任")
        );
    }

    #[test]
    fn role_show_json_is_view_json() {
        let db = shown_db();
        let shown = role_show(&db.store(), true).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&shown.text).unwrap(),
            roles_view(&db.store()).unwrap().to_json()
        );
    }

    fn who(db: &Sqlite, host: &str, session: &str) -> Value {
        let reply = whoami(&db.store(), host, session, true).unwrap();
        assert_eq!(reply.code, 0);
        serde_json::from_str(&reply.text).unwrap()
    }

    #[test]
    fn whoami_json_keys() {
        let db = shown_db();
        let value = who(&db, "h", "c");
        let mut keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "captain",
                "host_coordinator",
                "is_captain",
                "known",
                "session",
                "squad",
                "steward"
            ]
        );
        assert_eq!(
            value,
            json!({"session": "h/c", "known": true, "squad": "tools",
                "captain": {"label": "隊長（監督指定）", "host": "h", "session": "c",
                    "state": "captain", "basis": "supervisor", "quote": "你帶", "by": "supervisor"},
                "is_captain": true,
                "host_coordinator": {"host": "h", "session": "c", "basis": "claimed"},
                "steward": {"host": "h", "session": "c", "quote": "工具"}})
        );
        let mate = who(&db, "h", "m");
        assert_eq!(mate["is_captain"], json!(false));
        assert_eq!(mate["captain"]["session"], json!("c"));
        assert_eq!(
            whoami(&db.store(), "h", "c", false).unwrap().text,
            "session：h/c\n小隊：tools\n隊長：隊長（監督指定） h/c\n本 session 是隊長：是\n同機協調員：h/c\n總管：h/c：工具"
        );
    }

    #[test]
    fn whoami_reserve_is_not_captain() {
        let db = role_db();
        candidacy(&db, &FakeBoard::default(), "k", "h", "s");
        let value = who(&db, "h", "s");
        assert_eq!(value["captain"]["state"], json!("reserve"));
        assert_eq!(value["is_captain"], json!(false));
        // a flagship with no role row: who, but not how
        let db = role_db();
        add_row(&db, "h", "f", "/d", "'bsr'");
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET flagship = 1 WHERE session = 'f'");
        let value = who(&db, "h", "f");
        assert_eq!(
            value["captain"],
            json!({"label": "預備隊長（未經指定或選出）", "host": "h", "session": "f",
                "state": null, "basis": null, "quote": null, "by": null})
        );
        assert_eq!(value["is_captain"], json!(false));
    }

    #[test]
    fn whoami_not_in_squad() {
        let db = shown_db();
        assert_eq!(
            who(&db, "g", "t"),
            json!({"session": "g/t", "known": true, "squad": null, "captain": null,
                "is_captain": false, "host_coordinator": null,
                "steward": {"host": "h", "session": "c", "quote": "工具"}})
        );
        assert_eq!(
            whoami(&db.store(), "g", "t", false).unwrap(),
            reply(
                0,
                "session：g/t\n小隊：-\n隊長：-\n本 session 是隊長：否\n同機協調員：-\n總管：h/c：工具"
            )
        );
    }

    #[test]
    fn whoami_unknown_session_exit_1() {
        let db = shown_db();
        assert_eq!(
            whoami(&db.store(), "g", "gone", false).unwrap(),
            reply(1, "沒有 g/gone 的 session 列")
        );
        let shown = whoami(&db.store(), "g", "gone", true).unwrap();
        assert_eq!(shown.code, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&shown.text).unwrap(),
            json!({"session": "g/gone", "known": false, "squad": null, "captain": null,
                "is_captain": false, "host_coordinator": null,
                "steward": {"host": "h", "session": "c", "quote": "工具"}})
        );
    }

    #[test]
    fn host_claim_held_exit_1() {
        let db = db();
        let claim = |session: &str, quote: Option<&str>| {
            host_claim(&db.store(), "h", "h", session, quote, 6).unwrap()
        };
        assert_eq!(claim("a", None), reply(0, "h/a 成為 h 的同機協調員"));
        assert_eq!(claim("a", None), reply(0, "h/a 已是 h 的同機協調員"));
        assert_eq!(
            claim("b", None),
            reply(1, "h 的同機協調員是 h/a；沒有任何更動")
        );
        assert_eq!(
            host_show(&db.store(), "h").unwrap(),
            reply(0, "h 的同機協調員：h/a")
        );
        assert_eq!(
            claim("b", Some("換 b")),
            reply(0, "h/b 成為 h 的同機協調員")
        );
        assert_eq!(
            host_release(&db.store(), "h", "a", 7).unwrap(),
            reply(1, "h/a 不是 h 的同機協調員；沒有任何更動")
        );
        assert_eq!(
            host_release(&db.store(), "h", "b", 7).unwrap(),
            reply(0, "h/b 已放掉 h 的同機協調員")
        );
        assert_eq!(
            host_show(&db.store(), "h").unwrap(),
            reply(0, "h 的同機協調員：-")
        );
    }

    #[test]
    fn host_claim_and_steward_usage_errors_write_nothing() {
        let db = db();
        let other = host_claim(&db.store(), "h", "g", "s", None, 6).unwrap();
        assert_eq!(other.code, 2);
        let blank = host_claim(&db.store(), "h", "h", "s", Some(" "), 6).unwrap();
        assert_eq!(blank.code, 2);
        assert_eq!(
            steward_appoint(&db.store(), "h", "s", " ", 6).unwrap().code,
            2
        );
        assert!(roles(&db).is_empty());
        assert_eq!(
            steward_show(&db.store()).unwrap(),
            reply(0, "總管：由各隊長兼任")
        );
        assert_eq!(
            steward_appoint(&db.store(), "h", "s", "工具", 6).unwrap(),
            reply(0, "已指定 h/s 為總管")
        );
        assert_eq!(
            steward_show(&db.store()).unwrap(),
            reply(0, "總管：h/s：工具")
        );
    }

    /// `coordinator show`'s real text, with and without a flagship.
    fn rendered(flagship: Option<&crate::fleet_coordinator::FlagshipView>) -> String {
        crate::fleet_coordinator::render_show("tools", None, flagship, &[], &[], &[], None, false)
    }

    #[test]
    fn coordinator_show_captain_line_with_flagship() {
        let flagship = crate::fleet_coordinator::FlagshipView {
            host: "h".into(),
            session: "c".into(),
            launcher: None,
            actual_program: None,
            actual_fresh: false,
            snapshot_age_secs: None,
            snapshot_at: None,
            notify: None,
            enabled: Some(true),
        };
        let text = with_captain_line(&rendered(Some(&flagship)), Some("隊長（監督指定）"));
        assert!(
            text.starts_with(
                "squad: tools\n旗艦: h/c\n隊長：隊長（監督指定）\n  登記 launcher: -\n"
            ),
            "{text}"
        );
        assert_eq!(text.matches("隊長：").count(), 1, "{text}");
    }

    #[test]
    fn coordinator_show_captain_line_without_flagship() {
        let text = with_captain_line(&rendered(None), None);
        assert!(
            text.starts_with("squad: tools\n隊長：-\n旗艦: 此隊無旗艦\n"),
            "{text}"
        );
        assert_eq!(text.matches("隊長：").count(), 1, "{text}");
    }

    #[test]
    fn coordinator_show_has_captain_label() {
        let db = shown_db();
        let label = squad_captain_label(&db.store(), "tools").unwrap();
        assert_eq!(label, "隊長（監督指定）");
        assert_eq!(squad_captain_label(&db.store(), "bsr").unwrap(), "無隊長");
        let mut value = json!({"squad": "tools"});
        add_captain_label(&mut value, Some(&label));
        assert_eq!(value["captain_label"], json!("隊長（監督指定）"));
        add_captain_label(&mut value, None);
        assert_eq!(value.get("captain_label"), Some(&Value::Null));
    }
}
