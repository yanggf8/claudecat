//! Independent evidence: the local TCP listener and a patrol's actual SSH session.
//! Never infer a stopped daemon from an unsuccessful remote command.
use crate::fleet_sessions::{check_key, parse_notify, split_ssh};
use crate::fleet_store::{Http, Store};
use crate::fleet_wake::{Board, Llm4cc};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(crate) fn port(ssh: &str) -> Result<u16, String> {
    split_ssh(ssh)
        .map(|(_, _, port)| port.unwrap_or(22) as u16)
        .ok_or_else(|| "invalid SSH address".to_owned())
}

fn listener(table: &str, port: u16) -> Result<bool, String> {
    let mut lines = table.lines();
    if !lines.next().is_some_and(|s| s.contains("local_address")) {
        return Err("missing TCP header".into());
    }
    for line in lines {
        let mut fields = line.split_whitespace();
        let local = fields
            .nth(1)
            .and_then(|s| s.split_once(':'))
            .and_then(|(_, hex)| u16::from_str_radix(hex, 16).ok())
            .ok_or("invalid TCP address")?;
        fields.next();
        let state = fields.next().ok_or("missing TCP state")?;
        if local == port && state == "0A" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn listening(port: u16) -> Result<bool, String> {
    for file in ["/proc/net/tcp", "/proc/net/tcp6"] {
        match std::fs::read_to_string(file) {
            Ok(s) if listener(&s, port)? => return Ok(true),
            Ok(_) => (),
            Err(e) if file.ends_with('6') && e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("{file}: {e}")),
        }
    }
    Ok(false)
}

pub(crate) enum Check {
    Listener(u16),
    Patrol,
}

pub(crate) struct Reporter<'a, 's, H: Http> {
    pub store: &'a Store<'s, H>,
    pub board: &'a dyn Board,
    pub watcher: &'a (String, String),
    pub me: &'a str,
}

impl<H: Http> Reporter<'_, '_, H> {
    // Like patrol sleep notices, advance only after delivery. A board outage
    // leaves the transition eligible on the next observation.
    pub fn observe(
        &self,
        host: &str,
        check: Check,
        up: bool,
        at: u64,
        expired: impl Fn() -> bool,
    ) -> Result<(), String> {
        check_key("host", host)?;
        let (kind, detail) = match check {
            Check::Listener(p) => (
                "listen",
                if up {
                    format!("TCP {p} 已恢復監聽")
                } else {
                    format!("TCP {p} 未監聽，請檢查 sshd。啟動指令 sudo service ssh start")
                },
            ),
            Check::Patrol => (
                "patrol",
                if up {
                    format!("從 {} 的 SSH 連線已恢復", self.me)
                } else {
                    format!(
                        "從 {} 無法完成 SSH 驗證，請檢查網路、登入權限及 sshd",
                        self.me
                    )
                },
            ),
        };
        let key = format!("ssh_alert:{kind}:{host}");
        let was_down = self.store.setting(&key)?.is_some();
        let is_down = !up;
        if was_down == is_down || expired() {
            return Ok(());
        }
        let when = crate::fleet::rfc3339_utc(at);
        self.board.post(
            &self.watcher.0,
            &self.watcher.1,
            &format!("claudecat@{}", self.me),
            &format!("[SSH] {host} {when} {detail}"),
        )?;
        if up {
            self.store.remove_setting(&key)?;
        } else {
            self.store.set_setting(&key, "down", &when)?;
        }
        Ok(())
    }
}

// Allow a full patrol interval. A later wake record cannot explain a previous failure.
pub(crate) fn fresh(recorded_at: &str, probe: u64) -> bool {
    crate::fleet_view::parse_rfc3339_utc(recorded_at)
        .and_then(|t| probe.checked_sub(t))
        .is_some_and(|age| age <= 11 * 60)
}

fn local(host: &str, observation: &std::sync::OnceLock<bool>) -> Result<(), String> {
    let start = Instant::now();
    let store = crate::fleet_cmd::open_store()?;
    let row = store
        .list_hosts()?
        .iter()
        .find(|h| h.host == host)
        .and_then(|h| h.row())
        .ok_or("no usable fleet hosts entry")?;
    let port = port(&row.ssh)?;
    let up = listening(port)?;
    let _ = observation.set(up);
    let now = crate::gate::unix_now();
    if !up {
        eprintln!("fleet wake-timer: SSH port {port} is not listening");
    }
    let Some(value) = store.setting(crate::fleet_settings::PATROL_NOTIFY)? else {
        return Ok(());
    };
    let watcher = parse_notify(&value)?;
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME unset")?);
    let board = Llm4cc {
        program: std::env::var_os("CLAUDECAT_LLM4CC")
            .filter(|v| {
                !v.is_empty() && std::env::var("CLAUDECAT_TEST_SEAMS").as_deref() == Ok("1")
            })
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(crate::fleet_wake::LLM4CC)),
        search: vec![home.join(".local/bin"), home.join(".cargo/bin")],
    };
    Reporter {
        store: &store,
        board: &board,
        watcher: &watcher,
        me: host,
    }
    .observe(host, Check::Listener(port), up, now, || {
        start.elapsed() >= Duration::from_secs(20)
    })
}

// Always after ensure. Leave room for llm4cc's 30s deadline and the receipt.
pub(crate) const CHECK_LIMIT: Duration = Duration::from_secs(60);

pub(crate) fn after_round(host: String, warn: &dyn Fn(&str)) -> String {
    let result = std::sync::Arc::new(std::sync::OnceLock::new());
    let value = result.clone();
    let limit = CHECK_LIMIT;
    match crate::fleet_cmd::run_phase("SSH check", limit, limit, move || local(&host, &value)) {
        Ok(Ok(())) => (),
        Ok(Err(e)) => warn(&format!(
            "fleet wake-timer: SSH check: {}",
            crate::fleet_sessions::printable(&e)
        )),
        Err(_) => warn("fleet wake-timer: SSH check did not finish"),
    }
    match result.get() {
        Some(true) => "listening",
        Some(false) => "stopped",
        None => "unknown",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listener_uses_configured_local_port_and_listen_state() {
        assert_eq!(port("user@jade").unwrap(), 22);
        assert_eq!(port("user@nuc:2222").unwrap(), 2222);
        assert!(port("user@nuc:0").is_err());
        let table="sl local_address rem_address st\n0: 00000000:0016 00000000:0000 01\n1: 00000000000000000000000000000000:08AE 00000000:0016 0A";
        assert!(!listener(table, 22).unwrap());
        assert!(listener(table, 2222).unwrap());
        assert!(listener("", 22).is_err());
        assert!(listener("sl local_address rem_address st\n0: bad", 22).is_err());
    }
    #[test]
    fn fresh_only_after_wake() {
        let t = "2026-12-16T03:00:00Z";
        let now = crate::fleet_view::parse_rfc3339_utc(t).unwrap();
        assert!(!fresh(t, now - 1));
        assert!(fresh(t, now + 630));
        assert!(!fresh(t, now + 1800));
        assert!(!fresh("bad", now));
    }
}
