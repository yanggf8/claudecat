//! The commands on projects and captains: `fleet project`, `fleet join`, `fleet captain` and
//! `fleet whoami`, and the captain line of `fleet coordinator show`.
//!
//! Each command is in two parts: a function over a `Store` that answers with the text to print
//! and the exit code, and a shell that reads this machine (its name, its directory, its home,
//! the clock) and prints. A captain command tells the squad on the board; the board is a seam.

use crate::fleet_afk::Supervisor;
use crate::fleet_cmd::{coordinator_owner, fail, home, host_arg, with_store};
use crate::fleet_project::{self, BackfillPlan, ProjectRow, Registered};
use crate::fleet_roles::captain::{self, EndOutcome, Standing, TakeOutcome, AWAY_SECS};
use crate::fleet_roles::join::JoinOutcome;
use crate::fleet_roles::view::{captain_label, roles_view, RolesView};
use crate::fleet_roles::{ensure_tables, watch, Actor, RoleRow};
use crate::fleet_sessions::{doubled_flagships, expand, printable, Doubled, Listed};
use crate::fleet_store::{Http, Store, UreqHttp};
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
            "沒有負責 {project} 的小隊；可登記：claudecat fleet project register --squad <名稱> --as {owner}"
        ),
    };
    Ok(Reply { text, code })
}

fn refused(text: String) -> Reply {
    Reply { text, code: 1 }
}

/// Where a session's squad was read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SquadSource {
    Row,
    Project,
}

impl SquadSource {
    fn as_str(self) -> &'static str {
        match self {
            SquadSource::Row => "row",
            SquadSource::Project => "project",
        }
    }
}

/// The project of the directory this command runs in, asked only where a row says no squad.
/// `None` where the session is on another machine: this directory says nothing of it.
type Here<'a> = Option<&'a dyn Fn() -> Result<String, String>>;

/// The row of `host`/`session`.
fn session_row<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
) -> Result<Option<Listed>, String> {
    let (rows, doubled) = store.squad_rows()?;
    warn(&doubled);
    let row = rows
        .into_iter()
        .find(|r| r.host == host && r.session == session);
    if row.as_ref().is_some_and(|r| r.squad_unread) {
        return Err(format!("the squad of {host}/{session} cannot be read"));
    }
    Ok(row)
}

/// The squad a session is in: its row's, else the one that looks after the project here.
fn squad_of<H: Http>(
    store: &Store<'_, H>,
    row: Option<&Listed>,
    here: Here,
) -> Result<Option<(String, SquadSource)>, String> {
    if let Some(squad) = row.and_then(|r| r.squad.clone()) {
        return Ok(Some((squad, SquadSource::Row)));
    }
    let Some(here) = here else {
        return Ok(None);
    };
    let mut project = here()?;
    loop {
        if let Some(row) = fleet_project::lookup(store, &project)? {
            return Ok(Some((row.squad, SquadSource::Project)));
        }
        // A remote names the project from any directory of it. A directory's own key does not:
        // the directories above it are asked, short of the home and the root.
        let above = match project.strip_prefix("dir:").and(project.rsplit_once('/')) {
            Some((above, _)) if !matches!(above, "dir:" | "dir:~") => above.to_owned(),
            _ => return Ok(None),
        };
        project = above;
    }
}

/// Who asks for a change of captain, and why.
struct Ask {
    squad: Option<String>,
    /// `--as`: the session that takes, is named, or ends.
    host: String,
    session: String,
    /// The supervisor asks, not the session.
    supervisor: bool,
    /// The reason, or the supervisor's words.
    words: String,
    /// This command runs in a session another agent dispatched.
    dispatched: bool,
}

impl Ask {
    fn actor(&self) -> Actor {
        if self.supervisor {
            Actor::Supervisor {
                quote: self.words.clone(),
            }
        } else {
            Actor::Agent {
                host: self.host.clone(),
                session: self.session.clone(),
            }
        }
    }

    /// A change says why: a blank reason is a usage error.
    fn no_words(&self) -> Option<Reply> {
        let flag = if self.supervisor {
            "--quote"
        } else {
            "--reason"
        };
        self.words.trim().is_empty().then(|| Reply {
            text: format!("{flag} 不能是空的"),
            code: 2,
        })
    }
}

/// A captain as it is told: its label and who it is, and for whom it stands in.
fn captain_text(row: &RoleRow) -> String {
    let original = row
        .original()
        .map_or_else(String::new, |o| format!("（原隊長 {}）", printable(o)));
    format!(
        "{} {}{original}",
        captain_label(Some(row)),
        printable(&row.holder())
    )
}

const NO_SQUAD: &str = "這個專案還沒有小隊";

/// The seams of a command that changes a captain.
struct Told<'a, B: Board> {
    board: &'a B,
    supervisor: &'a dyn Fn() -> Supervisor,
}

fn captain_take<H: Http, B: Board>(
    store: &Store<'_, H>,
    told: &Told<'_, B>,
    ask: &Ask,
    here: Here,
    now: i64,
) -> Result<Reply, String> {
    if let Some(reply) = ask.no_words() {
        return Ok(reply);
    }
    let (host, session) = (ask.host.as_str(), ask.session.as_str());
    let me = printable(&format!("{host}/{session}"));
    if ask.dispatched || session.starts_with("sdk-") {
        return Ok(refused(
            "被派工的 session 不能當隊長，也不能指定隊長".to_owned(),
        ));
    }
    ready(store)?;
    ensure_tables(store)?;
    let Some(row) = session_row(store, host, session)? else {
        return Ok(refused(format!(
            "沒有 {me} 的 session 列；先用 claudecat fleet sessions set 建立"
        )));
    };
    if row.enabled != Some(true) {
        return Ok(refused(format!(
            "{me} 的 session 列沒有啟用，當掉不會重開，不能當隊長"
        )));
    }
    let squad = match (&row.squad, &ask.squad) {
        (Some(mine), Some(given)) if mine != given => {
            return Ok(refused(format!(
                "{me} 在小隊 {}，不能當 {} 的隊長",
                printable(mine),
                printable(given)
            )))
        }
        (_, Some(given)) => given.clone(),
        (_, None) => match (squad_of(store, Some(&row), here)?, here) {
            (Some((squad, _)), _) => squad,
            (None, Some(_)) => {
                return Ok(refused(format!(
                "{NO_SQUAD}；用 --squad 說是哪一隊，或先用 claudecat fleet project register 登記"
            )))
            }
            (None, None) => {
                return Ok(refused(format!(
                    "{me} 在別台又沒有小隊；用 --squad 說是哪一隊"
                )))
            }
        },
    };
    let name = printable(&squad);
    let outcome = captain::take(store, &squad, host, session, &ask.actor(), &ask.words, now)?;
    let (mut lines, mut row_now) = match outcome {
        TakeOutcome::Taken(row) => (vec![format!("{name} 現在由{}帶", captain_text(&row))], row),
        TakeOutcome::Already(row) => (vec![format!("{name} 已經由{}帶", captain_text(&row))], row),
        TakeOutcome::Beaten(row) => {
            return Ok(refused(format!(
                "{name} 剛由{}帶；沒有任何更動",
                captain_text(&row)
            )))
        }
        TakeOutcome::Held(row, standing) => {
            let mine = format!("{host}/{session}");
            let why = match standing {
                Standing::There if row.original() == Some(mine.as_str()) => {
                    "他在，請等他交還".to_owned()
                }
                Standing::There => "他在".to_owned(),
                Standing::Away(secs) => format!(
                    "他不在 {} 分鐘，滿 {} 分鐘才能接手",
                    secs.max(0) / 60,
                    AWAY_SECS / 60
                ),
                Standing::CannotTell => {
                    "查不到他在不在（巡檢最近 30 分鐘沒有判斷），當作還在".to_owned()
                }
            };
            return Ok(refused(format!(
                "{name} 由{}帶：{why}；沒有任何更動",
                captain_text(&row)
            )));
        }
    };
    if row.on_demand {
        lines.push(format!(
            "提醒：{me} 是有事才開的 session，視窗關著時會算不在"
        ));
    }
    let (rest, whole) = captain::finish(
        store,
        told.board,
        told.supervisor,
        &mut row_now,
        now,
        &|| false,
    );
    lines.extend(rest);
    Ok(Reply {
        text: lines.join("\n"),
        code: i32::from(!whole),
    })
}

/// `runs` says whether a session runs, `None` where that cannot be told.
fn captain_end<H: Http, B: Board>(
    store: &Store<'_, H>,
    told: &Told<'_, B>,
    ask: &Ask,
    here: Here,
    runs: &dyn Fn(&str, &str) -> Option<bool>,
    now: i64,
) -> Result<Reply, String> {
    if let Some(reply) = ask.no_words() {
        return Ok(reply);
    }
    ready(store)?;
    ensure_tables(store)?;
    let me = printable(&format!("{}/{}", ask.host, ask.session));
    let row = session_row(store, &ask.host, &ask.session)?;
    let mine = squad_of(store, row.as_ref(), here)?.map(|(squad, _)| squad);
    let Some(squad) = ask.squad.clone().or_else(|| mine.clone()) else {
        return Ok(refused(format!(
            "說不出 {me} 的小隊；用 --squad 說是哪一隊"
        )));
    };
    let name = printable(&squad);
    let outcome = captain::end(
        store,
        told.board,
        told.supervisor,
        &squad,
        &ask.actor(),
        &ask.words,
        mine.as_deref() == Some(squad.as_str()),
        now,
    )?;
    Ok(match outcome {
        EndOutcome::Ended(row, lines) => {
            let mut text = format!("{}不再帶 {name}，現在沒有人在帶", captain_text(&row));
            for line in lines {
                text.push('\n');
                text.push_str(&line);
            }
            ok(text)
        }
        EndOutcome::HandedBack(mut row) => {
            let mut lines = vec![format!("{name} 已交還，由{}帶", captain_text(&row))];
            if let (Some(host), Some(session)) = (&row.host, &row.session) {
                match runs(host, session) {
                    Some(true) => {}
                    Some(false) => lines.push("警告：原隊長看起來沒有在跑".to_owned()),
                    None => lines.push("警告：查不到原隊長在不在".to_owned()),
                }
            }
            let (rest, whole) =
                captain::finish(store, told.board, told.supervisor, &mut row, now, &|| false);
            lines.extend(rest);
            Reply {
                text: lines.join("\n"),
                code: i32::from(!whole),
            }
        }
        EndOutcome::Nobody => refused(format!("{name} 沒有人在帶；沒有任何更動")),
        EndOutcome::NotMember => refused(format!(
            "{me} 不是小隊 {name} 的隊員，不能換人；沒有任何更動"
        )),
        EndOutcome::Supervisors(row) => refused(format!(
            "{name} 的{}是監督的指定，要換請問監督；沒有任何更動",
            captain_text(&row)
        )),
    })
}

fn captain_show<H: Http>(store: &Store<'_, H>, as_json: bool) -> Result<Reply, String> {
    ready(store)?;
    let view = roles_view(store)?;
    Ok(ok(if as_json {
        view.to_json().to_string()
    } else {
        view_text(&view)
    }))
}

/// Every squad in a line.
fn view_text(view: &RolesView) -> String {
    if view.squads.is_empty() {
        return "還沒有小隊".to_owned();
    }
    let lines: Vec<String> = view
        .squads
        .iter()
        .map(|s| {
            format!(
                "{}  {}  旗艦 {}  啟用 {} 台／共 {} 台",
                printable(&s.squad),
                s.captain
                    .as_ref()
                    .map_or_else(|| s.label.to_owned(), captain_text),
                printable(s.flagship.as_deref().unwrap_or("-")),
                s.hosts,
                s.all_hosts
            )
        })
        .collect();
    lines.join("\n")
}

/// What one session is: its squad, that squad's captain, and whether it is the captain itself.
/// The JSON keys are fixed, cort shows them; `host_coordinator` and `steward` are roles there
/// are no more.
fn whoami<H: Http>(
    store: &Store<'_, H>,
    host: &str,
    session: &str,
    here: Here,
    as_json: bool,
) -> Result<Reply, String> {
    ready(store)?;
    let view = roles_view(store)?;
    let row = session_row(store, host, session)?;
    let known = row.is_some();
    // a session with no row is not the same as one in no squad; on this machine its project says
    let code = i32::from(!known && here.is_none());
    let (squad, source) = squad_of(store, row.as_ref(), here)?.unzip();
    let shown = squad
        .as_deref()
        .and_then(|name| view.squads.iter().find(|s| s.squad == name));
    let captain = shown.and_then(|s| s.captain.as_ref());
    let is_captain = captain.is_some_and(|c| c.is(host, session));
    let me = format!("{host}/{session}");
    if as_json {
        let captain = captain.map(|c| {
            json!({"label": captain_label(Some(c)), "host": c.host, "session": c.session,
                "state": c.state, "basis": c.basis, "quote": c.quote, "by": c.by})
        });
        let text = json!({"session": me, "known": known, "squad": squad,
            "squad_source": source.map(SquadSource::as_str), "captain": captain,
            "is_captain": is_captain, "host_coordinator": null, "steward": null})
        .to_string();
        return Ok(Reply { text, code });
    }
    let Some(squad) = squad else {
        return Ok(Reply {
            text: match (known, here) {
                (_, Some(_)) => NO_SQUAD.to_owned(),
                (true, None) => format!("{} 沒有小隊", printable(&me)),
                (false, None) => format!("沒有 {} 的 session 列", printable(&me)),
            },
            code,
        });
    };
    Ok(ok(format!(
        "session：{}\n小隊：{}{}\n隊長：{}\n本 session 是隊長：{}",
        printable(&me),
        printable(&squad),
        match source {
            Some(SquadSource::Project) => "（依所在專案）",
            _ => "",
        },
        captain.map_or_else(|| captain_label(None).to_owned(), captain_text),
        if is_captain { "是" } else { "否" },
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
        .map_or(captain_label(None), |s| s.label)
        .to_owned())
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

/// `--as`, and whether that session is on this machine.
fn asking(owner: &str) -> Result<(String, String, bool), String> {
    let (host, session) = owner_arg(owner)?;
    let here = crate::host::resolve_host().as_deref() == Some(host.as_str());
    Ok((host, session, here))
}

fn read_supervisor() -> Supervisor {
    crate::fleet_afk::read_at(crate::gate::unix_now())
}

fn current_project() -> Result<String, String> {
    project_here(None)
}

/// `fleet captain take` and `fleet captain end`. `quote` is given where the supervisor asks,
/// `reason` where the session does; clap holds the command to one of the two.
fn captain_cmd(
    what: &str,
    squad: Option<String>,
    owner: &str,
    reason: Option<String>,
    quote: Option<String>,
    run: impl FnOnce(&Store<'static, UreqHttp>, &Told<'_, Llm4cc>, &Ask, Here) -> Result<Reply, String>,
) -> i32 {
    let (host, session, here) = match asking(owner) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let ask = Ask {
        squad,
        host,
        session,
        supervisor: quote.is_some(),
        words: quote.or(reason).unwrap_or_default(),
        dispatched: std::env::var("CORT_WAKE_CLAIM").as_deref() == Ok("0"),
    };
    let reply = home().and_then(|home| {
        let told = Told {
            board: &llm4cc(&home),
            supervisor: &read_supervisor,
        };
        let here: Here = if here { Some(&current_project) } else { None };
        with_store(what, |s| run(s, &told, &ask, here))
    });
    finish(what, reply)
}

/// `fleet captain take`
pub fn take_cmd(
    squad: Option<String>,
    owner: String,
    reason: Option<String>,
    quote: Option<String>,
) -> i32 {
    captain_cmd(
        "captain take",
        squad,
        &owner,
        reason,
        quote,
        |s, told, ask, here| captain_take(s, told, ask, here, now()),
    )
}

/// `fleet captain end`
pub fn end_cmd(
    squad: Option<String>,
    owner: String,
    reason: Option<String>,
    quote: Option<String>,
) -> i32 {
    captain_cmd(
        "captain end",
        squad,
        &owner,
        reason,
        quote,
        |s, told, ask, here| {
            let runs = |host: &str, session: &str| {
                let stale = crate::fleet_cmd::report_stale_limit_secs();
                watch::runs(&s.list().ok()?, host, session, now(), stale)
            };
            captain_end(s, told, ask, here, &runs, now())
        },
    )
}

/// `fleet captain show`
pub fn captain_show_cmd(as_json: bool) -> i32 {
    let what = "captain show";
    finish(what, with_store(what, |s| captain_show(s, as_json)))
}

/// `fleet whoami`
pub fn whoami_cmd(owner: String, as_json: bool) -> i32 {
    let what = "whoami";
    let (host, session, here) = match asking(&owner) {
        Ok(parts) => parts,
        Err(e) => return usage(what, &e),
    };
    let here: Here = if here { Some(&current_project) } else { None };
    let reply = with_store(what, |s| whoami(s, &host, &session, here, as_json));
    finish(what, reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_roles::testing::FakeBoard;
    use crate::fleet_test_turso::Sqlite;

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

    fn reply(code: i32, text: &str) -> Reply {
        Reply {
            text: text.to_owned(),
            code,
        }
    }

    /// `h/a`, `h/b` and `g/c` sail in tools, all of them enabled.
    fn squad_db() -> Sqlite {
        let db = db();
        for (host, session) in [("h", "a"), ("h", "b"), ("g", "c")] {
            add_row(&db, host, session, "/d", "'tools'");
        }
        db
    }

    fn ask(owner: &str, supervisor: bool, words: &str) -> Ask {
        let (host, session) = owner.split_once('/').unwrap();
        Ask {
            squad: None,
            host: host.into(),
            session: session.into(),
            supervisor,
            words: words.into(),
            dispatched: false,
        }
    }

    fn project_k() -> Result<String, String> {
        Ok("k".to_owned())
    }

    fn take_at(db: &Sqlite, board: &FakeBoard, ask: &Ask, here: Here, now: i64) -> Reply {
        let told = Told {
            board,
            supervisor: &|| Supervisor::Present,
        };
        captain_take(&db.store(), &told, ask, here, now).unwrap()
    }

    fn take(db: &Sqlite, ask: &Ask) -> Reply {
        take_at(db, &FakeBoard::default(), ask, None, 100)
    }

    fn end(db: &Sqlite, ask: &Ask, runs: Option<bool>) -> Reply {
        let told = Told {
            board: &FakeBoard::default(),
            supervisor: &|| Supervisor::Present,
        };
        captain_end(&db.store(), &told, ask, None, &|_, _| runs, 200).unwrap()
    }

    /// The patrol's word on whoever leads.
    fn judged(db: &Sqlite, away: &str, at: i64) {
        db.exec(&format!(
            "UPDATE claudecat_fleet_roles SET away_since = {away}, judged_at = {at}"
        ));
    }

    const POSTED: &str = "公告：已發到 claude-code（To: tools）";

    #[test]
    fn take_says_who_leads_and_a_second_is_told() {
        let db = squad_db();
        assert_eq!(
            take(&db, &ask("h/a", false, "要改版")),
            reply(
                0,
                &format!("tools 現在由隊長（自己出來帶） h/a帶\n{POSTED}")
            )
        );
        assert_eq!(
            take(&db, &ask("h/a", false, "要改版")),
            reply(0, "tools 已經由隊長（自己出來帶） h/a帶")
        );
        let refusal = |now| {
            take_at(
                &db,
                &FakeBoard::default(),
                &ask("h/b", false, "我來"),
                None,
                now,
            )
        };
        let held = |why: &str| {
            reply(
                1,
                &format!("tools 由隊長（自己出來帶） h/a帶：{why}；沒有任何更動"),
            )
        };
        let unknown = held("查不到他在不在（巡檢最近 30 分鐘沒有判斷），當作還在");
        assert_eq!(refusal(5000), unknown);
        judged(&db, "NULL", 5000);
        assert_eq!(refusal(5000), held("他在"));
        judged(&db, "4000", 5000);
        assert_eq!(refusal(5000), held("他不在 16 分鐘，滿 30 分鐘才能接手"));
        // the last word is as old as that itself
        judged(&db, "1000", 3200);
        assert_eq!(refusal(5000), unknown);
        assert_eq!(refusal(4999).code, 0);
    }

    #[test]
    fn take_refuses_who_cannot_lead() {
        let db = squad_db();
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET enabled = 0 WHERE session = 'b'");
        add_row(&db, "h", "sdk-1", "/d", "'tools'");
        let told = "被派工的 session 不能當隊長，也不能指定隊長";
        assert_eq!(take(&db, &ask("h/sdk-1", false, "r")), reply(1, told));
        let mut dispatched = ask("h/a", false, "r");
        dispatched.dispatched = true;
        assert_eq!(take(&db, &dispatched), reply(1, told));
        assert_eq!(
            take(&db, &ask("h/gone", false, "r")),
            reply(
                1,
                "沒有 h/gone 的 session 列；先用 claudecat fleet sessions set 建立"
            )
        );
        assert_eq!(
            take(&db, &ask("h/b", true, "你帶")),
            reply(1, "h/b 的 session 列沒有啟用，當掉不會重開，不能當隊長")
        );
        let mut other = ask("h/a", false, "r");
        other.squad = some("bsr");
        assert_eq!(
            take(&db, &other),
            reply(1, "h/a 在小隊 tools，不能當 bsr 的隊長")
        );
        assert_eq!(
            take(&db, &ask("h/a", false, " ")),
            reply(2, "--reason 不能是空的")
        );
        assert_eq!(
            take(&db, &ask("h/a", true, "")),
            reply(2, "--quote 不能是空的")
        );
        assert!(roles_view(&db.store()).unwrap().squads[0].captain.is_none());
    }

    #[test]
    fn take_of_a_row_in_no_squad_goes_by_the_project_here() {
        let db = db();
        add_row(&db, "h", "s", "/d", "NULL");
        let ask = ask("h/s", false, "r");
        assert_eq!(
            take(&db, &ask),
            reply(1, "h/s 在別台又沒有小隊；用 --squad 說是哪一隊")
        );
        let none = || Ok("other".to_owned());
        assert_eq!(
            take_at(&db, &FakeBoard::default(), &ask, Some(&none), 100),
            reply(
                1,
                "這個專案還沒有小隊；用 --squad 說是哪一隊，或先用 claudecat fleet project register 登記"
            )
        );
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET on_demand = 1");
        let done = take_at(&db, &FakeBoard::default(), &ask, Some(&project_k), 100);
        assert_eq!(
            done,
            reply(
                0,
                &format!("tools 現在由隊長（自己出來帶） h/s帶\n提醒：h/s 是有事才開的 session，視窗關著時會算不在\n{POSTED}")
            )
        );
        // it is in the squad now, and its flagship
        assert_eq!(
            db.query_strings("SELECT squad, flagship FROM claudecat_fleet_sessions_v2"),
            vec![vec![some("tools"), some("1")]]
        );
    }

    #[test]
    fn end_by_who_may_and_by_who_may_not() {
        let db = squad_db();
        add_row(&db, "h", "x", "/d", "'bsr'");
        assert_eq!(
            end(&db, &ask("h/a", false, "r"), None),
            reply(1, "tools 沒有人在帶；沒有任何更動")
        );
        take(&db, &ask("h/a", true, "你帶"));
        let mut outsider = ask("h/x", false, "r");
        outsider.squad = some("tools");
        assert_eq!(
            end(&db, &outsider, None),
            reply(1, "h/x 不是小隊 tools 的隊員，不能換人；沒有任何更動")
        );
        assert_eq!(
            end(&db, &ask("h/b", false, "r"), None),
            reply(
                1,
                "tools 的隊長（監督指定） h/a是監督的指定，要換請問監督；沒有任何更動"
            )
        );
        assert_eq!(
            end(&db, &ask("h/a", true, "先不用"), None),
            reply(
                0,
                "隊長（監督指定） h/a不再帶 tools，現在沒有人在帶\n公告：已發到 claude-code（To: tools,a）"
            )
        );
        assert_eq!(end(&db, &ask("h/a", false, " "), None).code, 2);
    }

    #[test]
    fn hand_back_warns_where_the_original_is_not_seen() {
        for (runs, warning) in [
            (Some(true), ""),
            (Some(false), "\n警告：原隊長看起來沒有在跑"),
            (None, "\n警告：查不到原隊長在不在"),
        ] {
            let db = squad_db();
            take(&db, &ask("h/a", true, "你帶"));
            judged(&db, "100", 1900);
            let acting = take_at(
                &db,
                &FakeBoard::default(),
                &ask("h/b", false, "有事"),
                None,
                1900,
            );
            assert!(
                acting
                    .text
                    .starts_with("tools 現在由代理隊長 h/b（原隊長 h/a）帶\n"),
                "{acting:?}"
            );
            let told = Told {
                board: &FakeBoard::default(),
                supervisor: &|| Supervisor::Present,
            };
            let ask = ask("h/b", false, "派了 #1 給 g/c");
            let done = captain_end(&db.store(), &told, &ask, None, &|_, _| runs, 2000).unwrap();
            assert_eq!(
                done,
                reply(
                    0,
                    &format!("tools 已交還，由隊長（監督指定） h/a帶{warning}\n公告：已發到 claude-code（To: tools,a）")
                )
            );
        }
    }

    #[test]
    fn a_flagship_that_cannot_move_is_said_and_mended_by_the_same_command() {
        let db = squad_db();
        let board = FakeBoard::default();
        db.exec("CREATE TRIGGER t BEFORE UPDATE OF flagship ON claudecat_fleet_sessions_v2 BEGIN SELECT RAISE(ABORT, 'boom'); END");
        let done = take_at(&db, &board, &ask("h/a", false, "r"), None, 100);
        assert_eq!(done.code, 1);
        assert!(done.text.contains("旗艦還沒移過去：") && done.text.contains("boom"));
        assert_eq!(who(&db, "h", "a")["is_captain"], json!(true));
        db.exec("DROP TRIGGER t");
        assert_eq!(
            take_at(&db, &board, &ask("h/a", false, "r"), None, 101),
            reply(0, "tools 已經由隊長（自己出來帶） h/a帶")
        );
        assert_eq!(
            db.query_strings("SELECT session FROM claudecat_fleet_sessions_v2 WHERE flagship = 1"),
            vec![vec![some("a")]]
        );
        assert_eq!(board.posts.borrow().len(), 1);
    }

    #[test]
    fn join_text_no_squad_suggests_registering() {
        let db = db();
        let reply = join(&db.store(), "other", "h", "s", false, 7).unwrap();
        assert_eq!(reply.code, 0);
        assert_eq!(
            reply.text,
            "沒有負責 other 的小隊；可登記：claudecat fleet project register --squad <名稱> --as h/s"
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

    #[test]
    fn captain_show_text_lines() {
        let db = squad_db();
        add_row(&db, "h", "x", "/d", "'bsr'");
        take(&db, &ask("h/a", true, "你帶"));
        assert_eq!(
            captain_show(&db.store(), false).unwrap(),
            reply(
                0,
                "bsr  沒有人在帶  旗艦 -  啟用 1 台／共 1 台\ntools  隊長（監督指定） h/a  旗艦 h/a  啟用 2 台／共 2 台"
            )
        );
        let shown = captain_show(&db.store(), true).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&shown.text).unwrap(),
            roles_view(&db.store()).unwrap().to_json()
        );
        assert_eq!(
            captain_show(&Sqlite::new().store(), false).unwrap(),
            reply(0, "還沒有小隊")
        );
    }

    fn who(db: &Sqlite, host: &str, session: &str) -> Value {
        let reply = whoami(&db.store(), host, session, None, true).unwrap();
        assert_eq!(reply.code, 0);
        serde_json::from_str(&reply.text).unwrap()
    }

    #[test]
    fn whoami_of_the_captain_and_its_mates() {
        let db = squad_db();
        take(&db, &ask("h/a", true, "你帶"));
        assert_eq!(
            who(&db, "h", "a"),
            json!({"session": "h/a", "known": true, "squad": "tools", "squad_source": "row",
                "captain": {"label": "隊長（監督指定）", "host": "h", "session": "a",
                    "state": "captain", "basis": "supervisor", "quote": "你帶", "by": "supervisor"},
                "is_captain": true, "host_coordinator": null, "steward": null})
        );
        let mate = who(&db, "g", "c");
        assert_eq!(mate["is_captain"], json!(false));
        assert_eq!(mate["captain"]["session"], json!("a"));
        assert_eq!(
            whoami(&db.store(), "h", "a", None, false).unwrap(),
            reply(
                0,
                "session：h/a\n小隊：tools\n隊長：隊長（監督指定） h/a\n本 session 是隊長：是"
            )
        );
        // stood in for, it is told before it gives out more work
        judged(&db, "100", 1900);
        take_at(
            &db,
            &FakeBoard::default(),
            &ask("h/b", false, "有事"),
            None,
            1900,
        );
        assert_eq!(who(&db, "h", "a")["is_captain"], json!(false));
        let acting = who(&db, "h", "b");
        assert_eq!(acting["is_captain"], json!(true));
        assert_eq!(acting["captain"]["label"], json!("代理隊長"));
    }

    #[test]
    fn whoami_where_nobody_leads() {
        let db = squad_db();
        // a flagship is no captain
        db.exec("UPDATE claudecat_fleet_sessions_v2 SET flagship = 1 WHERE session = 'a'");
        let value = who(&db, "h", "a");
        assert_eq!(
            (&value["captain"], &value["is_captain"]),
            (&json!(null), &json!(false))
        );
        let text = whoami(&db.store(), "h", "a", None, false).unwrap().text;
        assert!(text.contains("\n隊長：沒有人在帶\n"), "{text}");
    }

    #[test]
    fn whoami_goes_by_the_project_on_this_machine_alone() {
        let db = db();
        add_row(&db, "h", "s", "/d", "NULL");
        let ask = |session: &str, here: Here| {
            let reply = whoami(&db.store(), "h", session, here, true).unwrap();
            let v: Value = serde_json::from_str(&reply.text).unwrap();
            (
                reply.code,
                v["known"].clone(),
                v["squad"].clone(),
                v["squad_source"].clone(),
            )
        };
        let none = || Ok("other".to_owned());
        let project = json!("project");
        let null = Value::Null;
        for (session, known) in [("s", true), ("gone", false)] {
            assert_eq!(
                ask(session, Some(&project_k)),
                (0, json!(known), json!("tools"), project.clone())
            );
            assert_eq!(
                ask(session, Some(&none)),
                (0, json!(known), null.clone(), null.clone())
            );
            assert_eq!(
                ask(session, None),
                (i32::from(!known), json!(known), null.clone(), null.clone())
            );
        }
        let text = |here: Here| whoami(&db.store(), "h", "gone", here, false).unwrap();
        assert_eq!(text(Some(&none)), reply(0, "這個專案還沒有小隊"));
        assert_eq!(text(None), reply(1, "沒有 h/gone 的 session 列"));
        assert!(text(Some(&project_k))
            .text
            .contains("小隊：tools（依所在專案）\n隊長：沒有人在帶\n"));
        let broken = || Err("no directory".to_owned());
        assert_eq!(
            whoami(&db.store(), "h", "gone", Some(&broken), true),
            Err("no directory".to_owned())
        );
    }

    #[test]
    fn a_directory_of_a_registered_directory_is_that_project() {
        let db = db();
        project_register(&db.store(), "dir:~/p", "bsr", &agent(), false, 1).unwrap();
        project_register(&db.store(), "dir:~", "home", &agent(), false, 1).unwrap();
        let squad = |key: &str| {
            let here = || Ok(key.to_owned());
            squad_of(&db.store(), None, Some(&here))
                .unwrap()
                .map(|(squad, _)| squad)
        };
        assert_eq!(squad("dir:~/p/src/deep"), some("bsr"));
        assert_eq!(squad("dir:~/pq/src"), None);
        assert_eq!(squad("dir:/abs/path"), None);
        assert_eq!(squad("github.com/a/b"), None);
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
        let db = squad_db();
        take(&db, &ask("h/a", true, "你帶"));
        let label = squad_captain_label(&db.store(), "tools").unwrap();
        assert_eq!(label, "隊長（監督指定）");
        assert_eq!(
            squad_captain_label(&db.store(), "bsr").unwrap(),
            "沒有人在帶"
        );
        let mut value = json!({"squad": "tools"});
        add_captain_label(&mut value, Some(&label));
        assert_eq!(value["captain_label"], json!("隊長（監督指定）"));
        add_captain_label(&mut value, None);
        assert_eq!(value.get("captain_label"), Some(&Value::Null));
    }
}
