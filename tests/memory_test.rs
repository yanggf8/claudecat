mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

/// The arguments the stand-in cort was called with, one per line; empty when it was not called.
fn calls_of(calls: &Path) -> String {
    fs::read_to_string(calls).unwrap_or_default()
}

/// The one way this file starts the claudecat binary: `CORT_BIN` names nothing under `dir`
/// (a test that wants a cort sets its own afterwards), never the machine's real one, and the
/// background fleet push is off, so no run pushes this machine's row.
fn claudecat_command(dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_claudecat"));
    cmd.env("CORT_BIN", dir.join("missing-cort"))
        .env("CLAUDECAT_FLEET_AUTOPUSH", "0");
    cmd
}

#[test]
fn memory_commands_delegate_to_cort_without_echoing_a_private_query_on_launch_failure() {
    let t = common::Tmp(common::temp_dir());
    let result = claudecat_command(&t.0)
        .args([
            "memory",
            "recall",
            "private deployment",
            "--harness",
            "codex",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("cannot run cort memory"), "{stderr}");
    assert!(!stderr.contains("private deployment"));
}

/// ClaudeCat no longer parses these verbs at all; they reach cort only because `main()` forwards
/// them before clap runs. A verb that stopped forwarding would fail in clap instead, with a
/// different message, so every ledger verb is checked rather than recall alone.
#[test]
fn every_ledger_verb_forwards_to_cort() {
    let t = common::Tmp(common::temp_dir());
    for verb in [
        "configure",
        "sync",
        "status",
        "import-legacy",
        "record",
        "resolve",
        "recall",
    ] {
        let result = claudecat_command(&t.0)
            .args(["memory", verb])
            .output()
            .unwrap();
        assert!(!result.status.success(), "{verb}");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("cannot run cort memory"),
            "{verb}: {stderr}"
        );
    }
}

/// `memory --help` used to forward too, so it printed cort's help and hid the verb only
/// ClaudeCat answers. It is answered here and points at cort for the rest; a verb's own `--help`
/// still forwards, because that verb's options live in cort.
#[test]
fn memory_help_is_answered_here_and_names_cort_for_the_ledger_verbs() {
    let t = common::Tmp(common::temp_dir());
    for spelling in ["--help", "-h", "help"] {
        let result = claudecat_command(&t.0)
            .args(["memory", spelling])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success(),
            "{spelling}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        // ClaudeCat's own help, not cort's: its usage line names this program.
        assert!(
            stdout.contains("Usage: claudecat memory"),
            "{spelling}: {stdout}"
        );
        assert!(stdout.contains("eval-report"), "{spelling}: {stdout}");
        assert!(
            stdout.contains("cort memory --help"),
            "{spelling}: {stdout}"
        );
    }
    let verb_help = claudecat_command(&t.0)
        .args(["memory", "recall", "--help"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&verb_help.stderr).contains("cannot run cort memory"));
}

/// `memory usage` is not a verb ClaudeCat answers any more (#5950): like every other ledger
/// verb it goes through the forwarder, which hands cort the arguments as they came, and cort's
/// exit code is ClaudeCat's.
#[test]
fn memory_usage_is_forwarded_to_cort_as_it_came_and_with_corts_exit_code() {
    let t = common::Tmp(common::temp_dir());
    let (cort, calls) = common::fake_cort(&t.0);
    let result = claudecat_command(&t.0)
        .env("CORT_BIN", &cort)
        .args(["memory", "usage", "--days", "7", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        calls_of(&calls),
        "memory\nusage\n--days\n7\n--json\n",
        "the fake cort did not receive the verb as it came"
    );
    assert_eq!(
        result.status.code(),
        Some(7),
        "cort's exit code is ClaudeCat's"
    );
}

/// `memory help <X>` used to be answered by clap, which knows none of cort's verbs, so it
/// refused them (`record` on main too, `usage` since #5950). The help of a forwarded verb is
/// cort's to give: cort is asked for it as `memory <X> --help`, and its exit code comes back.
#[test]
fn memory_help_of_a_forwarded_verb_asks_cort_for_that_verbs_help() {
    for verb in ["record", "usage", "sync"] {
        let t = common::Tmp(common::temp_dir());
        let (cort, calls) = common::fake_cort(&t.0);
        let result = claudecat_command(&t.0)
            .env("CORT_BIN", &cort)
            .args(["memory", "help", verb])
            .output()
            .unwrap();
        assert_eq!(
            calls_of(&calls),
            format!("memory\n{verb}\n--help\n"),
            "`memory help {verb}` did not reach cort"
        );
        assert_eq!(result.status.code(), Some(7), "`memory help {verb}`");
    }
}

/// What follows the verb is cort's too (`memory help record --key K` asks about `--key`): it
/// goes after the `--help`, in the order it came.
#[test]
fn memory_help_of_a_forwarded_verb_keeps_what_follows_the_verb() {
    let t = common::Tmp(common::temp_dir());
    let (cort, calls) = common::fake_cort(&t.0);
    let result = claudecat_command(&t.0)
        .env("CORT_BIN", &cort)
        .args([
            "memory", "help", "record", "--key", "k", "--claim", "a claim",
        ])
        .output()
        .unwrap();
    assert_eq!(
        calls_of(&calls),
        "memory\nrecord\n--help\n--key\nk\n--claim\na claim\n",
        "what followed the verb did not reach cort"
    );
    assert_eq!(result.status.code(), Some(7));
}

/// The help ClaudeCat gives itself is not cort's business: the help of `memory`, in its three
/// spellings, and of the one verb ClaudeCat answers, `eval-report`. A flag where the verb would
/// be names no verb, so it stays here as well.
#[test]
fn memory_help_of_memory_itself_and_of_eval_report_stays_here() {
    for (args, answers) in [
        (vec!["memory", "help"], "Usage: claudecat memory"),
        (vec!["memory", "--help"], "Usage: claudecat memory"),
        (vec!["memory", "-h"], "Usage: claudecat memory"),
        (
            vec!["memory", "help", "eval-report"],
            "Usage: claudecat memory eval-report",
        ),
    ] {
        let t = common::Tmp(common::temp_dir());
        let (cort, calls) = common::fake_cort(&t.0);
        let result = claudecat_command(&t.0)
            .env("CORT_BIN", &cort)
            .args(&args)
            .output()
            .unwrap();
        assert!(!calls.exists(), "{args:?}: cort was called");
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(stdout.contains(answers), "{args:?}: {stdout}");
    }
    for flag in ["-h", "--help"] {
        let t = common::Tmp(common::temp_dir());
        let (cort, calls) = common::fake_cort(&t.0);
        claudecat_command(&t.0)
            .env("CORT_BIN", &cort)
            .args(["memory", "help", flag])
            .output()
            .unwrap();
        assert!(!calls.exists(), "`memory help {flag}`: cort was called");
    }
}
