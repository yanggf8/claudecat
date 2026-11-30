mod common;

use std::fs;

/// 暫時覆寫環境變數，drop 時還原（避免污染其他並行測試）
struct EnvVarGuard(String, Option<String>);
impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.1 {
            Some(v) => std::env::set_var(&self.0, v),
            None => std::env::remove_var(&self.0),
        }
    }
}

/// 序列化這個 test binary 裡所有讀寫 process-global env（CLAUDECAT_DATA_DIR、XDG_DATA_HOME、
/// HOME）的測試，避免 cargo 平行測試互相踩環境變數。
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn data_dir_honors_env_override_and_xdg_default() {
    let _lock = env_lock();
    let home = common::temp_dir();
    let xdg = home.join("xdg-data");
    let over = home.join("override");
    let _g1 = EnvVarGuard(
        "CLAUDECAT_DATA_DIR".to_string(),
        std::env::var("CLAUDECAT_DATA_DIR").ok(),
    );
    let _g2 = EnvVarGuard(
        "XDG_DATA_HOME".to_string(),
        std::env::var("XDG_DATA_HOME").ok(),
    );
    let _g3 = EnvVarGuard("HOME".to_string(), std::env::var("HOME").ok());
    std::env::set_var("CLAUDECAT_DATA_DIR", &over);
    assert_eq!(claudecat::data_dir::data_dir(), over, "覆寫優先");
    std::env::remove_var("CLAUDECAT_DATA_DIR");
    std::env::set_var("XDG_DATA_HOME", &xdg);
    assert_eq!(
        claudecat::data_dir::data_dir(),
        xdg.join("claudecat"),
        "XDG_DATA_HOME 次之"
    );
    std::env::remove_var("XDG_DATA_HOME");
    std::env::set_var("HOME", &home);
    assert_eq!(
        claudecat::data_dir::data_dir(),
        home.join(".local/share/claudecat"),
        "預設落在 HOME 下"
    );
}

/// `fleet push` 的戳記等自有檔經此寫入：整檔換掉，同目錄不留 tmp。
#[test]
fn write_atomic_replaces_the_file_and_leaves_no_temp_file() {
    let dir = common::temp_dir();
    let path = dir.join("nested").join("stamp");
    claudecat::data_dir::write_atomic(&path, "first\n").unwrap();
    claudecat::data_dir::write_atomic(&path, "second\n").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
    let left: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        left,
        vec![std::ffi::OsString::from("stamp")],
        "the tmp file is renamed away"
    );
}

/// host 探測在這台機器上要拿得到名字——macOS 沒有 /etc/hostname，
/// 靠 `hostname` 指令退路；拿不到就會被記成 unknown。
#[test]
fn host_resolves_on_this_machine() {
    let host = claudecat::host::resolve_host()
        .expect("host probe returned None: neither /etc/hostname nor `hostname` answered");
    assert!(!host.is_empty());
    assert!(!host.contains('\n'), "trim 過的名字不該帶換行");
}
