//! claudecat 自己的每機資料目錄（XDG Data Home 慣例）：`fleet push` 的一次一分鐘戳記、
//! 巡檢的結果檔等 derived 資料放這裡，不進 repo；repo 內的 CLAUDE.md/AGENTS.md 只放手寫規則。
//! 這是 claudecat 唯一寫「自己資料」的地方。
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// 資料根目錄：`CLAUDECAT_DATA_DIR` > `${XDG_DATA_HOME:-$HOME/.local/share}/claudecat`。
/// 空字串視同未設；HOME 也缺席時退回相對路徑 `.claudecat`。
pub fn data_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("CLAUDECAT_DATA_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("claudecat");
        }
    }
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h).join(".local/share/claudecat"),
        _ => PathBuf::from(".claudecat"),
    }
}

/// 原子寫入：create_dir_all + 同目錄唯一 tmp（`claudecat.<pid>.<nanos>.tmp`）+ fsync + rename。
/// 目標是 claudecat 自有檔（HOME 下、永不 symlink）。
/// 任一步失敗（建立、寫入、同步或 rename）都不留 tmp：
/// stamp 與 note 檔每分鐘重寫一次，失敗留一個會把資料目錄填滿沒人讀的殘檔。
pub fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "claudecat.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let written = {
        use std::io::Write;
        (|| -> io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(content.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })()
    };
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    // A rename that fails (the target is a directory, say) likewise leaves no temporary
    // file behind.
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &std::path::Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// A rename that fails -- here the target is an existing directory, which no file can be
    /// renamed over -- is an error, and the temporary file it wrote is removed, not left in
    /// the directory beside the target.
    #[test]
    fn a_failed_rename_removes_the_temporary_file() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("fleet-push-failed");
        fs::create_dir(&target).unwrap();
        assert!(write_atomic(&target, "x\n").is_err());
        assert_eq!(names(t.path()), vec!["fleet-push-failed".to_owned()]);
        assert!(target.is_dir());
    }

    /// The directory a child process is told to write into (`a_failed_write_removes...`
    /// below): its presence means this process is that child.
    const WRITE_FAIL_DIR_ENV: &str = "CLAUDECAT_TEST_WRITE_FAIL_DIR";

    /// A write that fails leaves no temporary file behind, exactly as a failed rename
    /// does. The file-size limit is process-wide, so it is set in a re-executed copy of
    /// this test binary (`--exact`, told the directory by environment).
    #[test]
    fn a_failed_write_removes_the_temporary_file() {
        if let Some(dir) = std::env::var_os(WRITE_FAIL_DIR_ENV) {
            // SAFETY: `signal` and `setrlimit` have no preconditions beyond valid
            // arguments; both act on this (child) process only.
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                let limit = libc::rlimit {
                    rlim_cur: 1024,
                    rlim_max: 1024,
                };
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
            }
            let target = PathBuf::from(dir).join("fleet-push-failed");
            assert!(
                write_atomic(&target, &"x".repeat(8192)).is_err(),
                "the capped write must fail"
            );
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "data_dir::tests::a_failed_write_removes_the_temporary_file",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(WRITE_FAIL_DIR_ENV, t.path())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success(),
            "the write-failure helper failed:\n{text}"
        );
        assert!(
            names(t.path()).is_empty(),
            "a failed write left files behind"
        );
    }

    /// The ordinary path still lands whole.
    #[test]
    fn a_file_is_written_and_no_temporary_stays() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("fleet-last-push");
        write_atomic(&target, "123\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "123\n");
        assert_eq!(names(t.path()), vec!["fleet-last-push".to_owned()]);
    }
}
