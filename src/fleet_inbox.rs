//! Read-only AIB lookup for a manually started session. AIB resolves its own
//! default names (including ~/.secrets). We never parse its credentials.
use crate::fleet_sessions::{is_aib_name, parse_wake_on, Listed};
use crate::fleet_wake::{Llm4cc, LLM4CC};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

mod ops;
pub use ops::Pulse;
pub(crate) use ops::{board_check, snapshot, work};
pub(crate) mod route;

#[derive(clap::Args)]
pub struct Inbox {
    #[command(subcommand)]
    action: Option<ops::Action>,
    /// Local registered tmux session (defaults to the current pane's session)
    #[arg(long)]
    session: Option<String>,
    /// One board, otherwise all boards
    #[arg(long, conflicts_with = "codex")]
    board: Option<String>,
    /// AIB pending JSON on stdout, identity diagnostics on stderr
    #[arg(long, conflicts_with = "codex")]
    json: bool,
    /// Start Codex here with session-scoped AIB_NAME and AIB_AUTHOR
    #[arg(long)]
    codex: bool,
    /// Arguments passed to Codex after --
    #[arg(last = true, requires = "codex")]
    args: Vec<String>,
}

pub(crate) fn safe_name(name: &str) -> bool {
    is_aib_name(name) && !name.starts_with('-') && !name.eq_ignore_ascii_case("all")
}

pub(crate) fn current_session() -> Result<String, String> {
    let err = "cannot identify tmux session, use --session NAME";
    let pane = std::env::var("TMUX_PANE").map_err(|_| err)?;
    if pane
        .strip_prefix('%')
        .is_none_or(|p| p.parse::<u32>().is_err())
    {
        return Err(err.into());
    }
    match crate::fleet_tmux::run_bounded(
        "tmux",
        &["display-message", "-p", "-t", &pane, "#{session_name}"],
        Duration::from_secs(3),
    ) {
        crate::fleet_tmux::BoundedOutcome::Ran(s, out) if s.success() => Ok(out.trim().to_owned()),
        _ => Err(err.into()),
    }
}

// A long-lived Codex can execute in another checkout. The attached
// client's foreground pane is not evidence of which session owns that job.
pub(crate) fn check_project<'a>(
    pane: &str,
    cwd: &std::path::Path,
    home: &std::path::Path,
    sessions: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<(), String> {
    let mut owners = Vec::new();
    let mut depth = 0;
    for (name, dir) in sessions {
        let path = dir
            .strip_prefix("~/")
            .map(|d| home.join(d))
            .unwrap_or_else(|| PathBuf::from(dir));
        if !path.is_absolute() || !safe_name(name) {
            continue;
        }
        let path = path.canonicalize().unwrap_or(path);
        if !cwd.starts_with(&path) {
            continue;
        }
        let n = path.components().count();
        if n > depth {
            owners.clear();
            depth = n;
        }
        if n == depth {
            owners.push(name);
        }
    }
    if !owners.is_empty() && !owners.contains(&pane) {
        return Err(format!("tmux session {pane} conflicts with the registered working directory. Choose explicitly: --session {} (or --session {pane})",owners.join(" or --session ")));
    }
    Ok(())
}

pub(crate) fn check_context(session: &str, me: &str, rows: &[Listed]) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|_| "cannot resolve current directory")?;
    check_project(
        session,
        &cwd,
        std::path::Path::new(&crate::fleet_cmd::home()?),
        rows.iter()
            .filter(|r| r.host == me)
            .filter_map(|r| Some((r.session.as_str(), r.dir.as_deref()?))),
    )
}

fn merge(names: &mut Vec<String>, csv: &str) -> Result<(), String> {
    for n in csv.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if !safe_name(n) {
            return Err("invalid AIB address, check session aliases and AIB_NAME".into());
        }
        if !names.iter().any(|old| old.eq_ignore_ascii_case(n)) {
            names.push(n.to_owned());
        }
    }
    Ok(())
}

pub(crate) fn names(row: &Listed) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    merge(&mut result, &row.session)?;
    if let Some(g) = &row.group {
        merge(&mut result, g)?;
    }
    for a in row.aib_aliases.iter().flatten() {
        merge(&mut result, a)?;
    }
    if let Some(own) = row.env.as_ref().and_then(|e| e.get("AIB_NAME")) {
        merge(&mut result, own)?;
    }
    if let Some(wake) = &row.wake_on {
        merge(&mut result, &parse_wake_on(wake)?.1)?;
    }
    Ok(result)
}

impl Inbox {
    pub fn run(self) -> i32 {
        match self.start() {
            Ok(()) => 0,
            Err(e) => crate::fleet_cmd::fail(&format!("fleet inbox: {e}")),
        }
    }
    fn start(self) -> Result<(), String> {
        if let Some(action) = self.action {
            return action.run();
        }
        let inferred = self.session.is_none();
        let session = match self.session {
            Some(s) => s,
            None => current_session()?,
        };
        if !safe_name(&session) {
            return Err("invalid AIB session name".into());
        }
        let me = crate::host::resolve_host().ok_or("cannot identify host")?;
        let (rows, _) = crate::fleet_cmd::with_store("inbox", |s| s.squad_rows())?;
        if inferred {
            check_context(&session, &me, &rows)?;
        }
        let row = rows
            .iter()
            .find(|r| r.host == me && r.session == session)
            .ok_or("no such registered session on this host")?;
        let board = self.board.as_deref().unwrap_or("--all-boards");
        if self.board.is_some() && !safe_name(board) {
            return Err("invalid board name".into());
        }
        let mut to = names(row)?;
        let home = PathBuf::from(crate::fleet_cmd::home()?);
        let llm = Llm4cc {
            program: LLM4CC.into(),
            search: vec![home.join(".local/bin"), home.join(".cargo/bin")],
        };
        // Ask pending for identity only. Its bodies and receipts are never
        // forwarded or combined with those of the session-specific query.
        let mut check = llm.command(&["board", "pending", board, "--to-me", "--json"]);
        check.stdout(Stdio::piped());
        let defaults = crate::fleet_wake::run(check)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let mut aliases = Vec::new();
        if let Some(values) = defaults.as_ref().and_then(|d| d["to"].as_array()) {
            for v in values {
                merge(&mut aliases, v.as_str().ok_or("bad AIB alias")?)?;
            }
        } else {
            eprintln!("fleet inbox: host aliases could not be verified by aib pending --to-me");
        }
        let env = std::env::var("AIB_NAME").unwrap_or_default();
        let mut effective = Vec::new();
        merge(&mut effective, &env)?;
        if effective.is_empty() {
            effective = aliases.clone();
        }
        merge(&mut to, &aliases.join(","))?;
        merge(&mut to, &effective.join(","))?;
        // A nested command may inherit another pane's AIB_NAME. Its session
        // address must never be added to this pane's query or Codex child.
        to.retain(|n| {
            n.eq_ignore_ascii_case(&session)
                || !rows
                    .iter()
                    .any(|other| other.host == me && other.session.eq_ignore_ascii_case(n))
        });
        let missing: Vec<_> = to
            .iter()
            .filter(|n| !effective.iter().any(|e| e.eq_ignore_ascii_case(n)))
            .cloned()
            .collect();
        let csv = to.join(",");
        eprintln!(
            "AIB effective={} missing={} reader={session} to={csv}",
            effective.join(","),
            missing.join(",")
        );
        eprintln!("aib pending {board} --to {csv} --reader {session} --json");
        if self.codex {
            let e = Command::new("codex")
                .env("AIB_NAME", csv)
                .env("AIB_AUTHOR", session)
                .args(self.args)
                .exec();
            return Err(format!("cannot run codex: {e}"));
        }
        let mut pending = llm.command(&[
            "board", "pending", board, "--to", &csv, "--reader", &session,
        ]);
        if self.json {
            pending.arg("--json");
        }
        let e = pending
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .exec();
        Err(format!("cannot run llm4cc: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protect_cross_project_reader_but_respect_shared_dirs() {
        let cwd = std::path::Path::new("/home/user/a/claudecat/src");
        let check = |pane| {
            check_project(
                pane,
                cwd,
                std::path::Path::new("/home/user"),
                [
                    ("bsrgpu", "~/a"),
                    ("ccgpu", "~/a/claudecat"),
                    ("cat2", "~/a/claudecat"),
                    ("wrong", "~/a/claude"),
                ]
                .into_iter(),
            )
        };
        assert!(check("bsrgpu").unwrap_err().contains("--session ccgpu"));
        assert!(check("ccgpu").is_ok());
        assert!(check("cat2").is_ok());
    }
}
