//! Bounded per-machine receipts, independent of the shared last-wake row.
use crate::{data_dir, fleet_cmd as cmd, fleet_ops};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

#[derive(Default, Serialize, Deserialize, Debug)]
pub(crate) struct Receipt {
    pub started: String,
    pub ended: String,
    pub woke_at: Option<String>,
    pub recorded: bool,
    pub ensure: Option<i32>,
    pub ssh: String,
    pub transition: Option<String>,
}

fn read(path: &Path) -> io::Result<Vec<Receipt>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e),
    }
}

pub(crate) fn append(dir: &Path, mut r: Receipt) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let _lock = crate::fleet_ensure::take_lock(&dir.join("wake-history.lock"))?
        .ok_or_else(|| io::Error::other("history busy"))?;
    let file = dir.join("wake-history.json");
    let mut rows = read(&file)?;
    if let Some(last) = rows
        .iter()
        .find(|x| matches!(x.ssh.as_str(), "listening" | "stopped"))
    {
        if last.ssh != r.ssh && matches!(r.ssh.as_str(), "listening" | "stopped") {
            r.transition = Some(
                if r.ssh == "listening" {
                    "recovered"
                } else {
                    "lost"
                }
                .into(),
            );
        }
    }
    rows.insert(0, r);
    rows.truncate(256);
    data_dir::write_atomic(&file, &serde_json::to_string(&rows)?)
}

#[derive(clap::Args)]
pub struct History {
    #[arg(long, default_value = ".")]
    host: String,
    #[arg(long,default_value_t=10,value_parser=clap::value_parser!(u32).range(1..=100))]
    limit: u32,
    #[arg(long)]
    json: bool,
}

impl History {
    pub fn run(self) -> i32 {
        fleet_ops::finish(self.show())
    }
    fn show(self) -> Result<(), String> {
        let host = cmd::host_arg(&self.host)?;
        let mut rows: Vec<Receipt> = if host == cmd::host_arg(".")? {
            read(&data_dir::data_dir().join("wake-history.json")).map_err(|e| e.to_string())?
        } else {
            let out=fleet_ops::query(&host,&format!("exec \"$HOME/.cargo/bin/claudecat\" fleet wake-timer history --json --limit {}",self.limit))?;
            serde_json::from_str(&out).map_err(|_| "invalid history response")?
        };
        rows.truncate(self.limit as usize);
        if self.json {
            println!("{}", serde_json::to_string(&rows).unwrap());
        } else {
            if rows.is_empty() {
                println!("{host}: no wake rounds recorded locally");
            }
            for r in rows {
                let line = format!(
                    "{host} {} .. {} wake={} recorded={} ensure={} ssh={} {}",
                    r.started,
                    r.ended,
                    r.woke_at.as_deref().unwrap_or("-"),
                    r.recorded,
                    r.ensure
                        .map_or_else(|| "not-started".into(), |v| v.to_string()),
                    r.ssh,
                    r.transition.unwrap_or_default()
                );
                println!("{}", crate::fleet_sessions::printable(&line));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transitions_skip_unknown_and_keep_ensure_failure() {
        let tmp = tempfile::tempdir().unwrap();
        for state in ["listening", "stopped", "unknown", "listening"] {
            append(
                tmp.path(),
                Receipt {
                    ssh: state.into(),
                    ensure: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let rows = read(&tmp.path().join("wake-history.json")).unwrap();
        assert_eq!(rows[0].transition.as_deref(), Some("recovered"));
        assert_eq!(rows[1].transition, None);
        assert_eq!(rows[2].transition.as_deref(), Some("lost"));
        assert_eq!(rows[3].ensure, Some(1));
    }
}
