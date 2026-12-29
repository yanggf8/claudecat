//! `fleet project status` (#52): on which commit each machine has this project.
//!
//! Every machine reads its own checkouts (`--local`, over ssh): no network, no fetch, and the
//! index is not refreshed. What GitHub has is asked once, by the machine the command runs on.
//! What cannot be told is said to be unknown and never passes for the same.

use crate::fleet_cmd::{home, with_store};
use crate::fleet_nicks::{display_width, pad};
use crate::fleet_project::normalize_remote;
use crate::fleet_sessions::{expand, printable, quote, HostRow, ListedHost};
use crate::fleet_tmux::{run_bounded, run_bounded_capped, BoundedOutcome};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One run of git on this machine's own files.
const GIT_BUDGET: Duration = Duration::from_secs(10);
/// The one question to GitHub.
const REMOTE_BUDGET: Duration = Duration::from_secs(20);
/// One machine's whole answer, the connecting included.
const HOST_BUDGET: Duration = Duration::from_secs(40);
/// A list of files or branches longer than `run_bounded` keeps would be counted short.
const LONG: usize = 8 * 1024 * 1024;

/// One checkout as its own machine reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkout {
    pub dir: String,
    /// `None`: not on a branch.
    pub branch: Option<String>,
    pub head: String,
    /// `origin/<branch>` as last fetched there, and how far `head` is from it.
    pub seen: Option<Seen>,
    /// Files git follows that differ from `head`, and files it does not follow.
    pub changed: usize,
    pub untracked: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub commit: String,
    pub ahead: u64,
    pub behind: u64,
}

/// What one machine has of the project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Local {
    pub checkouts: Vec<Checkout>,
    /// Further working trees of a checkout (`git worktree`): only counted.
    pub worktrees: usize,
    /// Checkouts that could not be read: any of them may be this project.
    pub unreadable: Vec<String>,
}

/// GitHub's commit of each branch.
type Tips = BTreeMap<String, String>;

/// A checkout against GitHub's commit of the same branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Against {
    Same,
    /// Not the same; the numbers where they can be told.
    Differs {
        ahead: Option<u64>,
        behind: Option<u64>,
    },
    /// It has commits GitHub's branch has not; how many cannot be told.
    Unpushed,
    NoBranch,
    /// GitHub does not have the branch.
    NotThere,
    Unknown,
}

fn git(dir: &Path, args: &[&str]) -> Result<(Option<i32>, String), String> {
    let dir = dir.to_str().ok_or("the path is not UTF-8")?;
    let mut all = vec!["--no-optional-locks", "-C", dir];
    all.extend(args);
    match run_bounded_capped("git", &all, GIT_BUDGET, LONG) {
        BoundedOutcome::Ran(status, out) => Ok((status.code(), out.trim_end().to_owned())),
        BoundedOutcome::NotFound => Err("git is not there".to_owned()),
        BoundedOutcome::Failed => Err("git did not end in time".to_owned()),
    }
}

/// git's answer where it ended well, `None` where it did not.
fn told(dir: &Path, args: &[&str]) -> Result<Option<String>, String> {
    git(dir, args).map(|(code, out)| (code == Some(0)).then_some(out))
}

/// The project of a checkout by its `origin`; `Ok(None)` only where it surely has none.
fn origin(dir: &Path) -> Result<Option<String>, String> {
    // where its own repository cannot be read, git goes by one further up
    if told(dir, &["rev-parse", "--show-prefix"])?.as_deref() != Some("") {
        return Err("git cannot read it".to_owned());
    }
    if let Some(url) = told(dir, &["remote", "get-url", "origin"])? {
        return Ok(normalize_remote(&url));
    }
    // git says 1 for a key that is not set, and another number where it cannot read
    match git(dir, &["config", "--get", "remote.origin.url"])? {
        (Some(1), _) => Ok(None),
        _ => Err("git cannot read it".to_owned()),
    }
}

fn two(counts: &str) -> Option<(u64, u64)> {
    let (left, right) = counts.split_once('\t')?;
    Some((left.trim().parse().ok()?, right.trim().parse().ok()?))
}

/// Whether `dir` has its whole history: a shallow one counts wrong.
fn whole(dir: &Path) -> Result<bool, String> {
    let shallow = told(dir, &["rev-parse", "--is-shallow-repository"])?;
    Ok(shallow.as_deref() == Some("false"))
}

/// How many commits `a` has that `b` has not, and the other way round.
fn apart(dir: &Path, a: &str, b: &str) -> Result<Option<(u64, u64)>, String> {
    if !whole(dir)? {
        return Ok(None);
    }
    let range = format!("{a}...{b}");
    let args = ["rev-list", "--left-right", "--count", &range, "--"];
    Ok(told(dir, &args)?.as_deref().and_then(two))
}

fn read_checkout(at: &Path, dir: &str) -> Result<Checkout, String> {
    let head = told(at, &["rev-parse", "--verify", "HEAD^{commit}"])?.ok_or("no commit")?;
    let branch = told(at, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    let seen = match &branch {
        Some(branch) => {
            let name = format!("refs/remotes/origin/{branch}^{{commit}}");
            match told(at, &["rev-parse", "--verify", "-q", &name])? {
                Some(commit) => apart(at, &head, &commit)?.map(|(ahead, behind)| Seen {
                    commit,
                    ahead,
                    behind,
                }),
                None => None,
            }
        }
        None => None,
    };
    let files = told(at, &["status", "--porcelain", "--untracked-files=normal"])?
        .ok_or("git status failed")?;
    let untracked = files.lines().filter(|l| l.starts_with("??")).count();
    Ok(Checkout {
        dir: dir.to_owned(),
        branch,
        head,
        seen,
        changed: files.lines().count() - untracked,
        untracked,
    })
}

/// What this machine has of `project`, in the places `fleet push` looks and at `also`.
pub fn read_local(home: &Path, project: &str, also: Option<&str>) -> Result<Local, String> {
    let home_text = home.to_str().ok_or("the home directory is not UTF-8")?;
    let found =
        crate::fleet::scan_checkouts(home).ok_or("the workspace directories cannot be read")?;
    if found.len() >= crate::fleet::MOST_CHECKOUTS {
        return Err("too many checkouts: the list is cut".to_owned());
    }
    let mut dirs: BTreeSet<String> = found.into_iter().collect();
    dirs.extend(
        also.filter(|d| {
            let at = Path::new(&expand(d, home_text)).join(".git");
            // one that cannot be looked at goes on, to be told as unreadable
            at.try_exists().unwrap_or(true)
        })
        .map(str::to_owned),
    );
    let mut local = Local::default();
    for dir in dirs {
        let at = PathBuf::from(expand(&dir, home_text));
        match origin(&at) {
            Ok(Some(key)) if key == project => {}
            Ok(_) => continue,
            Err(_) => {
                local.unreadable.push(dir);
                continue;
            }
        }
        if at.join(".git").is_file() {
            local.worktrees += 1;
            continue;
        }
        match read_checkout(&at, &dir) {
            Ok(checkout) => local.checkouts.push(checkout),
            Err(_) => local.unreadable.push(dir),
        }
    }
    Ok(local)
}

/// GitHub's branches, asked from the checkout at `dir`. No prompt: nobody may be there.
fn ask_tips(dir: &Path) -> Result<Tips, String> {
    let dir = dir.to_str().ok_or("the path is not UTF-8")?;
    let args = [
        "GIT_TERMINAL_PROMPT=0",
        "git",
        "-C",
        dir,
        "ls-remote",
        "--heads",
        "origin",
    ];
    match run_bounded_capped("env", &args, REMOTE_BUDGET, LONG) {
        BoundedOutcome::Ran(status, out) if status.success() => Ok(out
            .lines()
            .filter_map(|line| {
                let (commit, name) = line.split_once('\t')?;
                Some((name.strip_prefix("refs/heads/")?.to_owned(), commit.into()))
            })
            .collect()),
        BoundedOutcome::Failed => Err("GitHub 沒有及時回答".to_owned()),
        _ => Err("git ls-remote 失敗（登入或連線）".to_owned()),
    }
}

/// `c` against GitHub. `here` is a checkout on this machine: its history counts what the
/// other machine cannot, having not fetched. Counts that no history tells stay untold: what
/// the other machine counts from its last fetch may be on GitHub since, and is not added up.
fn against(c: &Checkout, tips: Option<&Tips>, here: &Path) -> Against {
    let Some(tips) = tips else {
        return Against::Unknown;
    };
    let Some(branch) = &c.branch else {
        return Against::NoBranch;
    };
    let Some(tip) = tips.get(branch) else {
        return Against::NotThere;
    };
    if *tip == c.head {
        return Against::Same;
    }
    let counted = apart(here, &c.head, tip).ok().flatten().or_else(|| {
        let seen = c.seen.as_ref().filter(|s| s.commit == *tip)?;
        Some((seen.ahead, seen.behind))
    });
    if counted.is_none() {
        let has = |commit: &str| {
            let name = format!("{commit}^{{commit}}");
            told(here, &["cat-file", "-e", &name]).is_ok_and(|t| t.is_some())
        };
        // all that led to GitHub's commit is here, and this commit is not among it
        if has(tip) && !has(&c.head) && whole(here) == Ok(true) {
            return Against::Unpushed;
        }
    }
    Against::Differs {
        ahead: counted.map(|c| c.0),
        behind: counted.map(|c| c.1),
    }
}

/// A machine and what it answered, or why it is unknown.
type Answer = (String, Result<Local, String>);

/// Ask every machine at once; `ask` is this machine's own reading or an ssh.
fn ask_all(
    hosts: &[ListedHost],
    ask: &(dyn Fn(&HostRow) -> Result<Local, String> + Sync),
) -> Vec<Answer> {
    std::thread::scope(|scope| {
        let asked: Vec<_> = hosts
            .iter()
            .map(|h| {
                let run = scope.spawn(move || match h.row() {
                    Some(row) => ask(&row),
                    None => Err("主機登記讀不出來".to_owned()),
                });
                (h.host.clone(), run)
            })
            .collect();
        asked
            .into_iter()
            .map(|(host, run)| {
                let answer = run.join().unwrap_or_else(|_| Err("讀取中斷".to_owned()));
                (host, answer)
            })
            .collect()
    })
}

fn ask_ssh(row: &HostRow, project: &str, also: Option<&str>) -> Result<Local, String> {
    let mut script = format!(
        "exec \"$HOME/.cargo/bin/claudecat\" fleet project status --local --project {}",
        quote(project)
    );
    if let Some(also) = also {
        script.push_str(&format!(" --also {}", quote(also)));
    }
    let argv = crate::fleet_ops::command(row, false, &script)?;
    let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    read_answer(run_bounded(&argv[0], &args, HOST_BUDGET))
}

fn read_answer(outcome: BoundedOutcome) -> Result<Local, String> {
    match outcome {
        BoundedOutcome::Ran(status, out) => match status.code() {
            Some(0) => serde_json::from_str(out.trim()).map_err(|_| "回答讀不懂".to_owned()),
            Some(2) => Err("那台的 claudecat 太舊".to_owned()),
            Some(78) => Err("連到的不是這台（主機名不同）".to_owned()),
            Some(126 | 127) => Err("那台沒有 claudecat".to_owned()),
            Some(255) => Err("連不到".to_owned()),
            _ => Err("那台讀取失敗".to_owned()),
        },
        BoundedOutcome::NotFound => Err("這台沒有 ssh".to_owned()),
        BoundedOutcome::Failed => Err("沒有及時回答".to_owned()),
    }
}

/// `true` only where every machine answered in full and each checkout is GitHub's commit with
/// no file changed. `git worktree`s are side work, not looked at. Machines without the project do not count, and one at least has it.
fn in_sync(answers: &[Answer], judge: &dyn Fn(&Checkout) -> Against) -> bool {
    let whole = |l: &Local| {
        l.unreadable.is_empty()
            && l.checkouts
                .iter()
                .all(|c| c.changed == 0 && judge(c) == Against::Same)
    };
    answers.iter().all(|(_, a)| a.as_ref().is_ok_and(whole))
        && answers
            .iter()
            .any(|(_, a)| a.as_ref().is_ok_and(|l| !l.checkouts.is_empty()))
}

fn against_text(a: &Against) -> String {
    match a {
        Against::Same => "一致".to_owned(),
        Against::Differs {
            ahead: Some(ahead),
            behind: Some(behind),
        } => match (ahead, behind) {
            (a, 0) => format!("未推 {a}"),
            (0, b) => format!("落後 {b}"),
            (a, b) => format!("未推 {a}、落後 {b}"),
        },
        Against::Differs { .. } => "不同，差幾個不明".to_owned(),
        Against::Unpushed => "有未推的，幾個不明".to_owned(),
        Against::NoBranch => "不在分支上".to_owned(),
        Against::NotThere => "GitHub 沒有這個分支".to_owned(),
        Against::Unknown => "不明".to_owned(),
    }
}

fn files_text(c: &Checkout) -> String {
    match (c.changed, c.untracked) {
        (0, 0) => "無".to_owned(),
        (n, 0) => format!("修改 {n}"),
        (0, u) => format!("未追蹤 {u}"),
        (n, u) => format!("修改 {n}、未追蹤 {u}"),
    }
}

fn render(
    project: &str,
    answers: &[Answer],
    tips: &Result<Tips, String>,
    judge: &dyn Fn(&Checkout) -> Against,
) -> String {
    let mut table: Vec<[String; 6]> =
        vec![["主機", "分支", "提交", "和 GitHub", "未提交", "目錄"].map(String::from)];
    let mut absent = Vec::new();
    let mut notes = Vec::new();
    for (host, answer) in answers {
        let host = printable(host);
        let local = match answer {
            Ok(local) => local,
            Err(why) => {
                let why = format!("不明：{}", printable(why));
                table.push([host, "-".into(), "-".into(), why, "-".into(), "-".into()]);
                continue;
            }
        };
        for c in &local.checkouts {
            table.push([
                host.clone(),
                c.branch.as_deref().map_or("-".into(), printable),
                printable(&c.head.chars().take(8).collect::<String>()),
                against_text(&judge(c)),
                files_text(c),
                printable(&c.dir),
            ]);
        }
        if !local.unreadable.is_empty() {
            notes.push(format!(
                "{host} 有讀不到的目錄，可能也是這個專案：{}",
                printable(&local.unreadable.join("、"))
            ));
        } else if local.checkouts.is_empty() && local.worktrees == 0 {
            absent.push(host.clone());
        }
        if local.worktrees > 0 {
            notes.push(format!(
                "{host} 另有 {} 個 worktree，沒有列",
                local.worktrees
            ));
        }
    }
    let mut lines = vec![format!("專案：{}", printable(project))];
    if table.len() > 1 {
        let widths: Vec<usize> = (0..6)
            .map(|i| {
                table
                    .iter()
                    .map(|r| display_width(&r[i]))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        lines.extend(table.iter().map(|row| {
            let cells: Vec<String> = row.iter().zip(&widths).map(|(c, w)| pad(c, *w)).collect();
            cells.join("  ").trim_end().to_owned()
        }));
    }
    if !absent.is_empty() {
        lines.push(format!("沒有這個專案：{}", absent.join("、")));
    }
    lines.extend(notes);
    if let Err(why) = tips {
        lines.push(format!("GitHub 現在的提交問不到：{why}"));
    }
    let unknown = tips.is_err()
        || answers
            .iter()
            .any(|(_, a)| !a.as_ref().is_ok_and(|l| l.unreadable.is_empty()));
    lines.push(
        match (in_sync(answers, judge), unknown) {
            (true, _) => "結論：都和 GitHub 一致",
            (false, true) => "結論：有不明的，不能說一致",
            (false, false) => "結論：不一致",
        }
        .to_owned(),
    );
    lines.join("\n")
}

fn to_json(
    project: &str,
    answers: &[Answer],
    tips: &Result<Tips, String>,
    judge: &dyn Fn(&Checkout) -> Against,
) -> serde_json::Value {
    let hosts: Vec<_> = answers
        .iter()
        .map(|(host, answer)| match answer {
            Err(why) => json!({"host": host, "state": "unknown", "reason": why}),
            Ok(l) => {
                let state = match (l.unreadable.is_empty(), l.checkouts.is_empty()) {
                    (false, _) => "partly-unknown",
                    (true, true) if l.worktrees == 0 => "absent",
                    _ => "ok",
                };
                let checkouts: Vec<_> = l
                    .checkouts
                    .iter()
                    .map(|c| {
                        json!({"dir": c.dir, "branch": c.branch, "commit": c.head,
                            "changed": c.changed, "untracked": c.untracked, "github": judge(c)})
                    })
                    .collect();
                json!({"host": host, "state": state, "checkouts": checkouts,
                    "worktrees": l.worktrees, "unreadable": l.unreadable})
            }
        })
        .collect();
    json!({"project": project, "in_sync": in_sync(answers, judge),
        "github_error": tips.as_ref().err(), "hosts": hosts})
}

/// `~/…` for a directory under the home, by which another machine finds its own.
fn under_home(dir: &Path, home: &Path) -> Option<String> {
    let home = home.canonicalize().ok()?;
    let under = dir.canonicalize().ok()?;
    let under = under.strip_prefix(&home).ok()?.to_str()?.to_owned();
    (!under.is_empty()).then(|| format!("~/{under}"))
}

fn status(dir: Option<PathBuf>, as_json: bool) -> Result<String, String> {
    let home = PathBuf::from(home()?);
    let dir = match dir {
        Some(dir) => dir,
        None => std::env::current_dir().map_err(|e| format!("看不出目前目錄：{e}"))?,
    };
    let top = told(&dir, &["rev-parse", "--show-toplevel"])?
        .map(PathBuf::from)
        .ok_or("這個目錄不是 git 專案")?;
    let project = origin(&top)?.ok_or("這個專案沒有 git 遠端（origin），沒有可比對的")?;
    let also = under_home(&top, &home);
    let me = crate::host::resolve_host().ok_or("cannot tell this machine's host name")?;
    let mut hosts = with_store("project status", |s| s.list_hosts_read_only())?;
    hosts.sort_by(|a, b| a.host.cmp(&b.host));
    let mut others = hosts;
    others.retain(|h| h.host != me);
    let (mut answers, tips) = std::thread::scope(|scope| {
        let tips = scope.spawn(|| ask_tips(&top));
        let mut answers = vec![(me, read_local(&home, &project, also.as_deref()))];
        answers.extend(ask_all(&others, &|row| {
            ask_ssh(row, &project, also.as_deref())
        }));
        let tips = tips.join().unwrap_or_else(|_| Err("讀取中斷".to_owned()));
        (answers, tips)
    });
    answers.sort_by(|a, b| a.0.cmp(&b.0));
    // each checkout judged once: a count is a run of git
    let mut judged: Vec<(Checkout, Against)> = Vec::new();
    for c in answers
        .iter()
        .flat_map(|(_, a)| a.iter().flat_map(|l| &l.checkouts))
    {
        judged.push((c.clone(), against(c, tips.as_ref().ok(), &top)));
    }
    let judge = |c: &Checkout| {
        judged
            .iter()
            .find(|(of, _)| of == c)
            .map_or(Against::Unknown, |(_, a)| a.clone())
    };
    Ok(if as_json {
        to_json(&project, &answers, &tips, &judge).to_string()
    } else {
        render(&project, &answers, &tips, &judge)
    })
}

/// `fleet project status`: exit code 0 once it has answered, whatever the answer is.
pub fn status_cmd(dir: Option<PathBuf>, as_json: bool) -> i32 {
    print(status(dir, as_json))
}

/// The hidden half: what this machine has, as JSON for the one that asks.
pub fn local_cmd(project: &str, also: Option<&str>) -> i32 {
    print(home().and_then(|home| {
        let local = read_local(Path::new(&home), project, also)?;
        serde_json::to_string(&local).map_err(|e| e.to_string())
    }))
}

fn print(said: Result<String, String>) -> i32 {
    match said {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) if e.starts_with("fleet") => crate::fleet_cmd::fail(&e),
        Err(e) => crate::fleet_cmd::fail(&format!("fleet project status: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    const URL: &str = "https://github.com/o/r.git";
    const KEY: &str = "github.com/o/r";

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(dir: &Path, name: &str) -> String {
        fs::write(dir.join(name), name).unwrap();
        run(dir, &["add", "."]);
        run(dir, &["commit", "-qm", name]);
        run(dir, &["rev-parse", "HEAD"])
    }

    fn repo(dir: &Path, url: Option<&str>) {
        fs::create_dir_all(dir).unwrap();
        run(dir, &["init", "-q", "-b", "main"]);
        if let Some(url) = url {
            run(dir, &["remote", "add", "origin", url]);
        }
    }

    fn at(head: &str, seen: Option<(&str, u64, u64)>) -> Checkout {
        Checkout {
            dir: "~/a/r".into(),
            branch: Some("main".into()),
            head: head.into(),
            seen: seen.map(|(commit, ahead, behind)| Seen {
                commit: commit.into(),
                ahead,
                behind,
            }),
            ..Checkout::default()
        }
    }

    fn one(c: Checkout) -> Local {
        Local {
            checkouts: vec![c],
            ..Local::default()
        }
    }

    fn differs(ahead: u64, behind: u64) -> Against {
        Against::Differs {
            ahead: Some(ahead),
            behind: Some(behind),
        }
    }

    #[test]
    fn a_machine_tells_its_checkouts_by_the_remote_and_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let r = h.join("a/another-name");
        repo(&r, Some("git@github.com:o/r.git"));
        let first = commit(&r, "one");
        run(&r, &["update-ref", "refs/remotes/origin/main", &first]);
        let head = commit(&r, "two");
        fs::write(r.join("one"), "changed").unwrap();
        fs::write(r.join("new"), "new").unwrap();
        run(&r, &["worktree", "add", "-q", "-b", "side", "../side"]);
        repo(&h.join("a/other"), Some("https://github.com/o/other"));
        repo(&h.join("b/none"), None);
        fs::create_dir_all(h.join("c/broken/.git")).unwrap();
        let hidden = h.join(".tool");
        repo(&hidden, Some(URL));
        commit(&hidden, "x");

        let index = fs::read(r.join(".git/index")).unwrap();
        let local = read_local(h, KEY, Some("~/.tool")).unwrap();
        assert_eq!(fs::read(r.join(".git/index")).unwrap(), index);
        assert_eq!(local.worktrees, 1);
        assert_eq!(local.unreadable, ["~/c/broken"]);
        let dirs: Vec<_> = local.checkouts.iter().map(|c| c.dir.as_str()).collect();
        assert_eq!(dirs, ["~/.tool", "~/a/another-name"]);
        let c = &local.checkouts[1];
        assert_eq!((c.changed, c.untracked), (1, 1));
        assert_eq!(c.branch.as_deref(), Some("main"));
        assert_eq!(c.head, head);
        let seen = c.seen.as_ref().unwrap();
        assert_eq!(
            (seen.commit.as_str(), seen.ahead, seen.behind),
            (&*first, 1, 0)
        );

        run(&r, &["checkout", "-q", "--detach"]);
        let local = read_local(h, KEY, None).unwrap();
        assert_eq!(local.checkouts.len(), 1);
        assert_eq!(local.checkouts[0].branch, None);
    }

    #[test]
    fn a_checkout_is_counted_against_github_or_said_to_be_uncounted() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path();
        repo(here, Some(URL));
        let one = commit(here, "one");
        let two = commit(here, "two");
        let tip = commit(here, "three");
        let tips = Tips::from([("main".to_owned(), tip.clone())]);
        let judge = |c: &Checkout| against(c, Some(&tips), here);
        let gone = "1".repeat(40);

        assert_eq!(judge(&at(&tip, None)), Against::Same);
        assert_eq!(judge(&at(&one, None)), differs(0, 2));
        // a commit only that machine has: its own count, and what GitHub went on by since
        assert_eq!(judge(&at(&gone, Some((&tip, 2, 0)))), differs(2, 0));
        // counted from an older fetch: it may hold what GitHub went on by, so no number
        assert_eq!(judge(&at(&gone, Some((&two, 1, 1)))), Against::Unpushed);
        assert_eq!(judge(&at(&gone, None)), Against::Unpushed);
        let untold = Against::Differs {
            ahead: None,
            behind: None,
        };
        // GitHub's commit is not here either
        let newer = Tips::from([("main".to_owned(), "2".repeat(40))]);
        assert_eq!(against(&at(&one, None), Some(&newer), here), untold);
        // a history cut short counts wrong
        fs::write(here.join(".git/shallow"), format!("{two}\n")).unwrap();
        assert_eq!(judge(&at(&one, None)), untold);
        assert_eq!(judge(&at(&gone, None)), untold);

        let mut c = at(&tip, None);
        assert_eq!(against(&c, None, here), Against::Unknown);
        c.branch = Some("side".into());
        assert_eq!(judge(&c), Against::NotThere);
        c.branch = None;
        assert_eq!(judge(&c), Against::NoBranch);
    }

    #[test]
    fn only_whole_answers_that_are_all_githubs_commit_are_in_sync() {
        let judge = |c: &Checkout| match c.head.as_str() {
            "tip" => Against::Same,
            _ => differs(0, 3),
        };
        let sync = |answers: &[Result<Local, String>]| {
            let answers: Vec<Answer> = answers.iter().map(|a| ("h".into(), a.clone())).collect();
            in_sync(&answers, &judge)
        };
        let good = || Ok(one(at("tip", None)));
        assert!(sync(&[good(), good(), Ok(Local::default())]));
        assert!(!sync(&[Ok(Local::default())]));
        assert!(!sync(&[]));
        assert!(!sync(&[good(), Err("連不到".into())]));
        assert!(!sync(&[good(), Ok(one(at("old", None)))]));
        let mut c = at("tip", None);
        c.untracked = 1;
        assert!(sync(&[Ok(one(c.clone()))]));
        c.changed = 1;
        assert!(!sync(&[Ok(one(c))]));
        let mut l = one(at("tip", None));
        l.unreadable.push("~/a/x".into());
        assert!(!sync(&[Ok(l)]));
    }

    #[test]
    fn the_table_names_every_machine_and_says_what_is_unknown() {
        let mut busy = one(at("0123456789ab", None));
        busy.checkouts[0].changed = 2;
        busy.worktrees = 3;
        let answers: Vec<Answer> = vec![
            ("one".into(), Ok(busy)),
            ("two".into(), Err("連不到".into())),
            ("three".into(), Ok(Local::default())),
        ];
        let judge = |_: &Checkout| differs(1, 2);
        let text = render(KEY, &answers, &Ok(Tips::new()), &judge);
        assert_eq!(
            text,
            "專案：github.com/o/r\n\
             主機  分支  提交      和 GitHub       未提交  目錄\n\
             one   main  01234567  未推 1、落後 2  修改 2  ~/a/r\n\
             two   -     -         不明：連不到    -       -\n\
             沒有這個專案：three\n\
             one 另有 3 個 worktree，沒有列\n\
             結論：有不明的，不能說一致"
        );
        let v = to_json(KEY, &answers, &Err("x".into()), &judge);
        assert_eq!(v["in_sync"], false);
        assert_eq!(v["github_error"], "x");
        assert_eq!(v["hosts"][0]["checkouts"][0]["github"]["behind"], 2);
        assert_eq!(v["hosts"][1]["state"], "unknown");
        assert_eq!(v["hosts"][2]["state"], "absent");
    }

    #[test]
    fn an_exit_code_says_why_a_machine_is_unknown() {
        let sh =
            |script: &str| read_answer(run_bounded("sh", &["-c", script], Duration::from_secs(10)));
        let said = serde_json::to_string(&one(at("tip", None))).unwrap();
        assert_eq!(sh(&format!("echo '{said}'")).unwrap(), one(at("tip", None)));
        for (script, why) in [
            ("exit 2", "太舊"),
            ("exit 78", "主機名"),
            ("exit 127", "沒有 claudecat"),
            ("exit 255", "連不到"),
            ("exit 1", "失敗"),
            ("echo hello", "讀不懂"),
        ] {
            assert!(sh(script).unwrap_err().contains(why), "{script}");
        }
    }
}
