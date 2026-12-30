//! Explicit local application of a pinned cort checkout; fleet-wide views never wake a host.
use crate::fleet_tmux::{run_bounded, BoundedOutcome};
use crate::fleet_tools::cort::Cort;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[derive(clap::Args)]
pub struct Rollout {
    /// Full git commit of cort
    #[arg(long)]
    pub target: String,
    /// SHA-256 of skills/cort/SKILL.md at that commit
    #[arg(long)]
    pub skill: String,
    /// Explicitly install from this trusted clean local checkout and verify. Omit for fleet status.
    #[arg(long)]
    pub apply: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultKind {
    Verified,
    InvalidCheckout,
    GateOrInstallFailed,
    VersionMismatch,
    SkillDrift,
    ProbeFailed,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub target: String,
    pub skill: String,
    pub at: u64,
    pub result: ResultKind,
}
fn file() -> PathBuf {
    crate::data_dir::data_dir().join("cort-rollout.json")
}
fn valid(target: &str, skill: &str) -> bool {
    target.len() == 40
        && skill.len() == 64
        && target
            .bytes()
            .chain(skill.bytes())
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
pub(crate) fn latest() -> Option<Receipt> {
    let receipt: Receipt =
        serde_json::from_slice(&crate::fleet_tools::cort::small_file(&file())?).ok()?;
    valid(&receipt.target, &receipt.skill).then_some(receipt)
}

impl Rollout {
    pub fn valid(&self) -> bool {
        valid(&self.target, &self.skill)
    }
    fn matches(&self, c: &Cort) -> Result<(), ResultKind> {
        if c.path.is_none()
            || !c
                .version
                .as_ref()
                .is_some_and(|v| v.ends_with(&format!("(rust, {})", &self.target[..8])))
        {
            return Err(ResultKind::VersionMismatch);
        }
        if [&c.claude, &c.codex]
            .iter()
            .any(|s| !s.stamp_matches || s.sha256.as_ref() != Some(&self.skill))
        {
            return Err(ResultKind::SkillDrift);
        }
        Ok(())
    }
    pub fn status(&self, c: Option<&Cort>, stale: bool, asleep: bool) -> String {
        if stale {
            return if asleep { "pending-asleep" } else { "stale" }.into();
        }
        let Some(c) = c else {
            return "pending-inventory".into();
        };
        let Some(r) = c
            .rollout
            .as_ref()
            .filter(|r| r.target == self.target && r.skill == self.skill)
        else {
            return "pending-verification".into();
        };
        let verdict = if r.result == ResultKind::Verified {
            self.matches(c).err().unwrap_or(ResultKind::Verified)
        } else {
            r.result.clone()
        };
        format!("{verdict:?} at={}", r.at)
    }
    fn apply_here(&self, repo: &Path) -> ResultKind {
        let git = |args: &[&str]| {
            Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| o.stdout)
        };
        if git(&["rev-parse", "HEAD"]).as_deref() != Some(format!("{}\n", self.target).as_bytes())
            || git(&["status", "--porcelain"]).as_deref() != Some(b"")
            || !repo.join(".git").exists()
            || crate::fleet_tools::cort::skill(Some(repo)).sha256.as_ref() != Some(&self.skill)
        {
            return ResultKind::InvalidCheckout;
        }
        let inspect = || {
            crate::fleet_tools::cort::collect(
                std::env::var_os("HOME").as_deref().map(Path::new),
                std::env::var_os("PATH").as_deref(),
                Duration::from_secs(1),
            )
        };
        let mut c = inspect();
        if self.matches(&c).is_err() {
            let Ok(exe) = std::env::current_exe() else {
                return ResultKind::GateOrInstallFailed;
            };
            if !Command::new(exe)
                .current_dir(repo)
                .args(["gate", "run", "--kind", "build", "--", "./install.sh"])
                .status()
                .is_ok_and(|s| s.success())
            {
                return ResultKind::GateOrInstallFailed;
            }
            c = inspect();
        }
        if let Err(reason) = self.matches(&c) {
            return reason;
        }
        if matches!(run_bounded(c.path.as_deref().unwrap(),&["question","list","--open"],Duration::from_secs(20)), BoundedOutcome::Ran(status,_) if status.success())
        {
            ResultKind::Verified
        } else {
            ResultKind::ProbeFailed
        }
    }
    pub fn install(&self, dir: &Path) -> i32 {
        let result = self.apply_here(dir);
        let success = result == ResultKind::Verified;
        let r = Receipt {
            target: self.target.clone(),
            skill: self.skill.clone(),
            at: crate::gate::unix_now(),
            result,
        };
        let bytes = serde_json::to_vec(&r).unwrap();
        println!("{}", String::from_utf8_lossy(&bytes));
        if crate::fleet_ensure::write_private(&file(), &bytes).is_err() {
            eprintln!("cannot save local rollout receipt");
            return 1;
        }
        let pushed = crate::fleet_cmd::push(30);
        i32::from(!success || pushed != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sleeping_host_is_pending_and_live_drift_invalidates_a_success() {
        let r = Rollout {
            target: "a".repeat(40),
            skill: "b".repeat(64),
            apply: None,
        };
        assert!(r.valid());
        assert!(!valid(&r.target, "private"));
        assert_eq!(r.status(None, true, true), "pending-asleep");
        let s = crate::fleet_tools::cort::Skill {
            sha256: Some(r.skill.clone()),
            stamp_matches: true,
        };
        let mut c = Cort {
            version: Some("cort 0.1.0 (rust, aaaaaaaa)".into()),
            path: Some("/bin/cort".into()),
            claude: s.clone(),
            codex: s,
            rollout: None,
        };
        assert_eq!(r.status(Some(&c), false, false), "pending-verification");
        c.rollout = Some(Receipt {
            target: r.target.clone(),
            skill: r.skill.clone(),
            at: 5,
            result: ResultKind::Verified,
        });
        assert_eq!(r.status(Some(&c), false, false), "Verified at=5");
        c.codex.stamp_matches = false;
        assert_eq!(r.status(Some(&c), false, false), "SkillDrift at=5");
        c.version = None;
        assert_eq!(r.status(Some(&c), false, false), "VersionMismatch at=5");
    }
}
