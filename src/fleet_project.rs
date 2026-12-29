//! Which squad looks after a project (`claudecat_fleet_projects`, #47): a session that starts
//! finds its squad here by the project it is in.
//!
//! A project is told by its normalised git remote, not by its directory: the bsr squad has one
//! repo checked out in two different directories, which a match on the directory reads as two
//! projects. Where there is no git remote, a project is registered by hand.

use crate::fleet_sessions::{cell, rows_of, Cell, Listed, UNIQUE_FAILED};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const CREATE_PROJECTS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_projects (project TEXT PRIMARY KEY, squad TEXT NOT NULL, source TEXT NOT NULL, registered_by TEXT NOT NULL, quote TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)";

/// One project's squad as registered: `source` says how (`git-remote`, `manual`, `backfill`),
/// `quote` the supervisor's words where the registration is the supervisor's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRow {
    pub project: String,
    pub squad: String,
    pub source: String,
    pub registered_by: String,
    pub quote: Option<String>,
    pub created_at: i64,
}

/// What registering a project came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Registered {
    New,
    /// Already registered to the same squad.
    Same,
    /// Another squad holds the project: its row, which stands.
    Taken(ProjectRow),
    /// The row that was replaced.
    Replaced(ProjectRow),
}

/// Make the projects table where it is not there.
pub fn ensure_tables<H: Http>(store: &Store<'_, H>) -> Result<(), String> {
    store
        .pipeline(vec![execute(CREATE_PROJECTS_SQL)])
        .map(|_| ())
}

const SELECT_PROJECT_SQL: &str = "SELECT project, squad, source, registered_by, quote, created_at FROM claudecat_fleet_projects WHERE project = ?";
const INSERT_PROJECT_SQL: &str = "INSERT INTO claudecat_fleet_projects (project, squad, source, registered_by, quote, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)";
/// `created_at` is left out of the update: it stays when the project was first registered.
const REPLACE_PROJECT_SQL: &str = "INSERT INTO claudecat_fleet_projects (project, squad, source, registered_by, quote, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT(project) DO UPDATE SET squad = excluded.squad, source = excluded.source, registered_by = excluded.registered_by, quote = excluded.quote, updated_at = excluded.updated_at";

/// The registration of `project`, `None` where there is none. A row that cannot be read is an
/// error, not a project nobody holds.
pub fn lookup<H: Http>(store: &Store<'_, H>, project: &str) -> Result<Option<ProjectRow>, String> {
    let results = store.pipeline(vec![
        execute(CREATE_PROJECTS_SQL),
        json!({"type": "execute", "stmt": {
            "sql": SELECT_PROJECT_SQL,
            "args": [text_arg(project)],
        }}),
    ])?;
    rows_of(&results[1])
        .first()
        .map(|row| {
            read_project_row(row)
                .ok_or_else(|| format!("cannot read the registration of project {project}"))
        })
        .transpose()
}

/// `None` when a cell is not what its column holds: only SQL NULL is no quote.
fn read_project_row(row: &Value) -> Option<ProjectRow> {
    let text = |i| cell(row, i).text().map(str::to_owned);
    let quote = match cell(row, 4) {
        Cell::Null => None,
        Cell::Text(quote) => Some(quote),
        _ => return None,
    };
    let Cell::Integer(created_at) = cell(row, 5) else {
        return None;
    };
    Some(ProjectRow {
        project: text(0)?,
        squad: text(1)?,
        source: text(2)?,
        registered_by: text(3)?,
        quote,
        created_at,
    })
}

/// `sql` (an insert of every column) with `row`'s values; `updated_at` starts at `created_at`.
fn write_project<H: Http>(store: &Store<'_, H>, sql: &str, row: &ProjectRow) -> Result<(), String> {
    let quote = row
        .quote
        .as_deref()
        .map_or_else(|| json!({"type": "null"}), text_arg);
    store
        .pipeline(vec![
            execute(CREATE_PROJECTS_SQL),
            json!({"type": "execute", "stmt": {
                "sql": sql,
                "args": [text_arg(&row.project), text_arg(&row.squad), text_arg(&row.source), text_arg(&row.registered_by), quote, int_arg(row.created_at), int_arg(row.created_at)],
            }}),
        ])
        .map(|_| ())
}

/// Register `row`'s project to its squad. Without `replace` the first one stands: a plain
/// `INSERT`, so of two that register at once the primary key lets only one in. With `replace`
/// another squad's row is written over and handed back. The same squad again writes nothing.
pub fn register<H: Http>(
    store: &Store<'_, H>,
    row: &ProjectRow,
    replace: bool,
) -> Result<Registered, String> {
    if replace {
        let old = lookup(store, &row.project)?;
        if old.as_ref().is_some_and(|old| old.squad == row.squad) {
            return Ok(Registered::Same);
        }
        write_project(store, REPLACE_PROJECT_SQL, row)?;
        return Ok(old.map_or(Registered::New, Registered::Replaced));
    }
    match write_project(store, INSERT_PROJECT_SQL, row) {
        Ok(()) => Ok(Registered::New),
        Err(e) if e.contains(UNIQUE_FAILED) => match lookup(store, &row.project)? {
            Some(old) if old.squad == row.squad => Ok(Registered::Same),
            Some(old) => Ok(Registered::Taken(old)),
            // Gone again between the two calls: the refusal is all there is to say.
            None => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// What a backfill from the session rows would write, `(project, squad)`, and what it cannot
/// decide, `(project, squads)`: a project whose rows name more than one squad is not written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillPlan {
    pub writes: Vec<(String, String)>,
    pub conflicts: Vec<(String, Vec<String>)>,
}

/// The projects the session rows speak for, sorted by project key. Only a row with both a
/// squad and a directory says anything; one whose directory `key` cannot name is left out.
pub fn backfill_plan(rows: &[Listed], key: &dyn Fn(&str) -> Option<String>) -> BackfillPlan {
    let mut squads: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for row in rows {
        let (Some(squad), Some(dir)) = (&row.squad, &row.dir) else {
            continue;
        };
        if let Some(project) = key(dir) {
            squads.entry(project).or_default().insert(squad);
        }
    }
    let mut plan = BackfillPlan::default();
    for (project, squads) in squads {
        let mut squads: Vec<String> = squads.into_iter().map(str::to_owned).collect();
        match squads.len() {
            1 => plan.writes.push((project, squads.remove(0))),
            _ => plan.conflicts.push((project, squads)),
        }
    }
    plan
}

/// A remote URL as one key: `host/owner/repo`. The scheme, the `user@` and a trailing `.git`
/// or `/` are taken off, the scp-like `git@host:owner/repo` is turned into slashes, and the
/// host is lower-cased while the owner and the repo keep their case (`Foo/Bar` and `foo/bar`
/// are different repositories). `None` where the string is no remote at all (empty, holding
/// whitespace, or not the host/owner/repo shape): a keyless remote cannot be matched on, so
/// the caller falls back to the directory key rather than match on a shapeless string.
pub fn normalize_remote(url: &str) -> Option<String> {
    if url.chars().any(char::is_whitespace) {
        return None;
    }
    let (had_scheme, rest) = match url.split_once("://") {
        Some((scheme, rest))
            if !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)) =>
        {
            (true, rest)
        }
        _ => (false, url),
    };
    // A `user@` before the host says who fetched, not which repository; with a scheme it may
    // be `user:password@`, which must not get into a key that is printed and stored.
    let before_path = rest.find('/').unwrap_or(rest.len());
    let rest = match rest[..before_path].rfind('@') {
        Some(at) if had_scheme || !rest[..at].contains(':') => &rest[at + 1..],
        _ => rest,
    };
    let slash = rest.find('/')?;
    // Without a scheme a `:` before the first `/` is the scp-like separator; with one it is a
    // port, and stays with the host.
    let (host, path) = match rest.find(':') {
        Some(colon) if colon < slash && !had_scheme => (&rest[..colon], &rest[colon + 1..]),
        _ => (&rest[..slash], &rest[slash + 1..]),
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || host.is_empty() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{}/{}/{}", host.to_lowercase(), owner, repo))
}

/// The key a project is told by: the normalised `origin` remote where the directory has one,
/// and otherwise the directory itself, `dir:` followed by the path under `home` (as
/// `dir:~/<relative>`, e.g. `dir:~/.claude-code-router`) or by the absolute path. The remote
/// wins over the directory because the bsr squad has one repository checked out in two
/// different directories, which the directory key would read as two projects. Where git
/// tells nothing (not a repository, no origin, git not on the PATH, past the budget) the
/// directory key stands; only a directory that is not there to be named is an error.
pub fn project_key(dir: &Path, home: &Path) -> Result<String, String> {
    if let Some(key) = git_remote_url(dir).and_then(|url| normalize_remote(&url)) {
        return Ok(key);
    }
    let real = dir
        .canonicalize()
        .map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
    Ok(
        match home
            .canonicalize()
            .ok()
            .and_then(|home| real.strip_prefix(&home).ok())
        {
            Some(under) => format!("dir:~/{}", under.display()),
            None => format!("dir:{}", real.display()),
        },
    )
}

/// `git remote get-url origin` run in `dir` within five seconds: `Some(url)` where git ran
/// and named an origin, `None` for every other end -- not a git repository, no origin, git
/// not there, or past the budget -- each of which leaves the caller with the directory key.
/// Bounded in the manner of [`crate::fleet_tmux::run_bounded`], which however cannot sit a
/// child in a directory, so the child's own working directory (`current_dir`, not a `-C`
/// argument) and the wait are this file's: the child runs in a process group of its own and
/// the whole group is killed and reaped past the budget. `git remote get-url` writes one
/// line and spawns nothing, so its stdout is read whole after the child has come to its end.
fn git_remote_url(dir: &Path) -> Option<String> {
    use std::os::unix::process::CommandExt;
    let budget = Duration::from_secs(5);
    let began = Instant::now();
    let mut child = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                kill_group(&mut child);
                return None;
            }
        }
        if began.elapsed() >= budget {
            kill_group(&mut child);
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !status.success() {
        return None;
    }
    let mut said = String::new();
    child.stdout.take()?.read_to_string(&mut said).ok()?;
    let url = said.trim();
    (!url.is_empty()).then(|| url.to_owned())
}

/// Kill the child and its whole process group and reap it, as the bounded runner does: a run
/// past its budget is not left running.
fn kill_group(child: &mut Child) {
    if let Ok(pid) = i32::try_from(child.id()) {
        if pid > 0 {
            // SAFETY: `kill(2)` takes a process group and a signal; the child was started in
            // a group of its own (`process_group(0)`), whose id is its pid.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_sessions::Listed;
    use crate::fleet_test_turso::Sqlite;
    use std::fs;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn normalize_https() {
        assert_eq!(
            normalize_remote("https://github.com/yanggf8/claudecat.git").as_deref(),
            Some("github.com/yanggf8/claudecat")
        );
    }

    #[test]
    fn normalize_scp() {
        assert_eq!(
            normalize_remote("git@github.com:lisyanggf/oec-bsr-revamp-tpm.git").as_deref(),
            Some("github.com/lisyanggf/oec-bsr-revamp-tpm")
        );
    }

    #[test]
    fn normalize_user_and_case() {
        for url in [
            "https://me:s3cret@github.com/o/r.git",
            "https://me:s3c@ret@github.com/o/r.git",
            "https://s3cret@github.com/o/r",
            "ssh://git:s3cret@github.com/o/r",
        ] {
            assert_eq!(normalize_remote(url).as_deref(), Some("github.com/o/r"));
        }
        assert_eq!(
            normalize_remote("ssh://git@GitHub.com/Foo/Bar/").as_deref(),
            Some("github.com/Foo/Bar")
        );
    }

    #[test]
    fn normalize_rejects_garbage() {
        assert_eq!(normalize_remote("not a url"), None);
        assert_eq!(normalize_remote(""), None);
    }

    #[test]
    fn key_falls_back_to_dir() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("plain-project");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            project_key(&dir, home.path()).unwrap(),
            "dir:~/plain-project"
        );
    }

    #[test]
    fn key_outside_home() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(
            project_key(outside.path(), home.path()).unwrap(),
            format!("dir:{}", outside.path().canonicalize().unwrap().display())
        );
    }

    #[test]
    fn key_uses_origin() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("repo");
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        git(
            &dir,
            &["remote", "add", "origin", "https://github.com/a/b.git"],
        );
        assert_eq!(project_key(&dir, home.path()).unwrap(), "github.com/a/b");
    }

    #[test]
    fn key_missing_dir() {
        let home = tempfile::tempdir().unwrap();
        assert!(project_key(&home.path().join("not-there"), home.path()).is_err());
    }

    #[test]
    fn ensure_tables_creates_projects() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        assert_eq!(
            db.query_strings(
                "SELECT name FROM pragma_table_info('claudecat_fleet_projects') WHERE pk > 0"
            ),
            vec![vec![Some("project".to_owned())]]
        );
        let insert = "INSERT INTO claudecat_fleet_projects (project, squad, source, registered_by, created_at, updated_at) VALUES ('github.com/a/b', 'tools', 'manual', 'h/s', 1, 1)";
        store.pipeline(vec![execute(insert)]).unwrap();
        assert!(store.pipeline(vec![execute(insert)]).is_err());
    }

    const BSR: &str = "github.com/lisyanggf/oec-bsr-revamp-tpm";

    fn row(squad: &str, created_at: i64) -> ProjectRow {
        ProjectRow {
            project: "github.com/a/b".to_owned(),
            squad: squad.to_owned(),
            source: "manual".to_owned(),
            registered_by: "h/s".to_owned(),
            quote: None,
            created_at,
        }
    }

    fn stored(db: &Sqlite) -> Vec<Vec<Option<String>>> {
        db.query_strings(
            "SELECT squad, created_at, updated_at FROM claudecat_fleet_projects ORDER BY project",
        )
    }

    fn cells(v: [&str; 3]) -> Vec<Option<String>> {
        v.iter().map(|v| Some((*v).to_owned())).collect()
    }

    #[test]
    fn register_first_wins() {
        let db = Sqlite::new();
        let store = db.store();
        let first = ProjectRow {
            quote: Some("監督說了".to_owned()),
            ..row("tools", 1)
        };
        assert_eq!(register(&store, &first, false), Ok(Registered::New));
        assert_eq!(
            register(&store, &row("bsr", 2), false),
            Ok(Registered::Taken(first.clone()))
        );
        assert_eq!(lookup(&store, "github.com/a/b"), Ok(Some(first)));
    }

    #[test]
    fn register_same_is_same() {
        let db = Sqlite::new();
        let store = db.store();
        assert_eq!(
            register(&store, &row("tools", 1), false),
            Ok(Registered::New)
        );
        for replace in [false, true] {
            assert_eq!(
                register(&store, &row("tools", 2), replace),
                Ok(Registered::Same)
            );
        }
        assert_eq!(stored(&db), vec![cells(["tools", "1", "1"])]);
    }

    #[test]
    fn register_replace() {
        let db = Sqlite::new();
        let store = db.store();
        assert_eq!(
            register(&store, &row("tools", 1), true),
            Ok(Registered::New)
        );
        assert_eq!(
            register(&store, &row("bsr", 2), true),
            Ok(Registered::Replaced(row("tools", 1)))
        );
        assert_eq!(
            lookup(&store, "github.com/a/b").unwrap().unwrap().squad,
            "bsr"
        );
        assert_eq!(stored(&db), vec![cells(["bsr", "1", "2"])]);
    }

    #[test]
    fn register_reports_other_failures() {
        let db = Sqlite::new();
        let store = db.store();
        db.set_down(true);
        for replace in [false, true] {
            assert!(register(&store, &row("tools", 1), replace).is_err());
        }
    }

    #[test]
    fn lookup_missing() {
        let db = Sqlite::new();
        assert_eq!(lookup(&db.store(), "github.com/a/b"), Ok(None));
    }

    #[test]
    fn lookup_unreadable_row_is_an_error() {
        let db = Sqlite::new();
        let store = db.store();
        ensure_tables(&store).unwrap();
        db.exec("INSERT INTO claudecat_fleet_projects VALUES ('github.com/a/b', 'tools', 'manual', 'h/s', x'00', 1, 1)");
        assert!(lookup(&store, "github.com/a/b").is_err());
    }

    fn listed(squad: Option<&str>, dir: Option<&str>) -> Listed {
        Listed {
            host: "h".to_owned(),
            session: "s".to_owned(),
            window: None,
            dir: dir.map(str::to_owned),
            name: None,
            start: None,
            launcher: None,
            args: None,
            env: None,
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: None,
            on_demand: false,
            enabled: Some(true),
            updated_at: None,
            squad: squad.map(str::to_owned),
            flagship: false,
            squad_unread: false,
            state: "ok",
            reason: None,
        }
    }

    #[test]
    fn backfill_groups_same_remote() {
        let rows = [
            listed(Some("bsr"), Some("/a/bsr")),
            listed(Some("bsr"), Some("/b/bsr-copy")),
        ];
        let plan = backfill_plan(&rows, &|_| Some(BSR.to_owned()));
        assert_eq!(plan.writes, vec![(BSR.to_owned(), "bsr".to_owned())]);
        assert!(plan.conflicts.is_empty());
    }

    #[test]
    fn backfill_conflict() {
        let rows = [
            listed(Some("tools"), Some("/a")),
            listed(Some("bsr"), Some("/b")),
            listed(Some("tools"), Some("/c")),
        ];
        let plan = backfill_plan(&rows, &|_| Some(BSR.to_owned()));
        assert_eq!(
            plan.conflicts,
            vec![(BSR.to_owned(), vec!["bsr".to_owned(), "tools".to_owned()])]
        );
        assert!(plan.writes.is_empty());
    }

    #[test]
    fn backfill_sorts_by_project() {
        let rows = [
            listed(Some("tools"), Some("z")),
            listed(Some("bsr"), Some("a")),
        ];
        let plan = backfill_plan(&rows, &|dir| Some(dir.to_owned()));
        assert_eq!(
            plan.writes,
            vec![
                ("a".to_owned(), "bsr".to_owned()),
                ("z".to_owned(), "tools".to_owned())
            ]
        );
    }

    #[test]
    fn backfill_skips_no_squad() {
        let rows = [listed(None, Some("/a/ainews")), listed(Some("tools"), None)];
        let plan = backfill_plan(&rows, &|_| Some(BSR.to_owned()));
        assert_eq!(plan, BackfillPlan::default());
    }

    #[test]
    fn backfill_skips_unknown_key() {
        let rows = [listed(Some("tools"), Some("/gone"))];
        let plan = backfill_plan(&rows, &|_| None);
        assert_eq!(plan, BackfillPlan::default());
    }
}
