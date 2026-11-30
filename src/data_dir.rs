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
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}
