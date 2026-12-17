//! Shared by the fleet CLI and the standalone CI driver. The caller constructs
//! a closed vocabulary summary. Never forward arbitrary logs or judge prose.
use serde::Deserialize;
use std::{
    io::{self, Read, Write},
    os::unix::{io::AsRawFd, process::CommandExt},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Ok,
    Retryable,
    Attention,
    Block,
}
impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Retryable => "RETRYABLE",
            Self::Attention => "ATTENTION",
            Self::Block => "BLOCK",
        }
    }
}
#[derive(Deserialize)]
struct Answer {
    verdict: Verdict,
}

fn nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: fd is borrowed from a live child pipe. F_SETFL takes an int.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn command(path: &std::ffi::OsStr) -> Command {
    let mut cmd = Command::new(path);
    cmd.env_clear();
    for key in ["HOME", "PATH", "M4M_TABLE", "OPENROUTER_API_KEY"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

pub fn judge(mut cmd: Command, input: &str, budget: Duration) -> Option<Verdict> {
    if input.is_empty() || input.len() > 8192 {
        return None;
    }
    let deadline = Instant::now() + budget.min(Duration::from_secs(10));
    let mut child = cmd
        .arg("--json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let mut data = Vec::new();
    let result = (|| {
        let mut reader = child.stdout.take()?;
        let mut writer = child.stdin.take();
        nonblocking(&reader).ok()?;
        nonblocking(writer.as_ref()?).ok()?;
        let mut left = input.as_bytes();
        let mut eof = false;
        let mut buffer = [0; 4096];
        while Instant::now() < deadline {
            if let Some(stdin) = writer.as_mut() {
                match stdin.write(left) {
                    Ok(0) => return None,
                    Ok(n) => left = &left[n..],
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return None,
                }
                if left.is_empty() {
                    writer.take();
                }
            }
            if !eof {
                match reader.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        if data.len() + n > 65536 {
                            return None;
                        }
                        data.extend_from_slice(&buffer[..n]);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return None,
                }
            }
            if eof {
                if let Some(status) = child.try_wait().ok()? {
                    return (status.success() && left.is_empty()).then_some(());
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    })();
    // SAFETY: process_group(0) gave this invocation its own group. Also
    // terminate wrapper descendants that held pipes open or detached stdio.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = child.wait();
    result?;
    if data.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    serde_json::from_slice::<Answer>(&data)
        .ok()
        .map(|a| a.verdict)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn shell(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script, "fake"]);
        c
    }
    #[test]
    fn ilogpipe_only_returns_one_valid_verdict() {
        let run = |script: &str| judge(shell(script), "summary", Duration::from_secs(2));
        assert_eq!(
            run(
                r#"[ "$1" = --json ] && [ "$(cat)" = summary ] && echo '{"reason":"PRIVATE","verdict": "RETRYABLE"}'"#
            ),
            Some(Verdict::Retryable)
        );
        for json in [
            r#"["RETRYABLE"]"#,
            r#"{"verdict":"OK"} {}"#,
            r#"{"verdict":"ok"}"#,
            r#"{"verdict":"OK","verdict":"BLOCK"}"#,
            r#"{"verdict":"UNKNOWN"}"#,
            "garbage",
        ] {
            assert_eq!(run(&format!("cat >/dev/null; echo '{json}'")), None)
        }
        assert_eq!(
            run(r#"cat >/dev/null; echo '{"verdict":"OK"}'; exit 3"#),
            None
        );
        assert_eq!(
            run(r#"cat >/dev/null; printf '%65536s' ''; echo '{"verdict":"OK"}'"#),
            None
        );
        assert_eq!(
            judge(
                Command::new("/no/such/ilogpipe"),
                "x",
                Duration::from_secs(1)
            ),
            None
        );
        assert_eq!(
            judge(
                shell("cat >/dev/null"),
                &"x".repeat(8193),
                Duration::from_secs(1)
            ),
            None
        );
    }
    #[test]
    fn ilogpipe_times_out_even_if_a_grandchild_holds_stdout() {
        let start = Instant::now();
        assert_eq!(
            judge(shell("sleep 20 & exit 0"), "x", Duration::from_millis(100)),
            None
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
