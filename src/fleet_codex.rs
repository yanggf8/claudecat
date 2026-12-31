//! Account-local Codex defaults. Fleet inventory and startup never change permissions.
//! Only the exact block we inserted can be removed. No copy of credentials is stored.
use crate::fleet_cmd::{self, with_store};
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded, BoundedOutcome};
use crate::fleet_tools;
use crate::fleet_view::State;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, clap::ValueEnum, PartialEq)]
enum Action {
    /// Inspect the base config only. A configured value is not runtime verification.
    Status,
    /// Add missing defaults for unrestricted filesystem and network access without approval prompts
    Apply,
    /// Remove only the unchanged defaults previously added by claudecat
    Restore,
}

#[derive(clap::Args)]
pub struct Access {
    #[arg(value_enum, default_value = "status")]
    action: Action,
    /// All registered accounts, skipping offline machines. Repeat to include new/reconnected hosts.
    #[arg(long, conflicts_with_all=["host","expect"])]
    all: bool,
    /// One registered host (default is the local account)
    #[arg(long, conflicts_with = "expect")]
    host: Option<String>,
    #[arg(long, hide = true)]
    expect: Option<String>,
}
const KEYS: [(&str, &str); 2] = [
    ("sandbox_mode", "danger-full-access"),
    ("approval_policy", "never"),
];
const BEGIN: &str = "# claudecat codex-access v1 ";
const END: &str = "# end claudecat codex-access\n";

#[derive(Debug, PartialEq, Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    MissingDefaults,
    Configured,
    Applied,
    Restored,
    Unmanaged,
    ExplicitRestriction,
    ManagedPolicy,
    EditedBlock,
    InvalidConfig,
    UnsafePath,
    Busy,
    ConcurrentChange,
    IoFailure,
    CodexMissing,
}
impl Outcome {
    fn ok(self) -> bool {
        matches!(
            self,
            Self::MissingDefaults
                | Self::Configured
                | Self::Applied
                | Self::Restored
                | Self::Unmanaged
        )
    }
}
type ResultOf<T> = Result<T, Outcome>;

fn block(created: bool, mask: usize) -> String {
    let mut s = format!("{BEGIN}{}\n", if created { "created" } else { "existing" });
    for (i, (key, v)) in KEYS.iter().enumerate() {
        if mask & (1 << i) != 0 {
            s.push_str(&format!("{key} = \"{v}\"\n"))
        }
    }
    s.push_str(END);
    s
}

// Preserve all unowned bytes including comments, quoting, CRLF and later edits.
fn plan(raw: Option<&str>, action: Action) -> ResultOf<(Outcome, Option<String>)> {
    let src = raw.unwrap_or_default();
    let doc = src
        .parse::<toml::Table>()
        .map_err(|_| Outcome::InvalidConfig)?;
    let mut managed = None;
    for created in [true, false] {
        for mask in 1..=3 {
            if let Some(rest) = src.strip_prefix(&block(created, mask)) {
                managed = Some((created, rest));
            }
        }
    }
    if managed.is_none() && (src.contains(BEGIN) || src.contains(END.trim_end())) {
        return Err(Outcome::EditedBlock);
    }
    if action == Action::Restore {
        return Ok(match managed {
            None => (Outcome::Unmanaged, None),
            Some((created, rest)) => (
                Outcome::Restored,
                (!created || !rest.is_empty()).then(|| rest.to_owned()),
            ),
        });
    }
    if doc.contains_key("default_permissions")
        || doc.contains_key("permissions")
        || doc.contains_key("profile")
    {
        return Err(Outcome::ExplicitRestriction);
    }
    let mut missing = 0;
    for (i, (key, want)) in KEYS.iter().enumerate() {
        match doc.get(*key) {
            None => missing |= 1 << i,
            Some(v) if v.as_str() == Some(*want) => {}
            _ => return Err(Outcome::ExplicitRestriction),
        }
    }
    if missing == 0 {
        return Ok((Outcome::Configured, None));
    }
    if managed.is_some() {
        return Err(Outcome::EditedBlock);
    }
    if action == Action::Status {
        return Ok((Outcome::MissingDefaults, None));
    }
    let proposed = block(raw.is_none(), missing) + src;
    if proposed.len() > 1024 * 1024 {
        return Err(Outcome::InvalidConfig);
    }
    proposed
        .parse::<toml::Table>()
        .map_err(|_| Outcome::InvalidConfig)?;
    Ok((Outcome::Applied, Some(proposed)))
}

fn read(path: &Path, uid: u32) -> ResultOf<Option<String>> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Outcome::UnsafePath),
    };
    let m = file.metadata().map_err(|_| Outcome::IoFailure)?;
    if !m.is_file()
        || m.uid() != uid
        || m.nlink() != 1
        || m.mode() & 0o022 != 0
        || m.len() > 1024 * 1024
    {
        return Err(Outcome::UnsafePath);
    }
    let mut text = String::new();
    file.take(1024 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|_| Outcome::IoFailure)?;
    if text.len() as u64 != m.len() {
        return Err(Outcome::ConcurrentChange);
    }
    Ok(Some(text))
}
fn change(dir: &Path, uid: u32, action: Action) -> ResultOf<Outcome> {
    if !dir.is_absolute() {
        return Err(Outcome::UnsafePath);
    }
    if !dir.try_exists().map_err(|_| Outcome::UnsafePath)? {
        match action {
            Action::Status => return Ok(Outcome::MissingDefaults),
            Action::Restore => return Ok(Outcome::Unmanaged),
            Action::Apply => fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|_| Outcome::UnsafePath)?,
        }
    }
    let meta = fs::symlink_metadata(dir).map_err(|_| Outcome::UnsafePath)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o002 != 0 {
        return Err(Outcome::UnsafePath);
    }
    // Lock the directory, including when config.toml does not exist or is replaced.
    let lock = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|_| Outcome::UnsafePath)?;
    let opened = lock.metadata().map_err(|_| Outcome::IoFailure)?;
    if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
        return Err(Outcome::ConcurrentChange);
    }
    let _held = match action {
        Action::Status => None,
        _ => match crate::fleet_ensure::Lock::of(lock) {
            Ok(Some(held)) => Some(held),
            _ => return Err(Outcome::Busy),
        },
    };
    let path = dir.join("config.toml");
    let before = read(&path, uid)?;
    let (result, after) = plan(before.as_deref(), action)?;
    if !matches!(result, Outcome::Applied | Outcome::Restored) {
        return Ok(result);
    }
    if read(&path, uid)? != before {
        return Err(Outcome::ConcurrentChange);
    }
    match &after {
        Some(s) => crate::fleet_ensure::write_private(&path, s.as_bytes()),
        None => fs::remove_file(&path),
    }
    .map_err(|_| Outcome::IoFailure)?;
    if read(&path, uid)? != after {
        return Err(Outcome::ConcurrentChange);
    }
    Ok(result)
}

#[derive(Serialize, Deserialize)]
struct Report {
    host: String,
    uid: u32,
    home: PathBuf,
    outcome: Outcome,
    profiles: bool,
}
fn local(host: &str, action: Action) -> Result<Report, String> {
    let home = PathBuf::from(fleet_cmd::home()?);
    let dir = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    if !dir.is_absolute() {
        return Err("CODEX_HOME must be absolute".into());
    }
    let profiles = fs::read_dir(&dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".config.toml"))
    }) || read(&dir.join("config.toml"), uid)
        .ok()
        .flatten()
        .and_then(|s| s.parse::<toml::Table>().ok())
        .is_some_and(|d| d.contains_key("profiles"));
    let outcome = if action != Action::Restore
        && [
            "/etc/codex/requirements.toml",
            "/etc/codex/managed_config.toml",
            "/etc/codex/config.toml",
        ]
        .iter()
        .any(|p| Path::new(p).try_exists().unwrap_or(true))
    {
        Outcome::ManagedPolicy
    } else if action != Action::Restore
        && fleet_tools::tool_program("codex", std::env::var_os("PATH").as_deref(), Some(&home))
            == "codex"
    {
        Outcome::CodexMissing
    } else {
        change(&dir, uid, action).unwrap_or_else(|e| e)
    };
    Ok(Report {
        host: host.into(),
        uid,
        home: dir,
        outcome,
        profiles,
    })
}

fn fingerprint(host: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(host.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn remote(host: &str, ssh: &str, action: Action) -> Result<Report, String> {
    let verb = match action {
        Action::Status => "status",
        Action::Apply => "apply",
        Action::Restore => "restore",
    };
    let command = format!(
        "~/.cargo/bin/claudecat fleet codex-access {verb} --expect {}",
        fingerprint(host)
    );
    let argv = crate::fleet_patrol::ssh_argv(ssh, &command).map_err(|_| "invalid-ssh")?;
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    let BoundedOutcome::Ran(s, out) =
        run_bounded(&fleet_tools::ssh_program(), &args, Duration::from_secs(20))
    else {
        return Err("ssh-outcome-unknown".into());
    };
    if !s.success() {
        return Err("ssh-or-remote-command-failed".into());
    }
    out.lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Report>(line.strip_prefix("CODEX_ACCESS ")?).ok())
        .filter(|r| r.host == host && r.home.is_absolute())
        .ok_or_else(|| "invalid-receipt".into())
}
fn show(r: Report) -> bool {
    println!(
        "{} uid={} CODEX_HOME={} status={} profiles={} runtime=unverified",
        printable(&r.host),
        r.uid,
        printable(&r.home.to_string_lossy()),
        serde_json::to_value(r.outcome).unwrap().as_str().unwrap(),
        if r.profiles { "review" } else { "none" }
    );
    r.outcome.ok()
}
impl Access {
    pub fn run(self) -> i32 {
        match self.execute() {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(e) => fleet_cmd::fail(&format!("fleet codex-access: {e}")),
        }
    }
    fn execute(self) -> Result<bool, String> {
        let me = crate::host::resolve_host().ok_or("unknown local host")?;
        if let Some(hash) = self.expect {
            if hash != fingerprint(&me) {
                return Err("wrong host".into());
            }
            println!(
                "CODEX_ACCESS {}",
                serde_json::to_string(&local(&me, self.action)?).map_err(|_| "receipt failed")?
            );
            return Ok(true);
        }
        let only = self.host.as_deref().map(fleet_cmd::host_arg).transpose()?;
        if !self.all && only.as_ref().is_none_or(|h| h == &me) {
            return Ok(show(local(&me, self.action)?));
        }
        let hosts = with_store("codex-access hosts", |s| s.list_hosts())?;
        let rows = fleet_cmd::summaries(fleet_cmd::report_stale_limit_secs)?;
        let mut matched = false;
        let mut ok = true;
        for h in hosts
            .iter()
            .filter(|h| only.as_ref().is_none_or(|name| name == &h.host))
        {
            matched = true;
            let name = printable(&h.host);
            let result = if h.host == me {
                local(&me, self.action)
            } else if !rows
                .iter()
                .any(|r| r.host == h.host && !matches!(r.state, State::Stale | State::Unknown))
            {
                Err("offline-or-no-fresh-snapshot".into())
            } else if let Some(row) = h.row() {
                remote(&h.host, &row.ssh, self.action)
            } else {
                Err("no-ssh-route".into())
            };
            match result {
                Ok(report) => ok &= show(report),
                Err(reason) => {
                    println!("{name} pending={reason}");
                    ok = false;
                }
            }
        }
        if !matched {
            return Err("no registered host matched".into());
        }
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn codex_access_preserves_explicit_limits_and_bad_input() {
        for src in [
            "sandbox_mode='workspace-write'",
            "approval_policy='on-request'",
            "profile='work'",
            "default_permissions=':read-only'",
            "[permissions.work]",
        ] {
            assert_eq!(
                plan(Some(src), Action::Apply),
                Err(Outcome::ExplicitRestriction)
            );
        }
        assert_eq!(
            plan(Some("not toml"), Action::Apply),
            Err(Outcome::InvalidConfig)
        );
        let edited = block(false, 3).replace("never", "on-request");
        for a in [Action::Restore, Action::Apply] {
            assert_eq!(plan(Some(&edited), a), Err(Outcome::EditedBlock));
        }
    }

    #[test]
    fn codex_access_round_trip_keeps_profile_limits_and_subsequent_edits() {
        let before =
            "# keep\r\napproval_policy='never'\r\n[profiles.work]\r\nsandbox_mode='read-only'\r\n";
        let (_, Some(after)) = plan(Some(before), Action::Apply).unwrap() else {
            panic!()
        };
        assert_eq!(after.matches("approval_policy").count(), 1);
        assert!(after.ends_with(before));
        assert_eq!(
            plan(Some(&after), Action::Apply),
            Ok((Outcome::Configured, None))
        );
        let changed = after + "# new\n";
        assert_eq!(
            plan(Some(&changed), Action::Restore),
            Ok((Outcome::Restored, Some(format!("{before}# new\n"))))
        );
        assert_eq!(
            plan(Some(before), Action::Restore),
            Ok((Outcome::Unmanaged, None))
        );
    }

    #[test]
    fn codex_access_atomic_private_file_lock_and_refusal_of_links() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let uid = dir.metadata().unwrap().uid();
        let file = dir.join("config.toml");
        assert_eq!(
            change(dir, uid, Action::Status),
            Ok(Outcome::MissingDefaults)
        );
        assert!(!file.exists());
        assert_eq!(change(dir, uid, Action::Apply), Ok(Outcome::Applied));
        let meta = file.metadata().unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(change(dir, uid, Action::Apply), Ok(Outcome::Configured));
        assert_eq!(meta.ino(), file.metadata().unwrap().ino());
        let lock = fs::File::open(dir).unwrap();
        lock.try_lock().unwrap();
        assert_eq!(change(dir, uid, Action::Restore), Err(Outcome::Busy));
        lock.unlock().unwrap();
        assert_eq!(change(dir, uid, Action::Restore), Ok(Outcome::Restored));
        assert!(!file.exists());
        let target = dir.join("untouched");
        fs::write(&target, "").unwrap();
        symlink(&target, &file).unwrap();
        assert_eq!(change(dir, uid, Action::Apply), Err(Outcome::UnsafePath));
        assert_eq!(fs::read(&target).unwrap(), b"");
    }
}
