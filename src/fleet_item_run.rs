//! Explicitly opted-in command completion. Never forward a command line, logs or credentials.
use crate::{
    fleet_cmd::with_store,
    fleet_coordinator as coord,
    fleet_tmux::{run_bounded, BoundedOutcome},
};
use std::{process::Command, time::Duration};

#[derive(clap::Args)]
pub struct ReportRun {
    #[arg(long,value_parser=crate::fleet_sessions::parse_squad)]
    squad: String,
    /// aib:BOARD
    #[arg(long)]
    source: String,
    #[arg(long = "ref")]
    reference: String,
    /// Explicit board recipient
    #[arg(long)]
    to: String,
    #[arg(long)]
    author: String,
    /// Public stage label, e.g. revision and test suite
    #[arg(long)]
    stage: String,
    /// Next step on success
    #[arg(long)]
    next: String,
    #[arg(last=true,required=true,num_args=1..)]
    command: Vec<std::ffi::OsString>,
}

/// A board name that can be handed to `aib post` as its board argument: a
/// leading `-` would be read as a flag.
fn board_is_valid(board: &str) -> bool {
    !board.trim().is_empty()
        && !board.starts_with('-')
        && !board.chars().any(char::is_control)
        && board.len() <= 512
}

/// The static category of a refused pre-check, where the item cannot be run:
/// the store could not be read, there is no such item, or it is already
/// accepted. `None` is a confirmed open item. Raw store errors never surface.
fn precheck_category<T>(
    result: &Result<Option<T>, String>,
    is_accepted: impl Fn(&T) -> bool,
) -> Option<&'static str> {
    match result {
        Err(_) => Some("store_failed"),
        Ok(None) => Some("item_not_found"),
        Ok(Some(item)) if is_accepted(item) => Some("item_accepted"),
        Ok(Some(_)) => None,
    }
}

/// The board id `aib post --json` read back, where it carried a positive one.
fn parse_board_id(stdout: &str) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(stdout)
        .ok()
        .and_then(|v| v["id"].as_u64())
        .filter(|id| *id > 0)
}

/// The static category of a failed board post: `None` where `stdout` is a
/// successful run's output carrying a board id, `aib_bad_json` where a
/// successful run's output carried none, and `aib_unreachable` where there was
/// no successful run at all. Raw board output never surfaces.
fn aib_failure_category(success_stdout: Option<&str>) -> Option<&'static str> {
    match success_stdout {
        Some(stdout) if parse_board_id(stdout).is_some() => None,
        Some(_) => Some("aib_bad_json"),
        None => Some("aib_unreachable"),
    }
}

/// The board body: `next` is the confirmed stored next step (or `unknown`
/// where none could be confirmed), never the caller's unconfirmed value.
fn receipt_body(reference: &str, receipt: &str, verified: bool, next: &str) -> String {
    format!("Re #{reference} {receipt} coordinator_verified={verified} next={next}")
}

/// The child's exit code, or 128 + its signal where one ended it.
fn child_exit_code(status: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(128)
}

fn outcome(code: i32, stored: bool, notified: bool) -> i32 {
    if code != 0 {
        code
    } else if stored && notified {
        0
    } else {
        74
    }
}

impl ReportRun {
    pub fn run(self) -> i32 {
        let Some(board) = self.source.strip_prefix("aib:") else {
            eprintln!("expected aib:BOARD");
            return 2;
        };
        if !board_is_valid(board)
            || [
                &self.to,
                &self.author,
                &self.reference,
                &self.stage,
                &self.next,
            ]
            .iter()
            .any(|v| v.trim().is_empty() || v.chars().any(char::is_control) || v.len() > 512)
        {
            eprintln!("invalid board or report field");
            return 2;
        }
        let precheck = with_store("items run", |s| {
            coord::get_item(s, &self.squad, &self.source, &self.reference)
        });
        if let Some(category) =
            precheck_category(&precheck, |i| i.status == coord::ItemStatus::Accepted)
        {
            eprintln!(
                "cannot confirm open coordinator item; command not started category={category}"
            );
            return 2;
        }
        let item = precheck.ok().flatten().expect("a confirmed open item");
        let code = match Command::new(&self.command[0])
            .args(&self.command[1..])
            .status()
        {
            Ok(status) => child_exit_code(&status),
            Err(_) => 127,
        };
        let now = crate::gate::unix_now() as i64;
        let next = if code == 0 {
            &self.next
        } else {
            "Check stage failure before continuing"
        };
        let receipt = format!(
            "{} {} exit={} at={} pid={}",
            self.author,
            self.stage,
            code,
            now,
            std::process::id()
        );
        // `Append` hands back the stored next step it read back; where the
        // receipt cannot be confirmed the body says `unknown` and the
        // verified flag stands false — never the caller's unconfirmed value.
        let (stored, confirmed_next) = match with_store("items run", |s| {
            coord::append_receipt(s, &item, &receipt, next, now)
        }) {
            Ok(stored_next) => (true, stored_next.unwrap_or_default()),
            Err(_) => (false, "unknown".to_owned()),
        };
        let body = receipt_body(&self.reference, &receipt, stored, &confirmed_next);
        // aib emits the JSON id only after it has read back the same body.
        let post = run_bounded(
            "aib",
            &[
                "post",
                board,
                "--to",
                &self.to,
                "--author",
                &self.author,
                "--body",
                &body,
                "--json",
            ],
            Duration::from_secs(30),
        );
        let success_stdout = match &post {
            BoundedOutcome::Ran(status, out) if status.success() => Some(out.as_str()),
            _ => None,
        };
        let id = success_stdout.and_then(parse_board_id);
        let notified = id.is_some();
        eprintln!("{body} board_id={id:?}");
        if !stored || !notified {
            let mut categories = Vec::new();
            if !stored {
                categories.push("receipt_not_confirmed");
            }
            if let Some(category) = aib_failure_category(success_stdout) {
                categories.push(category);
            }
            eprintln!(
                "Check both destinations before retrying a report. Do not rerun the job to resend. category={}",
                categories.join(",")
            );
        }
        outcome(code, stored, notified)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_board_starting_with_a_dash_is_rejected() {
        assert!(!super::board_is_valid("-board"));
        assert!(!super::board_is_valid("-"));
        assert!(super::board_is_valid("agent-portal-tpm"));
        assert!(super::board_is_valid("board-1"));
        assert!(!super::board_is_valid(""));
        assert!(!super::board_is_valid("  "));
    }

    #[test]
    fn precheck_failures_get_static_categories_without_raw_errors() {
        let accepted = |v: &u8| *v == 9;
        let raw = "SECRET-TOKEN from the store".to_owned();
        let cat = |r: &Result<Option<u8>, String>| {
            super::precheck_category(r, accepted).unwrap_or("open")
        };
        assert_eq!(cat(&Err(raw.clone())), "store_failed");
        assert_eq!(cat(&Ok(None)), "item_not_found");
        assert_eq!(cat(&Ok(Some(9))), "item_accepted");
        assert_eq!(cat(&Ok(Some(1))), "open");
        assert!(!cat(&Err(raw)).contains("SECRET"));
    }

    #[test]
    fn aib_post_failures_get_static_categories() {
        assert_eq!(super::aib_failure_category(None), Some("aib_unreachable"));
        assert_eq!(
            super::aib_failure_category(Some("not json")),
            Some("aib_bad_json")
        );
        assert_eq!(
            super::aib_failure_category(Some(r#"{"id":0}"#)),
            Some("aib_bad_json")
        );
        assert_eq!(
            super::aib_failure_category(Some(r#"{"other":1}"#)),
            Some("aib_bad_json")
        );
        assert_eq!(super::aib_failure_category(Some(r#"{"id":42}"#)), None);
    }

    #[test]
    fn the_body_uses_the_confirmed_next_step_not_the_callers() {
        let body = super::receipt_body(
            "T-1",
            "worker done exit=0 at=1 pid=2",
            true,
            "coordinator next",
        );
        assert!(body.contains("coordinator_verified=true"), "{body}");
        assert!(body.ends_with("next=coordinator next"), "{body}");
        let body = super::receipt_body("T-1", "worker done exit=0 at=1 pid=2", false, "unknown");
        assert!(body.contains("coordinator_verified=false"), "{body}");
        assert!(body.ends_with("next=unknown"), "{body}");
        assert!(body.starts_with("Re #T-1 "), "{body}");
    }

    #[cfg(unix)]
    #[test]
    fn a_signalled_child_is_128_plus_the_signal() {
        let killed = std::process::Command::new("sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .unwrap();
        assert_eq!(super::child_exit_code(&killed), 143, "128 + SIGTERM(15)");
        let exited = std::process::Command::new("sh")
            .args(["-c", "exit 3"])
            .status()
            .unwrap();
        assert_eq!(super::child_exit_code(&exited), 3);
        let ok = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .status()
            .unwrap();
        assert_eq!(super::child_exit_code(&ok), 0);
    }

    #[test]
    fn child_status_wins_and_missing_receipts_are_visible() {
        for code in [1, 75, 127] {
            assert_eq!(super::outcome(code, true, true), code);
            assert_eq!(super::outcome(code, false, false), code);
        }
        assert_eq!(super::outcome(0, true, false), 74);
        assert_eq!(super::outcome(0, false, true), 74);
        assert_eq!(super::outcome(0, true, true), 0);
    }
}
