#![allow(dead_code)] // shared helpers: 不同 test binary 不一定用到全部
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// A stand-in for `cort`: it writes the arguments it was called with, one per line, to a file
/// and exits 7, so a test can read what reached cort and see whose exit code came back.
/// Returns the program, for `CORT_BIN`, and the file of its calls, which is not there until the
/// stand-in has run.
pub fn fake_cort(dir: &Path) -> (PathBuf, PathBuf) {
    let calls = dir.join("cort-calls");
    let bin = dir.join("cort");
    fs::write(
        &bin,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 7\n",
            calls.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, calls)
}

/// The one directory this test binary keeps its fixtures in, under the system temp dir
/// (`/tmp/claudecat-test-XXXXXX`): it goes when the process exits, a run that failed included,
/// as the test harness ends with a normal exit. A process that was killed or aborted leaves it.
static BASE: OnceLock<Mutex<Option<tempfile::TempDir>>> = OnceLock::new();

/// Registered with `atexit(3)`: nothing in here may panic.
extern "C" fn remove_base() {
    let base = BASE
        .get()
        .and_then(|base| base.lock().unwrap_or_else(|e| e.into_inner()).take());
    if let Some(base) = base {
        // the fixture of a test that stopped half-way may be a directory of this user's
        // that nobody may write to, and what is in it could not be removed then
        let _ = writable(base.path());
        let _ = base.close();
    }
}

/// The owner may read, write and search `dir`, and every directory under it.
fn writable(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(dir)?.permissions().mode();
    fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700))?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            writable(&entry.path())?;
        }
    }
    Ok(())
}

/// Where the fixtures of this test binary are made: made once, on the first call.
pub fn base_dir() -> PathBuf {
    let base = BASE.get_or_init(|| {
        // SAFETY: `atexit(3)` keeps the function for the rest of the process and calls it once,
        // at the exit; `remove_base` returns and takes nothing but the `BASE` it was made for.
        unsafe { libc::atexit(remove_base) };
        Mutex::new(Some(
            tempfile::Builder::new()
                .prefix("claudecat-test-")
                .tempdir()
                .unwrap(),
        ))
    });
    base.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .unwrap()
        .path()
        .to_path_buf()
}

/// A directory of this test's own, empty, under `base_dir`.
pub fn temp_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    // 純 nanos 會在平行測試同 tick 起跑時撞位（兩個 fixture 共用一個目錄、
    // 互相覆寫對方的檔案），疊一個進程內單調序號保證唯一。
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    let d = base_dir().join(format!("{nanos}{}", (seq << 20)));
    fs::create_dir_all(&d).unwrap();
    d
}

pub struct Tmp(pub PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}
