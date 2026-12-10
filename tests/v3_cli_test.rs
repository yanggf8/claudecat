//! The V3 command line (#5950): gate and fleet, and the `memory` forwarder. The V2 navigation
//! suite is retired, no command writes a local `usage.db` any more, and the documents say so.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The retired V2 verbs, with what an old instruction still passes.
const RETIRED: [&[&str]; 7] = [
    &["scan"],
    &["explore"],
    &["navigate", "x"],
    &["usage"],
    &["track", "f"],
    &["update"],
    &["cort-status"],
];

/// A fake `/proc` with room for a heavy job, as the gate tests read one.
fn fake_proc(dir: &Path) -> PathBuf {
    let proc = dir.join("proc");
    fs::create_dir_all(proc.join("pressure")).unwrap();
    fs::write(proc.join("loadavg"), "0.50 0 0 1/1 1\n").unwrap();
    fs::write(
        proc.join("meminfo"),
        "MemAvailable: 4096000 kB\nSwapTotal: 2097152 kB\nSwapFree: 2097152 kB\n",
    )
    .unwrap();
    fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.25 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=1\n",
    )
    .unwrap();
    proc
}

/// `claudecat` with nothing of this machine's: run in `dir`, with a data directory, a HOME, a
/// gate state and a cort configuration of its own under `dir`, reading a fake `/proc` (which
/// also keeps `status` and `gate` from starting an automatic fleet push), and with no gate
/// limit from the environment.
fn claudecat(dir: &Path, args: &[&str]) -> Command {
    fs::create_dir_all(dir.join("home")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_claudecat"));
    cmd.args(args)
        .current_dir(dir)
        // never the machine's real cort: a path that is not there (see gate_test)
        .env("CORT_BIN", dir.join("no-cort"))
        .env("CLAUDECAT_DATA_DIR", dir.join("data"))
        .env("HOME", dir.join("home"))
        .env("CORT_CACHE_DIR", dir.join("cort-cache"))
        .env("CORT_MEMORY_DIR", dir.join("cort-memory"))
        .env("CLAUDECAT_FLEET_AUTOPUSH", "0")
        .env("CLAUDECAT_PROC_ROOT", fake_proc(dir))
        .env("CLAUDECAT_GATE_DIR", dir.join("gate"))
        .env("CLAUDECAT_GATE_LOG", dir.join("state/gate-denies.jsonl"))
        .env(
            "CLAUDECAT_GATE_USAGE_LOG",
            dir.join("state/gate-usage.jsonl"),
        );
    for name in [
        "CLAUDECAT_MAX_LOAD",
        "CLAUDECAT_MAX_MEM_PRESSURE",
        "CLAUDECAT_MIN_AVAILABLE_MB",
        "CLAUDECAT_SLOTS",
        "CLAUDECAT_OTHER_SLOTS",
        "CLAUDECAT_RESERVE_GRADLE_MB",
        "CLAUDECAT_RESERVE_CARGO_MB",
        "CLAUDECAT_RESERVE_WARMUP_SECS",
        "CLAUDECAT_RESERVE_CARGO_LOAD",
        "CLAUDECAT_RESERVE_GRADLE_LOAD",
        "CLAUDECAT_RESERVE_OTHER_MB",
        "CLAUDECAT_GRADLE_SAMPLE_MS",
    ] {
        cmd.env_remove(name);
    }
    cmd
}

fn run(dir: &Path, args: &[&str]) -> Output {
    claudecat(dir, args).output().expect("claudecat")
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("exit code")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every `usage.db` under `dir`, at any depth.
fn usage_dbs(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|name| name == "usage.db") {
                found.push(path);
            }
        }
    }
    found
}

/// A file of this repository, as it is in the checkout.
fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn retired_v2_subcommands_are_refused_by_clap() {
    for args in RETIRED {
        let out = run(&common::temp_dir(), args);
        assert_eq!(
            code(&out),
            2,
            "{args:?} should be refused: {}",
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("unrecognized subcommand"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
}

/// `gate usage` (the resource usage of `gate run`) is not the retired `claudecat usage` (the
/// navigation count): it stays, and answers 0 over a log that is not there.
#[test]
fn gate_usage_stays() {
    let out = run(&common::temp_dir(), &["gate", "usage"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let json = run(&common::temp_dir(), &["gate", "usage", "--json"]);
    assert_eq!(code(&json), 0, "{}", stderr(&json));
    serde_json::from_slice::<serde_json::Value>(&json.stdout).expect("gate usage --json is JSON");
}

/// No command leaves a local `usage.db` under its data directory any more. `navigate` was the
/// one that wrote it, so the retired verbs run here too: refused, they must leave nothing behind.
/// This is about making one: a `usage.db` already on a machine is user data and is not touched.
#[test]
fn no_command_makes_a_local_usage_db() {
    let kept: [&[&str]; 3] = [
        &["status", "--json"],
        &["gate", "check"],
        &["gate", "usage"],
    ];
    for args in RETIRED.iter().copied().chain(kept) {
        let dir = common::temp_dir();
        let out = run(&dir, args);
        let left = usage_dbs(&dir);
        assert!(
            left.is_empty(),
            "{args:?}: left a usage.db: {:?}",
            left.iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
        );
        // A command that stays has answered, not failed the same way as a refused one.
        if kept.contains(&args) {
            let refused = code(&out) == 2 && stderr(&out).contains("unrecognized subcommand");
            assert!(!refused, "{args:?}: {}", stderr(&out));
        }
    }
    // The two the ticket names answer on their own, in a data directory each.
    let dir = common::temp_dir();
    let status = run(&dir, &["status", "--json"]);
    assert_eq!(code(&status), 0, "{}", stderr(&status));
    serde_json::from_slice::<serde_json::Value>(&status.stdout).expect("status --json is JSON");
    let dir = common::temp_dir();
    let check = run(&dir, &["gate", "check"]);
    assert!(
        matches!(code(&check), 0 | 75),
        "gate check: {} {}",
        code(&check),
        stderr(&check)
    );
}

/// What a V2 claudecat left on a machine is user data. A `usage.db` and a project map already
/// in the data directory stay as they were, byte for byte, whatever runs after the upgrade: the
/// retired verbs (refused), `memory usage` (forwarded to cort) and the commands that remain.
#[test]
fn an_existing_usage_db_and_map_stay_as_they_were() {
    const DB: &[u8] =
        b"SQLite format 3\0 a navigation_log and a memory_recall_log live here\n\x1a\x7f";
    const MAP: &[u8] = b"# claudecat Project Map\n\n- **Root**: `/x`\n";
    const PROJECT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    // Each command with the exit code it answers with: cort's own 7 for the forwarded verb.
    let kept: [(&[&str], &[i32]); 4] = [
        (&["memory", "usage"], &[7]),
        (&["status", "--json"], &[0]),
        (&["gate", "check"], &[0, 75]),
        (&["gate", "usage"], &[0]),
    ];
    let retired = RETIRED.iter().map(|args| (*args, &[2][..]));
    for (args, codes) in retired.chain(kept) {
        let dir = common::temp_dir();
        let (cort, _) = common::fake_cort(&dir);
        let map = dir.join("data/projects").join(PROJECT).join("map.md");
        fs::create_dir_all(map.parent().unwrap()).unwrap();
        let db = dir.join("data/usage.db");
        fs::write(&db, DB).unwrap();
        fs::write(&map, MAP).unwrap();
        let out = claudecat(&dir, args)
            .env("CORT_BIN", &cort)
            .output()
            .expect("claudecat");
        assert!(
            codes.contains(&code(&out)),
            "{args:?}: exit {} {}",
            code(&out),
            stderr(&out)
        );
        let now = fs::read(&db).unwrap_or_else(|e| panic!("{args:?}: usage.db is gone: {e}"));
        assert_eq!(now, DB, "{args:?}: usage.db was rewritten");
        let now = fs::read(&map).unwrap_or_else(|e| panic!("{args:?}: map.md is gone: {e}"));
        assert_eq!(now, MAP, "{args:?}: map.md was rewritten");
    }
}

/// The skill describes gate and fleet only: its `description` is what decides when it is
/// offered, so the retired navigation must not be in it.
#[test]
fn the_skill_is_about_gate_and_fleet_only() {
    let skill = repo_file("skills/claudecat/SKILL.md");
    let frontmatter = skill
        .strip_prefix("---\n")
        .and_then(|rest| rest.split("\n---").next())
        .expect("SKILL.md starts with a frontmatter");
    assert!(
        frontmatter.lines().any(|line| line == "name: claudecat"),
        "{frontmatter}"
    );
    let description = frontmatter
        .lines()
        .find_map(|line| line.strip_prefix("description:"))
        .expect("the frontmatter has a one-line description")
        .to_lowercase();
    for word in ["navigate", "map", "scan", "explore", "symbol", "cort index"] {
        assert!(
            !description.contains(word),
            "the description still says {word:?}: {description}"
        );
    }
    for command in [
        "claudecat scan",
        "claudecat navigate",
        "claudecat explore",
        "claudecat usage",
        "claudecat update",
        "claudecat track",
        "cort-status",
        "memory usage",
    ] {
        assert!(
            !skill.contains(command),
            "SKILL.md still teaches `{command}`"
        );
    }
}

/// README before the section of what is no longer offered, and that section up to the next one.
fn no_longer_offered() -> (String, String) {
    let readme = repo_file("README.md");
    let (before, rest) = readme
        .split_once("## 不再提供的東西")
        .expect("README has the section of what is no longer offered");
    let (gone, after) = rest.split_once("\n## ").unwrap_or((rest, ""));
    (format!("{before}\n{after}"), gone.to_owned())
}

/// README names the retired commands where it says they are gone, and nowhere else.
#[test]
fn the_readme_names_the_v2_commands_only_where_it_says_they_are_gone() {
    let (outside, _) = no_longer_offered();
    for phrase in [
        "claudecat usage",
        "CLAUDECAT_NO_USAGE",
        "claudecat navigate",
        "claudecat scan",
        "claudecat update",
    ] {
        assert!(
            !outside.contains(phrase),
            "README says `{phrase}` outside「不再提供的東西」"
        );
    }
}

/// A doc check, nothing more: README says there that the V2 code is gone and that a `usage.db`
/// already on a machine stays. Whether one stays is
/// `an_existing_usage_db_and_map_stay_as_they_were`.
#[test]
fn doc_check_readme_says_the_v2_code_is_gone_and_an_existing_usage_db_stays() {
    let (_, gone) = no_longer_offered();
    assert!(
        !gone.contains("會隨 V3 移除"),
        "README still says the V2 code will be removed later: {gone}"
    );
    assert!(gone.contains("usage.db"), "{gone}");
}

/// A doc check: in the section of what is no longer offered, the commands said to be rejected
/// with exit 2 are the seven top-level verbs, named. `memory usage` is not one of them: it is
/// said separately to be forwarded to cort.
#[test]
fn doc_check_readme_rejects_the_top_level_verbs_and_forwards_memory_usage_apart() {
    let (_, gone) = no_longer_offered();
    let sentences: Vec<&str> = gone.split('。').collect();
    let rejected: Vec<&str> = sentences
        .iter()
        .copied()
        .filter(|sentence| sentence.contains("exit 2"))
        .collect();
    assert_eq!(
        rejected.len(),
        1,
        "one sentence says what is rejected with exit 2: {rejected:?}"
    );
    for verb in [
        "`scan`",
        "`update`",
        "`navigate`",
        "`explore`",
        "`track`",
        "`cort-status`",
        "`usage`",
    ] {
        assert!(
            rejected[0].contains(verb),
            "the exit-2 sentence does not name {verb}: {}",
            rejected[0]
        );
    }
    assert!(
        !rejected[0].contains("memory usage"),
        "`memory usage` is forwarded, not rejected: {}",
        rejected[0]
    );
    assert!(
        sentences
            .iter()
            .any(|sentence| sentence.contains("memory usage") && sentence.contains("轉交")),
        "no sentence says `memory usage` is forwarded: {sentences:?}"
    );
}

/// A doc check: the two documents of the V2 era say at their top that they are history, and
/// where the interface of today is described.
#[test]
fn doc_check_the_v2_era_documents_say_at_their_top_that_they_are_history() {
    for relative in ["CORT-INTEGRATION.md", "CLAUDECAT-GOALS.md"] {
        let doc = repo_file(relative);
        // What stands before the first heading of any level is the top of the document.
        let top = doc.split_once("\n#").map_or(doc.as_str(), |(top, _)| top);
        assert!(
            !top.trim().is_empty() && top.contains("這是 V2 時期的歷史紀錄"),
            "{relative} does not say at its top that it is history: {top:?}"
        );
        assert!(top.contains("#5950"), "{relative}: {top}");
        assert!(top.contains("README.md"), "{relative}: {top}");
    }
}

/// The rules file is hand-written only: claudecat seeds no block into it, and names the prefix
/// of the tables it puts in the shared Turso database.
#[test]
fn the_rules_file_has_no_seeded_block_and_names_the_table_prefix() {
    let agents = repo_file("AGENTS.md");
    assert!(
        !agents.contains("claudecat:map-pointer"),
        "AGENTS.md still has a map-pointer block"
    );
    assert!(
        !agents.contains("claudecat:guardrails"),
        "AGENTS.md still has a guardrails block"
    );
    assert!(
        agents.contains("`claudecat_` 前綴"),
        "AGENTS.md does not say the tables are named with the `claudecat_` prefix"
    );
}

/// `--version` tells the commit the binary was built from, not only the crate's version: that
/// was the same on every machine whatever each was built from.
#[test]
fn version_tells_the_commit_the_binary_was_built_from() {
    let o = Command::new(env!("CARGO_BIN_EXE_claudecat"))
        .arg("--version")
        // never the machine's real cort, even for `--version` (see `claudecat` above)
        .env("CORT_BIN", "no-such-cort")
        .output()
        .unwrap();
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        format!(
            "claudecat {} ({})\n",
            env!("CARGO_PKG_VERSION"),
            claudecat::BUILD_COMMIT
        )
    );
}
