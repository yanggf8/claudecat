pub mod data_dir;
pub mod dates;
pub mod fleet;
pub mod fleet_actual;
pub mod fleet_afk;
pub mod fleet_allow;
pub mod fleet_cmd;
pub mod fleet_codex;
pub mod fleet_config;
pub mod fleet_config_zsh;
pub mod fleet_coordinator;
mod fleet_dispatch;
pub mod fleet_ensure;
mod fleet_flagship;
pub mod fleet_history;
pub mod fleet_host_meta;
mod fleet_ilogpipe;
pub mod fleet_inbox;
pub mod fleet_keys;
pub mod fleet_nicks;
pub mod fleet_ops;
pub mod fleet_patrol;
pub mod fleet_proc;
pub mod fleet_project;
pub mod fleet_project_status;
pub mod fleet_report;
mod fleet_resources;
pub mod fleet_return;
pub mod fleet_role_cmd;
pub mod fleet_roles;
pub mod fleet_sessions;
pub mod fleet_sessions_edit;
pub mod fleet_settings;
mod fleet_ssh_config;
mod fleet_ssh_health;
mod fleet_ssh_lan;
pub mod fleet_store;
#[cfg(test)]
pub(crate) mod fleet_test_turso;
pub mod fleet_tmux;
pub mod fleet_tools;
pub mod fleet_view;
pub mod fleet_wake;
pub mod fleet_wake_timer;
pub mod fleet_watch;
pub mod fleet_wrangler;
pub mod fleet_wsl;
pub mod gate;
pub mod gate_cpu_busy;
pub mod gate_stats;
pub mod host;
#[cfg(target_os = "macos")]
pub mod host_macos;
mod ilogpipe;
pub mod memory_eval;

/// The commit this binary was built from, as build.rs read it: 40 hex, then `-dirty` when what it
/// is built from differed from that commit, or `unknown` where git could not tell.
pub const BUILD_COMMIT: &str = env!("CLAUDECAT_GIT_COMMIT");

/// What `--version` prints after the name.
pub const VERSION_LINE: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("CLAUDECAT_GIT_COMMIT"),
    ")"
);

#[cfg(test)]
mod build_commit_tests {
    #[test]
    fn the_build_commit_is_forty_hex_maybe_dirty_or_unknown() {
        let c = super::BUILD_COMMIT;
        let head = c.strip_suffix("-dirty").unwrap_or(c);
        assert!(
            c == "unknown" || (head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit())),
            "{c}"
        );
        assert_eq!(
            super::VERSION_LINE,
            format!("{} ({c})", env!("CARGO_PKG_VERSION"))
        );
    }
}
pub mod fleet_cort;
pub mod fleet_item_run;
