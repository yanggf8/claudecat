//! `fleet project account` (#65): which GitHub account a repository is used with.
//!
//! One machine has repositories of several GitHub accounts, while `gh` has one active account
//! that every session shares. The account of an owner or of one repository is registered once
//! for the fleet (`claudecat_github_accounts`), and a checkout is connected to it in its own
//! git settings: git then asks `gh auth token --user ACCOUNT`, whichever account is active.
//! claudecat reads and prints no token, switches no account, and leaves the settings of the
//! user and of the system alone.

use crate::fleet_cmd::{home, with_store};
use crate::fleet_nicks::{display_width, pad};
use crate::fleet_project::normalize_remote;
use crate::fleet_sessions::{cell, expand, printable, quote, rows_of, HostRow};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use crate::fleet_tmux::{run_bounded, run_bounded_capped, BoundedOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const CREATE_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_github_accounts (scope TEXT PRIMARY KEY, account TEXT NOT NULL, registered_by TEXT NOT NULL, updated_at INTEGER NOT NULL)";
const SELECT_SQL: &str = "SELECT scope, account FROM claudecat_github_accounts ORDER BY scope";
const UPSERT_SQL: &str = "INSERT INTO claudecat_github_accounts (scope, account, registered_by, updated_at) VALUES (?, ?, ?, ?) ON CONFLICT(scope) DO UPDATE SET account = excluded.account, registered_by = excluded.registered_by, updated_at = excluded.updated_at";
const DELETE_SQL: &str = "DELETE FROM claudecat_github_accounts WHERE scope = ?";

const GITHUB: &str = "github.com/";
/// The setting of a checkout that says who logs git in to GitHub.
const HELPER_KEY: &str = "credential.https://github.com.helper";

const GIT_BUDGET: Duration = Duration::from_secs(10);
/// One question to GitHub.
const REMOTE_BUDGET: Duration = Duration::from_secs(20);
/// One machine's whole answer: every checkout is asked for, `AT_ONCE` at a time.
const HOST_BUDGET: Duration = Duration::from_secs(150);
const AT_ONCE: usize = 8;
/// After this no further checkout is begun, so that what was read is still told in time.
const READ_FOR: Duration = Duration::from_secs(100);
const LONG: usize = 1024 * 1024;

/// The registered accounts by scope: `github.com/owner`, or `github.com/owner/repo`.
type Accounts = BTreeMap<String, String>;

/// Who logs git in for a checkout, by its own settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", content = "account", rename_all = "kebab-case")]
enum Login {
    /// Nothing of its own: whichever account is active.
    Active,
    /// Connected here, to this account.
    Account(String),
    /// A `gh` directory of its own (`~/.config/gh-ACCOUNT`), set by hand.
    Directory(String),
    /// Something else.
    Other,
    /// The remote goes by SSH: no account of `gh` is asked.
    Ssh,
}

/// One checkout of a GitHub repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Repo {
    dir: String,
    project: String,
    login: Login,
    /// Whether GitHub answered for its `origin` just now. A public one answers anybody.
    readable: bool,
    /// The account git really logs in with, where one is connected.
    used: Option<String>,
}

/// An account `gh` knows on a machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    name: String,
    /// Whether GitHub took its login just now; `None`: that could not be told.
    works: Option<bool>,
    active: bool,
}

/// What one machine has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Local {
    /// `None`: `gh` is not there or did not tell.
    accounts: Option<Vec<Known>>,
    repos: Vec<Repo>,
    unreadable: Vec<String>,
}

/// A checkout against the account registered for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Verdict {
    Ok,
    Unregistered,
    Ssh,
    /// It goes by the active account.
    NotConnected,
    /// Connected to another account.
    Elsewhere,
    /// Logged in some way of its own.
    Other,
    /// The account has no working login on the machine.
    NoLogin,
    /// Whether it has one could not be told.
    LoginUnknown,
    /// Connected, and still git logs in some other way.
    Overruled,
    /// All is as it should be, and still GitHub did not answer.
    Unreadable,
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The account registered for `project`: its own before its owner's.
fn account_for<'a>(accounts: &'a Accounts, project: &str) -> Option<&'a str> {
    let project = project.to_lowercase();
    let owner = project.rsplit_once('/')?.0;
    let found = accounts.get(&project).or_else(|| accounts.get(owner));
    found.map(String::as_str)
}

/// Whether `account` has a working login; `None` where that could not be told.
fn has_login(known: Option<&[Known]>, account: &str) -> Option<bool> {
    known?
        .iter()
        .find(|k| same(&k.name, account))
        .map_or(Some(false), |k| k.works)
}

fn judge(repo: &Repo, want: Option<&str>, known: Option<&[Known]>) -> Verdict {
    let Some(want) = want else {
        return Verdict::Unregistered;
    };
    match &repo.login {
        Login::Ssh if repo.readable => Verdict::Ssh,
        Login::Ssh => Verdict::Unreadable,
        Login::Active if has_login(known, want) == Some(false) => Verdict::NoLogin,
        Login::Active => Verdict::NotConnected,
        Login::Other => Verdict::Other,
        Login::Account(a) | Login::Directory(a) if !same(a, want) => Verdict::Elsewhere,
        Login::Account(_) => match has_login(known, want) {
            Some(false) => Verdict::NoLogin,
            None => Verdict::LoginUnknown,
            Some(true) if !repo.used.as_deref().is_some_and(|u| same(u, want)) => {
                Verdict::Overruled
            }
            Some(true) if !repo.readable => Verdict::Unreadable,
            Some(true) => Verdict::Ok,
        },
        // whose login the directory has, not what it is called
        Login::Directory(_) if !repo.used.as_deref().is_some_and(|u| same(u, want)) => {
            Verdict::Overruled
        }
        Login::Directory(_) if !repo.readable => Verdict::Unreadable,
        Login::Directory(_) => Verdict::Ok,
    }
}

/// A GitHub account: letters, digits and `-`, so it stands in a shell line as it is.
pub fn parse_account(given: &str) -> Result<String, String> {
    let fits = (1..=39).contains(&given.len())
        && !given.starts_with('-')
        && given
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    fits.then(|| given.to_owned())
        .ok_or_else(|| "not a GitHub account name".to_owned())
}

/// `OWNER`, `OWNER/REPO` or an address of a repository, as the scope it is kept under.
pub fn parse_scope(given: &str) -> Result<String, String> {
    let address = given.contains("://") || given.contains('@');
    let whole = if address {
        normalize_remote(given)
    } else {
        let name = given.strip_prefix(GITHUB).unwrap_or(given);
        Some(format!("{GITHUB}{name}"))
    };
    let scope = whole.map(|s| s.to_lowercase()).unwrap_or_default();
    let names: Vec<&str> = scope
        .strip_prefix(GITHUB)
        .map(|s| s.split('/').collect())
        .unwrap_or_default();
    let fits = (1..=2).contains(&names.len())
        && names.iter().all(|n| {
            !n.is_empty()
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        });
    fits.then_some(scope)
        .ok_or_else(|| "expected OWNER, OWNER/REPO or a github.com address".to_owned())
}

fn stmt(sql: &str, args: &[Value]) -> Value {
    json!({"type": "execute", "stmt": {"sql": sql, "args": args}})
}

fn read_accounts<H: Http>(store: &Store<'_, H>) -> Result<Accounts, String> {
    let results = store.pipeline(vec![execute(CREATE_SQL), execute(SELECT_SQL)])?;
    rows_of(&results[1])
        .iter()
        .map(|row| {
            let text = |i| cell(row, i).text().map(str::to_owned);
            text(0)
                .zip(text(1))
                .ok_or_else(|| "cannot read a registered account".to_owned())
        })
        .collect()
}

fn write_account<H: Http>(
    store: &Store<'_, H>,
    scope: &str,
    account: Option<&str>,
    by: &str,
) -> Result<Option<String>, String> {
    let old = read_accounts(store)?.remove(scope);
    let now = i64::try_from(crate::gate::unix_now()).unwrap_or(i64::MAX);
    let write = match account {
        Some(account) => stmt(
            UPSERT_SQL,
            &[
                text_arg(scope),
                text_arg(account),
                text_arg(by),
                int_arg(now),
            ],
        ),
        None => stmt(DELETE_SQL, &[text_arg(scope)]),
    };
    store.pipeline(vec![write])?;
    Ok(old)
}

fn git(dir: &Path, args: &[&str]) -> Result<(Option<i32>, String), String> {
    let mut all = vec!["-C", dir.to_str().ok_or("the path is not UTF-8")?];
    all.extend(args);
    match run_bounded("git", &all, GIT_BUDGET) {
        BoundedOutcome::Ran(status, out) => Ok((status.code(), out.trim_end().to_owned())),
        BoundedOutcome::NotFound => Err("git is not there".to_owned()),
        BoundedOutcome::Failed => Err("git did not end in time".to_owned()),
    }
}

/// `gh` of this machine: a command that comes over ssh has a short `PATH`.
fn gh() -> Option<PathBuf> {
    let path = std::env::var_os("PATH");
    crate::gate::find_executable_on_path("gh", path.as_deref()).or_else(|| {
        ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    })
}

fn known_accounts(gh: &Path) -> Option<Vec<Known>> {
    // the logins `helper` will find, not those of the session that asks
    let mut args = USUAL_LOGINS.to_vec();
    args.extend([gh.to_str()?, "auth", "status", "--json", "hosts"]);
    let BoundedOutcome::Ran(_, out) = run_bounded_capped("env", &args, REMOTE_BUDGET, LONG) else {
        return None;
    };
    let told: Value = serde_json::from_str(out.trim()).ok()?;
    let hosts = told["hosts"].as_object()?;
    // no account at all: `gh` leaves the host out
    let Some(accounts) = hosts.get("github.com") else {
        return Some(Vec::new());
    };
    accounts
        .as_array()?
        .iter()
        .map(|a| {
            Some(Known {
                name: a["login"].as_str()?.to_owned(),
                works: match a["state"].as_str() {
                    Some("success") => Some(true),
                    // GitHub refused it; any other error says nothing about the login
                    Some("error") if a["error"].as_str().is_some_and(|e| e.contains("401")) => {
                        Some(false)
                    }
                    _ => None,
                },
                active: a["active"] == true,
            })
        })
        .collect()
}

/// For `env`: `gh` goes by the logins it keeps in the usual place, whatever the caller has set.
const USUAL_LOGINS: [&str; 6] = [
    "-u",
    "GH_CONFIG_DIR",
    "-u",
    "GH_TOKEN",
    "-u",
    "GITHUB_TOKEN",
];

/// The words git runs to log in as `account`. `gh auth token --user` reads the login `gh` keeps
/// for it: the active account is not asked. Without one git is told to stop, or it would go on
/// to another way of logging in.
fn helper(gh: &str, account: &str) -> String {
    let gh = quote(gh);
    let usual = USUAL_LOGINS.join(" ");
    format!(
        "!f() {{ test \"$1\" = get || return 0; t=$(env {usual} {gh} auth token --hostname github.com --user {account}) && test -n \"$t\" || {{ echo quit=1; return 0; }}; printf 'username=%s\\npassword=%s\\n' {account} \"$t\"; }}; f"
    )
}

/// The account of a helper that is, to the letter, one `helper` writes.
fn account_of(line: &str) -> Option<String> {
    let account = named_after(line, " --user ")?;
    let before = format!("{} '", USUAL_LOGINS.join(" "));
    let gh = line
        .split_once(&before)?
        .1
        .split_once("' auth token --hostname ")?
        .0;
    // one path, not words that put more between
    let path = gh.starts_with('/') && !gh.contains('\'');
    (path && helper(gh, &account) == line).then_some(account)
}

/// The name that follows `mark` in a helper.
fn named_after(helper: &str, mark: &str) -> Option<String> {
    let rest = &helper[helper.find(mark)? + mark.len()..];
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Who logs in, by the helpers a checkout sets of its own, in order. An empty one takes away
/// those before it, the user's and the system's too; without it theirs are asked first.
fn login_of(helpers: &[&str]) -> Login {
    if helpers.is_empty() {
        return Login::Active;
    }
    if let ["", only] = helpers {
        if let Some(account) = account_of(only) {
            return Login::Account(account);
        }
    }
    let Some(reset) = helpers.iter().rposition(|h| h.is_empty()) else {
        return Login::Other;
    };
    let [only] = helpers[reset + 1..] else {
        return Login::Other;
    };
    if only.contains("GH_CONFIG_DIR=") && only.contains("auth git-credential") {
        named_after(only, "/.config/gh-").map_or(Login::Other, Login::Directory)
    } else {
        Login::Other
    }
}

/// The parts of a `-z` answer of git; one that was cut off is an error.
fn parts(out: &str) -> Result<Vec<String>, String> {
    if out.is_empty() {
        return Ok(Vec::new());
    }
    let whole = out.strip_suffix('\0').ok_or("git's answer was cut off")?;
    Ok(whole.split('\0').map(str::to_owned).collect())
}

/// Who logs in by the checkout's own settings.
fn own_login(at: &Path) -> Result<Login, String> {
    let helpers = match git(at, &["config", "--local", "-z", "--get-all", HELPER_KEY])? {
        (Some(0), out) => parts(&out)?,
        (Some(1), _) => Vec::new(),
        _ => return Err("git cannot read its settings".to_owned()),
    };
    // names only: a value may hold a secret. Those a file it includes sets are its own as well.
    let args = [
        "config",
        "--show-scope",
        "--name-only",
        "-z",
        "--get-regexp",
        r"^credential\.",
    ];
    let all = match git(at, &args)? {
        (Some(0), out) => parts(&out)?,
        (Some(1), _) => Vec::new(),
        _ => return Err("git cannot read its settings".to_owned()),
    };
    let own: Vec<&String> = all
        .chunks(2)
        .filter(|c| c[0] == "local" || c[0] == "worktree")
        .filter_map(|c| c.get(1))
        .collect();
    if own.len() != helpers.len() || own.iter().any(|name| *name != HELPER_KEY) {
        return Ok(Login::Other);
    }
    Ok(login_of(
        &helpers.iter().map(String::as_str).collect::<Vec<_>>(),
    ))
}

/// The account git logs in with for `project`. The password goes to `sed`, which drops it.
fn used_account(at: &Path, project: &str) -> Option<String> {
    let ask = r#"printf 'url=https://%s\n\n' "$2" | git -C "$1" credential fill 2>/dev/null | sed -n 's/^username=//p'"#;
    let args = [
        "GIT_TERMINAL_PROMPT=0",
        "GIT_ASKPASS=false",
        "/bin/sh",
        "-c",
        ask,
        "sh",
        at.to_str()?,
        project,
    ];
    match run_bounded("env", &args, GIT_BUDGET) {
        BoundedOutcome::Ran(_, out) => Some(out.trim().to_owned()).filter(|a| !a.is_empty()),
        _ => None,
    }
}

/// Stands in for the checkout's helpers while it is only looked at: it asks them, and does not
/// pass on that a login was good or bad, which a keychain would store or erase.
const ASK_ONLY: &str = "credential.https://github.com.helper=!f() { test \"$1\" = get || return 0; env -u GIT_CONFIG_PARAMETERS git credential fill || echo quit=1; }; f";

/// Whether GitHub answers for `origin`. No prompt: nobody may be there.
fn readable(at: &Path) -> bool {
    let Some(dir) = at.to_str() else {
        return false;
    };
    let args = [
        "GIT_TERMINAL_PROMPT=0",
        "GIT_ASKPASS=false",
        "GIT_SSH_COMMAND=ssh -o BatchMode=yes",
        "git",
        "-C",
        dir,
        "-c",
        "credential.https://github.com.helper=",
        "-c",
        ASK_ONLY,
        "ls-remote",
        "--quiet",
        "origin",
        "HEAD",
    ];
    matches!(run_bounded("env", &args, REMOTE_BUDGET), BoundedOutcome::Ran(s, _) if s.success())
}

/// The project of the checkout at `at` and who logs in for it; `Ok(None)` where its `origin` is
/// not on GitHub.
fn origin(at: &Path) -> Result<Option<(String, Login)>, String> {
    let (Some(0), url) = git(at, &["remote", "get-url", "origin"])? else {
        return Ok(None);
    };
    let Some(project) = normalize_remote(&url).filter(|p| p.starts_with(GITHUB)) else {
        return Ok(None);
    };
    // an address may carry more than the name, and that is not to be shown
    if parse_scope(&project).is_err() || project.matches('/').count() != 2 {
        return Err("not the address of a repository".to_owned());
    }
    let login = match url.split_once("://") {
        None => Login::Ssh,
        Some((scheme, _)) if same(scheme, "ssh") => Login::Ssh,
        Some((scheme, _)) if !same(scheme, "https") => {
            return Err("neither https nor ssh".to_owned());
        }
        // one with a login in it goes by that login
        Some((_, rest)) if rest.contains('@') => Login::Other,
        Some(_) => own_login(at)?,
    };
    Ok(Some((project, login)))
}

/// The checkout at `dir`; `Ok(None)` where its `origin` is not on GitHub.
fn read_repo(at: &Path, dir: &str) -> Result<Option<Repo>, String> {
    // where its own repository cannot be read, git goes by one further up
    if git(at, &["rev-parse", "--show-prefix"])? != (Some(0), String::new()) {
        return Err("git cannot read it".to_owned());
    }
    let Some((project, login)) = origin(at)? else {
        return Ok(None);
    };
    let used = match &login {
        Login::Account(_) | Login::Directory(_) => used_account(at, &project),
        _ => None,
    };
    Ok(Some(Repo {
        dir: dir.to_owned(),
        project,
        login,
        readable: readable(at),
        used,
    }))
}

/// `dir` as `~/…` where it is under the home.
fn short(dir: &str, home: &str) -> String {
    match Path::new(&expand(dir, home)).strip_prefix(home) {
        Ok(under) => format!("~/{}", under.display()),
        Err(_) => dir.to_owned(),
    }
}

/// The directories of the fleet's sessions: a session's checkout may be in none of the places
/// `fleet push` looks (`~/.claude-code-router`). Each machine takes those it has.
fn session_dirs<H: Http>(store: &Store<'_, H>) -> Result<Vec<String>, String> {
    let results = store.pipeline(vec![execute(crate::fleet_sessions::LIST_SESSIONS_SQL)])?;
    let dirs: BTreeSet<String> = rows_of(&results[0])
        .iter()
        .filter_map(|row| cell(row, 3).text().map(str::to_owned))
        .collect();
    Ok(dirs.into_iter().collect())
}

/// This machine's checkouts: `only`, or all in the places `fleet push` looks and at `also`.
fn read_local(home: &str, only: Option<&str>, also: &[String]) -> Result<Local, String> {
    let dirs: BTreeSet<String> = match only {
        Some(dir) => BTreeSet::from([dir.to_owned()]),
        None => crate::fleet::scan_checkouts(Path::new(home))
            .ok_or("the workspace directories cannot be read")?
            .into_iter()
            .chain(also.iter().map(|dir| short(dir, home)))
            // a further working tree has the settings of the checkout it is of
            .filter(|d| Path::new(&expand(d, home)).join(".git").is_dir())
            .collect(),
    };
    let begun = std::time::Instant::now();
    let left = Mutex::new(dirs.iter());
    let found = Mutex::new((Vec::new(), Vec::new()));
    let accounts = std::thread::scope(|scope| {
        for _ in 0..AT_ONCE.min(dirs.len()) {
            scope.spawn(|| loop {
                let Some(dir) = left.lock().unwrap().next() else {
                    return;
                };
                let read = if begun.elapsed() < READ_FOR {
                    read_repo(Path::new(&expand(dir, home)), dir)
                } else {
                    Err("no time left".to_owned())
                };
                let mut found = found.lock().unwrap();
                match read {
                    Ok(Some(repo)) => found.0.push(repo),
                    Ok(None) => {}
                    Err(_) => found.1.push(dir.clone()),
                }
            });
        }
        gh().and_then(|gh| known_accounts(&gh))
    });
    let (mut repos, mut unreadable) = found.into_inner().unwrap();
    repos.sort_by(|a, b| a.dir.cmp(&b.dir));
    unreadable.sort();
    Ok(Local {
        accounts,
        repos,
        unreadable,
    })
}

fn ask_ssh(row: &HostRow, also: &[String]) -> Result<Local, String> {
    let mut script =
        "exec \"$HOME/.cargo/bin/claudecat\" fleet project account status --local".to_owned();
    for dir in also {
        script.push_str(&format!(" --also {}", quote(dir)));
    }
    let argv = crate::fleet_ops::command(row, false, &script)?;
    let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    match run_bounded_capped(&argv[0], &args, HOST_BUDGET, LONG) {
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

/// GitHub keeps ten logins of one account through `gh`, on all machines together; one more takes
/// an old one away, and the machine that had it is logged out.
const LOGIN_LIMIT: &str = "登入前先看：同一帳號經 gh 最多 10 份登入，所有機器合計；超過時 GitHub 會撤掉舊的一份，那台就登出";

/// What the supervisor runs where `account` has no login. A login makes its account the active
/// one, so the one that was is made active again.
fn login_line(account: &str, known: Option<&[Known]>) -> String {
    let login = "gh auth login --hostname github.com --git-protocol https --web";
    let active = known
        .into_iter()
        .flatten()
        .find(|k| k.active && !same(&k.name, account));
    match active {
        Some(k) => format!(
            "{login} && gh auth switch --hostname github.com --user {}",
            quote(&k.name)
        ),
        None => login.to_owned(),
    }
}

fn verdict_text(repo: &Repo, verdict: &Verdict, want: Option<&str>) -> String {
    let want = want.unwrap_or("-");
    let to = match &repo.login {
        Login::Account(a) | Login::Directory(a) => printable(a),
        _ => String::new(),
    };
    match verdict {
        Verdict::Ok => "接好了".to_owned(),
        Verdict::Unregistered if repo.readable => "沒登記帳號，現在讀得到".to_owned(),
        Verdict::Unregistered => "沒登記帳號，現在讀不到".to_owned(),
        Verdict::Ssh => "用 SSH，不經過 gh 帳號".to_owned(),
        Verdict::NotConnected if repo.readable => "沒接上，跟著啟用帳號走（現在讀得到）".to_owned(),
        Verdict::NotConnected => "沒接上，跟著啟用帳號走（現在讀不到）".to_owned(),
        Verdict::Elsewhere => format!("接到 {to}，該用 {want}"),
        Verdict::Other => "有別的登入設定，不是這個工具接的".to_owned(),
        Verdict::NoLogin => format!("{want} 在這台沒有可用的登入"),
        Verdict::LoginUnknown => format!("接到 {want}，但這台的登入狀態查不到"),
        Verdict::Overruled => format!("接到 {want}，但 git 實際沒有用它登入"),
        Verdict::Unreadable if repo.login == Login::Ssh => {
            "用 SSH，現在讀不到（金鑰、權限或連線）".to_owned()
        }
        Verdict::Unreadable => format!("接好了，但用 {want} 讀不到（沒有權限或連線失敗）"),
    }
}

type Answer = (String, Result<Local, String>);

fn table(rows: &[[String; 5]]) -> Vec<String> {
    let widths: Vec<usize> = (0..5)
        .map(|i| {
            let wide = rows.iter().map(|r| display_width(&r[i]));
            wide.max().unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let cells: Vec<String> = row.iter().zip(&widths).map(|(c, w)| pad(c, *w)).collect();
            cells.join("  ").trim_end().to_owned()
        })
        .collect()
}

fn render(accounts: &Accounts, answers: &[Answer], all: bool) -> String {
    let mut rows = vec![["主機", "目錄", "repo", "該用", "狀態"].map(String::from)];
    let (mut fine, mut notes) = (0, Vec::new());
    let mut missing = BTreeSet::new();
    for (host, answer) in answers {
        let host = printable(host);
        let local = match answer {
            Ok(local) => local,
            Err(why) => {
                notes.push(format!("{host} 不明：{}", printable(why)));
                continue;
            }
        };
        let known = local.accounts.as_deref();
        if known.is_none() {
            notes.push(format!("{host} 的 gh 帳號讀不到"));
        }
        if !local.unreadable.is_empty() {
            let dirs = printable(&local.unreadable.join("、"));
            notes.push(format!("{host} 有讀不到的目錄：{dirs}"));
        }
        for repo in &local.repos {
            let want = account_for(accounts, &repo.project);
            let verdict = judge(repo, want, known);
            if verdict == Verdict::NoLogin {
                missing.insert((host.clone(), login_line(want.unwrap_or_default(), known)));
            }
            if matches!(verdict, Verdict::Ok | Verdict::Ssh) {
                fine += 1;
                if !all {
                    continue;
                }
            }
            rows.push([
                host.clone(),
                printable(&repo.dir),
                printable(repo.project.strip_prefix(GITHUB).unwrap_or(&repo.project)),
                want.unwrap_or("-").to_owned(),
                verdict_text(repo, &verdict, want),
            ]);
        }
    }
    let mut lines = Vec::new();
    if rows.len() > 1 {
        lines.extend(table(&rows));
    }
    if fine > 0 && !all {
        lines.push(format!("另有 {fine} 個沒有問題，加 --all 列出"));
    }
    let warn = !missing.is_empty();
    lines.extend(
        missing
            .into_iter()
            .map(|(host, line)| format!("{host} 缺登入，請監督在那台執行：{line}")),
    );
    if warn {
        lines.push(LOGIN_LIMIT.to_owned());
    }
    lines.extend(notes);
    if lines.is_empty() {
        lines.push("沒有 GitHub 的 repo".to_owned());
    }
    lines.join("\n")
}

fn to_json(accounts: &Accounts, answers: &[Answer]) -> Value {
    let hosts: Vec<Value> = answers
        .iter()
        .map(|(host, answer)| match answer {
            Err(why) => json!({"host": host, "error": why}),
            Ok(local) => {
                let repos: Vec<Value> = local
                    .repos
                    .iter()
                    .map(|r| {
                        let want = account_for(accounts, &r.project);
                        json!({"dir": r.dir, "project": r.project, "account": want,
                            "login": r.login, "readable": r.readable,
                            "state": judge(r, want, local.accounts.as_deref())})
                    })
                    .collect();
                json!({"host": host, "gh_accounts": local.accounts, "repos": repos,
                    "unreadable": local.unreadable})
            }
        })
        .collect();
    json!({"accounts": accounts, "hosts": hosts})
}

fn status(as_json: bool, all: bool) -> Result<String, String> {
    let home = home()?;
    let me = crate::host::resolve_host().ok_or("cannot tell this machine's host name")?;
    let (accounts, hosts, also) = with_store("project account", |s| {
        let hosts = s.list_hosts_read_only()?;
        Ok((read_accounts(s)?, hosts, session_dirs(s)?))
    })?;
    let mut answers: Vec<Answer> = std::thread::scope(|scope| {
        let asked: Vec<_> = hosts
            .iter()
            .filter(|h| h.host != me)
            .map(|h| {
                let run = scope.spawn(|| match h.row() {
                    Some(row) => ask_ssh(&row, &also),
                    None => Err("主機登記讀不出來".to_owned()),
                });
                (h.host.clone(), run)
            })
            .collect();
        let mut answers = vec![(me.clone(), read_local(&home, None, &also))];
        answers.extend(asked.into_iter().map(|(host, run)| {
            let answer = run.join();
            (host, answer.unwrap_or_else(|_| Err("讀取中斷".to_owned())))
        }));
        answers
    });
    answers.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(if as_json {
        to_json(&accounts, &answers).to_string()
    } else {
        render(&accounts, &answers, all)
    })
}

/// Put `new` in the place of the settings file at `config`, the way git does it: git waits for
/// nobody else's `config.lock`, and the file is changed whole or not at all. Nothing is written
/// where it no longer holds `old`. What was put there is given back.
fn swap(
    config: &Path,
    old: &[u8],
    new: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let lock = config.with_extension("lock");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .map_err(|_| "git 設定正被別的程式使用，或寫不進去")?;
    let done = (|| {
        let now = std::fs::read(config).map_err(|_| "git 設定讀不到")?;
        if now != old {
            return Err("git 設定剛被別的程式改過".to_owned());
        }
        file.write_all(old).map_err(|_| "git 設定寫不進去")?;
        let mode = std::fs::metadata(config).map_err(|_| "git 設定讀不到")?;
        std::fs::set_permissions(&lock, mode.permissions()).map_err(|_| "git 設定寫不進去")?;
        new(&lock)?;
        let put = std::fs::read(&lock).map_err(|_| "git 設定讀不到")?;
        std::fs::rename(&lock, config).map_err(|_| "git 設定寫不進去")?;
        Ok(put)
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&lock);
    }
    done
}

/// Connect the checkout `repo` at `at` to `account`. Where git then does not log in with it, or GitHub
/// does not answer, the settings file is put back as it was.
fn connect_one(at: &Path, repo: &Repo, gh: &Path, account: &str) -> Result<(), String> {
    let gh = gh.to_str().ok_or("the path of gh is not UTF-8")?;
    let config = at
        .join(".git/config")
        .canonicalize()
        .map_err(|_| "git 設定讀不到")?;
    let before = std::fs::read(&config).map_err(|_| "git 設定讀不到")?;
    let after = swap(&config, &before, |file| {
        // it was looked at some time ago; from here on nobody else writes it
        let now = origin(at)?;
        if !now.is_some_and(|(project, login)| project == repo.project && login == repo.login) {
            return Err("這個 repo 的設定剛被改過，請再執行一次".to_owned());
        }
        let file = file.to_str().ok_or("the path is not UTF-8")?;
        let ours = helper(gh, account);
        for args in [
            ["--replace-all", HELPER_KEY, ""],
            ["--add", HELPER_KEY, &ours],
        ] {
            let mut all = vec!["config", "--file", file];
            all.extend(args);
            if git(at, &all)?.0 != Some(0) {
                return Err("git 設定寫不進去".to_owned());
            }
        }
        Ok(())
    })?;
    let why = if !used_account(at, &repo.project).is_some_and(|used| same(&used, account)) {
        format!("git 沒有用 {account} 登入")
    } else if !readable(at) {
        format!("用 {account} 讀不到這個 repo（沒有權限或連線失敗）")
    } else {
        return Ok(());
    };
    let back = swap(&config, &after, |file| {
        std::fs::write(file, &before).map_err(|_| "git 設定寫不進去".to_owned())
    });
    Err(match back {
        Ok(_) => format!("{why}，已還原"),
        Err(e) => format!("{why}，而且還原失敗：{e}"),
    })
}

fn connect(dir: Option<PathBuf>, apply: bool) -> Result<bool, String> {
    let home = home()?;
    let only = match dir {
        Some(dir) => {
            let at = dir
                .canonicalize()
                .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
            let (Some(0), top) = git(&at, &["rev-parse", "--show-toplevel"])? else {
                return Err("這個目錄不是 git 專案".to_owned());
            };
            if !Path::new(&top).join(".git").is_dir() {
                return Err("這是 worktree 或 submodule，請指定主目錄".to_owned());
            }
            Some(top)
        }
        None => None,
    };
    let (accounts, also) = with_store("project account", |s| {
        Ok((read_accounts(s)?, session_dirs(s)?))
    })?;
    let local = read_local(&home, only.as_deref(), &also)?;
    let known = local.accounts.as_deref();
    let gh = gh().ok_or("這台沒有 gh")?;
    let (mut fine, mut would, mut all_well) = (0, 0, local.unreadable.is_empty());
    let mut missing = BTreeSet::new();
    for repo in &local.repos {
        let want = account_for(&accounts, &repo.project);
        let verdict = judge(repo, want, known);
        let line = |said: &str| {
            println!(
                "{}（{}）：{said}",
                printable(&repo.dir),
                printable(&repo.project)
            );
        };
        let ours = !matches!(repo.login, Login::Directory(_));
        match (&verdict, want) {
            (Verdict::Ok | Verdict::Ssh, _) => fine += 1,
            (Verdict::NotConnected | Verdict::Elsewhere, Some(want)) if ours => {
                let login = has_login(known, want);
                if login != Some(true) {
                    all_well = false;
                    if login.is_none() {
                        line(&format!("{want} 在這台的登入狀態查不到，沒有接"));
                    } else {
                        missing.insert(login_line(want, known));
                        line(&format!("{want} 在這台沒有可用的登入，沒有接"));
                    }
                } else if apply {
                    let at = expand(&repo.dir, &home);
                    // `gh` finds a login only by the name as it keeps it
                    let name = known.into_iter().flatten().find(|k| same(&k.name, want));
                    let name = name.map_or(want, |k| &k.name);
                    match connect_one(Path::new(&at), repo, &gh, name) {
                        Ok(()) => line(&format!("接好了，用 {want}")),
                        Err(why) => {
                            all_well = false;
                            line(&format!("沒接成：{why}"));
                        }
                    }
                } else {
                    would += 1;
                    line(&format!("會接到 {want}"));
                }
            }
            _ => {
                if verdict == Verdict::NoLogin {
                    missing.insert(login_line(want.unwrap_or_default(), known));
                }
                all_well &= verdict == Verdict::Unregistered;
                line(&format!("{}，沒有動", verdict_text(repo, &verdict, want)));
            }
        }
    }
    for dir in &local.unreadable {
        println!("{}：讀不到", printable(dir));
    }
    for line in &missing {
        println!("缺登入，請監督在這台執行：{line}");
    }
    if !missing.is_empty() {
        println!("{LOGIN_LIMIT}");
    }
    if fine > 0 {
        println!("另有 {fine} 個本來就沒有問題");
    }
    if would > 0 {
        println!("只是預覽，加 --apply 才會寫");
    }
    Ok(all_well)
}

fn finish(result: Result<i32, String>) -> i32 {
    match result {
        Ok(code) => code,
        Err(e) if e.starts_with("fleet") => crate::fleet_cmd::fail(&e),
        Err(e) => crate::fleet_cmd::fail(&format!("fleet project account: {e}")),
    }
}

pub fn status_cmd(as_json: bool, all: bool) -> i32 {
    print(status(as_json, all))
}

/// The hidden half: what this machine has, as JSON for the one that asks.
pub fn local_cmd(also: &[String]) -> i32 {
    print(home().and_then(|home| {
        let local = read_local(&home, None, also)?;
        serde_json::to_string(&local).map_err(|e| e.to_string())
    }))
}

fn print(said: Result<String, String>) -> i32 {
    finish(said.map(|text| {
        println!("{text}");
        0
    }))
}

/// Exit code 0: every checkout with a registered account is connected, or would be.
pub fn connect_cmd(dir: Option<PathBuf>, apply: bool) -> i32 {
    finish(connect(dir, apply).map(|well| i32::from(!well)))
}

/// `account` for `scope`, or none any more.
pub fn register_cmd(scope: &str, account: Option<&str>) -> i32 {
    let by = crate::host::resolve_host().unwrap_or_else(|| "?".to_owned());
    let old = with_store("project account", |s| write_account(s, scope, account, &by));
    finish(old.map(|old| {
        let was = old.as_deref().map_or("沒有登記".to_owned(), printable);
        match account {
            Some(account) => println!("{scope}：{account}（原本 {was}）"),
            None => println!("{scope}：拿掉登記（原本 {was}）"),
        }
        0
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_test_turso::Sqlite;

    fn known(name: &str, works: bool, active: bool) -> Known {
        Known {
            name: name.to_owned(),
            works: Some(works),
            active,
        }
    }

    fn repo(login: Login, readable: bool) -> Repo {
        Repo {
            dir: "~/a/r".to_owned(),
            project: "github.com/O/r".to_owned(),
            used: match &login {
                Login::Account(a) | Login::Directory(a) => Some(a.clone()),
                _ => None,
            },
            login,
            readable,
        }
    }

    #[test]
    fn a_scope_is_an_owner_or_a_repository_on_github() {
        for (given, kept) in [
            ("Bob", "github.com/bob"),
            ("bob/My.Repo", "github.com/bob/my.repo"),
            ("github.com/bob", "github.com/bob"),
            ("https://github.com/bob/r.git", "github.com/bob/r"),
            ("git@github.com:bob/r.git", "github.com/bob/r"),
        ] {
            assert_eq!(parse_scope(given).as_deref(), Ok(kept), "{given}");
        }
        for bad in ["", "a/b/c", "a b", "https://gitlab.com/a/b", "a/", "/a"] {
            assert!(parse_scope(bad).is_err(), "{bad}");
        }
        assert!(parse_account("bob-2").is_ok());
        for bad in ["", "-x", "a b", "a;b", "$(x)", "a_b"] {
            assert!(parse_account(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_repository_goes_before_its_owner() {
        let db = Sqlite::new();
        let store = db.store();
        assert_eq!(
            write_account(&store, "github.com/o", Some("amy"), "h"),
            Ok(None)
        );
        write_account(&store, "github.com/o/r", Some("bob"), "h").unwrap();
        let accounts = read_accounts(&store).unwrap();
        assert_eq!(account_for(&accounts, "github.com/O/R"), Some("bob"));
        assert_eq!(account_for(&accounts, "github.com/o/other"), Some("amy"));
        assert_eq!(account_for(&accounts, "github.com/oo/r"), None);
        let was = write_account(&store, "github.com/o/r", Some("eve"), "h");
        assert_eq!(was, Ok(Some("bob".to_owned())));
        let was = write_account(&store, "github.com/o/r", None, "h");
        assert_eq!(was, Ok(Some("eve".to_owned())));
        let accounts = read_accounts(&store).unwrap();
        assert_eq!(account_for(&accounts, "github.com/o/r"), Some("amy"));
    }

    #[test]
    fn who_logs_in_is_told_by_the_checkouts_own_helpers() {
        let ours = helper("/usr/bin/gh", "amy-2");
        let alike = ours.replace("get ||", "get || log;");
        let wrapped = ours.replace("'/usr/bin/gh'", "'/usr/bin/env' A='b' '/usr/bin/gh'");
        let by_hand = "!GH_CONFIG_DIR=\"$HOME/.config/gh-bob\" gh auth git-credential";
        for (helpers, login) in [
            (vec![], Login::Active),
            (vec!["", &ours], Login::Account("amy-2".into())),
            (vec!["", by_hand], Login::Directory("bob".into())),
            // to be written over it has to be ours to the letter, and alone
            (vec!["x", "", &ours], Login::Other),
            (vec!["", &alike], Login::Other),
            (vec!["", &wrapped], Login::Other),
            // the user's are asked first, and answer for the active account
            (vec![&ours], Login::Other),
            (vec!["", &ours, by_hand], Login::Other),
            (vec!["", "store"], Login::Other),
            (vec![""], Login::Other),
        ] {
            assert_eq!(login_of(&helpers), login, "{helpers:?}");
        }
    }

    #[test]
    fn a_checkout_is_judged_by_its_registered_account() {
        let here = [known("amy", true, true), known("bob", false, false)];
        let judged = |login: Login, readable: bool, want: Option<&str>| {
            judge(&repo(login, readable), want, Some(&here))
        };
        let to = |a: &str| Login::Account(a.to_owned());
        let dir = |a: &str| Login::Directory(a.to_owned());
        assert_eq!(judged(to("amy"), true, None), Verdict::Unregistered);
        assert_eq!(judged(Login::Ssh, true, Some("amy")), Verdict::Ssh);
        assert_eq!(judged(Login::Ssh, false, Some("amy")), Verdict::Unreadable);
        // a login that could not be asked after is not a missing one
        let one = repo(to("amy"), true);
        assert_eq!(judge(&one, Some("amy"), None), Verdict::LoginUnknown);
        let mut late = here.clone();
        late[0].works = None;
        assert_eq!(judge(&one, Some("amy"), Some(&late)), Verdict::LoginUnknown);
        let own = Repo {
            used: Some("bob".to_owned()),
            ..repo(dir("amy"), true)
        };
        assert_eq!(judge(&own, Some("amy"), Some(&here)), Verdict::Overruled);
        assert_eq!(judged(Login::Active, true, Some("bob")), Verdict::NoLogin);
        let other = Repo { used: None, ..one };
        assert_eq!(judge(&other, Some("amy"), Some(&here)), Verdict::Overruled);
        assert_eq!(judged(to("Amy"), true, Some("amy")), Verdict::Ok);
        assert_eq!(judged(to("amy"), false, Some("amy")), Verdict::Unreadable);
        assert_eq!(judged(to("bob"), true, Some("bob")), Verdict::NoLogin);
        assert_eq!(judged(to("bob"), true, Some("amy")), Verdict::Elsewhere);
        // a directory of its own has its own login, which `gh` does not list
        assert_eq!(judged(dir("bob"), true, Some("bob")), Verdict::Ok);
        assert_eq!(judged(dir("bob"), true, Some("amy")), Verdict::Elsewhere);
        // that it can be read now says nothing of tomorrow's active account
        assert_eq!(
            judged(Login::Active, true, Some("amy")),
            Verdict::NotConnected
        );
        assert_eq!(judged(Login::Other, true, Some("amy")), Verdict::Other);
    }

    #[test]
    fn a_settings_file_is_changed_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let (config, lock) = (dir.path().join("config"), dir.path().join("config.lock"));
        let put = |text: &'static str| {
            move |file: &Path| std::fs::write(file, text).map_err(|e| e.to_string())
        };
        std::fs::write(&config, "a").unwrap();
        assert!(swap(&config, b"other", put("b")).is_err());
        let half = |file: &Path| put("half")(file).and(Err("no".to_owned()));
        assert!(swap(&config, b"a", half).is_err());
        assert_eq!(std::fs::read(&config).unwrap(), b"a");
        assert!(!lock.exists());
        // git is writing it: its lock stays
        std::fs::write(&lock, "git").unwrap();
        assert!(swap(&config, b"a", put("b")).is_err());
        assert_eq!(std::fs::read(&lock).unwrap(), b"git");
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(swap(&config, b"a", put("b")), Ok(b"b".to_vec()));
        assert_eq!(std::fs::read(&config).unwrap(), b"b");
    }

    #[test]
    fn the_page_says_what_is_wrong_and_what_to_run() {
        let accounts = Accounts::from([("github.com/o".to_owned(), "bob".to_owned())]);
        let local = Local {
            accounts: Some(vec![known("amy", true, true)]),
            repos: vec![
                repo(Login::Account("bob".into()), false),
                repo(Login::Directory("bob".into()), true),
            ],
            unreadable: vec![],
        };
        let answers = vec![
            ("here".to_owned(), Ok(local)),
            ("gone".to_owned(), Err("連不到".to_owned())),
        ];
        let page = render(&accounts, &answers, false);
        assert!(page.contains("bob 在這台沒有可用的登入"), "{page}");
        assert!(page.contains("&& gh auth switch --hostname github.com --user "));
        assert!(page.contains(LOGIN_LIMIT), "{page}");
        assert!(page.contains("另有 1 個沒有問題"), "{page}");
        assert!(page.contains("gone 不明：連不到"), "{page}");
        assert!(render(&accounts, &answers, true).contains("接好了"));
        let told = to_json(&accounts, &answers);
        assert_eq!(told["hosts"][0]["repos"][0]["state"], "no-login");
        assert_eq!(told["hosts"][1]["error"], "連不到");
    }
}
