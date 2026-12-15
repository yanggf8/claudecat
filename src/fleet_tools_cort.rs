//! Only the installed executable, a validated version and content digests leave this probe.
use super::{resolved_path, tool_program, version_of};
use crate::fleet_tmux::run_bounded;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path, time::Duration};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Skill {
    pub sha256: Option<String>,
    pub stamp_matches: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Cort {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<crate::fleet_cort::Receipt>,
    pub path: Option<String>,
    pub version: Option<String>,
    pub claude: Skill,
    pub codex: Skill,
}

pub(crate) fn small_file(path: &Path) -> Option<Vec<u8>> {
    if !path.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(262145)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= 262144).then_some(bytes)
}

pub(crate) fn skill(root: Option<&Path>) -> Skill {
    let dir = root.map(|r| r.join("skills/cort"));
    let sha256 = dir
        .as_ref()
        .and_then(|d| small_file(&d.join("SKILL.md")))
        .map(|b| {
            Sha256::digest(b)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        });
    let stamp = dir
        .and_then(|d| small_file(&d.join(".cortexyoung-managed")))
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let stamp_matches = sha256.as_ref().zip(stamp).is_some_and(|(digest, text)| {
        let mut lines = text.lines();
        lines.next() == Some("managed by cortexyoung install.sh")
            && lines
                .next()
                .and_then(|line| line.strip_prefix("skill_sha256:"))
                == Some(digest.as_str())
            && lines.next().is_none()
    });
    Skill {
        sha256,
        stamp_matches,
    }
}

fn valid_version(line: &str) -> bool {
    let Some((version, build)) = line
        .strip_prefix("cort ")
        .and_then(|s| s.split_once(" (rust, "))
    else {
        return false;
    };
    let Some(hash) = build.strip_suffix(')') else {
        return false;
    };
    let hash = hash.strip_suffix("-dirty").unwrap_or(hash);
    version.split('.').count() == 3
        && version.split('.').all(|n| n.parse::<u32>().is_ok())
        && matches!(hash.len(), 8 | 40)
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn collect(
    home: Option<&Path>,
    path: Option<&std::ffi::OsStr>,
    budget: Duration,
) -> Cort {
    let root = |var, default| {
        std::env::var_os(var)
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| home.map(|h| h.join(default)))
    };
    let program = tool_program("cort", path, home);
    let version = version_of(
        &run_bounded,
        &program,
        budget.min(Duration::from_millis(750)),
    )
    .flatten()
    .filter(|line| valid_version(line));
    Cort {
        rollout: crate::fleet_cort::latest(),
        version,
        path: resolved_path(&program),
        claude: skill(root("CLAUDE_SKILL_HOME", ".claude").as_deref()),
        codex: skill(root("CODEX_HOME", ".codex").as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stamp_must_match_current_bytes_unambiguously() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("skills/cort");
        std::fs::create_dir_all(&dir).unwrap();
        let read = || skill(Some(tmp.path()));
        assert_eq!(read().sha256, None);
        std::fs::write(dir.join("SKILL.md"), "private text").unwrap();
        assert!(!read().stamp_matches);
        let line = format!(
            "managed by cortexyoung install.sh\nskill_sha256:{}\n",
            read().sha256.unwrap()
        );
        let stamp = dir.join(".cortexyoung-managed");
        std::fs::write(&stamp, line.lines().last().unwrap()).unwrap();
        assert!(!read().stamp_matches);
        std::fs::write(&stamp, line.repeat(2)).unwrap();
        assert!(!read().stamp_matches);
        std::fs::write(&stamp, line).unwrap();
        assert!(read().stamp_matches);
        assert!(!serde_json::to_string(&read()).unwrap().contains("private"));
        std::fs::write(dir.join("SKILL.md"), "edited").unwrap();
        assert!(!read().stamp_matches);
    }
    #[test]
    fn rejects_diagnostics_and_arbitrary_version_output() {
        assert!(valid_version("cort 0.1.0 (rust, d0711ad9)"));
        assert!(!valid_version("cort 0.1.0 (rust, d0711ad9) token"));
        assert!(!valid_version("https://private"));
    }
}
