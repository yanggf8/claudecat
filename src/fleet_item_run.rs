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
        if [
            board,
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
        let item = match with_store("items run", |s| {
            coord::get_item(s, &self.squad, &self.source, &self.reference)
        }) {
            Ok(Some(i)) if i.status != coord::ItemStatus::Accepted => i,
            _ => {
                eprintln!("cannot confirm open coordinator item; command not started");
                return 2;
            }
        };
        let code = match Command::new(&self.command[0])
            .args(&self.command[1..])
            .status()
        {
            Ok(status) => status.code().unwrap_or(128),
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
        let stored = with_store("items run", |s| {
            coord::append_receipt(s, &item, &receipt, next, now)
        })
        .is_ok();
        let body = format!(
            "Re #{} {receipt} coordinator_verified={stored} next={next}",
            self.reference
        );
        // aib emits the JSON id only after it has read back the same body.
        let id = match run_bounded(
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
        ) {
            BoundedOutcome::Ran(status, out) if status.success() => {
                serde_json::from_str::<serde_json::Value>(&out)
                    .ok()
                    .and_then(|v| v["id"].as_u64())
                    .filter(|id| *id > 0)
            }
            _ => None,
        };
        let notified = id.is_some();
        eprintln!("{body} board_id={id:?}");
        if !stored || !notified {
            eprintln!(
                "Check both destinations before retrying a report. Do not rerun the job to resend."
            );
        }
        outcome(code, stored, notified)
    }
}

#[cfg(test)]
mod tests {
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
