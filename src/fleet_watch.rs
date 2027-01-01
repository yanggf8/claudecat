//! `claudecat fleet watch`: one page, drawn again and again, of what waits for the supervisor,
//! what is being worked on, and how each squad stands. It only reads, and only through commands
//! that print JSON, each within its own time: a source that is slow or broken is said so in its
//! place and holds back no other.

use std::io::{IsTerminal, Write};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::fleet_afk::parse_rfc3339;
use crate::fleet_nicks::{display_width, pad};
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded_capped, BoundedOutcome};
use crate::installed::Installed;

const LLM4CC: &str = "llm4cc";
/// The tmux session llm4cc runs its jobs in: they are told as jobs, not as sessions.
const RUNS_SESSION: &str = "runs";
/// The time one source has to answer.
const BUDGET: Duration = Duration::from_secs(25);
/// An answer is of no use cut; `run status` tells every finished run too.
const ANSWER_CAP: usize = 8 * 1024 * 1024;
/// The width drawn where the terminal does not tell its own.
const WIDTH: usize = 80;
/// How long a busy session may show no activity before it is no longer said to be working.
const BUSY_QUIET_SECS: u64 = 30 * 60;

/// What a source said, or why it cannot be told.
type Read = Result<Value, String>;

/// The last answer of each source, and when it came.
pub struct Round {
    sessions: Read,
    captains: Read,
    runs: Read,
    dispatches: Read,
    /// When each came, in the order of the fields; `None` while the first is awaited.
    at: [Option<u64>; 4],
}

impl Round {
    fn awaited() -> Round {
        let none = || Err("還在讀".to_owned());
        Round {
            sessions: none(),
            captains: none(),
            runs: none(),
            dispatches: none(),
            at: [None; 4],
        }
    }

    fn put(&mut self, source: usize, read: Read, at: u64) {
        match source {
            SESSIONS => self.sessions = read,
            CAPTAINS => self.captains = read,
            RUNS => self.runs = read,
            _ => self.dispatches = read,
        }
        self.at[source] = Some(at);
    }

    /// An answer older than `limit` seconds is not said as now: its reader hangs or is gone.
    fn drop_old(&mut self, now: u64, limit: u64) {
        for source in 0..self.at.len() {
            if let Some(at) = self.at[source].filter(|at| now.saturating_sub(*at) > limit) {
                let why = format!("{}沒有更新", span(now.saturating_sub(at)));
                self.put(source, Err(why), at);
            }
        }
    }
}

const SESSIONS: usize = 0;
const CAPTAINS: usize = 1;
const RUNS: usize = 2;
const DISPATCHES: usize = 3;

/// A line as drawn; `alert` ones stand out on a terminal.
#[derive(Debug, PartialEq, Eq)]
struct Line {
    text: String,
    alert: bool,
}

fn plain(text: impl Into<String>) -> Line {
    Line {
        text: text.into(),
        alert: false,
    }
}

fn alert(text: impl Into<String>) -> Line {
    Line {
        text: text.into(),
        alert: true,
    }
}

fn unread(what: &str, why: &str) -> Line {
    alert(format!("  讀不到{what}：{}", printable(why)))
}

/// Why a command gave no answer: the code it ended with, where it did, and the words.
#[derive(Debug, PartialEq, Eq)]
struct Failed {
    code: Option<i32>,
    why: String,
}

/// Run a command that prints JSON.
fn ask(program: &str, args: &[&str]) -> Read {
    run_within(program, args, BUDGET).map_err(|f| f.why)
}

/// `args`, and where this machine's llm4cc (or its board) does not know them yet, `None`: its
/// exit 2 is an argument it does not know, 4 a board that does not have it. Any other failure is
/// one, and is not covered up by asking for less.
fn ask_newer(args: &[&str]) -> Option<Read> {
    match run_within(LLM4CC, args, BUDGET) {
        Err(Failed {
            code: Some(2 | 4), ..
        }) => None,
        other => Some(other.map_err(|f| f.why)),
    }
}

fn run_within(program: &str, args: &[&str], budget: Duration) -> Result<Value, Failed> {
    let failed = |code, why: String| Err(Failed { code, why });
    match run_bounded_capped(program, args, budget, ANSWER_CAP) {
        BoundedOutcome::Ran(status, out) if status.success() => {
            serde_json::from_str(&out).or_else(|_| failed(None, "回的不是看得懂的資料".to_owned()))
        }
        BoundedOutcome::Ran(status, _) => match status.code() {
            Some(code) => failed(Some(code), format!("指令失敗（結束碼 {code}）")),
            None => failed(None, "指令被中斷".to_owned()),
        },
        BoundedOutcome::NotFound => failed(None, format!("這台沒有 {program}")),
        BoundedOutcome::Failed => failed(None, format!("{} 秒內沒有回應", budget.as_secs())),
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Every name a session of the fleet goes by on the board: whom the dispatches are asked for.
fn board_names(sessions: &Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for row in sessions.as_array().into_iter().flatten() {
        let given = text(row, "aib_name")
            .split(',')
            .chain([text(row, "session")]);
        for name in given.map(str::trim).filter(|n| !n.is_empty()) {
            if !names.iter().any(|n| n == name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

/// Ask one source.
fn read(me: &str, source: usize) -> Read {
    match source {
        SESSIONS => ask(me, &["fleet", "sessions", "--json"]),
        CAPTAINS => ask(me, &["fleet", "captain", "show", "--json"]),
        RUNS => ask_newer(&["run", "status", "--active", "--json"])
            .unwrap_or_else(|| ask(LLM4CC, &["run", "status", "--json"])),
        _ => {
            let list = ["board", "dispatch", "list", "--all-boards", "--json"];
            if let Some(everyone) = ask_newer(&[&list[..], &["--everyone"]].concat()) {
                return everyone;
            }
            let sessions = read(me, SESSIONS)?;
            let names = board_names(&sessions).join(",");
            if names.is_empty() {
                return Err("不知道有哪些視窗，沒辦法查".to_owned());
            }
            ask(LLM4CC, &[&list[..], &["--to", &names]].concat())
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `text` in at most `width` columns, its end marked where it is cut.
fn clip(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    for c in text.chars() {
        let mut next = out.clone();
        next.push(c);
        if display_width(&next) + 1 > width {
            break;
        }
        out = next;
    }
    out.push('…');
    out
}

/// `items` after `head`, on as many lines as they need, each line whole items.
fn wrapped(head: &str, items: &[String], width: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut line = head.to_owned();
    let mut empty = true;
    for item in items {
        let more = if empty {
            item.clone()
        } else {
            format!("、{item}")
        };
        if !empty && display_width(&line) + display_width(&more) > width {
            lines.push(plain(line));
            line = format!("{}{item}", " ".repeat(display_width(head)));
        } else {
            line.push_str(&more);
        }
        empty = false;
    }
    lines.push(plain(line));
    lines
}

/// `text` on as many lines as it needs, each `indent` columns in.
fn folded(text: &str, indent: usize, width: usize) -> Vec<String> {
    let room = width.saturating_sub(indent).max(2);
    let mut lines = Vec::new();
    let mut line = String::new();
    for c in text.chars() {
        line.push(c);
        // of the whole line: a mark can widen the character before it
        if display_width(&line) > room {
            line.pop();
            lines.push(std::mem::replace(&mut line, c.to_string()));
        }
    }
    lines.push(line);
    let margin = " ".repeat(indent);
    lines.iter().map(|l| format!("{margin}{l}")).collect()
}

/// Seconds in words: minutes at least, as nobody plans by seconds.
pub(crate) fn span(secs: u64) -> String {
    let minutes = secs.div_ceil(60);
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} 分"),
        (h, 0) => format!("{h} 時"),
        (h, m) => format!("{h} 時 {m} 分"),
    }
}

fn since(moment: &str, now: u64) -> Option<String> {
    parse_rfc3339(moment).map(|at| span(now.saturating_sub(at)))
}

/// The dispatches nobody has closed. `None` where the answer is not a list of dispatches.
fn open_dispatches(value: &Value) -> Option<Vec<&Value>> {
    let all = value.get("dispatches")?.as_array()?;
    if all
        .iter()
        .any(|d| text(d, "state").is_empty() || d["id"].is_null())
    {
        return None;
    }
    Some(
        all.iter()
            .filter(|d| !matches!(text(d, "state"), "done" | "cancelled"))
            .collect(),
    )
}

/// The list was cut: what is not on it cannot be told.
fn cut_short(dispatches: &Read) -> bool {
    matches!(dispatches, Ok(v) if v.get("truncated") == Some(&Value::Bool(true)))
}

const SHAPE: &str = "格式不是這一版認得的";

/// Milliseconds since the epoch, as the board tells its moments, in seconds.
fn moment_ms(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64).map(|ms| ms / 1000)
}

fn whom(dispatch: &Value) -> String {
    match text(dispatch, "assignee") {
        "" => {
            let to: Vec<&str> = dispatch
                .get("to")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            printable(&to.join(","))
        }
        name => printable(name),
    }
}

/// A health this build knows: it then tells whether the session stands at a question.
fn told(health: &str) -> bool {
    use crate::fleet_actual::{API_ERROR, BUSY, COMPACT_STUCK, DIALOG, IDLE, IDLE_SHELLS};
    [API_ERROR, BUSY, COMPACT_STUCK, DIALOG, IDLE, IDLE_SHELLS].contains(&health)
}

/// What waits for the supervisor.
fn waiting(round: &Round, now: u64, width: usize) -> Vec<Line> {
    // the sessions of which it cannot be told, as every one on a Mac
    let mut blind = 0;
    let mut trouble = Vec::new();
    let mut lines = Vec::new();
    let mut count = 0;
    match round
        .dispatches
        .as_ref()
        .map_err(String::as_str)
        .and_then(|v| open_dispatches(v).ok_or(SHAPE))
    {
        Err(why) => trouble.push(unread("派工", why)),
        Ok(open) => {
            for d in open {
                let what = text(d, "held_for");
                let at = moment_ms(d, "held_at");
                if what.is_empty() && at.is_none() {
                    continue;
                }
                let waited =
                    at.map_or_else(|| "不明".to_owned(), |at| span(now.saturating_sub(at)));
                lines.push(alert(format!(
                    "  {} 等核准：{}（已等 {waited}）",
                    whom(d),
                    printable(what)
                )));
                count += 1;
            }
        }
    }
    if cut_short(&round.dispatches) {
        trouble.push(unread("全部的派工", "只拿到前面一部分"));
    }
    match rows(&round.sessions) {
        Err(why) => trouble.push(unread("視窗", why)),
        Ok(rows) => {
            blind = rows
                .iter()
                .filter(|r| text(r, "session") != RUNS_SESSION)
                .filter(|r| match text(r, "run_state") {
                    "running" => !told(text(&r["actual"], "health")),
                    "not_running" => false,
                    _ => r["enabled"] == Value::Bool(true),
                })
                .count();
            for row in rows.iter().filter(|r| text(r, "run_state") == "running") {
                let actual = &row["actual"];
                let question = printable(text(actual, "question"));
                let what = match text(actual, "health") {
                    crate::fleet_actual::DIALOG => "停在詢問，等人選",
                    _ if question.is_empty() => continue,
                    _ => "等你回答",
                };
                let waited = since(text(actual, "activity_at"), now)
                    .map_or(String::new(), |w| format!("（已等 {w}）"));
                lines.push(alert(format!(
                    "  {} {what}{waited}",
                    printable(text(row, "session"))
                )));
                count += 1;
                if !question.is_empty() {
                    lines.extend(folded(&question, 4, width).into_iter().map(plain));
                }
            }
        }
    }
    let mut title = match (count, trouble.is_empty(), blind) {
        (0, true, 0) => "■ 等你決定：沒有".to_owned(),
        (0, true, _) => "■ 等你決定：沒看到".to_owned(),
        (0, false, _) => "■ 等你決定：不確定，有資料讀不到".to_owned(),
        (n, ..) => format!("■ 等你決定：{n} 件"),
    };
    if blind > 0 {
        title.push_str(&format!("，{blind} 個視窗看不出來"));
    }
    let mut out = vec![plain(title)];
    out.extend(trouble);
    out.extend(lines);
    out
}

fn rows(sessions: &Read) -> Result<&Vec<Value>, &str> {
    match sessions {
        Ok(value) => value
            .as_array()
            .filter(|rows| {
                rows.iter()
                    .all(|r| !text(r, "session").is_empty() && !text(r, "run_state").is_empty())
            })
            .ok_or(SHAPE),
        Err(why) => Err(why),
    }
}

const NO_MODEL: &str = "版本不明";

/// A model as people call it: `claude-sonnet-5-6` is `Sonnet 5.6`. What is not built that way is
/// shown as it is, and none is said, never guessed.
fn model_name(id: &str) -> String {
    if id.is_empty() {
        return NO_MODEL.to_owned();
    }
    let mut out = String::new();
    let mut after_number = false;
    for part in id.trim_start_matches("claude-").split('-') {
        let number = part.starts_with(|c: char| c.is_ascii_digit());
        // the day a model was made says nothing here
        if number && part.len() == 8 {
            continue;
        }
        match (out.is_empty(), number, after_number) {
            (true, ..) if matches!(part, "glm" | "gpt") => out.push_str(&part.to_uppercase()),
            (true, ..) => {
                let mut letters = part.chars();
                out.extend(letters.next().map(|c| c.to_ascii_uppercase()));
                out.push_str(letters.as_str());
            }
            (_, true, true) => {
                out.push('.');
                out.push_str(part);
            }
            _ => {
                out.push(' ');
                out.push_str(part);
            }
        }
        after_number = number;
    }
    printable(&out)
}

/// Who runs a job: the model, and the tool too where the model does not tell it (a Sonnet run
/// by agy is not the one run by Claude Code).
fn engine(run: &Value) -> String {
    let (agent, model) = (text(run, "agent"), text(run, "model"));
    if agent == "shell" && model.is_empty() {
        return "指令".to_owned();
    }
    let name = model_name(model);
    let tool = agent.split('-').next().unwrap_or("");
    if name.to_lowercase().contains(tool) {
        name
    } else {
        format!("{} {name}", printable(agent))
    }
}

/// The model a session is registered to start with, which its `--model` gives.
fn registered_model(row: &Value) -> String {
    let args: Vec<&str> = row["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    model_name(
        args.windows(2)
            .find(|pair| pair[0] == "--model")
            .map_or("", |pair| pair[1]),
    )
}

/// One job under way: who does it, what, for whom, and the seconds left (less than none: over).
struct Job {
    who: String,
    what: String,
    from: String,
    left: Option<i64>,
    /// Where it is not under way yet: what is said of it.
    state: Option<String>,
}

fn signed(secs: u64) -> i64 {
    i64::try_from(secs).unwrap_or(i64::MAX)
}

fn run_jobs(runs: &Value, now: u64) -> Option<Vec<Job>> {
    let mut jobs = Vec::new();
    // what could not be reached is told by this list alone
    runs.get("unreachable")?.as_array()?;
    for host in runs.get("hosts")?.as_array()? {
        let read_at = parse_rfc3339(text(host, "fetched_at"));
        for run in host.get("runs")?.as_array()? {
            if text(run, "state").is_empty() {
                return None;
            }
            if !run.get("finished_at").is_none_or(Value::is_null)
                || matches!(text(run, "state"), "done" | "failed" | "stopped")
            {
                continue;
            }
            // what was left when the host was asked, less the time since
            let aged = read_at.map_or(0, |at| signed(now.saturating_sub(at)));
            let left = run
                .get("eta_remaining_s")
                .and_then(Value::as_i64)
                .or_else(|| {
                    let eta = run.get("eta_s")?.as_i64()?;
                    Some(eta.saturating_sub(run.get("elapsed_s")?.as_i64()?))
                })
                .map(|left| left.saturating_sub(aged));
            let from = &run["from"];
            let from = [text(from, "window"), text(from, "name")]
                .into_iter()
                .find(|n| !n.is_empty())
                .map_or("不明".to_owned(), printable);
            jobs.push(Job {
                who: format!("{}@{}", engine(run), printable(text(host, "label"))),
                what: printable(text(run, "name")),
                from,
                left,
                state: (text(run, "state") != "running")
                    .then(|| printable(text(run, "state_label"))),
            });
        }
    }
    Some(jobs)
}

fn dispatch_jobs(open: &[&Value], now: u64) -> Vec<Job> {
    open.iter()
        // a held one waits for the supervisor, and is told there
        .filter(|d| moment_ms(d, "held_at").is_none() && text(d, "held_for").is_empty())
        .map(|d| Job {
            who: whom(d),
            what: format!("#{} {}", d["id"], printable(text(d, "title"))),
            from: printable(text(d, "author")),
            left: moment_ms(d, "eta_due_at").map(|due| signed(due).saturating_sub(signed(now))),
            state: (text(d, "state") != "accepted").then(|| "還沒接".to_owned()),
        })
        .collect()
}

/// What is being worked on: what is over its time first, then what ends first.
fn working(round: &Round, now: u64, width: usize) -> Vec<Line> {
    let mut trouble = Vec::new();
    let mut jobs = Vec::new();
    match round.runs.as_ref().map_err(String::as_str) {
        Err(why) => trouble.push(unread("進行中的工作", why)),
        Ok(value) => {
            match run_jobs(value, now) {
                None => trouble.push(unread("進行中的工作", SHAPE)),
                Some(found) => jobs.extend(found),
            }
            if value.get("fleet_available") == Some(&Value::Bool(false)) {
                trouble.push(unread("別台的工作", "查不到有哪些機器"));
            }
            for host in value
                .get("unreachable")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let name = host.as_str().unwrap_or_else(|| {
                    [text(host, "label"), text(host, "host")]
                        .into_iter()
                        .find(|n| !n.is_empty())
                        .unwrap_or("某一台")
                });
                trouble.push(unread(&format!(" {} 的工作", printable(name)), "連不上"));
            }
        }
    }
    match round.dispatches.as_ref().map_err(String::as_str) {
        Err(why) => trouble.push(unread("看板派工", why)),
        Ok(value) => {
            match open_dispatches(value) {
                None => trouble.push(unread("看板派工", SHAPE)),
                Some(open) => jobs.extend(dispatch_jobs(&open, now)),
            }
            if cut_short(&round.dispatches) {
                trouble.push(unread("全部的派工", "只拿到前面一部分"));
            }
        }
    }
    jobs.sort_by_key(|j| (j.left.is_none(), j.left.unwrap_or(0)));
    let over = jobs
        .iter()
        .filter(|j| j.left.is_some_and(|l| l < 0))
        .count();
    let mut out = vec![plain(match (jobs.len(), trouble.is_empty(), over) {
        (0, true, _) => "■ 進行中：沒有".to_owned(),
        (0, false, _) => "■ 進行中：不確定，有資料讀不到".to_owned(),
        (n, _, 0) => format!("■ 進行中：{n} 件"),
        (n, _, over) => format!("■ 進行中：{n} 件，{over} 件超時"),
    })];
    out.extend(trouble);
    let cells: Vec<(String, String, String, bool)> = jobs
        .iter()
        .map(|j| {
            let left = match j.left {
                Some(left) if left < 0 => Some(format!("超時 {}", span(left.unsigned_abs()))),
                Some(left) if j.state.is_none() => {
                    Some(format!("剩 {}", span(left.unsigned_abs())))
                }
                _ => None,
            };
            let left = match (&j.state, left) {
                (Some(state), Some(left)) => format!("{state}，{left}"),
                (Some(state), None) => state.clone(),
                (None, Some(left)) => left,
                (None, None) => "沒有預估".to_owned(),
            };
            let over = j.left.is_some_and(|l| l < 0);
            (
                left,
                j.who.clone(),
                format!("{}（{} 派）", j.what, j.from),
                over,
            )
        })
        .collect();
    let lefts = cells.iter().map(|c| display_width(&c.0)).max().unwrap_or(0);
    let whos = cells
        .iter()
        .map(|c| display_width(&c.1))
        .max()
        .unwrap_or(0)
        .min(width * 3 / 10);
    for (left, who, what, over) in &cells {
        out.push(Line {
            text: format!(
                "  {}  {}  {what}",
                pad(left, lefts),
                pad(&clip(who, whos), whos)
            ),
            alert: *over,
        });
    }
    out
}

/// What is wrong with a session, if anything is.
fn wrong(row: &Value) -> Option<String> {
    let enabled = row["enabled"] == Value::Bool(true);
    if enabled && text(row, "state") == "invalid" {
        return Some("登記的資料有誤".to_owned());
    }
    match (text(row, "run_state"), text(&row["actual"], "health")) {
        ("running", crate::fleet_actual::API_ERROR) => Some("呼叫模型失敗，停住了".to_owned()),
        ("running", crate::fleet_actual::COMPACT_STUCK) => Some("壓縮後沒有接續".to_owned()),
        ("running", _) => None,
        _ if !enabled => None,
        ("not_running", _) if row["on_demand"] == Value::Bool(true) => None,
        ("not_running", _) => Some("沒在跑".to_owned()),
        ("stale", _) => Some("那台很久沒回報".to_owned()),
        _ => Some("狀態不明".to_owned()),
    }
}

/// Why a running session cannot be woken, if its last report says so.
fn unwoken(row: &Value) -> Option<&'static str> {
    use crate::fleet_wake::{BOX_UNREADABLE, CANNOT_WAKE, DRAFT_STUCK, NOT_SUBMITTED};
    if text(row, "run_state") != "running" {
        return None;
    }
    match text(&row["actual"], "wake") {
        DRAFT_STUCK => Some("輸入框有沒送出的字"),
        BOX_UNREADABLE => Some("輸入框讀不出來"),
        CANNOT_WAKE => Some("叫了幾次都沒動"),
        NOT_SUBMITTED => Some("字打了沒送出"),
        _ => None,
    }
}

/// How each squad stands: its captain, who works, who is quiet and for how long, what is wrong.
fn squads(round: &Round, now: u64, width: usize) -> Vec<Line> {
    let mut out = vec![plain("■ 各小隊")];
    let captains = match &round.captains {
        Err(why) => {
            out.push(unread("隊長", why));
            None
        }
        Ok(value) => {
            let told = |s: &Value| {
                !text(s, "squad").is_empty()
                    && s.get("captain")
                        .is_some_and(|c| c.is_null() || !text(c, "session").is_empty())
            };
            let found = value
                .get("squads")
                .and_then(Value::as_array)
                .filter(|all| all.iter().all(told));
            if found.is_none() {
                out.push(unread("隊長", SHAPE));
            }
            found
        }
    };
    let rows = match rows(&round.sessions) {
        Err(why) => {
            out.push(unread("視窗", why));
            &Vec::new()
        }
        Ok(rows) => rows,
    };
    let rows: Vec<&Value> = rows
        .iter()
        .filter(|r| text(r, "session") != RUNS_SESSION)
        .collect();
    let mut names: Vec<&str> = rows.iter().map(|r| text(r, "squad")).collect();
    // a captain of a squad with no session left is still told
    names.extend(
        captains
            .into_iter()
            .flatten()
            .filter(|s| s["captain"].is_object())
            .map(|s| text(s, "squad")),
    );
    names.sort_by_key(|n| (n.is_empty(), *n));
    names.dedup();
    for squad in names {
        let captain = captains.map(|all| {
            all.iter()
                .find(|s| text(s, "squad") == squad)
                .filter(|s| s["captain"].is_object())
                .map_or("沒有隊長".to_owned(), |s| {
                    format!("隊長 {}", printable(text(&s["captain"], "session")))
                })
        });
        let title = match (squad, captain) {
            ("", _) => "  沒有小隊".to_owned(),
            (name, None) => format!("  {}　隊長讀不到", printable(name)),
            (name, Some(captain)) => format!("  {}　{captain}", printable(name)),
        };
        // the model most of the squad is registered with is told once, another by its session
        let mut models: std::collections::BTreeMap<String, usize> = Default::default();
        for row in rows
            .iter()
            .filter(|r| text(r, "squad") == squad)
            .filter(|r| text(r, "run_state") == "running")
        {
            *models.entry(registered_model(row)).or_default() += 1;
        }
        let common = models.into_iter().max_by_key(|(_, n)| *n).map(|(m, _)| m);
        out.push(plain(match &common {
            Some(model) => format!("{title}　登記 {model}"),
            None => title,
        }));
        let (mut busy, mut silent, mut quiet, mut unknown) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for row in rows.iter().filter(|r| text(r, "squad") == squad) {
            let name = printable(text(row, "session"));
            let wrong = wrong(row);
            let said = wrong
                .iter()
                .cloned()
                .chain(unwoken(row).map(|why| format!("叫不醒，{why}")));
            for what in said {
                out.push(alert(format!(
                    "    {name}（{}）：{what}",
                    printable(text(row, "host"))
                )));
            }
            if wrong.is_some() || text(row, "run_state") != "running" {
                continue;
            }
            let model = registered_model(row);
            let name = match common.as_ref() == Some(&model) {
                true => name,
                false => format!("{name}（{model}）"),
            };
            let actual = &row["actual"];
            let at = parse_rfc3339(text(actual, "activity_at"));
            match text(actual, "health") {
                crate::fleet_actual::BUSY => match at.map(|at| now.saturating_sub(at)) {
                    Some(age) if age > BUSY_QUIET_SECS => {
                        silent.push(format!("{name} {}", span(age)))
                    }
                    Some(_) => busy.push(name),
                    None => unknown.push(name),
                },
                // told above, as what waits for the supervisor
                crate::fleet_actual::DIALOG => {}
                health @ (crate::fleet_actual::IDLE | crate::fleet_actual::IDLE_SHELLS) => {
                    let mut item = match at {
                        Some(at) => format!("{name} {}", span(now.saturating_sub(at))),
                        None => name,
                    };
                    if health == crate::fleet_actual::IDLE_SHELLS {
                        item.push_str("（背景有工作）");
                    }
                    quiet.push(item);
                }
                _ => unknown.push(name),
            }
        }
        if !busy.is_empty() {
            out.extend(wrapped("    在忙：", &busy, width));
        }
        if !silent.is_empty() {
            out.extend(wrapped("    沒動靜：", &silent, width));
        }
        if !quiet.is_empty() {
            out.extend(wrapped("    閒著：", &quiet, width));
        }
        if !unknown.is_empty() {
            out.extend(wrapped("    在跑，忙閒不明：", &unknown, width));
        }
    }
    out
}

/// The page, no line wider than `width`, and no more lines than `height` where one is given.
fn page(round: &Round, now: u64, width: usize, height: Option<usize>) -> Vec<Line> {
    // the oldest answer: nothing on the page is older
    let mut lines = vec![plain(match round.at.iter().flatten().min() {
        None => "總管　第一次讀取中".to_owned(),
        Some(at) => match now.saturating_sub(*at) {
            secs @ 0..60 => format!("總管　{secs} 秒前的資料"),
            secs => format!("總管　{}前的資料", span(secs)),
        },
    })];
    for section in [
        waiting(round, now, width),
        working(round, now, width),
        squads(round, now, width),
    ] {
        lines.push(plain(""));
        lines.extend(section);
    }
    if let Some(height) = height.filter(|h| lines.len() > *h) {
        let kept = height.saturating_sub(1);
        let cut = lines.len() - kept;
        lines.truncate(kept);
        lines.push(alert(format!("…下面還有 {cut} 行，把視窗拉高")));
    }
    for line in &mut lines {
        line.text = clip(&line.text, width);
    }
    lines
}

/// The terminal's columns and rows.
fn terminal() -> Option<(usize, usize)> {
    // SAFETY: a zeroed `winsize` is a valid one, and the ioctl only fills it in.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        (libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &raw mut size) == 0).then_some(size)?
    };
    (size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col.into(), size.ws_row.into()))
}

/// The lines drawn over what the terminal shows, with nothing cleared first: no flicker.
fn drawn(lines: &[Line]) -> String {
    let body: Vec<String> = lines
        .iter()
        .map(|l| match l.alert {
            true => format!("\x1b[1;31m{}\x1b[0m\x1b[K", l.text),
            false => format!("{}\x1b[K", l.text),
        })
        .collect();
    format!("\x1b[H{}\x1b[J", body.join("\r\n"))
}

pub fn watch_cmd(once: bool, every: u64) -> i32 {
    let program = Installed::running();
    let me = match std::env::current_exe() {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(e) => {
            eprintln!("fleet watch: cannot tell which program this is: {e}");
            return 1;
        }
    };
    let latest = Arc::new(Mutex::new(Round::awaited()));
    // held by each reader while its command runs
    let asking = Arc::new(RwLock::new(()));
    let reader = |source: usize, every: Option<Duration>| {
        let (me, shared, asking) = (me.clone(), Arc::clone(&latest), Arc::clone(&asking));
        std::thread::spawn(move || loop {
            let began = Instant::now();
            let answer = {
                let _asking = asking.read();
                read(&me, source)
            };
            shared.lock().unwrap().put(source, answer, now());
            match every {
                Some(every) => std::thread::sleep(every.saturating_sub(began.elapsed())),
                None => return,
            }
        })
    };
    if once {
        let readers: Vec<_> = (SESSIONS..=DISPATCHES).map(|s| reader(s, None)).collect();
        for one in readers {
            let _ = one.join();
        }
        let width = terminal().map_or(WIDTH, |(w, _)| w);
        for line in page(&latest.lock().unwrap(), now(), width, None) {
            println!("{}", line.text);
        }
        return 0;
    }
    if !std::io::stdout().is_terminal() {
        eprintln!("fleet watch: draws on a terminal; use --once elsewhere");
        return 1;
    }
    for source in SESSIONS..=DISPATCHES {
        reader(source, Some(Duration::from_secs(every)));
    }
    // a round, and the time its commands may take
    let limit = every + 3 * BUDGET.as_secs();
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[2J");
    loop {
        let (width, height) = terminal().unwrap_or((WIDTH, 24));
        let lines = {
            let mut round = latest.lock().unwrap();
            round.drop_old(now(), limit);
            page(&round, now(), width, Some(height))
        };
        if out
            .write_all(drawn(&lines).as_bytes())
            .and_then(|()| out.flush())
            .is_err()
        {
            return 0;
        }
        // with no command running, so none is left behind; where it cannot be run, the page
        // goes on as it is and the next second tries again
        if let Some(program) = program.as_ref().filter(|p| p.replaced()) {
            if let Ok(_idle) = asking.try_write() {
                let _ = program.run();
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_798_600_000;

    fn stamp(ago: u64) -> String {
        crate::fleet::rfc3339_utc(NOW - ago)
    }

    fn session(name: &str, squad: Value, run_state: &str, health: &str) -> Value {
        json!({"host": "boxa", "session": name, "aib_name": name, "squad": squad,
            "enabled": true, "on_demand": false, "state": "ok", "run_state": run_state,
            "args": ["--model", "claude-opus-5-6"],
            "actual": {"health": health, "activity_at": stamp(600)}})
    }

    fn dispatch(id: u64, state: &str, due_in: Option<i64>) -> Value {
        json!({"id": id, "state": state, "to": ["amy"], "assignee": "amy", "author": "bob",
            "title": format!("單子{id}"), "held_at": null, "held_for": null,
            "eta_due_at": due_in.map(|d| (signed(NOW) + d) * 1000)})
    }

    fn run(name: &str, left: Option<i64>) -> Value {
        json!({"agent": "sonnet", "model": "claude-sonnet-5-6", "name": name, "state": "running", "finished_at": null,
            "eta_remaining_s": left, "from": {"host": "boxa", "name": ""}})
    }

    fn quiet() -> Round {
        Round {
            at: [Some(NOW); 4],
            sessions: Ok(json!([session("amy", json!("tools"), "running", "idle")])),
            captains: Ok(json!({"squads": [{"squad": "tools", "captain": {"session": "amy"}}]})),
            runs: Ok(json!({"fleet_available": true, "unreachable": [], "hosts": []})),
            dispatches: Ok(json!({"truncated": false, "dispatches": []})),
        }
    }

    fn shown(round: &Round, width: usize) -> Vec<String> {
        page(round, NOW, width, None)
            .into_iter()
            .map(|l| l.text)
            .collect()
    }

    #[test]
    fn a_quiet_section_is_one_line() {
        assert_eq!(
            shown(&quiet(), 80),
            [
                "總管　0 秒前的資料",
                "",
                "■ 等你決定：沒有",
                "",
                "■ 進行中：沒有",
                "",
                "■ 各小隊",
                "  tools　隊長 amy　登記 Opus 5.6",
                "    閒著：amy 10 分",
            ]
        );
    }

    /// Each source broken in each way: it is said so, never shown as nothing to do, and the
    /// others are shown as they were.
    #[test]
    fn a_source_that_cannot_be_read_is_said_and_holds_back_no_other() {
        for broken in [
            Err("25 秒內沒有回應".to_owned()),
            Ok(json!({"else": 1})),
            Ok(json!([{}])),
            Ok(json!({"dispatches": [{}], "unreachable": [], "hosts": [{"runs": [{}]}]})),
            Ok(json!({"hosts": []})),
        ] {
            let mut r = quiet();
            r.dispatches = broken.clone();
            let all = shown(&r, 80).join("\n");
            assert!(all.contains("讀不到派工："), "{all}");
            assert!(all.contains("讀不到看板派工："), "{all}");
            assert!(!all.contains("等你決定：沒有"), "{all}");
            assert!(!all.contains("進行中：沒有"), "{all}");
            assert!(all.contains("閒著：amy"), "{all}");

            let mut r = quiet();
            r.runs = broken.clone();
            let all = shown(&r, 80).join("\n");
            assert!(all.contains("讀不到進行中的工作："), "{all}");
            assert!(!all.contains("進行中：沒有"), "{all}");
            assert!(all.contains("等你決定：沒有"), "{all}");

            let mut r = quiet();
            r.sessions = broken.clone();
            let all = shown(&r, 80).join("\n");
            assert_eq!(all.matches("讀不到視窗：").count(), 2, "{all}");
            assert!(!all.contains("等你決定：沒有"), "{all}");
            assert!(all.contains("進行中：沒有"), "{all}");

            let mut r = quiet();
            r.captains = broken;
            let all = shown(&r, 80).join("\n");
            assert!(all.contains("讀不到隊長："), "{all}");
            assert!(all.contains("tools　隊長讀不到"), "{all}");
            assert!(!all.contains("沒有隊長"), "{all}");
            assert!(all.contains("閒著：amy"), "{all}");
        }
    }

    #[test]
    fn a_machine_that_was_not_reached_or_a_cut_list_is_said() {
        let mut r = quiet();
        r.runs = Ok(json!({"fleet_available": true, "hosts": [],
            "unreachable": ["boxb", {"label": "boxc"}]}));
        r.dispatches = Ok(json!({"truncated": true, "dispatches": []}));
        let all = shown(&r, 80).join("\n");
        assert!(all.contains("讀不到 boxb 的工作：連不上"), "{all}");
        assert!(all.contains("讀不到 boxc 的工作：連不上"), "{all}");
        assert!(all.contains("讀不到全部的派工："), "{all}");
        assert!(!all.contains("進行中：沒有"), "{all}");
        assert!(!all.contains("等你決定：沒有"), "{all}");
    }

    #[test]
    fn an_answer_that_is_not_renewed_is_not_said_as_now() {
        let mut r = quiet();
        r.drop_old(NOW + 100, 100);
        assert!(r.runs.is_ok());
        r.at[RUNS] = Some(NOW - 1);
        r.drop_old(NOW + 100, 100);
        r.drop_old(NOW + 160, 200);
        assert_eq!(r.runs, Err("2 分沒有更新".to_owned()));
        assert!(r.sessions.is_ok());
        let all = shown(&Round::awaited(), 80).join("\n");
        assert!(all.contains("第一次讀取中"), "{all}");
        assert!(all.contains("讀不到隊長：還在讀"), "{all}");
        assert!(!all.contains("沒有\n"), "{all}");
    }

    #[test]
    fn what_is_over_its_time_comes_first() {
        let mut r = quiet();
        let mut finished = run("finished", None);
        finished["state"] = json!("done");
        r.runs = Ok(json!({"unreachable": [], "hosts": [{"label": "boxa",
            "fetched_at": stamp(60).replace('Z', ".123456789+00:00"),
            "runs": [run("later", Some(1860)), run("none", None), run("over", Some(-60)), finished]}]}));
        r.dispatches = Ok(json!({"dispatches":
            [dispatch(7, "accepted", Some(600)), dispatch(8, "open", Some(-300)), dispatch(9, "done", None)]}));
        let all = shown(&r, 80);
        let at = all.iter().position(|l| l.starts_with("■ 進行中")).unwrap();
        assert_eq!(
            all[at..at + 6],
            [
                "■ 進行中：5 件，2 件超時",
                "  還沒接，超時 5 分  amy              #8 單子8（bob 派）",
                "  超時 2 分          Sonnet 5.6@boxa  over（不明 派）",
                "  剩 10 分           amy              #7 單子7（bob 派）",
                "  剩 30 分           Sonnet 5.6@boxa  later（不明 派）",
                "  沒有預估           Sonnet 5.6@boxa  none（不明 派）",
            ]
        );
    }

    #[test]
    fn what_waits_for_the_supervisor_is_told_once() {
        let mut r = quiet();
        let mut held = dispatch(7, "accepted", Some(600));
        held["held_for"] = json!("合併部署");
        held["held_at"] = json!((NOW - 300) * 1000);
        r.dispatches = Ok(json!({"dispatches": [held]}));
        r.sessions = Ok(json!([session("amy", json!("tools"), "running", "dialog")]));
        let all = shown(&r, 80);
        assert_eq!(
            all[2..5],
            [
                "■ 等你決定：2 件",
                "  amy 等核准：合併部署（已等 5 分）",
                "  amy 停在詢問，等人選（已等 10 分）",
            ]
        );
        assert!(all.contains(&"■ 進行中：沒有".to_owned()), "{all:?}");
    }

    #[test]
    fn a_squad_says_who_works_who_is_quiet_and_what_is_wrong() {
        let mut r = quiet();
        let mut closed = session("closed", json!("tools"), "not_running", "");
        closed["on_demand"] = json!(true);
        let mut off = session("off", json!("tools"), "not_running", "");
        off["enabled"] = json!(false);
        let mut sonnet = session("fay", json!("tools"), "running", "busy");
        sonnet["args"] = json!([]);
        r.sessions = Ok(json!([
            sonnet,
            session("alone", Value::Null, "stale", ""),
            session("amy", json!("tools"), "running", "busy"),
            session("bob", json!("tools"), "not_running", ""),
            session("carl", json!("tools"), "running", "api-error"),
            session("dora", json!("other"), "running", "idle-shells"),
            session("eve", json!("other"), "running", "something-new"),
            session("runs", Value::Null, "running", "busy"),
            closed,
            off,
        ]));
        let all = shown(&r, 80);
        let at = all.iter().position(|l| l == "■ 各小隊").unwrap();
        assert_eq!(
            all[at + 1..],
            [
                "  other　沒有隊長　登記 Opus 5.6",
                "    閒著：dora 10 分（背景有工作）",
                "    在跑，忙閒不明：eve",
                "  tools　隊長 amy　登記 Opus 5.6",
                "    bob（boxa）：沒在跑",
                "    carl（boxa）：呼叫模型失敗，停住了",
                "    在忙：fay（版本不明）、amy",
                "  沒有小隊",
                "    alone（boxa）：那台很久沒回報",
            ]
        );
    }

    #[test]
    fn a_squad_with_a_captain_and_no_session_is_told_and_an_untold_session_is_not_nothing() {
        let mut r = quiet();
        r.captains = Ok(json!({"squads": [{"squad": "gone", "captain": {"session": "zed"}}]}));
        r.sessions = Ok(json!([session("amy", json!("tools"), "not_told", "")]));
        let all = shown(&r, 80).join("\n");
        assert!(all.contains("  gone　隊長 zed"), "{all}");
        assert!(
            all.contains("■ 等你決定：沒看到，1 個視窗看不出來"),
            "{all}"
        );
        assert!(!all.contains("等你決定：沒有"), "{all}");
    }

    #[test]
    fn what_one_source_tells_is_shown_where_another_is_silent_or_odd() {
        let mut r = quiet();
        r.sessions = Err("x".to_owned());
        let all = shown(&r, 80).join("\n");
        assert!(all.contains("  tools　隊長 amy"), "{all}");

        let mut r = quiet();
        r.captains = Ok(json!({"squads": [{"squad": "tools", "captain": "amy"}]}));
        let all = shown(&r, 80).join("\n");
        assert!(all.contains("讀不到隊長：格式"), "{all}");
        assert!(!all.contains("沒有隊長"), "{all}");

        let mut r = quiet();
        r.sessions = Ok(json!([
            session("amy", json!("tools"), "running", ""),
            session("runs", Value::Null, "running", ""),
        ]));
        let all = shown(&r, 80).join("\n");
        assert!(
            all.contains("■ 等你決定：沒看到，1 個視窗看不出來"),
            "{all}"
        );
    }

    #[test]
    fn a_model_is_named_with_its_version_or_said_unknown() {
        for (id, name) in [
            ("claude-sonnet-5-6", "Sonnet 5.6"),
            ("claude-haiku-5-5-20261001", "Haiku 5.5"),
            ("glm-5.3", "GLM 5.3"),
            ("glm-5.3-flash", "GLM 5.3 flash"),
            ("gpt-5.6-codex", "GPT 5.6 codex"),
            ("", "版本不明"),
        ] {
            assert_eq!(model_name(id), name);
        }
        let by = |agent: &str, model: Value| engine(&json!({"agent": agent, "model": model}));
        assert_eq!(by("sonnet", json!("claude-sonnet-5-6")), "Sonnet 5.6");
        assert_eq!(by("agy", json!("claude-sonnet-5-5")), "agy Sonnet 5.5");
        assert_eq!(by("glm-flash", json!("glm-5.3-flash")), "GLM 5.3 flash");
        assert_eq!(by("codex", Value::Null), "codex 版本不明");
        assert_eq!(by("shell", Value::Null), "指令");
    }

    /// A number out of all reason ends no reader.
    #[test]
    fn a_time_out_of_range_is_no_panic() {
        let mut r = quiet();
        r.runs = Ok(json!({"unreachable": [], "hosts": [{"runs": [
            {"name": "odd", "state": "running", "eta_s": i64::MIN, "elapsed_s": 1}]}]}));
        r.dispatches = Ok(json!({"dispatches": [{"id": 1, "state": "accepted",
            "eta_due_at": u64::MAX}]}));
        assert!(shown(&r, 80).contains(&"■ 進行中：2 件，1 件超時".to_owned()));
    }

    #[test]
    fn no_line_is_wider_than_the_window_or_carries_a_control_character() {
        let mut r = quiet();
        let mut long = dispatch(7, "accepted", Some(600));
        long["title"] = json!(format!("\u{1b}[2J{}", "很長的標題".repeat(30)));
        r.dispatches = Ok(json!({"dispatches": [long]}));
        r.sessions = Ok((0..20)
            .map(|i| session(&format!("視窗{i}"), json!("tools"), "running", "idle"))
            .collect());
        for width in [20, 80, 81, 200] {
            for line in shown(&r, width) {
                assert!(display_width(&line) <= width, "{width}: {line}");
                assert!(!line.contains('\u{1b}'), "{line}");
            }
        }
        // no session is lost where the names take more than one line
        let all = shown(&r, 80).join("\n");
        assert!(
            (0..20).all(|i| all.contains(&format!("視窗{i} 10 分"))),
            "{all}"
        );
    }

    #[test]
    fn a_low_window_says_how_much_it_leaves_out() {
        let lines = page(&quiet(), NOW, 80, Some(5));
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[4].text, "…下面還有 5 行，把視窗拉高");
        assert_eq!(page(&quiet(), NOW, 80, Some(9)).len(), 9);
    }

    #[test]
    fn a_command_that_fails_is_told_by_how() {
        assert_eq!(ask("sh", &["-c", "echo '[1]'"]), Ok(json!([1])));
        assert_eq!(
            ask("sh", &["-c", "exit 3"]),
            Err("指令失敗（結束碼 3）".to_owned())
        );
        assert_eq!(
            ask("sh", &["-c", "echo no"]),
            Err("回的不是看得懂的資料".to_owned())
        );
        assert_eq!(
            run_within("sleep", &["30"], Duration::from_secs(1)),
            Err(Failed {
                code: None,
                why: "1 秒內沒有回應".to_owned()
            })
        );
        assert_eq!(
            ask("no-such-program-here", &[]),
            Err("這台沒有 no-such-program-here".to_owned())
        );
    }

    #[test]
    fn dispatches_are_asked_for_every_name_once() {
        let sessions = json!([
            {"session": "amy", "aib_name": "amy,Amy"},
            {"session": "bob", "aib_name": null},
        ]);
        assert_eq!(board_names(&sessions), ["amy", "Amy", "bob"]);
    }

    #[test]
    fn a_stopped_session_is_not_busy_and_one_that_asked_waits() {
        let mut r = quiet();
        let at = |name: &str, health: &str, ago: u64| {
            let mut s = session(name, json!("tools"), "running", health);
            s["actual"]["activity_at"] = json!(stamp(ago));
            s
        };
        let mut lost = at("cal", "busy", 0);
        lost["actual"]["activity_at"] = Value::Null;
        let mut asks = at("amy", "idle", 600);
        asks["actual"]["question"] = json!("要部署嗎？");
        // one nobody registered
        let stray = json!({"host": "boxa", "session": "zed", "run_state": "running",
            "actual": {"health": "idle", "activity_at": stamp(120), "question": "go?"}});
        r.sessions = Ok(json!([
            asks,
            at("bob", "busy", 31 * 60),
            at("fay", "busy", 5 * 60),
            lost,
            stray,
        ]));
        let all = shown(&r, 80);
        assert_eq!(
            all[2..7],
            [
                "■ 等你決定：2 件",
                "  amy 等你回答（已等 10 分）",
                "    要部署嗎？",
                "  zed 等你回答（已等 2 分）",
                "    go?",
            ]
        );
        // a long one is told whole
        assert_eq!(
            folded("要部署嗎？ok?", 4, 12),
            ["    要部署嗎", "    ？ok?"]
        );
        let hearts = folded("123456❤️?", 4, 12);
        assert!(hearts.iter().all(|l| display_width(l) <= 12), "{hearts:?}");
        assert_eq!(hearts.concat().replace(' ', ""), "123456❤️?");
        let all = all.join("\n");
        for line in [
            "    在忙：fay",
            "    沒動靜：bob 31 分",
            "    閒著：amy 10 分",
            "    閒著：zed 2 分",
            "    在跑，忙閒不明：cal",
        ] {
            assert!(all.contains(line), "{line}: {all}");
        }
    }

    #[test]
    fn a_session_that_cannot_be_woken_is_said_and_still_listed() {
        let mut r = quiet();
        let at = |name: &str, wake: &str| {
            let mut s = session(name, json!("tools"), "running", "idle");
            s["actual"]["wake"] = json!(wake);
            s
        };
        r.sessions = Ok(json!([
            at("amy", "draft-stuck"),
            at("bob", "box-unreadable"),
            at("cal", "cannot-wake"),
            at("dee", "not-submitted"),
            at("eve", "woken"),
        ]));
        let all = shown(&r, 80);
        let said: Vec<&String> = all.iter().filter(|l| l.contains("叫不醒")).collect();
        assert_eq!(
            said,
            [
                "    amy（boxa）：叫不醒，輸入框有沒送出的字",
                "    bob（boxa）：叫不醒，輸入框讀不出來",
                "    cal（boxa）：叫不醒，叫了幾次都沒動",
                "    dee（boxa）：叫不醒，字打了沒送出",
            ]
        );
        let all = all.join("\n");
        for name in ["amy", "bob", "cal", "dee", "eve"] {
            assert!(all.contains(&format!("{name} 10 分")), "{name}: {all}");
        }
    }
}
