//! Advisory only. Hash identities for local suppression; the judge sees
//! only a fixed vocabulary of symptoms and counts. Never send raw reasons.
use crate::ilogpipe::{judge, Verdict};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Fault {
    Unconfigured,
    InvalidRegistration,
    AmbiguousPane,
    NoTarget,
    MissingAlias,
    NoReceipt,
    Truncated,
    WatchLost,
    WatchDegraded,
    PermissionDenied,
    BoardReadFailed,
    StaleSnapshot,
    SshUnreachable,
    PersistentSshFailure,
    Timeout,
    MissingTool,
    OldVersion,
    NoRemoteControl,
    PatrolBudget,
    PatrolError,
    RolloutConnect,
    RolloutBuild,
    RolloutFetch,
    RolloutVerification,
    RolloutFailed,
}
#[derive(Default)]
pub(crate) struct Findings {
    faults: BTreeMap<String, Fault>,
    rollout_targets: BTreeSet<String>,
}

impl Findings {
    fn identity(host: &str, session: &str) -> String {
        use std::fmt::Write;
        let mut key = String::with_capacity(64);
        for b in Sha256::digest(format!("{host}\0{session}")) {
            write!(key, "{b:02x}").unwrap();
        }
        key
    }
    pub fn add(&mut self, host: &str, session: &str, fault: Fault) {
        self.faults.insert(
            format!("{}:{fault:?}", Self::identity(host, session)),
            fault,
        );
    }
    pub fn patrol(&mut self, rows: &[crate::fleet_patrol::HostResult]) {
        use crate::fleet_patrol::*;
        for row in rows {
            let fault = match row.result.as_str() {
                UNREACHABLE if row.consecutive >= UNREACHABLE_ROUNDS => Fault::PersistentSshFailure,
                UNREACHABLE => Fault::SshUnreachable,
                TIMEOUT => Fault::Timeout,
                INVALID => Fault::InvalidRegistration,
                NOT_INSTALLED => Fault::MissingTool,
                TOO_OLD => Fault::OldVersion,
                NO_RC => Fault::NoRemoteControl,
                SKIPPED => Fault::PatrolBudget,
                ERROR => Fault::PatrolError,
                _ => continue,
            };
            self.add(&row.host, "", fault)
        }
    }
    pub fn rollout(&mut self, host: &str, error: Option<&str>) {
        self.rollout_targets.insert(Self::identity(host, ""));
        let Some(error) = error else {
            return;
        };
        let fault = match error.split_whitespace().next() {
            Some("timeout") => Fault::Timeout,
            Some("connect") => Fault::RolloutConnect,
            Some("gated-build") => Fault::RolloutBuild,
            Some("bundle" | "fetch" | "fast-forward") => Fault::RolloutFetch,
            Some("verify" | "installed" | "installed," | "installed-push") => {
                Fault::RolloutVerification
            }
            _ => Fault::RolloutFailed,
        };
        self.add(host, "", fault)
    }
    fn summary(&self) -> String {
        let mut counts = BTreeMap::new();
        for &fault in self.faults.values() {
            *counts.entry(fault).or_insert(0usize) += 1
        }
        let mut input = String::new();
        for (fault, n) in counts {
            input += &format!("fleet {fault:?} count={n}\n")
        }
        input
    }
    /// An explicit interactive request. Never touch the persistent cache.
    pub fn explain(&self) {
        if !self.faults.is_empty() {
            let _ = advise(&self.summary());
        }
    }
    pub fn automatic(&self, source: &str) {
        if std::env::var("CLAUDECAT_ILOGPIPE").as_deref() != Ok("1") {
            return;
        }
        let _ = self.dedup(
            &crate::data_dir::data_dir(),
            source,
            crate::gate::unix_now(),
            advise,
        );
    }

    // One bounded invocation per round. A new category or severity is a new
    // incident. A healthy round clears the previous set without calling out.
    fn dedup(
        &self,
        dir: &Path,
        source: &str,
        now: u64,
        send: impl FnOnce(&str) -> bool,
    ) -> std::io::Result<()> {
        let file = dir.join(format!("ilogpipe-{source}.json"));
        if self.faults.is_empty() && !file.exists() {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        let Some(_guard) = crate::fleet_ensure::take_lock(&file.with_extension("lock"))? else {
            return Ok(());
        };
        let old: BTreeMap<String, u64> = fs::read(&file)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        let mut next = BTreeMap::new();
        // A targeted deployment says nothing about other hosts' recovery.
        if source == "rollout" {
            for (key, &until) in &old {
                if until > now
                    && until <= now.saturating_add(3600)
                    && key
                        .split_once(':')
                        .is_some_and(|(id, _)| !self.rollout_targets.contains(id))
                {
                    next.insert(key.clone(), until);
                }
            }
        }
        let mut due = Self::default();
        for (key, &fault) in &self.faults {
            if let Some(&until) = old
                .get(key)
                .filter(|&&until| until > now && until <= now.saturating_add(3600))
            {
                next.insert(key.clone(), until);
            } else {
                due.faults.insert(key.clone(), fault);
            }
        }
        if !due.faults.is_empty() {
            let seconds = if send(&due.summary()) { 3600 } else { 300 };
            for key in due.faults.into_keys() {
                next.insert(key, now.saturating_add(seconds));
            }
        }
        if next != old {
            crate::data_dir::write_atomic(&file, &serde_json::to_string(&next)?)?
        }
        Ok(())
    }
}

fn advise(summary: &str) -> bool {
    let cmd = crate::ilogpipe::command("ilogpipe".as_ref());
    let Some(v) = judge(cmd, summary, Duration::from_secs(10)) else {
        return false;
    };
    let hint = match v {
        Verdict::Ok => "keep the reported failures visible",
        Verdict::Retryable => "check again after the next interval",
        Verdict::Attention => "review the reported configuration and host state",
        Verdict::Block => "investigate before taking further action",
    };
    eprintln!("ilogpipe advisory {} — {hint}", v.label());
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ilogpipe_suppresses_repeats_and_rearms_on_recovery_or_change() {
        let tmp = tempfile::tempdir().unwrap();
        let check = |f: &Findings, at, expected: Option<&str>, ok| {
            let mut called = false;
            f.dedup(tmp.path(), "test", at, |input| {
                called = true;
                assert_eq!(Some(input), expected);
                ok
            })
            .unwrap();
            assert_eq!(called, expected.is_some());
        };
        let mut f = Findings::default();
        check(&f, 1, None, true);
        for who in ["alice", "alice", "bob"] {
            f.add("SECRET", who, Fault::WatchLost);
        }
        let lost = Some("fleet WatchLost count=2\n");
        check(&f, 2, lost, true);
        check(&f, 3, None, true);
        f.rollout("SECRET", Some("gated-build (PRIVATE)"));
        check(&f, 4, Some("fleet RolloutBuild count=1\n"), false);
        check(&f, 303, None, true);
        check(&f, 304, Some("fleet RolloutBuild count=1\n"), true);
        check(&f, 3602, lost, true);
        check(&Findings::default(), 3603, None, true);
        check(
            &f,
            3604,
            Some("fleet WatchLost count=2\nfleet RolloutBuild count=1\n"),
            true,
        );
        let cache = fs::read_to_string(tmp.path().join("ilogpipe-test.json")).unwrap();
        assert!(!cache.contains("SECRET") && !cache.contains("alice"));
    }
    #[test]
    fn ilogpipe_targeted_rollout_only_rearms_the_verified_host() {
        let tmp = tempfile::tempdir().unwrap();
        let check = |host, error, expected| {
            let mut f = Findings::default();
            f.rollout(host, error);
            let mut called = false;
            f.dedup(tmp.path(), "rollout", 100, |summary| {
                called = true;
                assert_eq!(summary, "fleet RolloutBuild count=1\n");
                true
            })
            .unwrap();
            assert_eq!(called, expected);
        };
        let err = Some("gated-build (PRIVATE)");
        check("alice", err, true);
        check("bob", err, true);
        check("alice", err, false);
        check("bob", None, false);
        check("alice", err, false);
        check("bob", err, true);
    }
    #[test]
    fn ilogpipe_distinguishes_persistent_ssh_and_ignores_normal_attention() {
        let mut f = Findings::default();
        let row = |result: &str, consecutive| crate::fleet_patrol::HostResult {
            host: "secret".into(),
            result: result.into(),
            reason: "password".into(),
            consecutive,
        };
        f.patrol(&[row("ok", 1), row("attention", 1), row("silent", 10)]);
        assert!(f.summary().is_empty());
        let mut mixed = Findings::default();
        let mut old = row("too-old", 1);
        old.host = "another".into();
        mixed.patrol(&[row("ok", 1), old]);
        assert_eq!(mixed.summary(), "fleet OldVersion count=1\n");
        f.patrol(&[row("unreachable", 1), row("unreachable", 3)]);
        assert_eq!(
            f.summary(),
            "fleet SshUnreachable count=1\nfleet PersistentSshFailure count=1\n"
        );
    }
}
