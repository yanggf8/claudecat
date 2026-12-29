//! The one zsh setting `fleet config` keeps (#53). Claude Code runs its commands with the login
//! shell, and writes them as for bash: under zsh a variable is not split at its spaces, and a
//! glob that matches nothing ends the whole command. The setting is one line of `~/.zshenv`,
//! in force only under Claude Code. That file is each machine's own: a line is added at its
//! end where it is lacking, and nothing else in it is ever changed.

use std::io::{ErrorKind, Write};
use std::path::Path;

const COMMENT: &str =
    "# Claude Code 的指令用 bash 的習慣：變數照空格拆開、萬用字元找不到檔案時不報錯";
const SETTING: &str = "[[ -n $CLAUDECODE ]] && setopt sh_word_split no_nomatch";
/// How the file is named in the lines printed, and in the backup directory.
const NAME: &str = "~/.zshenv";
const BACKUP_NAME: &str = "zshenv";

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Ok,
    Missing,
    /// The login shell is another one; its name, or that it cannot be told.
    NotApplicable(String),
}

impl State {
    pub fn line(&self) -> String {
        match self {
            State::Ok => format!("{NAME}: ok"),
            State::Missing => format!("{NAME}: missing"),
            State::NotApplicable(shell) => {
                format!("{NAME}: not applicable (login shell: {shell})")
            }
        }
    }
}

/// `shell` is `$SHELL`. The setting is there when a line of the file is it, not commented out.
pub fn state(home: &Path, shell: Option<&str>) -> Result<State, String> {
    let name = shell.and_then(|s| Path::new(s).file_name()?.to_str());
    if name != Some("zsh") {
        let name = name.map_or("unknown".to_owned(), crate::fleet_sessions::printable);
        return Ok(State::NotApplicable(name));
    }
    match std::fs::read(home.join(".zshenv")) {
        Ok(bytes) => {
            let has = bytes
                .split(|b| *b == b'\n')
                .any(|line| line.trim_ascii() == SETTING.as_bytes());
            Ok(if has { State::Ok } else { State::Missing })
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(State::Missing),
        Err(e) => Err(format!("{NAME}: {e}")),
    }
}

/// Add the setting where it is lacking; the line to print. The file as it was is copied to
/// `backup_dir` first, with its permissions: it may hold what others are not to read.
pub fn install(home: &Path, shell: Option<&str>, backup_dir: &Path) -> Result<String, String> {
    match state(home, shell)? {
        State::Ok => return Ok(format!("{NAME}: unchanged")),
        other @ State::NotApplicable(_) => return Ok(other.line()),
        State::Missing => {}
    }
    let target = home.join(".zshenv");
    if target.is_symlink() {
        return Err(format!(
            "{NAME} is a link, and would be written through it; add this line to it by hand: {SETTING}"
        ));
    }
    let failed = |e: std::io::Error| format!("{NAME}: {e}");
    let (gap, said) = match std::fs::read(&target) {
        Ok(old) => {
            let backup = backup_dir.join(BACKUP_NAME);
            std::fs::create_dir_all(backup_dir).map_err(failed)?;
            std::fs::copy(&target, &backup).map_err(failed)?;
            let gap = match old.last() {
                None => "",
                Some(b'\n') => "\n",
                Some(_) => "\n\n",
            };
            (
                gap,
                format!("backed up to {} and added to", backup.display()),
            )
        }
        Err(e) if e.kind() == ErrorKind::NotFound => ("", "installed".to_owned()),
        Err(e) => return Err(failed(e)),
    };
    // appended in one write: what is there is never rewritten
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&target)
        .and_then(|mut f| f.write_all(format!("{gap}{COMMENT}\n{SETTING}\n").as_bytes()))
        .map_err(failed)?;
    Ok(format!("{NAME}: {said}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const ZSH: Option<&str> = Some("/usr/bin/zsh");

    #[test]
    fn a_file_that_lacks_it_keeps_every_byte_and_gets_it_once() {
        for old in [
            "",
            "export A=1\n",
            "export A=1",
            "#[[ -n $CLAUDECODE ]]\n\n",
        ] {
            let home = tempfile::tempdir().unwrap();
            let h = home.path();
            let file = h.join(".zshenv");
            fs::write(&file, old).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(state(h, ZSH).unwrap(), State::Missing);
            let backups = h.join("backups/one");
            let said = install(h, ZSH, &backups).unwrap();
            assert!(said.contains("added to"), "{said}");
            let new = fs::read_to_string(&file).unwrap();
            assert!(new.starts_with(old), "{new}");
            assert!(new.ends_with(&format!("{COMMENT}\n{SETTING}\n")), "{new}");
            let backup = backups.join(BACKUP_NAME);
            assert_eq!(fs::read_to_string(&backup).unwrap(), old);
            for f in [&file, &backup] {
                assert_eq!(fs::metadata(f).unwrap().permissions().mode() & 0o777, 0o600);
            }
            assert_eq!(state(h, ZSH).unwrap(), State::Ok);
            let again = install(h, ZSH, &h.join("backups/two")).unwrap();
            assert!(again.ends_with("unchanged"), "{again}");
            assert_eq!(fs::read_to_string(&file).unwrap(), new);
            assert!(!h.join("backups/two").exists());
        }
    }

    #[test]
    fn it_is_made_where_there_is_no_file_and_left_alone_for_another_shell() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        for (shell, named) in [(Some("/bin/bash"), "bash"), (None, "unknown")] {
            let said = install(h, shell, &h.join("b")).unwrap();
            assert_eq!(
                said,
                format!("{NAME}: not applicable (login shell: {named})")
            );
            assert!(!h.join(".zshenv").exists());
        }
        assert_eq!(
            install(h, ZSH, &h.join("b")).unwrap(),
            format!("{NAME}: installed")
        );
        assert_eq!(state(h, ZSH).unwrap(), State::Ok);
        assert!(!h.join("b").exists());
    }

    #[test]
    fn a_setting_commented_out_does_not_count_and_a_link_is_not_written_through() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let real = h.join("dotfiles");
        fs::write(&real, format!("# {SETTING}\n")).unwrap();
        std::os::unix::fs::symlink(&real, h.join(".zshenv")).unwrap();
        assert_eq!(state(h, ZSH).unwrap(), State::Missing);
        assert!(install(h, ZSH, &h.join("b"))
            .unwrap_err()
            .contains("is a link"));
        assert_eq!(fs::read_to_string(&real).unwrap(), format!("# {SETTING}\n"));
        fs::write(&real, format!("  {SETTING}\n")).unwrap();
        assert_eq!(state(h, ZSH).unwrap(), State::Ok);
    }

    /// The setting does what it is for, where this machine has a zsh to ask.
    #[test]
    fn zsh_splits_and_keeps_an_unmatched_glob_only_under_claude_code() {
        let home = tempfile::tempdir().unwrap();
        install(home.path(), ZSH, &home.path().join("b")).unwrap();
        let ask = |claude: bool| {
            let mut zsh = std::process::Command::new("zsh");
            zsh.args(["-c", "c='a b'; set -- $c; echo $#; echo /nonexist/*.zzz"])
                .env_remove("ZDOTDIR")
                .env_remove("CLAUDECODE")
                .env("HOME", home.path());
            if claude {
                zsh.env("CLAUDECODE", "1");
            }
            zsh.output()
        };
        let Ok(under) = ask(true) else {
            return;
        };
        assert_eq!(
            String::from_utf8_lossy(&under.stdout),
            "2\n/nonexist/*.zzz\n"
        );
        let plain = ask(false).unwrap();
        assert_eq!(String::from_utf8_lossy(&plain.stdout), "1\n");
        assert!(!plain.status.success());
    }
}
