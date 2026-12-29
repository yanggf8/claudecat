//! `claudecat fleet config install|status`: sync this machine's Claude config files
//! (`CLAUDE.md`, the two fleet agents, the CODER workflow skills under `skills/coder-*/` and
//! the `claudecat` skill) from the copies embedded in the binary (`config/claude/…` and
//! `skills/claudecat/` in the repo, embedded with `include_str!`).
//!
//! It also keeps one zsh setting in `~/.zshenv` ([`fleet_config_zsh`]).
//!
//! Beside that only the files in [`FILES`] are ever read or written. Deliberately out of scope:
//! `settings.json`, `settings.local.json`, `projects/` and everything else in the
//! config directory -- in particular the hooks, which cort owns (see README's boundary table).
//! Extra files are never deleted.
use crate::fleet_config_zsh;
use std::path::{Path, PathBuf};

/// `fleet config status` exit code when any synced file differs from the embedded copy or is
/// missing: drift a person (or a rollout check) should look at, in the style of
/// `fleet_wsl::NEEDS_PERSON_EXIT`.
pub const DRIFT_EXIT: i32 = 1;

/// One file `fleet config` syncs: its path relative to the claude config directory, and the
/// bytes it should hold (the repo's own copy, embedded at build time).
pub struct ConfigFile {
    pub rel: &'static str,
    pub contents: &'static str,
}

/// The whole sync list: `CLAUDE.md`, the two fleet agents (`agy-reviewer` is llm4cc's), every file under the CODER
/// workflow skills (`skills/coder-*/`), then the `claudecat` skill. Nothing else in the config directory is touched --
/// no `settings.json`, no `settings.local.json`, no `projects/`, and no hooks (cort's,
/// per README).
pub const FILES: &[ConfigFile] = &[
    ConfigFile {
        rel: "CLAUDE.md",
        contents: include_str!("../config/claude/CLAUDE.md"),
    },
    ConfigFile {
        rel: "agents/fullstack-engineer.md",
        contents: include_str!("../config/claude/agents/fullstack-engineer.md"),
    },
    ConfigFile {
        rel: "agents/software-troubleshooter.md",
        contents: include_str!("../config/claude/agents/software-troubleshooter.md"),
    },
    ConfigFile {
        rel: "skills/coder-plan/SKILL.md",
        contents: include_str!("../config/claude/skills/coder-plan/SKILL.md"),
    },
    ConfigFile {
        rel: "skills/coder-review/SKILL.md",
        contents: include_str!("../config/claude/skills/coder-review/SKILL.md"),
    },
    ConfigFile {
        rel: "skills/coder-shared/SKILL.md",
        contents: include_str!("../config/claude/skills/coder-shared/SKILL.md"),
    },
    ConfigFile {
        rel: "skills/coder-shared/templates/integrations.md",
        contents: include_str!("../config/claude/skills/coder-shared/templates/integrations.md"),
    },
    ConfigFile {
        rel: "skills/coder-shared/templates/plan-output.md",
        contents: include_str!("../config/claude/skills/coder-shared/templates/plan-output.md"),
    },
    ConfigFile {
        rel: "skills/coder-shared/templates/review-output.md",
        contents: include_str!("../config/claude/skills/coder-shared/templates/review-output.md"),
    },
    ConfigFile {
        rel: "skills/coder-shared/templates/scope-lock.md",
        contents: include_str!("../config/claude/skills/coder-shared/templates/scope-lock.md"),
    },
    ConfigFile {
        rel: "skills/coder-shared/templates/state-token.md",
        contents: include_str!("../config/claude/skills/coder-shared/templates/state-token.md"),
    },
    ConfigFile {
        rel: "skills/coder-shared/templates/work-report.md",
        contents: include_str!("../config/claude/skills/coder-shared/templates/work-report.md"),
    },
    ConfigFile {
        rel: "skills/coder-work/SKILL.md",
        contents: include_str!("../config/claude/skills/coder-work/SKILL.md"),
    },
    ConfigFile {
        rel: "skills/coder-workflow/SKILL.md",
        contents: include_str!("../config/claude/skills/coder-workflow/SKILL.md"),
    },
    ConfigFile {
        rel: "skills/coder-workflow/references/checklist.md",
        contents: include_str!("../config/claude/skills/coder-workflow/references/checklist.md"),
    },
    ConfigFile {
        rel: "skills/coder-workflow/references/claude-md-template.md",
        contents: include_str!(
            "../config/claude/skills/coder-workflow/references/claude-md-template.md"
        ),
    },
    ConfigFile {
        rel: "skills/claudecat/SKILL.md",
        contents: include_str!("../skills/claudecat/SKILL.md"),
    },
];

/// How a synced file on disk stands against the embedded copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Present, byte-identical.
    Ok,
    /// Present, different bytes.
    Differ,
    /// Not there.
    Missing,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::Differ => "differ",
            State::Missing => "missing",
        }
    }
}

/// The status exit code for a set of states: 0 when every file is `Ok`, else [`DRIFT_EXIT`].
pub fn status_exit(states: &[State]) -> i32 {
    if states.iter().all(|s| *s == State::Ok) {
        0
    } else {
        DRIFT_EXIT
    }
}

/// The claude config directory for `home` under `config_dir` (the value of
/// `$CLAUDE_CONFIG_DIR`): an absolute value wins, anything else (unset, empty, relative) is
/// `~/.claude` -- the same rule `fleet_ensure::claude_sessions_dir` applies to `sessions/`.
pub fn config_dir(home: &Path, config_dir: Option<&str>) -> PathBuf {
    match config_dir.filter(|d| d.starts_with('/')) {
        Some(d) => PathBuf::from(d),
        None => home.join(".claude"),
    }
}

/// This machine's claude config directory: [`config_dir`] of `$HOME` and `$CLAUDE_CONFIG_DIR`.
pub fn config_dir_this_machine() -> Result<PathBuf, String> {
    let home = crate::fleet_cmd::home().map_err(|e| e.replacen("fleet: ", "fleet config: ", 1))?;
    Ok(config_dir(
        Path::new(&home),
        std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
    ))
}

/// The state of `target` against `expected`: `Ok` byte-identical, `Differ` present but
/// different, `Missing` absent. Any other read failure is an `Err` -- never a guess.
pub fn state_of(target: &Path, expected: &str) -> Result<State, String> {
    match std::fs::read(target) {
        Ok(bytes) if bytes == expected.as_bytes() => Ok(State::Ok),
        Ok(_) => Ok(State::Differ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::Missing),
        Err(e) => Err(format!("{}: {e}", target.display())),
    }
}

/// Every file's state, in list order: the read-only plan `status` reports.
pub fn plan(config_dir: &Path, files: &[ConfigFile]) -> Result<Vec<(&'static str, State)>, String> {
    files
        .iter()
        .map(|f| Ok((f.rel, state_of(&config_dir.join(f.rel), f.contents)?)))
        .collect()
}

/// `status` against `config_dir`: one line per file (`<rel>: ok|differ|missing`) and the exit
/// code ([`status_exit`]). Reads only; writes nothing.
pub fn status_to(config_dir: &Path, files: &[ConfigFile]) -> Result<(Vec<String>, i32), String> {
    let planned = plan(config_dir, files)?;
    let exit = status_exit(&planned.iter().map(|(_, s)| *s).collect::<Vec<_>>());
    let lines = planned
        .iter()
        .map(|(rel, state)| format!("{rel}: {}", state.word()))
        .collect();
    Ok((lines, exit))
}

/// The backup directory stamp for `now` (unix seconds): the RFC 3339 UTC instant with `:`
/// for `-`, so it is a plain directory name on every filesystem.
pub fn backup_stamp(now: u64) -> String {
    crate::fleet::rfc3339_utc(now).replace(':', "-")
}

/// The first link on the way from `config_dir` (itself not looked at) to `rel`, if any.
fn link_on_the_way(config_dir: &Path, rel: &str) -> Option<PathBuf> {
    let mut path = config_dir.to_path_buf();
    Path::new(rel).components().find_map(|part| {
        path.push(part);
        path.is_symlink().then(|| path.clone())
    })
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// `install` into `config_dir`, one line per file. A missing file is written; an identical
/// one is left alone (`unchanged`, no backup); a differing one is first copied byte-for-byte
/// to `<config_dir>/backups/claudecat-config-<stamp>/<rel>`, then overwritten. Nothing else
/// in `config_dir` is read, written or deleted -- `stamp` names the one backup directory of
/// this run, so every file backed up in it lands together. When a file to be written lies
/// behind a link, nothing at all is written: the link may lead into a repo checkout.
pub fn install_to(
    config_dir: &Path,
    files: &[ConfigFile],
    stamp: &str,
) -> Result<Vec<String>, String> {
    for (rel, state) in plan(config_dir, files)? {
        if state == State::Ok {
            continue;
        }
        if let Some(link) = link_on_the_way(config_dir, rel) {
            return Err(format!(
                "{} is a link, and {rel} would be written through it; nothing was installed. \
                 Move the link away and run this again",
                link.display()
            ));
        }
    }
    let mut lines = Vec::with_capacity(files.len());
    for file in files {
        let target = config_dir.join(file.rel);
        match std::fs::read(&target) {
            Ok(old) if old == file.contents.as_bytes() => {
                lines.push(format!("{}: unchanged", file.rel));
            }
            Ok(old) => {
                let backup = config_dir
                    .join("backups")
                    .join(format!("claudecat-config-{stamp}"))
                    .join(file.rel);
                write_file(&backup, &old)?;
                write_file(&target, file.contents.as_bytes())?;
                lines.push(format!(
                    "{}: backed up to {} and installed",
                    file.rel,
                    backup.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_file(&target, file.contents.as_bytes())?;
                lines.push(format!("{}: installed", file.rel));
            }
            Err(e) => return Err(format!("{}: {e}", target.display())),
        }
    }
    Ok(lines)
}

/// `fleet config install` on this machine: sync [`FILES`] into its claude config directory,
/// then the zsh setting ([`fleet_config_zsh`]) into `~/.zshenv`.
pub fn cmd_install() -> i32 {
    let installed = this_machine().and_then(|(home, shell, dir)| {
        let stamp = backup_stamp(crate::gate::unix_now());
        for line in install_to(&dir, FILES, &stamp)? {
            println!("{line}");
        }
        let backups = dir
            .join("backups")
            .join(format!("claudecat-config-{stamp}"));
        fleet_config_zsh::install(&home, shell.as_deref(), &backups)
    });
    match installed {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(e) => {
            eprintln!("fleet config install: {e}");
            1
        }
    }
}

/// `fleet config status` on this machine: read-only; exit [`DRIFT_EXIT`] on any drift.
pub fn cmd_status() -> i32 {
    let told = this_machine().and_then(|(home, shell, dir)| {
        let (mut lines, exit) = status_to(&dir, FILES)?;
        let zsh = fleet_config_zsh::state(&home, shell.as_deref())?;
        lines.push(zsh.line());
        let lacking = zsh == fleet_config_zsh::State::Missing;
        Ok((lines, if lacking { DRIFT_EXIT } else { exit }))
    });
    match told {
        Ok((lines, exit)) => {
            for line in &lines {
                println!("{line}");
            }
            exit
        }
        Err(e) => {
            eprintln!("fleet config status: {e}");
            1
        }
    }
}

/// The home, the login shell as `$SHELL` names it, and the claude config directory.
fn this_machine() -> Result<(PathBuf, Option<String>, PathBuf), String> {
    let dir = config_dir_this_machine()?;
    let home = PathBuf::from(crate::fleet_cmd::home()?);
    Ok((home, std::env::var("SHELL").ok(), dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const FAKE: &[ConfigFile] = &[
        ConfigFile {
            rel: "CLAUDE.md",
            contents: "new-claude\n",
        },
        ConfigFile {
            rel: "agents/x.md",
            contents: "new-agent\n",
        },
    ];

    fn put(dir: &Path, rel: &str, bytes: &[u8]) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
    }

    #[test]
    fn a_missing_file_is_installed_and_no_backup_is_made() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude");
        let lines = install_to(&dir, FAKE, "stamp").unwrap();
        assert_eq!(lines, ["CLAUDE.md: installed", "agents/x.md: installed"]);
        assert_eq!(fs::read(dir.join("CLAUDE.md")).unwrap(), b"new-claude\n");
        assert_eq!(fs::read(dir.join("agents/x.md")).unwrap(), b"new-agent\n");
        assert!(!dir.join("backups").exists(), "nothing differed, no backup");
    }

    #[test]
    fn an_identical_file_is_unchanged_and_not_backed_up() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude");
        put(&dir, "CLAUDE.md", b"new-claude\n");
        put(&dir, "agents/x.md", b"new-agent\n");
        let lines = install_to(&dir, FAKE, "stamp").unwrap();
        assert_eq!(lines, ["CLAUDE.md: unchanged", "agents/x.md: unchanged"]);
        assert!(!dir.join("backups").exists(), "identical: no backup");
        assert_eq!(fs::read(dir.join("CLAUDE.md")).unwrap(), b"new-claude\n");
    }

    #[test]
    fn a_differing_file_is_backed_up_byte_for_byte_then_installed() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude");
        put(&dir, "CLAUDE.md", b"old-claude\n");
        put(&dir, "agents/x.md", b"new-agent\n");
        // a neighbour the sync must never touch
        put(&dir, "settings.json", b"{\"mine\":true}\n");
        let lines = install_to(&dir, FAKE, "stamp").unwrap();
        assert_eq!(
            lines[0],
            format!(
                "CLAUDE.md: backed up to {} and installed",
                dir.join("backups/claudecat-config-stamp/CLAUDE.md")
                    .display()
            )
        );
        assert_eq!(lines[1], "agents/x.md: unchanged");
        // the target holds the new bytes, the backup the old ones, exactly
        assert_eq!(fs::read(dir.join("CLAUDE.md")).unwrap(), b"new-claude\n");
        assert_eq!(
            fs::read(dir.join("backups/claudecat-config-stamp/CLAUDE.md")).unwrap(),
            b"old-claude\n"
        );
        assert_eq!(
            fs::read(dir.join("settings.json")).unwrap(),
            b"{\"mine\":true}\n",
            "settings.json is never touched"
        );
    }

    #[test]
    fn a_differing_agent_is_backed_up_under_its_relative_path() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude");
        put(&dir, "agents/x.md", b"old-agent\n");
        let lines = install_to(&dir, FAKE, "stamp").unwrap();
        assert!(lines[1].contains("backed up"), "{lines:?}");
        assert_eq!(
            fs::read(dir.join("backups/claudecat-config-stamp/agents/x.md")).unwrap(),
            b"old-agent\n"
        );
        assert_eq!(fs::read(dir.join("agents/x.md")).unwrap(), b"new-agent\n");
    }

    #[test]
    fn status_is_ok_only_when_every_file_matches() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude");
        // missing: drift
        let (lines, exit) = status_to(&dir, FAKE).unwrap();
        assert_eq!(lines, ["CLAUDE.md: missing", "agents/x.md: missing"]);
        assert_eq!(exit, DRIFT_EXIT);
        // installed: ok
        install_to(&dir, FAKE, "stamp").unwrap();
        let (lines, exit) = status_to(&dir, FAKE).unwrap();
        assert_eq!(lines, ["CLAUDE.md: ok", "agents/x.md: ok"]);
        assert_eq!(exit, 0);
        // one file drifts: that line says so, and the exit is the drift code
        put(&dir, "agents/x.md", b"drifted\n");
        let (lines, exit) = status_to(&dir, FAKE).unwrap();
        assert_eq!(lines, ["CLAUDE.md: ok", "agents/x.md: differ"]);
        assert_eq!(exit, DRIFT_EXIT);
        // status wrote nothing: the drifted bytes are still there, no backup appeared
        assert_eq!(fs::read(dir.join("agents/x.md")).unwrap(), b"drifted\n");
        assert!(!dir.join("backups").exists());
        // the pure exit rule, on its own
        assert_eq!(status_exit(&[]), 0);
        assert_eq!(status_exit(&[State::Ok, State::Ok]), 0);
        assert_eq!(status_exit(&[State::Ok, State::Differ]), DRIFT_EXIT);
        assert_eq!(status_exit(&[State::Missing]), DRIFT_EXIT);
    }

    #[test]
    fn a_missing_skills_file_is_installed_into_a_nested_path() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude");
        let files: &[ConfigFile] = &[ConfigFile {
            rel: "skills/coder-plan/SKILL.md",
            contents: "skill\n",
        }];
        let lines = install_to(&dir, files, "stamp").unwrap();
        assert_eq!(lines, ["skills/coder-plan/SKILL.md: installed"]);
        assert_eq!(
            fs::read(dir.join("skills/coder-plan/SKILL.md")).unwrap(),
            b"skill\n"
        );
        assert!(!dir.join("backups").exists(), "nothing differed, no backup");
    }

    /// Two hosts had `skills/claudecat` as a link into the repo checkout: writing through it
    /// would change the checkout, which nobody asked for.
    #[cfg(unix)]
    #[test]
    fn a_file_behind_a_link_is_refused_before_anything_is_written() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude");
        let repo = t.path().join("repo/skills/x");
        put(&repo, "SKILL.md", b"repo\n");
        fs::create_dir_all(dir.join("skills")).unwrap();
        std::os::unix::fs::symlink(&repo, dir.join("skills/x")).unwrap();
        let files: &[ConfigFile] = &[
            ConfigFile {
                rel: "CLAUDE.md",
                contents: "new-claude\n",
            },
            ConfigFile {
                rel: "skills/x/SKILL.md",
                contents: "new-skill\n",
            },
        ];
        let err = install_to(&dir, files, "stamp").unwrap_err();
        assert!(
            err.contains(&dir.join("skills/x").display().to_string()),
            "{err}"
        );
        assert!(err.contains("link"), "{err}");
        assert_eq!(fs::read(repo.join("SKILL.md")).unwrap(), b"repo\n");
        assert!(!dir.join("CLAUDE.md").exists(), "nothing was written");
        assert!(!dir.join("backups").exists());
        // the same bytes behind the link need no write, so they are no obstacle
        put(&repo, "SKILL.md", b"new-skill\n");
        let lines = install_to(&dir, files, "stamp").unwrap();
        assert_eq!(
            lines,
            ["CLAUDE.md: installed", "skills/x/SKILL.md: unchanged"]
        );
    }

    #[test]
    fn settings_are_never_in_the_file_list() {
        let rels: Vec<&str> = FILES.iter().map(|f| f.rel).collect();
        assert_eq!(
            rels,
            [
                "CLAUDE.md",
                "agents/fullstack-engineer.md",
                "agents/software-troubleshooter.md",
                "skills/coder-plan/SKILL.md",
                "skills/coder-review/SKILL.md",
                "skills/coder-shared/SKILL.md",
                "skills/coder-shared/templates/integrations.md",
                "skills/coder-shared/templates/plan-output.md",
                "skills/coder-shared/templates/review-output.md",
                "skills/coder-shared/templates/scope-lock.md",
                "skills/coder-shared/templates/state-token.md",
                "skills/coder-shared/templates/work-report.md",
                "skills/coder-work/SKILL.md",
                "skills/coder-workflow/SKILL.md",
                "skills/coder-workflow/references/checklist.md",
                "skills/coder-workflow/references/claude-md-template.md",
                "skills/claudecat/SKILL.md",
            ]
        );
        for rel in &rels {
            assert!(!rel.contains("settings"), "{rel} is out of scope");
            assert!(!rel.contains("hook"), "{rel}: hooks are cort's");
            assert!(!rel.starts_with("projects"), "{rel} is out of scope");
        }
        // the skills entries are exactly the CODER workflow skills and claudecat's own
        for rel in rels.iter().skip(3) {
            assert!(
                rel.starts_with("skills/coder-") || *rel == "skills/claudecat/SKILL.md",
                "{rel} is not one of our skills"
            );
        }
        // and each embedded copy is the repo file of that name, non-empty
        for f in FILES {
            assert!(!f.contents.is_empty(), "{} is embedded empty", f.rel);
        }
    }

    #[test]
    fn the_embedded_claude_md_has_no_session_claim_a_cort_role() {
        // cort's brief is data; no line of it is to be run by itself (aib claude-code #11407)
        let claude_md = FILES
            .iter()
            .find(|f| f.rel == "CLAUDE.md")
            .map(|f| f.contents)
            .expect("CLAUDE.md is in the sync list");
        for gone in ["accept:", "cort role", "agent-proposal"] {
            assert!(!claude_md.contains(gone), "CLAUDE.md still has: {gone}");
        }
    }

    #[test]
    fn the_config_dir_is_claude_config_dir_when_absolute_else_under_home() {
        // the rule `fleet_ensure::claude_sessions_dir` uses, without the `sessions/`
        assert_eq!(
            config_dir(Path::new("/h"), Some("/elsewhere/.claude")),
            PathBuf::from("/elsewhere/.claude")
        );
        for not_absolute in [None, Some(""), Some("relative/.claude"), Some("~/x")] {
            assert_eq!(
                config_dir(Path::new("/h"), not_absolute),
                PathBuf::from("/h/.claude"),
                "{not_absolute:?}"
            );
        }
    }
}
