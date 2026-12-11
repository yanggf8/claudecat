//! What `fleet ensure` tells of itself: the report a `--boot` run ends with (a boot ensure runs
//! only after the machine started, so every one is a restart), to the rows' recipients and to the
//! fleet's patrol watcher; the one of a regular ensure that left a row without its Claude, not
//! said again every round, and the one that says it is over; and the list of the panes claude was seen in, kept across
//! boots so that the report can name those no row brings back. A report holds the host, session
//! and window names and fixed words: no message of a board, nothing of a screen, no env, no args.
use crate::fleet::rfc3339_utc;
use crate::fleet_ensure::{append_log, write_private, Env};
use crate::fleet_proc::ProcSnapshot;
use crate::fleet_sessions::{parse_notify, printable, Listed};
use crate::fleet_tmux::Pane;
use crate::fleet_wake::NOTIFY_REPEAT_MIN;
use crate::fleet_wsl::BootFacts;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// A window claude was seen running in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClaudePane {
    /// The tmux session's name.
    pub session: String,
    pub window: String,
    /// Whether a row of this host matched it: of that session, and of that window where the row
    /// names one. Disabled rows count: the window has a row.
    pub row: bool,
}

/// The list file: what the last ensure saw, and what was seen before the boot that ensure ran
/// in — kept apart, so that an ensure of this boot does not write over what the boot's report
/// is made of.
#[derive(Serialize, Deserialize)]
struct PaneList {
    boot: String,
    panes: Vec<ClaudePane>,
    /// `None`: not known.
    before: Option<Vec<ClaudePane>>,
}

/// The windows with a claude below one of their panes, each once.
pub fn claude_panes(panes: &[Pane], procs: &ProcSnapshot, listed: &[Listed]) -> Vec<ClaudePane> {
    let mut found: Vec<ClaudePane> = panes
        .iter()
        .filter(|p| procs.has_claude_below(p.pane_pid))
        .map(|p| ClaudePane {
            session: p.session.clone(),
            window: p.window.clone(),
            row: listed.iter().any(|l| {
                l.session == p.session && l.window.as_ref().is_none_or(|w| *w == p.window)
            }),
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// What the list says was there before the boot `boot`. `None`: no file, one that cannot be
/// read, or one that did not know it either.
pub fn before_boot(file: &Path, boot: &str) -> Option<Vec<ClaudePane>> {
    let list: PaneList = serde_json::from_str(&fs::read_to_string(file).ok()?).ok()?;
    if list.boot == boot {
        list.before
    } else {
        Some(list.panes)
    }
}

/// Written whole under another name, then renamed into place.
pub fn save_panes(
    file: &Path,
    boot: &str,
    panes: &[ClaudePane],
    before: Option<&[ClaudePane]>,
) -> std::io::Result<()> {
    let list = PaneList {
        boot: boot.to_owned(),
        panes: panes.to_vec(),
        before: before.map(<[ClaudePane]>::to_vec),
    };
    write_private(file, &serde_json::to_vec(&list)?)
}

/// `YYYY-MM-DD HH:MM:SS +HHMM` of this machine's time zone; the UTC time where the machine
/// cannot say.
pub fn local_time(secs: u64) -> String {
    let Ok(time) = libc::time_t::try_from(secs) else {
        return rfc3339_utc(secs);
    };
    // SAFETY: a zeroed `tm` is the buffer the call fills; both pointers live for the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return rfc3339_utc(secs);
    }
    let offset = tm.tm_gmtoff / 60;
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}{:02}{:02}",
        i64::from(tm.tm_year) + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        if offset < 0 { '-' } else { '+' },
        offset.abs() / 60,
        offset.abs() % 60
    )
}

/// What the check after ensure found of one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Its pane is there with a running claude in front, under the remote control name asked.
    Ok,
    Failed(String),
    /// Left as it is for a reason that has its own name (and exit code): that name.
    Left(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    /// `session[/window]`, printable.
    pub who: String,
    pub verdict: Verdict,
}

impl Check {
    /// The row's line on stdout.
    pub fn line(&self) -> String {
        match &self.verdict {
            Verdict::Ok => format!("{} ok", self.who),
            Verdict::Failed(why) => format!("{} failed: {why}", self.who),
            Verdict::Left(label) => format!("{} {label}", self.who),
        }
    }
}

/// What the boot wake (`fleet_wake::boot_wake`) came to for one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootWake {
    /// `session[/window]` of its one row, or the session where it has several; printable.
    pub who: String,
    pub woke: Woke,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Woke {
    /// Its claude was seen at work after the keys.
    Moved,
    /// It was not seen to move: why, in fixed words.
    Still(String),
    /// Not woken, and nothing is wrong with that: why, in fixed words.
    Left(&'static str),
}

/// Everything one report is made of.
pub struct Report<'a> {
    pub boot: bool,
    /// `None`: it cannot be told.
    pub booted_at: Option<u64>,
    pub attempts: u32,
    /// Why the last attempt failed apart from its rows.
    pub why: Option<&'a str>,
    /// `None`: the attempt ended before its rows were handled.
    pub checks: Option<&'a [Check]>,
    /// The claude windows of before the boot, and those of now.
    pub before: Option<&'a [ClaudePane]>,
    pub now: Option<&'a [ClaudePane]>,
    /// Of a `--boot` on a WSL machine (`fleet_wsl`); `None` elsewhere: no line of it. It changes
    /// neither how the boot went nor the exit code.
    pub wsl: Option<BootFacts>,
    /// The supervisor was AFK when the run read the state (`fleet_afk`): the report, which
    /// needs a person, gains the AFK line at its end. It changes nothing else.
    pub afk: bool,
    /// Of a `--boot` that checked its rows; `None` elsewhere: no line of it.
    pub woke: Option<&'a [BootWake]>,
}

impl Report<'_> {
    /// How a boot went, in the one word of the patrol report's first line: `ok` is no reason of
    /// its own, no row failed and no session left still by the boot wake; `failed` is the rows
    /// never checked, or none of them ok while one failed; anything else is `partial`.
    fn went(&self) -> &'static str {
        let Some(checks) = self.checks else {
            return "failed";
        };
        let one_failed = checks
            .iter()
            .any(|c| matches!(c.verdict, Verdict::Failed(_)));
        let one_still = self
            .woke
            .into_iter()
            .flatten()
            .any(|w| matches!(w.woke, Woke::Still(_)));
        if self.why.is_none() && !one_failed && !one_still {
            "ok"
        } else if one_failed && !checks.iter().any(|c| c.verdict == Verdict::Ok) {
            "failed"
        } else {
            "partial"
        }
    }

    /// What the patrol watcher is sent: a fixed first line, then the report as the rows' boards
    /// get it.
    fn patrol_body(&self, host: &str) -> String {
        format!(
            "[boot-recover] {} {} {}\n{}",
            printable(host),
            self.booted(),
            self.went(),
            self.body(host)
        )
    }

    fn booted(&self) -> String {
        self.booted_at.map_or_else(|| "-".to_owned(), local_time)
    }

    pub fn body(&self, host: &str) -> String {
        let kind = if self.boot {
            "開機回報"
        } else {
            "ensure 失敗回報"
        };
        let mut lines = vec![
            format!("claudecat {kind}：{}", printable(host)),
            format!("開機時間：{}", self.booted()),
            format!("嘗試次數：{}", self.attempts),
        ];
        if let Some(wsl) = &self.wsl {
            lines.splice(2..2, wsl.lines(self.booted_at));
        }
        if let Some(why) = self.why {
            lines.push(format!("本次嘗試失敗：{}", printable(why)));
        }
        match self.checks {
            None => lines.push("session：未檢查".to_owned()),
            Some(checks) => {
                let restored: Vec<&str> = checks
                    .iter()
                    .filter(|c| c.verdict == Verdict::Ok)
                    .map(|c| c.who.as_str())
                    .collect();
                // a boot says its sessions are back, and then whether they moved
                let back = if self.boot { "接回" } else { "已恢復" };
                lines.push(listed(back, &restored));
                if let Some(woke) = self.woke {
                    let moved: Vec<&str> = woke
                        .iter()
                        .filter(|w| w.woke == Woke::Moved)
                        .map(|w| w.who.as_str())
                        .collect();
                    lines.push(listed("叫醒後有動", &moved));
                    section(
                        &mut lines,
                        "叫醒後沒動",
                        woke.iter().filter_map(|w| match &w.woke {
                            Woke::Still(why) => Some(format!("{}: {why}", w.who)),
                            _ => None,
                        }),
                    );
                    section(
                        &mut lines,
                        "沒有叫醒",
                        woke.iter().filter_map(|w| match w.woke {
                            Woke::Left(why) => Some(format!("{}: {why}", w.who)),
                            _ => None,
                        }),
                    );
                }
                section(
                    &mut lines,
                    "失敗",
                    checks.iter().filter_map(|c| match &c.verdict {
                        Verdict::Failed(why) => Some(format!("{}: {why}", c.who)),
                        _ => None,
                    }),
                );
                section(
                    &mut lines,
                    "保留原狀",
                    checks.iter().filter_map(|c| match c.verdict {
                        Verdict::Left(label) => Some(format!("{}: {label}", c.who)),
                        _ => None,
                    }),
                );
            }
        }
        // of a boot only: a later ensure has no "before the boot" to speak of
        if self.boot {
            match (self.before, self.now) {
                (None, _) => {
                    lines.push("未管理的 pane：unknown（沒有這次開機前的紀錄）".to_owned())
                }
                (_, None) => lines.push("未管理的 pane：unknown（現在的 pane 讀不到）".to_owned()),
                (Some(before), Some(now)) => section(
                    &mut lines,
                    "未管理的 pane",
                    before
                        .iter()
                        .filter(|b| {
                            !b.row
                                && !now
                                    .iter()
                                    .any(|n| n.session == b.session && n.window == b.window)
                        })
                        .map(|b| {
                            format!(
                                "{}:{} — 未管理，需人工重開",
                                printable(&b.session),
                                printable(&b.window)
                            )
                        }),
                ),
            }
        }
        if self.afk {
            lines.push(crate::fleet_afk::AFK_NOTICE_SUFFIX.to_owned());
        }
        lines.join("\n")
    }
}

/// `title：a, b` on one line, or `title：無`.
fn listed(title: &str, names: &[&str]) -> String {
    if names.is_empty() {
        format!("{title}：無")
    } else {
        format!("{title}：{}", names.join(", "))
    }
}

fn section(lines: &mut Vec<String>, title: &str, items: impl Iterator<Item = String>) {
    let items: Vec<String> = items.map(|i| format!("  {i}")).collect();
    if items.is_empty() {
        lines.push(format!("{title}：無"));
    } else {
        lines.push(format!("{title}："));
        lines.extend(items);
    }
}

/// A line on stdout and in the ensure log for what could not be told.
fn notify_failed(env: &Env, why: &str) {
    let action = printable(&format!("notify-failed: {why}"));
    (env.say)(&format!("fleet ensure: {action}"));
    let line = json!({
        "ts": rfc3339_utc(env.clock.now()),
        "kind": "report",
        "action": action,
    });
    if let Err(e) = append_log(&env.paths.log(), &line.to_string()) {
        (env.say)(&format!(
            "fleet ensure: a line could not be appended to {} ({e}).",
            env.paths.log().display()
        ));
    }
}

/// Every distinct (board, to) the rows of this host name in `notify`, enabled or not: a disabled
/// row's project lost its session too.
fn recipients(env: &Env, listed: &[Listed]) -> Vec<(String, String)> {
    let mut targets: Vec<(String, String)> = Vec::new();
    for l in listed {
        let Some(notify) = l.notify.as_deref() else {
            continue;
        };
        match parse_notify(notify) {
            Ok(target) if !targets.contains(&target) => targets.push(target),
            Ok(_) => {}
            Err(_) => notify_failed(
                env,
                &format!("the notify of `{}` is not aib:<board>:<to>", l.session),
            ),
        }
    }
    targets
}

/// One post. `false`: it failed, which is logged and nothing else.
fn post(env: &Env, (board, to): &(String, String), body: &str) -> bool {
    let author = format!("claudecat@{}", printable(host_of(env)));
    match env.board.post(board, to, &author, body) {
        Ok(()) => {
            (env.say)(&format!(
                "fleet ensure: the report was posted to {board} for {to}."
            ));
            true
        }
        Err(e) => {
            notify_failed(env, &e);
            false
        }
    }
}

fn host_of<'e>(env: &'e Env) -> &'e str {
    env.self_host.as_deref().unwrap_or("?")
}

/// The fleet's patrol watcher, read from Turso with the retry the rows of a boot are read with.
/// `None`: not set, not readable or not a recipient, each said.
fn patrol_watcher(env: &Env) -> Option<(String, String)> {
    let deadline = env.clock.now() + env.timing.turso_retry_total.as_secs();
    let read = loop {
        match (env.patrol_notify)() {
            Err(_) if env.clock.now() < deadline => env.clock.sleep(env.timing.turso_retry_every),
            read => break read,
        }
    };
    let why = match read {
        Ok(Some(value)) => match parse_notify(&value) {
            Ok(target) => return Some(target),
            Err(e) => {
                notify_failed(env, &format!("the patrol notify: {e}"));
                "is not a recipient".to_owned()
            }
        },
        Ok(None) => "is not set (`claudecat fleet patrol notify set`)".to_owned(),
        Err(e) => format!("cannot be read ({})", printable(&e)),
    };
    (env.say)(&format!(
        "fleet ensure: the patrol notify {why}: no patrol report is posted."
    ));
    None
}

/// What a recipient was last told is failing, and when.
#[derive(Serialize, Deserialize)]
struct Told {
    /// Sorted `(who, reason)`.
    rows: Vec<(String, String)>,
    at: u64,
}

/// By `board:to`, so that a post that fails to one recipient does not repeat the others'. A
/// recipient with nothing failing has no entry.
type Posted = BTreeMap<String, Told>;

fn key((board, to): &(String, String)) -> String {
    format!("{board}:{to}")
}

/// No file is nothing told. One that cannot be read is said, and read as nothing told: a report
/// is then sent again rather than held back.
fn read_posted(env: &Env) -> Posted {
    let file = env.paths.failures_posted();
    let read = match fs::read_to_string(&file) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Posted::new(),
        Err(e) => Err(e.to_string()),
    };
    read.unwrap_or_else(|e| {
        (env.say)(&format!(
            "fleet ensure: the failures already told ({}) cannot be read ({e}).",
            file.display()
        ));
        Posted::new()
    })
}

fn save_posted(env: &Env, posted: &Posted) {
    let file = env.paths.failures_posted();
    let written = serde_json::to_vec(posted)
        .map_err(std::io::Error::from)
        .and_then(|bytes| write_private(&file, &bytes));
    if let Err(e) = written {
        (env.say)(&format!(
            "fleet ensure: the failures told could not be written to {} ({e}).",
            file.display()
        ));
    }
}

/// `reason` without the pid it names: a claude that dies at every start has a new one each round,
/// and is the same failure.
fn without_pid(reason: &str) -> String {
    match reason.split_once(" (pid ") {
        Some((head, tail)) => match tail.split_once(')') {
            Some((_, tail)) => format!("{head}{tail}"),
            None => reason.to_owned(),
        },
        None => reason.to_owned(),
    }
}

fn failures(checks: &[Check]) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = checks
        .iter()
        .filter_map(|c| match &c.verdict {
            Verdict::Failed(why) => Some((c.who.clone(), without_pid(why))),
            _ => None,
        })
        .collect();
    rows.sort();
    rows
}

/// The end of a `--boot` run: the report to every recipient of the rows and, with its first line,
/// to the patrol watcher — which gets only that one where it is a row's recipient too. Never held
/// back. `listed` is `None` when the rows were not read. Where the rows were checked, what a row's
/// recipient was told is failing is from now on what this report says.
pub fn tell_boot(env: &Env, listed: Option<&[Listed]>, report: &Report) {
    let rows = match listed {
        None => {
            (env.say)("fleet ensure: the rows were not read, so whom to tell of them is not known: no report is posted for them.");
            Vec::new()
        }
        Some(listed) => {
            let rows = recipients(env, listed);
            if rows.is_empty() {
                (env.say)(
                    "fleet ensure: no row of this host has a notify: no report is posted for them.",
                );
            }
            rows
        }
    };
    let watcher = patrol_watcher(env);
    let host = host_of(env);
    let mut told = Vec::new();
    for target in &rows {
        if watcher.as_ref() != Some(target) && post(env, target, &report.body(host)) {
            told.push(target);
        }
    }
    if let Some(watcher) = &watcher {
        if post(env, watcher, &report.patrol_body(host)) {
            told.extend(rows.iter().find(|t| *t == watcher));
        }
    }
    let Some(checks) = report.checks else {
        return;
    };
    if told.is_empty() {
        return;
    }
    let (failing, at) = (failures(checks), env.clock.now());
    let mut posted = read_posted(env);
    for target in told {
        if failing.is_empty() {
            posted.remove(&key(target));
        } else {
            let rows = failing.clone();
            posted.insert(key(target), Told { rows, at });
        }
    }
    save_posted(env, &posted);
}

/// The end of a regular ensure that checked its rows. With a failed one: the report to each
/// recipient of the rows that was last told something else, or the same `NOTIFY_REPEAT_MIN`
/// minutes ago or longer. With none: one short report that it is over to each recipient that was
/// told of a failure. A post that fails leaves what is written as it was, for the next round.
pub fn tell_ensure(env: &Env, listed: &[Listed], checks: &[Check], report: &Report) {
    let failing = failures(checks);
    let mut posted = read_posted(env);
    let host = host_of(env);
    let mut changed = false;
    if failing.is_empty() {
        let over: Vec<String> = posted.keys().cloned().collect();
        for entry in over {
            // written by this module as `board:to`; anything else was not
            let Ok(target) = parse_notify(&format!("aib:{entry}")) else {
                posted.remove(&entry);
                changed = true;
                notify_failed(
                    env,
                    &format!("`{entry}` of the failures told is no recipient"),
                );
                continue;
            };
            if post(env, &target, &recovered(host, &posted[&entry].rows, checks)) {
                posted.remove(&entry);
                changed = true;
            }
        }
    } else {
        let targets = recipients(env, listed);
        if targets.is_empty() {
            (env.say)("fleet ensure: no row of this host has a notify: no report is posted.");
        }
        let now = env.clock.now();
        for target in targets {
            let lately = posted.get(&key(&target)).is_some_and(|told| {
                told.rows == failing && now.saturating_sub(told.at) < NOTIFY_REPEAT_MIN * 60
            });
            if lately {
                (env.say)(&format!(
                    "fleet ensure: {} was told of these failures less than {NOTIFY_REPEAT_MIN} min ago: not told again.",
                    key(&target)
                ));
            } else if post(env, &target, &report.body(host)) {
                let rows = failing.clone();
                posted.insert(key(&target), Told { rows, at: now });
                changed = true;
            }
        }
    }
    if changed {
        save_posted(env, &posted);
    }
}

/// The report that nothing fails any more: the rows that did, each with what it is now. A row left
/// alone, or gone from the list, is said as that and not as `ok`.
fn recovered(host: &str, were: &[(String, String)], checks: &[Check]) -> String {
    let mut lines = vec![
        format!("claudecat ensure 已恢復：{}", printable(host)),
        "原本失敗的 session，現在沒有失敗：".to_owned(),
    ];
    let mut whos: Vec<&str> = were.iter().map(|(who, _)| who.as_str()).collect();
    whos.dedup();
    for who in whos {
        let now = match checks.iter().find(|c| c.who == who).map(|c| &c.verdict) {
            Some(Verdict::Left(label)) => label,
            Some(_) => "ok",
            None => "已不在清單",
        };
        lines.push(format!("  {who}: {now}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(afk: bool) -> Report<'static> {
        Report {
            boot: true,
            booted_at: Some(1_700_000_000),
            attempts: 1,
            why: None,
            checks: Some(&[]),
            before: Some(&[]),
            now: Some(&[]),
            wsl: None,
            afk,
            woke: None,
        }
    }

    #[test]
    fn a_boot_report_gains_the_afk_line_while_the_supervisor_is_afk() {
        let afk = report(true).body("gpu");
        assert!(afk.ends_with("（監督 AFK，請改放 cort question）"), "{afk}");
        assert!(
            report(true)
                .patrol_body("gpu")
                .ends_with("（監督 AFK，請改放 cort question）"),
            "{}",
            report(true).patrol_body("gpu")
        );
        let present = report(false).body("gpu");
        assert!(!present.contains("監督 AFK"), "{present}");
    }

    #[test]
    fn a_session_that_did_not_move_makes_ok_partial_and_only_a_boot_says_took_back() {
        let checks = [Check {
            who: "bsr".to_owned(),
            verdict: Verdict::Ok,
        }];
        let still = [BootWake {
            who: "bsr".to_owned(),
            woke: Woke::Still("無法判斷".to_owned()),
        }];
        let boot = Report {
            checks: Some(&checks),
            woke: Some(&still),
            ..report(false)
        };
        assert_eq!(boot.went(), "partial");
        assert!(boot.body("gpu").contains("\n接回：bsr\n叫醒後有動：無\n"));
        let left = [BootWake {
            who: "bsr".to_owned(),
            woke: Woke::Left("正在工作"),
        }];
        assert_eq!(
            Report {
                woke: Some(&left),
                checks: Some(&checks),
                ..report(false)
            }
            .went(),
            "ok"
        );
        // a claude still at work when the wait ended is listed as not woken, not as not moved
        let left_body = Report {
            woke: Some(&left),
            checks: Some(&checks),
            ..report(false)
        }
        .body("gpu");
        assert!(
            left_body.contains("\n沒有叫醒：\n  bsr: 正在工作\n"),
            "{left_body}"
        );
        let regular = Report {
            boot: false,
            checks: Some(&checks),
            ..report(false)
        }
        .body("gpu");
        assert!(regular.contains("\n已恢復：bsr\n"), "{regular}");
        assert!(
            !regular.contains("接回") && !regular.contains("叫醒"),
            "{regular}"
        );
    }
}
