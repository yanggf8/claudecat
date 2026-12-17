//! Independent manifest: a compile error in claudecat must not prevent triage.
#[path = "../../src/ilogpipe.rs"]
mod ilogpipe;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    time::Duration,
};

const SIGNALS: [(&str, &[&str]); 9] = [
    ("timeout", &["timed out", "timeout"]),
    (
        "network",
        &[
            "connection reset",
            "connection refused",
            "network is unreachable",
            "temporary failure",
        ],
    ),
    ("disk-full", &["no space left"]),
    (
        "permission",
        &["permission denied", "unauthorized", "forbidden"],
    ),
    (
        "resource",
        &[
            "out of memory",
            "resource temporarily unavailable",
            "signal: 9",
        ],
    ),
    ("assertion", &["assertion", "panicked at"]),
    ("compiler", &["error[e", "could not compile"]),
    ("format", &["diff in "]),
    ("lint", &["clippy::"]),
];
fn summary(dir: &Path, exits: [u8; 3]) -> Option<String> {
    let mut result = String::new();
    for (gate, code) in ["format", "clippy", "tests"].into_iter().zip(exits) {
        if code == 0 {
            continue;
        }
        let mut f = File::open(dir.join(format!("ci-{gate}.log"))).ok()?;
        if !f.metadata().ok()?.is_file() {
            return None;
        }
        let limit = 8 * 1024 * 1024;
        let mut counts = [0u64; SIGNALS.len()];
        let mut lines = 0;
        for bytes in BufReader::new(f.by_ref().take(limit)).split(b'\n') {
            let line = String::from_utf8_lossy(&bytes.ok()?).to_ascii_lowercase();
            lines += 1;
            for (i, (_, patterns)) in SIGNALS.iter().enumerate() {
                if patterns.iter().any(|p| line.contains(p)) {
                    counts[i] += 1;
                }
            }
        }
        result.push_str(&format!(
            "CI failed gate={gate} exit={code} lines={lines} partial={}",
            f.metadata().ok()?.len() > limit
        ));
        for ((name, _), count) in SIGNALS.iter().zip(counts) {
            if count > 0 {
                result.push_str(&format!(" {name}={count}"))
            }
        }
        result.push('\n');
    }
    (!result.is_empty()).then_some(result)
}
fn classify() -> Option<ilogpipe::Verdict> {
    let dir = std::env::var_os("RUNNER_TEMP")?;
    let exit = |gate: &str| std::env::var(gate).ok()?.parse().ok();
    let input = summary(
        Path::new(&dir),
        [
            exit("format_exit")?,
            exit("clippy_exit")?,
            exit("tests_exit")?,
        ],
    )?;
    let command = ilogpipe::command(Path::new(&dir).join("ilogpipe").as_os_str());
    ilogpipe::judge(command, &input, Duration::from_secs(10))
}
fn main() {
    match classify() {
        Some(v) => println!("{}", v.label()),
        None => std::process::exit(1),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logs_are_counted_never_copied() {
        let dir = std::env::temp_dir().join(format!("cc-triage-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("ci-tests.log"),
            "PRIVATE /users/alice token=SECRET timed out\nassertion failed\n",
        )
        .unwrap();
        assert_eq!(
            summary(&dir, [0, 0, 1]).unwrap(),
            "CI failed gate=tests exit=1 lines=2 partial=false timeout=1 assertion=1\n"
        );
        assert!(summary(&dir, [0, 0, 0]).is_none());
        assert!(summary(&dir, [1, 0, 0]).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
