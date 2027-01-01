//! `claudecat fleet ensure` (design 4.1–4.4): start the desired sessions this host is missing
//! and leave everything else as it is; and what `fleet push` reports of them (4.7). Everything
//! that touches the machine is behind a trait (`ProcTree`, `Tmux`, `Systemd`, `Clock`) and the
//! paths are given, so the whole flow runs on fakes in tests.
use crate::fleet::{rfc3339_utc, tmux_session_for};
use crate::fleet_allow::{allow_path, load_allow, Allow};
use crate::fleet_proc::{ClaudeVariant, ProcFs, ProcSnapshot, ProcTree};
use crate::fleet_report::{Check, ClaudePane, Report, Verdict};
use crate::fleet_sessions::{
    dir_key, expand, pane_command, printable, read_cells, Listed, SessionRow, Shell,
};
use crate::fleet_store::{resolve_config, Store, UreqHttp};
use crate::fleet_tmux::{
    within_deadline, ChildWatch, Client, DirectScope, Guard, Keys, Pane, RealTmux, ScopeRunner,
    Sent, Systemd, SystemdHost, SystemdScope, Tmux,
};
use crate::fleet_wake::on_demand;
use crate::fleet_wake::{codex_pids, in_row_window};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The machine's copy of its rows as Turso sent them (4.1 step 3).
pub const CACHE_FILE: &str = "fleet-sessions.json";
/// Attempts and results of this boot, per row (4.3).
pub const STATE_FILE: &str = "fleet-ensure-state.json";
/// One JSON line per row and ensure (4.3).
pub const LOG_FILE: &str = "fleet-ensure.log";
pub const LOCK_FILE: &str = "fleet-ensure.lock";
/// Written when a `--boot` ensure has finished its attempts — whether it succeeded or not, so
/// that a failed boot never holds the regular ensure off for `boot_grace`: on the tmpfs, so a
/// new boot has none. It is written before the boot wake and the report (`finish` in `run`),
/// so a boot ensure killed during the boot wake still leaves one; one killed during its
/// attempts leaves none.
pub const MARKER_FILE: &str = "boot-done";
/// The panes claude was seen in, in the user's state directory: it has to outlive a boot, which
/// the runtime directory does not (`fleet_report`).
pub const CLAUDE_PANES_FILE: &str = "fleet-claude-panes.json";
/// What each recipient was last told is failing, and when, beside the pane list (`fleet_report`).
pub const FAILURES_FILE: &str = "fleet-failures-posted.json";
/// One JSON line per wake sending (`fleet_wake::submit_nudge`): when, host, session, which
/// wake, the status read before it and how it ended. In the data directory, beside the state
/// file; never a screen's contents nor a board message's text.
pub const WAKE_SENDS_FILE: &str = "fleet-wake-sends.log";
/// What was typed for `cort remind`s that came due (`fleet_wake::remind`); kept over a boot.
pub const REMINDERS_FILE: &str = "fleet-reminders.json";
/// How often a `--boot` run tries the whole ensure, the first time included, before it gives up
/// and tells so; the regular ensure goes on from there.
pub const BOOT_ATTEMPTS: u32 = 3;
/// How long a `--boot` ensure waits for another ensure to let go of the lock: a scheduled
/// round's ensure (`fleet_wake_timer`'s transient unit) may hold it for `ROUND_TOTAL`
/// (15 minutes), so the boot's wait is longer than that by a 5-minute margin -- derived
/// from `ROUND_TOTAL` here, so the two cannot part again (a boot that gave up waiting
/// lost that boot's recovery). Only a boot waits at all; an ensure started by anything
/// else is unchanged.
pub const BOOT_LOCK_WAIT: Duration =
    Duration::from_secs(crate::fleet_wake_timer::ROUND_TOTAL.as_secs() + 5 * 60);
/// `TimeoutStartSec=` of the boot unit in the README, which a test compares: `lock_wait` for a
/// regular ensure that is running; three attempts of up to `tmpfiles_wait`, `turso_retry_total`,
/// `tmux_wait` and `continuum_wait` each, two waits of `boot_retry_every` between them; and
/// `turso_retry_total` again for the patrol notify at the end; and the two waits of the boot wake,
/// `boot_wake_wait` and `boot_moved_wait` (41 minutes in all; `boot_moved_wait` is now per
/// session from its own submission, and those windows overlap in parallel polling, so the run
/// still ends at most one window after the last submission). Then every row
/// of every attempt, up to `pane_start` and `confirm_timeout`: 27 minutes for 12 rows. The boot
/// wake types one session after another, up to about 35 s each (`fleet_wake::submit_nudge`,
/// its idle-confirm interval included): 7 minutes for 12. Then, at the end, the posts, up to `POST_TIMEOUT` each (13 of them, 6.5 minutes, where each of the 12 rows
/// names another recipient and the patrol watcher is one more), and the push with the keys sync
/// after it, a few requests of `DEFAULT_TIMEOUT_SECS` each. The rest is slack. A host with more
/// than 12 rows may need a larger value. Left out of the count, as the README's unit comment
/// says: the stuck and board wakes of each attempt reading the board (up to `POST_TIMEOUT`
/// per row) and typing, the WSL boot facts at the end (up to 30 s), and the wake-send record
/// (`fleet_wake`): one local append per sending, with an at-most-1 MiB file rewritten whole
/// when it passes the limit. That slack is why 85 minutes still fits the 12-row model the
/// test checks (which doubles the posts and the push): the costs added since were seconds
/// per wake, not minutes.
pub const BOOT_UNIT_TIMEOUT: &str = "85min";
/// The session that keeps a server up while continuum restores, closed last.
pub const BOOT_SESSION: &str = "claudecat-boot";

/// Where ensure reads and writes. The runtime directory is `$XDG_RUNTIME_DIR`
/// (`/run/user/<uid>`): the lock, the boot marker and the boot identity live in its `claudecat/`
/// on systemd. A systemd-less WSL uses a private directory in /dev/shm
/// and the distro's PID 1 instead. Neither path trusts a WSLg directory.
#[derive(Clone, Debug)]
pub struct Paths {
    pub runtime_dir: Option<PathBuf>,
    /// Only set on WSL booted without systemd.
    pub wsl_boot: Option<(String, u64)>,
    /// `/run/user` on a machine: the runtime directory has to be exactly `<root>/<uid>`.
    pub runtime_base: PathBuf,
    pub uid: u32,
    pub data_dir: PathBuf,
    /// `$XDG_STATE_HOME/claudecat` or `~/.local/state/claudecat`.
    pub state_dir: PathBuf,
    /// Claude Code's own file, read only (4.4).
    pub claude_json: PathBuf,
    /// Claude Code's file of each running process, read only (4.8).
    pub claude_sessions: PathBuf,
}

impl Paths {
    fn identity(&self, runtime: &Path) -> io::Result<(String, u64)> {
        match &self.wsl_boot {
            Some(boot) => Ok(boot.clone()),
            None => boot_identity(runtime),
        }
    }

    fn expected_runtime(&self) -> PathBuf {
        self.runtime_base.join(if self.wsl_boot.is_some() {
            format!("claudecat-wsl-{}", self.uid)
        } else {
            self.uid.to_string()
        })
    }

    fn use_wsl_runtime(&mut self, base: PathBuf, boot: (String, u64)) {
        self.runtime_base = base;
        self.wsl_boot = Some(boot);
        self.runtime_dir = Some(self.expected_runtime());
    }

    pub fn cache(&self) -> PathBuf {
        self.data_dir.join(CACHE_FILE)
    }

    pub fn state(&self) -> PathBuf {
        self.data_dir.join(STATE_FILE)
    }

    pub fn log(&self) -> PathBuf {
        self.data_dir.join(LOG_FILE)
    }

    pub fn claude_panes(&self) -> PathBuf {
        self.state_dir.join(CLAUDE_PANES_FILE)
    }

    pub fn failures_posted(&self) -> PathBuf {
        self.state_dir.join(FAILURES_FILE)
    }

    pub fn wake_sends(&self) -> PathBuf {
        self.data_dir.join(WAKE_SENDS_FILE)
    }

    pub fn reminders(&self) -> PathBuf {
        self.data_dir.join(REMINDERS_FILE)
    }
}

/// How long things are waited for. Tests run on a clock they turn themselves.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Between polls of anything.
    pub poll_every: Duration,
    pub turso_retry_every: Duration,
    pub turso_retry_total: Duration,
    pub tmpfiles_wait: Duration,
    /// How long a `--boot` ensure waits for a tmux server with a session in it: what starts the
    /// server at boot, and what restores into it, may come after ensure.
    pub tmux_wait: Duration,
    /// Between two attempts of a `--boot` run (`BOOT_ATTEMPTS`).
    pub boot_retry_every: Duration,
    /// How long a `--boot` ensure waits for another ensure to let go of the lock: longer
    /// than a scheduled round's longest run (`BOOT_LOCK_WAIT`, derived from
    /// `fleet_wake_timer::ROUND_TOTAL`).
    pub lock_wait: Duration,
    /// The pane set has to stay the same this long for continuum to be done.
    pub continuum_stable: Duration,
    pub continuum_wait: Duration,
    /// How long claude has to show up after the keys were sent.
    pub confirm_timeout: Duration,
    /// How long a pane made by this ensure is given for its shell to finish starting: a login
    /// shell runs what it runs on start (Ubuntu's update-motd once a day, a compinit) in front of
    /// the pane for a moment, and that is nobody using it.
    pub pane_start: Duration,
    /// Seconds: a client of the session typed since then means someone is using it.
    pub attended_window: u64,
    /// Seconds: a Turso that cannot be read is replaced by a copy at most this old.
    pub cache_max_age: u64,
    /// Seconds: a row without its Claude since then is an error, whatever keeps it (4.1 step 9).
    pub missing_error_after: u64,
    /// This many confirmed starts within `flapping_window` seconds mean flapping (4.3).
    pub flapping_starts: u32,
    pub flapping_window: u64,
    /// Seconds after the runtime directory was made in which an ensure that is not `--boot`
    /// does nothing until the boot marker is there.
    pub boot_grace: u64,
    /// How long the boot wake (`fleet_wake::boot_wake`) waits for the restored claudes to be at
    /// their prompts: one deadline for all of them.
    pub boot_wake_wait: Duration,
    /// How long after its keys the boot wake looks for each claude to move: one deadline for all.
    pub boot_moved_wait: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            poll_every: Duration::from_secs(1),
            turso_retry_every: Duration::from_secs(5),
            turso_retry_total: Duration::from_secs(60),
            tmpfiles_wait: Duration::from_secs(60),
            tmux_wait: Duration::from_secs(120),
            boot_retry_every: Duration::from_secs(60),
            lock_wait: BOOT_LOCK_WAIT,
            continuum_stable: Duration::from_secs(5),
            continuum_wait: Duration::from_secs(60),
            confirm_timeout: Duration::from_secs(30),
            pane_start: Duration::from_secs(15),
            attended_window: 15 * 60,
            cache_max_age: 7 * 86_400,
            missing_error_after: 60 * 60,
            flapping_starts: 3,
            flapping_window: 60 * 60,
            boot_grace: 15 * 60,
            boot_wake_wait: Duration::from_secs(60),
            boot_moved_wait: Duration::from_secs(2 * 60),
        }
    }
}

pub trait Clock {
    fn now(&self) -> u64;
    fn sleep(&self, d: Duration);
}

/// The machine's clock, optionally taken to start at a given moment (tests).
pub struct SystemClock {
    skew: u64,
}

impl SystemClock {
    pub fn starting_at(at: Option<u64>) -> SystemClock {
        let real = crate::gate::unix_now();
        SystemClock {
            skew: at.map_or(0, |t| t.saturating_sub(real)),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        crate::gate::unix_now().saturating_add(self.skew)
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// Everything one ensure is given.
pub struct Env<'a> {
    pub os: &'a str,
    pub boot: bool,
    pub dry_run: bool,
    pub include_disabled: bool,
    pub hold: Option<String>,
    pub release: Option<String>,
    pub retry: Option<String>,
    /// `fleet sessions restart <host> <session>`, resolved: the idle claude of that row is
    /// exited (`/exit`) under the lock, then an ordinary ensure run starts it again.
    pub restart: Option<(String, String)>,
    pub paths: Paths,
    pub home: String,
    pub allow: &'a Allow,
    /// This machine's name (`resolve_host()`): the rows that are its own.
    pub self_host: Option<String>,
    pub procs: &'a dyn ProcTree,
    pub tmux: &'a dyn Tmux,
    pub systemd: &'a dyn Systemd,
    pub clock: &'a dyn Clock,
    pub timing: Timing,
    /// This host's rows as Turso sent them, one more attempt at each call.
    pub rows: &'a dyn Fn() -> Result<Vec<Vec<Value>>, String>,
    /// What a `--boot` report tells of a WSL machine (`fleet_wsl`): `None` where it is none.
    pub wsl_boot: &'a dyn Fn() -> Option<crate::fleet_wsl::BootFacts>,
    /// The fleet's `patrol_notify` as Turso has it (`None`: not set), one more attempt at each
    /// call.
    pub patrol_notify: &'a dyn Fn() -> Result<Option<String>, String>,
    /// `fleet push`, once everything is done.
    pub push: Option<&'a dyn Fn() -> i32>,
    /// `fleet keys publish` and `sync`, after the push: what fails is a warning, never the
    /// exit code (`fleet_keys::after_ensure`).
    pub keys: Option<&'a dyn Fn()>,
    /// Says a line to the person.
    pub say: &'a dyn Fn(&str),
    /// The numbers of the wake (`fleet_wake`).
    pub wake: crate::fleet_wake::WakeConfig,
    /// Where a notice of a row that cannot be woken is posted.
    pub board: &'a dyn crate::fleet_wake::Board,
    /// Best-effort delivery metadata after a directed wake. Never an acceptance.
    pub dispatch_delivery: &'a dyn Fn(&crate::fleet_dispatch::Delivery) -> Result<(), String>,
    /// `cort remind list --open` of the project in a directory, as cort printed it
    /// (`fleet_wake::remind`): asked for a row whose claude is idle.
    pub reminders: &'a dyn Fn(&str) -> Result<String, String>,
    /// Every host's rows for their squads (`Store::squad_rows`), one more attempt at each call:
    /// read only when a notice of a row the board does not reach is due.
    pub squads: &'a dyn Fn() -> Result<Vec<Listed>, String>,
    /// The supervisor's AFK state (`fleet_afk`), read once for the whole run in `ensure_cmd`:
    /// it shapes the wake texts and the notices, and is never re-read per row.
    pub supervisor: crate::fleet_afk::Supervisor,
}

pub const OK: &str = "ok";
/// Claude runs in the session, but the row asks for remote control and it is off (4.8): Claude
/// Code restarting itself does not bring it back. Told, never typed into.
pub const NO_RC: &str = "no-rc";
/// The exit code of an ensure whose only finding is a row in `NO_RC` (4.1 step 8, 4.8).
pub const NO_RC_EXIT: i32 = 4;
pub const STARTED: &str = "started";
/// A dry run's `started`: the keys would have been sent.
pub const WOULD_START: &str = "would-start";
pub const ATTENDED: &str = "attended";
pub const HELD: &str = "held";
pub const BUSY: &str = "busy";
pub const FAILED: &str = "failed";
pub const FLAPPING: &str = "flapping";
pub const INVALID: &str = "invalid";
pub const ELSEWHERE: &str = "running-elsewhere";
/// A claude of this uid runs in a directory that cannot be read: whether it is the row's cannot
/// be told, so a second one is not started (exit 3, as `running-elsewhere`).
pub const INDETERMINATE: &str = "indeterminate";
pub const UNTRUSTED: &str = "untrusted";
pub const DISABLED: &str = "disabled";
/// An on-demand row without its Claude, and nothing for it to do (`fleet_wake::on_demand`).
pub const CLOSED: &str = "closed";
/// The actual-state flag of a row whose Claude does not run there, though the row is enabled
/// and valid: what the row asks for is not running.
pub const DESIRED_NOT_RUNNING: &str = "desired-not-running";
/// The actual-state flag of a claude that runs where no enabled row asks for it: on the session
/// of a disabled row, or in a tmux session no row names at all.
pub const RUNNING_NOT_DESIRED: &str = "running-not-desired";

/// What one row came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowOutcome {
    pub session: String,
    pub window: Option<String>,
    pub state: &'static str,
    pub detail: String,
    /// Without its Claude for over an hour (4.1 step 9): an error whatever else the state says.
    pub long_missing: bool,
    /// Keys were sent into a pane for this row.
    pub typed: bool,
    /// The attempt was written down before the keys (`typed` is then false only when tmux's own
    /// guard said no).
    pub attempted: bool,
    /// What the wake of the row's stopped claude has come to while its episode lasts (`woken`,
    /// `cannot-wake`, `dialog-stuck`); `None` where none lasts.
    pub wake: Option<&'static str>,
    /// The claude the start was confirmed by, where the row was started.
    pub started: Option<u32>,
    /// The claude confirmed at the start was gone at the check after ensure (`check_row`): the
    /// start counts as a failed start (`recorded_state`), though the state stays `started`, so
    /// the run's exit is the post-check's `6` and not a failed start's `1`.
    pub died_after_start: bool,
    /// Why the last start failed, where this outcome carries one: set at a typed start that
    /// failed and by `check_row` for `died_after_start`, for `record` to write down; and at the
    /// two-failure stop from the state file, for the lines that report the stop to name it.
    pub last_start_cause: Option<String>,
    /// The row was not typed into because it had already failed twice in this boot.
    pub failed_twice: bool,
}

/// The exit code of an ensure whose finding is a Claude that stopped and was not woken in as many
/// tries as there are, or a dialog that stays on its screen (`wake`): what a person has to do
/// something about. Below `4` and above `3`; the patrol tells of it as `attention`.
pub const WAKE_EXIT: i32 = 5;

/// The exit code of an ensure after which an enabled row of this host has no running Claude as
/// the row asks for it (`post_check`), where nothing made it `1`. Not in the boot unit's
/// `SuccessExitStatus`, so systemd records the unit as failed.
pub const POSTCHECK_FAILED: i32 = 6;

/// 4.1 step 8: `0` all ok, started or held; `3` what needs a person but is no error (busy,
/// attended, running elsewhere, indeterminate, untrusted); `1` failed, flapping, invalid, or
/// missing for an hour. `4` (4.8): a Claude runs without the remote control its row asks for;
/// above `3`, since the patrol tells of it, below `1`. `5`: a Claude that cannot be woken or sits
/// in a dialog (`WAKE_EXIT`), below `4` and above `3`.
pub fn exit_code(rows: &[RowOutcome]) -> i32 {
    let any = |states: &[&'static str]| rows.iter().any(|r| states.contains(&r.state));
    if rows.iter().any(|r| r.long_missing) || any(&[FAILED, FLAPPING, INVALID]) {
        1
    } else if any(&[NO_RC]) {
        NO_RC_EXIT
    } else if rows.iter().any(|r| {
        matches!(
            r.wake,
            Some(crate::fleet_wake::CANNOT_WAKE | crate::fleet_wake::DIALOG_STUCK)
        )
    }) {
        WAKE_EXIT
    } else if any(&[BUSY, ATTENDED, ELSEWHERE, INDETERMINATE, UNTRUSTED]) {
        3
    } else {
        0
    }
}

/// One row's attempts in this boot (4.3), under the key (session, window, updated_at); the
/// file's `boot` is the fourth part of the key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowState {
    /// Starts in a row that were typed and not confirmed, or confirmed and found dead at the
    /// check after ensure. Counted before the keys go: an attempt is a failure until it is
    /// confirmed, so that a run that stops in between (a crash) leaves it counted.
    pub failures: u32,
    /// Why the last start in this boot failed (`claude (pid N) died after it was started`,
    /// `start not confirmed`, ...), named where the two-failure stop is reported; `None` where
    /// no start has failed, where the last one succeeded, or where its cause cannot be told.
    /// Cleared when an attempt is counted, so a run that stops during it (a crash) leaves it
    /// unknown rather than naming the attempt before it. A file from before it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_cause: Option<String>,
    /// When the attempt whose keys are going or have gone was written down; `None` when none is
    /// in progress or was left in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempting: Option<u64>,
    /// When each start was confirmed.
    pub started: Vec<u64>,
    pub last_result: Option<String>,
    pub last_at: Option<u64>,
    /// When the row was first seen without its Claude; None while it has it.
    pub missing_since: Option<u64>,
    /// The episode and the dialog of the row's stopped claude (`fleet_wake`); a file from
    /// before the wake has none.
    #[serde(
        default,
        skip_serializing_if = "crate::fleet_wake::WakeState::is_empty"
    )]
    pub wake: crate::fleet_wake::WakeState,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    pub boot: String,
    pub rows: BTreeMap<String, RowState>,
    /// The board wake's cursor of each row with a `wake_on` (`fleet_wake`), by the row's session
    /// name (unique on its host) and not by `rows`' key: a `sessions set` changes the row's
    /// `updated_at` and so its key, and the cursor must outlive it, or the next round would
    /// take everything since as history. A file from before it has none and reads fine, and a
    /// file with none stays as it was; an entry is dropped when its row has no `wake_on` or is
    /// gone (`drop_orphan_boards`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub boards: BTreeMap<String, crate::fleet_wake::BoardState>,
    /// The sessions the boot wake typed into in this boot (`fleet_wake::boot_wake`), by name and
    /// not by `rows`' key, which a `sessions set` changes. A name is written before the keys and
    /// taken back where none went. Another boot's file is not read at all (`load`), so every
    /// boot wakes once. A file from before it has none.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub boot_woken: BTreeSet<String>,
    /// The boot wake's text of a session while it may still be in its input box: written with
    /// `boot_woken` before the keys, kept where it was not submitted or the typing stopped half
    /// way. The stuck wake and the board wake take exactly this text for claudecat's own, not a
    /// person's draft (`fleet_wake::submit_nudge`), and it is forgotten once the box was seen
    /// without it. By session name; a file from before it has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub boot_left: BTreeMap<String, String>,
    /// The same for the texts of reminders (`fleet_wake::remind`), every one that may still be
    /// there: written before the keys, and dropped only once the box is known to hold something
    /// else or nothing, whatever became of the reminder since. By session name; a file from
    /// before it has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub remind_left: BTreeMap<String, Vec<String>>,
    /// The sessions of this boot whose claude was seen moving after the boot wake's keys
    /// (`fleet_wake::boot_wake`), by name: a separate mark from `boot_left`, which stays
    /// while the wake text may still be in the box (a claude seen moving may be busy from
    /// remote input with that text still there, so `boot_left` is not dropped on movement).
    /// A second `--boot` of this boot reports such a session as moved, not as "not
    /// confirmed". A file from before it has none.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub boot_moved: BTreeSet<String>,
    /// The sessions whose board messages do not reach their running agent, and who was told
    /// (`fleet_wake::tell_unreached`), kept and dropped by name as `boards` is, and once they are
    /// reached again. A file from before it has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unreached: BTreeMap<String, crate::fleet_wake::Unreached>,
    /// What the attempt under way found of that, by session: never written.
    #[serde(skip)]
    pub reach: BTreeMap<String, crate::fleet_wake::Reach>,
}

impl StateFile {
    /// The file as it is, when it is this boot's: anything else, a new boot's clean slate.
    pub fn load(path: &Path, boot: &str) -> StateFile {
        let mut state = StateFile::read(path)
            .filter(|state| state.boot == boot)
            .unwrap_or_default();
        // This boot's file from its first save on. The attempt is written down before the keys
        // go, long before the end of the run sets it (`finish`): filed under no boot, the next
        // run read the file as another boot's, and a crash after the first attempt of a boot
        // lost it.
        state.boot = boot.to_owned();
        state
    }

    /// The file as it is, whatever boot wrote it; unreadable or malformed is empty.
    pub fn read(path: &Path) -> Option<StateFile> {
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_private(path, &private_json(self))
    }

    pub fn key(session: &str, window: Option<&str>, updated_at: &str) -> String {
        format!("{session}\u{1f}{}\u{1f}{updated_at}", window.unwrap_or(""))
    }

    /// What is kept of the board (`boards`, `unreached`) of sessions that have no row with a
    /// `wake_on` among `listed` (this host's rows as read): the row's `wake_on` was removed, or the
    /// row is gone. A listing that could not be read whole (`row()` is `None`) cannot say, and its
    /// session keeps its own.
    pub fn drop_orphan_boards(&mut self, listed: &[Listed]) {
        let kept = |session: &String| {
            listed
                .iter()
                .any(|l| &l.session == session && (l.row().is_none() || l.wake_on.is_some()))
        };
        self.boards.retain(|session, _| kept(session));
        self.unreached.retain(|session, _| kept(session));
    }

    /// `--retry <session>`: its stops are lifted.
    pub fn forget_session(&mut self, session: &str) {
        self.rows
            .retain(|key, _| key.split('\u{1f}').next() != Some(session));
    }
}

fn private_json<T: Serialize>(value: &T) -> Vec<u8> {
    let mut text = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    text.push(b'\n');
    text
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    pub fetched_at: u64,
    pub rows: Vec<Vec<Value>>,
}

/// `None` when there is no copy or it cannot be read.
pub fn read_cache(path: &Path) -> Option<Cache> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

pub fn write_cache(path: &Path, cache: &Cache) -> io::Result<()> {
    write_private(path, &private_json(cache))
}

/// The lock, held until dropped. Dropping unlocks the open file description itself: a child
/// forked while it was held (a tmux client) shares that description until it execs, and closing
/// only this end would leave the lock with it for that long.
pub struct Lock(File);

impl Lock {
    /// The lock of an open file; `None` when another holds it.
    pub fn of(file: File) -> io::Result<Option<Lock>> {
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The exclusive lock of 4.1 step 2: `None` when another ensure holds it. A lock that cannot
/// be taken is an error, never "go ahead".
pub fn take_lock(path: &Path) -> io::Result<Option<Lock>> {
    lock_file(path, true)
}

/// The same, making nothing: for a dry run, where a file that is not there is no lock to take.
pub fn take_lock_that_is(path: &Path) -> io::Result<Option<Lock>> {
    lock_file(path, false)
}

fn lock_file(path: &Path, create: bool) -> io::Result<Option<Lock>> {
    let mut options = OpenOptions::new();
    options.write(true).truncate(false);
    if create {
        options.create(true).mode(0o600);
    }
    Lock::of(options.open(path)?)
}

/// claudecat's directory of the user's state: `$XDG_STATE_HOME/claudecat` where that is an
/// absolute path, else `~/.local/state/claudecat`.
fn state_dir(home: &str) -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| Path::new(home).join(".local/state"))
        .join("claudecat")
}

/// A file for this machine only: created under a name of its own with mode 0600, written and
/// synced whole, then renamed into place. Nothing ever reads a half-written one, and the umask
/// can only make it stricter.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(parent)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let temporary = path.with_extension(format!(
        "{}.{}.{}.tmp",
        path.extension().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        nanos
    ));
    let written = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// The normal path must already be provisioned by the system. On WSL
/// without systemd, never adopt a loose or foreign directory in shared memory.
/// An absent directory is fine for a read-only dry run.
fn prepare_runtime(paths: &Paths, dry: bool) -> Result<(), String> {
    if paths.wsl_boot.is_some() {
        let dir = paths.expected_runtime();
        if paths.runtime_dir.as_ref() != Some(&dir) {
            return Err("unexpected WSL runtime path".into());
        }
        let root = fs::symlink_metadata(&paths.runtime_base).map_err(|e| e.to_string())?;
        if !root.is_dir()
            || (root.uid() != 0 && root.uid() != paths.uid)
            || (root.mode() & 0o022 != 0 && root.mode() & 0o1000 == 0)
        {
            return Err("unsafe WSL runtime parent".into());
        }
        if dry {
            if matches!(fs::symlink_metadata(&dir),Err(e) if e.kind()==io::ErrorKind::NotFound) {
                return Ok(());
            }
        } else if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(format!("cannot create {}: {e}", dir.display()));
            }
        }
    }
    runtime_directory(paths)
}

/// The selected runtime must be a real directory owned by this uid, mode 0700.
pub fn runtime_directory(paths: &Paths) -> Result<(), String> {
    let expected = paths.expected_runtime();
    let Some(dir) = paths.runtime_dir.as_deref().filter(|d| d.is_absolute()) else {
        return Err(format!(
            "is not set to an absolute path: it has to be {}",
            expected.display()
        ));
    };
    if dir != expected {
        return Err(format!(
            "is {}: it has to be {}",
            dir.display(),
            expected.display()
        ));
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("is not there as it has to be ({}): {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "is not a directory (a link or a file): {}",
            dir.display()
        ));
    }
    if meta.uid() != paths.uid {
        return Err(format!("is not this user's own: {}", dir.display()));
    }
    if meta.mode() & 0o7777 != 0o700 {
        return Err(format!(
            "is {:04o}, not 0700: {}",
            meta.mode() & 0o7777,
            dir.display()
        ));
    }
    Ok(())
}

/// A directory for this user only: made 0700 as it is made, never made open and closed after;
/// one that is there already and is looser is closed. A file or a link under the name is an error.
fn private_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {
            if meta.mode() & 0o7777 != 0o700 {
                fs::set_permissions(dir, Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "something that is not a directory is there",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(dir)
        }
        Err(e) => Err(e),
    }
}

/// How a tmux server is started on this machine. Where systemd is booted it is
/// `systemd-run --user --scope`, and nothing else: a server started outside a scope ends with
/// whatever unit ran ensure. Directly only where systemd is not booted at all.
pub fn scope_runner(booted: bool, systemd_run: PathBuf) -> Box<dyn ScopeRunner> {
    if booted {
        Box::new(SystemdScope {
            program: systemd_run,
        })
    } else {
        Box::new(DirectScope)
    }
}

/// This boot's identity and when it began: the creation time of the runtime directory, a tmpfs
/// that is made anew whenever the distro starts (4.1: a WSL2 distro can restart on a kernel
/// that did not, so uptime and boot_id tell nothing). Where the file system has no creation
/// time the inode's change time stands in. The inode is part of the identity.
pub fn boot_identity(runtime_dir: &Path) -> io::Result<(String, u64)> {
    let meta = fs::metadata(runtime_dir)?;
    let birth = birth_time(runtime_dir);
    let (secs, nanos) = birth.unwrap_or((
        u64::try_from(meta.ctime()).unwrap_or(0),
        u64::try_from(meta.ctime_nsec()).unwrap_or(0),
    ));
    Ok((format!("{secs}-{nanos}-{}", meta.ino()), secs))
}

/// A directory's creation time by `statx`, where the kernel and the file system have one.
#[cfg(target_os = "linux")]
fn birth_time(dir: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    let path = CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: a zeroed `statx` is the buffer the call is written for, and `path` is a C string.
    let mut st: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: `AT_FDCWD` and the path are as `statx(2)` takes them; `st` stays alive for the call.
    let rc = unsafe { libc::statx(libc::AT_FDCWD, path.as_ptr(), 0, libc::STATX_BTIME, &mut st) };
    if rc != 0 || st.stx_mask & libc::STATX_BTIME == 0 {
        return None;
    }
    Some((
        u64::try_from(st.stx_btime.tv_sec).ok()?,
        u64::from(st.stx_btime.tv_nsec),
    ))
}

#[cfg(not(target_os = "linux"))]
fn birth_time(_dir: &Path) -> Option<(u64, u64)> {
    None
}

pub const LOG_MAX_BYTES: u64 = 1 << 20;

/// One more line of the log (4.3): a JSON line, in a file of mode 0600. Past
/// `LOG_MAX_BYTES` the log becomes the one old file kept, replacing the one before it.
pub fn append_log(path: &Path, line: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(parent)?;
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
        fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")
}

/// Whether Claude Code may start in a directory without stopping at its trust dialog (4.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trust {
    Trusted,
    Untrusted,
    /// The file cannot be read or is not in a shape known here: Claude Code's own format, no
    /// guarantee. Typed all the same, and said.
    Unknown(String),
}

/// Read only: `~/.claude.json`'s `projects.<path>.hasTrustDialogAccepted`, of `dir` or any
/// directory above it (trust is inherited downwards). No file at all: nothing was ever trusted.
pub fn trust(claude_json: &Path, dir: &Path) -> Trust {
    let name = claude_json.display();
    let text = match fs::read_to_string(claude_json) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Trust::Untrusted,
        Err(e) => return Trust::Unknown(format!("{name} cannot be read: {e}")),
    };
    let unknown = |what: &str| Trust::Unknown(format!("{name}: {what}"));
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return unknown("not JSON");
    };
    let Some(projects) = value.get("projects").and_then(Value::as_object) else {
        return unknown("no `projects` object");
    };
    let mut at = Some(dir);
    while let Some(d) = at {
        if let Some(project) = projects.get(d.to_string_lossy().as_ref()) {
            return match project.get("hasTrustDialogAccepted") {
                Some(Value::Bool(true)) => Trust::Trusted,
                // refused here: a directory above may still have accepted
                Some(Value::Bool(false)) => {
                    at = d.parent();
                    continue;
                }
                _ => unknown(&format!(
                    "`{}` has no `hasTrustDialogAccepted` to read",
                    printable(&d.to_string_lossy())
                )),
            };
        }
        at = d.parent();
    }
    Trust::Untrusted
}

/// The flag a row starts its Claude with to have remote control on (4.8).
pub const REMOTE_CONTROL_FLAG: &str = "--remote-control";

/// Whether a row asks for remote control: its args name the flag (4.8). A row that does not is
/// never told to have it off.
pub fn asks_remote_control(args: &[String]) -> bool {
    args.chunks(2).any(|pair| pair[0] == REMOTE_CONTROL_FLAG)
}

/// Where Claude Code writes one file per running process (`<pid>.json`): `$CLAUDE_CONFIG_DIR`
/// when that is set to an absolute path, else `~/.claude`, and `sessions/` in it.
pub fn claude_sessions_dir(home: &str, config_dir: Option<&str>) -> PathBuf {
    config_dir
        .filter(|d| d.starts_with('/'))
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(home).join(".claude"))
        .join("sessions")
}

/// What the Claude of a row says of its remote control (4.8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteControl {
    On,
    /// A claude of the session whose file has no bridge session: remote control is off.
    Off(u32),
    /// A claude of the session whose file has no bridge session, but which runs under a
    /// gateway (API-token) login: remote control is not applicable to it, and never a fault.
    Gateway(u32),
    /// No claude of the session has a file that can be read as its own.
    Unknown,
}

/// 4.8: whether the claude below the panes `pane_pids` has remote control on, by the file Claude
/// Code keeps of each running process (`<sessions>/<pid>.json`). It is on when a claude's file
/// has a `bridgeSessionId` that is a string and not empty; off when a file of one is read and has
/// none (missing or `null`). A file is a claude's own only by `fleet_actual::is_own_pid_file`
/// (`pid` equal and `procStart` equal where both are known): a file an earlier process of the
/// same pid left is no answer. Claude Code's file is its own internal format, so a file that
/// cannot be read is `Unknown`, never `Off`. Any claude that is on makes the session on.
///
/// The variant (`ProcTree::claude_variant`) is part of the judgement: a gateway claude (the
/// router wrappers the fleet runs, logged in with an API token) has no remote control by
/// design — it needs a subscription login — so its missing bridge is `Gateway`, never `Off`.
/// A subscription claude keeps the rule above exactly, and one whose environment cannot be
/// read (`Unknown` variant) is judged as before: no exemption is invented from ignorance. A
/// subscription claude that is off outweighs a gateway one, as an on one outweighs both.
pub fn remote_control(
    tree: &dyn ProcTree,
    procs: &ProcSnapshot,
    pane_pids: &[u32],
    sessions: &Path,
) -> RemoteControl {
    let mut off = None;
    let mut gateway = None;
    for pid in crate::fleet_actual::claudes_below(procs, pane_pids) {
        let Some(file) = fs::read_to_string(sessions.join(format!("{pid}.json")))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            continue;
        };
        if !crate::fleet_actual::is_own_pid_file(&file, procs, pid) {
            continue;
        }
        match file.get("bridgeSessionId") {
            Some(Value::String(id)) if !id.is_empty() => return RemoteControl::On,
            None | Some(Value::Null) | Some(Value::String(_)) => {
                if tree.claude_variant(pid) == Some(ClaudeVariant::Gateway) {
                    gateway.get_or_insert(pid);
                } else {
                    off.get_or_insert(pid);
                }
            }
            // a value of some other kind: not a format this build knows
            Some(_) => {}
        }
    }
    if let Some(pid) = off {
        RemoteControl::Off(pid)
    } else if let Some(pid) = gateway {
        RemoteControl::Gateway(pid)
    } else {
        RemoteControl::Unknown
    }
}

/// One desired session of this host as `fleet push` reports it (4.7): the desired state, and —
/// the fields this build adds, each `None` where it cannot be told — what actually runs on the
/// session's panes at the moment of the report. Process level only: nothing here judges an
/// account or a model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredSession {
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    pub enabled: bool,
    /// ok, no-rc, missing, failed, attended, held, busy, invalid, running-elsewhere,
    /// indeterminate or disabled.
    pub state: String,
    /// Whether a claude runs below the session's panes. Told for a disabled row too (its Claude
    /// may run there all the same); never for one that cannot be read, whose session is not to
    /// be known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    /// The lowest pid of the claudes below the session's panes; `None` when none runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// That pid's start time (`stat` field 22), as the snapshot read it: what tells it from a
    /// later process of the same pid. `None` where none runs, where it cannot be read, or a
    /// build before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<u64>,
    /// When that claude was last active (RFC 3339 UTC): the later of its own pid file's
    /// `statusUpdatedAt` and its transcript's modification time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<String>,
    /// The id of that claude's conversation, from its pid file: what its notes in cort are kept
    /// under. `None` where none runs, several run, or a build before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// busy, dialog, idle, compact-stuck or api-error, from Claude Code's own files of the
    /// claude there; `None` where none runs, several run, or it cannot be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// The claude's raw pid-file `status` where `health` cannot be told because the status is
    /// one this build does not know (capped, as written); `None` otherwise — a snapshot from a
    /// build before this field has none either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_unknown: Option<String>,
    /// The question an idle claude there stopped on (`fleet_actual::ClaudeFiles::question`);
    /// `None` where there is none, or a build before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// What the wake of the claude there has come to while its episode lasts: `woken`,
    /// `cannot-wake` or `dialog-stuck`; `None` where none lasts (or a build before the wake).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    /// `desired-not-running` (enabled, valid, no claude below the panes) or
    /// `running-not-desired` (the row is disabled but a claude runs there); `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<String>,
    /// `subscription` or `gateway`: which kind of login the claude at `pid` runs under
    /// (`fleet_proc::ClaudeVariant`), from the presence of an API-token variable in its
    /// environment — never the value. `None` where no claude runs or the environment cannot
    /// be read, or a build before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// The model that claude runs with, where it can be told without guessing
    /// (`ANTHROPIC_MODEL`, else the single `--settings` `availableModels` entry). Informational:
    /// it never changes a judgement. `None` where it cannot be told, or a build before this
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The classified program in front of the row's window pane (`fleet_actual::pane_program`):
    /// `claude`, `codex`, another program's comm, or `None` where a shell is in front, where
    /// the pane cannot be told, or a build before this field. It changes nothing about
    /// `running`: coordinator capability checks read it beside the row's launcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

/// A claude of this uid inside a tmux session no row of this host names, as the same report
/// tells it: what runs beyond the desired list. Only claudes inside tmux are these — one in a
/// plain terminal is no fleet session — and a process whose pane cannot be told is never listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndesiredSession {
    /// The tmux session the claude runs in.
    pub tmux: String,
    pub pid: u32,
    /// Where the claude runs; `None` where its directory cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Always true: the process is there, running.
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_at: Option<String>,
    /// The conversation of this claude, as with `DesiredSession.session_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// The claude's raw pid-file `status` where `health` cannot be told because the status is
    /// one this build does not know (capped, as written); `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_unknown: Option<String>,
    /// The question an idle claude there stopped on (`fleet_actual::ClaudeFiles::question`);
    /// `None` where there is none, or a build before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// Always `running-not-desired`.
    pub flag: String,
    /// `subscription` or `gateway`: which kind of login this claude runs under
    /// (`fleet_proc::ClaudeVariant`), as with `DesiredSession.variant`; `None` where the
    /// environment cannot be read, or a build before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// The model this claude runs with, where it can be told without guessing, as with
    /// `DesiredSession.model`; `None` where it cannot be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// The `MISS` figure: missing and failed rows, and those kept from their Claude by a person or
/// by a copy running elsewhere (4.1 step 9). A row the host check cannot make up its mind about
/// has no Claude of its own and was not started: it misses all the same.
pub fn miss_count(rows: &[DesiredSession]) -> usize {
    rows.iter()
        .filter(|d| {
            matches!(
                d.state.as_str(),
                "missing" | FAILED | ATTENDED | ELSEWHERE | INDETERMINATE
            )
        })
        .count()
}

/// The `NORC` figure (4.8): rows whose Claude runs with the remote control they ask for off.
pub fn no_rc_count(rows: &[DesiredSession]) -> usize {
    rows.iter().filter(|d| d.state == NO_RC).count()
}

/// One reading of tmux and the processes, by which a row is judged.
struct View<'a> {
    /// What tells an nvm codex, whose comm is `node`, by its hint.
    tree: &'a dyn ProcTree,
    panes: &'a [Pane],
    clients: &'a [Client],
    procs: &'a ProcSnapshot,
    now: u64,
    attended_window: u64,
    home: &'a str,
}

enum Judged {
    Invalid(String),
    ClaudeHere,
    /// A codex runs in front of a pane of the session: settled like a busy claude (no
    /// start is typed over it), and the board wake may type into it (`fleet_wake`).
    CodexHere,
    /// The pid, and the tmux session it is in (`None`: none).
    Elsewhere(u32, Option<String>),
    /// A claude that runs below a pane of the session outside the row's named window, with no
    /// claude in that window: any such claude where the window is not there, and one in the
    /// row's directory where it is. Not told apart from this row's claude (someone may have
    /// started it by hand), it is settled like `Elsewhere`: the row is not ok, nothing is
    /// typed into it and no second one is started beside it.
    WrongWindow(Stray),
    /// The pid of a claude whose directory cannot be read, below no pane of this session: the
    /// host's answer cannot be told (4.1 step 5.4).
    Indeterminate(u32),
    Attended,
    Held,
    Busy(String),
    /// The target is an idle shell (`Some`) or does not exist yet (`None`).
    Start(Option<Target>),
}

/// The claude of a `Judged::WrongWindow`.
struct Stray {
    pid: u32,
    /// The index of the tmux window it is in.
    index: u32,
    /// The row's window name, and whether a window of that name is there.
    window: String,
    there: bool,
}

/// The line to copy that makes `stray`'s window the row's, or the other way out. A window of
/// the row's name that is there is renamed out of the way first: two of one name are neither.
fn stray_fix(session: &str, stray: &Stray) -> String {
    let word = |s: &str| {
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:".contains(c);
        if s.chars().all(plain) {
            s.to_owned()
        } else {
            crate::fleet_sessions::quote(s)
        }
    };
    let (session, window) = (printable(session), printable(&stray.window));
    let target = |name: &str| word(&format!("{session}:{name}"));
    let mut fix = format!(
        "tmux rename-window -t {} {}",
        target(&stray.index.to_string()),
        word(&window)
    );
    if stray.there {
        fix = format!(
            "tmux rename-window -t {} {} && {fix}",
            target(&window),
            word(&format!("{window}-old"))
        );
    }
    format!(
        "to fix: `{fix}`, or record the row again without `--window` (`claudecat fleet sessions set . {} …`; `set` replaces the whole row, so give its other options again)",
        word(&session)
    )
}

/// The pane keys would go into.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    session_id: String,
    pane_id: String,
    pane_pid: u32,
}

impl View<'_> {
    /// 4.1 step 5.2: the pane to type into, found by name here. A row's window must start with
    /// a letter; two windows of one name are none to choose; a row without a window takes the
    /// active pane of the session's first window. `Ok(None)`: there is nothing to type into yet.
    fn target<'p>(
        &self,
        row: &SessionRow,
        session: &[&'p Pane],
    ) -> Result<Option<&'p Pane>, String> {
        let active_of = |window_id: &str| {
            let panes: Vec<&Pane> = session
                .iter()
                .copied()
                .filter(|p| p.window_id == window_id)
                .collect();
            panes.iter().find(|p| p.active).or(panes.first()).copied()
        };
        match &row.window {
            None => Ok(session
                .iter()
                .map(|p| p.window_index)
                .min()
                .and_then(|first| {
                    session
                        .iter()
                        .find(|p| p.window_index == first)
                        .and_then(|p| active_of(&p.window_id))
                })),
            Some(window) => {
                if !window.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    return Err(format!(
                        "window `{}` must start with a letter (an all-digit name would be read as an index)",
                        printable(window)
                    ));
                }
                let named: Vec<&Pane> = session
                    .iter()
                    .copied()
                    .filter(|p| p.window == *window)
                    .collect();
                // windows, not panes: a window of two panes is listed twice and is still one
                let mut windows: Vec<&str> = named.iter().map(|p| p.window_id.as_str()).collect();
                windows.sort_unstable();
                windows.dedup();
                match windows.as_slice() {
                    [] => Ok(None),
                    [one] => Ok(active_of(one)),
                    _ => Err(format!(
                        "two windows or more of the session are called `{}`: none is typed into",
                        printable(window)
                    )),
                }
            }
        }
    }

    /// The claude of another window that keeps a row with a named window, and no claude in
    /// it, from being started (`Judged::WrongWindow`). `there`: the named window exists, and
    /// only a claude in the row's directory does. Where it does not exist, so does a claude of
    /// a directory that cannot be read, and any claude of a session with one window (that
    /// window would be renamed to the row's and taken over); among several windows a claude of
    /// another directory is someone else's, and the row's window is opened beside it.
    fn stray(&self, row: &SessionRow, session: &[&Pane], there: bool) -> Option<Stray> {
        let window = row.window.as_ref()?;
        let pane_pids: Vec<u32> = session.iter().map(|p| p.pane_pid).collect();
        let claudes = crate::fleet_actual::claudes_below(self.procs, &pane_pids);
        let key = dir_key(&row.dir, self.home);
        let here: Vec<u32> = self
            .procs
            .claudes()
            .into_iter()
            .filter(|(_, cwd)| *cwd == key)
            .map(|(pid, _)| pid)
            .collect();
        let unreadable = self.procs.claudes_unreadable();
        let mut windows: Vec<&str> = session.iter().map(|p| p.window_id.as_str()).collect();
        windows.sort_unstable();
        windows.dedup();
        crate::fleet_actual::outermost(self.procs, &claudes)
            .into_iter()
            .filter(|pid| {
                here.contains(pid) || (!there && (windows.len() == 1 || unreadable.contains(pid)))
            })
            .find_map(|pid| {
                let pane = session
                    .iter()
                    .find(|p| self.procs.is_below(pid, p.pane_pid))?;
                Some(Stray {
                    pid,
                    index: pane.window_index,
                    window: window.clone(),
                    there,
                })
            })
    }

    /// 4.1 steps 5.2–5.5 and 4.2, in that order.
    fn judge(&self, row: &SessionRow) -> Judged {
        let session: Vec<&Pane> = self
            .panes
            .iter()
            .filter(|p| p.session == row.session)
            .collect();
        let target = match self.target(row, &session) {
            Ok(target) => target,
            Err(reason) => return Judged::Invalid(reason),
        };
        // 5.3 this session first: claude below a pane of it, the whole tree. Where the row
        // names a window, only that window's panes are this row's — a claude below another
        // pane of the session is not told apart from this row's claude (someone may have
        // started it by hand), so nothing is typed into it. One of another window in the row's
        // directory may be the same conversation: no second one is started. A claude of
        // another directory is someone else's, and the row's window is started or opened
        // beside it — except where the named window is not there and the session has only one
        // window, for `create_target` would rename that one to the row's name, taking over
        // the pane it runs in (`stray`).
        let own = in_row_window(row, &session);
        let claude_below = |panes: &[&Pane]| {
            panes
                .iter()
                .any(|p| self.procs.has_claude_below(p.pane_pid))
        };
        if claude_below(&own) {
            return Judged::ClaudeHere;
        }
        if let Some(stray) = self.stray(row, &session, !own.is_empty()) {
            return Judged::WrongWindow(stray);
        }
        // a codex in front of one of the row's panes is running its session, not a shell to
        // start over: settled (busy), and only the board wake goes there (`fleet_wake`)
        if own
            .iter()
            .any(|p| codex_in_front_of(self.tree, self.procs, p.pane_pid))
        {
            return Judged::CodexHere;
        }
        // 5.4 then the host: claude in this directory, below no pane of this session
        let key = dir_key(&row.dir, self.home);
        for (pid, cwd) in self.procs.claudes() {
            if cwd == key && !session.iter().any(|p| self.procs.is_below(pid, p.pane_pid)) {
                let panes: Vec<(u32, String)> = self
                    .panes
                    .iter()
                    .map(|p| (p.pane_pid, p.session.clone()))
                    .collect();
                return Judged::Elsewhere(pid, tmux_session_for(pid, &self.procs.ppids, &panes));
            }
        }
        // A claude of this uid in a directory that cannot be read may be in that one, under
        // another session or none: to type would be to risk a second one beside it. One below
        // a pane of this session was answered above (5.3).
        if let Some(&pid) = self.procs.claudes_unreadable().first() {
            return Judged::Indeterminate(pid);
        }
        // 5.5 someone using it: a client that looks at the target window and was active in the
        // last quarter of an hour, a hold. With no window to type into yet there is none to
        // look at: it is made without being shown (`new-window -d`)
        if target.is_some_and(|pane| {
            crate::fleet_tmux::attended(
                self.clients,
                &row.session,
                &pane.window_id,
                self.now,
                self.attended_window,
            )
        }) {
            return Judged::Attended;
        }
        if session.iter().any(|p| p.held) {
            return Judged::Held;
        }
        let Some(pane) = target else {
            return Judged::Start(None);
        };
        if pane.in_mode {
            return Judged::Busy("the pane is in copy-mode or another mode".to_owned());
        }
        if pane.dead {
            return Judged::Busy("the pane is dead".to_owned());
        }
        // 4.2: an idle shell, by the process tree from `#{pane_pid}` down
        if let Err(judged) = idle_shell(self.procs, pane.pane_pid) {
            return judged;
        }
        Judged::Start(Some(Target {
            session_id: pane.session_id.clone(),
            pane_id: pane.pane_id.clone(),
            pane_pid: pane.pane_pid,
        }))
    }
}

/// Whether a codex runs in front of `pane_pid`'s terminal, as the board wake tells it
/// (`fleet_wake::codex_pids`): the hint tells an nvm codex, whose comm is `node`.
fn codex_in_front_of(tree: &dyn ProcTree, procs: &ProcSnapshot, pane_pid: u32) -> bool {
    !codex_pids(tree, procs, &[pane_pid]).is_empty()
}

/// 4.2 for the pane's process tree alone, from one reading: the pane's process is a shell the
/// line is written for, it is the foreground process group of its terminal with no other
/// process in that group, and nothing below it is Claude Code. `Ok`: the shell's `comm`, the
/// name tmux is given to check against. `Err`: what is there instead.
///
/// tmux cannot see which process group is in the foreground of a pane. A job whose process is a
/// shell too (a subshell, a script) is not told from the pane's own shell by tmux's guard; this
/// reading is what sees it, so it is taken as the last thing before the keys.
fn idle_shell(procs: &ProcSnapshot, pane_pid: u32) -> Result<String, Judged> {
    if procs.has_claude_below(pane_pid) {
        return Err(Judged::ClaudeHere);
    }
    let Some(comm) = procs.comm(pane_pid) else {
        return Err(Judged::Busy("the pane's process is gone".to_owned()));
    };
    if !Shell::from_comm(comm).is_supported() {
        return Err(Judged::Busy(format!(
            "`{comm}` is in the pane; the line is written for bash, zsh and sh only"
        )));
    }
    if !procs.is_foreground(pane_pid) {
        let program = procs
            .foreground_program(pane_pid)
            .unwrap_or_else(|| "a program that is not below the pane".to_owned());
        return Err(Judged::Busy(format!(
            "{program} is in the foreground of the pane"
        )));
    }
    let others = procs.others_in_foreground(pane_pid);
    if !others.is_empty() {
        return Err(Judged::Busy(format!(
            "another process of the pane's terminal is in the foreground group with its shell (pid {others:?}): a job started without job control, not a prompt nobody is at"
        )));
    }
    Ok(comm.to_owned())
}

/// The same, owned, from one reading of the machine. `quiet`: tmux is not asked (a dry run
/// with no server to ask).
fn judge_now(env: &Env, row: &SessionRow, quiet: bool) -> Result<Judged, String> {
    let (panes, clients) = if quiet {
        (Vec::new(), Vec::new())
    } else {
        (env.tmux.panes()?, env.tmux.clients()?)
    };
    let procs = env.procs.snapshot();
    Ok(View {
        tree: env.procs,
        panes: &panes,
        clients: &clients,
        procs: &procs,
        now: env.clock.now(),
        attended_window: env.timing.attended_window,
        home: &env.home,
    }
    .judge(row))
}

/// A judgement that is not "type into it", as the row's outcome.
fn settled(outcome: &mut RowOutcome, judged: &Judged) -> bool {
    let (state, detail): (&'static str, String) = match judged {
        Judged::Start(_) => return false,
        Judged::Invalid(reason) => (INVALID, reason.clone()),
        Judged::ClaudeHere => (
            OK,
            match &outcome.window {
                Some(window) => format!("claude runs in the row's window `{window}`"),
                None => "claude runs in the session".to_owned(),
            },
        ),
        Judged::CodexHere => (
            BUSY,
            match &outcome.window {
                Some(window) => format!("codex runs in the row's window `{window}`"),
                None => "codex runs in the session".to_owned(),
            },
        ),
        Judged::Elsewhere(pid, session) => (
            ELSEWHERE,
            format!(
                "pid {pid} runs claude in that directory, in tmux session {}",
                session
                    .as_deref()
                    .map(|s| format!("`{}`", printable(s)))
                    .unwrap_or_else(|| "no tmux session at all".to_owned())
            ),
        ),
        Judged::WrongWindow(stray) => (
            ELSEWHERE,
            format!(
                "pid {} runs claude in a window of this session that is not the row's window \
                 `{}` ({}): it cannot be told apart from this row's claude, so nothing is typed \
                 into it and no second one is started; {}",
                stray.pid,
                printable(&stray.window),
                if stray.there {
                    "which is there without a claude"
                } else {
                    "which is not there"
                },
                stray_fix(&outcome.session, stray)
            ),
        ),
        Judged::Indeterminate(pid) => (
            INDETERMINATE,
            format!(
                "pid {pid} runs claude in a directory that cannot be read, so it cannot be told whether it is this one: a second one is not started"
            ),
        ),
        Judged::Attended => (
            ATTENDED,
            "a client looking at the row's window was active within the last 15 minutes".to_owned(),
        ),
        Judged::Held => (
            HELD,
            format!(
                "@claudecat-hold is set on the session (`--release {}` lifts it)",
                outcome.session
            ),
        ),
        Judged::Busy(reason) => (BUSY, reason.clone()),
    };
    outcome.state = state;
    outcome.detail = printable(&detail);
    true
}

/// 4.8 on a row whose Claude runs in its session, from one reading: what the claude below the
/// row's own panes (`in_row_window`) says of its remote control, under the variant rule (`remote_control`). The one
/// place every `no-rc` judgement goes through.
fn remote_control_result(
    tree: &dyn ProcTree,
    view: &View,
    row: &SessionRow,
    sessions: &Path,
) -> RemoteControl {
    if !asks_remote_control(&row.args) {
        return RemoteControl::Unknown;
    }
    let session: Vec<&Pane> = view
        .panes
        .iter()
        .filter(|p| p.session == row.session)
        .collect();
    let panes: Vec<u32> = in_row_window(row, &session)
        .iter()
        .map(|p| p.pane_pid)
        .collect();
    remote_control(tree, view.procs, &panes, sessions)
}

/// The pid of a claude there without the remote control the row asks for. `None`: the row does
/// not ask, it is on, it cannot be told, or the claude is a gateway one (remote control not
/// applicable — see `remote_control_gateway`).
fn remote_control_off(
    tree: &dyn ProcTree,
    view: &View,
    row: &SessionRow,
    sessions: &Path,
) -> Option<u32> {
    match remote_control_result(tree, view, row, sessions) {
        RemoteControl::Off(pid) => Some(pid),
        RemoteControl::On | RemoteControl::Gateway(_) | RemoteControl::Unknown => None,
    }
}

/// The pid of a gateway claude there whose row asks for remote control it cannot have: told
/// apart so the row's detail can say why it is not `no-rc`, never silently swallowed.
fn remote_control_gateway(
    tree: &dyn ProcTree,
    view: &View,
    row: &SessionRow,
    sessions: &Path,
) -> Option<u32> {
    match remote_control_result(tree, view, row, sessions) {
        RemoteControl::Gateway(pid) => Some(pid),
        RemoteControl::On | RemoteControl::Off(_) | RemoteControl::Unknown => None,
    }
}

/// Why a gateway claude is not told `no-rc`, as the row's detail carries it.
fn gateway_rc_note(pid: u32) -> String {
    format!("; gateway login (API token): remote control not applicable (claude pid {pid})")
}

/// 4.8 for ensure, from a reading of its own: an `ok` row whose Claude has remote control off
/// becomes `no-rc` — unless the Claude runs under a gateway login, whose remote control is off
/// by design: it stays `ok`, and its detail says why. A reading that fails leaves it `ok`:
/// what cannot be told is not told.
fn remote_control_now(env: &Env, row: &SessionRow, outcome: &mut RowOutcome) {
    let Ok(panes) = env.tmux.panes() else {
        return;
    };
    let procs = env.procs.snapshot();
    let view = View {
        tree: env.procs,
        panes: &panes,
        clients: &[],
        procs: &procs,
        now: env.clock.now(),
        attended_window: env.timing.attended_window,
        home: &env.home,
    };
    match remote_control_result(env.procs, &view, row, &env.paths.claude_sessions) {
        RemoteControl::Off(pid) => {
            outcome.state = NO_RC;
            let place = match &outcome.window {
                Some(window) => format!("the row's window `{window}`"),
                None => "the session".to_owned(),
            };
            outcome.detail = format!(
                "claude runs in {place} (pid {pid}), but remote control is off though the row asks for {REMOTE_CONTROL_FLAG}: turn it on there (/remote-control); ensure does not type into a running Claude"
            );
        }
        RemoteControl::Gateway(pid) => {
            outcome.detail.push_str(&gateway_rc_note(pid));
        }
        RemoteControl::On | RemoteControl::Unknown => {}
    }
}

/// Whether one row's Claude runs as the row asks, by the reading `view`: its pane is there, an
/// outermost claude below the row's own panes (`in_row_window`, as `judge` goes by) is the
/// foreground program of its pane and runs under the remote control name the row asks for. A
/// claude that has exited is not in the reading at all (`ProcFs`). A row without remote control
/// stays what it was found (`no-rc`, exit 4) — a gateway claude (API-token login) is exempt,
/// its detail saying remote control is not applicable to it — and so does one whose wake gave
/// up: neither is a failure besides. A claude started a moment ago has not connected its
/// remote control yet, so `started` is not asked whether it is off.
fn check_row(env: &Env, view: &View, row: &SessionRow, outcome: &mut RowOutcome) -> Verdict {
    let session: Vec<&Pane> = view
        .panes
        .iter()
        .filter(|p| p.session == row.session)
        .collect();
    let state = outcome.state;
    // at the two-failure stop, the failure line of the check and (through it) of every report
    // names why the last start failed, not only that there is no claude
    let last_start = if outcome.failed_twice {
        outcome
            .last_start_cause
            .as_deref()
            .map(|cause| format!("; last start: {}", printable(cause)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let failed = |why: &str| match state {
        FAILED | FLAPPING => Verdict::Failed(format!("{why} (ensure: {state}){last_start}")),
        _ => Verdict::Failed(format!("{why}{last_start}")),
    };
    if session.is_empty() {
        // the session this ensure started a claude in is gone, so that claude is gone too: the
        // start counts as a failed start, as when only the claude is found dead below
        if let Some(pid) = outcome.started {
            outcome.died_after_start = true;
            outcome.last_start_cause =
                Some(format!("claude (pid {pid}) died after it was started"));
            outcome
                .detail
                .push_str(&format!("; claude (pid {pid}) died after it was started"));
        }
        return failed("no tmux pane");
    }
    let pane_pids: Vec<u32> = in_row_window(row, &session)
        .iter()
        .map(|p| p.pane_pid)
        .collect();
    let claudes = crate::fleet_actual::outermost(
        view.procs,
        &crate::fleet_actual::claudes_below(view.procs, &pane_pids),
    );
    if claudes.is_empty() {
        return match outcome.started {
            Some(pid) => {
                outcome.died_after_start = true;
                outcome.last_start_cause =
                    Some(format!("claude (pid {pid}) died after it was started"));
                outcome
                    .detail
                    .push_str(&format!("; claude (pid {pid}) died after it was started"));
                failed(&format!("claude (pid {pid}) died after it was started"))
            }
            None if matches!(view.target(row, &session), Ok(None)) => failed("no tmux pane"),
            None => failed("claude is not running in the pane"),
        };
    }
    // as the wake goes by it; a claude whose terminal cannot be told is not said to be wrong
    let front: Vec<u32> = claudes
        .into_iter()
        .filter(|pid| {
            view.procs.is_foreground(*pid)
                || view.procs.procs.get(pid).is_some_and(|c| c.tpgid.is_none())
        })
        .collect();
    if front.is_empty() {
        return failed("claude is not the foreground program of its pane");
    }
    if outcome.state == OK
        && remote_control_off(env.procs, view, row, &env.paths.claude_sessions).is_some()
    {
        outcome.state = NO_RC;
    } else if outcome.state == OK && !outcome.detail.contains("gateway login") {
        if let Some(pid) = remote_control_gateway(env.procs, view, row, &env.paths.claude_sessions)
        {
            outcome.detail.push_str(&gateway_rc_note(pid));
        }
    }
    if outcome.state == NO_RC {
        return Verdict::Left(NO_RC);
    }
    if let Some(asked) = row
        .args
        .chunks(2)
        .find(|pair| pair[0] == REMOTE_CONTROL_FLAG)
        .and_then(|pair| pair.get(1))
    {
        // a name that cannot be told is not a wrong one
        let names: Vec<Option<String>> = front
            .iter()
            .map(|pid| env.procs.remote_control_name(*pid))
            .collect();
        if names.iter().all(|n| n.as_ref().is_some_and(|n| n != asked)) {
            return failed("remote control name differs from the row's");
        }
    }
    match outcome.wake {
        Some(wake @ (crate::fleet_wake::CANNOT_WAKE | crate::fleet_wake::DIALOG_STUCK)) => {
            Verdict::Left(wake)
        }
        _ => Verdict::Ok,
    }
}

/// The check after the rows were handled, from a new reading of tmux and the processes: every row
/// of this host, in the order listed — the valid ones that ensure did not leave alone for a reason
/// of its own are checked (`check_row`), a disabled one among them when `--include-disabled` had
/// ensure handle it — and the windows claude runs in (`None`:
/// tmux could not be read).
fn post_check(
    env: &Env,
    listed: &[Listed],
    outcomes: &mut [RowOutcome],
) -> (Vec<Check>, Option<Vec<ClaudePane>>) {
    let panes = env.tmux.panes();
    let procs = env.procs.snapshot();
    let checks = listed
        .iter()
        .zip(outcomes.iter_mut())
        .map(|(l, outcome)| {
            let who = match &outcome.window {
                Some(window) => format!("{}/{window}", outcome.session),
                None => outcome.session.clone(),
            };
            let verdict = match (l.row(), &panes) {
                (None, _) => Verdict::Left(INVALID),
                _ if matches!(
                    outcome.state,
                    DISABLED
                        | CLOSED
                        | HELD
                        | ATTENDED
                        | BUSY
                        | ELSEWHERE
                        | INDETERMINATE
                        | UNTRUSTED
                        | INVALID
                ) =>
                {
                    Verdict::Left(outcome.state)
                }
                (Some(_), Err(_)) => {
                    Verdict::Failed("cannot be checked: tmux could not be read".to_owned())
                }
                (Some(row), Ok(panes)) => {
                    let view = View {
                        tree: env.procs,
                        panes,
                        clients: &[],
                        procs: &procs,
                        now: env.clock.now(),
                        attended_window: env.timing.attended_window,
                        home: &env.home,
                    };
                    check_row(env, &view, &row, outcome)
                }
            };
            Check { who, verdict }
        })
        .collect();
    let seen = panes
        .ok()
        .map(|panes| crate::fleet_report::claude_panes(&panes, &procs, listed));
    (checks, seen)
}

fn ensure_row(env: &Env, state: &mut StateFile, listed: &Listed, tmux_up: bool) -> RowOutcome {
    let timing = &env.timing;
    let mut outcome = RowOutcome {
        session: printable(&listed.session),
        window: listed.window.as_deref().map(printable),
        state: INVALID,
        detail: String::new(),
        long_missing: false,
        typed: false,
        attempted: false,
        wake: None,
        started: None,
        died_after_start: false,
        last_start_cause: None,
        failed_twice: false,
    };
    let Some(row) = listed.row() else {
        outcome.detail = printable(
            &listed
                .reason
                .clone()
                .unwrap_or_else(|| "cannot be read".to_owned()),
        );
        return outcome;
    };
    if !row.enabled && !env.include_disabled {
        outcome.state = DISABLED;
        outcome.detail = "disabled (`--include-disabled` starts it too)".to_owned();
        return outcome;
    }
    let now = env.clock.now();
    let key = StateFile::key(&row.session, row.window.as_deref(), &row.updated_at);
    // a run that stopped between writing an attempt down and its end (a crash): the attempt
    // counts as the failure it was written down as, whatever else the file says
    if let Some(saved) = state.rows.get_mut(&key) {
        if saved.attempting.is_some() {
            saved.failures = saved.failures.max(1);
        }
    }
    let mut entry = state.rows.get(&key).cloned().unwrap_or_default();
    outcome.long_missing = entry
        .missing_since
        .is_some_and(|since| now.saturating_sub(since) >= timing.missing_error_after);

    // 5.2-5.5, 5.8
    let judged = match judge_now(env, &row, env.dry_run && !tmux_up) {
        Ok(judged) => judged,
        Err(e) => {
            outcome.state = FAILED;
            outcome.detail = printable(&format!("tmux could not be read: {e}"));
            return outcome;
        }
    };
    // before whatever else stands in the pane is looked at: a closed row is nobody's trouble
    if row.on_demand && !matches!(judged, Judged::ClaudeHere | Judged::CodexHere) {
        match on_demand::stays_closed(env, state, &row) {
            Ok(None) => entry = state.rows.get(&key).cloned().unwrap_or_default(),
            Ok(Some(why)) => {
                outcome.state = CLOSED;
                outcome.detail = printable(&why);
                outcome.long_missing = false;
                return outcome;
            }
            Err(why) => {
                outcome.state = FAILED;
                outcome.detail = printable(&format!("on demand: {why}; it is not started"));
                return outcome;
            }
        }
    }
    if settled(&mut outcome, &judged) {
        if outcome.state == OK {
            remote_control_now(env, &row, &mut outcome);
        }
        // a Claude that stopped is woken, or said not to be wakeable; a codex gets its
        // board wake alone (`fleet_wake::wake_row` branches); a dry run types nothing
        if matches!(judged, Judged::ClaudeHere | Judged::CodexHere) && row.enabled && !env.dry_run {
            crate::fleet_wake::wake_row(env, state, &row, &mut outcome);
            if row.on_demand && matches!(judged, Judged::ClaudeHere) {
                on_demand::runs(env, state, &row);
                on_demand::close(env, &row, &mut outcome);
            }
        }
        return outcome;
    }
    // 4.4: read right before anything is typed; an untrusted directory is not typed into
    let dir = dir_key(&row.dir, &env.home);
    let mut noted = String::new();
    match trust(&env.paths.claude_json, Path::new(&dir)) {
        Trust::Trusted => {}
        Trust::Untrusted => {
            outcome.state = UNTRUSTED;
            outcome.detail = printable(&format!(
                "the directory `{dir}` has not accepted claude's trust dialog, nor has any directory above it: open claude there once and accept it"
            ));
            return outcome;
        }
        Trust::Unknown(why) => noted = format!("; trust-unknown ({})", printable(&why)),
    }
    // 4.3: twice failed in this boot, or flapping: not again
    let lifted = format!(
        "until the row changes, the machine boots again or `--retry {}` is given{noted}",
        printable(&row.session)
    );
    if entry.failures >= 2 {
        outcome.state = FAILED;
        outcome.failed_twice = true;
        outcome.last_start_cause = entry.last_start_cause.clone();
        let last_start = entry
            .last_start_cause
            .as_deref()
            .map(|cause| format!("; last start: {cause}"))
            .unwrap_or_default();
        outcome.detail = printable(&format!(
            "failed twice in this boot: not typed again {lifted}{last_start}"
        ));
        return outcome;
    }
    let starts = entry
        .started
        .iter()
        .filter(|t| now.saturating_sub(**t) < timing.flapping_window)
        .count();
    if starts >= timing.flapping_starts as usize {
        outcome.state = FLAPPING;
        outcome.detail = printable(&format!(
            "started {starts} times within an hour: not started again {lifted}"
        ));
        return outcome;
    }
    let row = if row.on_demand {
        match on_demand::launch(env, &row) {
            Ok(row) => row,
            Err(why) => {
                outcome.state = FAILED;
                outcome.detail = printable(&format!("on demand: {why}; it is not started"));
                return outcome;
            }
        }
    } else {
        row
    };
    let command = pane_command(Shell::Bash, &row, &env.home).unwrap_or_default();
    if env.dry_run {
        // 4.1 step 6: say, and nothing else
        outcome.state = WOULD_START;
        let session_there = match &judged {
            Judged::Start(Some(target)) => format!("pane {}", target.pane_id),
            Judged::Start(None) => "a session or window that would be created".to_owned(),
            _ => unreachable!("a judgement that is not a start was settled above"),
        };
        // the line as it is shown: env values of KEY/TOKEN/SECRET names masked (`shown_env`)
        let shown = SessionRow {
            env: crate::fleet_sessions::shown_env(&row.env),
            ..row.clone()
        };
        let shown = pane_command(Shell::Bash, &shown, &env.home).unwrap_or_default();
        outcome.detail = printable(&format!("would type into {session_there}: {shown}{noted}"));
        return outcome;
    }
    // 5.2: the session, then the window, when they are not there
    let mut made: Option<u64> = None;
    if matches!(judged, Judged::Start(None)) {
        if let Err(e) = create_target(env, &row) {
            outcome.state = FAILED;
            outcome.detail = printable(&format!("cannot create the session or window: {e}{noted}"));
            return outcome;
        }
        made = Some(env.clock.now());
    }
    // 5.6 to the keys, once more for as long as a pane this ensure made may still be starting:
    // what its shell runs on start can show in any reading before the keys, not only in the
    // first (`judge_new_pane`). What it ends with is the pane the keys went into.
    let target = loop {
        // 5.6: judged once more, right before the keys
        let again = match judge_new_pane(env, &row, made) {
            Ok(judged) => judged,
            Err(e) => {
                outcome.state = FAILED;
                outcome.detail = printable(&format!("tmux could not be read: {e}{noted}"));
                return outcome;
            }
        };
        if settled(&mut outcome, &again) {
            return outcome;
        }
        let Some(target) = (match &again {
            Judged::Start(target) => target.clone(),
            _ => None,
        }) else {
            outcome.state = BUSY;
            outcome.detail = printable(&format!("the pane to type into is gone{noted}"));
            return outcome;
        };
        // the attempt is written down first, and counts as a failure until it is confirmed: a run
        // that stops in between (a crash, a kill) does not lose it, and twice is still twice. A file
        // that cannot be written means no keys: without it nothing keeps count of the failures.
        // Written once: after a wait this loop comes round again, and the attempt is on disk
        // already, counted as one. The cause of the failure before it is cleared in the same
        // save: this attempt has none yet, and a crash here must leave it unknown (`None`, told
        // as no `; last start:` at the stop), not name the first attempt's cause as the last one's.
        if !outcome.attempted {
            let entry = state.rows.entry(key.clone()).or_default();
            let prior_cause = entry.last_start_cause.take();
            entry.failures = entry.failures.saturating_add(1);
            entry.attempting = Some(now);
            if let Err(e) = state.save(&env.paths.state()) {
                let entry = state.rows.get_mut(&key).unwrap();
                entry.failures = entry.failures.saturating_sub(1);
                entry.attempting = None;
                entry.last_start_cause = prior_cause;
                outcome.state = FAILED;
                outcome.detail = printable(&format!(
                    "the state file {} could not be written before the keys, so they were not sent: {e}{noted}",
                    env.paths.state().display()
                ));
                return outcome;
            }
            outcome.attempted = true;
        }
        // 5.6, the last reading before the keys (4.2): the pane's process tree once more, read
        // after the attempt is written down, which syncs a file and is slow. tmux cannot see which
        // process group is in the foreground of a pane, so this reading is the only one that sees a
        // job whose process is a shell too. From here to the keys nothing is read or written: no
        // file is synced, nothing is asked of Turso. The window that is left is written at `Guard`.
        let comm = match idle_shell(&env.procs.snapshot(), target.pane_pid) {
            Ok(comm) => comm,
            // its start-up, a moment before the keys: waited for, and all of it read again
            Err(judged) if matches!(judged, Judged::Busy(_)) && still_starting(env, made) => {
                env.clock.sleep(timing.poll_every);
                continue;
            }
            Err(judged) => {
                // nothing was typed: the attempt written down is taken back when the run ends, as
                // after a refusal by tmux's own guard
                let _ = settled(&mut outcome, &judged);
                return outcome;
            }
        };
        // tmux's own guard at the instant of the keys (the race that is left is written at `Guard`)
        let guard = Guard {
            pane_pid: target.pane_pid,
            idle_since: now.saturating_sub(timing.attended_window),
            comm,
        };
        match env.tmux.send(&target.pane_id, &command, &guard) {
            Ok(Sent::Typed) => break target,
            // its start-up at the instant of the keys, and nowhere before it: the same
            Ok(Sent::Refused) if still_starting(env, made) => {
                env.clock.sleep(timing.poll_every);
                continue;
            }
            Ok(Sent::Refused) => {
                // what changed is asked once more; where everything still says "type", it is the
                // session's own activity that tmux saw: somebody's. Busy or attended, never failed.
                let again = judge_now(env, &row, false).unwrap_or(Judged::Start(None));
                let judged = if matches!(again, Judged::Start(_)) {
                    Judged::Attended
                } else {
                    again
                };
                let _ = settled(&mut outcome, &judged);
                return outcome;
            }
            Err(e) => {
                outcome.typed = true;
                outcome.state = FAILED;
                outcome.last_start_cause = Some(printable(&format!(
                    "the keys could not be sent to {}: {e}",
                    target.pane_id
                )));
                outcome.detail = printable(&format!(
                    "the keys could not be sent to {}: {e}{noted}",
                    target.pane_id
                ));
                return outcome;
            }
        }
    };
    outcome.typed = true;
    // 5.7: claude has to show in the tree
    let deadline = env.clock.now() + timing.confirm_timeout.as_secs();
    loop {
        let procs = env.procs.snapshot();
        if let Some(pid) = procs
            .below(target.pane_pid)
            .into_iter()
            .find(|p| procs.comm(*p).is_some_and(crate::fleet::is_claude_comm))
        {
            outcome.state = STARTED;
            outcome.started = Some(pid);
            outcome.detail = printable(&format!(
                "typed into {}; claude is pid {pid}{noted}",
                target.pane_id
            ));
            if row.on_demand {
                on_demand::runs(env, state, &row);
            }
            return outcome;
        }
        if env.clock.now() >= deadline {
            outcome.state = FAILED;
            outcome.last_start_cause = Some("start not confirmed".to_owned());
            outcome.detail = printable(&format!(
                "typed into {}, but claude did not appear within {} s (failure {}){noted}",
                target.pane_id,
                timing.confirm_timeout.as_secs(),
                entry.failures + 1
            ));
            return outcome;
        }
        env.clock.sleep(timing.poll_every);
    }
}

/// A reading before anything is typed into the pane: the first after this ensure made it (at
/// `made`), and 5.6's right before the keys. A pane made a moment ago may have its shell still
/// running what it runs on start, in front of the pane (4.2 would call that `busy`) -- one thing
/// after another, and idle-looking between two -- so of such a pane any reading that says so is
/// waited for, up to `pane_start` after the pane was made; a pane that is still not the shell's
/// after that is judged as any pane is. Of a pane that was there already (`None`): one reading.
fn judge_new_pane(env: &Env, row: &SessionRow, made: Option<u64>) -> Result<Judged, String> {
    loop {
        let judged = judge_now(env, row, false)?;
        match judged {
            Judged::Busy(_) if still_starting(env, made) => env.clock.sleep(env.timing.poll_every),
            judged => return Ok(judged),
        }
    }
}

/// A pane this ensure made at `made`: whether its shell may still be starting, `pane_start` not
/// having passed since. A pane that was there already (`None`) never is.
fn still_starting(env: &Env, made: Option<u64>) -> bool {
    made.is_some_and(|made| env.clock.now().saturating_sub(made) < env.timing.pane_start.as_secs())
}

/// `new-session -d -s <session> -c <dir>` when the session is not there, and
/// `new-window -d -t <$id> -n <window> -c <dir>` for a row that names a window a session of
/// several has not. Both may start a server, so both go through the scope.
///
/// A session that is already there with exactly one window and none of the row's name — its
/// claude exited and tmux renamed the window after the shell (`zsh` for `claude`) — has
/// that one window renamed to the row's name and reused, not a second empty window beside
/// it. So is the first window of a session made here. With several windows nothing is guessed among them: the named window is created,
/// as before.
///
/// A codex in the session keeps its window from being taken over (the named one is created).
/// A claude that showed in the one window since the row was judged keeps anything from being
/// done: the reading that follows finds it there (`Judged::WrongWindow`).
fn create_target(env: &Env, row: &SessionRow) -> Result<(), String> {
    let dir = expand(&row.dir, &env.home);
    let mut panes = env.tmux.panes()?;
    if !panes.iter().any(|p| p.session == row.session) {
        env.tmux.start_session(&row.session, &dir)?;
        panes = env.tmux.panes()?;
    }
    let Some(session_id) = panes
        .iter()
        .find(|p| p.session == row.session)
        .map(|p| p.session_id.clone())
    else {
        return Err(format!(
            "session `{}` was not created",
            printable(&row.session)
        ));
    };
    if let Some(window) = &row.window {
        let named = panes
            .iter()
            .any(|p| p.session == row.session && p.window == *window);
        // the session's one window, by id, where there is exactly one: also that of a session
        // made just now, which would else stay in front, empty, beside the row's (#49)
        let mut windows: Vec<&str> = panes
            .iter()
            .filter(|p| p.session == row.session)
            .map(|p| p.window_id.as_str())
            .collect();
        windows.sort_unstable();
        windows.dedup();
        // a window with a codex in it is not taken over under the row's name: that codex would
        // be the row's from then on, and typed into
        let procs = env.procs.snapshot();
        let codex = panes
            .iter()
            .any(|p| p.session == row.session && codex_in_front_of(env.procs, &procs, p.pane_pid));
        let claude = panes
            .iter()
            .any(|p| p.session == row.session && procs.has_claude_below(p.pane_pid));
        match (!named, windows.as_slice()) {
            (true, [_]) if claude => {}
            (true, [only]) if !codex => env.tmux.rename_window(only, window)?,
            _ if !named => env.tmux.new_window(&session_id, window, &dir)?,
            _ => {}
        }
    }
    Ok(())
}

/// 4.1 step 3: this host's rows as Turso sent them, and whether they are the local copy.
fn desired_cells(env: &Env) -> Result<(Vec<Vec<Value>>, bool), i32> {
    let deadline = env.clock.now()
        + if env.boot {
            env.timing.turso_retry_total.as_secs()
        } else {
            0
        };
    let mut last;
    loop {
        match (env.rows)() {
            Ok(cells) => {
                if !env.dry_run {
                    let cache = Cache {
                        fetched_at: env.clock.now(),
                        rows: cells.clone(),
                    };
                    if let Err(e) = write_cache(&env.paths.cache(), &cache) {
                        (env.say)(&format!(
                            "fleet ensure: the copy of the desired sessions could not be written ({}): {e}",
                            env.paths.cache().display()
                        ));
                    }
                }
                return Ok((cells, false));
            }
            Err(e) => {
                last = e;
                if env.clock.now() >= deadline {
                    break;
                }
                env.clock.sleep(env.timing.turso_retry_every);
            }
        }
    }
    let copy = read_cache(&env.paths.cache());
    let now = env.clock.now();
    if let Some(cache) = copy
        .as_ref()
        .filter(|c| now.saturating_sub(c.fetched_at) <= env.timing.cache_max_age)
    {
        (env.say)(&format!(
            "fleet ensure: Turso could not be read ({last}): using the local copy of {} s ago",
            now.saturating_sub(cache.fetched_at)
        ));
        return Ok((cache.rows.clone(), true));
    }
    let why = match copy {
        Some(_) => "the local copy is older than 7 days".to_owned(),
        None => "there is no local copy (one 7 days old at most would do)".to_owned(),
    };
    (env.say)(&format!(
        "fleet ensure: cannot read the desired sessions: {last}; {why}. Nothing is done."
    ));
    Err(1)
}

/// What `prepare` found.
struct Prepared {
    /// A server answered before anything was started here.
    tmux_up: bool,
    /// What makes this attempt of a `--boot` a failure though the rows are still handled.
    unready: Vec<String>,
}

/// 4.1 step 4: the boot rule, systemd's tmpfiles, the wait of a `--boot` for a server with a
/// session, the server check, the boot session, continuum. `Ok(None)`: not `--boot`, booted less
/// than a quarter of an hour ago, marker not there: nothing is done. `temporary` is set once the
/// temporary session is started here, whatever comes after. `Err`: why the rows are not handled.
fn prepare(
    env: &Env,
    marker: &Path,
    booted_at: u64,
    temporary: &mut bool,
) -> Result<Option<Prepared>, String> {
    let timing = &env.timing;
    if !env.boot {
        if env.paths.wsl_boot.is_none()
            && !marker.exists()
            && env.clock.now().saturating_sub(booted_at) < timing.boot_grace
        {
            let left = timing
                .boot_grace
                .saturating_sub(env.clock.now().saturating_sub(booted_at));
            (env.say)(&format!(
                "fleet ensure: booted {} s ago and `fleet ensure --boot` has not finished: nothing is done ({} s to go)",
                env.clock.now().saturating_sub(booted_at),
                left
            ));
            return Ok(None);
        }
    } else if env.systemd.present() {
        // 4.1: `/run/user/<uid>` is tmpfiles' to make
        let deadline = env.clock.now() + timing.tmpfiles_wait.as_secs();
        let mut gave_up = String::new();
        loop {
            match env.systemd.tmpfiles_active() {
                Ok(true) => break,
                Ok(false) if env.clock.now() < deadline => env.clock.sleep(timing.poll_every),
                Ok(false) => {
                    gave_up = format!(
                        "not active after {} s: going on",
                        timing.tmpfiles_wait.as_secs()
                    );
                    break;
                }
                Err(e) => {
                    gave_up = format!("cannot be asked ({e}): going on");
                    break;
                }
            }
        }
        if !gave_up.is_empty() {
            (env.say)(&format!(
                "fleet ensure: systemd-tmpfiles-setup.service is {gave_up}"
            ));
        }
    }
    // a boot: what starts the server may come after this ensure. No server, or one with no
    // session yet, is waited for; the check for a lost socket comes after, since a tmux client
    // that is starting the server is a tmux of the default socket with no server answering
    let boots = env.boot && !env.dry_run;
    let mut waited_out = false;
    if boots {
        let deadline = env.clock.now() + timing.tmux_wait.as_secs();
        while pane_ids(env)?.is_empty() {
            if env.clock.now() >= deadline {
                waited_out = true;
                break;
            }
            env.clock.sleep(timing.poll_every);
        }
    }
    // 4.2, every ensure: a server of the default socket that the socket cannot reach
    let server = match env.tmux.server_pid() {
        Ok(server) => server,
        Err(e) => {
            (env.say)(&format!(
                "fleet ensure: tmux cannot be asked ({e}): nothing is done."
            ));
            return Err("tmux cannot be asked".to_owned());
        }
    };
    if server.is_none()
        && env.tmux.is_default_socket()
        && env.procs.snapshot().has_default_socket_tmux()
    {
        (env.say)(
            "fleet ensure: a tmux server of the default socket is running but the socket does not answer (the socket is lost): nothing is done on this machine.",
        );
        return Err("the tmux server's socket is lost".to_owned());
    }
    let mut unready = Vec::new();
    if boots {
        if server.is_none() {
            if let Err(e) = env.tmux.start_session(BOOT_SESSION, &env.home) {
                (env.say)(&format!(
                    "fleet ensure: the tmux server could not be started in a scope ({e}): nothing is done, and it is not started directly."
                ));
                return Err("the tmux server could not be started".to_owned());
            }
            *temporary = true;
        } else if waited_out {
            unready.push(format!(
                "tmux has no session after {} s",
                timing.tmux_wait.as_secs()
            ));
        }
        // 4.4: continuum restores into the server; wait for its panes to stop changing
        let deadline = env.clock.now() + timing.continuum_wait.as_secs();
        let mut stable_since = env.clock.now();
        let mut last = pane_ids(env)?;
        while env.clock.now().saturating_sub(stable_since) < timing.continuum_stable.as_secs()
            && env.clock.now() < deadline
        {
            env.clock.sleep(timing.poll_every);
            let ids = pane_ids(env)?;
            if ids != last {
                last = ids;
                stable_since = env.clock.now();
            }
        }
        if env.clock.now().saturating_sub(stable_since) < timing.continuum_stable.as_secs() {
            unready.push(format!(
                "tmux restore not settled after {} s",
                timing.continuum_wait.as_secs()
            ));
        }
        for why in &unready {
            (env.say)(&format!("fleet ensure: {why}."));
        }
    }
    Ok(Some(Prepared {
        tmux_up: server.is_some(),
        unready,
    }))
}

fn pane_ids(env: &Env) -> Result<Vec<String>, String> {
    match env.tmux.panes() {
        Ok(panes) => Ok(panes.into_iter().map(|p| p.pane_id).collect()),
        Err(e) => {
            (env.say)(&format!(
                "fleet ensure: tmux could not be read ({e}): nothing is done."
            ));
            Err("tmux could not be read".to_owned())
        }
    }
}

/// A `--boot` run that ends before its rows: the patrol watcher is told why, and the rows'
/// recipients only where `listed` says who they are. Always exit 1.
fn gave_up(env: &Env, booted_at: Option<u64>, why: &str, found: Found) -> i32 {
    if env.boot && !env.dry_run {
        crate::fleet_report::tell_boot(
            env,
            found.listed,
            &Report {
                boot: true,
                booted_at,
                attempts: 0,
                why: Some(why),
                checks: None,
                before: found.before,
                now: found.now,
                wsl: (env.wsl_boot)(),
                afk: env.supervisor.is_afk(),
                woke: None,
            },
        );
    }
    1
}

/// What a run that gave up could still read.
#[derive(Default)]
struct Found<'a> {
    listed: Option<&'a [Listed]>,
    before: Option<&'a [ClaudePane]>,
    now: Option<&'a [ClaudePane]>,
}

/// A `--boot` that waited `waited` seconds for the lock and did not get it: nothing is done to any
/// session, but the boot ensure has finished (the marker), and the rows and the claude windows are
/// read so that everyone affected can be told.
fn lock_held(env: &Env, runtime: &Path, marker: &Path, waited: u64) -> i32 {
    let why = format!("lock held by another ensure for {waited} s");
    (env.say)(&format!("fleet ensure: {why}; nothing was done."));
    mark_boot_done(env, marker);
    let listed = desired_cells(env).ok().map(|(cells, _)| {
        let cells: Vec<Value> = cells.into_iter().map(Value::Array).collect();
        read_cells(&cells, env.allow, &env.home, env.self_host.as_deref())
    });
    let boot = env.paths.identity(runtime).ok();
    let before = boot.as_ref().and_then(|(identity, _)| {
        crate::fleet_report::before_boot(&env.paths.claude_panes(), identity)
    });
    let now = env.tmux.panes().ok().map(|panes| {
        let procs = env.procs.snapshot();
        crate::fleet_report::claude_panes(&panes, &procs, listed.as_deref().unwrap_or_default())
    });
    let found = Found {
        listed: listed.as_deref(),
        before: before.as_deref(),
        now: now.as_deref(),
    };
    gave_up(env, boot.map(|(_, at)| at), &why, found)
}

fn mark_boot_done(env: &Env, marker: &Path) {
    let now = rfc3339_utc(env.clock.now());
    if let Err(e) = write_private(marker, format!("{now}\n").as_bytes()) {
        (env.say)(&format!(
            "fleet ensure: the boot marker {} could not be written: {e}.",
            marker.display()
        ));
    }
}

/// One ensure (4.1), in the order of the steps. A `--boot` waits for another ensure's lock, and
/// one that fails is tried again in the same run, `BOOT_ATTEMPTS` times in all; only what the last
/// one came to is told.
pub fn run(env: &Env) -> i32 {
    let say = |line: String| (env.say)(&line);
    // when this run itself started: the boot wake's age limit is told from it, so that a run
    // started in time but slow still wakes, where a run started long after the boot does not
    // (`fleet_wake::boot_wake`)
    let started_at = env.clock.now();
    // 1. a Mac is restored by the system
    if env.os == "macos" {
        say("fleet ensure: a Mac is restored by the system itself; nothing is done.".to_owned());
        return 0;
    }
    // systemd is booted here: a tmux server goes through `systemd-run --user`, which needs the
    // user's manager. Without it nothing is started, in a scope or out of one.
    if env.systemd.present() && !env.systemd.user_manager().unwrap_or(false) {
        say("fleet ensure: systemd is running here but its user manager does not answer `systemctl --user`, so nothing can be started through `systemd-run --user` -- and nothing is started without a scope: nothing is done.".to_owned());
        let booted_at = env
            .paths
            .runtime_dir
            .as_deref()
            .and_then(|dir| boot_identity(dir).ok())
            .map(|(_, at)| at);
        let why = "systemd's user manager does not answer";
        return gave_up(env, booted_at, why, Found::default());
    }
    let Some(runtime) = env
        .paths
        .runtime_dir
        .as_deref()
        .filter(|dir| dir.is_absolute())
    else {
        say("fleet ensure: no XDG_RUNTIME_DIR (an absolute /run/user/<uid>): the lock, the boot marker and the boot identity live there and nowhere else, so nothing is done.".to_owned());
        return gave_up(env, None, "no XDG_RUNTIME_DIR", Found::default());
    };
    if let Err(why) = prepare_runtime(&env.paths, env.dry_run) {
        let label = if env.paths.wsl_boot.is_some() {
            "WSL runtime"
        } else {
            "XDG_RUNTIME_DIR"
        };
        say(format!("fleet ensure: {label} {why}. Nothing is done."));
        let why = format!("{label} {why}");
        return gave_up(env, None, &why, Found::default());
    }
    // 2. the lock, before anything else. A dry run makes nothing: no directory and no file, so
    // it takes the lock only where the directory and the file are there already.
    let dir = runtime.join("claudecat");
    let lock = dir.join(LOCK_FILE);
    let there = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) && lock.exists();
    let skipped = env.dry_run && !there;
    let mut taken = if skipped {
        say(format!(
            "fleet ensure: a dry run makes nothing, so it takes no lock: {} is not there to take, and an ensure running now is not waited for.",
            lock.display()
        ));
        Ok(None)
    } else {
        if !env.dry_run && private_dir(&dir).is_err() {
            say(format!(
                "fleet ensure: {} cannot be made (or is not a directory): nothing is done.",
                dir.display()
            ));
            let booted_at = env.paths.identity(runtime).ok().map(|(_, at)| at);
            let why = "the claudecat runtime directory cannot be made";
            return gave_up(env, booted_at, why, Found::default());
        }
        if env.dry_run {
            take_lock_that_is(&lock)
        } else {
            take_lock(&lock)
        }
    };
    // a boot waits: a regular ensure the patrol started may be running, and a boot that left it
    // at that would tell nobody
    let waits = env.boot && !env.dry_run;
    let marker = dir.join(MARKER_FILE);
    // The wait counts the time it has slept, never the wall clock: a correction of
    // the clock during a boot (either way) neither stretches it past the unit timeout
    // nor cuts it short.
    let mut waited_for = Duration::ZERO;
    if waits && matches!(taken, Ok(None)) {
        say(format!(
            "fleet ensure: another ensure holds the lock: waiting up to {} s.",
            env.timing.lock_wait.as_secs()
        ));
        while matches!(taken, Ok(None)) && waited_for < env.timing.lock_wait {
            env.clock.sleep(env.timing.poll_every);
            waited_for += env.timing.poll_every;
            taken = take_lock(&lock);
        }
    }
    let _lock = match taken {
        Ok(Some(lock)) => Some(lock),
        Ok(None) if waits => {
            return lock_held(env, runtime, &marker, waited_for.as_secs());
        }
        Ok(None) if !skipped => {
            say("fleet ensure: another ensure holds the lock; nothing was done.".to_owned());
            return 0;
        }
        Ok(None) => None,
        Err(e) => {
            say(format!(
                "fleet ensure: the lock {} cannot be taken: {e}. Nothing is done.",
                lock.display()
            ));
            let booted_at = env.paths.identity(runtime).ok().map(|(_, at)| at);
            let why = format!("the lock cannot be taken: {e}");
            return gave_up(env, booted_at, &why, Found::default());
        }
    };
    let (identity, booted_at) = match env.paths.identity(runtime) {
        Ok(boot) => boot,
        Err(e) => {
            say(format!(
                "fleet ensure: the creation time of {} cannot be read ({e}): nothing is done.",
                runtime.display()
            ));
            let why = "the boot identity cannot be read";
            return gave_up(env, None, why, Found::default());
        }
    };
    let mut state = StateFile::load(&env.paths.state(), &identity);
    if let Some(session) = &env.retry {
        state.forget_session(session);
    }
    if let Some(session) = env.hold.as_deref().or(env.release.as_deref()) {
        return set_hold(env, session, env.hold.is_some());
    }
    if env.self_host.is_none() {
        say("fleet ensure: this machine's host name cannot be determined, so its rows cannot be told: nothing is done.".to_owned());
        let why = "this machine's host name cannot be determined";
        return gave_up(env, Some(booted_at), why, Found::default());
    }
    // `fleet sessions restart`, under the lock: refuse (busy, a dialog, another host, no
    // row) or exit the idle claude and wait for it; the ordinary run below then starts it
    // under the row as it stands now (env, args, name). A refusal types nothing.
    let mut restarted: Option<Restarted> = None;
    if let Some((host, session)) = env.restart.clone() {
        match restart_before_ensure(env, &host, &session) {
            Ok(done) => restarted = Some(done),
            Err(line) => {
                say(line);
                return 1;
            }
        }
    }
    let before = crate::fleet_report::before_boot(&env.paths.claude_panes(), &identity);
    let attempts = if env.boot && !env.dry_run {
        BOOT_ATTEMPTS
    } else {
        1
    };
    let mut ran = Ran {
        marker,
        identity,
        booted_at,
        before,
        temporary: false,
        listed: None,
        handled: false,
    };
    let mut tried = 1;
    let last = loop {
        let last = attempt(env, &mut state, &mut ran);
        if !last.failed() || tried >= attempts {
            break last;
        }
        say(format!(
            "fleet ensure: attempt {tried} of {attempts} failed: trying again in {} s.",
            env.timing.boot_retry_every.as_secs()
        ));
        env.clock.sleep(env.timing.boot_retry_every);
        tried += 1;
    };
    if !env.dry_run {
        finish(env, &ran);
        // after `finish`, so the boot marker never waits for it; the lock is still held, so a
        // regular ensure leaves the machine alone meanwhile
        let woke = match (env.boot, &ran.listed, &last.checks) {
            (true, Some(listed), Some(checks)) => Some(crate::fleet_wake::boot_wake(
                env,
                &mut state,
                listed,
                checks,
                ran.booted_at,
                started_at,
            )),
            _ => None,
        };
        let report = Report {
            boot: env.boot,
            booted_at: Some(ran.booted_at),
            attempts: tried,
            why: last.why.as_deref(),
            checks: last.checks.as_deref(),
            before: ran.before.as_deref(),
            now: last.seen.as_deref(),
            wsl: env.boot.then(env.wsl_boot).flatten(),
            afk: env.supervisor.is_afk(),
            woke: woke.as_deref(),
        };
        if env.boot {
            crate::fleet_report::tell_boot(env, ran.listed.as_deref(), &report);
        } else if let (Some(listed), Some(checks)) = (&ran.listed, &last.checks) {
            // rows that were not checked are neither failing nor over it: nothing is said
            crate::fleet_report::tell_ensure(env, listed, checks, &report);
        }
        // once a run, by its last attempt, and only where that one got as far as the rows
        if let (Some(listed), Some(_)) = (&ran.listed, &last.checks) {
            crate::fleet_wake::tell_unreached(env, &mut state, listed);
        }
    }
    // the restart this run carried, with the pid the ensure run left in the pane
    if let Some(done) = &restarted {
        let new_pid = done.pane_pid.and_then(|pane_pid| {
            let procs = env.procs.snapshot();
            crate::fleet_actual::outermost(
                &procs,
                &crate::fleet_actual::claudes_below(&procs, &[pane_pid]),
            )
            .into_iter()
            .next()
        });
        let transition = match (done.old_pid, new_pid) {
            (Some(old), Some(new)) => format!("pid {old} -> pid {new}"),
            (Some(old), None) => format!(
                "pid {old} exited; no new claude is running there (see the ensure lines above)"
            ),
            (None, Some(new)) => format!("no claude was running; started pid {new}"),
            (None, None) => "no claude is running there (see the ensure lines above)".to_owned(),
        };
        say(format!(
            "fleet sessions restart: {}/{}: {transition}",
            done.host, done.session
        ));
    }
    last.code
}

/// What the attempts of one run share.
struct Ran {
    marker: PathBuf,
    identity: String,
    booted_at: u64,
    /// The claude windows of before this boot (`fleet_report`).
    before: Option<Vec<ClaudePane>>,
    /// The temporary session was started here: closed when the run ends.
    temporary: bool,
    /// This host's rows, as the latest attempt that could read them did.
    listed: Option<Vec<Listed>>,
    /// An attempt got as far as the rows.
    handled: bool,
}

/// What one attempt came to.
#[derive(Default)]
struct Attempt {
    code: i32,
    /// Why it failed apart from its rows.
    why: Option<String>,
    /// `None`: the rows were not handled, or this is a dry run.
    checks: Option<Vec<Check>>,
    /// The claude windows seen after the rows.
    seen: Option<Vec<ClaudePane>>,
}

impl Attempt {
    fn failed(&self) -> bool {
        self.why.is_some()
            || self
                .checks
                .iter()
                .flatten()
                .any(|c| matches!(c.verdict, Verdict::Failed(_)))
    }
}

/// The delivery binding of each row whose claude this attempt started, and the check after it still
/// found, taken along to its new pane where the bound one is gone (`route::follow_start`); what
/// came of it goes into the row's detail.
fn follow_starts(env: &Env, listed: &[Listed], outcomes: &mut [RowOutcome]) {
    for (l, outcome) in listed.iter().zip(outcomes) {
        let (Some(row), Some(pid), false) = (l.row(), outcome.started, outcome.died_after_start)
        else {
            continue;
        };
        match crate::fleet_inbox::route::follow_start(env, &row, pid) {
            Ok(None) => {}
            Ok(Some(pane)) => outcome
                .detail
                .push_str(&format!("; board: delivery follows to {pane}")),
            Err(e) => outcome.detail.push_str(&printable(&format!(
                "; board: delivery could not follow: {e}"
            ))),
        }
    }
}

/// One attempt, everything read anew: the rows, tmux, each row, the check after them, and what is
/// written down of them.
fn attempt(env: &Env, state: &mut StateFile, ran: &mut Ran) -> Attempt {
    let say = |line: String| (env.say)(&line);
    // 3. the rows
    let (cells, _from_copy) = match desired_cells(env) {
        Ok(found) => found,
        Err(code) => {
            return Attempt {
                code,
                why: Some("the desired sessions cannot be read".to_owned()),
                ..Attempt::default()
            }
        }
    };
    let cells: Vec<Value> = cells.iter().map(|c| Value::Array(c.clone())).collect();
    let listed = read_cells(&cells, env.allow, &env.home, env.self_host.as_deref());
    ran.listed = Some(listed.clone());
    // 4. tmux
    let prepared = match prepare(env, &ran.marker, ran.booted_at, &mut ran.temporary) {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return Attempt::default(),
        Err(why) => {
            return Attempt {
                code: 1,
                why: Some(why),
                ..Attempt::default()
            }
        }
    };
    // 5. each row
    state.reach.clear();
    let mut outcomes = Vec::with_capacity(listed.len());
    for l in &listed {
        let mut outcome = ensure_row(env, state, l, prepared.tmux_up);
        if outcome.long_missing {
            if matches!(
                outcome.state,
                FAILED | FLAPPING | ATTENDED | ELSEWHERE | INDETERMINATE | BUSY | UNTRUSTED
            ) {
                outcome
                    .detail
                    .push_str("; missing its Claude for more than an hour: an error");
            } else {
                outcome.long_missing = false;
            }
        }
        let window = outcome
            .window
            .as_deref()
            .map(|w| format!("/{w}"))
            .unwrap_or_default();
        say(format!(
            "{}{window}: {} — {}",
            outcome.session, outcome.state, outcome.detail
        ));
        outcomes.push(outcome);
    }
    ran.handled = true;
    let why = (!prepared.unready.is_empty()).then(|| prepared.unready.join("; "));
    let (mut checks, mut seen) = (None, None);
    if !env.dry_run {
        let (checked, windows) = post_check(env, &listed, &mut outcomes);
        say("fleet ensure: the check after ensure:".to_owned());
        for check in &checked {
            say(format!("  {}", check.line()));
        }
        follow_starts(env, &listed, &mut outcomes);
        record(env, state, &listed, &outcomes, &ran.identity);
        if let Some(windows) = &windows {
            let file = env.paths.claude_panes();
            if let Err(e) = crate::fleet_report::save_panes(
                &file,
                &ran.identity,
                windows,
                ran.before.as_deref(),
            ) {
                say(format!(
                    "fleet ensure: the list of claude panes {} could not be written ({e}).",
                    file.display()
                ));
            }
        }
        (checks, seen) = (Some(checked), windows);
    }
    let mut attempt = Attempt {
        code: exit_code(&outcomes),
        why,
        checks,
        seen,
    };
    // an error stays 1; a row left without its Claude is above what only needs a person
    if attempt.why.is_some() {
        attempt.code = 1;
    } else if attempt.code != 1 && attempt.failed() {
        attempt.code = POSTCHECK_FAILED;
    }
    attempt
}

/// How long `fleet sessions restart` waits for the exited claude's pid to go.
pub const RESTART_EXIT_WAIT_SECS: u64 = 20;

/// What a restart does before the ordinary ensure run: start it (no claude there), or
/// exit the idle one (`/exit` typed) so the ensure run starts it under the row again.
pub(crate) enum RestartPlan {
    EnsureOnly { pane_pid: Option<u32> },
    Exit { pid: u32, pane: Pane, comm: String },
}

/// A restart whose exit (if any) is done: told with the new pid after the ensure run.
struct Restarted {
    host: String,
    session: String,
    old_pid: Option<u32>,
    pane_pid: Option<u32>,
}

/// The restart decision for one running claude, from one reading: the pane it is in (the
/// row's window alone — where the named window is gone, no other window of the session is
/// taken as the target: a claude below another pane of it cannot be told apart from this
/// row's claude, so nothing at all is typed into it, and with no claude below any pane of
/// the session the plan is `EnsureOnly`, the ensure run starting it in the session's one
/// window as `create_target` renames it to the row's name), its pid file's health and kind
/// (idle at the prompt, with nothing in the background) and its screen (no dialog, not
/// working). Anything else is a refusal (`Err`, nothing typed): busy, a dialog waiting,
/// background shells a restart would kill, a claude that cannot be told idle, several
/// claudes, a held or busy pane. No claude below the pane is `EnsureOnly`: the ensure run
/// starts it.
pub(crate) fn restart_plan(env: &Env, row: &SessionRow) -> Result<RestartPlan, String> {
    use crate::fleet_actual::{
        claude_files, claudes_below, outermost, API_ERROR, BUSY as HEALTH_BUSY, COMPACT_STUCK,
        DIALOG, IDLE, IDLE_SHELLS, STATUS_IDLE, STATUS_SHELL,
    };
    let panes = env.tmux.panes()?;
    let session: Vec<&Pane> = panes.iter().filter(|p| p.session == row.session).collect();
    let procs = env.procs.snapshot();
    let clients = env.tmux.clients().unwrap_or_default();
    let view = View {
        tree: env.procs,
        panes: &panes,
        clients: &clients,
        procs: &procs,
        now: env.clock.now(),
        attended_window: env.timing.attended_window,
        home: &env.home,
    };
    let target = match view.target(row, &session) {
        Ok(Some(pane)) => Some(pane.clone()),
        Ok(None) => {
            // the row's named window is gone: no other window of the session is taken as
            // the target — a claude below another pane of it cannot be told apart from
            // this row's claude (it may even run in this row's directory, one someone
            // started by hand), so nothing at all is typed into it. A row that names no
            // window is here only with no pane in the session at all, so no claude
            // either. No claude below any pane: `EnsureOnly`, the ensure run starting it
            // in the session's one window, which `create_target` renames to the row's
            // name and reuses (the pane it starts in is the one taken here, for the
            // restart's report); with several windows, which pane it starts in is not
            // guessed here
            let Some(window) = row.window.as_deref() else {
                return Ok(RestartPlan::EnsureOnly { pane_pid: None });
            };
            if let Some(stray) = view.stray(row, &session, false) {
                return Err(format!(
                    "claude pid {} runs in session `{}` but the row's window `{}` is not there: it cannot be told apart from this row's claude, so nothing is typed; {}",
                    stray.pid,
                    printable(&row.session),
                    printable(window),
                    stray_fix(&row.session, &stray)
                ));
            }
            let mut windows: Vec<&str> = session.iter().map(|p| p.window_id.as_str()).collect();
            windows.sort_unstable();
            windows.dedup();
            match windows.as_slice() {
                [only] => session
                    .iter()
                    .copied()
                    .filter(|p| p.window_id == *only)
                    .find(|p| p.active)
                    .or_else(|| session.iter().copied().find(|p| p.window_id == *only))
                    .cloned(),
                _ => None,
            }
        }
        Err(reason) => return Err(printable(&reason)),
    };
    let Some(pane) = target else {
        return Ok(RestartPlan::EnsureOnly { pane_pid: None });
    };
    if session.iter().any(|p| p.held) {
        return Err(format!(
            "session `{}` is held (@claudecat-hold); release it first (`fleet ensure --release {}`): nothing is typed",
            printable(&row.session),
            printable(&row.session)
        ));
    }
    if pane.in_mode || pane.dead {
        return Err("its pane is in a mode or dead (busy); nothing is typed".to_owned());
    }
    match outermost(&procs, &claudes_below(&procs, &[pane.pane_pid])).as_slice() {
        [] => {
            // as ensure judges it: no claude in the row's window, one of its directory in
            // another -- nothing would be started, so the restart is refused
            let own: Vec<&Pane> = session
                .iter()
                .copied()
                .filter(|p| row.window.as_ref() == Some(&p.window))
                .collect();
            let own_pids: Vec<u32> = own.iter().map(|p| p.pane_pid).collect();
            if !own.is_empty() && claudes_below(&procs, &own_pids).is_empty() {
                if let Some(stray) = view.stray(row, &session, true) {
                    return Err(format!(
                        "claude pid {} runs in this row's directory in another window of session `{}`, not in the row's window `{}`: nothing is typed; {}",
                        stray.pid,
                        printable(&row.session),
                        printable(&stray.window),
                        stray_fix(&row.session, &stray)
                    ));
                }
            }
            Ok(RestartPlan::EnsureOnly {
                pane_pid: Some(pane.pane_pid),
            })
        }
        [pid] => {
            let pid = *pid;
            if !procs.is_foreground(pid) {
                return Err(format!(
                    "claude pid {pid} is not the foreground program of its pane; nothing is typed"
                ));
            }
            match env.tmux.capture(&pane.pane_id) {
                Ok(text) => {
                    let screen = crate::fleet_wake::parse_screen(&text);
                    if screen.dialog {
                        return Err(
                            "a dialog is waiting on its screen; answer it there first: nothing is typed"
                                .to_owned(),
                        );
                    }
                    if screen.working {
                        return Err(
                            "claude is working (busy); nothing is typed".to_owned()
                        );
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "its screen cannot be read ({e}), so a dialog waiting there cannot be told apart: nothing is typed"
                    ))
                }
            }
            let files = claude_files(
                env.procs,
                &procs,
                &env.home,
                pid,
                env.clock.now(),
                env.wake.stuck_secs,
            );
            if files.status.as_deref() == Some(STATUS_SHELL) {
                return Err(format!(
                    "claude pid {pid} is idle with background shells still running (status `{STATUS_SHELL}`); `/exit` would kill them: nothing is typed"
                ));
            }
            match files.health.as_deref() {
                Some(IDLE) => {}
                Some(COMPACT_STUCK | API_ERROR) if files.status.as_deref() == Some(STATUS_IDLE) => {}
                Some(DIALOG) => {
                    return Err(
                        "a dialog is waiting (health `dialog`); answer it there first: nothing is typed"
                            .to_owned(),
                    )
                }
                Some(HEALTH_BUSY) => {
                    return Err("claude is busy; nothing is typed".to_owned())
                }
                Some(IDLE_SHELLS) => {
                    return Err(format!(
                        "claude pid {pid} is idle with background shells still running (health `{IDLE_SHELLS}`); `/exit` would kill them: nothing is typed"
                    ))
                }
                other => {
                    let status = files
                        .status
                        .as_deref()
                        .map(|s| format!("status `{}`", printable(s)))
                        .unwrap_or_else(|| "no status".to_owned());
                    return Err(format!(
                        "claude pid {pid} cannot be told idle (health {}, {status}); nothing is typed",
                        other.unwrap_or("-")
                    ));
                }
            }
            let comm = procs.comm(pid).unwrap_or_default().to_owned();
            Ok(RestartPlan::Exit { pid, pane, comm })
        }
        many => Err(format!(
            "several claudes run below its pane ({many:?}); which is the row's cannot be told: nothing is typed"
        )),
    }
}

/// Why an idle claude was not exited.
pub(crate) enum NotExited {
    Refused,
    /// `still` said no: the word was taken out again.
    NotWanted,
    Unsent(String),
    StillThere,
}

impl NotExited {
    pub(crate) fn said(&self, pane_id: &str, pid: u32) -> String {
        match self {
            NotExited::Refused => format!(
                "tmux's guard refused the keys into {pane_id} (the pane changed since it was read); nothing more is typed"
            ),
            NotExited::NotWanted => "it got something new to do".to_owned(),
            NotExited::Unsent(e) => format!("the keys could not be sent into {pane_id}: {e}"),
            NotExited::StillThere => format!(
                "claude pid {pid} did not exit within {RESTART_EXIT_WAIT_SECS} s after `/exit` (it is still there)"
            ),
        }
    }
}

/// `/exit` typed into the pane of the idle claude `pid` (`restart_plan`) and waited for, at most
/// `RESTART_EXIT_WAIT_SECS`. `typed`: the word is in its box already. `still` is asked
/// right before the Enter: `false` takes the word out again.
pub(crate) fn exit_idle_claude(
    env: &Env,
    pane: &Pane,
    pid: u32,
    comm: String,
    typed: bool,
    still: &dyn Fn() -> bool,
) -> Result<(), NotExited> {
    let guard = Guard {
        pane_pid: pane.pane_pid,
        idle_since: env.clock.now().saturating_sub(env.timing.attended_window),
        comm,
    };
    let word = (!typed).then_some(Keys::Literal("/exit"));
    for keys in word.into_iter().chain([Keys::Enter]) {
        if keys == Keys::Enter && !still() {
            let _ = env.tmux.send_keys(&pane.pane_id, Keys::ClearLine, &guard);
            return Err(NotExited::NotWanted);
        }
        match env.tmux.send_keys(&pane.pane_id, keys, &guard) {
            Ok(Sent::Typed) => {}
            Ok(Sent::Refused) => return Err(NotExited::Refused),
            Err(e) => return Err(NotExited::Unsent(e.to_string())),
        }
    }
    let deadline = env.clock.now() + RESTART_EXIT_WAIT_SECS;
    while env.procs.snapshot().procs.contains_key(&pid) {
        if env.clock.now() >= deadline {
            return Err(NotExited::StillThere);
        }
        env.clock.sleep(env.timing.poll_every);
    }
    Ok(())
}

/// One restart, under the ensure lock and before its ordinary run: this machine only, the
/// row there, an idle claude exited with `/exit` and waited for (at most
/// `RESTART_EXIT_WAIT_SECS`), or nothing typed and the refusal as `Err` (said by the
/// caller). A row with no claude running is left to the ensure run to start.
fn restart_before_ensure(env: &Env, host: &str, session: &str) -> Result<Restarted, String> {
    let me = env.self_host.as_deref().unwrap_or_default();
    if host != me {
        return Err(format!(
            "fleet sessions restart: {host} is not this machine ({me}); a session can only be restarted on the machine it runs on: run `claudecat fleet sessions restart . {session}` on {host}"
        ));
    }
    let who = format!("{host}/{session}");
    let (cells, _from_copy) = desired_cells(env).map_err(|_| {
        format!(
            "fleet sessions restart: {who}: the desired sessions cannot be read; nothing is typed"
        )
    })?;
    let cells: Vec<Value> = cells.iter().map(|c| Value::Array(c.clone())).collect();
    let listed = read_cells(&cells, env.allow, &env.home, env.self_host.as_deref());
    let Some(found) = listed
        .iter()
        .find(|l| l.host == host && l.session == session)
    else {
        return Err(format!(
            "fleet sessions restart: {who}: no desired session is recorded; record one with `claudecat fleet sessions set {who} …` first: nothing is done"
        ));
    };
    let Some(row) = found.row() else {
        return Err(format!(
            "fleet sessions restart: {who}: the recorded row is invalid ({}); fix it with `claudecat fleet sessions set …`: nothing is typed",
            printable(found.reason.as_deref().unwrap_or("cannot be read"))
        ));
    };
    if !row.enabled {
        return Err(format!(
            "fleet sessions restart: {who}: the row is disabled, so ensure would not start it again after an exit; enable it with `claudecat fleet sessions set …` (without --disable) first: nothing is typed"
        ));
    }
    let plan = restart_plan(env, &row)
        .map_err(|why| format!("fleet sessions restart: {who}: refused: {why}"))?;
    match plan {
        RestartPlan::EnsureOnly { pane_pid } => {
            (env.say)(&format!(
                "fleet sessions restart: {who}: no claude is running there; ensure will start it"
            ));
            Ok(Restarted {
                host: host.to_owned(),
                session: session.to_owned(),
                old_pid: None,
                pane_pid,
            })
        }
        RestartPlan::Exit { pid, pane, comm } => {
            (env.say)(&format!(
                "fleet sessions restart: {who}: exiting idle claude pid {pid} (`/exit`); ensure will start it again under the row"
            ));
            exit_idle_claude(env, &pane, pid, comm, false, &|| true).map_err(|e| {
                format!(
                    "fleet sessions restart: {who}: {}; ensure is not run",
                    e.said(&pane.pane_id, pid)
                )
            })?;
            Ok(Restarted {
                host: host.to_owned(),
                session: session.to_owned(),
                old_pid: Some(pid),
                pane_pid: Some(pane.pane_pid),
            })
        }
    }
}

/// `--hold` / `--release`: `@claudecat-hold` on a session that exists; nothing else.
fn set_hold(env: &Env, session: &str, on: bool) -> i32 {
    let found = env.tmux.panes().ok().and_then(|panes| {
        panes
            .iter()
            .find(|p| p.session == session)
            .map(|p| p.session_id.clone())
    });
    let Some(id) = found else {
        (env.say)(&format!(
            "fleet ensure: no tmux session `{}` to {}.",
            printable(session),
            if on { "hold" } else { "release" }
        ));
        return 1;
    };
    match env.tmux.set_hold(&id, on) {
        Ok(()) => {
            (env.say)(&format!(
                "fleet ensure: session `{}` is {}.",
                printable(session),
                if on { "held" } else { "released" }
            ));
            0
        }
        Err(e) => {
            (env.say)(&format!(
                "fleet ensure: the hold on `{}` could not be set ({e}).",
                printable(session)
            ));
            1
        }
    }
}

/// The state written down of a row that was started and whose claude the check after ensure
/// found dead: the start was confirmed for a moment, but the claude is gone, so the attempt
/// counts as the failed start it was counted as before the keys (`FAILED`, failures left
/// counted, no entry in the flapping window's starts). The outcome's own state stays `started`
/// — it is what the run's exit goes by, and a failed post-check is exit `6`, not `1`.
fn recorded_state(outcome: &RowOutcome) -> &'static str {
    if outcome.state == STARTED && outcome.died_after_start {
        FAILED
    } else {
        outcome.state
    }
}

/// What one attempt writes down of its rows (4.1 step 7): the state file and the log.
fn record(
    env: &Env,
    state: &mut StateFile,
    listed: &[Listed],
    outcomes: &[RowOutcome],
    identity: &str,
) {
    let say = |line: String| (env.say)(&line);
    let now = env.clock.now();
    state.boot = identity.to_owned();
    for (l, o) in listed.iter().zip(outcomes) {
        let (Some(row), true) = (l.row(), o.state != DISABLED) else {
            continue;
        };
        let key = StateFile::key(&row.session, row.window.as_deref(), &row.updated_at);
        let entry = state.rows.entry(key).or_default();
        entry.attempting = None;
        // tmux's own guard said no: nothing was typed, and the attempt written down is taken back
        if o.attempted && !o.typed {
            entry.failures = entry.failures.saturating_sub(1);
        }
        let state = recorded_state(o);
        entry.last_result = Some(state.to_owned());
        entry.last_at = Some(now);
        // why the last start failed, for the lines that report the two-failure stop: written
        // at a failed start (typed and not confirmed, keys unsent, or confirmed and dead at
        // the check), cleared at a start that succeeded and stayed up. A stop that types
        // nothing writes nothing, and keeps the cause it stops for.
        if o.died_after_start {
            entry.last_start_cause = o.last_start_cause.clone().or_else(|| {
                o.started
                    .map(|pid| format!("claude (pid {pid}) died after it was started"))
            });
        } else if state == STARTED {
            entry.last_start_cause = None;
        } else if o.state == FAILED && o.typed {
            entry.last_start_cause = o.last_start_cause.clone();
        }
        if matches!(
            state,
            FAILED | FLAPPING | ATTENDED | ELSEWHERE | INDETERMINATE | BUSY | UNTRUSTED
        ) && entry.missing_since.is_none()
        {
            entry.missing_since = Some(now);
        }
        match state {
            STARTED => {
                entry.failures = 0;
                entry.started.push(now);
                entry
                    .started
                    .retain(|t| now.saturating_sub(*t) < env.timing.flapping_window);
                entry.missing_since = None;
            }
            // a typed start not confirmed was counted before the keys went
            FAILED => {}
            OK | NO_RC | HELD | INVALID | CLOSED => entry.missing_since = None,
            _ => {}
        }
    }
    for o in outcomes {
        let line = json!({
            "ts": rfc3339_utc(now),
            "boot": env.boot,
            "session": o.session,
            "window": o.window,
            "state": recorded_state(o),
            "detail": o.detail,
            "typed": o.typed,
        });
        if let Err(e) = append_log(&env.paths.log(), &line.to_string()) {
            say(format!(
                "fleet ensure: a line could not be appended to {} ({e}).",
                env.paths.log().display()
            ));
            break;
        }
    }
    state.drop_orphan_boards(listed);
    if let Err(e) = state.save(&env.paths.state()) {
        say(format!(
            "fleet ensure: the state file {} could not be written ({e}).",
            env.paths.state().display()
        ));
    }
}

/// The end of a run that is not a dry one (4.1 steps 4.5–4.6 and 7): the temporary session closed
/// last, the boot marker (the boot ensure has finished, however it went), one push.
fn finish(env: &Env, ran: &Ran) {
    let say = |line: String| (env.say)(&line);
    if ran.temporary {
        if let Err(e) = env.tmux.kill_session(BOOT_SESSION) {
            say(format!(
                "fleet ensure: the temporary session `{BOOT_SESSION}` could not be closed ({e})."
            ));
        }
    }
    if env.boot {
        mark_boot_done(env, &ran.marker);
    }
    if !ran.handled {
        return;
    }
    if let Some(push) = env.push {
        if push() != 0 {
            say("fleet ensure: the push after ensure did not succeed.".to_owned());
        }
    }
    if let Some(keys) = env.keys {
        keys();
    }
}

/// 4.7: each desired session of this host and how it is, from the local copy, one reading of
/// tmux and the state file — each row told next to its desired state of what actually runs on
/// its session's panes — and the claudes that run beyond the desired list. No Turso, no keys.
/// `Err` when it cannot be told: never a zero. `stuck_secs` is the compact-stuck age
/// (`CLAUDECAT_STUCK_COMPACT_MIN`).
#[allow(clippy::too_many_arguments)]
pub fn desired_sessions(
    cache: &Path,
    state: &Path,
    sessions: &Path,
    allow: &Allow,
    home: &str,
    self_host: Option<&str>,
    procs: &dyn ProcTree,
    view: Result<(Vec<Pane>, Vec<Client>), String>,
    now: u64,
    stuck_secs: u64,
) -> Result<(Vec<DesiredSession>, Vec<UndesiredSession>), String> {
    let data_dir = cache.parent().unwrap_or(Path::new(""));
    let cache = read_cache(cache).ok_or_else(|| {
        format!(
            "no local copy of the desired sessions at {} (`claudecat fleet ensure` writes one)",
            cache.display()
        )
    })?;
    let (panes, clients) = view?;
    let snapshot = procs.snapshot();
    let timing = Timing::default();
    let view = View {
        tree: procs,
        panes: &panes,
        clients: &clients,
        procs: &snapshot,
        now,
        attended_window: timing.attended_window,
        home,
    };
    let state = StateFile::read(state).unwrap_or_default();
    let cells: Vec<Value> = cache.rows.iter().map(|c| Value::Array(c.clone())).collect();
    let listed = read_cells(&cells, allow, home, self_host);
    let mine: Vec<&Listed> = listed
        .iter()
        .filter(|l| Some(l.host.as_str()) == self_host)
        .collect();
    let rows = mine
        .iter()
        .map(|l| {
            let name = state_name(procs, &view, &state, l, sessions, data_dir);
            let row = l.row();
            // what actually runs below the row's own panes (`in_row_window`: those of the
            // window it names, else the session's), the same processes `judge` calls the
            // row's: told for a row that can be read — a disabled one too, whose Claude may run
            // there all the same — and never for one that cannot, whose session is not to be
            // known
            let actual = row.as_ref().map(|row| {
                let session: Vec<&Pane> = panes.iter().filter(|p| p.session == l.session).collect();
                let pane_pids: Vec<u32> = in_row_window(row, &session)
                    .iter()
                    .map(|p| p.pane_pid)
                    .collect();
                crate::fleet_actual::actual(procs, &snapshot, home, &pane_pids, now, stuck_secs)
            });
            // the program in front of this row's own window pane only (the active pane of
            // the session's first window where the row names none), classified through the
            // same tree the snapshot came from, fake proc roots included
            let program = row.as_ref().and_then(|_| {
                let window_pids: Vec<u32> = {
                    let mut in_window: Vec<&Pane> = panes
                        .iter()
                        .filter(|p| p.session == l.session)
                        .filter(|p| match l.window.as_deref() {
                            Some(w) => p.window == w,
                            None => true,
                        })
                        .collect();
                    if l.window.is_none() {
                        if let Some(first) = in_window.iter().map(|p| p.window_index).min() {
                            in_window.retain(|p| p.window_index == first);
                        }
                        in_window.sort_by_key(|p| std::cmp::Reverse(p.active));
                    }
                    in_window.iter().map(|p| p.pane_pid).collect()
                };
                crate::fleet_actual::pane_program(procs, &snapshot, &window_pids)
            });
            let question = actual.as_ref().and_then(|told| told.question.clone());
            let (running, pid, pid_start, activity_at, session_id, health, health_unknown, flag) =
                match actual {
                    Some(told) => (
                        Some(told.running),
                        told.pid,
                        told.pid_start,
                        told.activity_at,
                        told.session_id,
                        told.health,
                        told.health_unknown,
                        match (&row, told.running) {
                            (Some(_), false) if name == CLOSED => Some(CLOSED),
                            (Some(row), false) if row.enabled => Some(DESIRED_NOT_RUNNING),
                            (Some(row), true) if !row.enabled => Some(RUNNING_NOT_DESIRED),
                            _ => None,
                        },
                    ),
                    None => (None, None, None, None, None, None, None, None),
                };
            // what the last ensure made of the stopped claude there, while its episode lasts
            let wake = row
                .as_ref()
                .filter(|row| row.enabled && running == Some(true))
                .and_then(|row| {
                    state
                        .rows
                        .get(&StateFile::key(
                            &row.session,
                            row.window.as_deref(),
                            &row.updated_at,
                        ))
                        .and_then(|e| e.wake.label())
                })
                .map(str::to_owned);
            // the variant and model of that same running claude, where they can be told: the
            // `pid` the actual-state reading above picked, so the snapshot says which kind of
            // claude runs there (gateway/Ember router sessions read clearly in `--json`)
            let variant = pid
                .and_then(|p| procs.claude_variant(p))
                .map(|v| v.name().to_owned());
            let model = pid
                .and_then(|p| procs.claude_model(p))
                .map(|m| printable(&m));
            DesiredSession {
                session: l.session.clone(),
                window: l.window.clone(),
                enabled: l.enabled.unwrap_or(true),
                state: name.to_owned(),
                running,
                pid,
                pid_start,
                activity_at,
                session_id,
                health,
                health_unknown,
                question,
                wake,
                flag: flag.map(str::to_owned),
                variant,
                model,
                program,
            }
        })
        .collect();
    // a tmux session a row of this host names — any row, however invalid — is no finding beyond
    // the desired list
    let named: Vec<String> = mine.iter().map(|l| l.session.clone()).collect();
    let undesired =
        crate::fleet_actual::undesired(procs, &snapshot, &panes, &named, home, now, stuck_secs);
    Ok((rows, undesired))
}

fn state_name(
    tree: &dyn ProcTree,
    view: &View,
    state: &StateFile,
    l: &Listed,
    sessions: &Path,
    data_dir: &Path,
) -> &'static str {
    let Some(row) = l.row() else {
        return INVALID;
    };
    if !row.enabled {
        return DISABLED;
    }
    let judged = view.judge(&row);
    let key = StateFile::key(&row.session, row.window.as_deref(), &row.updated_at);
    let last = state.rows.get(&key).and_then(|e| e.last_result.as_deref());
    if !matches!(judged, Judged::ClaudeHere | Judged::CodexHere)
        && on_demand::rests(data_dir, &row, last)
    {
        return CLOSED;
    }
    match judged {
        Judged::Start(_) => {
            let failed = state.rows.get(&key).is_some_and(|e| {
                matches!(e.last_result.as_deref(), Some(FAILED | FLAPPING))
                    || e.attempting.is_some()
            });
            if failed {
                FAILED
            } else {
                "missing"
            }
        }
        Judged::ClaudeHere if remote_control_off(tree, view, &row, sessions).is_some() => NO_RC,
        Judged::ClaudeHere => OK,
        Judged::CodexHere => BUSY,
        Judged::Elsewhere(..) => ELSEWHERE,
        Judged::WrongWindow(..) => ELSEWHERE,
        Judged::Indeterminate(_) => INDETERMINATE,
        Judged::Attended => ATTENDED,
        Judged::Held => HELD,
        Judged::Busy(_) => BUSY,
        Judged::Invalid(_) => INVALID,
    }
}

/// 4.7 for `fleet push`: the report from this machine's copy, with one tmux run within
/// `budget`. `socket` is tmux's socket arguments (`-L x` in tests).
pub fn collect_desired(
    socket: Vec<String>,
    budget: Duration,
) -> Result<(Vec<DesiredSession>, Vec<UndesiredSession>), String> {
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| h.starts_with('/'))
        .ok_or("HOME is not set to an absolute path")?;
    let paths = Paths {
        wsl_boot: None,
        runtime_dir: None,
        runtime_base: PathBuf::new(),
        // SAFETY: `geteuid` has no preconditions.
        uid: unsafe { libc::geteuid() },
        data_dir: crate::data_dir::data_dir(),
        state_dir: state_dir(&home),
        claude_json: PathBuf::from(&home).join(".claude.json"),
        claude_sessions: claude_sessions_dir(
            &home,
            std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
        ),
    };
    if !paths.cache().exists() {
        return Err("this machine has no local copy of its desired sessions (`claudecat fleet ensure` writes one)".to_owned());
    }
    // a bad value is ignored with one line on stderr and the default used: the push never
    // fails for it
    let stuck_secs =
        crate::fleet_actual::stuck_compact_minutes(&|k| std::env::var(k).ok(), &|line| {
            eprintln!("{line}")
        })
        .saturating_mul(60);
    let tmux = RealTmux {
        program: PathBuf::from("tmux"),
        socket,
        scope: &DirectScope,
        child: ChildWatch::new(),
    };
    let child = tmux.child.clone();
    // all of it on a thread of its own, under the one deadline: the reading of tmux, of the
    // processes and of the files. Past it tmux is stopped and nothing is told, rather than late.
    let work = std::thread::spawn(
        move || -> Result<(Vec<DesiredSession>, Vec<UndesiredSession>), String> {
            // SAFETY: `geteuid` has no preconditions.
            let uid = unsafe { libc::geteuid() };
            let allow = load_allow(&allow_path(&home), uid)?;
            let procs = ProcFs {
                root: PathBuf::from("/proc"),
                uid,
            };
            desired_sessions(
                &paths.cache(),
                &paths.state(),
                &paths.claude_sessions,
                &allow,
                &home,
                crate::host::resolve_host().as_deref(),
                &procs,
                tmux.report_view(budget),
                crate::gate::unix_now(),
                stuck_secs,
            )
        },
    );
    within_deadline(work, &child, budget)?
}

#[derive(Default)]
pub struct EnsureArgs {
    pub boot: bool,
    pub dry_run: bool,
    pub include_disabled: bool,
    pub hold: Option<String>,
    pub release: Option<String>,
    pub retry: Option<String>,
    /// `fleet sessions restart <host> <session>`, resolved (`.` already expanded).
    pub restart: Option<(String, String)>,
    /// Tests: a short wait for claude after the keys.
    pub confirm_timeout: Option<Duration>,
    /// Tests: the moment the run is taken to start at.
    pub now: Option<u64>,
    /// Tests: a short wait of `--boot` for a tmux server with a session.
    pub tmux_wait: Option<Duration>,
}

/// What the tests may make the binary do that no real run may: none of it without the gate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seams {
    /// `tmux -L <name>`: a private server of the tests, never the default one.
    pub socket: Option<String>,
    /// Stands in for `/run/user`, so that a temporary directory can be the runtime directory.
    pub runtime_root: Option<PathBuf>,
    pub now: Option<u64>,
    pub confirm_timeout: Option<Duration>,
    pub tmux_wait: Option<Duration>,
    /// Stands in for the `llm4cc` that posts a notice: a program of the tests, so that none
    /// reaches a board.
    pub llm4cc: Option<PathBuf>,
}

impl Seams {
    /// The seams in use, as a person would name them.
    pub fn active(&self) -> Vec<&'static str> {
        let mut all = Vec::new();
        for (on, name) in [
            (self.socket.is_some(), "CLAUDECAT_TMUX_SOCKET_NAME"),
            (self.runtime_root.is_some(), "CLAUDECAT_RUNTIME_ROOT"),
            (self.now.is_some(), "--now"),
            (self.confirm_timeout.is_some(), "--confirm-timeout-secs"),
            (self.llm4cc.is_some(), "CLAUDECAT_LLM4CC"),
            (self.tmux_wait.is_some(), "--tmux-wait-secs"),
        ] {
            if on {
                all.push(name);
            }
        }
        all
    }

    /// `tmux -L <name>`, when a socket is named.
    pub fn socket_args(&self) -> Vec<String> {
        self.socket
            .as_ref()
            .map(|name| vec!["-L".to_owned(), name.clone()])
            .unwrap_or_default()
    }
}

/// The seams of the environment `get` reads and of `args`. They count only behind the gate
/// `CLAUDECAT_TEST_SEAMS=1`, and a socket is a tests' own only by its name: anything else is
/// refused, since it could be the machine's own server.
pub fn seams(get: &dyn Fn(&str) -> Option<String>, args: &EnsureArgs) -> Result<Seams, String> {
    if get("CLAUDECAT_TEST_SEAMS").as_deref() != Some("1") {
        return Ok(Seams::default());
    }
    let mut seams = Seams::default();
    if let Some(name) = get("CLAUDECAT_TMUX_SOCKET_NAME").filter(|name| !name.is_empty()) {
        if !name.starts_with("claudecat-test-") {
            return Err(format!(
                "CLAUDECAT_TMUX_SOCKET_NAME is {name:?}: a test's socket is called `claudecat-test-…` and nothing else, since any other name may be the machine's own server"
            ));
        }
        seams.socket = Some(name);
    }
    seams.runtime_root = get("CLAUDECAT_RUNTIME_ROOT").map(PathBuf::from);
    seams.now = args.now;
    seams.confirm_timeout = args.confirm_timeout;
    seams.tmux_wait = args.tmux_wait;
    seams.llm4cc = get("CLAUDECAT_LLM4CC")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    Ok(seams)
}

/// The seam `fleet push`'s report goes by: a private socket when the tests name one, else none.
pub fn test_socket() -> Vec<String> {
    seams(&|k| std::env::var(k).ok(), &EnsureArgs::default())
        .map(|s| s.socket_args())
        .unwrap_or_default()
}

pub fn ensure_cmd(args: EnsureArgs) -> i32 {
    with_environment(args, run)
}

/// A watch tick may only run a board round. It must never run session
/// creation, recovery, key rotation or boot actions as a side effect.
pub(crate) fn deliver_inbox(row: &SessionRow, receipt: Option<u64>, oldest: u64) -> bool {
    with_environment(EnsureArgs::default(), |env| {
        match inbox_round(env, row, receipt, oldest) {
            Ok(()) => 0,
            Err(why) => {
                eprintln!("fleet inbox watch: {why}");
                1
            }
        }
    }) == 0
}

fn inbox_round(
    env: &Env,
    expected: &SessionRow,
    receipt: Option<u64>,
    oldest: u64,
) -> Result<(), String> {
    if env.os != "linux"
        || env.self_host.as_ref() != Some(&expected.host)
        || !expected.enabled
        || expected.wake_on.is_none()
    {
        return Err("delivery requires an enabled local Linux wake_on registration".into());
    }
    prepare_runtime(&env.paths, true)?;
    let runtime = env
        .paths
        .runtime_dir
        .as_ref()
        .ok_or("runtime unavailable")?;
    // Never initialize a second runtime or overwrite unreadable state.
    let _lock = take_lock_that_is(&runtime.join("claudecat").join(LOCK_FILE))
        .map_err(|_| "run fleet ensure first")?
        .ok_or("patrol in progress")?;
    let (boot, _) = env.paths.identity(runtime).map_err(|_| "unknown boot")?;
    let path = env.paths.state();
    let mut state = StateFile::read(&path)
        .filter(|s| s.boot == boot)
        .ok_or("no ensure state for this boot")?;
    let cells = (env.rows)()
        .map_err(|_| "registration unavailable")?
        .into_iter()
        .map(Value::Array)
        .collect::<Vec<_>>();
    let listed = read_cells(&cells, env.allow, &env.home, env.self_host.as_deref());
    if !listed.iter().any(|r| r.row().as_ref() == Some(expected)) {
        return Err("registration changed".into());
    }
    // A round that typed nothing may have set the board's cursor: it is kept too.
    let round = crate::fleet_wake::watch_round(env, &mut state, expected, receipt, oldest);
    state
        .save(&path)
        .map_err(|_| "cannot persist board state")?;
    round
}

/// The paths of the live machine, or of the tests' seams.
fn live_paths(home: &str, uid: u32, seams: &Seams, booted: bool) -> Result<Paths, String> {
    let mut paths = Paths {
        runtime_base: seams
            .runtime_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("/run/user")),
        uid,
        wsl_boot: None,
        runtime_dir: std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute()),
        data_dir: crate::data_dir::data_dir(),
        state_dir: state_dir(home),
        claude_json: PathBuf::from(home).join(".claude.json"),
        claude_sessions: claude_sessions_dir(
            home,
            std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
        ),
    };
    // One lock for wake-timer, SSH patrol and the interactive shell, even
    // when their XDG_RUNTIME_DIR values differ. Do not export a fake XDG.
    if !booted
        && seams.runtime_root.is_none()
        && cfg!(target_os = "linux")
        && crate::fleet_wsl::is_wsl_this_machine()
        && fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|s| s.to_ascii_lowercase().contains("microsoft"))
    {
        let Some(boot) = crate::fleet_wsl::distro_boot() else {
            return Err("cannot identify this WSL boot".into());
        };
        paths.use_wsl_runtime("/dev/shm".into(), boot);
    }
    Ok(paths)
}

/// What this boot's state file keeps of the board of `session`, read only and without the lock:
/// `Err` where that cannot be told, `Ok(None)` where `fleet ensure` has not run in this boot, and
/// within it `None` where it has not seen a board for the session yet.
pub(crate) fn kept_board(
    session: &str,
) -> Result<Option<Option<crate::fleet_wake::BoardState>>, String> {
    let home = crate::fleet_cmd::home()?;
    let seams = seams(&|k| std::env::var(k).ok(), &EnsureArgs::default())?;
    let booted = SystemdHost::new("systemctl".into(), PathBuf::from("/run")).present();
    // SAFETY: `geteuid` has no preconditions.
    let paths = live_paths(&home, unsafe { libc::geteuid() }, &seams, booted)?;
    // not XDG_RUNTIME_DIR, which an ssh command may lack: ensure runs with no other than this
    let (boot, _) = paths
        .identity(&paths.expected_runtime())
        .map_err(|_| "unknown boot")?;
    if !paths.state().exists() {
        return Ok(None);
    }
    let mut state = StateFile::read(&paths.state()).ok_or("unreadable ensure state")?;
    Ok((state.boot == boot).then(|| state.boards.remove(session)))
}

pub(crate) fn with_environment(args: EnsureArgs, action: impl FnOnce(&Env) -> i32) -> i32 {
    let fail = |line: String| {
        eprintln!("{line}");
        1
    };
    let Some(home) = std::env::var("HOME").ok().filter(|h| h.starts_with('/')) else {
        return fail("fleet ensure: HOME is not set to an absolute path.".to_owned());
    };
    // SAFETY: `geteuid` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let allow = match load_allow(&allow_path(&home), uid) {
        Ok(allow) => allow,
        Err(e) => return fail(format!("fleet ensure: {e}")),
    };
    let Some(host) = crate::host::resolve_host() else {
        return fail("fleet ensure: this machine's host name cannot be determined.".to_owned());
    };
    // the seams of the tests, none without their gate; a socket of any other name is refused
    let seams = match seams(&|k| std::env::var(k).ok(), &args) {
        Ok(seams) => seams,
        Err(e) => return fail(format!("fleet ensure: {e}.")),
    };
    if !seams.active().is_empty() {
        eprintln!(
            "fleet ensure: the seams of the tests are in use ({}): CLAUDECAT_TEST_SEAMS is set, as no real run has it",
            seams.active().join(", ")
        );
    }
    let mut timing = Timing::default();
    if let Some(t) = seams.confirm_timeout {
        timing.confirm_timeout = t.max(Duration::from_secs(1));
    }
    if let Some(t) = seams.tmux_wait {
        timing.tmux_wait = t;
    }
    let systemd = SystemdHost::new("systemctl".into(), PathBuf::from("/run"));
    let booted = systemd.present();
    let scope = scope_runner(booted, PathBuf::from("systemd-run"));
    let paths = match live_paths(&home, uid, &seams, booted) {
        Ok(paths) => paths,
        Err(e) => return fail(format!("fleet ensure: {e}")),
    };
    let store = || -> Result<Store<UreqHttp>, String> {
        Ok(Store {
            config: resolve_config(&|k| std::env::var(k).ok())?,
            http: &UreqHttp,
            timeout: Duration::from_secs(crate::fleet_cmd::DEFAULT_TIMEOUT_SECS),
        })
    };
    let rows = || -> Result<Vec<Vec<Value>>, String> { store()?.session_cells(&host) };
    let patrol_notify = || -> Result<Option<String>, String> {
        store()?.setting(crate::fleet_settings::PATROL_NOTIFY)
    };
    let (procs, clock) = (
        ProcFs {
            root: PathBuf::from("/proc"),
            uid,
        },
        SystemClock::starting_at(seams.now),
    );
    let tmux = RealTmux {
        program: PathBuf::from("tmux"),
        socket: seams.socket_args(),
        scope: scope.as_ref(),
        child: ChildWatch::new(),
    };
    let board = crate::fleet_wake::Llm4cc {
        program: seams
            .llm4cc
            .clone()
            .unwrap_or_else(|| PathBuf::from(crate::fleet_wake::LLM4CC)),
        search: vec![
            PathBuf::from(&home).join(".local/bin"),
            PathBuf::from(&home).join(".cargo/bin"),
        ],
    };
    let env = Env {
        os: std::env::consts::OS,
        boot: args.boot,
        dry_run: args.dry_run,
        include_disabled: args.include_disabled,
        hold: args.hold,
        release: args.release,
        retry: args.retry,
        restart: args.restart.clone(),
        paths,
        home,
        allow: &allow,
        self_host: Some(host.clone()),
        procs: &procs,
        tmux: &tmux,
        systemd: &systemd,
        clock: &clock,
        timing,
        rows: &rows,
        patrol_notify: &patrol_notify,
        wsl_boot: &crate::fleet_wsl::boot_facts,
        push: Some(&|| crate::fleet_cmd::push(crate::fleet_cmd::DEFAULT_TIMEOUT_SECS)),
        keys: Some(&crate::fleet_keys::after_ensure),
        say: &|line| println!("{line}"),
        wake: crate::fleet_wake::WakeConfig::from_env(&|k| std::env::var(k).ok(), &|line| {
            eprintln!("{line}")
        }),
        board: &board,
        dispatch_delivery: &|d| crate::fleet_dispatch::record(&store()?, d),
        reminders: &crate::fleet_wake::remind::read_cort,
        squads: &|| Ok(store()?.squad_rows()?.0),
        // read once per ensure run, not per row
        supervisor: crate::fleet_afk::read_at(clock.now()),
    };
    action(&env)
}

/// `fleet sessions restart <host> <session>`: an ordinary ensure run on this machine that
/// first exits the row's idle claude (`/exit`), so the run starts it under the row as it
/// stands now. `host` is resolved (`.` already expanded by the caller).
pub fn restart_cmd(host: String, session: String) -> i32 {
    ensure_cmd(EnsureArgs {
        restart: Some((host, session)),
        ..EnsureArgs::default()
    })
}

#[cfg(test)]
// `fleet ensure` acts on Linux only: a Mac is left to the system at the first step of `run`
// (#5983), so every test that drives a run is Linux-only (`#[cfg(target_os = "linux")]`), and on
// another system part of the world below is never used.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod tests {
    use super::*;
    use crate::fleet_proc::Proc;
    use crate::fleet_sessions::{pane_command, read_cells, SessionRow, Shell};
    use crate::fleet_tmux::Keys;
    use serde_json::json;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::rc::Rc;

    fn text(s: &str) -> Value {
        json!({"type": "text", "value": s})
    }

    /// `me`'s row `session` in `dir`, as Turso sends it: continue, `claude`, no flag, enabled.
    fn cells(session: &str, dir: &str) -> Vec<Value> {
        vec![
            text("me"),
            text(session),
            json!({"type": "null"}),
            text(dir),
            text("A name"),
            text("continue"),
            text("claude"),
            text("[]"),
            json!({"type": "integer", "value": "1"}),
            text("2026-11-29T00:00:00Z"),
        ]
    }

    fn with(mut row: Vec<Value>, i: usize, v: Value) -> Vec<Value> {
        row[i] = v;
        row
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// `session[/window]: state` for each row ensure reported, in its order.
    fn states(said: &[String]) -> Vec<(String, String)> {
        said.iter()
            .filter(|l| !l.starts_with("fleet ensure"))
            .filter_map(|l| {
                let (who, rest) = l.split_once(": ")?;
                Some((who.to_owned(), rest.split(' ').next()?.to_owned()))
            })
            .collect()
    }

    fn state<'a>(said: &'a [String], who: &str) -> &'a str {
        said.iter()
            .filter(|l| !l.starts_with("fleet ensure"))
            .find_map(|l| {
                let (s, rest) = l.split_once(": ")?;
                (s == who).then(|| rest.split(' ').next().unwrap())
            })
            .unwrap_or_else(|| panic!("{who} was not reported: {said:?}"))
    }

    /// A change run into the world of a test once a press or a reading of its number was taken.
    type Change = Box<dyn Fn(&W)>;
    type Changes = Vec<(usize, Change)>;

    /// tmux and the processes as one world: what one does, the other shows.
    struct W {
        inbox: RefCell<Option<String>>,
        /// The inbox inventory is of the panes and processes as they are, not `inbox`.
        inbox_live: Cell<bool>,
        panes: RefCell<Vec<Pane>>,
        clients: RefCell<Vec<Client>>,
        procs: RefCell<ProcSnapshot>,
        /// What each `send` makes start under the pane it typed into: `claude`, in that directory,
        /// unless `never_spawns` is set.
        spawns: RefCell<Vec<Option<String>>>,
        never_spawns: Cell<bool>,
        sent: RefCell<Vec<(String, String)>>,
        calls: RefCell<Vec<String>>,
        next: Cell<u32>,
        server: Cell<bool>,
        start_fails: Cell<bool>,
        default_socket: Cell<bool>,
        /// What later `clients()` calls, and later snapshots, answer; the last one stays.
        later_clients: RefCell<Vec<Vec<Client>>>,
        later_procs: RefCell<Vec<ProcSnapshot>>,
        /// What the shell of a session the fake starts has in front of it, and for how many
        /// readings of the tree: a login shell still running what it runs on start.
        starting: RefCell<Option<(String, usize)>>,
        front: RefCell<Option<(u32, u32, usize)>>,
        /// Readings of the tree, from the pane's making, that show its shell idle before what
        /// `starting` says it runs is in front of it: between two of the things it runs on start.
        idle_first: Cell<usize>,
        /// The next `send` is refused with the world as it is: tmux's own guard saw something
        /// for that instant only.
        refuse_once: Cell<bool>,
        /// What the next `send` answers: `attended`, `busy` (the world changes at that instant
        /// and tmux's own guard says no), or nothing.
        refuse: Cell<&'static str>,
        guards: RefCell<Vec<(String, u32, u64, String)>>,
        /// What the state file says of a row as the keys go: (failures, attempting).
        at_send: RefCell<Vec<(u32, Option<u64>)>>,
        state_path: RefCell<Option<PathBuf>>,
        /// The run stops where the keys go: a crash after the attempt was written down.
        crash: Cell<bool>,
        /// For each reading of the tree, whether an attempt was on disk as it was read.
        readings: RefCell<Vec<bool>>,
        /// The input box of Claude Code the fake models, one entry per line: `send` pushes
        /// a line, a literal press types onto the last line (separate presses join on one line);
        /// `C-u` clears the text of the last line, and on an empty last line removes that line (as measured on a
        /// real Claude Code, so `n` lines take `2n - 1` presses); an Enter that is a press
        /// of its own submits it. `esc to interrupt` is in the screen's footer once it was.
        input: RefCell<Vec<String>>,
        working: Cell<bool>,
        /// The screen is a codex's (`›` box, Working line above it) instead of Claude
        /// Code's; `codex_working_left` counts the captures the Working line still shows
        /// for before the fake goes idle again (an Enter that works sets it to 2).
        codex_screen: Cell<bool>,
        codex_working_left: Cell<i64>,
        /// The presses of `send_keys`, in order: `C-u`, `type <text>`, `Enter`.
        keys: RefCell<Vec<String>>,
        /// The Enter of a press does nothing (Claude never takes it).
        swallow_enter: Cell<bool>,
        /// An Enter does not empty the box but `esc to interrupt` shows.
        enter_works_on_screen: Cell<bool>,
        /// The screen is this, whatever the box holds.
        screen: RefCell<Option<String>>,
        /// The press with this number (from 0) is refused by the guard.
        refuse_press: Cell<Option<usize>>,
        /// Every capture from this number on (from 0) fails; `captures` counts them.
        capture_fails_from: Cell<Option<usize>>,
        captures: Cell<usize>,
        /// Run once the press with this number (from 0) was taken: the world changes between
        /// two presses.
        after_press: RefCell<Changes>,
        /// Run once the reading with this number (from 0) is taken, before its screen is drawn:
        /// the world changes between two readings.
        at_capture: RefCell<Changes>,
        /// Run at every reading of the tree, before it is shown: the world changes at a moment
        /// the closure picks by what it sees (the state file, say).
        at_snapshot: RefCell<Option<Change>>,
        /// This many `panes()` from now answer as a server with no session yet does: nothing.
        hidden: Cell<usize>,
        /// Every `panes()` shows one more pane under an id of its own: a restore that goes on.
        churn: Cell<bool>,
        /// The `--remote-control` name on the command line of a claude, by pid.
        rc_names: RefCell<BTreeMap<u32, String>>,
        /// The login variant of a claude, by pid; absent is `None` (environment unreadable).
        variants: RefCell<BTreeMap<u32, ClaudeVariant>>,
        /// The model of a claude, by pid; absent is `None` (cannot be told).
        models: RefCell<BTreeMap<u32, String>>,
        /// The executable path and command line of a process, by pid.
        hints: RefCell<BTreeMap<u32, String>>,
    }

    impl W {
        fn new() -> W {
            W {
                inbox: RefCell::new(None),
                inbox_live: Cell::new(false),
                panes: RefCell::new(Vec::new()),
                clients: RefCell::new(Vec::new()),
                procs: RefCell::new(ProcSnapshot::default()),
                spawns: RefCell::new(Vec::new()),
                never_spawns: Cell::new(false),
                sent: RefCell::new(Vec::new()),
                calls: RefCell::new(Vec::new()),
                next: Cell::new(0),
                server: Cell::new(false),
                start_fails: Cell::new(false),
                default_socket: Cell::new(false),
                later_clients: RefCell::new(Vec::new()),
                later_procs: RefCell::new(Vec::new()),
                starting: RefCell::new(None),
                front: RefCell::new(None),
                idle_first: Cell::new(0),
                refuse_once: Cell::new(false),
                refuse: Cell::new(""),
                guards: RefCell::new(Vec::new()),
                at_send: RefCell::new(Vec::new()),
                state_path: RefCell::new(None),
                crash: Cell::new(false),
                readings: RefCell::new(Vec::new()),
                input: RefCell::new(Vec::new()),
                working: Cell::new(false),
                codex_screen: Cell::new(false),
                codex_working_left: Cell::new(0),
                keys: RefCell::new(Vec::new()),
                swallow_enter: Cell::new(false),
                enter_works_on_screen: Cell::new(false),
                screen: RefCell::new(None),
                refuse_press: Cell::new(None),
                capture_fails_from: Cell::new(None),
                captures: Cell::new(0),
                after_press: RefCell::new(Vec::new()),
                at_capture: RefCell::new(Vec::new()),
                at_snapshot: RefCell::new(None),
                hidden: Cell::new(0),
                churn: Cell::new(false),
                rc_names: RefCell::new(BTreeMap::new()),
                variants: RefCell::new(BTreeMap::new()),
                models: RefCell::new(BTreeMap::new()),
                hints: RefCell::new(BTreeMap::new()),
            }
        }

        /// The screen of Claude Code as `capture-pane -p -e` gives it: the rules of the box, a
        /// `❯` first line, an indent for the others; the grey placeholder (dim, its first
        /// character under the cursor in inverse) where the box is empty; below the bottom rule
        /// the footer, which says `esc to interrupt` while Claude works.
        fn screen_text(&self) -> String {
            if let Some(s) = self.screen.borrow().as_ref() {
                return s.clone();
            }
            if self.codex_screen.get() {
                return self.codex_screen_text();
            }
            let rule = "\u{2500}".repeat(40);
            // the top rule carries the session's name in grey, its colour reset at the start of
            // the next line, as Claude Code draws it
            let top = format!("{rule} catgpu \u{2500}\u{2500}");
            let mut out = String::from("\u{273b} Worked for 4s\n");
            out.push_str(&format!("\n\u{1b}[38;5;244m{top}\n"));
            let input = self.input.borrow();
            if input.is_empty() {
                out.push_str(
                    "\u{1b}[39m\u{276f}\u{a0}\u{1b}[7mT\u{1b}[0m\u{1b}[2mry \"fix lint errors\"\u{1b}[0m\n",
                );
            }
            for (i, line) in input.iter().enumerate() {
                out.push_str(if i == 0 {
                    "\u{1b}[39m\u{276f}\u{a0}"
                } else {
                    "  "
                });
                out.push_str(line);
                out.push('\n');
            }
            // the footer just below the bottom rule is where a working Claude says it works
            let footer = if self.working.get() {
                "  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} esc to interrupt \u{b7} \u{2026}\n"
            } else {
                "  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n"
            };
            out.push_str(&format!("{rule}\n{footer}"));
            out
        }

        /// A codex pane's screen as `capture-pane -p -e` gives it (spike, codex-cli
        /// 0.177.4): the Working line above the top rule while it works, then the `›`
        /// box between rules, the dim placeholder where the box is empty.
        fn codex_screen_text(&self) -> String {
            let working = if self.working.get() && self.codex_working_left.get() > 0 {
                self.codex_working_left
                    .set(self.codex_working_left.get() - 1);
                true
            } else {
                self.working.set(false);
                false
            };
            let rule = "\u{2500}".repeat(40);
            let mut out = String::from("\u{203a} an older prompt\n\n");
            if working {
                out.push_str("\u{2022} Working (1s \u{2022} esc to interrupt)\n");
            }
            out.push_str(&format!("{rule}\n"));
            let input = self.input.borrow();
            if input.is_empty() {
                out.push_str("\u{203a} \u{1b}[2mAsk Codex to do anything\u{1b}[0m\n");
            }
            for (i, line) in input.iter().enumerate() {
                out.push_str(if i == 0 { "\u{203a} " } else { "  " });
                out.push_str(line);
                out.push('\n');
            }
            out.push_str(&format!("{rule}\n  ? for shortcuts\n"));
            out
        }

        fn keys(&self) -> Vec<String> {
            self.keys.borrow().clone()
        }

        fn id(&self) -> u32 {
            self.next.set(self.next.get() + 1);
            self.next.get()
        }

        fn proc(
            &self,
            pid: u32,
            ppid: u32,
            comm: &str,
            pgid: u32,
            tpgid: u32,
            cwd: Option<String>,
        ) {
            let mut s = self.procs.borrow_mut();
            s.ppids.insert(pid, ppid);
            s.procs.insert(
                pid,
                Proc {
                    comm: comm.to_owned(),
                    pgid,
                    tpgid: Some(tpgid),
                    cwd,
                    default_socket_tmux: false,
                    start: None,
                },
            );
        }

        /// A pane whose process is `shell` (in `dir`), in `session`'s window `window`: the
        /// session is made when it is not there yet.
        fn pane(&self, session: &str, window: &str, shell: &str, dir: Option<&str>) -> u32 {
            let n = self.id();
            let pid = 1000 + n;
            let session_id = self
                .panes
                .borrow()
                .iter()
                .find(|p| p.session == session)
                .map(|p| p.session_id.clone())
                .unwrap_or_else(|| format!("${n}"));
            self.proc(pid, 1, shell, pid, pid, dir.map(str::to_owned));
            self.panes.borrow_mut().push(Pane {
                session: session.to_owned(),
                session_id,
                window_id: format!("@{n}"),
                pane_id: format!("%{n}"),
                pane_pid: pid,
                in_mode: false,
                dead: false,
                attached: 0,
                held: false,
                window_index: n,
                active: true,
                window: window.to_owned(),
            });
            pid
        }

        fn flag(&self, session: &str, set: impl Fn(&mut Pane)) {
            for p in self
                .panes
                .borrow_mut()
                .iter_mut()
                .filter(|p| p.session == session)
            {
                set(p);
            }
        }

        /// tmux's inbox inventory of `session` as its panes and processes are now.
        fn inventory(&self, session: &str) -> String {
            let procs = self.procs.borrow();
            let lines: Vec<String> = self
                .panes
                .borrow()
                .iter()
                .filter(|p| p.session == session)
                .filter_map(|p| {
                    let pid = procs.foreground_pid(p.pane_pid)?;
                    Some(format!(
                        "4242|10|{session}|{}|{}|{}|{}|0|{}|{}|{}",
                        p.session_id,
                        p.window_id,
                        p.pane_id,
                        p.pane_pid,
                        procs.comm(pid)?,
                        procs.procs[&pid].cwd.as_deref()?,
                        p.window
                    ))
                })
                .collect();
            lines.join("\n")
        }

        /// A program in the foreground of `parent`'s terminal, below it.
        fn prog(&self, parent: u32, comm: &str, cwd: Option<&str>) -> u32 {
            let pid = 1000 + self.id();
            self.proc(pid, parent, comm, pid, pid, cwd.map(str::to_owned));
            self.procs
                .borrow_mut()
                .procs
                .get_mut(&parent)
                .unwrap()
                .tpgid = Some(pid);
            pid
        }

        /// `claude` under no pane at all.
        fn claude_elsewhere(&self, cwd: &str) -> u32 {
            let pid = 1000 + self.id();
            self.proc(pid, 1, "claude", pid, pid, Some(cwd.to_owned()));
            pid
        }

        fn client(&self, session: &str, activity: u64) {
            self.clients.borrow_mut().push(Client {
                session: session.to_owned(),
                activity,
                window_id: None,
            });
        }

        /// A client that is shown window `window_id`.
        fn client_at(&self, session: &str, window_id: &str, activity: u64) {
            self.clients.borrow_mut().push(Client {
                session: session.to_owned(),
                activity,
                window_id: Some(window_id.to_owned()),
            });
        }

        /// The process is gone; its parent's shell is in front again.
        fn kill(&self, pid: u32) {
            let mut s = self.procs.borrow_mut();
            if let Some(parent) = s.ppids.get(&pid).copied() {
                if let Some(shell) = s.procs.get_mut(&parent) {
                    shell.tpgid = Some(shell.pgid);
                }
            }
            s.procs.remove(&pid);
            s.ppids.remove(&pid);
        }

        fn claude_pids(&self) -> Vec<u32> {
            self.procs
                .borrow()
                .claudes()
                .into_iter()
                .map(|(pid, _)| pid)
                .collect()
        }

        fn sent(&self) -> Vec<(String, String)> {
            self.sent.borrow().clone()
        }

        fn pane_pid(&self, pane_id: &str) -> u32 {
            self.panes
                .borrow()
                .iter()
                .find(|p| p.pane_id == pane_id)
                .map(|p| p.pane_pid)
                .unwrap()
        }

        /// One more pane in the window of `template`: the active one from now on.
        fn pane_in(&self, template: &Pane, pane_id: &str) -> u32 {
            let pid = 1000 + self.id();
            self.proc(pid, 1, "zsh", pid, pid, None);
            self.panes
                .borrow_mut()
                .iter_mut()
                .filter(|p| p.window_id == template.window_id)
                .for_each(|p| p.active = false);
            self.panes.borrow_mut().push(Pane {
                pane_id: pane_id.to_owned(),
                pane_pid: pid,
                active: true,
                ..template.clone()
            });
            pid
        }

        fn guards(&self) -> Vec<(String, u32, u64, String)> {
            self.guards.borrow().clone()
        }

        fn at_send(&self) -> Vec<(u32, Option<u64>)> {
            self.at_send.borrow().clone()
        }

        fn readings(&self) -> Vec<bool> {
            self.readings.borrow().clone()
        }

        /// A job the pane's shell started without job control: in the shell's own process
        /// group, behind a prompt that looks idle.
        fn job(&self, shell: u32, comm: &str) -> u32 {
            let pid = 1000 + self.id();
            let pgid = self.procs.borrow().procs[&shell].pgid;
            self.proc(pid, shell, comm, pgid, pgid, None);
            pid
        }

        /// A claude of this uid under no pane, in a directory that cannot be read.
        fn claude_unreadable(&self) -> u32 {
            let pid = 1000 + self.id();
            self.proc(pid, 1, "claude", pid, pid, None);
            pid
        }

        /// Whether an attempt is written down in the state file.
        fn attempt_written(&self) -> bool {
            self.state_path
                .borrow()
                .as_ref()
                .and_then(|path| StateFile::read(path))
                .is_some_and(|s| s.rows.values().any(|e| e.attempting.is_some()))
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    struct FakeTmux(Rc<W>);

    impl Tmux for FakeTmux {
        fn inbox_inventory(&self, session: &str) -> Result<Option<String>, String> {
            if self.0.inbox_live.get() {
                return Ok(Some(self.0.inventory(session)));
            }
            Ok(self.0.inbox.borrow().clone())
        }

        fn is_default_socket(&self) -> bool {
            self.0.default_socket.get()
        }

        fn server_pid(&self) -> Result<Option<u32>, String> {
            self.0.calls.borrow_mut().push("server".to_owned());
            Ok(self.0.server.get().then_some(4242))
        }

        fn panes(&self) -> Result<Vec<Pane>, String> {
            self.0.calls.borrow_mut().push("panes".to_owned());
            if self.0.hidden.get() > 0 {
                self.0.hidden.set(self.0.hidden.get() - 1);
                return Ok(Vec::new());
            }
            let mut panes = self.0.panes.borrow().clone();
            if self.0.churn.get() {
                if let Some(first) = panes.first().cloned() {
                    panes.push(Pane {
                        session: "restoring".to_owned(),
                        pane_id: format!("%{}", 9000 + self.0.id()),
                        pane_pid: 1,
                        ..first
                    });
                }
            }
            Ok(panes)
        }

        fn clients(&self) -> Result<Vec<Client>, String> {
            self.0.calls.borrow_mut().push("clients".to_owned());
            let mut later = self.0.later_clients.borrow_mut();
            if later.len() > 1 {
                Ok(later.remove(0))
            } else {
                Ok(later
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.0.clients.borrow().clone()))
            }
        }

        fn start_session(&self, session: &str, dir: &str) -> Result<(), String> {
            self.0
                .calls
                .borrow_mut()
                .push(format!("start-session {session}"));
            if self.0.start_fails.get() {
                return Err("systemd-run: Failed to start scope: …".to_owned());
            }
            self.0.server.set(true);
            let pid = self.0.pane(session, "0", "bash", Some(dir));
            if let Some((comm, readings)) = self.0.starting.borrow_mut().take() {
                let program = self.0.prog(pid, &comm, None);
                let idle_first = self.0.idle_first.get();
                *self.0.front.borrow_mut() =
                    Some((pid, program, readings.saturating_add(idle_first)));
            }
            Ok(())
        }

        fn new_window(&self, session_id: &str, window: &str, dir: &str) -> Result<(), String> {
            self.0
                .calls
                .borrow_mut()
                .push(format!("new-window {session_id} {window}"));
            let session = self
                .0
                .panes
                .borrow()
                .iter()
                .find(|p| p.session_id == session_id)
                .map(|p| p.session.clone())
                .unwrap_or_default();
            self.0.pane(&session, window, "bash", Some(dir));
            Ok(())
        }

        fn rename_window(&self, window_id: &str, window: &str) -> Result<(), String> {
            self.0
                .calls
                .borrow_mut()
                .push(format!("rename-window {window_id} {window}"));
            for p in self
                .0
                .panes
                .borrow_mut()
                .iter_mut()
                .filter(|p| p.window_id == window_id)
            {
                p.window = window.to_owned();
            }
            Ok(())
        }

        fn send(&self, pane_id: &str, line: &str, guard: &Guard) -> Result<Sent, String> {
            self.0.calls.borrow_mut().push(format!("send {pane_id}"));
            self.0.guards.borrow_mut().push((
                pane_id.to_owned(),
                guard.pane_pid,
                guard.idle_since,
                guard.comm.clone(),
            ));
            let at_send = self
                .0
                .state_path
                .borrow()
                .as_ref()
                .and_then(|path| StateFile::read(path))
                .and_then(|s| s.rows.values().next().map(|e| (e.failures, e.attempting)));
            self.0
                .at_send
                .borrow_mut()
                .push(at_send.unwrap_or((0, None)));
            if self.0.crash.get() {
                panic!("a run that stopped between the attempt and its end");
            }
            if self.0.refuse_once.replace(false) {
                return Ok(Sent::Refused);
            }
            match self.0.refuse.get() {
                // a client attaches, or the pane goes into copy-mode, at the very instant of the keys
                "attended" => {
                    let session = self
                        .0
                        .panes
                        .borrow()
                        .iter()
                        .find(|p| p.pane_id == pane_id)
                        .map(|p| p.session.clone())
                        .unwrap_or_default();
                    self.0.client(&session, crate::gate::unix_now());
                    return Ok(Sent::Refused);
                }
                "busy" => {
                    self.0
                        .panes
                        .borrow_mut()
                        .iter_mut()
                        .filter(|p| p.pane_id == pane_id)
                        .for_each(|p| p.in_mode = true);
                    return Ok(Sent::Refused);
                }
                _ => {}
            }
            self.0
                .sent
                .borrow_mut()
                .push((pane_id.to_owned(), line.to_owned()));
            // text and Enter in one burst are a paste to Claude Code: the Enter is swallowed and
            // the line stays in the input box, unsent
            self.0.input.borrow_mut().push(line.to_owned());
            let pid = self
                .0
                .panes
                .borrow()
                .iter()
                .find(|p| p.pane_id == pane_id)
                .map(|p| p.pane_pid)
                .unwrap_or(1);
            if !self.0.never_spawns.get() {
                // where the pane's shell is, as the line says; a pane made without a directory
                // gets one of its own. Its cwd can always be read: a claude whose cannot be is
                // `W::claude_unreadable`, and stops every other row of the host
                let cwd = self.0.spawns.borrow_mut().pop().flatten().or_else(|| {
                    self.0
                        .procs
                        .borrow()
                        .procs
                        .get(&pid)
                        .and_then(|p| p.cwd.clone())
                        .or_else(|| Some(format!("/nowhere/{pane_id}")))
                });
                self.0.prog(pid, "claude", cwd.as_deref());
            }
            Ok(Sent::Typed)
        }

        fn send_keys(&self, pane_id: &str, keys: Keys, guard: &Guard) -> Result<Sent, String> {
            self.0
                .calls
                .borrow_mut()
                .push(format!("send-keys {pane_id}"));
            self.0.guards.borrow_mut().push((
                pane_id.to_owned(),
                guard.pane_pid,
                guard.idle_since,
                guard.comm.clone(),
            ));
            let number = self.0.keys.borrow().len();
            if self.0.crash.get() {
                panic!("a run that stopped between a wake's save and its keys");
            }
            if self.0.refuse_once.replace(false) || self.0.refuse_press.get() == Some(number) {
                return Ok(Sent::Refused);
            }
            let name = match keys {
                Keys::ClearLine => {
                    let mut input = self.0.input.borrow_mut();
                    match input.last_mut() {
                        Some(last) if !last.trim().is_empty() => last.clear(),
                        Some(_) => {
                            input.pop();
                        }
                        None => {}
                    }
                    "C-u".to_owned()
                }
                Keys::Literal(text) => {
                    self.0
                        .sent
                        .borrow_mut()
                        .push((pane_id.to_owned(), text.to_owned()));
                    let mut input = self.0.input.borrow_mut();
                    match input.last_mut() {
                        Some(last) => last.push_str(text),
                        None => input.push(text.to_owned()),
                    }
                    format!("type {text}")
                }
                Keys::Enter => {
                    if self.0.enter_works_on_screen.get() {
                        self.0.working.set(true);
                        self.0.codex_working_left.set(2);
                        // a codex empties its box as it takes the submit in (spike); a
                        // claude's fake box is left as it was, working footer or not
                        if self.0.codex_screen.get() {
                            self.0.input.borrow_mut().clear();
                        }
                    } else if !self.0.swallow_enter.get() {
                        self.0.input.borrow_mut().clear();
                    }
                    "Enter".to_owned()
                }
            };
            self.0.keys.borrow_mut().push(name);
            for (n, change) in self.0.after_press.borrow().iter() {
                if *n == number {
                    change(&self.0);
                }
            }
            Ok(Sent::Typed)
        }

        fn capture(&self, _pane_id: &str) -> Result<String, String> {
            self.0.calls.borrow_mut().push("capture".to_owned());
            let n = self.0.captures.replace(self.0.captures.get() + 1);
            if self
                .0
                .capture_fails_from
                .get()
                .is_some_and(|from| n >= from)
            {
                return Err("capture-pane failed".to_owned());
            }
            for (i, change) in self.0.at_capture.borrow().iter() {
                if *i == n {
                    change(&self.0);
                }
            }
            Ok(self.0.screen_text())
        }

        fn set_hold(&self, session_id: &str, on: bool) -> Result<(), String> {
            self.0.calls.borrow_mut().push(format!(
                "hold {} {session_id}",
                if on { "on" } else { "off" }
            ));
            for p in self
                .0
                .panes
                .borrow_mut()
                .iter_mut()
                .filter(|p| p.session_id == session_id)
            {
                p.held = on;
            }
            Ok(())
        }

        fn kill_session(&self, session: &str) -> Result<(), String> {
            self.0
                .calls
                .borrow_mut()
                .push(format!("kill-session {session}"));
            self.0.panes.borrow_mut().retain(|p| p.session != session);
            Ok(())
        }
    }

    struct FakeProc(Rc<W>);

    impl ProcTree for FakeProc {
        fn snapshot(&self) -> ProcSnapshot {
            if let Some(change) = self.0.at_snapshot.borrow().as_ref() {
                change(&self.0);
            }
            self.0.readings.borrow_mut().push(self.0.attempt_written());
            // what a starting shell runs is in front for as many readings as was said, then gone;
            // for as many readings before that as was said it is not in front yet, and the shell
            // looks idle
            let looks_idle = {
                let mut front = self.0.front.borrow_mut();
                let idle_first = self.0.idle_first.get();
                if let Some((_, _, left)) = front.as_mut() {
                    if idle_first > 0 {
                        self.0.idle_first.set(idle_first - 1);
                        *left -= 1;
                    } else if *left > 1 {
                        *left -= 1;
                    } else {
                        let (shell, program, _) = front.take().unwrap();
                        let mut procs = self.0.procs.borrow_mut();
                        procs.procs.remove(&program);
                        procs.ppids.remove(&program);
                        if let Some(p) = procs.procs.get_mut(&shell) {
                            p.tpgid = Some(p.pgid);
                        }
                    }
                }
                (idle_first > 0)
                    .then(|| front.as_ref().map(|(shell, _, _)| *shell))
                    .flatten()
            };
            let mut later = self.0.later_procs.borrow_mut();
            let mut shown = if later.len() > 1 {
                later.remove(0)
            } else {
                later
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.0.procs.borrow().clone())
            };
            if let Some(shell) = looks_idle {
                if let Some(p) = shown.procs.get_mut(&shell) {
                    p.tpgid = Some(p.pgid);
                }
            }
            shown
        }

        fn remote_control_name(&self, pid: u32) -> Option<String> {
            self.0.rc_names.borrow().get(&pid).cloned()
        }

        fn claude_variant(&self, pid: u32) -> Option<ClaudeVariant> {
            self.0.variants.borrow().get(&pid).copied()
        }

        fn claude_model(&self, pid: u32) -> Option<String> {
            self.0.models.borrow().get(&pid).cloned()
        }

        fn program_hint(&self, pid: u32) -> Option<String> {
            self.0.hints.borrow().get(&pid).cloned()
        }
    }

    struct FakeSystemd {
        present: bool,
        reachable: Cell<bool>,
        active_after: Cell<usize>,
        polls: Cell<usize>,
    }

    impl Systemd for FakeSystemd {
        fn present(&self) -> bool {
            self.present
        }

        fn user_manager(&self) -> Result<bool, String> {
            Ok(self.reachable.get())
        }

        fn tmpfiles_active(&self) -> Result<bool, String> {
            let polls = self.polls.get() + 1;
            self.polls.set(polls);
            Ok(polls >= self.active_after.get())
        }
    }

    /// The moment, each wait asked for, and a lock of another ensure: held until as many waits
    /// as said were taken.
    struct FakeClock(
        // shared, so that a change of the world can be made by what the clock says
        Rc<Cell<u64>>,
        RefCell<Vec<Duration>>,
        RefCell<Option<(usize, Lock)>>,
        // Wall-clock steps applied one per sleep, in seconds (a correction of the
        // clock by the machine, either way): what `now` says jumps, what was slept
        // stands in the second field untouched.
        RefCell<std::collections::VecDeque<i64>>,
    );

    impl Clock for FakeClock {
        fn now(&self) -> u64 {
            self.0.get()
        }

        fn sleep(&self, d: Duration) {
            self.1.borrow_mut().push(d);
            self.0.set(self.0.get() + d.as_secs().max(1));
            if let Some(step) = self.3.borrow_mut().pop_front() {
                self.0.set(self.0.get().saturating_add_signed(step));
            }
            let mut held = self.2.borrow_mut();
            if let Some((waits, _)) = held.as_mut() {
                *waits -= 1;
                if *waits == 0 {
                    *held = None;
                }
            }
        }
    }

    #[derive(Default)]
    struct Opts {
        inbox_tick: Option<(SessionRow, u64)>,
        boot: bool,
        dry_run: bool,
        include_disabled: bool,
        hold: Option<String>,
        release: Option<String>,
        retry: Option<String>,
        restart: Option<(String, String)>,
        no_marker: bool,
        no_runtime: bool,
        /// Another boot: a runtime directory made now.
        new_boot: bool,
        /// The `claudecat/` directory is not there before the run.
        no_claudecat_dir: bool,
        /// The runtime directory is left as made, 0755.
        loose_runtime: bool,
        /// The run stops where the keys go, after the attempt was written down: a crash.
        crash: bool,
    }

    /// What a run that stopped where the keys go gives as its code.
    const CRASHED: i32 = -1;

    /// One scripted reply of `Board::pending`: the receipt told, or why it cannot be told.
    type PendingReply = Result<Option<u64>, String>;

    /// A fake board as the server holds it: its messages in id order, and the receipt of
    /// each reader — how far that reader, and no other, has read. A `read` gives one page:
    /// the oldest 200 after the id asked from (the newest one alone for the first sight);
    /// nothing past a full page is known from it, as llm4cc tells by its further-page hint.
    /// A `pending` for one name gives only that name's receipt. A receipt moves only where
    /// a read is contiguous from it (`aib_read`): with `--since N` only if no message
    /// stands with receipt < id <= N, whoever it is for — messages to others count,
    /// because the `--to` filter is in the client, after the page. Ensure's own reads
    /// carry `--reader claudecat-ensure` (argv-tested in `fleet_wake`), so they move no
    /// receipt kept here; only a claude's own reading (`aib_read`) moves one.
    struct ServerBoard {
        messages: Vec<crate::fleet_wake::BoardMessage>,
        receipts: BTreeMap<String, u64>,
    }

    impl ServerBoard {
        fn read(&self, since: Option<u64>) -> Vec<crate::fleet_wake::BoardMessage> {
            match since {
                None => self.messages.last().cloned().into_iter().collect(),
                Some(id) => self
                    .messages
                    .iter()
                    .filter(|m| m.0 > id)
                    .take(200)
                    .cloned()
                    .collect(),
            }
        }

        /// The receipt of the one reader asked for; a reader the server has none for
        /// tells none.
        fn pending(&self, reader: &str) -> Option<u64> {
            self.receipts.get(reader).copied()
        }

        /// Whether a message is shown for `to`: its `To:` header (as the tests' messages
        /// carry it, on the first line) has a broadcast or one of `to`, without case.
        fn shown_for(message: &crate::fleet_wake::BoardMessage, to: &[String]) -> bool {
            let (_, _, body) = message;
            let Some(header) = body.lines().next().and_then(|l| l.strip_prefix("To:")) else {
                return false;
            };
            header.split(',').map(str::trim).any(|name| {
                name.eq_ignore_ascii_case("all")
                    || name == "*"
                    || to.iter().any(|n| n.eq_ignore_ascii_case(name))
            })
        }

        /// A claude runs `aib read <board> --since <since> --reader <reader> --to <to>`:
        /// what is not for `to` is not shown to it, and the receipt of exactly `reader`
        /// moves by the contiguity rule — only where `to` names the reader itself: a
        /// `--to` list without the reader's own name carries no reader, as the real
        /// program, and no receipt moves then. Pages are one page of 200 at a time, oldest
        /// first; `follow` is the claude following the further-page hint — reading on
        /// with the same `--reader` and `--to` to the board's end — and without it the
        /// receipt stops at the first page's last id. Returns the ids shown and the
        /// reader's receipt after.
        fn aib_read(
            &mut self,
            since: u64,
            reader: &str,
            to: &[String],
            follow: bool,
        ) -> (Vec<u64>, u64) {
            let mut receipt = self.receipts.get(reader).copied().unwrap_or(0);
            let carries_reader = to.iter().any(|n| n.eq_ignore_ascii_case(reader));
            let movable =
                carries_reader && !self.messages.iter().any(|m| m.0 > receipt && m.0 <= since);
            let mut shown = Vec::new();
            let mut from = since;
            loop {
                let page: Vec<crate::fleet_wake::BoardMessage> = self
                    .messages
                    .iter()
                    .filter(|m| m.0 > from)
                    .take(200)
                    .cloned()
                    .collect();
                let Some(last) = page.last().map(|m| m.0) else {
                    break;
                };
                shown.extend(page.iter().filter(|m| Self::shown_for(m, to)).map(|m| m.0));
                if movable {
                    receipt = receipt.max(last);
                }
                from = last;
                if !follow || page.len() < 200 {
                    break;
                }
            }
            if movable {
                self.receipts.insert(reader.to_owned(), receipt);
            }
            (shown, receipt)
        }
    }

    struct H {
        tmp: tempfile::TempDir,
        w: Rc<W>,
        now: Cell<u64>,
        rows: RefCell<VecDeque<Result<Vec<Vec<Value>>, String>>>,
        reads: Cell<usize>,
        /// What a `--boot` reads of Windows; `None` is a machine that is no WSL.
        wsl: Cell<Option<crate::fleet_wsl::BootFacts>>,
        /// How often the run asked Windows for its boot facts.
        wsl_reads: Cell<usize>,
        /// What Turso says the patrol notify is.
        watcher: RefCell<Result<Option<String>, String>>,
        pushes: Cell<usize>,
        /// The pushes done when the keys step ran, once for each time it ran.
        keyed: RefCell<Vec<usize>>,
        systemd: FakeSystemd,
        clock: FakeClock,
        runtime: RefCell<String>,
        /// What the notices of the wake were posted as: (board, to, author, body).
        posts: RefCell<Vec<(String, String, String, String)>>,
        /// The next posts fail (llm4cc missing or failing).
        post_fails: Cell<bool>,
        /// Posts to this board fail, the others go.
        refused_board: RefCell<String>,
        wake_config: Cell<crate::fleet_wake::WakeConfig>,
        /// The supervisor state a run is given; present unless a test says otherwise.
        supervisor: RefCell<crate::fleet_afk::Supervisor>,
        /// What each board read was asked for, in order: (board, since; `None` is the first
        /// read, `--last 1`).
        board_reads: RefCell<Vec<(String, Option<u64>)>>,
        /// The replies of the board reads, one per call, as scripted; a call without a reply
        /// reads an empty board.
        board_replies: RefCell<VecDeque<Result<Vec<crate::fleet_wake::BoardMessage>, String>>>,
        /// What each board receipt was asked for, in order: (board, reader).
        board_receipt_calls: RefCell<Vec<(String, String)>>,
        /// The replies of the board pendings, one per call, as scripted; a call without a
        /// reply tells no receipt (`Ok(None)`).
        board_receipts: RefCell<VecDeque<PendingReply>>,
        /// A board held as the server holds it (`ServerBoard`), where a test drives the
        /// claude's own reading between rounds instead of scripting each reply.
        board_server: RefCell<Option<ServerBoard>>,
        /// The machine allows a row's own `AIB_NAME` env (for a row whose started `AIB_NAME`
        /// is its own).
        aib_env_allow: Cell<bool>,
        /// What happens to the world while a board read is under way (it takes up to 30 s).
        on_board_read: RefCell<Option<Change>>,
        /// Whether a `--boot` run is the first of its boot to the boot wake. The harness says no
        /// unless a test says yes: the rows' sessions are then written down as woken and moved, so
        /// that a test of anything else of a boot sees no key and no wait of the wake.
        boot_wakes: Cell<bool>,
        /// Every delivery a run recorded, in order.
        deliveries: RefCell<Vec<(Vec<u64>, &'static str)>>,
        /// Every host's rows as Turso sent them, and how often they were read.
        squads: RefCell<Result<Vec<Vec<Value>>, String>>,
        squad_reads: Cell<usize>,
        /// What cort answers of the open reminders, and the directories it was asked of.
        reminders: RefCell<Result<String, String>>,
        reminder_reads: RefCell<Vec<String>>,
        /// The open marked dispatches the board answers.
        marked: RefCell<Result<Vec<crate::fleet_wake::MarkedDispatch>, String>>,
    }

    struct FakeBoard<'a>(&'a H);

    impl crate::fleet_wake::Board for FakeBoard<'_> {
        fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String> {
            if self.0.post_fails.get() || *self.0.refused_board.borrow() == board {
                return Err("llm4cc cannot be run: not found".to_owned());
            }
            self.0.posts.borrow_mut().push((
                board.to_owned(),
                to.to_owned(),
                author.to_owned(),
                body.to_owned(),
            ));
            Ok(())
        }

        fn read(
            &self,
            board: &str,
            since: Option<u64>,
        ) -> Result<Vec<crate::fleet_wake::BoardMessage>, String> {
            self.0
                .board_reads
                .borrow_mut()
                .push((board.to_owned(), since));
            if let Some(change) = self.0.on_board_read.borrow().as_ref() {
                change(&self.0.w);
            }
            if let Some(server) = self.0.board_server.borrow().as_ref() {
                return Ok(server.read(since));
            }
            self.0
                .board_replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(Vec::new()))
        }

        fn pending(&self, board: &str, reader: &str) -> Result<Option<u64>, String> {
            self.0
                .board_receipt_calls
                .borrow_mut()
                .push((board.to_owned(), reader.to_owned()));
            if let Some(server) = self.0.board_server.borrow().as_ref() {
                return Ok(server.pending(reader));
            }
            self.0
                .board_receipts
                .borrow_mut()
                .pop_front()
                .unwrap_or(Ok(None))
        }

        fn dispatches(
            &self,
            _board: &str,
            _to: &str,
            _reader: Option<&str>,
        ) -> Result<Vec<crate::fleet_wake::MarkedDispatch>, String> {
            self.0.marked.borrow().clone()
        }
    }

    impl H {
        fn new() -> H {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let uid = fs::metadata(tmp.path()).unwrap().uid();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(tmp.path().join("run"))
                .unwrap();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(tmp.path().join("run").join(uid.to_string()))
                .unwrap();
            // the clock starts a little after the runtime directory is made, which is "now"
            H {
                tmp,
                w: Rc::new(W::new()),
                now: Cell::new(crate::gate::unix_now() + 120),
                rows: RefCell::new(VecDeque::new()),
                reads: Cell::new(0),
                pushes: Cell::new(0),
                keyed: RefCell::new(Vec::new()),
                systemd: FakeSystemd {
                    present: false,
                    reachable: Cell::new(true),
                    active_after: Cell::new(1),
                    polls: Cell::new(0),
                },
                clock: FakeClock(
                    Rc::new(Cell::new(0)),
                    RefCell::new(Vec::new()),
                    RefCell::new(None),
                    RefCell::new(std::collections::VecDeque::new()),
                ),
                wsl: Cell::new(None),
                wsl_reads: Cell::new(0),
                watcher: RefCell::new(Ok(None)),
                runtime: RefCell::new("run".to_owned()),
                posts: RefCell::new(Vec::new()),
                post_fails: Cell::new(false),
                refused_board: RefCell::new(String::new()),
                wake_config: Cell::new(crate::fleet_wake::WakeConfig::default()),
                supervisor: RefCell::new(crate::fleet_afk::Supervisor::Present),
                board_reads: RefCell::new(Vec::new()),
                board_replies: RefCell::new(VecDeque::new()),
                board_receipt_calls: RefCell::new(Vec::new()),
                board_receipts: RefCell::new(VecDeque::new()),
                board_server: RefCell::new(None),
                aib_env_allow: Cell::new(false),
                on_board_read: RefCell::new(None),
                boot_wakes: Cell::new(false),
                deliveries: RefCell::default(),
                squads: RefCell::new(Ok(Vec::new())),
                squad_reads: Cell::new(0),
                reminders: RefCell::new(Ok(r#"{"reminders":[]}"#.to_owned())),
                reminder_reads: RefCell::new(Vec::new()),
                marked: RefCell::new(Ok(Vec::new())),
            }
        }

        fn home(&self) -> String {
            self.tmp.path().join("home").to_string_lossy().into_owned()
        }

        fn paths(&self, o: &Opts) -> Paths {
            if o.new_boot {
                self.runtime.replace(format!("run-{}", self.now.get()));
                self.now.set(self.now.get() + 1);
            }
            let base = self.tmp.path().join(self.runtime.borrow().as_str());
            Paths {
                wsl_boot: None,
                runtime_dir: (!o.no_runtime).then(|| base.join(uid_str())),
                runtime_base: base,
                uid: fs::metadata(self.tmp.path()).unwrap().uid(),
                data_dir: self.tmp.path().join("data"),
                state_dir: self.tmp.path().join("state/claudecat"),
                claude_json: self.tmp.path().join("home/.claude.json"),
                claude_sessions: self.tmp.path().join("home/.claude/sessions"),
            }
        }

        fn runtime(&self) -> PathBuf {
            self.paths(&Opts::default()).runtime_dir.unwrap()
        }

        fn marker(&self) -> PathBuf {
            self.runtime().join("claudecat/boot-done")
        }

        fn push(&self, rows: Vec<Vec<Value>>) {
            self.rows.borrow_mut().push_back(Ok(rows));
        }

        fn push_err(&self) {
            self.rows
                .borrow_mut()
                .push_back(Err("cannot reach Turso".to_owned()));
        }

        /// A minute later.
        fn later(&self) {
            self.now.set(self.now.get() + 60);
        }

        fn run(&self, o: &Opts) -> (i32, Vec<String>) {
            self.run_as(std::env::consts::OS, o)
        }

        fn run_as(&self, os: &str, o: &Opts) -> (i32, Vec<String>) {
            let paths = self.paths(o);
            if let Some(runtime) = &paths.runtime_dir {
                let _ = fs::create_dir_all(runtime);
                if !o.loose_runtime {
                    let _ = fs::set_permissions(runtime, fs::Permissions::from_mode(0o700));
                }
                if !o.no_claudecat_dir {
                    let _ = fs::DirBuilder::new()
                        .mode(0o700)
                        .create(runtime.join("claudecat"));
                    if !o.no_marker {
                        fs::write(runtime.join("claudecat").join("boot-done"), "done\n").unwrap();
                    }
                }
            }
            self.run_paths(os, o, paths)
        }

        /// The sessions of the rows still to be read, written down as woken in this boot and
        /// seen moving after it: nothing of them is left to say that did not go well.
        fn woken_already(&self, paths: &Paths) {
            let Some(Ok((boot, _))) = paths.runtime_dir.as_deref().map(boot_identity) else {
                return;
            };
            let mut state = StateFile::load(&paths.state(), &boot);
            for row in self.rows.borrow().iter().flatten().flatten() {
                let session = row[1]["value"].as_str().map(str::to_owned);
                state.boot_woken.extend(session.clone());
                state.boot_moved.extend(session);
            }
            let _ = state.save(&paths.state());
        }

        /// The run, on paths as they are: nothing is made first.
        fn run_paths(&self, os: &str, o: &Opts, paths: Paths) -> (i32, Vec<String>) {
            *self.w.state_path.borrow_mut() = Some(paths.state());
            // every directory of the home is trusted unless a test says otherwise
            if !paths.claude_json.exists() {
                let me = serde_json::to_string(&self.home()).unwrap();
                fs::write(
                    &paths.claude_json,
                    format!("{{\"projects\": {{{me}: {{\"hasTrustDialogAccepted\": true}}}}}}"),
                )
                .unwrap();
            }
            if o.boot && !o.dry_run && !self.boot_wakes.get() {
                self.woken_already(&paths);
            }
            self.reads.set(0);
            self.wsl_reads.set(0);
            self.pushes.set(0);
            self.keyed.borrow_mut().clear();
            self.clock.0.set(self.now.get());
            self.w.crash.set(o.crash);
            self.w.readings.borrow_mut().clear();
            let (tmux, procs) = (FakeTmux(Rc::clone(&self.w)), FakeProc(Rc::clone(&self.w)));
            let allow = if self.aib_env_allow.get() {
                crate::fleet_allow::parse_allow(
                    "launchers = [\"claude\"]\n[env]\nAIB_NAME = \".*\"\n",
                )
                .unwrap()
            } else {
                Allow::default()
            };
            let said = RefCell::new(Vec::new());
            let home = self.home();
            let env = Env {
                os,
                boot: o.boot,
                dry_run: o.dry_run,
                include_disabled: o.include_disabled,
                hold: o.hold.clone(),
                release: o.release.clone(),
                retry: o.retry.clone(),
                restart: o.restart.clone(),
                paths,
                home: home.clone(),
                allow: &allow,
                self_host: Some("me".to_owned()),
                procs: &procs,
                tmux: &tmux,
                systemd: &self.systemd,
                clock: &self.clock,
                timing: Timing::default(),
                rows: &|| {
                    self.reads.set(self.reads.get() + 1);
                    self.rows
                        .borrow_mut()
                        .pop_front()
                        .unwrap_or_else(|| Err("cannot reach Turso".to_owned()))
                },
                patrol_notify: &|| self.watcher.borrow().clone(),
                wsl_boot: &|| {
                    self.wsl_reads.set(self.wsl_reads.get() + 1);
                    self.wsl.get()
                },
                push: Some(&|| {
                    self.pushes.set(self.pushes.get() + 1);
                    0
                }),
                keys: Some(&|| self.keyed.borrow_mut().push(self.pushes.get())),
                say: &|l| said.borrow_mut().push(l.to_owned()),
                wake: self.wake_config.get(),
                board: &FakeBoard(self),
                dispatch_delivery: &|d| {
                    self.deliveries.borrow_mut().push((d.ids.clone(), d.status));
                    Ok(())
                },
                reminders: &|dir| {
                    self.reminder_reads.borrow_mut().push(dir.to_owned());
                    self.reminders.borrow().clone()
                },
                squads: &|| {
                    self.squad_reads.set(self.squad_reads.get() + 1);
                    let cells = self.squads.borrow().clone()?;
                    let cells: Vec<Value> = cells.into_iter().map(Value::Array).collect();
                    Ok(read_cells(&cells, &allow, &home, Some("me")))
                },
                supervisor: self.supervisor.borrow().clone(),
            };
            if let Some((row, receipt)) = &o.inbox_tick {
                return match inbox_round(&env, row, Some(*receipt), *receipt + 1) {
                    Ok(()) => (0, vec![]),
                    Err(e) => (1, vec![e]),
                };
            }
            // a crash is a panic where the keys go, caught as a crash leaves nothing to clean up
            let code = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&env))) {
                Ok(code) => code,
                Err(_) if o.crash => CRASHED,
                Err(e) => std::panic::resume_unwind(e),
            };
            (code, said.into_inner())
        }
    }

    /// The line ensure types into a pane whose shell is `shell`, for `row`.
    fn expected(h: &H, row: &[Value], shell: &str) -> String {
        let cells = [Value::Array(row.to_vec())];
        let r: SessionRow = read_cells(&cells, &Allow::default(), &h.home(), Some("me"))[0]
            .row()
            .unwrap();
        pane_command(Shell::from_comm(shell), &r, &h.home()).unwrap()
    }

    fn my_rows(sessions: &[&str]) -> Vec<Vec<Value>> {
        sessions
            .iter()
            .map(|s| cells(s, &format!("~/{s}")))
            .collect()
    }

    /// What ensure types carries the row's group and aliases as `AIB_NAME`, from the cells of
    /// the local copy it reads.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_start_ensure_types_exports_the_rows_aib_names() {
        let h = H::new();
        let null = || json!({"type": "null"});
        let mut row = cells("bsr", "~/bsr");
        row.extend([text("{}"), null(), null(), null(), null(), null()]);
        row.extend([text("fin"), text("[\"mgpu\",\"NUC\"]")]);
        h.push(vec![row]);
        let (_, said) = h.run(&Opts::default());
        let sent = h.w.sent();
        assert_eq!(sent.len(), 1, "{said:?}");
        assert!(
            sent[0]
                .1
                .contains("env 'AIB_AUTHOR=bsr' 'AIB_NAME=bsr,fin,mgpu,NUC' 'claude' "),
            "{}",
            sent[0].1
        );
    }

    /// A session with a space is never started, and its line says that no aib name is made.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_that_is_no_aib_name_is_told_so_in_its_line() {
        let h = H::new();
        h.push(vec![cells("two words", "~/w")]);
        let (_, said) = h.run(&Opts::default());
        assert!(h.w.sent().is_empty(), "{said:?}");
        assert!(
            said.iter().any(|l| l.starts_with("two words: invalid")
                && l.contains("no AIB_NAME or AIB_AUTHOR is generated")),
            "{said:?}"
        );
    }

    #[test]
    fn macos_is_left_to_the_system() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run_as("macos", &Opts::default());
        assert_eq!(
            (code, h.reads.get(), h.w.calls().len()),
            (0, 0, 0),
            "{said:?}"
        );
        assert!(said[0].contains("Mac"), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemdless_wsl_ensure_shares_one_lock_and_needs_no_boot_unit() {
        let h = H::new();
        let opts = Opts::default();
        let mut paths = h.paths(&opts);
        let shm = h.tmp.path().join("shm");
        fs::DirBuilder::new().mode(0o700).create(&shm).unwrap();
        let boot = ("wsl-test-123".to_string(), h.now.get());
        paths.runtime_dir = None;
        paths.use_wsl_runtime(shm.clone(), boot.clone());
        let runtime = paths.runtime_dir.clone().unwrap();
        h.push(my_rows(&["bsr"]));
        let dry = Opts {
            dry_run: true,
            ..Opts::default()
        };
        let (code, said) = h.run_paths("linux", &dry, paths.clone());
        assert_eq!(code, 0, "{said:?}");
        assert!(!runtime.exists() && h.w.sent().is_empty());
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run_paths("linux", &opts, paths.clone());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(states(&said), [("bsr".to_owned(), "started".to_owned())]);
        assert_eq!(paths.identity(&runtime).unwrap(), boot);
        assert_eq!(fs::metadata(&runtime).unwrap().mode() & 0o7777, 0o700);
        let lock = runtime.join("claudecat").join(LOCK_FILE);
        let _held = take_lock_that_is(&lock).unwrap().unwrap();
        paths.runtime_dir = Some("/mnt/wslg/runtime-dir".into());
        paths.use_wsl_runtime(shm, boot);
        assert_eq!(paths.runtime_dir.as_ref().unwrap(), &runtime);
        let (_, said) = h.run_paths("linux", &opts, paths);
        assert_eq!(h.reads.get(), 0, "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemdless_wsl_runtime_rejects_links_and_loose_modes_without_repair() {
        let h = H::new();
        let mut paths = h.paths(&Opts::default());
        let base = h.tmp.path().join("shm");
        fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        paths.use_wsl_runtime(base, ("boot".into(), 100));
        let path = paths.expected_runtime();
        std::os::unix::fs::symlink(h.tmp.path(), &path).unwrap();
        for dry in [true, false] {
            assert!(prepare_runtime(&paths, dry).is_err());
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        assert!(prepare_runtime(&paths, false).is_err());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o755);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn without_a_runtime_directory_nothing_is_done() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let o = Opts {
            no_runtime: true,
            ..Opts::default()
        };
        let (code, said) = h.run(&o);
        assert_eq!(
            (code, h.reads.get(), h.w.calls().len()),
            (1, 0, 0),
            "{said:?}"
        );
        assert!(said[0].contains("XDG_RUNTIME_DIR"), "{said:?}");
        assert!(h.w.sent().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_taken_lock_means_nothing_is_done() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let paths = h.paths(&Opts::default());
        fs::create_dir_all(paths.runtime_dir.as_ref().unwrap()).unwrap();
        fs::create_dir_all(h.runtime().join("claudecat")).unwrap();
        let _taken = take_lock(
            &paths
                .runtime_dir
                .as_ref()
                .unwrap()
                .join("claudecat/fleet-ensure.lock"),
        )
        .unwrap()
        .unwrap();
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.reads.get(), h.pushes.get()), (0, 0, 0), "{said:?}");
        assert!(h.w.calls().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert!(!paths.cache().exists() && !paths.log().exists());
        // once it is let go, the next ensure is the one that acts
        drop(_taken);
        h.push(my_rows(&["bsr"]));
        assert_eq!(h.run(&Opts::default()).0, 0);
        assert_eq!(state(&h.run(&Opts::default()).1, "bsr"), "ok");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_keys_step_runs_once_after_the_push_and_never_on_a_dry_run_or_a_mac() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(*h.keyed.borrow(), vec![1], "after the one push: {said:?}");
        // no rows at all: the keys still go round
        h.push(vec![]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.keyed.borrow().clone()), (0, vec![1]), "{said:?}");
        // a dry run writes nothing: no push, no keys
        h.push(my_rows(&["bsr"]));
        let (_, said) = h.run(&Opts {
            dry_run: true,
            ..Opts::default()
        });
        assert!(h.keyed.borrow().is_empty(), "{said:?}");
        // a Mac does nothing, keys included
        let (code, said) = h.run_as("macos", &Opts::default());
        assert_eq!((code, h.keyed.borrow().len()), (0, 0), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_missing_session_is_created_typed_confirmed_and_recorded() {
        let h = H::new();
        let row = cells("bsr", "~/work");
        h.push(vec![row.clone()]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(states(&said), [("bsr".to_owned(), "started".to_owned())]);
        assert_eq!(h.w.sent(), [("%1".to_owned(), expected(&h, &row, "bash"))]);
        let calls = h.w.calls();
        let started = calls.iter().position(|c| c == "start-session bsr").unwrap();
        assert!(
            calls[started + 1..].iter().any(|c| c == "send %1"),
            "{calls:?}"
        );
        assert_eq!(
            h.w.claude_pids().len(),
            1,
            "claude was confirmed in the pane"
        );
        // the cache, the state and the log are written for this machine only, and private
        let paths = h.paths(&Opts::default());
        for (path, m) in [
            (&paths.cache(), 0o600),
            (&paths.state(), 0o600),
            (&paths.log(), 0o600),
        ] {
            assert_eq!(mode(path), m, "{}", path.display());
        }
        let cache = read_cache(&paths.cache()).unwrap();
        assert_eq!((cache.fetched_at, cache.rows.len()), (h.now.get(), 1));
        assert_eq!(cache.rows, vec![row.clone()]);
        let log = fs::read_to_string(paths.log()).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        let line: Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(
            (line["session"].as_str(), line["state"].as_str()),
            (Some("bsr"), Some("started"))
        );
        assert_eq!((h.pushes.get(), h.reads.get()), (1, 1));
        // the next ensure finds it running and leaves it alone
        h.push(vec![row]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, states(&said)[0].1.as_str(), h.w.sent().len()),
            (0, "ok", 1),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pane_just_created_whose_shell_is_still_starting_is_waited_for() {
        // Ubuntu's login shell runs update-motd in front of the pane for a moment (found by the
        // tests on a real server: the first ensure of the day said `busy` to the pane it had made)
        let h = H::new();
        *h.w.starting.borrow_mut() = Some(("update-motd".to_owned(), 3));
        let row = cells("bsr", "~/work");
        h.push(vec![row.clone()]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(states(&said), [("bsr".to_owned(), "started".to_owned())]);
        assert_eq!(h.w.sent(), [("%1".to_owned(), expected(&h, &row, "bash"))]);
        // two readings still showed it; then the shell was in front and the keys went
        assert_eq!(h.clock.0.get() - h.now.get(), 2, "{said:?}");
        // ...but not forever: a shell that never comes to the front is a busy pane, as any other
        let h = H::new();
        *h.w.starting.borrow_mut() = Some(("update-motd".to_owned(), usize::MAX));
        h.push(vec![cells("bsr", "~/work")]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, states(&said)),
            (3, vec![("bsr".to_owned(), "busy".to_owned())]),
            "{said:?}"
        );
        assert!(said[0].contains("update-motd"), "{said:?}");
        assert!(
            h.w.sent().is_empty(),
            "typed into a pane with a program in front"
        );
        // a quarter of a minute at most (`Timing::pane_start`)
        assert_eq!(h.clock.0.get() - h.now.get(), 15, "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pane_just_created_is_waited_for_by_every_reading_before_the_keys_not_only_the_first() {
        // Found by the end-to-end tests on a real server: a login zsh runs compinit
        // (/etc/zsh/zshrc), nine short commands one after another in front of the pane, and its
        // start took a moment longer than usual. The first reading of the pane fell between two of
        // them and said the shell was idle; a reading right before the keys caught the next (or
        // the instant after it left, the terminal still naming its group), and the pane this
        // ensure had made itself was reported `busy`.
        // (`readings`, polls): for how many readings the shell has something in front of it once
        // it has looked idle once, and how many polls that costs: one reading before the keys, or
        // that one and the next judgement too
        for (readings, polls) in [(2, 1), (3, 2)] {
            let h = H::new();
            let row = cells("bsr", "~/work");
            *h.w.starting.borrow_mut() = Some(("update-motd".to_owned(), readings));
            h.w.idle_first.set(1);
            h.push(vec![row.clone()]);
            let (code, said) = h.run(&Opts::default());
            assert_eq!(code, 0, "{readings} readings in front: {said:?}");
            assert_eq!(
                states(&said),
                [("bsr".to_owned(), "started".to_owned())],
                "{readings} readings in front"
            );
            assert_eq!(h.w.sent(), [("%1".to_owned(), expected(&h, &row, "bash"))]);
            // the attempt written down once, before the keys, and counted once
            assert_eq!(h.w.at_send(), [(1, Some(h.now.get()))]);
            assert_eq!(h.clock.0.get() - h.now.get(), polls, "{said:?}");
        }
        // tmux's own guard at the instant of the keys: the same start-up, seen by nobody before
        let h = H::new();
        let row = cells("bsr", "~/work");
        h.w.refuse_once.set(true);
        h.push(vec![row.clone()]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(states(&said), [("bsr".to_owned(), "started".to_owned())]);
        assert_eq!(h.w.sent(), [("%1".to_owned(), expected(&h, &row, "bash"))]);
        assert_eq!(h.w.guards().len(), 2, "asked twice: {said:?}");
        assert_eq!(h.clock.0.get() - h.now.get(), 1, "{said:?}");
        assert_eq!(h.w.at_send(), [(1, Some(h.now.get())); 2]);
        // ...but not forever: `pane_start` from the pane's making, as for the first reading
        let h = H::new();
        *h.w.starting.borrow_mut() = Some(("update-motd".to_owned(), usize::MAX));
        h.w.idle_first.set(1);
        h.push(vec![cells("bsr", "~/work")]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, states(&said)),
            (3, vec![("bsr".to_owned(), "busy".to_owned())]),
            "{said:?}"
        );
        assert!(said[0].contains("update-motd"), "{said:?}");
        assert!(
            h.w.sent().is_empty(),
            "typed into a pane still starting: {said:?}"
        );
        assert_eq!(h.clock.0.get() - h.now.get(), 15, "{said:?}");
        // a pane that was there already gets no such time: one reading before the keys is the pane
        let h = H::new();
        h.w.pane("bsr", "0", "bash", None);
        h.w.refuse_once.set(true);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (
                code,
                state(&said, "bsr"),
                h.w.sent().len(),
                h.clock.0.get() - h.now.get()
            ),
            (3, "attended", 0, 0),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sessions_only_window_renamed_after_its_shell_is_reused_under_the_rows_name() {
        let h = H::new();
        // the claude exited and tmux renamed its window after the shell (`0` stands in
        // for that shell-named window here): the session's one window is reused
        h.w.pane("bsr", "zsh", "zsh", None);
        h.w.pane("plain", "0", "zsh", None);
        let rows = vec![
            with(cells("bsr", "~/w"), 2, text("claude")),
            cells("plain", "~/p"),
        ];
        h.push(rows.clone());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            states(&said),
            [
                ("bsr/claude".to_owned(), "started".to_owned()),
                ("plain".to_owned(), "started".to_owned())
            ]
        );
        // renamed and reused: no new window beside the stray shell one
        assert!(
            h.w.calls().contains(&"rename-window @1 claude".to_owned()),
            "{:?}",
            h.w.calls()
        );
        assert!(
            !h.w.calls().iter().any(|c| c.starts_with("new-window")),
            "{:?}",
            h.w.calls()
        );
        assert_eq!(
            h.w.sent(),
            [
                ("%1".to_owned(), expected(&h, &rows[0], "zsh")),
                ("%2".to_owned(), expected(&h, &rows[1], "zsh"))
            ]
        );
        // the pane typed into is the reused window's, now under the row's name; a login
        // shell's argv[0] (`-zsh`) plays no part: it is `zsh` in comm
        let reused =
            h.w.panes
                .borrow()
                .iter()
                .find(|p| p.pane_id == "%1")
                .cloned()
                .unwrap();
        assert_eq!(
            (reused.window.as_str(), reused.session_id.as_str()),
            ("claude", "$1")
        );
        assert_eq!(h.w.panes.borrow().len(), 2, "no window was created");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_first_window_of_a_new_session_is_the_rows() {
        let h = H::new();
        let rows = vec![with(cells("bsr", "~/w"), 2, text("claude"))];
        h.push(rows.clone());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert!(!h.w.calls().iter().any(|c| c.starts_with("new-window")));
        let panes = h.w.panes.borrow();
        let windows: Vec<&str> = panes.iter().map(|p| p.window.as_str()).collect();
        assert_eq!(windows, ["claude"]);
        assert_eq!(
            h.w.sent(),
            [("%1".to_owned(), expected(&h, &rows[0], "bash"))]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_missing_window_among_several_is_created_and_typed_into_not_a_window_guessed() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        h.w.pane("bsr", "other", "zsh", None);
        h.w.pane("plain", "0", "zsh", None);
        let rows = vec![
            with(cells("bsr", "~/w"), 2, text("claude")),
            cells("plain", "~/p"),
        ];
        h.push(rows.clone());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            states(&said),
            [
                ("bsr/claude".to_owned(), "started".to_owned()),
                ("plain".to_owned(), "started".to_owned())
            ]
        );
        assert!(
            h.w.calls().contains(&"new-window $1 claude".to_owned()),
            "{:?}",
            h.w.calls()
        );
        assert!(
            !h.w.calls().iter().any(|c| c.starts_with("rename-window")),
            "{:?}",
            h.w.calls()
        );
        assert_eq!(
            h.w.sent(),
            [
                ("%4".to_owned(), expected(&h, &rows[0], "bash")),
                ("%3".to_owned(), expected(&h, &rows[1], "zsh"))
            ]
        );
        // the pane typed into is the new window's, in the row's directory; a login shell's
        // argv[0] (`-zsh`) plays no part: it is `zsh` in comm
        let created =
            h.w.panes
                .borrow()
                .iter()
                .find(|p| p.pane_id == "%4")
                .cloned()
                .unwrap();
        assert_eq!(
            (created.window.as_str(), created.session_id.as_str()),
            ("claude", "$1")
        );
        assert_eq!(h.w.procs.borrow().procs[&1004].comm, "bash");
    }

    /// A claude of the row's session in its row's directory, its pid file saying `status`:
    /// (claude pid, pane pid, pane id).
    fn restart_claude(h: &H, session: &str, status: &str) -> (u32, u32, String) {
        let dir = format!("{}/{session}", h.home());
        let pane = h.w.pane(session, "0", "zsh", Some(&dir));
        let claude = h.w.prog(pane, "claude", Some(&dir));
        claude_files(h, claude, status, &dir, &[]);
        let id = h.w.panes.borrow().last().unwrap().pane_id.clone();
        (claude, pane, id)
    }

    fn restart_opts(host: &str, session: &str) -> Opts {
        Opts {
            restart: Some((host.to_owned(), session.to_owned())),
            ..Opts::default()
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restart_exits_an_idle_claude_and_ensure_starts_it_again_under_the_row() {
        let h = H::new();
        let (old, _, _) = restart_claude(&h, "bsr", "idle");
        // `/exit` + Enter (presses 0 and 1) ends that claude, as a real one leaving does
        after_press(&h, 1, move |w| w.kill(old));
        let rows = my_rows(&["bsr"]);
        // read twice: once for the restart's row, once for the ensure run it then makes
        h.push(rows.clone());
        h.push(rows.clone());
        let (code, said) = h.run(&restart_opts("me", "bsr"));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.keys(), ["type /exit", "Enter"], "{said:?}");
        // the ordinary ensure run typed the row's start line into the same pane, and a new
        // claude (the next pid the fake makes) runs there
        assert_eq!(
            h.w.sent(),
            [
                ("%1".to_owned(), "/exit".to_owned()),
                ("%1".to_owned(), expected(&h, &rows[0], "zsh"))
            ],
            "{said:?}"
        );
        assert!(
            said.iter()
                .any(|l| l.contains(&format!("pid {old} -> pid 1003"))),
            "{said:?}"
        );
        assert!(
            !h.w.procs.borrow().procs.contains_key(&old),
            "old claude gone"
        );
        assert_eq!(h.w.procs.borrow().procs[&1003].comm, "claude");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restart_with_no_claude_running_just_runs_ensure() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", Some(&format!("{}/bsr", h.home())));
        let rows = my_rows(&["bsr"]);
        h.push(rows.clone());
        h.push(rows.clone());
        let (code, said) = h.run(&restart_opts("me", "bsr"));
        assert_eq!(code, 0, "{said:?}");
        assert!(
            h.w.keys().is_empty(),
            "nothing typed but the start line: {said:?}"
        );
        assert_eq!(h.w.sent().len(), 1, "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("no claude was running; started pid")),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restart_refuses_a_busy_claude_and_a_dialog_and_types_nothing() {
        for (status, said_word) in [("busy", "busy"), ("waiting", "dialog")] {
            let h = H::new();
            let (old, _, _) = restart_claude(&h, "bsr", status);
            h.push(my_rows(&["bsr"]));
            let (code, said) = h.run(&restart_opts("me", "bsr"));
            assert_eq!(code, 1, "{status}: {said:?}");
            assert!(
                said.iter()
                    .any(|l| l.contains("refused") && l.contains(said_word)),
                "{status}: {said:?}"
            );
            assert!(
                h.w.keys().is_empty() && h.w.sent().is_empty(),
                "{status}: nothing was typed: {:?} {:?}",
                h.w.keys(),
                h.w.sent()
            );
            assert!(
                h.w.procs.borrow().procs.contains_key(&old),
                "{status}: the claude is still there"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restart_refuses_another_host_and_a_missing_row() {
        // another host: refused before any row is read, naming the machine to run it on
        let h = H::new();
        let (code, said) = h.run(&restart_opts("other", "bsr"));
        assert_eq!(code, 1, "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("other is not this machine (me)")
                    && l.contains("`claudecat fleet sessions restart . bsr` on other")),
            "{said:?}"
        );
        assert_eq!(h.reads.get(), 0, "no row was read: {said:?}");
        // this host, but no row for the session
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&restart_opts("me", "ghost"));
        assert_eq!(code, 1, "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("me/ghost") && l.contains("no desired session is recorded")),
            "{said:?}"
        );
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restart_refuses_a_claude_of_another_window_of_the_session_when_the_rows_window_is_gone() {
        // the row names window `claude`; that window is not there, and a claude someone
        // started by hand runs in the session's other window, idle as any restart wants:
        // it is not told apart from this row's claude, so no other window is taken as the
        // target and `/exit` goes into nobody's claude
        let h = H::new();
        let dir = format!("{}/dev", h.home());
        fs::create_dir_all(&dir).unwrap();
        let pane = h.w.pane("bsr", "dev", "zsh", Some(&dir));
        let claude = h.w.prog(pane, "claude", Some(&dir));
        claude_files(&h, claude, "idle", &dir, &[]);
        h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
        let (code, said) = h.run(&restart_opts("me", "bsr"));
        assert_eq!(code, 1, "{said:?}");
        let index = h.w.panes.borrow()[0].window_index;
        assert!(
            said.iter().any(|l| l.contains("refused")
                && l.contains("the row's window `claude`")
                && l.contains(&format!("`tmux rename-window -t bsr:{index} claude`"))),
            "{said:?}"
        );
        assert!(
            h.w.keys().is_empty() && h.w.sent().is_empty(),
            "nothing was typed: {:?} {:?}",
            h.w.keys(),
            h.w.sent()
        );
        assert!(
            h.w.procs.borrow().procs.contains_key(&claude),
            "the claude someone started by hand is still there"
        );
        assert!(
            !h.w.calls()
                .iter()
                .any(|c| c.starts_with("rename-window") || c.starts_with("new-window")),
            "no window is taken over: {:?}",
            h.w.calls()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_that_runs_claude_is_left_alone_however_deep_and_where() {
        let h = H::new();
        let w = &h.w;
        // each claude runs in its own row's directory, as the sessions this is for do
        let home = |s: &str| {
            fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
            h.tmp
                .path()
                .join(format!("home/{s}"))
                .to_string_lossy()
                .into_owned()
        };
        // in the target pane, exec'd from the shell
        let p = w.pane("a", "0", "zsh", None);
        w.prog(p, "claude", Some(&home("a")));
        // a grandchild, through a wrapper
        let p = w.pane("b", "0", "zsh", None);
        let wrapper = w.prog(p, "zcode", Some(&home("b")));
        w.prog(wrapper, "claude", Some(&home("b")));
        // in another pane of the session, the target pane idle
        w.pane("c", "0", "zsh", None);
        let q = w.pane("c", "1", "zsh", None);
        w.prog(q, "claude", Some(&home("c")));
        // suspended: the shell is in front again, claude still below the pane
        let p = w.pane("d", "0", "bash", None);
        w.prog(p, "claude", Some(&home("d")));
        w.procs.borrow_mut().procs.get_mut(&p).unwrap().tpgid = Some(p);
        h.push(my_rows(&["a", "b", "c", "d"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            states(&said),
            ["a", "b", "c", "d"]
                .map(|s| (s.to_owned(), "ok".to_owned()))
                .to_vec()
        );
        assert!(h.w.sent().is_empty(), "typed into a running session");
        assert!(h
            .w
            .calls()
            .iter()
            .all(|c| !c.starts_with("start-session") && !c.starts_with("new-window")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_window_without_a_claude_is_not_started_beside_one_of_its_directory() {
        // the row's window `claude` is there with a shell; a claude runs in the session's
        // other window: in the row's directory it may be this row's conversation
        let run = |dir: &str, opts: &Opts| {
            let h = H::new();
            let home = |s: &str| {
                fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
                format!("{}/{s}", h.home())
            };
            let (row_dir, other) = (home("bsr"), home(dir));
            h.w.pane("bsr", "claude", "zsh", Some(&row_dir));
            let dev = h.w.pane("bsr", "dev", "zsh", Some(&other));
            let claude = h.w.prog(dev, "claude", Some(&other));
            claude_files(&h, claude, "idle", &other, &[]);
            h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
            let (code, said) = h.run(opts);
            let index = h.w.panes.borrow()[1].window_index;
            let sent = (h.w.keys().len(), h.w.sent().len());
            (code, said, sent, index)
        };
        let (code, said, sent, index) = run("bsr", &Opts::default());
        assert_eq!(
            (code, state(&said, "bsr/claude"), sent),
            (3, "running-elsewhere", (0, 0)),
            "{said:?}"
        );
        // the window of that name is renamed out of the way first: no two of one name
        let fix = format!(
            "`tmux rename-window -t bsr:claude claude-old && tmux rename-window -t bsr:{index} claude`"
        );
        assert!(said.iter().any(|l| l.contains(&fix)), "{said:?}");
        // a restart starts nothing there either, and says why
        let (code, said, sent, index) = run("bsr", &restart_opts("me", "bsr"));
        assert_eq!((code, sent), (1, (0, 0)), "{said:?}");
        assert!(
            said.iter().any(|l| l.contains("refused")
                && l.contains(&format!("tmux rename-window -t bsr:{index} claude"))),
            "{said:?}"
        );
        // a claude of another directory is someone else's: the row's window is started
        let (code, said, sent, _) = run("dev", &Opts::default());
        assert_eq!(sent.1, 1, "{code} {said:?}");
    }

    /// A codex in the row's window settles the row as running; a stopped claude of another
    /// window of the session is still not the row's to wake.
    /// The row `bsr` of window `claude`, its claude in that window (`own`) and another one, of
    /// another directory, in the session's window `dev`: the home of the row's claude, its pid and
    /// pane id.
    #[cfg(target_os = "linux")]
    fn two_claude_windows(h: &H, status: &str, lines: &[Value]) -> (String, u32, String) {
        let home = |s: &str| {
            fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
            format!("{}/{s}", h.home())
        };
        let (row_dir, other) = (home("bsr"), home("dev"));
        let dev = h.w.pane("bsr", "dev", "zsh", Some(&other));
        let theirs = h.w.prog(dev, "claude", Some(&other));
        claude_files(h, theirs, "busy", &other, &[]);
        let pane = h.w.pane("bsr", "claude", "zsh", Some(&row_dir));
        let id = h.w.panes.borrow().last().unwrap().pane_id.clone();
        let claude = h.w.prog(pane, "claude", Some(&row_dir));
        claude_files(h, claude, status, &row_dir, lines);
        h.w.never_spawns.set(true);
        (row_dir, claude, id)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stuck_claude_of_the_rows_window_is_woken_beside_a_claude_of_another_window() {
        let h = H::new();
        let line = compact_line(&h, "c-1", 60);
        let (_, _, own) = two_claude_windows(&h, "idle", &[line]);
        let row = with(wake_cells("bsr", None, None), 2, text("claude"));
        let (_, said) = wake_run(&h, row);
        let sent = h.w.sent();
        assert!(
            !sent.is_empty() && sent.iter().all(|(pane, _)| *pane == own),
            "{sent:?} {:?} {said:?}",
            wake_actions(&h)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_board_message_reaches_the_claude_of_the_rows_window_beside_another_claude() {
        let h = H::new();
        let (_, _, own) = two_claude_windows(&h, "idle", &[]);
        let row = || {
            with(
                board_cells("bsr", "aib:claude-code:catgpu"),
                2,
                text("claude"),
            )
        };
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (_, said) = wake_run(&h, row());
        assert_eq!(h.w.sent(), [(own, board_nudge(101, "catgpu"))], "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_of_another_window_is_not_the_rows_and_gets_no_board_message() {
        // the row's window `claude` is not there; the session's one window runs a codex
        // somebody started by hand: the row's window is opened beside it, not by taking it over
        let h = H::new();
        let dir = format!("{}/bsr", h.home());
        fs::create_dir_all(&dir).unwrap();
        let codex = codex_on_board(&h);
        h.w.enter_works_on_screen.set(true);
        h.w.never_spawns.set(true);
        let row = || {
            with(
                board_cells("bsr", "aib:claude-code:catgpu"),
                2,
                text("claude"),
            )
        };
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let (_, said) = wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert!(
            !said.iter().any(|l| l.contains("codex runs in the session")),
            "{said:?}"
        );
        assert!(
            h.w.sent().iter().all(|(pane, _)| *pane != codex),
            "{:?}",
            h.w.sent()
        );
        assert!(
            !h.w.calls().iter().any(|c| c.starts_with("rename-window")),
            "{:?}",
            h.w.calls()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_of_the_rows_window_gets_the_board_message_beside_a_claude_of_another_window() {
        let h = H::new();
        let home = |s: &str| {
            fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
            format!("{}/{s}", h.home())
        };
        let (row_dir, other) = (home("bsr"), home("dev"));
        let dev = h.w.pane("bsr", "dev", "zsh", Some(&other));
        let theirs = h.w.prog(dev, "claude", Some(&other));
        claude_files(&h, theirs, "busy", &other, &[]);
        let pane = h.w.pane("bsr", "claude", "zsh", Some(&row_dir));
        let own = h.w.panes.borrow().last().unwrap().pane_id.clone();
        h.w.prog(pane, "codex", Some(&row_dir));
        h.w.codex_screen.set(true);
        h.w.enter_works_on_screen.set(true);
        let row = || {
            with(
                board_cells("bsr", "aib:claude-code:catgpu"),
                2,
                text("claude"),
            )
        };
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (_, said) = wake_run(&h, row());
        assert_eq!(h.w.sent(), [(own, board_nudge(101, "catgpu"))], "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remote_control_on_in_another_window_does_not_cover_the_rows_claude() {
        let h = H::new();
        let (_, claude, _) = two_claude_windows(&h, "idle", &[]);
        for (pid, cwd) in h.w.procs.borrow().claudes() {
            let bridge = if pid == claude {
                json!(null)
            } else {
                json!("b1")
            };
            session_file(
                &h,
                pid,
                json!({"pid": pid, "cwd": cwd, "bridgeSessionId": bridge}),
            );
        }
        h.push(vec![with(rc_cells("bsr"), 2, text("claude"))]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr/claude")),
            (NO_RC_EXIT, NO_RC),
            "{said:?}"
        );
        assert!(
            said.iter()
                .any(|l| l.contains("claude runs in the row's window `claude` (pid")),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_check_is_not_passed_by_a_foreground_claude_of_another_window() {
        let h = H::new();
        let (_, claude, _) = two_claude_windows(&h, "idle", &[]);
        // the row's claude is in the background of its pane: the shell is in front again
        {
            let mut procs = h.w.procs.borrow_mut();
            let shell = procs.ppids[&claude];
            let shell = procs.procs.get_mut(&shell).unwrap();
            shell.tpgid = Some(shell.pgid);
            let pgid = shell.pgid;
            procs.procs.get_mut(&claude).unwrap().tpgid = Some(pgid);
        }
        h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, POSTCHECK_FAILED, "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("claude is not the foreground program of its pane")),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_wake_types_only_into_a_claude_of_the_rows_window() {
        for (window, woken) in [("claude", false), ("main", true)] {
            let h = H::new();
            let home = |s: &str| {
                fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
                format!("{}/{s}", h.home())
            };
            let (row_dir, other) = (home("bsr"), home("dev"));
            let pane = h.w.pane("bsr", "main", "zsh", Some(&other));
            let claude = h.w.prog(pane, "claude", Some(&other));
            claude_files(&h, claude, "idle", &other, &[compact_line(&h, "c-1", 60)]);
            if window == "claude" {
                let own = h.w.pane("bsr", "claude", "zsh", Some(&row_dir));
                h.w.prog(own, "codex", Some(&row_dir));
            }
            h.w.never_spawns.set(true);
            let row = with(wake_cells("bsr", None, None), 2, text(window));
            let (_, said) = wake_run(&h, row);
            assert_eq!(!h.w.sent().is_empty(), woken, "{window}: {said:?}");
            if !woken {
                assert!(h.w.keys().is_empty(), "{said:?}");
                assert_eq!(wake_actions(&h), ["skip:not-in-row-window"], "{said:?}");
            }
        }
    }

    /// The row `bsr` of window `claude`; `dev` and `ops` windows are there, no `claude` one, and
    /// somebody's claude runs in `dev`, in `their_dir` (`None`: it cannot be read).
    #[cfg(target_os = "linux")]
    fn a_claude_among_several_windows(h: &H, their_dir: Option<&str>) -> (u32, String) {
        for dir in ["bsr", "dev"] {
            fs::create_dir_all(h.tmp.path().join(format!("home/{dir}"))).unwrap();
        }
        let cwd = their_dir.map(|d| format!("{}/{d}", h.home()));
        let dev = h.w.pane("bsr", "dev", "zsh", cwd.as_deref());
        let theirs = h.w.prog(dev, "claude", cwd.as_deref());
        let id = h.w.panes.borrow().last().unwrap().pane_id.clone();
        h.w.pane("bsr", "ops", "zsh", None);
        (theirs, id)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_missing_window_is_opened_beside_a_claude_of_another_directory_among_several() {
        for restart in [false, true] {
            let h = H::new();
            let (theirs, dev) = a_claude_among_several_windows(&h, Some("dev"));
            claude_files(&h, theirs, "idle", &format!("{}/dev", h.home()), &[]);
            let row = with(cells("bsr", "~/bsr"), 2, text("claude"));
            h.push(vec![row.clone()]);
            h.push(vec![row]);
            let opts = if restart {
                restart_opts("me", "bsr")
            } else {
                Opts::default()
            };
            let (code, said) = h.run(&opts);
            assert_eq!(code, 0, "{restart}: {said:?}");
            assert!(
                h.w.calls().contains(&"new-window $1 claude".to_owned()),
                "{restart}: {:?}",
                h.w.calls()
            );
            assert!(
                !h.w.calls().iter().any(|c| c.starts_with("rename-window")),
                "{:?}",
                h.w.calls()
            );
            assert_eq!(h.w.sent().len(), 1, "{restart}: {said:?}");
            assert!(
                h.w.sent().iter().all(|(pane, _)| *pane != dev) && h.w.keys().is_empty(),
                "typed into another window: {said:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn among_several_windows_a_claude_of_the_rows_or_an_unreadable_directory_still_blocks() {
        for their_dir in [Some("bsr"), None] {
            let h = H::new();
            a_claude_among_several_windows(&h, their_dir);
            h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
            let (code, said) = h.run(&Opts::default());
            assert_eq!(
                (code, state(&said, "bsr/claude")),
                (3, "running-elsewhere"),
                "{their_dir:?}: {said:?}"
            );
            assert!(h.w.sent().is_empty(), "{said:?}");
            assert!(
                !h.w.calls().iter().any(|c| c.starts_with("new-window")),
                "{:?}",
                h.w.calls()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_showing_in_the_only_window_after_the_judgement_keeps_it_from_being_renamed() {
        let h = H::new();
        let dir = format!("{}/dev", h.home());
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(h.tmp.path().join("home/bsr")).unwrap();
        let pane = h.w.pane("bsr", "zsh", "zsh", None);
        // the reading `create_target` takes: the one after `judge_now`'s (panes, clients) and
        // its own `panes`
        let started = Cell::new(false);
        h.w.at_snapshot.replace(Some(Box::new(move |w: &W| {
            if !started.get() && w.calls().ends_with(&["clients".into(), "panes".into()]) {
                started.set(true);
                w.prog(pane, "claude", Some(&dir));
            }
        })));
        h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(h.w.claude_pids().len(), 1, "the claude was put there");
        assert_eq!(
            (code, state(&said, "bsr/claude")),
            (3, "running-elsewhere"),
            "{said:?}"
        );
        assert!(h.w.sent().is_empty() && h.w.keys().is_empty(), "{said:?}");
        assert!(
            !h.w.calls()
                .iter()
                .any(|c| c.starts_with("rename-window") || c.starts_with("new-window")),
            "{:?}",
            h.w.calls()
        );
    }

    /// A `node` process in front of `pane` whose hint names codex, as an nvm install's is.
    #[cfg(target_os = "linux")]
    fn node_codex(h: &H, pane: u32, cwd: &str) {
        let pid = h.w.prog(pane, "node", Some(cwd));
        h.w.hints.borrow_mut().insert(
            pid,
            "/x/bin/node /x/lib/node_modules/@openai/codex/bin/codex.js".to_owned(),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_node_codex_is_a_codex_to_the_judgement_and_to_the_window_takeover() {
        for window in ["zsh", "claude"] {
            let h = H::new();
            let dir = format!("{}/bsr", h.home());
            fs::create_dir_all(&dir).unwrap();
            let pane = h.w.pane("bsr", window, "zsh", Some(&dir));
            let theirs = h.w.panes.borrow()[0].pane_id.clone();
            node_codex(&h, pane, &dir);
            h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
            let (_, said) = h.run(&Opts::default());
            assert!(
                !h.w.calls().iter().any(|c| c.starts_with("rename-window")),
                "{:?}",
                h.w.calls()
            );
            assert!(h.w.sent().iter().all(|(p, _)| *p != theirs), "{said:?}");
            assert_eq!(
                said.iter()
                    .any(|l| l.contains("codex runs in the row's window `claude`")),
                window == "claude",
                "{said:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_is_reported_as_running_is_the_rows_windows_alone_where_it_names_one() {
        for (window, running) in [(Some("claude"), false), (None, true)] {
            let h = H::new();
            let dir = format!("{}/dev", h.home());
            fs::create_dir_all(&dir).unwrap();
            h.w.pane("bsr", "claude", "zsh", None);
            let dev = h.w.pane("bsr", "dev", "zsh", Some(&dir));
            let theirs = h.w.prog(dev, "claude", Some(&dir));
            claude_files(&h, theirs, "idle", &dir, &[]);
            let row = cells("bsr", "~/bsr");
            h.push(vec![match window {
                Some(w) => with(row, 2, text(w)),
                None => row,
            }]);
            h.run(&Opts::default());
            // the fake starts the row's claude where it typed: take it away again
            for pid in h.w.claude_pids() {
                if pid != theirs {
                    h.w.kill(pid);
                }
            }
            let told = reported(&h);
            assert_eq!(told.running, Some(running), "{window:?}: {told:?}");
            assert_eq!(told.pid, running.then_some(theirs), "{window:?}");
            assert_eq!(
                told.flag.as_deref(),
                (!running).then_some(DESIRED_NOT_RUNNING),
                "{window:?}"
            );
            assert_eq!(told.health.is_some(), running, "{window:?}: {told:?}");
        }
    }

    /// tmux's inbox inventory of the session `bsr` as its panes and processes are now.
    #[cfg(target_os = "linux")]
    fn inventory_now(h: &H) {
        h.w.inbox.replace(Some(h.w.inventory("bsr")));
    }

    /// The `dev` window's claude of `their_dir` and, with `own`, the row's window with its own:
    /// the dev claude's pid and pane, and the own pane.
    #[cfg(target_os = "linux")]
    fn board_windows(h: &H, their_dir: &str, own: bool) -> (u32, String, Option<String>) {
        let home = |s: &str| {
            fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
            format!("{}/{s}", h.home())
        };
        let (row_dir, other) = (home("bsr"), home(their_dir));
        let dev = h.w.pane("bsr", "dev", "zsh", Some(&other));
        let theirs = h.w.prog(dev, "claude", Some(&other));
        claude_files(h, theirs, "idle", &other, &[]);
        let dev_id = h.w.panes.borrow().last().unwrap().pane_id.clone();
        let own_id = own.then(|| {
            let pane = h.w.pane("bsr", "claude", "zsh", Some(&row_dir));
            let claude = h.w.prog(pane, "claude", Some(&row_dir));
            claude_files(h, claude, "idle", &row_dir, &[]);
            h.w.panes.borrow().last().unwrap().pane_id.clone()
        });
        h.w.never_spawns.set(true);
        inventory_now(h);
        (theirs, dev_id, own_id)
    }

    /// A binding of the pane `id` and the claude `pid` in it, pinned or learned.
    #[cfg(target_os = "linux")]
    fn bind(h: &H, id: &str, pid: u32, explicit: bool) {
        let p =
            h.w.panes
                .borrow()
                .iter()
                .find(|p| p.pane_id == id)
                .cloned()
                .unwrap();
        let cwd = h.w.procs.borrow().procs[&pid].cwd.clone().unwrap();
        let data = h.tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(
            crate::fleet_inbox::route::path(&data, "bsr"),
            json!({"explicit": explicit, "target": {
                "host": "me", "session": "bsr", "server": 4242, "created": 10,
                "session_id": p.session_id, "window_id": p.window_id, "pane": p.pane_id,
                "pane_pid": p.pane_pid, "program": "claude", "pid": pid, "cwd": cwd,
                "window": p.window,
            }})
            .to_string(),
        )
        .unwrap();
    }

    /// One watcher tick for the row `bsr` of window `claude`, after an ensure run that set the
    /// board's cursor: what the watcher said.
    #[cfg(target_os = "linux")]
    fn watched_tick(h: &H, prepare: impl FnOnce()) -> Vec<String> {
        let row = || with(board_cells("bsr", "aib:claude-code:bsr"), 2, text("claude"));
        let expected = read_cells(
            &[Value::Array(row())],
            &Allow::default(),
            &h.home(),
            Some("me"),
        )[0]
        .row()
        .unwrap();
        let inventory = h.w.inbox.replace(None);
        board_reply(h, vec![board_msg(100, "boss", "other")]);
        wake_run(h, row());
        // without an inventory that round routed nothing: the board's cursor is set here
        h.w.inbox.replace(inventory);
        prepare();
        board_reply(h, vec![board_msg(101, "boss", "bsr")]);
        board_receipt(h, Ok(Some(100)));
        h.push(vec![row()]);
        h.run(&Opts {
            inbox_tick: Some((expected, 100)),
            ..Default::default()
        })
        .1
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_watcher_neither_binds_nor_types_into_another_window_where_the_rows_is_gone() {
        for stale in [false, true] {
            let h = H::new();
            let (theirs, dev, _) = board_windows(&h, "bsr", false);
            let file = crate::fleet_inbox::route::path(&h.tmp.path().join("data"), "bsr");
            let said = watched_tick(&h, || {
                if stale {
                    bind(&h, &dev, theirs, false);
                }
            });
            assert!(said.join(" ").contains("no-candidate"), "{said:?}");
            assert!(h.w.sent().is_empty() && h.w.keys().is_empty(), "{said:?}");
            assert_eq!(file.exists(), stale, "{said:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_watcher_delivers_to_the_rows_window_and_elsewhere_only_to_a_pinned_pane() {
        for (their_dir, binding) in [
            ("bsr", None),
            ("dev", None),
            ("bsr", Some(false)),
            ("bsr", Some(true)),
        ] {
            let h = H::new();
            let (theirs, dev, own) = board_windows(&h, their_dir, true);
            let said = watched_tick(&h, || {
                if let Some(explicit) = binding {
                    bind(&h, &dev, theirs, explicit);
                }
            });
            let to = if binding == Some(true) {
                dev
            } else {
                own.unwrap()
            };
            let typed: Vec<String> = h.w.sent().into_iter().map(|(pane, _)| pane).collect();
            assert_eq!(typed, [to], "{their_dir} {binding:?}: {said:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_wake_goes_to_the_claude_of_the_rows_window_beside_another() {
        for (own, others, typed, skip) in [
            (1, 1, true, ""),
            (0, 1, false, "skip:not-in-row-window"),
            (2, 0, false, "skip:several-claudes"),
        ] {
            let h = H::new();
            watched(&h);
            h.w.server.set(true);
            h.boot_wakes.set(true);
            h.w.never_spawns.set(true);
            let dir = format!("{}/bsr", h.home());
            fs::create_dir_all(&dir).unwrap();
            let pane = h.w.pane("bsr", "claude", "zsh", Some(&dir));
            let id = h.w.panes.borrow().last().unwrap().pane_id.clone();
            let mut claudes = Vec::new();
            for _ in 0..own {
                claudes.push(h.w.prog(pane, "claude", Some(&dir)));
            }
            let dev = h.w.pane("bsr", "dev", "zsh", Some(&dir));
            for _ in 0..others {
                claudes.push(h.w.prog(dev, "claude", Some(&dir)));
            }
            for pid in &claudes {
                claude_files(&h, *pid, "idle", &dir, &[]);
            }
            // the row is `ok` at ensure's check only with its claude there: gone before the
            // wake where the case is one of none
            if own == 0 {
                let mine = h.w.prog(pane, "claude", Some(&dir));
                claude_files(&h, mine, "idle", &dir, &[]);
                let marker = h.marker();
                h.w.at_snapshot.replace(Some(Box::new(move |w: &W| {
                    if marker.exists() {
                        w.kill(mine);
                    }
                })));
            } else {
                works_after(&h, 1, "bsr", claudes[0]);
            }
            let row = with(wake_cells("bsr", None, Some(NOTIFY)), 2, text("claude"));
            let (_, said) = boot(&h, vec![row]);
            assert_eq!(!h.w.sent().is_empty(), typed, "{own}/{others}: {said:?}");
            if typed {
                assert!(h.w.sent().iter().all(|(p, _)| *p == id), "{:?}", h.w.sent());
            } else {
                assert!(
                    boot_actions(&h).iter().any(|a| a.contains(skip)),
                    "{own}/{others}: {:?} {said:?}",
                    boot_actions(&h)
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_below_the_panes_of_the_row_named_window_keeps_the_row_ok() {
        let h = H::new();
        let w = &h.w;
        // the row's window `claude`, its claude a grandchild through a wrapper; a claude
        // someone started by hand in the session's other window does not make the row
        // anything: only the row's window is its own
        let home = |s: &str| {
            fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
            h.tmp
                .path()
                .join(format!("home/{s}"))
                .to_string_lossy()
                .into_owned()
        };
        let p = w.pane("bsr", "claude", "zsh", Some(&home("bsr")));
        let wrapper = w.prog(p, "zcode", Some(&home("bsr")));
        w.prog(wrapper, "claude", Some(&home("bsr")));
        let dev = w.pane("bsr", "dev", "zsh", Some(&home("dev")));
        w.prog(dev, "claude", Some(&home("dev")));
        h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(states(&said), [("bsr/claude".to_owned(), "ok".to_owned())]);
        assert!(
            said.iter()
                .any(|l| l.contains("claude runs in the row's window `claude`")),
            "{said:?}"
        );
        assert!(
            h.w.keys().is_empty() && h.w.sent().is_empty(),
            "typed into a running session: {said:?}"
        );
        assert!(
            !h.w.calls()
                .iter()
                .any(|c| c.starts_with("rename-window") || c.starts_with("new-window")),
            "{:?}",
            h.w.calls()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn where_the_row_names_a_window_a_claude_of_another_window_of_its_session_is_not_its_claude() {
        // the row names window `claude`; it is not there, and a claude runs in another
        // window of the session -- someone started it by hand: it cannot be told apart
        // from this row's claude, so the row is not ok, nothing is typed into it and its
        // window is not reopened beside it either
        let h = H::new();
        let w = &h.w;
        let home = |s: &str| {
            fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
            h.tmp
                .path()
                .join(format!("home/{s}"))
                .to_string_lossy()
                .into_owned()
        };
        let dev = w.pane("bsr", "dev", "zsh", Some(&home("dev")));
        let claude = w.prog(dev, "claude", Some(&home("dev")));
        h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 3, "{said:?}");
        assert_eq!(
            states(&said),
            [("bsr/claude".to_owned(), "running-elsewhere".to_owned())]
        );
        let index = w.panes.borrow()[0].window_index;
        assert!(
            said.iter().any(|l| l.contains(&format!("pid {claude}"))
                && l.contains("the row's window `claude`")
                && l.contains(&format!("`tmux rename-window -t bsr:{index} claude`"))
                && l.contains("without `--window`")),
            "{said:?}"
        );
        assert!(
            h.w.keys().is_empty() && h.w.sent().is_empty(),
            "nothing was typed: {:?} {:?}",
            h.w.keys(),
            h.w.sent()
        );
        assert!(
            !h.w.calls()
                .iter()
                .any(|c| c.starts_with("rename-window") || c.starts_with("new-window")),
            "no window reopened: {:?}",
            h.w.calls()
        );
        // a claude of the row's own directory in another window is the same: a second
        // one is not started beside what may be this row's claude
        let h = H::new();
        let home = |s: &str| {
            fs::create_dir_all(h.tmp.path().join(format!("home/{s}"))).unwrap();
            h.tmp
                .path()
                .join(format!("home/{s}"))
                .to_string_lossy()
                .into_owned()
        };
        let dev = h.w.pane("bsr", "dev", "zsh", Some(&home("bsr")));
        h.w.prog(dev, "claude", Some(&home("bsr")));
        h.push(vec![with(cells("bsr", "~/bsr"), 2, text("claude"))]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr/claude"), h.w.sent().len()),
            (3, "running-elsewhere", 0),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_healthy_row_is_ok_not_running_elsewhere() {
        let h = H::new();
        // the row's directory is exactly where this session's claude runs: the host-level
        // check alone would call it a copy running elsewhere
        fs::create_dir_all(h.tmp.path().join("home/bsr")).unwrap();
        let p = h.w.pane("bsr", "0", "zsh", None);
        h.w.prog(
            p,
            "claude",
            Some(&h.tmp.path().join("home/bsr").to_string_lossy()),
        );
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, states(&said)[0].1.as_str(), h.w.sent().len()),
            (0, "ok", 0),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claude_in_the_same_directory_elsewhere_on_the_host_is_running_elsewhere() {
        let h = H::new();
        let (real, real2) = (h.tmp.path().join("real"), h.tmp.path().join("real2"));
        let link = h.tmp.path().join("link");
        fs::create_dir(&real).unwrap();
        fs::create_dir(&real2).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let p = h.w.pane("other", "0", "zsh", None);
        let pid = h.w.prog(p, "claude", Some(real.to_str().unwrap()));
        let pid2 = h.w.prog(p, "claude", Some(real2.to_str().unwrap()));
        h.push(vec![
            cells("link", link.to_str().unwrap()), // through a link
            with(
                cells("slash", &format!("{}/", real2.display())),
                4,
                text("Bsr's"),
            ), // a trailing slash
        ]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 3, "{said:?}");
        assert_eq!(
            states(&said),
            [
                ("link".to_owned(), "running-elsewhere".to_owned()),
                ("slash".to_owned(), "running-elsewhere".to_owned())
            ]
        );
        assert!(
            said[0].contains(&pid.to_string()) && said[0].contains("other"),
            "{said:?}"
        );
        assert!(said[1].contains(&pid2.to_string()), "{said:?}");
        assert!(h.w.sent().is_empty(), "a second copy of the conversation");
        assert!(!h.w.calls().iter().any(|c| c.starts_with("start-session")));
        // outside tmux altogether; and found by `~` expanded to this machine's home
        let h = H::new();
        fs::create_dir_all(h.tmp.path().join("home/w")).unwrap();
        let loose =
            h.w.claude_elsewhere(&h.tmp.path().join("home/w").to_string_lossy());
        h.push(my_rows(&["w"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "w"), h.w.sent().len()),
            (3, "running-elsewhere", 0),
            "{said:?}"
        );
        assert!(
            said[0].contains(&loose.to_string()) && said[0].contains("no tmux session"),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn someone_using_the_session_a_pane_in_mode_or_dead_and_a_hold_all_mean_leave_it() {
        let h = H::new();
        let w = &h.w;
        let now = h.now.get();
        w.pane("att", "0", "zsh", None);
        w.client("att", now - 60);
        w.flag("att", |p| p.attached = 1);
        w.pane("copy", "0", "zsh", None);
        w.flag("copy", |p| p.in_mode = true);
        w.pane("dead", "0", "zsh", None);
        w.flag("dead", |p| p.dead = true);
        w.pane("held", "0", "zsh", None);
        w.flag("held", |p| p.held = true);
        w.pane("plain", "0", "zsh", None);
        w.client("elsewhere", now); // someone in another session is nobody using these
        let rows = my_rows(&["att", "copy", "dead", "held", "plain"]);
        h.push(rows.clone());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 3, "{said:?}");
        let st = states(&said);
        let got: Vec<(&str, &str)> = st.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect();
        assert_eq!(
            got,
            [
                ("att", "attended"),
                ("copy", "busy"),
                ("dead", "busy"),
                ("held", "held"),
                ("plain", "started")
            ]
        );
        assert!(
            said[1].contains("copy-mode") && said[2].contains("dead"),
            "{said:?}"
        );
        assert_eq!(
            h.w.sent(),
            [("%5".to_owned(), expected(&h, &rows[4], "zsh"))]
        );
        // the log says the same, one line per row
        assert_eq!(
            fs::read_to_string(h.paths(&Opts::default()).log())
                .unwrap()
                .lines()
                .count(),
            5
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn attached_but_idle_for_more_than_15_minutes_is_still_filled() {
        let h = H::new();
        let now = h.now.get();
        h.w.pane("bsr", "0", "zsh", None);
        h.w.flag("bsr", |p| p.attached = 1);
        h.w.client("bsr", now - 16 * 60);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (0, "started", 1),
            "{said:?}"
        );
        // a quarter of an hour less and it is attended
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        h.w.flag("bsr", |p| p.attached = 1);
        h.w.client("bsr", h.now.get() - 14 * 60);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (3, "attended", 0),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn another_program_in_the_foreground_or_fish_is_busy_and_named() {
        let h = H::new();
        let p = h.w.pane("vim", "0", "bash", None);
        h.w.prog(p, "vim", None);
        h.w.pane("fish", "0", "fish", None);
        let p = h.w.pane("node", "0", "zsh", None);
        h.w.prog(p, "node", None);
        // a background job leaves the shell idle
        let p = h.w.pane("bg", "0", "zsh", None);
        let job = 1000 + h.w.id();
        h.w.proc(job, p, "sleep", job, p, None);
        h.push(my_rows(&["vim", "fish", "node", "bg"]));
        let (code, said) = h.run(&Opts::default());
        // busy needs a person, which is no error
        assert_eq!(code, 3, "{said:?}");
        let st = states(&said);
        let got: Vec<(&str, &str)> = st.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect();
        assert_eq!(
            got,
            [
                ("vim", "busy"),
                ("fish", "busy"),
                ("node", "busy"),
                ("bg", "started")
            ]
        );
        assert!(
            said[0].contains("vim") && said[1].contains("fish") && said[2].contains("node"),
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lost_default_socket_stops_the_whole_machine_and_a_named_one_is_no_loss() {
        let h = H::new();
        h.w.proc(9, 1, "tmux", 9, 9, None);
        h.w.procs
            .borrow_mut()
            .procs
            .get_mut(&9)
            .unwrap()
            .default_socket_tmux = true;
        h.w.default_socket.set(true);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.w.sent().len()), (1, 0), "{said:?}");
        assert!(said[0].contains("socket"), "{said:?}");
        assert_eq!(h.w.calls(), ["server"]);
        assert!(
            !h.paths(&Opts::default()).log().exists(),
            "nothing ran, so nothing is logged"
        );
        // a server started with -L (the integration tests) is not the default socket's
        h.w.default_socket.set(false);
        h.push(my_rows(&["bsr"]));
        assert_eq!((h.run(&Opts::default()).0, h.w.sent().len()), (0, 1));
        // no such process and no server: there is simply none yet
        let h = H::new();
        h.w.default_socket.set(true);
        h.push(my_rows(&["bsr"]));
        assert_eq!((h.run(&Opts::default()).0, h.w.sent().len()), (0, 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dry_run_types_nothing_and_writes_nothing() {
        let h = H::new();
        h.push(vec![
            cells("bsr", "~/work"),
            with(cells("bad", "~/w"), 4, text("-x")),
        ]);
        let o = Opts {
            boot: true,
            dry_run: true,
            no_marker: true,
            ..Opts::default()
        };
        let (code, said) = h.run(&o);
        let st = states(&said);
        let got: Vec<(&str, &str)> = st.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect();
        assert_eq!(
            (code, got.as_slice()),
            (1, [("bsr", "would-start"), ("bad", "invalid")].as_slice()),
            "{said:?}"
        );
        let typed = said.iter().find(|l| l.starts_with("bsr: ")).unwrap();
        assert!(
            typed.contains("would type")
                && typed.contains(&expected(&h, &cells("bsr", "~/work"), "bash")),
            "{said:?}"
        );
        // a dry run made no lock: it said so, and the file is not there
        assert!(said.iter().any(|l| l.contains("takes no lock")), "{said:?}");
        assert!(
            !h.runtime().join("claudecat").join(LOCK_FILE).exists(),
            "the lock file was made"
        );
        assert!(h.w.sent().is_empty(), "typed");
        assert_eq!(h.w.calls(), ["server"], "{:?}", h.w.calls());
        let paths = h.paths(&o);
        assert!(!paths.cache().exists() && !paths.state().exists() && !paths.log().exists());
        assert!(!h.marker().exists(), "boot was not done");
        assert_eq!((h.pushes.get(), h.reads.get()), (0, 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_target_is_judged_again_right_before_typing() {
        // a client starts typing in the session between the judgement and the keys
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        h.w.later_clients.borrow_mut().push(vec![]);
        h.w.later_clients.borrow_mut().push(vec![Client {
            session: "bsr".to_owned(),
            activity: h.now.get(),
            window_id: None,
        }]);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (3, "attended", 0),
            "{said:?}"
        );
        // claude comes up in the same directory elsewhere
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let before = h.w.procs.borrow().clone();
        h.w.claude_elsewhere(&h.tmp.path().join("home/bsr").to_string_lossy());
        fs::create_dir_all(h.tmp.path().join("home/bsr")).unwrap();
        h.w.later_procs.borrow_mut().push(before);
        // the second reading, right before the keys, shows it
        h.w.later_procs
            .borrow_mut()
            .push(h.w.procs.borrow().clone());
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (3, "running-elsewhere", 0),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn keys_are_never_sent_a_third_time_after_two_failures_until_the_row_the_boot_or_retry_changes()
    {
        let h = H::new();
        let row = cells("bsr", "~/work");
        // nothing the keys could bring up
        h.w.never_spawns.set(true);
        let mut sent = 0;
        for failure in [1u32, 2] {
            h.push(vec![row.clone()]);
            let (code, said) = h.run(&Opts::default());
            sent += 1;
            assert_eq!(
                (code, state(&said, "bsr"), h.w.sent().len() as u32),
                (1, "failed", sent),
                "{said:?}"
            );
            assert!(said[0].contains(&format!("failure {failure}")), "{said:?}");
            let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
            assert_eq!(
                saved
                    .rows
                    .values()
                    .next()
                    .unwrap()
                    .last_start_cause
                    .as_deref(),
                Some("start not confirmed"),
                "{saved:?}"
            );
            assert_eq!(
                h.clock.0.get() - h.now.get(),
                30,
                "waited the whole 30 s for claude"
            );
            h.later();
        }
        h.push(vec![row.clone()]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len() as u32),
            (1, "failed", 2),
            "{said:?}"
        );
        assert!(
            said[0].contains("twice") && said[0].contains("--retry bsr"),
            "{said:?}"
        );
        assert!(
            said[0].contains("; last start: start not confirmed"),
            "{said:?}"
        );
        assert!(
            said.iter().any(|l| l
                == "  bsr failed: claude is not running in the pane (ensure: failed); last start: start not confirmed"),
            "{said:?}"
        );
        // the row changed: its `updated_at` is another key
        let changed = with(row.clone(), 9, text("2026-11-29T01:00:00Z"));
        h.push(vec![changed.clone()]);
        assert_eq!((h.run(&Opts::default()).0, h.w.sent().len()), (1, 3));
        h.push(vec![changed.clone()]);
        h.run(&Opts::default());
        h.push(vec![changed.clone()]);
        assert_eq!(
            (h.run(&Opts::default()).0, h.w.sent().len()),
            (1, 4),
            "the second failure of the new key"
        );
        h.push(vec![changed.clone()]);
        assert_eq!(
            (h.run(&Opts::default()).0, h.w.sent().len()),
            (1, 4),
            "stopped again"
        );
        // --retry lifts it for that session
        h.push(vec![changed.clone()]);
        let o = Opts {
            retry: Some("bsr".into()),
            ..Opts::default()
        };
        assert_eq!((h.run(&o).0, h.w.sent().len()), (1, 5));
        // another boot is a clean slate: the stop was for one boot
        h.push(vec![changed]);
        let o = Opts {
            new_boot: true,
            ..Opts::default()
        };
        assert_eq!((h.run(&o).0, h.w.sent().len()), (1, 6));
        assert_ne!(
            *h.runtime.borrow(),
            "run",
            "another runtime directory, another boot"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn flapping_stops_the_restarts_until_an_hour_has_passed() {
        let h = H::new();
        let rows = my_rows(&["bsr"]);
        for _ in 0..3 {
            h.w.spawns.borrow_mut().push(None);
            h.push(rows.clone());
            let (code, said) = h.run(&Opts::default());
            assert_eq!(
                (code, state(&said, "bsr"), h.w.sent().len() as u32),
                (0, "started", h.w.sent().len() as u32),
                "{said:?}"
            );
            for pid in h.w.claude_pids() {
                h.w.kill(pid);
            }
            h.later();
        }
        assert_eq!(h.w.sent().len(), 3);
        h.push(rows.clone());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (1, "flapping", 3),
            "{said:?}"
        );
        h.push(rows.clone());
        assert_eq!(h.run(&Opts::default()).0, 1, "still flapping");
        assert_eq!(h.w.sent().len(), 3);
        // an hour later the starts are no longer within the hour
        h.now.set(h.now.get() + 3601);
        h.w.spawns.borrow_mut().push(None);
        h.push(rows);
        assert_eq!((h.run(&Opts::default()).0, h.w.sent().len()), (0, 4));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_missing_its_claude_for_an_hour_becomes_an_error_whatever_keeps_it() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let rows = my_rows(&["bsr"]);
        for (minutes, code) in [(0, 3), (30, 3), (31, 1), (10, 1)] {
            h.now.set(h.now.get() + minutes * 60);
            h.w.clients.borrow_mut().clear();
            h.w.client("bsr", h.now.get() - 60);
            h.push(rows.clone());
            let (got, said) = h.run(&Opts::default());
            assert_eq!(
                (got, state(&said, "bsr")),
                (code, "attended"),
                "{minutes} min: {said:?}"
            );
            if code == 1 {
                assert!(said[0].contains("an hour"), "{said:?}");
            }
        }
        assert!(h.w.sent().is_empty());
        // running again clears it
        let p = h.w.panes.borrow()[0].pane_pid;
        h.w.prog(p, "claude", None);
        h.push(rows);
        assert_eq!(h.run(&Opts::default()).0, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_untrusted_directory_is_not_typed() {
        let h = H::new();
        let paths = h.paths(&Opts::default());
        fs::write(&paths.claude_json, r#"{"projects":{}}"#).unwrap();
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (3, "untrusted", 0),
            "{said:?}"
        );
        assert!(said[0].contains("trust"), "{said:?}");
        assert!(
            h.w.calls().iter().all(|c| !c.starts_with("start-session")),
            "not even an empty session"
        );
    }

    #[test]
    fn trust_is_inherited_from_an_ancestor_and_a_file_that_cannot_be_read_is_reported_not_guessed()
    {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join(".claude.json");
        fs::write(&file, r#"{"projects":{"/a/b":{"hasTrustDialogAccepted":true},"/x/y":{"hasTrustDialogAccepted":false}}}"#).unwrap();
        assert_eq!(trust(&file, Path::new("/a/b")), Trust::Trusted);
        assert_eq!(
            trust(&file, Path::new("/a/b/c/d")),
            Trust::Trusted,
            "inherited"
        );
        assert_eq!(
            trust(&file, Path::new("/a")),
            Trust::Untrusted,
            "not downwards"
        );
        assert_eq!(trust(&file, Path::new("/x/y/z")), Trust::Untrusted);
        assert_eq!(trust(&file, Path::new("/nowhere")), Trust::Untrusted);
        assert_eq!(
            trust(&t.path().join("absent"), Path::new("/a")),
            Trust::Untrusted,
            "never trusted anywhere"
        );
        for unknown in [
            "not json",
            "[]",
            r#"{"projects":[]}"#,
            r#"{"projects":{"/a":"yes"}}"#,
            r#"{"projects":{"/a":{"hasTrustDialogAccepted":"true"}}}"#,
        ] {
            fs::write(&file, unknown).unwrap();
            assert!(
                matches!(trust(&file, Path::new("/a")), Trust::Unknown(_)),
                "{unknown}"
            );
        }
    }

    /// The file of the test above, unreadable: typed all the same, and said so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_trust_that_cannot_be_read_is_typed_into_all_the_same_and_said() {
        let h = H::new();
        let paths = h.paths(&Opts::default());
        fs::create_dir_all(&paths.claude_json).unwrap();
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (0, "started", 1),
            "{said:?}"
        );
        assert!(said[0].contains("trust-unknown"), "{said:?}");
        assert_eq!(
            fs::read_dir(&paths.claude_json).unwrap().count(),
            0,
            "claudecat does not write the file"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_that_breaks_a_rule_or_leaves_the_allowlist_is_invalid_and_nothing_is_typed_for_it() {
        let h = H::new();
        h.push(vec![
            with(cells("dash", "~/a"), 4, text("-x")),     // 3.1
            with(cells("wrap", "~/b"), 6, text("zcode")),  // 4.6: not in this machine's allowlist
            with(cells("ctl", "~/c"), 4, text("a\u{3}b")), // a control character
            cells("fine", "~/d"),
        ]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 1, "{said:?}");
        let st = states(&said);
        let got: Vec<(&str, &str)> = st.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect();
        assert_eq!(
            got,
            [
                ("dash", "invalid"),
                ("wrap", "invalid"),
                ("ctl", "invalid"),
                ("fine", "started")
            ]
        );
        assert!(
            said[0].contains("name must not start with -")
                && said[1].contains("allowlist")
                && said[2].contains("control"),
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 1);
        // invalid rows are kept in the copy as they came, and stay invalid when read back
        let cache = read_cache(&h.paths(&Opts::default()).cache()).unwrap();
        assert_eq!(cache.rows.len(), 4);
        let again = read_cells(
            &cache
                .rows
                .iter()
                .map(|c| Value::Array(c.clone()))
                .collect::<Vec<_>>(),
            &Allow::default(),
            &h.home(),
            Some("me"),
        );
        assert_eq!(again.iter().filter(|l| l.state == "invalid").count(), 3);
        assert!(again
            .iter()
            .all(|l| l.state != "invalid" || l.row().is_none()));
        // read back from the copy alone (Turso is down): still invalid, still not typed
        h.push_err();
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.w.sent().len()), (1, 1), "{said:?}");
        assert_eq!(state(&said, "wrap"), "invalid");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_window_that_does_not_start_with_a_letter_or_that_is_duplicated_is_invalid() {
        let h = H::new();
        let w = &h.w;
        w.pane("num", "0", "zsh", None);
        w.flag("num", |p| p.window = "1win".to_owned());
        w.pane("dup", "0", "zsh", None);
        w.pane("dup", "claude", "zsh", None);
        w.pane("dup", "claude", "zsh", None);
        w.pane("one", "0", "zsh", None);
        w.pane("one", "claude", "zsh", None);
        w.pane("one", "claude2", "zsh", None);
        h.push(vec![
            with(cells("num", "~/n"), 2, text("1win")),
            with(cells("dup", "~/d"), 2, text("claude")),
            with(cells("one", "~/o"), 2, text("claude")),
        ]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 1, "{said:?}");
        let st = states(&said);
        let got: Vec<(&str, &str)> = st.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect();
        assert_eq!(
            got,
            [
                ("num/1win", "invalid"),
                ("dup/claude", "invalid"),
                ("one/claude", "started")
            ]
        );
        assert!(
            said[0].contains("letter") && said[1].contains("two windows"),
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(
            h.w.sent()[0].0,
            "%6",
            "typed into the one pane of that window"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn when_turso_cannot_be_read_the_copy_is_used_while_it_is_a_week_old_at_most() {
        let h = H::new();
        let paths = h.paths(&Opts::default());
        let rows = my_rows(&["bsr"]);
        write_cache(
            &paths.cache(),
            &Cache {
                fetched_at: h.now.get() - 7 * 86400,
                rows: rows.clone(),
            },
        )
        .unwrap();
        h.push_err();
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.reads.get()),
            (0, "started", 1),
            "one attempt without --boot: {said:?}"
        );
        assert_eq!(
            read_cache(&paths.cache()).unwrap().fetched_at,
            h.now.get() - 7 * 86400,
            "the copy is not rewritten from a failed read"
        );
        // a day older: nothing
        let h = H::new();
        let paths = h.paths(&Opts::default());
        write_cache(
            &paths.cache(),
            &Cache {
                fetched_at: h.now.get() - 8 * 86400,
                rows: rows.clone(),
            },
        )
        .unwrap();
        h.push_err();
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, h.w.sent().len(), h.w.calls().len()),
            (1, 0, 0),
            "{said:?}"
        );
        assert!(
            said[0].contains("7 days") || said[0].contains("week"),
            "{said:?}"
        );
        // no copy at all: nothing
        let h = H::new();
        h.push_err();
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, h.w.sent().len(), h.w.calls().len()),
            (1, 0, 0),
            "{said:?}"
        );
        assert!(said[0].contains("cannot reach Turso"), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boot_asks_turso_again_for_a_minute_and_keeps_even_an_empty_answer() {
        let h = H::new();
        let row = cells("bsr", "~/work");
        h.push_err();
        h.push_err();
        h.push(vec![row.clone()]);
        let (code, said) = h.run(&Opts {
            boot: true,
            ..Opts::default()
        });
        assert_eq!((code, h.reads.get()), (0, 3), "{said:?}");
        assert_eq!(
            h.clock.0.get() - h.now.get(),
            5 + 5 + 120 + 5,
            "asked again every 5 s, the wait for a tmux session, then for the pane set"
        );
        assert_eq!(
            read_cache(&h.paths(&Opts::default()).cache()).unwrap().rows,
            vec![row]
        );
        // nobody answered for a minute, three times over, and there is no copy: nothing, and the
        // boot ensure has finished
        let h = H::new();
        let (code, said) = h.run(&Opts {
            boot: true,
            no_marker: true,
            ..Opts::default()
        });
        assert_eq!(
            (code, h.reads.get(), h.w.calls().len()),
            (1, 3 * 13, 0),
            "{said:?}"
        );
        assert_eq!(h.clock.0.get() - h.now.get(), 3 * 60 + 2 * 60);
        assert!(!h.paths(&Opts::default()).cache().exists() && h.marker().exists());
        // no rows is an answer, kept as one; and the boot is done
        let h = H::new();
        h.push(vec![]);
        assert_eq!(
            h.run(&Opts {
                boot: true,
                no_marker: true,
                ..Opts::default()
            })
            .0,
            0
        );
        let cache = read_cache(&h.paths(&Opts::default()).cache()).unwrap();
        assert_eq!((cache.fetched_at, cache.rows.len()), (h.now.get(), 0));
        assert!(h.marker().exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_ensure_without_boot_does_nothing_until_boot_is_done_or_a_quarter_of_an_hour_passed() {
        let h = H::new();
        let o = Opts {
            no_marker: true,
            ..Opts::default()
        };
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&o);
        assert_eq!(
            (code, h.w.sent().len(), h.w.calls().len()),
            (0, 0, 0),
            "{said:?}"
        );
        assert!(said[0].contains("boot"), "{said:?}");
        assert!(!h.paths(&o).log().exists() && h.pushes.get() == 0);
        // after a quarter of an hour it goes ahead, marker or not
        h.now.set(h.now.get() + 16 * 60);
        h.push(my_rows(&["bsr"]));
        assert_eq!((h.run(&o).0, h.w.sent().len()), (0, 1));
        // with the marker it goes ahead at once
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        assert_eq!(h.run(&Opts::default()).0, 0);
        assert_eq!(h.w.sent().len(), 1);
    }

    #[test]
    fn the_boot_identity_is_the_creation_time_of_the_runtime_dir() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ida, ta) = boot_identity(a.path()).unwrap();
        let (idb, tb) = boot_identity(b.path()).unwrap();
        assert_ne!(ida, idb);
        assert_eq!(boot_identity(a.path()).unwrap(), (ida.clone(), ta));
        assert!(
            ta.abs_diff(crate::gate::unix_now()) < 60 && tb.abs_diff(crate::gate::unix_now()) < 60,
            "made now"
        );
        let _ = idb;
        assert!(boot_identity(&a.path().join("nowhere")).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boot_starts_the_temporary_session_closes_it_last_and_marks_boot_done() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let booted = Opts {
            boot: true,
            no_marker: true,
            ..Opts::default()
        };
        assert!(!h.marker().exists());
        let (code, said) = h.run(&booted);
        assert_eq!(code, 0, "{said:?}");
        let calls = h.w.calls();
        // the wait for a session (a listing every second for 120 s), then as before
        assert!(calls[..121].iter().all(|c| c == "panes"), "{calls:?}");
        assert_eq!(
            &calls[121..123],
            ["server", "start-session claudecat-boot"],
            "{calls:?}"
        );
        assert_eq!(
            calls.last().map(String::as_str),
            Some("kill-session claudecat-boot"),
            "closed last: {calls:?}"
        );
        assert!(h.marker().exists());
        assert_eq!(
            h.clock.0.get() - h.now.get(),
            120 + 5,
            "waited for a session, then for the pane set to be stable"
        );
        assert_eq!(h.w.sent().len(), 1);
        // a second --boot finds the server up: no temporary session, no closing
        let until = calls.len();
        h.push(my_rows(&["bsr"]));
        assert_eq!(h.run(&booted).0, 0);
        let calls = h.w.calls();
        assert_eq!(&calls[until..until + 2], ["panes", "server"], "{calls:?}");
        assert!(
            !calls[until..].iter().any(|c| c.contains("claudecat-boot")),
            "{calls:?}"
        );
        // the marker is not written in a dry run
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn when_the_scope_cannot_start_the_server_nothing_is_started_and_the_exit_is_1() {
        let h = H::new();
        h.w.start_fails.set(true);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts {
            boot: true,
            no_marker: true,
            ..Opts::default()
        });
        assert_eq!((code, h.w.sent().len()), (1, 0), "{said:?}");
        assert!(
            said[0].contains("systemd-run") && said[0].contains("scope"),
            "{said:?}"
        );
        let mut calls = h.w.calls();
        calls.retain(|c| c != "panes");
        assert_eq!(
            calls,
            ["server", "start-session claudecat-boot"].repeat(3),
            "no direct start, no row touched, in any of the three attempts"
        );
        assert!(h.marker().exists(), "the boot ensure has finished");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boot_waits_for_tmpfiles_and_goes_on_after_a_minute() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let o = Opts {
            boot: true,
            ..Opts::default()
        };
        assert_eq!(h.run(&o).0, 0);
        assert_eq!(h.systemd.polls.get(), 0, "no systemd: nothing to wait for");
        let mut h = H::new();
        h.systemd.present = true;
        h.systemd.active_after.set(3);
        h.push(my_rows(&["bsr"]));
        assert_eq!(h.run(&o).0, 0);
        assert_eq!(
            (h.systemd.polls.get(), h.clock.0.get() - h.now.get()),
            (3, 2 + 120 + 5)
        );
        let mut h = H::new();
        h.systemd.present = true;
        h.systemd.active_after.set(usize::MAX);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&o);
        assert_eq!(
            (code, state(&said, "bsr"), h.clock.0.get() - h.now.get()),
            (0, "started", 60 + 120 + 5),
            "goes on: {said:?}"
        );
        assert!(
            said.iter().any(|l| l.contains("systemd-tmpfiles-setup")),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disabled_rows_are_left_alone_unless_included() {
        let h = H::new();
        let rows = vec![
            with(
                cells("off", "~/a"),
                8,
                json!({"type": "integer", "value": "0"}),
            ),
            cells("on", "~/b"),
        ];
        h.push(rows.clone());
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.w.sent().len()), (0, 1), "{said:?}");
        assert_eq!(state(&said, "off"), "disabled");
        assert_eq!(h.w.sent()[0].0, "%1", "only the enabled row");
        h.push(rows);
        let (code, said) = h.run(&Opts {
            include_disabled: true,
            ..Opts::default()
        });
        assert_eq!((code, state(&said, "off")), (0, "started"), "{said:?}");
        assert_eq!(h.w.sent().len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hold_and_release_set_the_sessions_option_and_retry_lifts_a_stop() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let hold = |s: &str| Opts {
            hold: Some(s.to_owned()),
            ..Opts::default()
        };
        let release = |s: &str| Opts {
            release: Some(s.to_owned()),
            ..Opts::default()
        };
        assert_eq!(h.run(&hold("bsr")).0, 0);
        assert_eq!(h.w.calls(), ["panes", "hold on $1"]);
        assert!(h.w.panes.borrow()[0].held);
        assert_eq!(
            (h.reads.get(), h.pushes.get()),
            (0, 0),
            "no Turso and no push for a hold"
        );
        assert_eq!(h.run(&release("bsr")).0, 0);
        assert_eq!(h.w.calls()[2..], ["panes", "hold off $1"]);
        assert!(!h.w.panes.borrow()[0].held);
        assert_eq!(h.run(&hold("nobody")).0, 1, "no such session");
        assert_eq!(h.run(&release("nobody")).0, 1);
        // a held session is not filled; released, it is
        h.run(&hold("bsr"));
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (0, "held", 0),
            "{said:?}"
        );
        assert!(said[0].contains("--release bsr"), "{said:?}");
        h.run(&release("bsr"));
        h.push(my_rows(&["bsr"]));
        assert_eq!(h.run(&Opts::default()).0, 0);
        assert_eq!(h.w.sent().len(), 1);
    }

    #[test]
    fn the_log_rotates_at_one_megabyte_keeping_one_old_file() {
        let h = H::new();
        let log = h.paths(&Opts::default()).log();
        let old = "{\"old\":1}\n".repeat(110_000);
        assert!(old.len() as u64 > LOG_MAX_BYTES);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, &old).unwrap();
        append_log(&log, "{\"a\":1}").unwrap();
        assert_eq!(
            fs::read_to_string(log.with_extension("log.1")).unwrap(),
            old
        );
        assert_eq!(fs::read_to_string(&log).unwrap(), "{\"a\":1}\n");
        append_log(&log, "{\"b\":2}").unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "{\"a\":1}\n{\"b\":2}\n");
        assert_eq!(
            fs::read_to_string(log.with_extension("log.1")).unwrap(),
            old,
            "not rotated again"
        );
        assert_eq!(mode(&log), 0o600);
        // a second rotation replaces the old file: one is kept
        fs::write(&log, &old).unwrap();
        append_log(&log, "{\"c\":3}").unwrap();
        assert_eq!(
            fs::read_to_string(log.with_extension("log.1")).unwrap(),
            old
        );
    }

    #[test]
    fn the_exit_is_0_3_or_1_by_what_the_rows_came_to() {
        let row = |s: &'static str, long: bool| RowOutcome {
            session: "s".to_owned(),
            window: None,
            state: s,
            detail: String::new(),
            long_missing: long,
            typed: false,
            attempted: false,
            wake: None,
            started: None,
            died_after_start: false,
            last_start_cause: None,
            failed_twice: false,
        };
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(
            exit_code(&[row(OK, false), row(STARTED, false), row(HELD, false)]),
            0
        );
        assert_eq!(
            exit_code(&[
                row(OK, false),
                row(BUSY, false),
                row(ATTENDED, false),
                row(ELSEWHERE, false),
                row(UNTRUSTED, false)
            ]),
            3
        );
        for error in [FAILED, FLAPPING, INVALID] {
            assert_eq!(
                exit_code(&[row(OK, false), row(ATTENDED, false), row(error, false)]),
                1,
                "{error}"
            );
        }
        assert_eq!(
            exit_code(&[row(OK, false), row(ATTENDED, true)]),
            1,
            "missing for an hour is an error"
        );
        assert_eq!(exit_code(&[row(HELD, true)]), 1);
    }

    #[test]
    fn the_report_tells_each_desired_session_from_the_copy_the_panes_and_the_state() {
        let h = H::new();
        let w = &h.w;
        let p = w.pane("ok", "0", "zsh", None);
        w.prog(p, "claude", Some("/w/ok"));
        w.pane("att", "0", "zsh", None);
        w.client("att", h.now.get() - 60);
        w.pane("idle", "0", "zsh", None);
        w.pane("held", "0", "zsh", None);
        w.flag("held", |p| p.held = true);
        w.pane("fish", "0", "fish", None);
        let p = w.pane("other", "0", "zsh", None);
        // a claude's directory is there, and named as the system names it (canonical, as /proc
        // reads a cwd): which is not the text of a temporary directory on a Mac, `/var/…`
        let elsewhere = h.tmp.path().join("home/else");
        fs::create_dir(&elsewhere).unwrap();
        w.prog(
            p,
            "claude",
            Some(&fs::canonicalize(&elsewhere).unwrap().to_string_lossy()),
        );
        w.pane("gone", "0", "zsh", None); // failed twice: the state says so
        let rows: Vec<Vec<Value>> = [
            cells("ok", "~/ok"),
            cells("att", "~/att"),
            cells("idle", "~/idle"),
            cells("held", "~/held"),
            cells("fish", "~/fish"),
            cells("else", "~/else"),
            with(
                cells("off", "~/off"),
                8,
                json!({"type":"integer","value":"0"}),
            ),
            with(cells("bad", "~/bad"), 4, text("-x")),
            with(cells("alien", "~/x"), 0, text("another-host")),
            cells("gone", "~/gone"),
        ]
        .to_vec();
        let paths = h.paths(&Opts::default());
        write_cache(
            &paths.cache(),
            &Cache {
                fetched_at: h.now.get(),
                rows: rows.clone(),
            },
        )
        .unwrap();
        let mut state = StateFile {
            boot: boot_identity(paths.runtime_dir.as_ref().unwrap())
                .unwrap()
                .0,
            rows: BTreeMap::new(),
            boards: BTreeMap::new(),
            boot_woken: BTreeSet::new(),
            boot_left: BTreeMap::new(),
            remind_left: BTreeMap::new(),
            boot_moved: BTreeSet::new(),
            unreached: BTreeMap::new(),
            reach: BTreeMap::new(),
        };
        state.rows.insert(
            StateFile::key("gone", None, "2026-11-29T00:00:00Z"),
            RowState {
                failures: 2,
                last_result: Some("failed".to_owned()),
                ..RowState::default()
            },
        );
        state.save(&paths.state()).unwrap();
        assert_eq!(mode(&paths.state()), 0o600);
        assert_eq!(
            StateFile::load(&paths.state(), &state.boot),
            state,
            "read back as written"
        );
        assert!(
            StateFile::load(&paths.state(), "another-boot")
                .rows
                .is_empty(),
            "another boot starts clean"
        );
        let view = || Ok((w.panes.borrow().clone(), w.clients.borrow().clone()));
        let report = |view: Result<(Vec<Pane>, Vec<Client>), String>| {
            desired_sessions(
                &paths.cache(),
                &paths.state(),
                &paths.claude_sessions,
                &Allow::default(),
                &h.home(),
                Some("me"),
                &FakeProc(Rc::clone(w)),
                view,
                h.now.get(),
                600,
            )
        };
        let (told, _) = report(view()).unwrap();
        assert_eq!(
            told.iter()
                .map(|d| (d.session.as_str(), d.state.as_str()))
                .collect::<Vec<_>>(),
            [
                ("ok", "ok"),
                ("att", "attended"),
                ("idle", "missing"),
                ("held", "held"),
                ("fish", "busy"),
                ("else", "running-elsewhere"),
                ("off", "disabled"),
                ("bad", "invalid"),
                ("gone", "failed")
            ],
            "this host's rows only"
        );
        assert_eq!(
            (told[0].enabled, told[6].enabled, told[0].window.clone()),
            (true, false, None)
        );
        assert_eq!(
            miss_count(&told),
            4,
            "missing, failed, attended and running elsewhere"
        );
        // what cannot be told is an error, never a zero
        assert!(report(Err("timed out".to_owned())).is_err());
        let gone = paths.cache().join("absent");
        assert!(desired_sessions(
            &gone,
            &paths.state(),
            &paths.claude_sessions,
            &Allow::default(),
            &h.home(),
            Some("me"),
            &FakeProc(Rc::clone(w)),
            view(),
            h.now.get(),
            600,
        )
        .is_err());
        assert_eq!(miss_count(&[]), 0);
    }

    /// The report next to the desired state: what actually runs on each row's session — a
    /// disabled row's too, never an unreadable one's — and the claudes beyond the desired list.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_report_tells_what_actually_runs_and_what_runs_beyond_the_list() {
        let h = H::new();
        let w = &h.w;
        // a row's claude, with Claude Code's own file of it
        let p = w.pane("run", "0", "zsh", Some(&format!("{}/run", h.home())));
        let run_pid = w.prog(p, "claude", Some(&format!("{}/run", h.home())));
        session_file(
            &h,
            run_pid,
            json!({"pid": run_pid, "status": "busy", "statusUpdatedAt": (h.now.get() - 30) * 1000}),
        );
        // a disabled row whose claude runs there all the same (the case that began this)
        let p = w.pane("off", "0", "zsh", Some(&format!("{}/off", h.home())));
        let off_pid = w.prog(p, "claude", Some(&format!("{}/off", h.home())));
        // an enabled row with nothing below its panes, and one that cannot be read at all
        w.pane("idle", "0", "zsh", None);
        // a claude in a tmux session no row names
        let p = w.pane("stray", "0", "zsh", None);
        let stray_pid = w.prog(p, "claude", Some(&format!("{}/stray", h.home())));
        session_file(
            &h,
            stray_pid,
            json!({"pid": stray_pid, "status": "waiting", "statusUpdatedAt": (h.now.get() - 90) * 1000}),
        );
        // and one below no pane at all: no fleet session
        w.claude_elsewhere(&format!("{}/plain", h.home()));
        let rows: Vec<Vec<Value>> = [
            cells("run", "~/run"),
            with(
                cells("off", "~/off"),
                8,
                json!({"type":"integer","value":"0"}),
            ),
            cells("idle", "~/idle"),
            with(cells("bad", "~/bad"), 4, text("-x")),
        ]
        .to_vec();
        let paths = h.paths(&Opts::default());
        write_cache(
            &paths.cache(),
            &Cache {
                fetched_at: h.now.get(),
                rows,
            },
        )
        .unwrap();
        let (panes, clients) = (w.panes.borrow().clone(), w.clients.borrow().clone());
        let (told, undesired) = desired_sessions(
            &paths.cache(),
            &paths.state(),
            &paths.claude_sessions,
            &Allow::default(),
            &h.home(),
            Some("me"),
            &FakeProc(Rc::clone(w)),
            Ok((panes, clients)),
            h.now.get(),
            600,
        )
        .unwrap();
        let of = |session: &str| told.iter().find(|d| d.session == session).unwrap();
        // the enabled row whose claude runs: told of it, and no flag
        assert_eq!(
            (
                of("run").running,
                of("run").pid,
                of("run").activity_at.as_deref(),
                of("run").health.as_deref(),
                of("run").flag.as_deref()
            ),
            (
                Some(true),
                Some(run_pid),
                Some(rfc3339_utc(h.now.get() - 30).as_str()),
                Some("busy"),
                None
            )
        );
        // the disabled row whose claude runs there: running-not-desired
        assert_eq!(
            (
                of("off").state.as_str(),
                of("off").running,
                of("off").pid,
                of("off").flag.as_deref()
            ),
            (
                "disabled",
                Some(true),
                Some(off_pid),
                Some(RUNNING_NOT_DESIRED)
            )
        );
        // the enabled row with nothing below its panes: desired-not-running
        assert_eq!(
            (
                of("idle").running,
                of("idle").pid,
                of("idle").flag.as_deref(),
                of("idle").health.clone()
            ),
            (Some(false), None, Some(DESIRED_NOT_RUNNING), None)
        );
        // a row that cannot be read: nothing actual is told of it
        assert_eq!(
            (
                of("bad").running,
                of("bad").pid,
                of("bad").activity_at.as_deref(),
                of("bad").health.as_deref(),
                of("bad").flag.as_deref()
            ),
            (None, None, None, None, None)
        );
        // the claude in the session no row names is the one finding beyond the list; the one
        // below no pane is not, and neither is any row's own
        assert_eq!(
            undesired,
            vec![UndesiredSession {
                question: None,
                tmux: "stray".to_owned(),
                pid: stray_pid,
                cwd: Some(format!("{}/stray", h.home())),
                running: true,
                activity_at: Some(rfc3339_utc(h.now.get() - 90)),
                session_id: None,
                health: Some("dialog".to_owned()),
                health_unknown: None,
                flag: RUNNING_NOT_DESIRED.to_owned(),
                variant: None,
                model: None,
            }]
        );
    }

    // ---- what the review of batch 2 found ----

    fn uid_str() -> String {
        // SAFETY: `geteuid` has no preconditions.
        unsafe { libc::geteuid() }.to_string()
    }

    fn refusal(h: &H, code: i32, said: &[String], why: &str) {
        assert_eq!(code, 1, "{why}: {said:?}");
        assert!(
            said.iter().any(|l| l.contains("XDG_RUNTIME_DIR")),
            "{why}: {said:?}"
        );
        assert_eq!(
            (h.reads.get(), h.w.calls().len(), h.w.sent().len()),
            (0, 0, 0),
            "{why}: {said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_keys_go_only_while_tmuxs_own_guard_holds_and_a_refusal_is_busy_or_attended_never_failed()
    {
        // a client attaches to the session between the reading of the processes and the keys:
        // tmux is the only one there to see it
        let h = H::new();
        h.w.refuse.set("attended");
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (3, "attended"), "{said:?}");
        assert!(
            h.w.sent().is_empty() && h.w.claude_pids().is_empty(),
            "typed into a session somebody started using"
        );
        // tmux was given the pane as it was read, and what counts as unattended
        assert_eq!(
            h.w.guards(),
            [(
                "%1".to_owned(),
                h.w.pane_pid("%1"),
                h.now.get() - 15 * 60,
                "bash".to_owned(),
            )]
        );
        // the pane went into copy-mode under it: busy
        let h = H::new();
        h.w.refuse.set("busy");
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (3, "busy"), "{said:?}");
        assert!(h.w.sent().is_empty());
        // neither is an attempt that counts: nothing was typed
        let after = H::new();
        after.w.refuse.set("attended");
        after.push(my_rows(&["bsr"]));
        assert_eq!(after.run(&Opts::default()).0, 3);
        let entry = StateFile::read(&after.paths(&Opts::default()).state()).unwrap();
        assert_eq!(
            entry
                .rows
                .values()
                .next()
                .map(|e| (e.failures, e.attempting)),
            Some((0, None))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_runtime_directory_is_the_users_own_under_the_root_and_already_there() {
        let straight = H::new();
        straight.push(my_rows(&["bsr"]));
        assert_eq!(straight.run(&Opts::default()).0, 0);
        // the root itself, not `<root>/<uid>`
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let paths = h.paths(&Opts::default());
        let root = Paths {
            runtime_dir: Some(paths.runtime_base.clone()),
            ..paths.clone()
        };
        let (code, said) = h.run_paths("linux", &Opts::default(), root);
        refusal(&h, code, &said, "the root is not the runtime directory");
        // another directory altogether
        let elsewhere = Paths {
            runtime_dir: Some(h.tmp.path().join("elsewhere")),
            ..paths.clone()
        };
        let (code, said) = h.run_paths("linux", &Opts::default(), elsewhere);
        refusal(&h, code, &said, "another directory");
        // not there: refused, and not made
        let never = Paths {
            runtime_dir: Some(h.tmp.path().join("never").join(uid_str())),
            runtime_base: h.tmp.path().join("never"),
            ..paths.clone()
        };
        let (code, said) = h.run_paths("linux", &Opts::default(), never);
        refusal(&h, code, &said, "not there");
        assert!(!h.tmp.path().join("never").exists(), "made");
        // 0755
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let o = Opts {
            loose_runtime: true,
            ..Opts::default()
        };
        fs::set_permissions(h.runtime(), fs::Permissions::from_mode(0o755)).unwrap();
        let (code, said) = h.run(&o);
        refusal(&h, code, &said, "0755");
        assert_eq!(mode(&h.runtime()), 0o755, "made 0700 by ensure");
        // a link where the directory should be
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let moved = h.tmp.path().join("moved");
        fs::rename(h.runtime(), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, h.runtime()).unwrap();
        let (code, said) = h.run(&Opts::default());
        refusal(&h, code, &said, "a link");
        // a file
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let paths = h.paths(&Opts::default());
        fs::remove_dir(h.runtime()).unwrap();
        fs::write(h.runtime(), "not a directory").unwrap();
        let (code, said) = h.run_paths("linux", &Opts::default(), paths);
        refusal(&h, code, &said, "a file");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_claudecat_directory_is_made_0700_as_it_is_made_and_tightened_when_it_is_loose() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let claudecat = h.runtime().join("claudecat");
        assert!(!claudecat.exists());
        let o = Opts {
            no_claudecat_dir: true,
            ..Opts::default()
        };
        assert_eq!(h.run(&o).0, 0);
        assert_eq!(mode(&claudecat), 0o700);
        // one an earlier build left at 0755 is the machine's own: closed, not refused
        fs::set_permissions(&claudecat, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(h.run(&o).0, 0);
        assert_eq!(mode(&claudecat), 0o700);
    }

    #[test]
    fn seams_count_only_behind_the_gate_and_the_socket_has_to_be_a_tests_own() {
        let get = |gate: Option<&'static str>, socket: &'static str| {
            move |k: &str| -> Option<String> {
                Some(match k {
                    "CLAUDECAT_TEST_SEAMS" => gate?.to_owned(),
                    "CLAUDECAT_TMUX_SOCKET_NAME" => socket.to_owned(),
                    "CLAUDECAT_RUNTIME_ROOT" => "/tmp/run".to_owned(),
                    "CLAUDECAT_LLM4CC" => "/tmp/fake-llm4cc".to_owned(),
                    _ => return None,
                })
            }
        };
        let args = EnsureArgs {
            now: Some(5),
            confirm_timeout: Some(Duration::from_secs(1)),
            ..EnsureArgs::default()
        };
        // no gate: nothing of it counts
        for gate in [None, Some("0"), Some("true"), Some("yes")] {
            let s = seams(&get(gate, "claudecat-test-1"), &args).unwrap();
            assert_eq!(s, Seams::default(), "a seam counted behind {gate:?}");
        }
        // the gate
        let s = seams(&get(Some("1"), "claudecat-test-1"), &args).unwrap();
        assert_eq!(
            (
                s.socket.as_deref(),
                s.runtime_root.as_deref(),
                s.now,
                s.confirm_timeout
            ),
            (
                Some("claudecat-test-1"),
                Some(Path::new("/tmp/run")),
                Some(5),
                Some(Duration::from_secs(1))
            )
        );
        // the llm4cc that posts is the tests' own too, and only behind the gate
        assert_eq!(s.llm4cc.as_deref(), Some(Path::new("/tmp/fake-llm4cc")));
        assert_eq!(
            s.active(),
            [
                "CLAUDECAT_TMUX_SOCKET_NAME",
                "CLAUDECAT_RUNTIME_ROOT",
                "--now",
                "--confirm-timeout-secs",
                "CLAUDECAT_LLM4CC"
            ]
        );
        assert_eq!(s.socket_args(), ["-L", "claudecat-test-1"]);
        // a socket by any other name could be the machine's own server: refused
        for name in [
            "default",
            "main",
            "claudecat-test",
            "claudecat-testing",
            "xclaudecat-test-1",
        ] {
            let err = seams(&get(Some("1"), name), &EnsureArgs::default()).unwrap_err();
            assert!(err.contains("claudecat-test-"), "{name}: {err}");
        }
        // an empty name is no seam
        assert_eq!(
            seams(&get(Some("1"), ""), &EnsureArgs::default()).unwrap(),
            Seams {
                runtime_root: Some(PathBuf::from("/tmp/run")),
                llm4cc: Some(PathBuf::from("/tmp/fake-llm4cc")),
                ..Seams::default()
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_attempt_is_in_the_state_file_before_the_keys_and_without_that_file_nothing_is_typed() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        assert_eq!(h.run(&Opts::default()).0, 0);
        // as the keys went, the attempt was written down: a failure until it is confirmed
        assert_eq!(h.w.at_send(), [(1, Some(h.now.get()))]);
        let after = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        let entry = after.rows.values().next().unwrap();
        assert_eq!(
            (
                entry.failures,
                entry.attempting,
                entry.last_result.as_deref()
            ),
            (0, None, Some("started"))
        );
        // a state file that cannot be written: no keys, and exit 1
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let paths = h.paths(&Opts::default());
        fs::create_dir_all(paths.state()).unwrap();
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 1, "{said:?}");
        assert_eq!(state(&said, "bsr"), "failed", "{said:?}");
        assert!(said.iter().any(|l| l.contains("state file")), "{said:?}");
        assert!(
            h.w.sent().is_empty() && h.w.claude_pids().is_empty(),
            "typed with no record of the attempt"
        );
    }

    /// The report for `rows` on the world as it is, with `state` as the state file.
    fn report(h: &H, rows: &[Vec<Value>], state: &StateFile) -> Vec<(String, String)> {
        let paths = h.paths(&Opts::default());
        write_cache(
            &paths.cache(),
            &Cache {
                fetched_at: h.now.get(),
                rows: rows.to_vec(),
            },
        )
        .unwrap();
        state.save(&paths.state()).unwrap();
        let (panes, clients, procs) = (
            h.w.panes.borrow().clone(),
            h.w.clients.borrow().clone(),
            crate::fleet_proc::Fixed(h.w.procs.borrow().clone()),
        );
        desired_sessions(
            &paths.cache(),
            &paths.state(),
            &paths.claude_sessions,
            &Allow::default(),
            &h.home(),
            Some("me"),
            &procs,
            Ok((panes, clients)),
            h.now.get(),
            600,
        )
        .unwrap()
        .0
        .into_iter()
        .map(|d| (d.session, d.state))
        .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_attempt_written_down_on_the_first_run_of_a_boot_is_found_by_the_next_run_after_a_crash() {
        // the state file's boot was written only at the end of a run, so an attempt that the
        // first run of a boot wrote down was filed under no boot, and the next run threw it away
        let h = H::new();
        h.w.never_spawns.set(true);
        h.push(my_rows(&["bsr"]));
        let paths = h.paths(&Opts::default());
        assert!(!paths.state().exists(), "there is a state file already");
        let (code, _) = h.run(&Opts {
            crash: true,
            ..Opts::default()
        });
        assert_eq!(code, CRASHED);
        let saved = StateFile::read(&paths.state()).expect("the attempt was written down");
        let entry = saved.rows.values().next().unwrap();
        assert_eq!(
            (entry.failures, entry.attempting),
            (1, Some(h.now.get())),
            "{saved:?}"
        );
        // the next run finds it: the keys it types are the second attempt, and after that no
        // more go in this boot
        let first = h.now.get();
        h.later();
        let (code, said) = h.run(&Opts::default());
        // as the keys went in the run that stopped, and as they go now: the second attempt
        assert_eq!(
            h.w.at_send(),
            [(1, Some(first)), (2, Some(h.now.get()))],
            "the first attempt was not counted: {said:?}"
        );
        assert_eq!(code, 1, "{said:?}");
        assert!(said.iter().any(|l| l.contains("(failure 2)")), "{said:?}");
        let (_, said) = h.run(&Opts::default());
        assert!(said.iter().any(|l| l.contains("twice")), "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_tree_is_read_once_more_right_before_the_keys_after_the_attempt_is_written_down() {
        // tmux cannot see which process group is in the foreground of a pane, so a job whose
        // process is a shell as well would pass its guard. The tree is read once more, after
        // the attempt is written down (a synced file: slow), and the keys follow at once.
        let h = H::new();
        h.w.pane("bsr", "0", "bash", None);
        let shell = h.w.pane_pid("%1");
        let idle = h.w.procs.borrow().clone();
        h.w.prog(shell, "bash", None); // a subshell, in the foreground of the pane a moment later
        let busy = h.w.procs.borrow().clone();
        *h.w.procs.borrow_mut() = idle.clone();
        h.w.later_procs
            .borrow_mut()
            .extend([idle.clone(), idle, busy]);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (3, "busy"), "{said:?}");
        assert!(
            h.w.sent().is_empty() && h.w.claude_pids().is_empty(),
            "typed into a pane whose foreground is another job: {said:?}"
        );
        // the reading that refused came after the attempt was on disk
        // and the check after the rows reads once more, before the state is written
        assert_eq!(h.w.readings(), [false, false, true, true], "{said:?}");
        // and the attempt written down for keys that never went is taken back
        let after = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert_eq!(
            after.rows.values().next().map(|e| (
                e.failures,
                e.attempting,
                e.last_result.as_deref()
            )),
            Some((0, None, Some("busy"))),
            "{after:?}"
        );
        // claude came up under the pane itself in the meantime: it is there, nothing is typed
        let h = H::new();
        h.w.pane("bsr", "0", "bash", None);
        let idle = h.w.procs.borrow().clone();
        h.w.prog(h.w.pane_pid("%1"), "claude", None);
        let running = h.w.procs.borrow().clone();
        *h.w.procs.borrow_mut() = idle.clone();
        h.w.later_procs
            .borrow_mut()
            .extend([idle.clone(), idle, running]);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (0, "ok", 0),
            "{said:?}"
        );
        // a job that stayed in the shell's own process group, behind a prompt that looks idle:
        // not an idle shell
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let idle = h.w.procs.borrow().clone();
        h.w.job(h.w.pane_pid("%1"), "sleep");
        let shared = h.w.procs.borrow().clone();
        *h.w.procs.borrow_mut() = idle.clone();
        h.w.later_procs
            .borrow_mut()
            .extend([idle.clone(), idle, shared]);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (3, "busy", 0),
            "{said:?}"
        );
        assert_eq!(h.w.readings(), [false, false, true, true], "{said:?}");
        // the tree as it was read: the keys go, and tmux is given the shell's name as read
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.w.sent().len()), (0, 1), "{said:?}");
        assert_eq!(
            h.w.guards(),
            [(
                "%1".to_owned(),
                h.w.pane_pid("%1"),
                h.now.get() - 15 * 60,
                "zsh".to_owned()
            )]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_of_this_uid_whose_directory_cannot_be_read_makes_the_host_check_indeterminate() {
        // such a claude may be the row's own, in that directory, under another session: a
        // second one is not started beside it
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let unknown = h.w.claude_unreadable();
        let rows = my_rows(&["bsr"]);
        h.push(rows.clone());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr"), h.w.sent().len()),
            (3, INDETERMINATE, 0),
            "{said:?}"
        );
        let line = said.iter().find(|l| l.starts_with("bsr: ")).unwrap();
        assert!(line.contains(&format!("pid {unknown}")), "{line}");
        // the report says so, the row misses its Claude, and the exit is 3, not an error
        assert_eq!(
            report(&h, &rows, &StateFile::default()),
            [("bsr".to_owned(), INDETERMINATE.to_owned())]
        );
        let row = |state: &'static str| DesiredSession {
            question: None,
            session: "bsr".to_owned(),
            window: None,
            enabled: true,
            state: state.to_owned(),
            running: None,
            pid: None,
            pid_start: None,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            wake: None,
            flag: None,
            variant: None,
            model: None,
            program: None,
        };
        assert_eq!(miss_count(&[row(INDETERMINATE), row(OK)]), 1);
        let outcome = |state: &'static str| RowOutcome {
            session: "bsr".to_owned(),
            window: None,
            state,
            detail: String::new(),
            long_missing: false,
            typed: false,
            attempted: false,
            wake: None,
            started: None,
            died_after_start: false,
            last_start_cause: None,
            failed_twice: false,
        };
        assert_eq!(exit_code(&[outcome(INDETERMINATE), outcome(OK)]), 3);
        // the session's own claude, in a directory that cannot be read, is claude here
        let h = H::new();
        let pane = h.w.pane("bsr", "0", "zsh", None);
        h.w.prog(pane, "claude", None);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (0, "ok"), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_attempt_found_in_progress_at_the_start_counts_as_a_failure() {
        let h = H::new();
        h.w.never_spawns.set(true);
        let rows = my_rows(&["bsr"]);
        h.push(rows.clone());
        // a run that stopped between writing the attempt and its end, as a crash does, and lost
        // the count with it
        let paths = h.paths(&Opts::default());
        let identity = boot_identity(paths.runtime_dir.as_ref().unwrap())
            .unwrap()
            .0;
        let key = StateFile::key("bsr", None, "2026-11-29T00:00:00Z");
        let state = StateFile {
            boot: identity,
            rows: [(
                key,
                RowState {
                    failures: 0,
                    last_start_cause: None,
                    started: vec![],
                    last_result: Some("ok".to_owned()),
                    last_at: Some(h.now.get() - 60),
                    missing_since: None,
                    attempting: Some(h.now.get() - 30),
                    wake: Default::default(),
                },
            )]
            .into(),
            boards: BTreeMap::new(),
            boot_woken: Default::default(),
            boot_left: Default::default(),
            remind_left: Default::default(),
            boot_moved: Default::default(),
            unreached: Default::default(),
            reach: Default::default(),
        };
        // the report does not call it ok
        assert_eq!(
            report(&h, &rows, &state),
            [("bsr".to_owned(), "failed".to_owned())]
        );
        // the next typed start is the second failure; after it, no keys go again in this boot
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.w.sent().len()), (1, 1), "{said:?}");
        assert!(said.iter().any(|l| l.contains("(failure 2)")), "{said:?}");
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, h.w.sent().len()), (1, 1), "{said:?}");
        assert!(said.iter().any(|l| l.contains("twice")), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dry_run_makes_no_directory_and_takes_no_lock_that_is_not_there() {
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let claudecat = h.runtime().join("claudecat");
        let o = Opts {
            boot: true,
            dry_run: true,
            no_claudecat_dir: true,
            ..Opts::default()
        };
        let (code, said) = h.run(&o);
        assert_eq!((code, state(&said, "bsr")), (0, "would-start"), "{said:?}");
        assert!(!claudecat.exists(), "a dry run made the directory");
        assert!(
            said.iter()
                .any(|l| l.contains("lock") && l.contains("dry run")),
            "not said: {said:?}"
        );
        // where the directory and the lock file are, the lock is taken as by any ensure
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        fs::create_dir_all(h.runtime().join("claudecat")).unwrap();
        let _held = take_lock(&h.runtime().join("claudecat").join(LOCK_FILE))
            .unwrap()
            .unwrap();
        let o = Opts {
            dry_run: true,
            ..Opts::default()
        };
        let (code, said) = h.run(&o);
        assert_eq!(code, 0);
        assert!(
            said.iter()
                .any(|l| l.contains("another ensure holds the lock")),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_named_window_with_two_panes_is_one_window_and_its_active_pane_is_typed_into() {
        let h = H::new();
        // the window `claude`, two panes: vim in front of the first, the second the active one
        let vim = h.w.pane("bsr", "claude", "zsh", None);
        h.w.prog(vim, "vim", None);
        let first = h.w.panes.borrow().last().unwrap().clone();
        h.w.pane_in(&first, "%9");
        h.push(vec![with(cells("bsr", "~/w"), 2, text("claude"))]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, state(&said, "bsr/claude")),
            (0, "started"),
            "{said:?}"
        );
        assert_eq!(
            h.w.sent()
                .iter()
                .map(|(pane, _)| pane.as_str())
                .collect::<Vec<_>>(),
            ["%9"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn where_systemd_is_booted_but_its_user_manager_does_not_answer_nothing_is_started() {
        let mut h = H::new();
        h.push(my_rows(&["bsr"]));
        h.systemd.present = true;
        h.systemd.reachable.set(false);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(
            (code, h.reads.get(), h.w.calls().len()),
            (1, 0, 0),
            "{said:?}"
        );
        assert!(
            said.iter()
                .any(|l| l.contains("systemd-run --user") && l.contains("nothing is done")),
            "{said:?}"
        );
        assert!(!h.paths(&Opts::default()).cache().exists());
    }

    #[test]
    fn a_tmux_server_goes_through_systemd_run_where_systemd_is_booted_and_directly_nowhere_else() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("runner.args");
        // a program standing in for systemd-run, and one for tmux: neither is the real thing
        let program = crate::fleet_tmux::write_program_to(&record);
        let booted = scope_runner(true, program.clone());
        booted
            .run_tmux("tmux", &["-L".to_owned(), "x".to_owned()], &["new-session"])
            .unwrap();
        let direct = scope_runner(false, program.clone());
        direct
            .run_tmux(
                "sh",
                &[program.to_string_lossy().into_owned()],
                &["new-session"],
            )
            .unwrap();
        let calls: Vec<Vec<String>> = std::fs::read_to_string(&record)
            .unwrap()
            .split("---\n")
            .filter(|call| !call.trim().is_empty())
            .map(|call| call.lines().map(str::to_owned).collect())
            .collect();
        let words = |call: &[&str]| call.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            calls,
            [
                words(&["--user", "--scope", "tmux", "-L", "x", "new-session"]),
                words(&["new-session"]),
            ]
        );
    }

    /// `me`'s row `session` started with `--remote-control <session>` (4.8).
    fn rc_cells(session: &str) -> Vec<Value> {
        with(
            cells(session, &format!("~/{session}")),
            7,
            text(&format!(r#"["--remote-control","{session}"]"#)),
        )
    }

    /// Claude Code's file of process `pid`, as `body`.
    fn session_file(h: &H, pid: u32, body: Value) {
        let dir = h.paths(&Opts::default()).claude_sessions;
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{pid}.json")), body.to_string()).unwrap();
    }

    /// A session `bsr` with a claude in it, and the row given: what ensure and the report say.
    fn rc_round(row: Vec<Value>, file: Option<Value>, start: Option<u64>) -> (i32, String, String) {
        let h = H::new();
        let pane = h.w.pane("bsr", "0", "zsh", None);
        let home = h.home();
        let pid = h.w.prog(pane, "claude", Some(&format!("{home}/bsr")));
        h.w.procs.borrow_mut().procs.get_mut(&pid).unwrap().start = start;
        if let Some(mut body) = file {
            if body.get("pid").is_none() {
                body["pid"] = json!(pid);
            }
            session_file(&h, pid, body);
        }
        h.push(vec![row.clone()]);
        let (code, said) = h.run(&Opts::default());
        assert!(
            h.w.sent().is_empty(),
            "a running Claude is never typed into: {said:?}"
        );
        let reported = report(&h, &[row], &StateFile::default());
        (code, state(&said, "bsr").to_owned(), reported[0].1.clone())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_without_the_remote_control_its_row_asks_for_is_no_rc_and_exit_4() {
        let off = |v: Value| rc_round(rc_cells("bsr"), Some(json!({"bridgeSessionId": v})), None);
        let no_rc = (NO_RC_EXIT, NO_RC.to_owned(), NO_RC.to_owned());
        let ok = (0, OK.to_owned(), OK.to_owned());
        assert_eq!(off(Value::Null), no_rc, "null is off");
        assert_eq!(off(json!("")), no_rc, "an empty id is off");
        assert_eq!(off(json!("session_017x")), ok, "a bridge session is on");
        assert_eq!(
            rc_round(rc_cells("bsr"), Some(json!({})), None),
            no_rc,
            "no key is off"
        );
        // a row that does not ask is never told
        assert_eq!(
            rc_round(
                cells("bsr", "~/bsr"),
                Some(json!({"bridgeSessionId": null})),
                None
            ),
            ok
        );
        // what cannot be told is not told: no file, another pid's file, an earlier process's
        assert_eq!(rc_round(rc_cells("bsr"), None, None), ok, "no file");
        assert_eq!(
            rc_round(
                rc_cells("bsr"),
                Some(json!({"pid": 1, "bridgeSessionId": null})),
                None
            ),
            ok,
            "a file of another pid"
        );
        let started = |said: Value| {
            rc_round(
                rc_cells("bsr"),
                Some(json!({"procStart": said, "bridgeSessionId": null})),
                Some(500),
            )
        };
        assert_eq!(
            started(json!("499")),
            ok,
            "a file an earlier process of the pid left"
        );
        assert_eq!(
            started(json!("500")),
            no_rc,
            "its own file, by its start time"
        );
        assert_eq!(
            started(json!(500)),
            no_rc,
            "a start time written as a number"
        );
    }

    /// A `bsr` whose claude runs under `variant` (absent: environment unreadable) and `model`,
    /// its bridge session `bridge`: (ensure exit, ensure's state, the reported row, ensure's
    /// lines). The report here reads through the fake tree, as `reported` does, so the variant
    /// and model it records are the fake's.
    #[cfg(target_os = "linux")]
    fn rc_variant_round(
        variant: Option<ClaudeVariant>,
        bridge: Value,
        model: Option<&str>,
    ) -> (i32, String, DesiredSession, Vec<String>) {
        let h = H::new();
        let pane = h.w.pane("bsr", "0", "zsh", None);
        let home = h.home();
        let pid = h.w.prog(pane, "claude", Some(&format!("{home}/bsr")));
        if let Some(variant) = variant {
            h.w.variants.borrow_mut().insert(pid, variant);
        }
        if let Some(model) = model {
            h.w.models.borrow_mut().insert(pid, model.to_owned());
        }
        session_file(&h, pid, json!({"pid": pid, "bridgeSessionId": bridge}));
        h.push(vec![rc_cells("bsr")]);
        let (code, said) = h.run(&Opts::default());
        assert!(
            h.w.sent().is_empty(),
            "a running Claude is never typed into: {said:?}"
        );
        let reported = reported(&h);
        (code, state(&said, "bsr").to_owned(), reported, said)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_gateway_claude_without_remote_control_is_not_no_rc_and_a_subscription_one_still_is() {
        let ember = Some("meta/muse-ember-1.1:free");
        // gateway (API-token login): remote control is not applicable, so no `no-rc` and no
        // exit 4 — and the detail says why rather than swallowing it
        let (code, said_state, told, said) =
            rc_variant_round(Some(ClaudeVariant::Gateway), Value::Null, ember);
        assert_eq!((code, said_state.as_str()), (0, OK), "{said:?}");
        assert_eq!(told.state, OK);
        assert_eq!(told.variant.as_deref(), Some("gateway"));
        assert_eq!(told.model.as_deref(), ember, "the Ember model is recorded");
        assert!(
            said.iter()
                .any(|l| l.contains("gateway login (API token): remote control not applicable")),
            "the exemption is told, not swallowed: {said:?}"
        );
        // subscription: judgement exactly as before, model or not — a model alone is no
        // gateway proof
        let (code, said_state, told, _) =
            rc_variant_round(Some(ClaudeVariant::Subscription), Value::Null, ember);
        assert_eq!((code, said_state.as_str()), (NO_RC_EXIT, NO_RC));
        assert_eq!(told.state, NO_RC);
        assert_eq!(told.variant.as_deref(), Some("subscription"));
        assert_eq!(told.model.as_deref(), ember);
        // environment unreadable (variant unknown): no exemption invented from ignorance, and
        // nothing is recorded
        let (code, said_state, told, _) = rc_variant_round(None, Value::Null, None);
        assert_eq!((code, said_state.as_str()), (NO_RC_EXIT, NO_RC));
        assert_eq!(told.state, NO_RC);
        assert_eq!(told.variant, None);
        assert_eq!(told.model, None);
        let told_json = serde_json::to_value(&told).unwrap();
        assert!(told_json.get("variant").is_none(), "{told_json}");
        assert!(told_json.get("model").is_none(), "{told_json}");
        // remote control on: on regardless of variant
        let (code, said_state, told, _) =
            rc_variant_round(Some(ClaudeVariant::Gateway), json!("session_017x"), ember);
        assert_eq!((code, said_state.as_str()), (0, OK));
        assert_eq!(told.state, OK);
        assert_eq!(told.variant.as_deref(), Some("gateway"));
    }

    #[test]
    fn no_rc_is_below_an_error_above_attention_and_neither_missing_nor_counted_long_missing() {
        let outcome = |state: &'static str, long_missing: bool| RowOutcome {
            session: "bsr".to_owned(),
            window: None,
            state,
            detail: String::new(),
            long_missing,
            typed: false,
            attempted: false,
            wake: None,
            started: None,
            died_after_start: false,
            last_start_cause: None,
            failed_twice: false,
        };
        assert_eq!(exit_code(&[outcome(NO_RC, false), outcome(OK, false)]), 4);
        assert_eq!(
            exit_code(&[outcome(NO_RC, false), outcome(ATTENDED, false)]),
            4
        );
        assert_eq!(
            exit_code(&[outcome(NO_RC, false), outcome(FAILED, false)]),
            1
        );
        assert_eq!(exit_code(&[outcome(NO_RC, false), outcome(BUSY, true)]), 1);
        let row = |state: &str| DesiredSession {
            question: None,
            session: "bsr".to_owned(),
            window: None,
            enabled: true,
            state: state.to_owned(),
            running: None,
            pid: None,
            pid_start: None,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            wake: None,
            flag: None,
            variant: None,
            model: None,
            program: None,
        };
        let rows = [row(NO_RC), row(OK), row("missing"), row(NO_RC)];
        assert_eq!((no_rc_count(&rows), miss_count(&rows)), (2, 1));
    }

    #[test]
    fn a_snapshot_without_a_question_reads_as_none() {
        let old = json!({"session": "bsr", "enabled": true, "state": "ok"});
        let told: DesiredSession = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(told.question, None);
        assert_eq!(serde_json::to_value(&told).unwrap().get("question"), None);
        let mut new = old;
        new["question"] = json!("要部署嗎？");
        let told: DesiredSession = serde_json::from_value(new).unwrap();
        assert_eq!(told.question.as_deref(), Some("要部署嗎？"));
    }

    #[test]
    fn a_snapshot_without_health_unknown_reads_as_none_and_one_with_it_reads_in_the_old_shape() {
        // both ways across the field's introduction, as `pid_start` before it: a snapshot JSON
        // from a build before `health_unknown` reads as None here, and one with it is accepted
        // by a reader that does not know it (serde ignores the unknown field)
        #[derive(Debug, PartialEq, Deserialize)]
        struct OldDesiredSession {
            session: String,
            #[serde(default)]
            window: Option<String>,
            enabled: bool,
            state: String,
            #[serde(default)]
            running: Option<bool>,
            #[serde(default)]
            pid: Option<u32>,
            #[serde(default)]
            pid_start: Option<u64>,
            #[serde(default)]
            activity_at: Option<String>,
            #[serde(default)]
            health: Option<String>,
            #[serde(default)]
            wake: Option<String>,
            #[serde(default)]
            flag: Option<String>,
        }
        #[derive(Debug, PartialEq, Deserialize)]
        struct OldUndesiredSession {
            tmux: String,
            pid: u32,
            #[serde(default)]
            cwd: Option<String>,
            running: bool,
            #[serde(default)]
            activity_at: Option<String>,
            #[serde(default)]
            health: Option<String>,
            flag: String,
        }
        let desired_old = json!({
            "session": "bsr", "enabled": true, "state": "ok", "running": true,
            "pid": 4242, "pid_start": 500, "activity_at": "2026-11-20T10:10:02Z",
            "wake": "woken"
        });
        let told: DesiredSession = serde_json::from_value(desired_old.clone()).unwrap();
        assert_eq!(
            told.health_unknown, None,
            "no field in the JSON, none in the row"
        );
        assert_eq!(
            (
                told.session.as_str(),
                told.pid,
                told.pid_start,
                told.health.as_deref()
            ),
            ("bsr", Some(4242), Some(500), None)
        );
        let mut desired_new = desired_old;
        desired_new["health_unknown"] = json!("frobnicate");
        let told: DesiredSession = serde_json::from_value(desired_new.clone()).unwrap();
        assert_eq!(told.health_unknown.as_deref(), Some("frobnicate"));
        let old: OldDesiredSession = serde_json::from_value(desired_new).unwrap();
        assert_eq!(
            old,
            OldDesiredSession {
                session: "bsr".to_owned(),
                window: None,
                enabled: true,
                state: "ok".to_owned(),
                running: Some(true),
                pid: Some(4242),
                pid_start: Some(500),
                activity_at: Some("2026-11-20T10:10:02Z".to_owned()),
                health: None,
                wake: Some("woken".to_owned()),
                flag: None,
            },
            "the old shape takes the snapshot and simply does not see health_unknown"
        );
        let undesired_old = json!({
            "tmux": "stray", "pid": 9, "running": true, "flag": "running-not-desired"
        });
        let told: UndesiredSession = serde_json::from_value(undesired_old.clone()).unwrap();
        assert_eq!(told.health_unknown, None);
        assert_eq!((told.tmux.as_str(), told.pid), ("stray", 9));
        let mut undesired_new = undesired_old;
        undesired_new["health_unknown"] = json!("frobnicate");
        let told: UndesiredSession = serde_json::from_value(undesired_new.clone()).unwrap();
        assert_eq!(told.health_unknown.as_deref(), Some("frobnicate"));
        let old: OldUndesiredSession = serde_json::from_value(undesired_new).unwrap();
        assert_eq!(
            old,
            OldUndesiredSession {
                tmux: "stray".to_owned(),
                pid: 9,
                cwd: None,
                running: true,
                activity_at: None,
                health: None,
                flag: "running-not-desired".to_owned(),
            }
        );
    }

    #[test]
    fn a_snapshot_without_a_program_reads_as_none_and_one_with_it_carries_it() {
        let without = json!({
            "session": "bsr", "enabled": true, "state": "ok", "running": false
        });
        let told: DesiredSession = serde_json::from_value(without).unwrap();
        assert_eq!(told.program, None, "a build before program told none");
        let mut with = json!({
            "session": "bsr", "enabled": true, "state": "ok", "running": false
        });
        with["program"] = json!("codex");
        let told: DesiredSession = serde_json::from_value(with).unwrap();
        assert_eq!(told.program.as_deref(), Some("codex"));
    }

    /// The report of the test above, in the state file of a run: a row that was missing and now
    /// runs without remote control has its Claude again.
    #[cfg(target_os = "linux")]
    #[test]
    fn no_rc_is_not_counted_as_missing_for_long_in_the_state_file() {
        let h = H::new();
        let pane = h.w.pane("bsr", "0", "zsh", None);
        h.push(vec![rc_cells("bsr")]);
        h.w.client("bsr", h.now.get());
        assert_eq!(h.run(&Opts::default()).0, 3, "attended: missing since now");
        let pid = h.w.prog(pane, "claude", Some(&format!("{}/bsr", h.home())));
        session_file(&h, pid, json!({"pid": pid, "bridgeSessionId": null}));
        h.push(vec![rc_cells("bsr")]);
        assert_eq!(h.run(&Opts::default()).0, NO_RC_EXIT);
        let state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        let entry = state.rows.values().next().unwrap();
        assert_eq!(
            (entry.last_result.as_deref(), entry.missing_since),
            (Some(NO_RC), None)
        );
    }

    #[test]
    fn the_sessions_directory_is_claude_config_dir_when_absolute_else_under_home() {
        assert_eq!(
            claude_sessions_dir("/h", None),
            PathBuf::from("/h/.claude/sessions")
        );
        assert_eq!(
            claude_sessions_dir("/h", Some("/c")),
            PathBuf::from("/c/sessions")
        );
        assert_eq!(
            claude_sessions_dir("/h", Some("rel")),
            PathBuf::from("/h/.claude/sessions")
        );
        assert!(asks_remote_control(&[
            "--remote-control".into(),
            "x".into()
        ]));
        assert!(!asks_remote_control(&[
            "--name".into(),
            "--remote-control".into()
        ]));
    }

    // ---- the wake of a Claude that stopped (`fleet_wake`) ---------------------------------

    #[cfg(target_os = "linux")]
    use crate::fleet_sessions::DEFAULT_NUDGE;
    use crate::fleet_wake::{WakeConfig, CANNOT_WAKE, DIALOG_STUCK, WOKEN};

    /// The row `session` of this host with a nudge and a notify of its own, or none.
    fn wake_cells(session: &str, nudge: Option<&str>, notify: Option<&str>) -> Vec<Value> {
        let mut c = cells(session, &format!("~/{session}"));
        c.push(text("{}"));
        c.push(nudge.map_or(json!({"type": "null"}), text));
        c.push(notify.map_or(json!({"type": "null"}), text));
        c
    }

    fn compact_line(h: &H, uuid: &str, minutes_ago: u64) -> Value {
        json!({
            "type": "system", "subtype": "compact_boundary", "uuid": uuid,
            "timestamp": rfc3339_utc(h.now.get() - minutes_ago * 60),
            "compactMetadata": {"trigger": "auto"}
        })
    }

    fn api_error_line(uuid: &str) -> Value {
        json!({"type": "assistant", "uuid": uuid, "isApiErrorMessage": true,
               "message": {"content": [{"type": "text", "text": "SECRET-TRANSCRIPT-TEXT"}]}})
    }

    fn answer_line(uuid: &str) -> Value {
        json!({"type": "assistant", "uuid": uuid})
    }

    /// The quota refusal's real shape, with `resets_at` where it has a usable one.
    fn rate_limit_line(uuid: &str, resets_at: Option<u64>) -> Value {
        let mut quotas = json!({"status": "rejected", "rateLimitType": "five_hour"});
        if let Some(at) = resets_at {
            quotas["resetsAt"] = json!(at);
        }
        json!({"type": "assistant", "uuid": uuid, "isSidechain": false,
               "isApiErrorMessage": true, "error": "rate_limit",
               "message": {"model": "<synthetic>", "content": "SECRET-TRANSCRIPT-TEXT"},
               "quotaLimits": quotas})
    }

    /// Another refusal, with no quota at all.
    fn auth_failed_line(uuid: &str) -> Value {
        json!({"type": "assistant", "uuid": uuid, "isApiErrorMessage": true,
               "error": "authentication_failed",
               "message": {"model": "<synthetic>", "content": "SECRET-TRANSCRIPT-TEXT"}})
    }

    /// Claude Code's pid file of `pid` and the transcript of its conversation, under the home.
    fn claude_files(h: &H, pid: u32, status: &str, cwd: &str, lines: &[Value]) {
        let claude = Path::new(&h.home()).join(".claude");
        fs::create_dir_all(claude.join("sessions")).unwrap();
        fs::write(
            claude.join(format!("sessions/{pid}.json")),
            json!({"pid": pid, "sessionId": "s1", "cwd": cwd, "status": status}).to_string(),
        )
        .unwrap();
        let slug: String = cwd
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let dir = claude.join("projects").join(slug);
        fs::create_dir_all(&dir).unwrap();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(dir.join("s1.jsonl"), text).unwrap();
    }

    /// A session with a claude in it, the pid file saying `status` and the transcript `lines`:
    /// its pane's pid, its claude's pid and its pane's id.
    fn stuck_session(h: &H, session: &str, status: &str, lines: &[Value]) -> (u32, u32, String) {
        let dir = format!("{}/{session}", h.home());
        let pane = h.w.pane(session, "0", "zsh", Some(&dir));
        let claude = h.w.prog(pane, "claude", Some(&dir));
        claude_files(h, claude, status, &dir, lines);
        // what is sent is typed into the pane and nothing starts there
        h.w.never_spawns.set(true);
        let id = h.w.panes.borrow().last().unwrap().pane_id.clone();
        (pane, claude, id)
    }

    /// One ensure with the row; the log lines of the wake so far.
    fn wake_run(h: &H, row: Vec<Value>) -> (i32, Vec<String>) {
        h.push(vec![row]);
        h.run(&Opts::default())
    }

    fn wake_log(h: &H) -> Vec<Value> {
        fs::read_to_string(h.paths(&Opts::default()).log())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["kind"] == "wake")
            .collect()
    }

    /// The `action` of each wake line, in order.
    fn wake_actions(h: &H) -> Vec<String> {
        wake_log(h)
            .iter()
            .map(|v| v["action"].as_str().unwrap().to_owned())
            .collect()
    }

    fn wake_state(h: &H) -> crate::fleet_wake::WakeState {
        StateFile::read(&h.paths(&Opts::default()).state())
            .and_then(|s| s.rows.values().next().map(|e| e.wake.clone()))
            .unwrap_or_default()
    }

    /// What `fleet push` would report of the row `bsr` now.
    fn reported(h: &H) -> DesiredSession {
        let paths = h.paths(&Opts::default());
        let (panes, clients) = (h.w.panes.borrow().clone(), h.w.clients.borrow().clone());
        desired_sessions(
            &paths.cache(),
            &paths.state(),
            &paths.claude_sessions,
            &Allow::default(),
            &h.home(),
            Some("me"),
            &FakeProc(Rc::clone(&h.w)),
            Ok((panes, clients)),
            h.now.get(),
            600,
        )
        .unwrap()
        .0
        .into_iter()
        .find(|d| d.session == "bsr")
        .unwrap()
    }

    fn minutes(h: &H, n: u64) {
        h.now.set(h.now.get() + n * 60);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_stopped_after_a_compaction_is_woken_with_the_default_nudge() {
        let h = H::new();
        let (pane_pid, _, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        claude_files(
            &h,
            h.w.claude_pids()[0],
            "idle",
            &format!("{}/bsr", h.home()),
            &[compact_line(&h, "c-1", 60)],
        );
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        // typed literally, once, into the pane of that claude; tmux's guard names claude
        assert_eq!(h.w.sent(), [(pane_id.clone(), DEFAULT_NUDGE.to_owned())]);
        // the text and the Enter are two presses, each under the guard
        assert_eq!(
            h.w.keys(),
            [format!("type {DEFAULT_NUDGE}"), "Enter".to_owned()]
        );
        let guards = h.w.guards();
        assert_eq!(guards.len(), 2);
        for g in &guards {
            assert_eq!(
                (g.0.as_str(), g.1, g.3.as_str()),
                (pane_id.as_str(), pane_pid, "claude")
            );
        }
        assert!(guards[0].2 <= h.now.get() - 15 * 60 + 5, "{guards:?}");
        assert!(!DEFAULT_NUDGE.contains('\n'));
        // the log: row, health, episode key, action
        let log = wake_log(&h);
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(
            (
                log[0]["session"].as_str(),
                log[0]["health"].as_str(),
                log[0]["episode"].as_str(),
                log[0]["action"].as_str()
            ),
            (Some("bsr"), Some("compact-stuck"), Some("c-1"), Some(WOKEN))
        );
        assert!(
            said.iter().any(|l| l.contains("wake compact-stuck: woken")),
            "{said:?}"
        );
        // kept per row, and told by the report
        let w = wake_state(&h);
        let ep = w.episode.as_ref().unwrap();
        assert_eq!((ep.key.as_str(), ep.wakes, ep.gave_up), ("c-1", 1, false));
        let told = reported(&h);
        assert_eq!(told.wake.as_deref(), Some(WOKEN));
        assert_eq!(told.health.as_deref(), Some("compact-stuck"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_stopped_on_an_api_error_is_woken_with_the_rows_own_nudge() {
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[api_error_line("a-7")]);
        let (code, said) = wake_run(&h, wake_cells("bsr", Some("go on, please"), None));
        assert_eq!(code, 0, "{said:?}");
        // the row's own text, under the fixed wake prefix (added when typed, not stored)
        assert_eq!(
            h.w.sent(),
            [(pane_id, "[claudecat wake] go on, please".to_owned())]
        );
        let log = wake_log(&h);
        assert_eq!(
            (
                log[0]["health"].as_str(),
                log[0]["episode"].as_str(),
                log[0]["action"].as_str()
            ),
            (Some("api-error"), Some("a-7"), Some(WOKEN))
        );
        // nothing of the transcript is in the log, the report or the state
        let every = format!(
            "{}{said:?}{}",
            fs::read_to_string(h.paths(&Opts::default()).log()).unwrap(),
            fs::read_to_string(h.paths(&Opts::default()).state()).unwrap()
        );
        assert!(!every.contains("SECRET-TRANSCRIPT-TEXT"), "{every}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stuck_wake_carries_the_afk_sentence_while_afk_and_the_unknown_one_while_unknown() {
        // AFK: the default nudge (prefix already in it) gains the AFK sentence, compared
        // against the box as exactly that text
        let h = H::new();
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: crate::fleet::rfc3339_utc(h.now.get().saturating_sub(3600)),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        let sent = &h.w.sent()[0].1;
        assert_eq!(h.w.sent()[0].0, pane_id);
        assert!(sent.starts_with(DEFAULT_NUDGE), "{sent}");
        assert!(sent.contains("（監督 AFK，自 "), "{sent}");
        assert!(
            sent.ends_with("，自己決定，不行就放 cort question，不要停下來等）"),
            "{sent}"
        );
        assert_eq!(sent.matches("[claudecat wake]").count(), 1, "{sent}");
        // Unknown: the unknown sentence, and still the prefix on a row's own text
        let h = H::new();
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Unknown {
            reason: "cort not found".to_owned(),
        };
        stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let (code, said) = wake_run(&h, wake_cells("bsr", Some("go on"), None));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent()[0].1,
            "[claudecat wake] go on （監督在不在：不知道）"
        );
        // Present (the harness default): neither sentence, as the tests above pin
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.sent()[0].1, DEFAULT_NUDGE);
    }

    /// #46: a person typing in another window of the session is not at the row's pane: the
    /// start, the stuck wake, the boot wake and the codex board wake all go; a client that
    /// looks at the pane's window, of this session or a grouped one, holds each of them back.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_client_at_the_target_window_counts_for_the_start_and_for_every_wake() {
        for at_target in [false, true] {
            let look = |h: &H, session: &str| {
                let shown = h.w.panes.borrow().last().unwrap().window_id.clone();
                let window = if at_target { shown } else { "@999".to_owned() };
                h.w.client_at(session, &window, h.now.get());
            };

            let h = H::new();
            h.w.pane("bsr", "0", "zsh", None);
            look(&h, "bsr");
            h.push(my_rows(&["bsr"]));
            let (code, said) = h.run(&Opts::default());
            assert_eq!(h.w.sent().is_empty(), at_target, "start: {code} {said:?}");
            if at_target {
                assert_eq!(state(&said, "bsr"), "attended", "{said:?}");
                assert!(
                    said.iter()
                        .any(|l| l.contains("a client looking at the row's window")),
                    "{said:?}"
                );
            }

            let h = H::new();
            stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
            look(&h, "grouped");
            let (_, said) = wake_run(&h, wake_cells("bsr", None, None));
            assert_eq!(h.w.sent().is_empty(), at_target, "stuck wake: {said:?}");
            if at_target {
                assert_eq!(wake_actions(&h), ["skip:attended"]);
            }

            let h = H::new();
            watched(&h);
            let (claude, _) = restored(&h, "bsr");
            works_after(&h, 1, "bsr", claude);
            look(&h, "bsr");
            let (_, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
            assert_eq!(h.w.keys().is_empty(), at_target, "boot wake: {said:?}");
            if at_target {
                assert_eq!(boot_actions(&h), ["boot-wake:skip:attended"]);
            }

            let h = H::new();
            codex_on_board(&h);
            h.w.enter_works_on_screen.set(true);
            let row = || board_cells("bsr", "aib:claude-code:catgpu");
            board_reply(&h, vec![board_msg(100, "a@b", "other")]);
            wake_run(&h, row());
            look(&h, "bsr");
            board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
            let (_, said) = wake_run(&h, row());
            assert_eq!(h.w.keys().is_empty(), at_target, "codex wake: {said:?}");
            if at_target {
                assert!(wake_actions(&h).iter().any(|a| a == "skip:attended"));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_is_typed_unless_claude_is_idle_unattended_unheld_and_in_the_foreground() {
        type Setup = fn(&H, u32);
        let cases: Vec<(&str, Setup, &str)> = vec![
            // a claude at work is not stopped
            (
                "busy",
                |h, claude| {
                    claude_files(
                        h,
                        claude,
                        "busy",
                        &format!("{}/bsr", h.home()),
                        &[compact_line(h, "c-1", 60)],
                    )
                },
                "",
            ),
            // a person typed in the session within the quarter of an hour
            (
                "attended",
                |h, _| h.w.client("bsr", h.now.get() - 60),
                "skip:attended",
            ),
            // held
            (
                "held",
                |h, _| h.w.flag("bsr", |p| p.held = true),
                "skip:held",
            ),
            // the pane is in copy-mode
            (
                "pane mode",
                |h, _| h.w.flag("bsr", |p| p.in_mode = true),
                "skip:pane-busy",
            ),
            // something else is in the foreground of the pane's terminal
            (
                "not in front",
                |h, claude| {
                    let pid = h.w.job(claude, "vim");
                    h.w.procs.borrow_mut().procs.get_mut(&claude).unwrap().tpgid = Some(pid);
                },
                "skip:claude-not-in-foreground",
            ),
            // tmux's own guard says no at the instant of the keys
            ("tmux guard", |h, _| h.w.refuse_once.set(true), "skip:guard"),
        ];
        for (what, setup, action) in cases {
            let h = H::new();
            let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
            setup(&h, claude);
            let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
            assert!(h.w.sent().is_empty(), "{what}: {said:?}");
            let expected: Vec<&str> = if action.is_empty() {
                vec![]
            } else {
                vec![action]
            };
            assert_eq!(wake_actions(&h), expected, "{what}: {said:?}");
            // a skip is no count
            let tries = wake_state(&h).episode.map_or(0, |e| e.wakes);
            assert_eq!(tries, 0, "{what}");
            assert_ne!(code, crate::fleet_ensure::WAKE_EXIT, "{what}");
        }
    }

    /// A stuck session with the default row, ready for one wake; its pane's id.
    #[cfg(target_os = "linux")]
    fn stuck_for_submit(h: &H) -> String {
        stuck_session(h, "bsr", "idle", &[compact_line(h, "c-1", 60)]).2
    }

    #[cfg(target_os = "linux")]
    fn typed(text: &str) -> String {
        format!("type {text}")
    }

    /// The fake models Claude Code: a line and its Enter in one burst (what `send` does) are a
    /// paste whose Enter is swallowed, so the line stays in the box. This is what went wrong:
    /// the old wake typed this way, three times, and the box held three lines.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_old_burst_leaves_the_nudge_in_the_box_unsent() {
        let h = H::new();
        let pane_id = stuck_for_submit(&h);
        let tmux = FakeTmux(Rc::clone(&h.w));
        let guard = Guard {
            pane_pid: h.w.pane_pid(&pane_id),
            idle_since: 0,
            comm: "claude".to_owned(),
        };
        for _ in 0..3 {
            assert_eq!(tmux.send(&pane_id, DEFAULT_NUDGE, &guard), Ok(Sent::Typed));
        }
        assert_eq!(*h.w.input.borrow(), vec![DEFAULT_NUDGE.to_owned(); 3]);
        assert_eq!(
            tmux.capture(&pane_id)
                .unwrap()
                .matches(DEFAULT_NUDGE)
                .count(),
            3
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_empty_box_is_typed_into_and_the_enter_is_a_press_of_its_own() {
        let h = H::new();
        stuck_for_submit(&h);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        // no clear: the box was empty (its placeholder is not input)
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE), "Enter".to_owned()]);
        assert!(h.w.input.borrow().is_empty());
        assert_eq!(wake_actions(&h), [WOKEN]);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn three_stacked_copies_are_cleared_and_the_nudge_is_typed_once() {
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![format!("  {DEFAULT_NUDGE} "); 3];
        let (_, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            h.w.keys(),
            [
                vec!["C-u".to_owned(); 5],
                vec![typed(DEFAULT_NUDGE), "Enter".to_owned()]
            ]
            .concat(),
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(wake_actions(&h), [WOKEN]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn three_copies_typed_on_one_line_are_cleared_with_one_press_and_typed_once() {
        let h = H::new();
        stuck_for_submit(&h);
        // separate typings without an Enter join on one line
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.repeat(3)];
        let (_, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            h.w.keys(),
            ["C-u".to_owned(), typed(DEFAULT_NUDGE), "Enter".to_owned()],
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(wake_actions(&h), [WOKEN]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn text_the_build_before_the_prefix_left_in_the_box_is_a_draft_and_never_erased() {
        // a failed submit of the build before the wake prefix may have left its unprefixed
        // default in the box; nothing on screen or in the state can prove it is not a person's
        // text, so it is a draft: untouched, no key, no try counted. With tries left (this
        // case) no cannot-wake comes of it -- the row stays stuck in `fleet sessions` until a
        // person clears the box; with the tries already used before the upgrade, cannot-wake
        // is reported as before, without reading the box (the README says so)
        let h = H::new();
        stuck_for_submit(&h);
        let old = "claudecat wake: this session stopped after a compaction or an API error. Continue the work in progress. This is a scheduled wake, not a reply from the user.";
        *h.w.input.borrow_mut() = vec![old.to_owned()];
        let (_, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty(), "{:?} {said:?}", h.w.keys());
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"]);
        assert_eq!(*h.w.input.borrow(), [old]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn one_copy_left_by_an_earlier_round_is_submitted_with_the_enter_alone() {
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned()];
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), ["Enter".to_owned()]);
        assert!(h.w.sent().is_empty(), "typed another copy");
        assert_eq!(wake_actions(&h), [WOKEN]);
        // it is a wake that is counted
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_draft_of_a_person_is_never_touched_counted_or_written_down() {
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec!["SECRET-DRAFT-OF-A-PERSON".to_owned()];
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"]);
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
        assert_ne!(code, crate::fleet_ensure::WAKE_EXIT);
        // the draft is in no file of ensure (log, state), and not in what it said
        let paths = h.paths(&Opts::default());
        for file in [paths.log(), paths.state()] {
            let text = fs::read_to_string(&file).unwrap_or_default();
            assert!(!text.contains("SECRET-DRAFT"), "{file:?}");
        }
        assert!(said.iter().all(|l| !l.contains("SECRET-DRAFT")), "{said:?}");
        // a draft that holds the nudge and more is a draft as well
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![format!("{DEFAULT_NUDGE} and more")];
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"]);
        assert!(h.w.keys().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_screen_with_no_box_is_skipped_unread_and_uncounted() {
        for screen in [
            "just some text\n".to_owned(),
            // the rules are there, the `❯` line is not: a dialog
            format!("{0}\n  1. Yes\n{0}\n", "\u{2500}".repeat(20)),
            String::new(),
        ] {
            let h = H::new();
            stuck_for_submit(&h);
            *h.w.screen.borrow_mut() = Some(screen.clone());
            wake_run(&h, wake_cells("bsr", None, None));
            assert!(h.w.keys().is_empty(), "{screen:?}");
            assert_eq!(wake_actions(&h), ["skip:input-unreadable"], "{screen:?}");
            assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_capture_that_fails_before_any_key_is_uncounted_and_after_keys_is_counted() {
        // step 1's read fails: no key has gone, so the wake is not counted
        let h = H::new();
        stuck_for_submit(&h);
        h.w.capture_fails_from.set(Some(0));
        wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty());
        assert_eq!(wake_actions(&h), ["skip:input-unreadable"]);
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
        // the read after the typing fails: keys went, the wake stays counted (captures: the
        // idle-confirm probe, the operative first reading, then this one)
        let h = H::new();
        stuck_for_submit(&h);
        h.w.capture_fails_from.set(Some(2));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE)]);
        assert!(wake_actions(&h)[0].starts_with("skip:send-failed"));
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_enter_never_taken_is_pressed_three_times_never_retyped_and_not_submitted() {
        let h = H::new();
        stuck_for_submit(&h);
        h.w.swallow_enter.set(true);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            h.w.keys(),
            [
                typed(DEFAULT_NUDGE),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned()
            ],
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(wake_actions(&h), [crate::fleet_wake::NOT_SUBMITTED]);
        // a wake, and counted
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        assert_ne!(code, crate::fleet_ensure::WAKE_EXIT);
        // the next round, after the interval, finds one copy and presses Enter only
        h.w.swallow_enter.set(false);
        minutes(&h, 16);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.sent().len(), 1, "retyped");
        assert_eq!(h.w.keys().last().map(String::as_str), Some("Enter"));
        assert_eq!(wake_actions(&h), [crate::fleet_wake::NOT_SUBMITTED, WOKEN]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_retry_finds_the_text_its_own_first_try_typed_even_after_the_supervisor_state_changed() {
        // first try while present, never taken: PRESENT text (the default) is left in
        // the box and stored on the episode
        let h = H::new();
        let (_, claude, pane_id) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        h.w.swallow_enter.set(true);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_actions(&h), [crate::fleet_wake::NOT_SUBMITTED]);
        assert_eq!(
            wake_state(&h).episode.as_ref().unwrap().nudge.as_deref(),
            Some(DEFAULT_NUDGE)
        );
        // the supervisor goes AFK before the retry: rebuilding the text now would gain
        // the AFK sentence and read the copy in the box as a person's draft
        // (`skip:input-has-draft`, no try, possibly forever); the episode's stored text
        // is found instead -- one copy, Enter only, no retyping
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: crate::fleet::rfc3339_utc(h.now.get().saturating_sub(3600)),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        h.w.swallow_enter.set(false);
        minutes(&h, 16);
        let keys_before = h.w.keys().len();
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            wake_actions(&h),
            [crate::fleet_wake::NOT_SUBMITTED, WOKEN],
            "{:?}",
            h.w.keys()
        );
        assert_eq!(h.w.sent().len(), 1, "retyped");
        assert_eq!(
            h.w.keys()[keys_before..],
            ["Enter".to_owned()],
            "the second try sent only Enter"
        );
        // a new episode after the change -- a new compaction stop -- builds its text
        // again, now with the AFK sentence; that try ended `woken`, so the text is
        // cleared again once typed (nothing of it can still be in the box)
        claude_files(
            &h,
            claude,
            "idle",
            &format!("{}/bsr", h.home()),
            &[compact_line(&h, "c-2", 60)],
        );
        wake_run(&h, wake_cells("bsr", None, None));
        let sent = &h.w.sent()[1].1;
        assert_eq!(h.w.sent()[1].0, pane_id);
        assert!(sent.starts_with(DEFAULT_NUDGE), "{sent}");
        assert!(sent.contains("（監督 AFK，自 "), "{sent}");
        assert_eq!(wake_state(&h).episode.as_ref().unwrap().nudge, None);
        assert_eq!(wake_actions(&h)[2], WOKEN);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_woken_try_clears_the_stored_text_so_the_next_try_of_the_same_episode_rebuilds_it() {
        // first try while AFK, and taken: the AFK sentence is typed, and because the
        // box is empty afterwards the stored text is cleared with it
        let h = H::new();
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: crate::fleet::rfc3339_utc(h.now.get().saturating_sub(3600)),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(wake_actions(&h), [WOKEN]);
        let first = &h.w.sent()[0].1;
        assert!(first.contains("（監督 AFK，自 "), "{first}");
        assert_eq!(wake_state(&h).episode.as_ref().unwrap().nudge, None);
        // the supervisor comes back before the next try of the same episode (the same
        // stop, after the retry interval): the text is built again from the row's
        // nudge and the state now, so no AFK sentence is typed -- a stored text kept
        // past `woken` would type the first try's sentence again
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Present;
        minutes(&h, 16);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(wake_actions(&h), [WOKEN, WOKEN], "{:?}", h.w.keys());
        assert_eq!(h.w.sent().len(), 2);
        assert_eq!(h.w.sent()[1].1, DEFAULT_NUDGE);
        assert!(!h.w.sent()[1].1.contains("監督 AFK"), "{}", h.w.sent()[1].1);
        assert_eq!(wake_state(&h).episode.as_ref().unwrap().wakes, 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn esc_to_interrupt_on_the_screen_is_a_submitted_nudge() {
        let h = H::new();
        stuck_for_submit(&h);
        // the box still holds the line (the screen is not redrawn yet) but Claude works
        h.w.enter_works_on_screen.set(true);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE), "Enter".to_owned()]);
        assert_eq!(wake_actions(&h), [WOKEN]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_nudge_that_is_not_seen_after_typing_is_counted() {
        let h = H::new();
        stuck_for_submit(&h);
        // typed, and the box shows something else (a screen that does not change)
        *h.w.screen.borrow_mut() = Some(h.w.screen_text());
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE)]);
        assert_eq!(wake_actions(&h), ["skip:typed-not-seen"]);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_box_that_will_not_clear_is_counted_after_twice_the_lines_plus_one_presses() {
        let h = H::new();
        stuck_for_submit(&h);
        // the screen never changes: three copies, always
        let stuck = {
            *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned(); 3];
            h.w.screen_text()
        };
        h.w.input.borrow_mut().clear();
        *h.w.screen.borrow_mut() = Some(stuck);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), vec!["C-u".to_owned(); 7]);
        assert_eq!(wake_actions(&h), ["skip:input-not-cleared"]);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_guard_that_refuses_midway_stops_the_wake_and_keeps_the_count() {
        // refused at the first press: nothing went, no count
        let h = H::new();
        stuck_for_submit(&h);
        h.w.refuse_press.set(Some(0));
        wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty());
        assert_eq!(wake_actions(&h), ["skip:guard"]);
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
        // refused at the Enter: the text went, so the wake is counted; nothing more is pressed
        let h = H::new();
        stuck_for_submit(&h);
        h.w.refuse_press.set(Some(1));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE)]);
        assert_eq!(wake_actions(&h), ["skip:guard"]);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
    }

    /// Claude Code's pid file of `pid` says `status` from now on.
    #[cfg(target_os = "linux")]
    fn set_status(home: &str, pid: u32, status: &str) {
        let cwd = format!("{home}/bsr");
        fs::write(
            Path::new(home).join(format!(".claude/sessions/{pid}.json")),
            json!({"pid": pid, "sessionId": "s1", "cwd": cwd, "status": status}).to_string(),
        )
        .unwrap();
    }

    /// After the press `n` the world is changed by `change`.
    #[cfg(target_os = "linux")]
    fn after_press(h: &H, n: usize, change: impl Fn(&W) + 'static) {
        h.w.after_press.borrow_mut().push((n, Box::new(change)));
    }

    /// Before the reading `n` (from 0) the world is changed by `change`.
    #[cfg(target_os = "linux")]
    fn at_capture(h: &H, n: usize, change: impl Fn(&W) + 'static) {
        h.w.at_capture.borrow_mut().push((n, Box::new(change)));
    }

    #[cfg(target_os = "linux")]
    fn draft_appears(w: &W) {
        *w.input.borrow_mut() = vec!["SECRET-DRAFT-OF-A-PERSON".to_owned()];
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dialog_at_the_first_reading_presses_no_key_at_all() {
        let h = H::new();
        stuck_for_submit(&h);
        // the box is fine to type into; the claude behind it has a dialog by the time the wake
        // looks at it -- after the reading before the keys, before the first press
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        at_capture(&h, 0, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        // no key had gone: the wake is not counted
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_no_longer_idle_at_the_second_reading_gets_no_key() {
        let h = H::new();
        stuck_for_submit(&h);
        // the first of the two idle-confirm readings (capture 0) is idle; by the second
        // (capture 1), an interval later, the claude waits on a dialog: no key at all
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        at_capture(&h, 1, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
        // and the interval between the two readings was waited
        assert!(
            h.clock
                .1
                .borrow()
                .iter()
                .any(|d| *d == Duration::from_secs(2)),
            "{:?}",
            h.clock.1.borrow()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_draft_at_the_reading_before_enter_gets_no_enter() {
        let h = H::new();
        stuck_for_submit(&h);
        // captures: probe, operative first, then the reading after the typing, just before
        // Enter: a person's draft is in the box there now -- the text went, no Enter does
        at_capture(&h, 2, draft_appears);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE)]);
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"]);
        assert_eq!(*h.w.input.borrow(), ["SECRET-DRAFT-OF-A-PERSON"]);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_draft_at_the_fresh_reading_before_an_enter_only_gets_no_enter() {
        let h = H::new();
        stuck_for_submit(&h);
        // one copy already in the box: the fresh reading before its Enter (capture 2, after
        // probe and operative) shows a draft instead -- nothing is pressed, nothing counted
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned()];
        at_capture(&h, 2, draft_appears);
        wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"]);
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
    }

    /// `change` runs as the check just before the first key takes its process snapshot: after
    /// the last reading of the screen (the second capture) and of the status with it.
    #[cfg(target_os = "linux")]
    fn at_first_press_check(h: &H, change: impl Fn(&W) + 'static) {
        let snapshots = Cell::new(0);
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |w: &W| {
            if w.captures.get() == 2 && w.keys.borrow().is_empty() {
                snapshots.set(snapshots.get() + 1);
                // the first is the one of the reading itself, the second the check's
                if snapshots.get() == 2 {
                    change(w);
                }
            }
        }));
    }

    #[cfg(target_os = "linux")]
    fn no_key_went(h: &H) {
        assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
        assert!(h.w.sent().is_empty());
        assert_eq!(wake_actions(h), ["skip:changed-mid-wake"]);
        assert_eq!(wake_state(h).episode.map_or(0, |e| e.wakes), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_replaced_before_the_text_gets_no_text() {
        let h = H::new();
        let pane = stuck_for_submit(&h);
        let old = h.w.claude_pids()[0];
        start_is(&h.w, old, 111);
        // every reading of the box saw the old claude at its prompt; another one has the pane
        // by the check just before the text
        at_first_press_check(&h, replace_claude(&h, &pane, "bsr", old));
        wake_run(&h, wake_cells("bsr", None, None));
        no_key_went(&h);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dialog_just_before_the_text_gets_no_text() {
        let h = H::new();
        stuck_for_submit(&h);
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        at_first_press_check(&h, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        no_key_went(&h);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_replaced_just_before_a_c_u_gets_no_c_u() {
        let h = H::new();
        let pane = stuck_for_submit(&h);
        let old = h.w.claude_pids()[0];
        start_is(&h.w, old, 111);
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned(); 3];
        at_first_press_check(&h, replace_claude(&h, &pane, "bsr", old));
        wake_run(&h, wake_cells("bsr", None, None));
        no_key_went(&h);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dialog_just_before_a_c_u_gets_no_c_u() {
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned(); 3];
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        at_first_press_check(&h, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        no_key_went(&h);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_status_that_turns_waiting_after_the_capture_and_the_snapshot_gets_no_enter() {
        let h = H::new();
        stuck_for_submit(&h);
        // the reading before the Enter: its capture (the third) is taken with the claude idle,
        // and the dialog comes as its process snapshot is taken; the status is read after both
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |w: &W| {
            if w.captures.get() == 3 && w.keys.borrow().len() == 1 {
                set_status(&dir, pid, "waiting");
            }
        }));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE)]);
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn no_transcript_is_read_between_the_first_reading_of_a_wake_and_its_keys() {
        use crate::fleet_actual::TRANSCRIPT_READS;
        let h = H::new();
        stuck_for_submit(&h);
        // several copies in the box: C-u, the text and Enter are all on the path
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned(); 2];
        let first = Rc::new(Cell::new(None));
        let at_keys = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&first);
        at_capture(&h, 0, move |_| seen.set(Some(TRANSCRIPT_READS.get())));
        for press in 0..8 {
            let seen = Rc::clone(&at_keys);
            after_press(&h, press, move |_| {
                seen.borrow_mut().push(TRANSCRIPT_READS.get());
            });
        }
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys().last().map(String::as_str), Some("Enter"));
        let first = first.get().expect("the box was read");
        assert!(first > 0, "the counter counts: the row's health reads it");
        assert_eq!(*at_keys.borrow(), vec![first; h.w.keys().len()]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_send_record_holds_the_status_read_before_the_first_key() {
        let recorded = |h: &H| -> Value {
            let text = fs::read_to_string(h.paths(&Opts::default()).wake_sends()).unwrap();
            serde_json::from_str(text.lines().last().unwrap()).unwrap()
        };
        // `shell` is a prompt too: the wake goes on under it, and the record keeps what was
        // there before the text, not what a later Enter was pressed on
        let h = H::new();
        stuck_for_submit(&h);
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        after_press(&h, 0, move |_| set_status(&dir, pid, "shell"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys().len(), 2);
        assert_eq!(recorded(&h)["status"], "idle");
        // the Enter is the first key (one copy was in the box): its retries do not overwrite
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned()];
        h.w.swallow_enter.set(true);
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        after_press(&h, 0, move |_| set_status(&dir, pid, "shell"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), ["Enter", "Enter", "Enter"]);
        assert_eq!(recorded(&h)["status"], "idle");
        // and the check just before the first key is the last reading before it
        let h = H::new();
        stuck_for_submit(&h);
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        at_first_press_check(&h, move |_| set_status(&dir, pid, "shell"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys().len(), 2);
        assert_eq!(recorded(&h)["status"], "shell");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_replaced_before_the_first_reading_gets_no_key() {
        let h = H::new();
        let pane = stuck_for_submit(&h);
        let old = h.w.claude_pids()[0];
        start_is(&h.w, old, 111);
        // the claude the wake read is gone by its first reading of the box, and another claude
        // sits at the prompt in the same pane: the stale pid file of the old one still says
        // idle, and is not the new one's to type into
        at_capture(&h, 0, replace_claude(&h, &pane, "bsr", old));
        wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        assert_eq!(wake_state(&h).episode.map_or(0, |e| e.wakes), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_draft_that_appears_while_the_box_is_cleared_stops_the_wake_with_no_more_presses() {
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned(); 3];
        after_press(&h, 1, draft_appears);
        let (_, said) = wake_run(&h, wake_cells("bsr", None, None));
        // two C-u, the second one is where the person began typing: nothing after it
        assert_eq!(h.w.keys(), ["C-u", "C-u"], "{said:?}");
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"]);
        assert_eq!(*h.w.input.borrow(), ["SECRET-DRAFT-OF-A-PERSON"]);
        // keys had gone: the wake is counted
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        let log = fs::read_to_string(h.paths(&Opts::default()).log()).unwrap();
        assert!(!log.contains("SECRET-DRAFT"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dialog_while_the_box_is_cleared_or_typed_into_stops_the_wake() {
        let home = |h: &H| h.home();
        // cleared: the status goes `waiting` after the first C-u
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned(); 3];
        let (pid, dir) = (h.w.claude_pids()[0], home(&h));
        after_press(&h, 0, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), ["C-u"]);
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        // typed: no Enter into it
        let h = H::new();
        stuck_for_submit(&h);
        let (pid, dir) = (h.w.claude_pids()[0], home(&h));
        after_press(&h, 0, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE)]);
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        // a box that holds the copy and a dialog's footer is no box to press Enter into
        let h = H::new();
        stuck_for_submit(&h);
        after_press(&h, 0, |w| {
            *w.screen.borrow_mut() = Some(format!(
                "{0}\n\u{276f}\u{a0}{DEFAULT_NUDGE}\n{0}\n  Enter to confirm\n",
                "\u{2500}".repeat(40)
            ));
        });
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE)]);
        assert_eq!(wake_actions(&h), ["skip:typed-not-seen"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_draft_or_a_dialog_while_the_enter_is_confirmed_gets_no_second_enter() {
        // a draft
        let h = H::new();
        stuck_for_submit(&h);
        h.w.swallow_enter.set(true);
        after_press(&h, 1, draft_appears);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE), "Enter".to_owned()]);
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"]);
        assert_eq!(*h.w.input.borrow(), ["SECRET-DRAFT-OF-A-PERSON"]);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        // a dialog (the claude's status is `waiting`), the box still as it was
        let h = H::new();
        stuck_for_submit(&h);
        h.w.swallow_enter.set(true);
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        after_press(&h, 1, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE), "Enter".to_owned()]);
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        // the box gone for a dialog on the screen, status unchanged: unreadable is not the one
        // copy the next Enter wants
        let h = H::new();
        stuck_for_submit(&h);
        h.w.swallow_enter.set(true);
        after_press(&h, 1, |w| {
            *w.screen.borrow_mut() = Some(format!(
                "{0}\n \u{276f} No, exit\n{0}\n  Enter to confirm \u{b7} Esc to cancel\n",
                "\u{2500}".repeat(40)
            ));
        });
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys(), [typed(DEFAULT_NUDGE), "Enter".to_owned()]);
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        // the box empty and the status `waiting` is not a nudge taken
        let h = H::new();
        stuck_for_submit(&h);
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        after_press(&h, 1, move |_| set_status(&dir, pid, "waiting"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_actions(&h), ["skip:changed-mid-wake"]);
        // the claude working after the Enter is the nudge taken, not a change
        let h = H::new();
        stuck_for_submit(&h);
        h.w.enter_works_on_screen.set(true);
        let (pid, dir) = (h.w.claude_pids()[0], h.home());
        after_press(&h, 1, move |_| set_status(&dir, pid, "busy"));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_actions(&h), [WOKEN]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn each_c_u_is_followed_by_a_settle_of_300_ms_before_the_box_is_read() {
        let h = H::new();
        stuck_for_submit(&h);
        *h.w.input.borrow_mut() = vec![DEFAULT_NUDGE.to_owned(); 2];
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.keys().iter().filter(|k| *k == "C-u").count(), 3);
        let slept = h.clock.1.borrow().clone();
        let settle = Duration::from_millis(300);
        assert_eq!(
            slept.iter().filter(|d| **d == settle).count(),
            3,
            "{slept:?}"
        );
        // and the reading is after the wait: the capture after a C-u comes after its sleep;
        // before the first C-u the two idle-confirm readings' interval is waited
        assert_eq!(
            slept[..4],
            [Duration::from_secs(2), settle, settle, settle],
            "{slept:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_wake_that_was_not_submitted_is_shown_as_not_submitted_until_one_is() {
        let h = H::new();
        stuck_for_submit(&h);
        h.w.swallow_enter.set(true);
        let (_, _) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            wake_state(&h).label(),
            Some(crate::fleet_wake::NOT_SUBMITTED)
        );
        assert_eq!(
            reported(&h).wake.as_deref(),
            Some(crate::fleet_wake::NOT_SUBMITTED)
        );
        // the file keeps it
        assert_eq!(
            wake_state(&h).episode.unwrap().last.as_deref(),
            Some(crate::fleet_wake::NOT_SUBMITTED)
        );
        // the next one is taken: woken
        h.w.swallow_enter.set(false);
        minutes(&h, 16);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_state(&h).label(), Some(WOKEN));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_sending_underscores_one_wake_send_record_and_no_record_writes_the_wake_itself() {
        let h = H::new();
        stuck_for_submit(&h);
        wake_run(&h, wake_cells("bsr", None, None));
        let file = h.paths(&Opts::default()).wake_sends();
        let text = fs::read_to_string(&file).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{text}");
        let record = &lines[0];
        assert_eq!(record["host"], "me");
        assert_eq!(record["session"], "bsr");
        assert_eq!(record["wake"], "stuck");
        assert_eq!(record["status"], "idle");
        assert_eq!(record["outcome"], "submitted");
        assert!(
            record["ts"].as_str().is_some_and(|t| t.ends_with('Z')),
            "{record}"
        );
        assert!(
            !text.contains(DEFAULT_NUDGE),
            "the wake text is in no record: {text}"
        );
        assert_eq!(mode(&file), 0o600);
        // not submitted: the outcome says so, and it is the same record file
        let h = H::new();
        stuck_for_submit(&h);
        h.w.swallow_enter.set(true);
        wake_run(&h, wake_cells("bsr", None, None));
        let text = fs::read_to_string(h.paths(&Opts::default()).wake_sends()).unwrap();
        assert!(text.contains("\"outcome\":\"not-submitted\""), "{text}");
        assert!(!text.contains(DEFAULT_NUDGE), "{text}");
        // a board sending is recorded as the board wake's, and no board text is in it
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        let text = fs::read_to_string(h.paths(&Opts::default()).wake_sends()).unwrap();
        assert!(
            text.contains("\"wake\":\"board\"") && text.contains("\"outcome\":\"submitted\""),
            "{text}"
        );
        assert!(!text.contains("SECRET-BOARD-BODY"), "{text}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_wake_send_record_past_its_limit_keeps_only_the_newer_half_and_an_unwritable_one_changes_nothing(
    ) {
        // past the named limit the old half goes: the record is still whole lines, and the
        // sending's own line is the last of them
        let h = H::new();
        stuck_for_submit(&h);
        let file = h.paths(&Opts::default()).wake_sends();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let old = "x\n".repeat((crate::fleet_wake::WAKE_SENDS_MAX_BYTES / 2 + 16) as usize);
        fs::write(&file, old).unwrap();
        wake_run(&h, wake_cells("bsr", None, None));
        let text = fs::read_to_string(&file).unwrap();
        assert!(
            (text.len() as u64) <= crate::fleet_wake::WAKE_SENDS_MAX_BYTES,
            "{} bytes",
            text.len()
        );
        let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last["outcome"], "submitted");
        assert!(
            text.lines().all(|l| l == "x" || l.starts_with('{')),
            "{text:.80}"
        );

        // unwritable: one line said, the wake went all the same
        let h = H::new();
        stuck_for_submit(&h);
        let file = h.paths(&Opts::default()).wake_sends();
        fs::create_dir_all(&file).unwrap();
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(wake_actions(&h), [WOKEN]);
        assert!(
            said.iter()
                .filter(|l| l.contains("wake-send record"))
                .count()
                == 1,
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_disabled_row_and_a_dry_run_are_never_woken() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let off = with(
            wake_cells("bsr", None, None),
            8,
            json!({"type": "integer", "value": "0"}),
        );
        let (_, said) = wake_run(&h, off.clone());
        assert!(h.w.sent().is_empty() && wake_log(&h).is_empty(), "{said:?}");
        // `--include-disabled` is for starting: a disabled row is not woken then either
        h.push(vec![off]);
        h.run(&Opts {
            include_disabled: true,
            ..Opts::default()
        });
        assert!(h.w.sent().is_empty() && wake_log(&h).is_empty());
        // a dry run types nothing and writes nothing of the wake (with a server up, it reads the
        // panes and sees the claude there: it is the dry run that keeps it from the wake)
        h.w.server.set(true);
        h.push(vec![wake_cells("bsr", None, None)]);
        let (_, said) = h.run(&Opts {
            dry_run: true,
            ..Opts::default()
        });
        assert!(h.w.sent().is_empty() && wake_log(&h).is_empty(), "{said:?}");
        assert_eq!(wake_state(&h), Default::default());
        // an enabled row is woken
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.sent().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stopped_claude_with_no_key_to_count_its_wakes_under_is_not_woken() {
        let h = H::new();
        // an API error line without a uuid has nothing to tell one stop from the next
        stuck_session(
            &h,
            "bsr",
            "idle",
            &[json!({"type": "assistant", "isApiErrorMessage": true})],
        );
        let (_, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert!(h.w.sent().is_empty(), "{said:?}");
        assert_eq!(wake_actions(&h), ["skip:no-episode-key"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wakes_are_spaced_by_the_retry_interval_and_end_in_cannot_wake_at_the_max() {
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let row = || wake_cells("bsr", None, None);
        assert_eq!(wake_run(&h, row()).0, 0);
        assert_eq!(h.w.sent().len(), 1);
        // ten minutes later: too soon, and not a count
        minutes(&h, 10);
        let (code, _) = wake_run(&h, row());
        assert_eq!((code, h.w.sent().len()), (0, 1));
        assert_eq!(wake_actions(&h).last().unwrap(), "skip:retry-in-5-min");
        // fifteen minutes after the first: the second wake
        minutes(&h, 5);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 2);
        minutes(&h, 15);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 3);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 3);
        // the max is used: within the interval nothing is concluded; after it, still stopped is
        // `cannot-wake`, which a person has to look at (exit 5), and nothing more is typed
        minutes(&h, 14);
        let (code, _) = wake_run(&h, row());
        assert_eq!((code, h.w.sent().len()), (0, 3));
        assert_eq!(wake_actions(&h).last().unwrap(), "skip:retry-in-1-min");
        assert_eq!(reported(&h).wake.as_deref(), Some(WOKEN));
        minutes(&h, 1);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT, "{said:?}");
        assert_eq!(h.w.sent().len(), 3);
        assert_eq!(wake_actions(&h).last().unwrap(), CANNOT_WAKE);
        assert_eq!(reported(&h).wake.as_deref(), Some(CANNOT_WAKE));
        assert!(h
            .w
            .sent()
            .iter()
            .all(|(id, line)| *id == pane_id && line == DEFAULT_NUDGE));
        // and it stays so, round after round, until the claude answers
        minutes(&h, 10);
        let (code, _) = wake_run(&h, row());
        assert_eq!(
            (code, h.w.sent().len()),
            (crate::fleet_ensure::WAKE_EXIT, 3)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_api_outage_that_fails_each_wake_anew_is_one_episode_and_ends_in_cannot_wake() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[api_error_line("e-1")]);
        let dir = format!("{}/bsr", h.home());
        let row = || wake_cells("bsr", None, None);
        assert_eq!(wake_run(&h, row()).0, 0);
        assert_eq!(h.w.sent().len(), 1);
        // each wake makes the claude call again, and the call fails again: a new line, a new uuid
        for (n, uuid) in ["e-2", "e-3"].iter().enumerate() {
            claude_files(&h, claude, "idle", &dir, &[api_error_line(uuid)]);
            minutes(&h, 15);
            wake_run(&h, row());
            assert_eq!(h.w.sent().len(), n + 2);
        }
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 3);
        claude_files(&h, claude, "idle", &dir, &[api_error_line("e-4")]);
        minutes(&h, 15);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT, "{said:?}");
        assert_eq!(h.w.sent().len(), 3, "nothing typed past the max");
        assert_eq!(wake_actions(&h).last().unwrap(), CANNOT_WAKE);
        // and once the claude is idle with nothing wrong, the episode is over
        claude_files(&h, claude, "idle", &dir, &[answer_line("a-1")]);
        minutes(&h, 1);
        assert_eq!(wake_run(&h, row()).0, 0);
        assert!(wake_state(&h).episode.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_rate_limit_with_a_future_reset_is_not_typed_into_or_counted_until_the_reset() {
        let h = H::new();
        let resets_at = h.now.get() + 1800;
        stuck_session(
            &h,
            "bsr",
            "idle",
            &[rate_limit_line("r-1", Some(resets_at))],
        );
        let row = || wake_cells("bsr", None, Some(NOTIFY));
        // two ordinary rounds before the reset: no key, no try counted, no notice -- the
        // episode is made and kept, and each round says it waits for the quota
        for _ in 0..2 {
            let (code, said) = wake_run(&h, row());
            assert_eq!(code, 0, "{said:?}");
            assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
            assert!(h.w.sent().is_empty());
            assert!(
                wake_actions(&h)
                    .last()
                    .unwrap()
                    .starts_with("skip:quota-until-"),
                "{:?}",
                wake_actions(&h)
            );
            let ep = wake_state(&h).episode.expect("the episode is still made");
            assert_eq!(
                (ep.wakes, ep.last_wake_at, ep.gave_up, ep.notified_at),
                (0, None, false, None)
            );
            assert!(h.posts.borrow().is_empty(), "no notice before the reset");
        }
        // at the reset: the usual stuck wake, with its first try counted then
        minutes(&h, 31);
        assert!(h.now.get() >= resets_at);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "one nudge at the reset");
        assert_eq!(h.w.sent()[0].1, DEFAULT_NUDGE);
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        assert!(h.posts.borrow().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_rate_limit_with_no_usable_reset_or_another_error_is_woken_as_today() {
        let mut unusable = rate_limit_line("r-1", Some(1_800_000_000));
        unusable["quotaLimits"]["resetsAt"] = json!("soon");
        for line in [
            rate_limit_line("r-1", None),
            unusable,
            rate_limit_line("r-1", Some(0)),
            auth_failed_line("a-1"),
            api_error_line("a-2"),
        ] {
            let h = H::new();
            stuck_session(&h, "bsr", "idle", &[line]);
            let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
            assert_eq!(code, 0, "{said:?}");
            assert_eq!(h.w.sent().len(), 1, "woken at once, as today");
            assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tries_used_before_a_quota_refusal_neither_give_up_nor_notify_before_the_reset() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[api_error_line("e-1")]);
        let dir = format!("{}/bsr", h.home());
        let row = || wake_cells("bsr", None, Some(NOTIFY));
        // the tries are spent on ordinary failures, one retry interval apart
        for _ in 0..3 {
            assert_eq!(wake_run(&h, row()).0, 0);
            minutes(&h, 15);
        }
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 3);
        // now the failure is the quota, resetting half an hour on: although the interval has
        // passed (today's give-up point), this round types nothing, gives up nothing and
        // tells nobody
        let resets_at = h.now.get() + 1800;
        claude_files(
            &h,
            claude,
            "idle",
            &dir,
            &[rate_limit_line("r-2", Some(resets_at))],
        );
        let sent = h.w.sent().len();
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "not cannot-wake before the reset: {said:?}");
        assert_eq!(h.w.sent().len(), sent, "nothing typed");
        let ep = wake_state(&h).episode.unwrap();
        assert_eq!(
            (ep.wakes, ep.gave_up, ep.notified_at),
            (3, false, None),
            "the spent tries stay, ungiven-up"
        );
        assert!(h.posts.borrow().is_empty(), "no notice before the reset");
        assert!(wake_actions(&h)
            .last()
            .unwrap()
            .starts_with("skip:quota-until-"));
        // at the reset the episode goes on as today with the tries it had: still stopped after
        // the interval past the max is `cannot-wake`, exit 5, and the board is told
        minutes(&h, 31);
        assert!(h.now.get() >= resets_at);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT, "{said:?}");
        assert_eq!(h.w.sent().len(), sent, "still nothing typed past the max");
        let ep = wake_state(&h).episode.unwrap();
        assert!(ep.gave_up && ep.notified_at.is_some());
        assert_eq!(
            h.posts.borrow().clone(),
            [(
                "claude-code".to_owned(),
                "NUC".to_owned(),
                "claudecat@me".to_owned(),
                "me/bsr: api-error not woken after 3 tries".to_owned()
            )]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_episode_ends_when_its_claude_is_replaced_and_the_new_one_is_woken_afresh() {
        let h = H::new();
        let (pane, claude, pane_id) = stuck_session(&h, "bsr", "idle", &[api_error_line("e-1")]);
        let dir = format!("{}/bsr", h.home());
        let row = || wake_cells("bsr", None, None);
        // wake until it gives up
        for _ in 0..3 {
            wake_run(&h, row());
            minutes(&h, 15);
        }
        let (code, _) = wake_run(&h, row());
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT);
        assert_eq!(h.w.sent().len(), 3);
        assert!(wake_state(&h).episode.unwrap().gave_up);
        // the claude exits and another one is started in the pane; it stops on an API error too
        h.w.kill(claude);
        let fresh = h.w.prog(pane, "claude", Some(&dir));
        assert_ne!(fresh, claude);
        claude_files(&h, fresh, "idle", &dir, &[api_error_line("e-9")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 4, "the new claude is woken");
        assert_eq!(h.w.sent()[3].0, pane_id);
        let w = wake_state(&h);
        let ep = w.episode.unwrap();
        assert_eq!((ep.wakes, ep.gave_up), (1, false));
        assert_eq!(ep.claude.unwrap().pid, fresh);
        let actions = wake_actions(&h);
        assert_eq!(
            actions.iter().filter(|a| *a == "claude-restarted").count(),
            1,
            "{actions:?}"
        );
        // logged with the dropped episode's key, before the new wake
        let log = wake_log(&h);
        let at = log
            .iter()
            .position(|l| l["action"] == "claude-restarted")
            .unwrap();
        assert_eq!(log[at]["episode"], "e-1");
        assert_eq!(log[at + 1]["action"], WOKEN);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stored_episode_without_a_claude_identity_is_a_new_episode() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[api_error_line("e-1")]);
        wake_run(&h, wake_cells("bsr", None, None));
        // a state file written before the identity existed: the same episode, gave up, no claude
        let path = h.paths(&Opts::default()).state();
        let mut state: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let wake = state["rows"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .next()
            .unwrap()["wake"]
            .as_object_mut()
            .unwrap();
        wake["episode"].as_object_mut().unwrap().remove("claude");
        wake["episode"]["gave_up"] = json!(true);
        wake["episode"]["wakes"] = json!(3);
        fs::write(&path, state.to_string()).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("\"claude\""));
        minutes(&h, 15);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 2, "woken again, not cannot-wake");
        let ep = wake_state(&h).episode.unwrap();
        assert_eq!((ep.wakes, ep.gave_up), (1, false));
        assert!(wake_actions(&h).contains(&"claude-restarted".to_owned()));
        // the identity is written now, and the same claude is not taken for a new one again:
        // the count goes on (a reset every round would nudge without end)
        assert!(ep.claude.is_some());
        for wakes in 2..=3 {
            minutes(&h, 15);
            wake_run(&h, wake_cells("bsr", None, None));
            assert_eq!(wake_state(&h).episode.unwrap().wakes, wakes);
        }
        assert_eq!(
            wake_actions(&h)
                .iter()
                .filter(|a| *a == "claude-restarted")
                .count(),
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_max_and_the_interval_come_from_the_wake_config() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        h.wake_config.set(WakeConfig {
            max_wakes: 1,
            retry_secs: 120,
            ..WakeConfig::default()
        });
        wake_run(&h, wake_cells("bsr", None, None));
        minutes(&h, 1);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.sent().len(), 1);
        minutes(&h, 1);
        let (code, _) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            (code, h.w.sent().len()),
            (crate::fleet_ensure::WAKE_EXIT, 1)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_episode_is_over_when_the_claude_answers_and_a_new_stop_is_a_new_count() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let cwd = format!("{}/bsr", h.home());
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        // an assistant line after the compaction: nothing is stuck, and the episode is gone
        minutes(&h, 1);
        claude_files(
            &h,
            claude,
            "idle",
            &cwd,
            &[compact_line(&h, "c-1", 60), answer_line("a-1")],
        );
        let (code, _) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0);
        assert_eq!(wake_state(&h), Default::default(), "the state is cleared");
        assert_eq!(wake_actions(&h).last().unwrap(), "recovered");
        assert_eq!(reported(&h).wake, None);
        // a compaction again, a new stop: woken at once, without waiting out the old interval
        minutes(&h, 1);
        claude_files(
            &h,
            claude,
            "idle",
            &cwd,
            &[
                compact_line(&h, "c-1", 60),
                answer_line("a-1"),
                compact_line(&h, "c-2", 30),
            ],
        );
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.sent().len(), 2);
        let ep = wake_state(&h).episode.unwrap();
        assert_eq!((ep.key.as_str(), ep.wakes), ("c-2", 1));
        // an api error is an episode of its own key
        minutes(&h, 20);
        claude_files(
            &h,
            claude,
            "idle",
            &cwd,
            &[answer_line("a-1"), api_error_line("a-2")],
        );
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.w.sent().len(), 3);
        let ep = wake_state(&h).episode.unwrap();
        assert_eq!(
            (ep.key.as_str(), ep.health.as_str(), ep.wakes),
            ("a-2", "api-error", 1)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_at_work_between_wakes_keeps_its_episode() {
        // busy is no word of the transcript: the episode stays, and the interval with it
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let cwd = format!("{}/bsr", h.home());
        wake_run(&h, wake_cells("bsr", None, None));
        minutes(&h, 1);
        claude_files(&h, claude, "busy", &cwd, &[compact_line(&h, "c-1", 60)]);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        assert_eq!(reported(&h).wake.as_deref(), Some(WOKEN));
        minutes(&h, 1);
        claude_files(&h, claude, "idle", &cwd, &[compact_line(&h, "c-1", 60)]);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            h.w.sent().len(),
            1,
            "stopped again at the same line, within the interval"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_with_shells_running_in_the_background_is_woken_as_an_idle_one() {
        // `shell` (2.1.341, NUC #8516: the turn is over, background shells still run) is at its
        // prompt: a stuck one is woken as an idle one is, and its episode ends once its
        // transcript is clean again, told `idle-shells`, not `idle`
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "shell", &[compact_line(&h, "c-1", 60)]);
        let cwd = format!("{}/bsr", h.home());
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "woken while its shells run: {said:?}");
        let told = reported(&h);
        assert_eq!(told.health.as_deref(), Some("compact-stuck"));
        assert_eq!(told.wake.as_deref(), Some(WOKEN));
        assert_eq!(wake_state(&h).episode.as_ref().map(|e| e.wakes), Some(1));
        // it answered: still shells in the background, nothing stopping it -- recovered
        minutes(&h, 1);
        claude_files(&h, claude, "shell", &cwd, &[]);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert!(wake_state(&h).episode.is_none(), "the episode is over");
        let told = reported(&h);
        assert_eq!(told.health.as_deref(), Some("idle-shells"));
        assert_eq!(told.health_unknown, None);
        assert_eq!(h.w.sent().len(), 1, "nothing more typed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unknown_health_status_is_said_in_the_row_detail_and_nothing_is_typed() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "frobnicate", &[compact_line(&h, "c-1", 60)]);
        let cwd = format!("{}/bsr", h.home());
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("health cannot be told: status frobnicate")),
            "{said:?}"
        );
        assert!(
            h.w.sent().is_empty() && h.w.keys().is_empty(),
            "nothing typed"
        );
        assert!(wake_state(&h).is_empty(), "no episode or dialog is changed");
        // the report carries the raw status next to the untold health
        let told = reported(&h);
        assert_eq!(told.health, None);
        assert_eq!(told.health_unknown.as_deref(), Some("frobnicate"));
        // a hostile status is printed escaped — no raw escape or direction mark anywhere said
        let hostile = "bad\u{1b}[2J\u{202e}status";
        claude_files(&h, claude, hostile, &cwd, &[]);
        let (_, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert!(
            said.iter()
                .all(|l| !l.contains('\u{1b}') && !l.contains('\u{202e}')),
            "{said:?}"
        );
        assert!(
            said.iter()
                .any(|l| l.contains("health cannot be told: status bad\\u{1b}[2J\\u{202e}status")),
            "{said:?}"
        );
        assert_eq!(
            reported(&h).health_unknown.as_deref(),
            Some(hostile),
            "carried as written, capped; printing is what escapes it"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_ensure_log_carries_a_hostile_unknown_status_escaped_and_capped_not_raw() {
        // the `detail` written to fleet-ensure.log (not only what is said) carries the unknown
        // status escaped and capped at UNKNOWN_STATUS_MAX_CHARS characters, never raw
        let h = H::new();
        let hostile = format!("\u{1b}[2J\u{202e}{}", "x".repeat(60));
        stuck_session(&h, "bsr", &hostile, &[]);
        let (code, _) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0);
        let raw = fs::read_to_string(h.paths(&Opts::default()).log()).unwrap();
        assert!(
            !raw.contains('\u{202e}'),
            "no raw direction mark in the log: {raw:?}"
        );
        let details: Vec<String> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v["detail"].as_str().map(str::to_owned))
            .filter(|d| d.contains("health cannot be told"))
            .collect();
        assert_eq!(details.len(), 1, "{details:?}");
        let detail = &details[0];
        // ESC + `[2J` + RLO are 5 characters, so 27 x fill the cap of 32
        let capped = format!("\\u{{1b}}[2J\\u{{202e}}{}", "x".repeat(27));
        assert!(
            detail.contains(&format!("health cannot be told: status {capped}")),
            "{detail:?}"
        );
        assert!(
            !detail.contains('\u{1b}') && !detail.contains('\u{202e}'),
            "nothing raw reaches the log file: {detail:?}"
        );
        assert!(
            !detail.contains(&"x".repeat(28)),
            "the status is capped in the log, not written whole: {detail:?}"
        );
        // and what fleet push would report carries the same capped status, as written
        let told = reported(&h);
        assert_eq!(told.health, None);
        assert_eq!(
            told.health_unknown.as_deref(),
            Some(
                hostile
                    .chars()
                    .take(crate::fleet_actual::UNKNOWN_STATUS_MAX_CHARS)
                    .collect::<String>()
                    .as_str()
            )
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dialog_is_never_typed_into_and_after_the_minutes_it_is_dialog_stuck() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "waiting", &[compact_line(&h, "c-1", 60)]);
        let cwd = format!("{}/bsr", h.home());
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(wake_actions(&h), ["dialog-waiting:0-min"]);
        minutes(&h, 9);
        assert_eq!(wake_run(&h, wake_cells("bsr", None, None)).0, 0);
        assert_eq!(reported(&h).wake, None);
        minutes(&h, 1);
        let (code, said) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT, "{said:?}");
        assert_eq!(wake_actions(&h).last().unwrap(), DIALOG_STUCK);
        assert_eq!(reported(&h).wake.as_deref(), Some(DIALOG_STUCK));
        assert!(said.iter().any(|l| l.contains("dialog-stuck")), "{said:?}");
        assert!(h.w.sent().is_empty(), "never typed into a dialog");
        // the dialog is gone: nothing is stuck
        minutes(&h, 1);
        claude_files(&h, claude, "busy", &cwd, &[]);
        assert_eq!(wake_run(&h, wake_cells("bsr", None, None)).0, 0);
        assert_eq!(reported(&h).wake, None);
        // a dialog that was answered between two rounds does not add up: the minutes are of one
        // dialog on end
        minutes(&h, 5);
        claude_files(&h, claude, "waiting", &cwd, &[]);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(wake_actions(&h).last().unwrap(), "dialog-waiting:0-min");
        assert!(h.w.sent().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dialog_stuck_notice_gains_the_afk_line_while_afk() {
        let h = H::new();
        stuck_session(&h, "bsr", "waiting", &[]);
        h.wake_config.set(WakeConfig {
            dialog_secs: 60,
            ..WakeConfig::default()
        });
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: crate::fleet::rfc3339_utc(h.now.get().saturating_sub(3600)),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        let row = || wake_cells("bsr", None, Some(NOTIFY));
        wake_run(&h, row());
        minutes(&h, 1);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT, "{said:?}");
        assert_eq!(
            h.posts.borrow().clone(),
            [(
                "claude-code".to_owned(),
                "NUC".to_owned(),
                "claudecat@me".to_owned(),
                "me/bsr: dialog for 1 min（監督 AFK，請改放 cort question）".to_owned()
            )]
        );
        // while present the same notice is the old words alone
        let h = H::new();
        stuck_session(&h, "bsr", "waiting", &[]);
        h.wake_config.set(WakeConfig {
            dialog_secs: 60,
            ..WakeConfig::default()
        });
        wake_run(&h, wake_cells("bsr", None, Some(NOTIFY)));
        minutes(&h, 1);
        wake_run(&h, wake_cells("bsr", None, Some(NOTIFY)));
        assert_eq!(h.posts.borrow()[0].3, "me/bsr: dialog for 1 min");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_dialog_minutes_come_from_the_wake_config() {
        let h = H::new();
        stuck_session(&h, "bsr", "waiting", &[]);
        h.wake_config.set(WakeConfig {
            dialog_secs: 60,
            ..WakeConfig::default()
        });
        wake_run(&h, wake_cells("bsr", None, None));
        minutes(&h, 1);
        let (code, _) = wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT);
    }

    const NOTIFY: &str = "aib:claude-code:NUC";

    /// Rounds until `cannot-wake`: the wake config has one try, two minutes apart.
    fn until_cannot_wake(h: &H, row: impl Fn() -> Vec<Value>) {
        h.wake_config.set(WakeConfig {
            max_wakes: 1,
            retry_secs: 120,
            ..WakeConfig::default()
        });
        wake_run(h, row());
        minutes(h, 2);
        assert_eq!(wake_run(h, row()).0, crate::fleet_ensure::WAKE_EXIT);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_board_is_told_once_per_episode_in_fixed_words_and_again_after_an_hour() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let cwd = format!("{}/bsr", h.home());
        let row = || wake_cells("bsr", None, Some(NOTIFY));
        until_cannot_wake(&h, row);
        assert_eq!(
            h.posts.borrow().clone(),
            [(
                "claude-code".to_owned(),
                "NUC".to_owned(),
                "claudecat@me".to_owned(),
                "me/bsr: compact-stuck not woken after 1 tries".to_owned()
            )]
        );
        // the same episode, round after round: not again
        for _ in 0..5 {
            minutes(&h, 10);
            wake_run(&h, row());
        }
        assert_eq!(h.posts.borrow().len(), 1);
        // an hour after the post it is still so: told again, once
        minutes(&h, 10);
        wake_run(&h, row());
        assert_eq!(h.posts.borrow().len(), 2, "{:?}", wake_actions(&h));
        wake_run(&h, row());
        assert_eq!(h.posts.borrow().len(), 2);
        // a new episode is told at once (the one before it answered, so it had ended)
        minutes(&h, 1);
        claude_files(
            &h,
            claude,
            "idle",
            &cwd,
            &[compact_line(&h, "c-1", 60), answer_line("a-1")],
        );
        wake_run(&h, row());
        claude_files(
            &h,
            claude,
            "idle",
            &cwd,
            &[answer_line("a-1"), api_error_line("a-5")],
        );
        minutes(&h, 1);
        wake_run(&h, row());
        minutes(&h, 3);
        wake_run(&h, row());
        let posts = h.posts.borrow().clone();
        assert_eq!(posts.len(), 3, "{posts:?}");
        assert_eq!(posts[2].3, "me/bsr: api-error not woken after 1 tries");
        // the words hold the host, the session, the health and a count: nothing of the
        // transcript
        assert!(posts
            .iter()
            .all(|p| !p.3.contains("SECRET-TRANSCRIPT-TEXT")));
        let lines: Vec<String> = wake_actions(&h);
        assert!(lines.iter().any(|a| a == "notified"), "{lines:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_board_is_told_of_a_dialog_that_stays_with_the_minutes() {
        let h = H::new();
        stuck_session(&h, "bsr", "waiting", &[]);
        let row = || wake_cells("bsr", None, Some("aib:b:t1,t2"));
        wake_run(&h, row());
        minutes(&h, 12);
        wake_run(&h, row());
        assert_eq!(
            h.posts.borrow().clone(),
            [(
                "b".to_owned(),
                "t1,t2".to_owned(),
                "claudecat@me".to_owned(),
                "me/bsr: dialog for 12 min".to_owned()
            )]
        );
        minutes(&h, 5);
        wake_run(&h, row());
        assert_eq!(h.posts.borrow().len(), 1);
        minutes(&h, 56);
        wake_run(&h, row());
        assert_eq!(h.posts.borrow().len(), 2);
        assert!(h.w.sent().is_empty());
    }

    /// The screen of 2026-12-29: a command that auto mode blocked, above the empty box.
    #[cfg(target_os = "linux")]
    fn run_anyway(h: &H, indent: &str) {
        *h.w.screen.borrow_mut() = None;
        let idle = h.w.screen_text();
        let at = idle.find("\u{1b}[38;5;244m").unwrap();
        let asked = [
            "\u{256d} Run anyway? Auto mode blocked it: Undermining Oversight",
            "\u{2502} Claude says: Record approval and push",
            "\u{2502} \u{2502} git push origin master",
            "\u{2570} ctrl+x y this session \u{b7} ctrl+x o once \u{b7} ctrl+x d deny \u{b7} Learn more",
        ];
        let asked: String = asked.iter().map(|l| format!("{indent}{l}\n")).collect();
        *h.w.screen.borrow_mut() = Some(format!("{}{asked}{}", &idle[..at], &idle[at..]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_question_or_dialog_that_stays_is_told_to_the_patrols_people_without_a_notify() {
        for health in ["idle", "waiting"] {
            let h = H::new();
            stuck_session(&h, "bsr", health, &[]);
            if health == "idle" {
                run_anyway(&h, "");
            }
            *h.watcher.borrow_mut() = Ok(Some("aib:claude-code:NUC,cat".to_owned()));
            server_board(&h, 0, vec![]);
            // the row itself is woken for `cat`
            let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:cat");
            assert_eq!(wake_run(&h, row()).0, 0);
            minutes(&h, 9);
            wake_run(&h, row());
            assert!(h.posts.borrow().is_empty());
            minutes(&h, 1);
            let (code, said) = wake_run(&h, row());
            assert_eq!(code, crate::fleet_ensure::WAKE_EXIT, "{said:?}");
            minutes(&h, 30);
            wake_run(&h, row());
            let posts = h.posts.borrow().clone();
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert_eq!(
                (posts[0].1.as_str(), posts[0].2.as_str()),
                ("NUC", "fleet-dispatch")
            );
            let what = match health {
                "idle" => "停在「Run anyway?」已 10 分鐘，等監督回答",
                _ => "dialog for 10 min",
            };
            assert_eq!(posts[0].3, format!("me/bsr: {what}。請轉告監督，不要代按"));
            // an hour on: said again, waking nobody
            minutes(&h, 30);
            wake_run(&h, row());
            assert_eq!(h.posts.borrow()[1].2, "claudecat@me");
            assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
            // answered
            *h.w.screen.borrow_mut() = None;
            let pid = h.w.claude_pids()[0];
            claude_files(&h, pid, "idle", &format!("{}/bsr", h.home()), &[]);
            assert_eq!(wake_run(&h, row()).0, 0);
            assert_eq!(reported(&h).wake, None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn words_left_in_the_box_that_keep_a_wake_away_are_told_of() {
        let h = H::new();
        idle_on_board(&h);
        *h.watcher.borrow_mut() = Ok(Some("aib:claude-code:NUC,cat".to_owned()));
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:cat");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        h.w.input.replace(vec!["SECRET-DRAFT".to_owned()]);
        let round = |after: u64| {
            minutes(&h, after);
            assert_eq!(wake_run(&h, row()).0, 0);
        };
        // nothing to wake for: the words are nobody's business
        round(0);
        round(60);
        assert_eq!(wake_state(&h).draft, None);
        // a message for it, kept away
        server_add(&h, 101, "a@b", "cat");
        round(1);
        round(29);
        assert!(h.posts.borrow().is_empty());
        assert_eq!(reported(&h).wake, None);
        round(1);
        let posts = h.posts.borrow().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(
            (posts[0].1.as_str(), posts[0].2.as_str()),
            ("NUC", "fleet-dispatch")
        );
        assert_eq!(
            posts[0].3,
            "me/bsr: 輸入框有沒送出的字，已 30 分鐘叫不醒它。請轉告監督，不要代按"
        );
        assert_eq!(
            reported(&h).wake.as_deref(),
            Some(crate::fleet_wake::DRAFT_STUCK)
        );
        // a day on, not before, and then waking nobody
        round(23 * 60);
        assert_eq!(h.posts.borrow().len(), 1);
        round(61);
        assert_eq!(h.posts.borrow().len(), 2);
        assert_eq!(h.posts.borrow()[1].2, "claudecat@me");
        // never touched, and written down nowhere
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        let paths = h.paths(&Opts::default());
        for file in [paths.log(), paths.state()] {
            assert!(!fs::read_to_string(&file).unwrap().contains("SECRET-DRAFT"));
        }
        // sent or taken away: it is woken, and the next one is counted from its start
        h.w.input.replace(vec![]);
        round(1);
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(wake_state(&h).draft, None);
        assert_eq!(reported(&h).wake, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_box_that_cannot_be_read_and_keeps_a_wake_away_is_told_of() {
        let h = H::new();
        idle_on_board(&h);
        *h.watcher.borrow_mut() = Ok(Some("aib:claude-code:NUC,cat".to_owned()));
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:cat");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        let unreadable = || *h.w.screen.borrow_mut() = Some("just some text\n".to_owned());
        unreadable();
        let round = |after: u64| {
            minutes(&h, after);
            assert_eq!(wake_run(&h, row()).0, 0);
        };
        // nothing to wake for: an unreadable screen is nobody's business
        round(0);
        round(60);
        assert_eq!(wake_state(&h).unreadable, None);
        assert_eq!(reported(&h).wake, None);
        // a message for it, kept away: once says nothing
        server_add(&h, 101, "a@b", "cat");
        round(1);
        assert_eq!(reported(&h).wake, None);
        round(1);
        assert_eq!(
            reported(&h).wake.as_deref(),
            Some(crate::fleet_wake::BOX_UNREADABLE)
        );
        round(28);
        assert!(h.posts.borrow().is_empty());
        round(1);
        let posts = h.posts.borrow().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(
            posts[0].3,
            "me/bsr: 輸入框讀不出來，已 30 分鐘叫不醒它。請轉告監督，不要代按"
        );
        round(23 * 60);
        assert_eq!(h.posts.borrow().len(), 1);
        round(61);
        assert_eq!(h.posts.borrow().len(), 2);
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        *h.w.screen.borrow_mut() = None;
        round(1);
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(wake_state(&h).unreadable, None);
        assert_eq!(reported(&h).wake, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rounds_that_could_not_read_the_box_count_in_a_row_and_apart_from_a_draft() {
        let h = H::new();
        idle_on_board(&h);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:cat");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        server_add(&h, 101, "a@b", "cat");
        let round = |screen: Option<&str>| {
            *h.w.screen.borrow_mut() = screen.map(str::to_owned);
            minutes(&h, 20);
            wake_run(&h, row());
            reported(&h).wake
        };
        // words in the box for 40 minutes, then a screen that cannot be read
        h.w.input.replace(vec!["a draft".to_owned()]);
        for _ in 0..2 {
            assert_eq!(round(None), None);
        }
        let draft = crate::fleet_wake::DRAFT_STUCK;
        assert_eq!(round(None).as_deref(), Some(draft));
        assert_eq!(round(Some("text\n")).as_deref(), Some(draft));
        let unreadable = crate::fleet_wake::BOX_UNREADABLE;
        assert_eq!(round(Some("text\n")).as_deref(), Some(unreadable));
        // words again: counted from now
        assert_eq!(round(None), None);
        // somebody is there between two such rounds
        assert_eq!(round(Some("text\n")), None);
        h.w.client("bsr", h.now.get() + 20 * 60);
        assert_eq!(round(Some("text\n")), None);
        h.w.clients.borrow_mut().clear();
        assert_eq!(round(Some("text\n")), None);
        assert_eq!(round(Some("text\n")).as_deref(), Some(unreadable));
        // nor is a round in a row whose claude says no status that is known
        let pid = h.w.claude_pids()[0];
        let status = |s: &str| claude_files(&h, pid, s, &format!("{}/bsr", h.home()), &[]);
        status("strange");
        assert_eq!(round(Some("text\n")), None);
        status("idle");
        assert_eq!(round(Some("text\n")), None);
        assert_eq!(round(Some("text\n")).as_deref(), Some(unreadable));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_box_that_cannot_be_read_beside_another_claude_is_told_of_too() {
        let h = H::new();
        two_claude_windows(&h, "idle", &[]);
        let row = || {
            with(
                board_cells("bsr", "aib:claude-code:catgpu"),
                2,
                text("claude"),
            )
        };
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        server_add(&h, 101, "a@b", "catgpu");
        *h.w.screen.borrow_mut() = Some("text\n".to_owned());
        for wake in [None, Some(crate::fleet_wake::BOX_UNREADABLE)] {
            minutes(&h, 10);
            let (_, said) = wake_run(&h, row());
            assert_eq!(reported(&h).wake.as_deref(), wake, "{said:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_quoted_question_is_none_and_a_rows_own_notify_is_told_alone() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        run_anyway(&h, "  ");
        *h.watcher.borrow_mut() = Ok(Some("aib:claude-code:NUC".to_owned()));
        for _ in 0..2 {
            assert_eq!(wake_run(&h, wake_cells("bsr", None, None)).0, 0);
            minutes(&h, 20);
        }
        assert!(h.posts.borrow().is_empty());
        // the row's own `notify` is told alone, as ever
        run_anyway(&h, "");
        let row = || wake_cells("bsr", None, Some("aib:b:t1"));
        wake_run(&h, row());
        minutes(&h, 10);
        wake_run(&h, row());
        let posts = h.posts.borrow().clone();
        assert_eq!(posts.len(), 1);
        assert_eq!((posts[0].0.as_str(), posts[0].1.as_str()), ("b", "t1"));
        assert_eq!(posts[0].2, "claudecat@me");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn another_question_is_told_of_afresh_and_an_unread_screen_forgets_none() {
        let h = H::new();
        let (_, pid, _) = stuck_session(&h, "bsr", "waiting", &[]);
        let row = || wake_cells("bsr", None, Some("aib:b:t1"));
        wake_run(&h, row());
        minutes(&h, 10);
        wake_run(&h, row());
        assert_eq!(h.posts.borrow().len(), 1);
        // answered, and the other kind asked before the next round
        claude_files(&h, pid, "idle", &format!("{}/bsr", h.home()), &[]);
        run_anyway(&h, "");
        minutes(&h, 1);
        assert_eq!(wake_run(&h, row()).0, 0);
        minutes(&h, 5);
        h.w.capture_fails_from.set(Some(0));
        wake_run(&h, row());
        h.w.capture_fails_from.set(None);
        minutes(&h, 5);
        wake_run(&h, row());
        let posts = h.posts.borrow().clone();
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts[1].3.contains("已 10 分鐘"), "{posts:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_default_notice_to_everybody_wakes_nobody() {
        let h = H::new();
        stuck_session(&h, "bsr", "waiting", &[]);
        *h.watcher.borrow_mut() = Ok(Some("aib:claude-code:all".to_owned()));
        wake_run(&h, wake_cells("bsr", None, None));
        minutes(&h, 10);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(h.posts.borrow()[0].2, "claudecat@me");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_without_notify_only_logs() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        until_cannot_wake(&h, || wake_cells("bsr", None, None));
        assert!(h.posts.borrow().is_empty());
        assert_eq!(wake_actions(&h).last().unwrap(), CANNOT_WAKE);
        assert!(!wake_actions(&h).iter().any(|a| a == "notified"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_post_that_fails_is_logged_tried_again_next_round_and_never_fails_ensure() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        h.post_fails.set(true);
        let row = || wake_cells("bsr", None, Some(NOTIFY));
        until_cannot_wake(&h, row);
        assert!(h.posts.borrow().is_empty());
        let failed: Vec<String> = wake_actions(&h)
            .into_iter()
            .filter(|a| a.starts_with("notify-failed"))
            .collect();
        assert_eq!(failed, ["notify-failed: llm4cc cannot be run: not found"]);
        // the exit code is the wake's, not a failure of the post: ensure itself did not fail
        minutes(&h, 1);
        h.post_fails.set(false);
        let (code, _) = wake_run(&h, row());
        assert_eq!(code, crate::fleet_ensure::WAKE_EXIT);
        assert_eq!(
            h.posts.borrow().len(),
            1,
            "tried again at the next round, and posted"
        );
        minutes(&h, 1);
        wake_run(&h, row());
        assert_eq!(h.posts.borrow().len(), 1);
    }

    // ---- the board wake of a row with `wake_on` (`fleet_wake`) ----------------------------

    /// The row `session` of this host with a wake_on, on top of the plain wake cells: the
    /// squad's and the flagship's cells NULL and the wake_on last, as the local copy sends them.
    #[cfg(target_os = "linux")]
    fn board_cells(session: &str, wake_on: &str) -> Vec<Value> {
        let mut c = wake_cells(session, None, None);
        c.push(json!({"type": "null"}));
        c.push(json!({"type": "null"}));
        c.push(text(wake_on));
        c
    }

    /// `board_cells` with every name of the wake-on `to` among the row's `AIB_NAME`
    /// names, as a second name onward (the first `to` name as its group cell, the rest
    /// as its aliases cell): the rows a test means to be judged by a receipt, for
    /// receipt mode is only had where every `to` name is in `AIB_NAME`. The generated
    /// `AIB_NAME` is then `session` followed by those names, spelled as in `to`.
    #[cfg(target_os = "linux")]
    fn board_cells_with_to_in_aib_name(session: &str, wake_on: &str) -> Vec<Value> {
        let mut c = board_cells(session, wake_on);
        let mut to_names = wake_on
            .rsplit(':')
            .next()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let group = to_names.next().unwrap_or_default();
        let aliases: Vec<&str> = to_names.collect();
        c.push(text(group));
        c.push(text(&serde_json::to_string(&aliases).unwrap()));
        c
    }

    /// One message the fake board answers a read with: `to` on its first line, a marker below.
    #[cfg(target_os = "linux")]
    fn board_msg(id: u64, author: &str, to: &str) -> crate::fleet_wake::BoardMessage {
        (
            id,
            author.to_owned(),
            format!("To: {to}\nSECRET-BOARD-BODY-{id}"),
        )
    }

    /// The fixed nudge of a batch that starts at `first`, for the row the tests give a wake_on,
    /// as typed while the supervisor is present: the fixed wake prefix, then the board nudge.
    #[cfg(target_os = "linux")]
    fn board_nudge(first: u64, to: &str) -> String {
        format!("[claudecat wake] 看 claude-code 板 #{first} 起給 {to} 的新訊息")
    }

    /// What the board wake keeps of the row in the state file.
    #[cfg(target_os = "linux")]
    fn board_state(h: &H) -> Option<crate::fleet_wake::BoardState> {
        StateFile::read(&h.paths(&Opts::default()).state())
            .and_then(|s| s.boards.get("bsr").cloned())
    }

    /// Script one board read's reply.
    #[cfg(target_os = "linux")]
    fn board_reply(h: &H, messages: Vec<crate::fleet_wake::BoardMessage>) {
        h.board_replies.borrow_mut().push_back(Ok(messages));
    }

    /// The board nudge of a batch judged by receipt `r`, with the reader and names the
    /// command carries, as typed while the supervisor is present.
    #[cfg(target_os = "linux")]
    fn board_nudge_receipt_names(
        first: u64,
        to: &str,
        r: u64,
        reader: &str,
        names: &str,
    ) -> String {
        format!(
            "[claudecat wake] 看 claude-code 板 #{first} 起給 {to} 的新訊息\
             （aib read claude-code --since {r} --reader {reader} --to {names}；\
             有下一頁的提示就帶同樣的 --reader、--to 接著讀完）"
        )
    }

    /// The board nudge judged by a receipt, for the tests' default row (`bsr`, woken for
    /// `to`, with `to` in its `AIB_NAME` by `board_cells_with_to_in_aib_name`): the reader
    /// is `bsr` and the names are exactly its `AIB_NAME`'s, `bsr` plus `to`.
    #[cfg(target_os = "linux")]
    fn board_nudge_receipt(first: u64, to: &str, r: u64) -> String {
        board_nudge_receipt_names(first, to, r, "bsr", &format!("bsr,{to}"))
    }

    /// Script one board pending's reply: how far the reader has read the board, or why it
    /// cannot be told.
    #[cfg(target_os = "linux")]
    fn board_receipt(h: &H, receipt: Result<Option<u64>, String>) {
        h.board_receipts.borrow_mut().push_back(receipt);
    }

    /// Hold a board as the server holds it: `messages` in id order, `receipt` how far the
    /// reader `bsr` (the tests' rows' reader) has read.
    #[cfg(target_os = "linux")]
    fn server_board(h: &H, receipt: u64, messages: Vec<crate::fleet_wake::BoardMessage>) {
        *h.board_server.borrow_mut() = Some(ServerBoard {
            messages,
            receipts: BTreeMap::from([("bsr".to_owned(), receipt)]),
        });
    }

    /// A message arrives on the server board.
    #[cfg(target_os = "linux")]
    fn server_add(h: &H, id: u64, author: &str, to: &str) {
        h.board_server
            .borrow_mut()
            .as_mut()
            .expect("a server board")
            .messages
            .push(board_msg(id, author, to));
    }

    /// The receipt of `reader` on the server board (0 where the server has none for it).
    #[cfg(target_os = "linux")]
    fn server_receipt_of(h: &H, reader: &str) -> u64 {
        h.board_server
            .borrow()
            .as_ref()
            .expect("a server board")
            .receipts
            .get(reader)
            .copied()
            .unwrap_or(0)
    }

    /// The tests' reader `bsr`'s receipt on the server board.
    #[cfg(target_os = "linux")]
    fn server_receipt(h: &H) -> u64 {
        server_receipt_of(h, "bsr")
    }

    /// The reader catches up by itself, without a nudge: its receipt stands where said.
    #[cfg(target_os = "linux")]
    fn server_catch_up(h: &H, to: u64) {
        let mut server = h.board_server.borrow_mut();
        let server = server.as_mut().expect("a server board");
        let entry = server.receipts.entry("bsr".to_owned()).or_insert(0);
        *entry = (*entry).max(to);
    }

    /// The command the last nudge sent carries, read out of its text: (`--since`, `--reader`,
    /// `--to` names).
    #[cfg(target_os = "linux")]
    fn nudge_command(text: &str) -> (u64, String, Vec<String>) {
        let word = |flag: &str| -> String {
            text.split(flag)
                .nth(1)
                .unwrap_or_else(|| panic!("no `{flag}` in the nudge: {text}"))
                .split([' ', '；', '）'])
                .next()
                .unwrap_or_default()
                .to_owned()
        };
        let since: u64 = word("--since ")
            .parse()
            .unwrap_or_else(|_| panic!("no `--since` in the nudge: {text}"));
        let reader = word("--reader ");
        let names = word("--to ")
            .split(',')
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        (since, reader, names)
    }

    /// The claude runs the command the last nudge sent to it carries, following the
    /// further-page hint: the board answers by its `--to` filter and its contiguity rule,
    /// and the ids shown to it are returned.
    #[cfg(target_os = "linux")]
    fn claude_runs_nudge_command(h: &H) -> Vec<u64> {
        claude_runs_nudge_command_followed(h, true)
    }

    /// The claude runs the nudge's command but does not follow the further-page hint: one
    /// page only, and the ids shown to it are returned.
    #[cfg(target_os = "linux")]
    fn claude_runs_nudge_command_no_hint(h: &H) -> Vec<u64> {
        claude_runs_nudge_command_followed(h, false)
    }

    #[cfg(target_os = "linux")]
    fn claude_runs_nudge_command_followed(h: &H, follow: bool) -> Vec<u64> {
        let text = h.w.sent().last().expect("a nudge was typed").1.clone();
        let (since, reader, names) = nudge_command(&text);
        h.board_server
            .borrow_mut()
            .as_mut()
            .expect("a server board")
            .aib_read(since, &reader, &names, follow)
            .0
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_whose_to_does_not_name_the_reader_moves_no_receipt() {
        // as the real program: a `--to` list without the reader's own name carries no
        // reader — the messages it names are still shown, but that reader's receipt
        // does not move, however contiguous the read
        let mut server = ServerBoard {
            messages: vec![
                board_msg(101, "a@b", "other"),
                board_msg(102, "a@b", "catgpu"),
            ],
            receipts: BTreeMap::from([("bsr".to_owned(), 100)]),
        };
        let (shown, receipt) = server.aib_read(100, "bsr", &["catgpu".to_owned()], false);
        assert_eq!(shown, [102], "shown for the names in --to");
        assert_eq!(receipt, 100, "no receipt moved");
        assert_eq!(server.receipts.get("bsr"), Some(&100));
        // naming the reader in `--to` moves it, by the same contiguous read
        let (shown, receipt) =
            server.aib_read(100, "bsr", &["bsr".to_owned(), "catgpu".to_owned()], false);
        assert_eq!(shown, [102]);
        assert_eq!(receipt, 102);
        assert_eq!(server.receipts.get("bsr"), Some(&102));
    }

    /// The claude reads the board from `since` itself, as `--to-me` would for a claude
    /// started as `bsr` (one page, not following any hint).
    #[cfg(target_os = "linux")]
    fn claude_reads_since(h: &H, since: u64) {
        h.board_server
            .borrow_mut()
            .as_mut()
            .expect("a server board")
            .aib_read(since, "bsr", &["bsr".to_owned()], false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_with_shells_running_in_the_background_reads_the_board_and_is_woken() {
        // `shell` is a claude at its prompt with background shells (NUC #8516): the board is
        // read and a message to it wakes it, as for an idle one
        let h = H::new();
        idle_on_board(&h);
        let claude = h.w.claude_pids()[0];
        let cwd = format!("{}/bsr", h.home());
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        assert_eq!(wake_run(&h, row()).0, 0);
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        claude_files(&h, claude, "shell", &cwd, &[]);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "woken for the message: {said:?}");
        assert_eq!(board_state(&h).unwrap().cursor, 101);
        assert_eq!(reported(&h).health.as_deref(), Some("idle-shells"));
        // busy is still not read: the next message waits for the prompt
        claude_files(&h, claude, "busy", &cwd, &[]);
        board_reply(&h, vec![board_msg(102, "a@b", "catgpu")]);
        assert_eq!(wake_run(&h, row()).0, 0);
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(board_state(&h).unwrap().cursor, 101);
    }

    /// An idle claude in its session, its transcript clean, and the row with a wake_on: the
    /// board wake's setup. Its claude's pid.
    #[cfg(target_os = "linux")]
    fn idle_on_board(h: &H) -> u32 {
        stuck_session(h, "bsr", "idle", &[]).1
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_first_sight_of_a_board_sets_the_cursor_and_wakes_nothing() {
        let h = H::new();
        idle_on_board(&h);
        // the newest message is for the row already: it is history, never woken for
        board_reply(&h, vec![board_msg(8166, "claude-code@nuc11i5", "catgpu")]);
        let (code, said) = wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(
            h.board_reads.borrow().as_slice(),
            [("claude-code".to_owned(), None)]
        );
        assert_eq!(
            board_state(&h),
            Some(crate::fleet_wake::BoardState {
                board: "claude-code".to_owned(),
                cursor: 8166,
                pending: None,
                told: None,
                notify_at: None,
                first_sight: Some(8166),
            })
        );
        assert_eq!(wake_actions(&h), ["board-cursor-set"]);
        assert!(h.posts.borrow().is_empty());
        // an empty board is the cursor 0
        let h = H::new();
        idle_on_board(&h);
        board_reply(&h, vec![]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(board_state(&h).unwrap().cursor, 0);
        // another board (the row's wake_on was changed): the cursor starts over
        board_reply(&h, vec![board_msg(7, "a@b", "other")]);
        wake_run(&h, board_cells("bsr", "aib:other-board:catgpu"));
        assert_eq!(
            h.board_reads.borrow().as_slice(),
            [
                ("claude-code".to_owned(), None),
                ("other-board".to_owned(), None),
            ]
        );
        assert_eq!(
            board_state(&h),
            Some(crate::fleet_wake::BoardState {
                board: "other-board".to_owned(),
                cursor: 7,
                pending: None,
                told: None,
                notify_at: None,
                first_sight: Some(7),
            })
        );
    }

    // ---- a row that is started on demand (`fleet_wake::on_demand`) ------------------------

    /// The row `bsr` started on demand, woken for `cat` on a board where `board`.
    #[cfg(target_os = "linux")]
    fn od_row(board: bool) -> Vec<Value> {
        let mut c = board_cells_with_to_in_aib_name("bsr", "aib:claude-code:cat");
        if !board {
            c[15] = json!({"type": "null"});
        }
        c.push(json!({"type": "integer", "value": "1"}));
        c
    }

    #[cfg(target_os = "linux")]
    fn od_event(h: &H, event: Value) {
        let data = h.paths(&Opts::default()).data_dir;
        let pid = h.w.procs.borrow().claudes().first().map(|c| c.0);
        on_demand::event_for_test(&data, "bsr", &event, h.now.get(), pid);
    }

    /// `/exit` in the claude `pid`: its hook runs, then it is gone.
    #[cfg(target_os = "linux")]
    fn od_exit(h: &H, pid: u32) {
        od_event(
            h,
            json!({"hook_event_name": "SessionEnd", "reason": "prompt_input_exit"}),
        );
        h.w.kill(pid);
    }

    #[cfg(target_os = "linux")]
    fn od_done(h: &H, pid: u32) -> PathBuf {
        let start = h.w.procs.borrow().procs[&pid].start;
        let file = h
            .paths(&Opts::default())
            .data_dir
            .join("on-demand/bsr.done");
        write_private(
            &file,
            json!({"pid": pid, "start": start}).to_string().as_bytes(),
        )
        .unwrap();
        file
    }

    /// The claude that runs now, idle, as ensure made it.
    #[cfg(target_os = "linux")]
    fn od_idle(h: &H) -> u32 {
        let pid = h.w.procs.borrow().claudes()[0].0;
        // the start line, which the fake leaves in the box
        h.w.input.borrow_mut().clear();
        claude_files(h, pid, "idle", &format!("{}/bsr", h.home()), &[]);
        h.w.never_spawns.set(true);
        pid
    }

    /// One round a minute later: what the row came to, and what was typed in it.
    #[cfg(target_os = "linux")]
    fn od_round(h: &H, board: bool) -> (i32, String, Vec<String>) {
        h.later();
        let before = h.w.sent().len();
        let (code, said) = wake_run(h, od_row(board));
        let typed = h.w.sent()[before..].iter().map(|s| s.1.clone()).collect();
        (code, said.join("\n"), typed)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_on_demand_row_left_with_exit_stays_closed_and_is_no_trouble() {
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        assert_eq!(od_round(&h, false).0, 0);
        od_exit(&h, claude);
        // before the next round the report says so already
        assert_eq!(
            (reported(&h).state.as_str(), reported(&h).flag.as_deref()),
            (CLOSED, Some(CLOSED))
        );
        for _ in 0..3 {
            h.now.set(h.now.get() + 3600);
            let (code, said, typed) = od_round(&h, false);
            assert_eq!((code, typed.len()), (0, 0), "{said}");
            assert!(said.contains("bsr: closed"), "{said}");
        }
        assert!(h.posts.borrow().is_empty());
        // somebody at the shell that is left there is no trouble either
        h.w.client("bsr", h.now.get());
        let (code, said, _) = od_round(&h, false);
        assert_eq!(code, 0, "{said}");
        // and a person can start it by name
        h.w.clients.borrow_mut().clear();
        h.push(vec![od_row(false)]);
        h.push(vec![od_row(false)]);
        let (code, said) = h.run(&restart_opts("me", "bsr"));
        assert_eq!((code, h.w.sent().len()), (0, 1), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_on_demand_row_never_seen_running_is_not_started_and_a_plain_one_is() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let (code, said, typed) = od_round(&h, false);
        assert_eq!((code, typed.len()), (0, 0), "{said}");
        let mut plain = od_row(false);
        plain[18] = json!({"type": "integer", "value": "0"});
        let (code, said) = wake_run(&h, plain);
        assert_eq!((code, h.w.sent().len()), (0, 1), "{said:?}");
        assert!(!h.w.sent()[0].1.contains("--settings"));
        assert!(!h.w.sent()[0].1.contains("$?"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_on_demand_claude_that_did_not_end_properly_is_started_again_and_told_once() {
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        od_round(&h, false);
        // a signal or a closed terminal is not `/exit`, nor is `/clear`
        for reason in ["other", "clear", "resume"] {
            od_event(
                &h,
                json!({"hook_event_name": "SessionEnd", "reason": reason}),
            );
        }
        h.w.kill(claude);
        let (code, said, typed) = od_round(&h, false);
        assert_eq!((code, typed.len()), (0, 1), "{said}");
        let settings = h
            .paths(&Opts::default())
            .data_dir
            .join("on-demand/bsr.settings.json");
        let flag = format!("'--settings' '{}'", settings.display());
        assert_eq!(typed[0].matches(&flag).count(), 2, "{}", typed[0]);
        assert!(typed[0].contains("|| { [ $? -eq 1 ] && "), "{}", typed[0]);
        let hooks: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        for event in ["SessionEnd", "UserPromptSubmit"] {
            let command = hooks["hooks"][event][0]["hooks"][0]["command"].as_str();
            let end = format!(
                " fleet sessions hook '{}' 'bsr'",
                settings.parent().unwrap().display()
            );
            assert!(command.unwrap().ends_with(&end), "{command:?}");
        }
        let again = od_idle(&h);
        let (code, said, typed) = od_round(&h, false);
        assert_eq!(code, 0, "{said}");
        assert_eq!(typed.len(), 1, "{said}");
        assert!(typed[0].starts_with("[claudecat wake] 上次沒有正常結束就停了"));
        let (_, said, typed) = od_round(&h, false);
        assert!(typed.is_empty(), "told once: {said}");
        // left properly this time
        od_exit(&h, again);
        assert!(od_round(&h, false).2.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_due_reminder_starts_a_closed_row_and_one_it_was_woken_for_does_not() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        reminders(&h, &[(REMIND_A, 90, Some("me/bsr")), (REMIND_B, -9, None)]);
        assert!(od_round(&h, false).2.is_empty(), "not due yet");
        let (code, said, typed) = od_round(&h, false);
        assert_eq!((code, typed.len()), (0, 1), "{said}");
        let claude = od_idle(&h);
        let (_, said, typed) = od_round(&h, false);
        assert_eq!(typed, [remind_nudge(REMIND_A)], "{said}");
        od_exit(&h, claude);
        assert!(od_round(&h, false).2.is_empty(), "it was woken for it");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dispatch_starts_a_closed_row_and_a_copy_does_not() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let job = |id, to: &str, line: &str| (id, "ann".to_owned(), format!("To: {to}\n{line}"));
        // what it has read is nothing to be started for
        server_board(&h, 5, vec![job(5, "cat", "[派工] read")]);
        assert!(od_round(&h, true).2.is_empty());
        let add = |m| {
            h.board_server
                .borrow_mut()
                .as_mut()
                .unwrap()
                .messages
                .push(m)
        };
        add(job(6, "cat", "副本：僅供參考"));
        add(job(7, "dog", "[派工] another's"));
        add(job(8, "all", "[派工] everybody"));
        let (code, said, typed) = od_round(&h, true);
        assert_eq!((code, typed.len()), (0, 0), "{said}");
        add(job(9, "cat", "[派工] do it"));
        add(job(10, "cat", "thanks"));
        let (code, said, typed) = od_round(&h, true);
        assert_eq!((code, typed.len()), (0, 1), "{said}");
        let claude = od_idle(&h);
        let (_, said, typed) = od_round(&h, true);
        // the copy #6 is unread below the cursor: the plain words
        assert_eq!(typed, [board_nudge(9, "cat")], "{said}");
        // it did not read it, and was left: it was woken for it, so it stays closed
        od_exit(&h, claude);
        assert!(od_round(&h, true).2.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_marked_dispatch_starts_a_closed_row_unless_it_was_read_or_the_board_fails() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        server_board(&h, 0, vec![board_msg(5, "ann", "cat")]);
        let mark = |id, at, read| crate::fleet_wake::MarkedDispatch {
            id,
            marked_at: at,
            read,
        };
        assert!(od_round(&h, true).2.is_empty());
        *h.marked.borrow_mut() = Ok(vec![mark(5, h.now.get(), true)]);
        assert!(od_round(&h, true).2.is_empty(), "read");
        *h.marked.borrow_mut() = Err("llm4cc exited 3".to_owned());
        let (code, said, typed) = od_round(&h, true);
        assert_eq!((code, typed.len()), (0, 0), "{said}");
        assert!(said.contains("its board could not be read"), "{said}");
        // marked long after it was posted
        *h.marked.borrow_mut() = Ok(vec![mark(5, h.now.get(), false)]);
        let (code, said, typed) = od_round(&h, true);
        assert_eq!((code, typed.len()), (0, 1), "{said}");
        od_idle(&h);
        assert_eq!(
            od_round(&h, true).2,
            [board_nudge_receipt(5, "cat", 0)],
            "woken for that very message"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_that_said_it_is_done_is_closed_and_stays_so() {
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        assert!(od_round(&h, false).2.is_empty(), "never said so");
        let done = od_done(&h, claude);
        after_press(&h, 1, move |w| w.kill(claude));
        let (code, said, typed) = od_round(&h, false);
        assert_eq!(
            (code, typed.as_slice()),
            (0, ["/exit".to_owned()].as_slice()),
            "{said}"
        );
        assert!(said.contains("bsr: closed"), "{said}");
        assert_eq!(reported(&h).state, CLOSED);
        assert!(!done.exists());
        assert!(od_round(&h, false).2.is_empty(), "not started again");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_done_claude_is_left_alone_where_anything_is_in_the_way() {
        type Way = (&'static str, fn(&H, u32));
        let ways: [Way; 8] = [
            ("somebody", |h, _| h.w.client("bsr", h.now.get() + 60)),
            ("draft", |h, _| {
                h.w.input.borrow_mut().push("half a thought".to_owned())
            }),
            ("background", |h, pid| {
                claude_files(h, pid, "shell", &format!("{}/bsr", h.home()), &[])
            }),
            ("busy", |h, pid| {
                claude_files(h, pid, "busy", &format!("{}/bsr", h.home()), &[])
            }),
            ("dialog", |h, pid| {
                claude_files(h, pid, "waiting", &format!("{}/bsr", h.home()), &[])
            }),
            ("held", |h, _| h.w.flag("bsr", |p| p.held = true)),
            ("cort", |h, _| {
                *h.reminders.borrow_mut() = Err("cort exited 1".to_owned())
            }),
            ("llm4cc", |h, _| {
                *h.marked.borrow_mut() = Err("llm4cc exited 3".to_owned())
            }),
        ];
        for (word, stand) in ways {
            let h = H::new();
            let (claude, _, _) = restart_claude(&h, "bsr", "idle");
            od_round(&h, true);
            let done = od_done(&h, claude);
            stand(&h, claude);
            let (_, said, typed) = od_round(&h, true);
            assert!(typed.is_empty(), "{word}: {said}");
            assert!(said.contains("done, not closed: "), "{word}: {said}");
            assert!(said.contains(word), "{word}: {said}");
            assert!(done.exists(), "{word}: asked again in the next round");
            assert!(h.w.procs.borrow().procs.contains_key(&claude));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn new_input_takes_done_back_and_a_kill_after_it_is_no_crash() {
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        od_round(&h, false);
        let done = od_done(&h, claude);
        od_event(&h, json!({"hook_event_name": "UserPromptSubmit"}));
        assert!(!done.exists());
        assert!(od_round(&h, false).2.is_empty());
        od_done(&h, claude);
        h.w.kill(claude);
        let (code, said, typed) = od_round(&h, false);
        assert_eq!((code, typed.len()), (0, 0), "{said}");
        // said by a claude before this one
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        od_round(&h, false);
        let done = od_done(&h, claude);
        write_private(&done, br#"{"pid": 7}"#).unwrap();
        let (_, said, typed) = od_round(&h, false);
        assert!(
            typed.is_empty() && said.contains("another claude"),
            "{said}"
        );
        assert!(!done.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn input_that_comes_as_the_exit_is_typed_takes_the_word_out_again() {
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        od_round(&h, false);
        let done = od_done(&h, claude);
        let first = h.w.keys().len();
        after_press(&h, first, move |_| fs::remove_file(&done).unwrap());
        let (_, said, typed) = od_round(&h, false);
        assert_eq!(typed, ["/exit"], "{said}");
        assert_eq!(h.w.keys().len(), first + 2, "the word and what clears it");
        assert!(said.contains("it got something new to do"), "{said}");
        assert!(h.w.procs.borrow().procs.contains_key(&claude));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_exit_of_one_claude_does_not_cover_the_kill_of_the_next() {
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        od_round(&h, false);
        od_exit(&h, claude);
        // a person starts one by hand right after, and it is killed
        let (next, _, _) = restart_claude(&h, "bsr", "idle");
        assert!(od_round(&h, false).2.is_empty());
        h.w.kill(next);
        let (_, said, typed) = od_round(&h, false);
        assert_eq!(typed.len(), 1, "{said}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dispatch_unread_before_the_first_look_starts_the_row() {
        let h = H::new();
        h.w.pane("bsr", "0", "zsh", None);
        let job = |id| (id, "ann".to_owned(), "To: cat\n[派工] do it".to_owned());
        server_board(&h, 4, vec![job(4), job(5)]);
        let (_, said, typed) = od_round(&h, true);
        assert_eq!(typed.len(), 1, "{said}");
        // written down before the start: a crash after it loses nothing
        let state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert_eq!(state.boards["bsr"].cursor, 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn starts_that_ended_with_exit_are_no_flapping_and_kills_are() {
        for (killed, starts) in [(false, 5), (true, 3)] {
            let h = H::new();
            h.w.pane("bsr", "0", "zsh", None);
            server_board(&h, 0, vec![]);
            for n in 1..=5 {
                h.board_server
                    .borrow_mut()
                    .as_mut()
                    .unwrap()
                    .messages
                    .push((n, "ann".to_owned(), "To: cat\n[派工] do it".to_owned()));
                od_round(&h, true);
                let claude = h.w.procs.borrow().claudes().first().map(|c| c.0);
                let Some(claude) = claude else { break };
                od_idle(&h);
                od_round(&h, true);
                match killed {
                    true => h.w.kill(claude),
                    false => od_exit(&h, claude),
                }
                h.w.never_spawns.set(false);
                h.w.input.borrow_mut().clear();
            }
            let sent = h.w.sent();
            let started = sent.iter().filter(|s| s.1.contains("--settings")).count();
            assert_eq!(started, starts, "killed: {killed}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_crash_after_the_boot_wake_is_told_of() {
        let h = H::new();
        let (claude, _, _) = restart_claude(&h, "bsr", "idle");
        od_round(&h, false);
        let path = h.paths(&Opts::default()).state();
        let mut state = StateFile::read(&path).unwrap();
        state.boot_woken.insert("bsr".to_owned());
        state.save(&path).unwrap();
        h.w.kill(claude);
        assert_eq!(od_round(&h, false).2.len(), 1);
        od_idle(&h);
        let (_, said, typed) = od_round(&h, false);
        assert!(
            typed.len() == 1 && typed[0].contains("上次沒有正常結束"),
            "{said}"
        );
    }

    const REMIND_A: &str = "aaaaaaaaaaaa1111";
    const REMIND_B: &str = "bbbbbbbbbbbb2222";

    /// What cort answers: each reminder's id, how many seconds from `h.now` it is due, and the
    /// session it names.
    #[cfg(target_os = "linux")]
    fn reminders(h: &H, all: &[(&str, i64, Option<&str>)]) {
        let now = i128::from(h.now.get());
        let all: Vec<Value> = all
            .iter()
            .map(|(id, due, wake)| {
                let due = (now + i128::from(*due)) * 1_000_000_000;
                let mut r = json!({"id": id, "due_at": due.to_string(), "text": "SECRET-TEXT",
                    "state": "upcoming", "lead": 1});
                if let Some(wake) = wake {
                    r["wake"] = json!(wake);
                }
                r
            })
            .collect();
        *h.reminders.borrow_mut() = Ok(json!({"project_id": "p", "reminders": all}).to_string());
    }

    #[cfg(target_os = "linux")]
    fn remind_nudge(id: &str) -> String {
        let id = &id[..12];
        format!("[claudecat wake] cort 提醒 {id} 到期了，內容看 cort remind show {id}，處理完請關閉或延期")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_due_reminder_wakes_the_session_it_names_once_and_types_no_text_of_it() {
        let h = H::new();
        let (_, _, pane) = stuck_session(&h, "bsr", "idle", &[]);
        let row = || wake_cells("bsr", None, None);
        // not due yet (cort already shows it as upcoming), not marked, or another session's
        reminders(
            &h,
            &[
                (REMIND_A, 1, Some("me/bsr")),
                (REMIND_B, -9, None),
                ("cccccccccccc", -9, Some("other/bsr")),
                ("dddddddddddd", -9, Some("me/another")),
            ],
        );
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty(), "{said:?}");
        assert_eq!(
            h.reminder_reads.borrow().as_slice(),
            [format!("{}/bsr", h.home())]
        );
        // due: typed and entered, into that claude's pane
        h.later();
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent(), [(pane, remind_nudge(REMIND_A))]);
        assert_eq!(h.w.keys().last().unwrap(), "Enter");
        assert_eq!(wake_actions(&h), ["remind-woken:aaaaaaaaaaaa"]);
        assert!(
            said.iter()
                .any(|l| l.contains("; remind: woken aaaaaaaaaaaa")),
            "{said:?}"
        );
        assert_eq!(reported(&h).wake, None);
        // the next round, and the first of another boot: not again
        h.later();
        wake_run(&h, row());
        h.push(vec![row()]);
        h.run(&Opts {
            new_boot: true,
            ..Opts::default()
        });
        assert_eq!(h.w.sent().len(), 1);
        let paths = h.paths(&Opts::default());
        for file in [paths.log(), paths.state(), paths.reminders()] {
            let text = fs::read_to_string(&file).unwrap_or_default();
            assert!(!text.contains("SECRET-TEXT"), "{file:?}: {text}");
        }
        assert_eq!(mode(&paths.reminders()), 0o600);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reminder_left_open_is_told_three_times_and_a_deferred_one_afresh() {
        let h = H::new();
        idle_on_board(&h);
        let row = || wake_cells("bsr", None, None);
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        for _ in 0..200 {
            wake_run(&h, row());
            h.later();
        }
        assert_eq!(h.w.sent().len(), 3);
        assert_eq!(
            wake_actions(&h),
            [
                "remind-woken:aaaaaaaaaaaa",
                "remind-woken:aaaaaaaaaaaa",
                "remind-woken:aaaaaaaaaaaa",
                "remind-unhandled:aaaaaaaaaaaa"
            ]
        );
        // deferred: quiet until the new instant, then told again
        reminders(&h, &[(REMIND_A, 90, Some("me/bsr"))]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 3);
        h.later();
        h.later();
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 4);
        // closed: nothing more, and nothing of it is kept
        reminders(&h, &[]);
        for _ in 0..40 {
            h.later();
            wake_run(&h, row());
        }
        assert_eq!(h.w.sent().len(), 4);
        let kept = fs::read_to_string(h.paths(&Opts::default()).reminders()).unwrap();
        assert!(!kept.contains(REMIND_A), "{kept}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn two_due_reminders_are_told_one_a_round_the_first_due_first() {
        let h = H::new();
        idle_on_board(&h);
        let row = || wake_cells("bsr", None, None);
        reminders(
            &h,
            &[
                (REMIND_A, -5, Some("me/bsr")),
                (REMIND_B, -50, Some("me/bsr")),
            ],
        );
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        h.later();
        wake_run(&h, row());
        let sent: Vec<String> = h.w.sent().into_iter().map(|(_, text)| text).collect();
        assert_eq!(sent, [remind_nudge(REMIND_B), remind_nudge(REMIND_A)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_claude_a_draft_and_someone_at_the_session_make_a_reminder_wait() {
        let row = || wake_cells("bsr", None, None);
        // busy: cort is not even asked
        let h = H::new();
        stuck_session(&h, "bsr", "busy", &[]);
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        wake_run(&h, row());
        assert!(h.w.keys().is_empty());
        assert!(h.reminder_reads.borrow().is_empty());
        // a person typed there a minute ago
        let h = H::new();
        idle_on_board(&h);
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        h.w.client("bsr", h.now.get() - 60);
        wake_run(&h, row());
        assert!(h.w.keys().is_empty());
        assert_eq!(wake_actions(&h), ["skip:attended"]);
        // a draft in the box stays as it is, however often it is met, and is no try
        let h = H::new();
        idle_on_board(&h);
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        h.w.input.replace(vec!["my draft".to_owned()]);
        for _ in 0..5 {
            wake_run(&h, row());
            h.later();
        }
        assert!(h.w.keys().is_empty());
        assert_eq!(*h.w.input.borrow(), ["my draft"]);
        assert_eq!(wake_actions(&h), ["skip:input-has-draft"; 5]);
        h.w.input.replace(vec![]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reminder_not_taken_is_entered_again_and_given_up_after_three() {
        let h = H::new();
        idle_on_board(&h);
        let row = || wake_cells("bsr", None, None);
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        h.w.swallow_enter.set(true);
        wake_run(&h, row());
        assert_eq!(wake_actions(&h).last().unwrap(), "not-submitted");
        assert_eq!(*h.w.input.borrow(), [remind_nudge(REMIND_A)]);
        // the supervisor went away: the text in the box is entered as it is
        h.supervisor.replace(crate::fleet_afk::Supervisor::Unknown {
            reason: "x".to_owned(),
        });
        h.w.swallow_enter.set(false);
        wake_run(&h, row());
        assert_eq!(
            wake_actions(&h).last().unwrap(),
            "remind-woken:aaaaaaaaaaaa"
        );
        assert_eq!(h.w.sent().len(), 1, "typed a second time");
        // never taken: three tries, then no key for it any more
        let h = H::new();
        idle_on_board(&h);
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        h.w.swallow_enter.set(true);
        for _ in 0..3 {
            wake_run(&h, row());
        }
        assert_eq!(
            wake_actions(&h).last().unwrap(),
            "remind-gave-up:aaaaaaaaaaaa"
        );
        let keys = h.w.keys().len();
        wake_run(&h, row());
        assert_eq!(h.w.keys().len(), keys);
        // its text is still in the box: the next reminder takes it out and goes on
        h.w.swallow_enter.set(false);
        reminders(
            &h,
            &[(REMIND_A, 0, Some("me/bsr")), (REMIND_B, 0, Some("me/bsr"))],
        );
        wake_run(&h, row());
        assert_eq!(
            wake_actions(&h).last().unwrap(),
            "remind-woken:bbbbbbbbbbbb"
        );
        assert_eq!(h.w.sent().last().unwrap().1, remind_nudge(REMIND_B));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_closed_reminders_text_left_in_the_box_is_no_draft_to_the_board_or_the_stuck_wake() {
        let left = || {
            let h = H::new();
            let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[]);
            board_reply(&h, vec![board_msg(100, "a@b", "other")]);
            wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
            reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
            h.w.swallow_enter.set(true);
            wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
            assert_eq!(*h.w.input.borrow(), [remind_nudge(REMIND_A)]);
            h.w.swallow_enter.set(false);
            reminders(&h, &[]);
            (h, claude)
        };
        let (h, _) = left();
        // closed, and a quiet round that forgets it, before mail comes
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#101");
        assert_eq!(h.w.sent().last().unwrap().1, board_nudge(101, "catgpu"));
        let state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert!(state.remind_left.is_empty());
        let (h, claude) = left();
        let dir = format!("{}/bsr", h.home());
        claude_files(&h, claude, "idle", &dir, &[api_error_line("a-1")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(wake_actions(&h).last().unwrap(), "woken");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reminders_text_is_known_for_ours_after_a_crash_and_after_a_clear_that_failed() {
        // the state file already names the text as its first key goes
        let h = H::new();
        idle_on_board(&h);
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        let state_path = h.paths(&Opts::default()).state();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let into = Rc::clone(&seen);
        h.w.after_press.borrow_mut().push((
            0,
            Box::new(move |_: &W| {
                let state = StateFile::read(&state_path).unwrap();
                into.borrow_mut()
                    .extend(state.remind_left.get("bsr").cloned().unwrap_or_default());
            }),
        ));
        h.w.swallow_enter.set(true);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(*seen.borrow(), [remind_nudge(REMIND_A)]);
        // A is closed with its text in the box, B comes due, and the first key of the clearing
        // is refused by tmux: A's text is still known, and the next round goes on
        reminders(&h, &[(REMIND_B, 0, Some("me/bsr"))]);
        h.w.swallow_enter.set(false);
        h.w.refuse_press.set(Some(h.w.keys().len()));
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(*h.w.input.borrow(), [remind_nudge(REMIND_A)]);
        h.w.refuse_press.set(None);
        wake_run(&h, wake_cells("bsr", None, None));
        assert_eq!(
            wake_actions(&h).last().unwrap(),
            "remind-woken:bbbbbbbbbbbb"
        );
        let state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert!(state.remind_left.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_board_wake_and_a_reminder_are_not_typed_in_one_round() {
        let h = H::new();
        idle_on_board(&h);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#101");
        wake_run(&h, row());
        assert_eq!(
            wake_actions(&h).last().unwrap(),
            "remind-woken:aaaaaaaaaaaa"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cort_that_does_not_answer_and_a_broken_file_wake_nobody_and_change_no_exit_code() {
        let h = H::new();
        idle_on_board(&h);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        *h.reminders.borrow_mut() = Err("cort did not answer in time".to_owned());
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            wake_actions(&h),
            [
                "board-cursor-set",
                "remind-read-failed: cort did not answer in time"
            ]
        );
        // the board goes on
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#101");
        let sent = h.w.sent().len();
        reminders(&h, &[(REMIND_A, 0, Some("me/bsr"))]);
        fs::write(h.paths(&Opts::default()).reminders(), "{").unwrap();
        let (code, _) = wake_run(&h, row());
        assert_eq!((code, h.w.sent().len()), (0, sent));
        assert!(wake_actions(&h)
            .last()
            .unwrap()
            .starts_with("remind-memory-unreadable"));
        // a dry run neither asks nor types
        fs::remove_file(h.paths(&Opts::default()).reminders()).unwrap();
        let reads = h.reminder_reads.borrow().len();
        h.push(vec![row()]);
        h.run(&Opts {
            dry_run: true,
            ..Opts::default()
        });
        assert_eq!(h.reminder_reads.borrow().len(), reads);
        assert_eq!(h.w.sent().len(), sent);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_message_for_the_idle_row_is_typed_entered_and_the_cursor_moves() {
        let h = H::new();
        let (_, claude, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        let _ = claude;
        // the first sight: someone else's message is the cursor
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        // a new round: two messages for the row and one for another name -- one batch, woken
        // once, named by the batch's lowest id
        board_reply(
            &h,
            vec![
                board_msg(101, "claude-code@nuc11i5", "catgpu"),
                board_msg(102, "a@b", "catgpu,NUC"),
                board_msg(103, "a@b", "other"),
            ],
        );
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        // the text and the Enter are two presses of their own, into that claude's pane
        assert_eq!(h.w.sent(), [(pane_id.clone(), board_nudge(101, "catgpu"))]);
        assert_eq!(
            h.w.keys(),
            [
                format!("type {}", board_nudge(101, "catgpu")),
                "Enter".to_owned()
            ]
        );
        assert_eq!(
            h.board_reads.borrow().as_slice(),
            [
                ("claude-code".to_owned(), None),
                ("claude-code".to_owned(), Some(100)),
            ]
        );
        // the cursor moves past everything read, the pending wake is over
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.board.as_str(), b.cursor, b.pending.is_none()),
            ("claude-code", 103, true)
        );
        assert_eq!(
            wake_actions(&h),
            ["board-cursor-set", "board-receipt-none", "board-woken:#101"]
        );
        // a board wake is no finding: the exit code is 0, the WAKE column says nothing
        assert_eq!(code, 0);
        assert_eq!(reported(&h).wake, None);
        assert!(
            said.iter().any(|l| l.contains("; board: woken #101")),
            "{said:?}"
        );
        // the next round, nothing new for the row: no keys, the cursor moves quietly
        board_reply(&h, vec![board_msg(104, "a@b", "other")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "typed again");
        assert_eq!(board_state(&h).unwrap().cursor, 104);
        // of the message nothing but its id is anywhere: not in the log, the state, the posts
        // or what ensure said
        assert!(h.posts.borrow().is_empty());
        let paths = h.paths(&Opts::default());
        for file in [paths.log(), paths.state()] {
            let text = fs::read_to_string(&file).unwrap_or_default();
            assert!(!text.contains("SECRET-BOARD-BODY"), "{file:?}: {text}");
        }
        assert!(
            said.iter().all(|l| !l.contains("SECRET-BOARD-BODY")),
            "{said:?}"
        );
    }

    /// `board_cells` with the squad's cell carrying `squad` instead of NULL.
    #[cfg(target_os = "linux")]
    fn board_cells_squad(session: &str, wake_on: &str, squad: &str) -> Vec<Value> {
        let mut c = wake_cells(session, None, None);
        c.push(text(squad));
        c.push(json!({"type": "null"}));
        c.push(text(wake_on));
        c
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_with_a_squad_is_woken_and_a_failed_board_read_wakes_nothing() {
        let h = H::new();
        let _ = stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_squad("bsr", "aib:claude-code:catgpu", "bsr");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        assert_eq!(wake_run(&h, row()).0, 0);
        // a read that fails: nothing typed, the cursor stands
        h.board_replies
            .borrow_mut()
            .push_back(Err("llm4cc cannot be run: not found".to_owned()));
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.sent().is_empty(), "nothing typed: {said:?}");
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        assert!(
            wake_actions(&h)
                .iter()
                .any(|a| a.starts_with("board-read-failed")),
            "{:?}",
            wake_actions(&h)
        );
        // the message is there at the next round
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "{said:?}");
        assert_eq!(board_state(&h).unwrap().cursor, 101);
    }

    /// A codex in front of `bsr`'s pane, its screen a codex's: the board wake setup for a
    /// session that runs codex (registered launcher aside). Returns the pane id.
    #[cfg(target_os = "linux")]
    fn codex_on_board(h: &H) -> String {
        let dir = format!("{}/bsr", h.home());
        let pane = h.w.pane("bsr", "0", "zsh", Some(&dir));
        h.w.prog(pane, "codex", Some(&dir));
        h.w.codex_screen.set(true);
        h.w.panes.borrow().last().unwrap().pane_id.clone()
    }

    /// `board_cells` with a notify target: the rows the codex fallback posts to.
    #[cfg(target_os = "linux")]
    fn board_cells_notify(session: &str, wake_on: &str, notify: &str) -> Vec<Value> {
        let mut c = wake_cells(session, None, Some(notify));
        c.push(json!({"type": "null"}));
        c.push(json!({"type": "null"}));
        c.push(text(wake_on));
        c
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inbox_watch_and_patrol_share_the_lock_cursor_and_receipt_without_other_ensure_actions() {
        let h = H::new();
        let dir = format!("{}/bsr", h.home());
        fs::create_dir_all(&dir).unwrap();
        let id = codex_on_board(&h);
        h.w.enter_works_on_screen.set(true);
        let pane = h.w.panes.borrow()[0].clone();
        h.w.inbox.replace(Some(format!(
            "4242|10|bsr|{}|{}|{}|{}|0|codex|{dir}|work",
            pane.session_id, pane.window_id, id, pane.pane_pid
        )));
        let row = || board_cells("bsr", "aib:claude-code:bsr");
        let expected = read_cells(
            &[Value::Array(row())],
            &Allow::default(),
            &h.home(),
            Some("me"),
        )[0]
        .row()
        .unwrap();
        let tick = Opts {
            inbox_tick: Some((expected, 100)),
            ..Default::default()
        };
        // The watcher cannot create sessions or a second ensure state.
        assert_eq!(h.run(&tick).0, 1);
        wake_run(&h, wake_cells("bsr", None, None));
        let lock = take_lock(&h.runtime().join("claudecat").join(LOCK_FILE))
            .unwrap()
            .unwrap();
        assert_eq!(h.run(&tick).1, ["patrol in progress"]);
        drop(lock);
        h.push(vec![wake_cells("bsr", None, None)]);
        assert_eq!(h.run(&tick).1, ["registration changed"]);
        h.w.working.set(true);
        h.w.codex_working_left.set(1000);
        h.push(vec![row()]);
        assert_eq!(h.run(&tick).1, ["target not ready"]);
        assert!(h.w.sent().is_empty());
        h.w.working.set(false);
        h.w.codex_working_left.set(0);
        let unread = || {
            board_reply(&h, vec![board_msg(101, "boss", "bsr")]);
            board_receipt(&h, Ok(Some(100)));
        };
        unread();
        h.push(vec![row()]);
        let outcome = h.run(&tick);
        assert_eq!(outcome.0, 0, "{outcome:?}");
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(h.pushes.get(), 0);
        assert!(h.keyed.borrow().is_empty());
        assert_eq!(board_state(&h).unwrap().told.unwrap().highest, 101);
        unread();
        wake_run(&h, row());
        unread();
        h.push(vec![row()]);
        assert_eq!(h.run(&tick).0, 0);
        assert_eq!(h.w.sent().len(), 1);
        assert!(h.posts.borrow().is_empty());
        let check: Value = serde_json::from_slice(
            &fs::read(h.tmp.path().join("data/inbox-check-bsr.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(check["target"], format!("{id}/codex"));
        assert_eq!(check["failed"], false);
        assert!(!check.to_string().contains("boss"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mixed_inbox_only_delivers_to_the_bound_pane_and_rejects_recreation() {
        let h = H::new();
        let dir = format!("{}/bsr", h.home());
        fs::create_dir_all(&dir).unwrap();
        let codex = codex_on_board(&h);
        idle_on_board(&h);
        h.w.enter_works_on_screen.set(true);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        let lines =
            h.w.panes
                .borrow()
                .iter()
                .zip(["codex", "claude"])
                .map(|(p, cmd)| {
                    format!(
                        "4242|10|bsr|{}|{}|{}|{}|0|{cmd}|{dir}|same",
                        p.session_id, p.window_id, p.pane_id, p.pane_pid
                    )
                })
                .collect::<Vec<_>>();
        h.w.inbox.replace(Some(lines.join("\n")));
        let (_, said) = wake_run(&h, row());
        assert!(said.join(" ").contains("ambiguous"), "{said:?}");
        assert!(h.w.sent().is_empty());
        h.w.inbox.replace(Some(lines[0].clone()));
        board_reply(&h, vec![board_msg(100, "boss", "other")]);
        wake_run(&h, row());
        let path = crate::fleet_inbox::route::path(&h.tmp.path().join("data"), "bsr");
        let mut binding: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        binding["explicit"] = json!(true);
        fs::write(&path, binding.to_string()).unwrap();
        h.w.inbox.replace(Some(lines.join("\n")));
        h.w.flag("bsr", |p| p.active = p.pane_id != codex);
        board_reply(&h, vec![board_msg(101, "boss", "catgpu")]);
        let (_, said) = wake_run(&h, row());
        assert_eq!(
            h.w.sent(),
            [(codex, board_nudge(101, "catgpu"))],
            "{said:?}"
        );
        board_reply(&h, vec![]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        h.w.inbox
            .replace(Some(lines.join("\n").replace("4242|10", "4242|11")));
        let (_, said) = wake_run(&h, row());
        assert!(said.join(" ").contains("target-changed"), "{said:?}");
        assert_eq!(h.w.sent().len(), 1);
    }

    /// The row `bsr` on its board, with a squad and a notify where given.
    #[cfg(target_os = "linux")]
    fn reach_row(squad: Option<&str>, notify: Option<&str>) -> Vec<Value> {
        let mut row = board_cells("bsr", "aib:claude-code:catgpu");
        row[12] = notify.map_or(json!({"type": "null"}), text);
        row[13] = squad.map_or(json!({"type": "null"}), text);
        row
    }

    /// Another row of squad `s`, as the store has it.
    #[cfg(target_os = "linux")]
    fn mate(host: &str, session: &str, flagship: bool, wake_on: Option<&str>) -> Vec<Value> {
        let mut row = board_cells(session, "");
        row[0] = text(host);
        row[13] = text("s");
        row[14] = json!({"type": "integer", "value": if flagship { "1" } else { "0" }});
        row[15] = wake_on.map_or(json!({"type": "null"}), text);
        row
    }

    #[cfg(target_os = "linux")]
    fn binding_of(h: &H) -> Value {
        let file = crate::fleet_inbox::route::path(&h.tmp.path().join("data"), "bsr");
        serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
    }

    #[cfg(target_os = "linux")]
    fn rebind(h: &H, change: impl FnOnce(&mut Value)) {
        let mut binding = binding_of(h);
        change(&mut binding["target"]);
        let file = crate::fleet_inbox::route::path(&h.tmp.path().join("data"), "bsr");
        fs::write(file, binding.to_string()).unwrap();
    }

    /// A server that shows its panes to the inbox, and the row's directory.
    #[cfg(target_os = "linux")]
    fn live(h: &H) {
        fs::create_dir_all(format!("{}/bsr", h.home())).unwrap();
        h.w.server.set(true);
        h.w.inbox_live.set(true);
    }

    /// An idle claude whose row is bound to a pane that was made again since.
    #[cfg(target_os = "linux")]
    fn blocked() -> (H, u32) {
        let h = H::new();
        let (_, claude, id) = stuck_session(&h, "bsr", "idle", &[]);
        live(&h);
        bind(&h, &id, claude, true);
        rebind(&h, |t| t["pane_pid"] = json!(1));
        (h, claude)
    }

    /// An ensure round ten minutes after the last.
    #[cfg(target_os = "linux")]
    fn reach_round(h: &H, row: Vec<Value>) -> (i32, Vec<String>) {
        h.now.set(h.now.get() + 600);
        wake_run(h, row)
    }

    #[cfg(target_os = "linux")]
    fn unreached(h: &H) -> Option<crate::fleet_wake::Unreached> {
        StateFile::read(&h.paths(&Opts::default()).state())
            .and_then(|s| s.unreached.get("bsr").cloned())
    }

    /// (board, to, author) of each post.
    #[cfg(target_os = "linux")]
    fn told(h: &H) -> Vec<(String, String, String)> {
        let posts = h.posts.borrow();
        posts
            .iter()
            .map(|p| (p.0.clone(), p.1.clone(), p.2.clone()))
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn as_told(to: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
        to.iter()
            .map(|(b, t, a)| (b.to_string(), t.to_string(), a.to_string()))
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_restarted_in_its_pane_gets_the_next_message_and_the_binding_its_pid() {
        for explicit in [true, false] {
            let h = H::new();
            let (pane, old, id) = stuck_session(&h, "bsr", "idle", &[]);
            live(&h);
            bind(&h, &id, old, explicit);
            board_reply(&h, vec![board_msg(100, "boss", "other")]);
            wake_run(&h, reach_row(None, None));
            let before = binding_of(&h);
            h.w.kill(old);
            let dir = format!("{}/bsr", h.home());
            let new = h.w.prog(pane, "claude", Some(&dir));
            claude_files(&h, new, "idle", &dir, &[]);
            board_reply(&h, vec![board_msg(101, "boss", "catgpu")]);
            let (code, said) = wake_run(&h, reach_row(None, None));
            assert_eq!(code, 0, "{said:?}");
            assert_eq!(h.w.sent(), [(id, board_nudge(101, "catgpu"))], "{said:?}");
            let mut expected = before;
            expected["target"]["pid"] = json!(new);
            assert_eq!(binding_of(&h), expected, "only the pid is another");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_restart_between_the_two_readings_of_a_round_is_not_typed_into() {
        for program in ["claude", "codex"] {
            let h = H::new();
            let dir = format!("{}/bsr", h.home());
            let id = if program == "codex" {
                codex_on_board(&h)
            } else {
                idle_on_board(&h);
                h.w.panes.borrow()[0].pane_id.clone()
            };
            let pane = h.w.pane_pid(&id);
            h.w.enter_works_on_screen.set(true);
            live(&h);
            board_reply(&h, vec![board_msg(100, "boss", "other")]);
            wake_run(&h, reach_row(None, None));
            // the files of the one to come say idle: nothing but its identity is against it
            let next = 1000 + h.w.next.get() + 1;
            claude_files(&h, next, "idle", &dir, &[]);
            *h.on_board_read.borrow_mut() = Some(Box::new(move |w: &W| {
                let old = w.procs.borrow().foreground_pid(pane).unwrap();
                w.kill(old);
                assert_eq!(w.prog(pane, program, Some(&dir)), next);
            }));
            board_reply(&h, vec![board_msg(101, "boss", "catgpu")]);
            let (_, said) = wake_run(&h, reach_row(None, None));
            assert!(h.w.sent().is_empty(), "{program}: {said:?}");
            assert!(
                said.join(" ").contains("target-changed-or-held")
                    || wake_actions(&h)
                        .iter()
                        .any(|a| a.contains("target-changed-or-held")),
                "{program}: {said:?} {:?}",
                wake_actions(&h)
            );
            // the round after reads the new one whole
            *h.on_board_read.borrow_mut() = None;
            board_reply(&h, vec![board_msg(101, "boss", "catgpu")]);
            wake_run(&h, reach_row(None, None));
            assert_eq!(h.w.sent(), [(id, board_nudge(101, "catgpu"))], "{program}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_binding_follows_the_claude_ensure_started_only_from_the_rows_own_lost_pane() {
        type Before = fn(&H, &mut Value);
        let cases: [(&str, bool, Before); 7] = [
            ("pane gone", true, |_, _| {}),
            ("another server, the id there again", true, |h, t| {
                t["server"] = json!(1);
                t["pane"] = json!(h.w.panes.borrow()[0].pane_id);
            }),
            ("another window", false, |_, t| t["window"] = json!("dev")),
            ("another program", false, |_, t| {
                t["program"] = json!("codex")
            }),
            ("another host", false, |_, t| t["host"] = json!("gpu")),
            ("its id is there again with another shell", true, |h, t| {
                t["pane"] = json!(h.w.panes.borrow()[0].pane_id)
            }),
            (
                "the pane is still there, in another session",
                false,
                |h, t| {
                    t["pane_pid"] = json!(h.w.pane("else", "claude", "zsh", None));
                    t["pane"] = json!(h.w.panes.borrow().last().unwrap().pane_id);
                },
            ),
        ];
        for (case, follows, change) in cases {
            for explicit in [true, false] {
                let h = H::new();
                live(&h);
                let dir = format!("{}/bsr", h.home());
                fs::create_dir_all(&dir).unwrap();
                let pane = h.w.pane("bsr", "claude", "zsh", Some(&dir));
                let id = h.w.panes.borrow()[0].pane_id.clone();
                bind(&h, &id, pane, explicit);
                rebind(&h, |t| {
                    t["pane"] = json!("%98");
                    t["pane_pid"] = json!(1);
                    t["window"] = json!("claude");
                    change(&h, t);
                });
                let before = binding_of(&h);
                let row = || with(reach_row(None, None), 2, text("claude"));
                let (code, said) = wake_run(&h, row());
                assert_eq!((code, state(&said, "bsr/claude")), (0, "started"), "{case}");
                let after = binding_of(&h);
                assert_eq!(after["explicit"], explicit, "{case}");
                if !follows {
                    assert_eq!(after, before, "{case}");
                    continue;
                }
                let claude = h.w.claude_pids()[0];
                assert_eq!(after["target"]["pane"], json!(id), "{case}");
                assert_eq!(after["target"]["pane_pid"], pane, "{case}");
                assert_eq!(after["target"]["pid"], claude, "{case}");
                assert_eq!(after["target"]["server"], 4242, "{case}");
                // and the board goes there
                claude_files(&h, claude, "idle", &dir, &[]);
                h.w.input.borrow_mut().clear();
                board_reply(&h, vec![board_msg(100, "boss", "other")]);
                wake_run(&h, row());
                board_reply(&h, vec![board_msg(101, "boss", "catgpu")]);
                let (_, said) = wake_run(&h, row());
                assert_eq!(
                    h.w.sent().last().unwrap(),
                    &(id, board_nudge(101, "catgpu")),
                    "{case}: {said:?}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_start_that_died_takes_no_binding_along() {
        let h = H::new();
        live(&h);
        let dir = format!("{}/bsr", h.home());
        fs::create_dir_all(&dir).unwrap();
        let pane = h.w.pane("bsr", "claude", "zsh", Some(&dir));
        let id = h.w.panes.borrow()[0].pane_id.clone();
        bind(&h, &id, pane, true);
        rebind(&h, |t| t["pane"] = json!("%98"));
        let before = binding_of(&h);
        // gone between the confirming reading and the check: the third with it there is the check's
        let seen = Cell::new(0);
        h.w.at_snapshot.replace(Some(Box::new(move |w: &W| {
            if let Some(pid) = w.claude_pids().first() {
                seen.set(seen.get() + 1);
                if seen.get() == 2 {
                    w.kill(*pid);
                }
            }
        })));
        let (_, said) = wake_run(&h, reach_row(None, None));
        assert!(
            said.iter().any(|l| l.contains("died after it was started")),
            "{said:?}"
        );
        assert_eq!(binding_of(&h), before);
        let log = fs::read_to_string(h.paths(&Opts::default()).log()).unwrap();
        assert!(!log.contains("delivery"), "not even tried: {log}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_the_board_does_not_reach_is_told_of_in_the_second_round_and_daily() {
        let (h, _) = blocked();
        let row = || reach_row(Some("s"), Some(NOTIFY));
        let (code, said) = reach_round(&h, row());
        assert_eq!((code, state(&said, "bsr")), (0, "ok"), "{said:?}");
        assert!(h.posts.borrow().is_empty(), "a restart is not news");
        let since = h.now.get();
        let (code, said) = reach_round(&h, row());
        assert_eq!((code, state(&said, "bsr")), (0, "ok"), "{said:?}");
        let at = crate::fleet_report::local_time(since);
        let body = |reason: &str| {
            format!(
                "me/bsr：從 {at} 起，板上給它的訊息送不到（{reason}）。請在 me 先預覽 \
                 `claudecat fleet inbox target --session bsr`，確認是哪個 pane 後套用 \
                 `claudecat fleet inbox target --session bsr --pane %ID --apply`。"
            )
        };
        assert_eq!(
            h.posts.borrow().as_slice(),
            [(
                "claude-code".to_owned(),
                "NUC".to_owned(),
                "claudecat@me".to_owned(),
                body("target-changed")
            )]
        );
        assert_eq!(h.squad_reads.get(), 0, "a notify needs no squad");
        // another reason of the same row is not told of within the day
        let file = crate::fleet_inbox::route::path(&h.tmp.path().join("data"), "bsr");
        fs::remove_file(file).unwrap();
        let dir = format!("{}/bsr", h.home());
        let other = h.w.pane("bsr", "1", "zsh", Some(&dir));
        h.w.prog(other, "claude", Some(&dir));
        let (_, said) = reach_round(&h, row());
        assert!(said.join(" ").contains("skip:ambiguous"), "{said:?}");
        h.now.set(since + 600 + 24 * 3600 - 601);
        reach_round(&h, row());
        assert_eq!(h.posts.borrow().len(), 1);
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: "2026-12-26T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        reach_round(&h, row());
        assert_eq!(h.posts.borrow().len(), 2);
        assert_eq!(
            h.posts.borrow()[1].3,
            body("ambiguous") + crate::fleet_afk::AFK_NOTICE_SUFFIX
        );
        assert!(h.w.sent().is_empty() && h.w.keys().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_is_kept_of_an_unreached_row_goes_when_it_is_reached_and_starts_anew() {
        let (h, claude) = blocked();
        let row = || reach_row(None, Some(NOTIFY));
        reach_round(&h, row());
        reach_round(&h, row());
        assert_eq!(h.posts.borrow().len(), 1);
        let pane = h.w.panes.borrow()[0].pane_pid;
        // cannot be told: neither reached nor a round of its own
        let kept = unreached(&h).unwrap();
        h.w.inbox.replace(Some("no inventory".to_owned()));
        h.w.inbox_live.set(false);
        reach_round(&h, row());
        assert_eq!(unreached(&h), Some(kept));
        h.w.inbox_live.set(true);
        rebind(&h, |t| t["pane_pid"] = json!(pane));
        reach_round(&h, row());
        assert_eq!(unreached(&h), None);
        // told again within the day, for it was reached between, and in the second round again
        // (another program's pane: ensure does not take that binding along to its start)
        rebind(&h, |t| t["program"] = json!("codex"));
        reach_round(&h, row());
        assert_eq!(h.posts.borrow().len(), 1);
        // its claude was not running in between: the rounds are not in a row
        h.w.kill(claude);
        h.w.never_spawns.set(false);
        let (_, said) = reach_round(&h, row());
        assert_eq!(state(&said, "bsr"), "started");
        reach_round(&h, row());
        assert_eq!(h.posts.borrow().len(), 1);
        reach_round(&h, row());
        assert_eq!(h.posts.borrow().len(), 2);
        // a row without a wake_on has nothing to be told of
        h.push(vec![with(row(), 15, json!({"type": "null"}))]);
        h.run(&Opts::default());
        assert_eq!(unreached(&h), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn without_a_notify_the_flagship_is_told_and_of_the_flagship_the_others() {
        let me = |flagship| mate("me", "bsr", flagship, Some("aib:claude-code:catgpu"));
        let off = |row| with(row, 8, json!({"type": "integer", "value": "0"}));
        let other_squad = with(
            mate("gpu", "x", true, Some("aib:claude-code:x")),
            13,
            text("t"),
        );
        let lead = |wake_on| mate("gpu", "lead", true, wake_on);
        let wake = "fleet-dispatch";
        type Case<'a> = (&'a str, Vec<Vec<Value>>, Vec<(&'a str, &'a str, &'a str)>);
        let cases: Vec<Case> = vec![
            (
                "the first address of the flagship",
                vec![
                    me(false),
                    lead(Some("aib:claude-code:boss,all-of-us")),
                    mate("gpu", "third", false, Some("aib:claude-code:third")),
                    other_squad.clone(),
                ],
                vec![("claude-code", "boss", wake)],
            ),
            (
                "a flagship without a wake_on, as for an overdue dispatch",
                vec![me(false), lead(None)],
                vec![("claude-code", "lead", wake)],
            ),
            (
                "the flagship itself",
                vec![
                    me(true),
                    mate("gpu", "a", false, Some("aib:claude-code:a,g")),
                    mate("red", "b", false, Some("aib:other:b")),
                    mate("red", "c", false, Some("aib:other:b,c")),
                    mate("red", "d", false, None),
                    off(mate("red", "e", false, Some("aib:claude-code:e"))),
                    other_squad.clone(),
                ],
                vec![("claude-code", "a", wake), ("other", "b", wake)],
            ),
            (
                "a flagship that is off",
                vec![me(false), off(lead(None))],
                vec![],
            ),
            ("no flagship", vec![me(false)], vec![]),
            ("a flagship alone", vec![me(true)], vec![]),
        ];
        for (case, rows, to) in cases {
            let (h, _) = blocked();
            *h.squads.borrow_mut() = Ok(rows);
            reach_round(&h, reach_row(Some("s"), None));
            assert_eq!(h.squad_reads.get(), 0, "{case}: read only when due");
            let (code, _) = reach_round(&h, reach_row(Some("s"), None));
            assert_eq!(code, 0, "{case}");
            assert_eq!(told(&h), as_told(&to), "{case}");
            let nobody = wake_actions(&h)
                .iter()
                .filter(|a| a.starts_with("unreached:target-changed: nobody to tell"))
                .count();
            assert_eq!(nobody, usize::from(to.is_empty()), "{case}");
            // where somebody comes to be there, they are told at once
            if to.is_empty() {
                *h.squads.borrow_mut() = Ok(vec![me(false), lead(None)]);
                reach_round(&h, reach_row(Some("s"), None));
                assert_eq!(told(&h).len(), 1, "{case}");
            }
        }
        // no squad: nobody, and nothing to read
        let (h, _) = blocked();
        reach_round(&h, reach_row(None, None));
        reach_round(&h, reach_row(None, None));
        assert_eq!((h.posts.borrow().len(), h.squad_reads.get()), (0, 0));
        assert!(wake_actions(&h)
            .iter()
            .any(|a| a.contains("nobody to tell")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_notice_that_cannot_be_posted_or_addressed_is_tried_by_the_next_round() {
        let row = || reach_row(Some("s"), None);
        let failures = |h: &H| {
            let actions = wake_actions(h);
            actions
                .iter()
                .filter(|a| a.starts_with("notify-failed"))
                .count()
        };
        let mates = vec![
            mate("me", "bsr", true, Some("aib:claude-code:catgpu")),
            mate("gpu", "a", false, Some("aib:claude-code:a")),
            mate("gpu", "b", false, Some("aib:other:b")),
        ];
        let (h, _) = blocked();
        reach_round(&h, row());
        *h.squads.borrow_mut() = Err("cannot reach Turso".to_owned());
        let (code, _) = reach_round(&h, row());
        assert_eq!((code, told(&h).len(), failures(&h)), (0, 0, 1));
        let leaving = mate("gpu", "leaving", false, Some("aib:claude-code:leaving"));
        *h.squads.borrow_mut() = Ok([mates.clone(), vec![leaving]].concat());
        h.post_fails.set(true);
        let (code, _) = reach_round(&h, row());
        assert_eq!((code, told(&h).len(), failures(&h)), (0, 0, 4));
        h.post_fails.set(false);
        // nobody was told yet: whom to tell is asked anew
        *h.squads.borrow_mut() = Ok(mates);
        // one of the two goes: only the other is tried again
        *h.refused_board.borrow_mut() = "other".to_owned();
        reach_round(&h, row());
        reach_round(&h, row());
        let a = ("claude-code", "a", "fleet-dispatch");
        assert_eq!((told(&h), failures(&h)), (as_told(&[a]), 6));
        h.refused_board.borrow_mut().clear();
        // still as it was to be told, to wake them, though the row has a `notify` by now
        reach_round(&h, reach_row(Some("s"), Some(NOTIFY)));
        reach_round(&h, row());
        let b = ("other", "b", "fleet-dispatch");
        assert_eq!((told(&h), failures(&h)), (as_told(&[a, b]), 6));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dry_run_tells_of_no_unreached_row_and_a_boot_counts_as_one_round() {
        let (h, _) = blocked();
        reach_round(&h, reach_row(None, Some(NOTIFY)));
        let file = h.paths(&Opts::default()).state();
        let before = fs::read(&file).unwrap();
        for _ in 0..2 {
            h.push(vec![reach_row(None, Some(NOTIFY))]);
            h.run(&Opts {
                dry_run: true,
                ..Default::default()
            });
        }
        assert!(h.posts.borrow().is_empty());
        assert_eq!(fs::read(&file).unwrap(), before);
        // a boot tries three times where a row fails
        let (h, _) = blocked();
        for _ in 0..BOOT_ATTEMPTS {
            h.push(vec![reach_row(None, None), cells("dead", "~/dead")]);
        }
        let (_, said) = h.run(&Opts {
            boot: true,
            ..Default::default()
        });
        assert!(
            said.iter().any(|l| l.contains("attempt 2 of 3 failed")),
            "{said:?}"
        );
        assert_eq!(unreached(&h).map(|u| u.rounds), Some(1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn manual_dispatch_records_codex_delivery_only_for_explicit_jobs() {
        let h = H::new();
        codex_on_board(&h);
        h.w.enter_works_on_screen.set(true);
        let row = || board_cells_squad("bsr", "aib:claude-code:catgpu", "bsr");
        board_reply(&h, vec![board_msg(100, "boss", "other")]);
        wake_run(&h, row());
        board_reply(
            &h,
            vec![
                (101, "boss".into(), "To: catgpu\n[dispatch] task".into()),
                board_msg(102, "boss", "catgpu"),
            ],
        );
        wake_run(&h, row());
        assert_eq!(*h.deliveries.borrow(), [(vec![101], "responded")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_with_a_board_message_is_typed_entered_and_seen_responding() {
        let h = H::new();
        let pane_id = codex_on_board(&h);
        // its Enter goes in and it works a moment, then is idle again at the box
        h.w.enter_works_on_screen.set(true);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        assert_eq!(
            wake_run(&h, row()).0,
            3,
            "a codex row settles busy, as before"
        );
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 3, "still busy-settled, no error: {said:?}");
        // the text and the Enter are two presses of their own, into the codex's pane
        assert_eq!(h.w.sent(), [(pane_id.clone(), board_nudge(101, "catgpu"))]);
        assert_eq!(
            h.w.keys(),
            [
                format!("type {}", board_nudge(101, "catgpu")),
                "Enter".to_owned()
            ]
        );
        assert_eq!(
            h.w.guards()[0].3,
            "codex",
            "tmux's guard names the program in front of the pane"
        );
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.pending.is_none()), (101, true));
        assert_eq!(
            wake_actions(&h),
            [
                "board-cursor-set",
                "board-receipt-none",
                "board-responded:#101"
            ]
        );
        assert!(
            said.iter().any(|l| l.contains("; board: responded #101")),
            "{said:?}"
        );
        assert!(h.posts.borrow().is_empty(), "responded: no fallback post");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_codex_is_not_typed_into_and_its_batch_waits() {
        let h = H::new();
        codex_on_board(&h);
        h.w.working.set(true);
        h.w.codex_working_left.set(1_000_000);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (_, said) = wake_run(&h, row());
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(
            board_state(&h).unwrap().cursor,
            100,
            "the batch waits: cursor unmoved"
        );
        assert!(
            wake_actions(&h).iter().any(|a| a == "skip:codex-busy"),
            "{:?}",
            wake_actions(&h)
        );
        assert!(h.posts.borrow().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_wake_with_no_response_posts_the_notify_fallback() {
        let h = H::new();
        codex_on_board(&h);
        // the Enter is taken (the box empties) but no Working line ever shows and no
        // prompt echoes: nothing a response can be told from
        let row = || board_cells_notify("bsr", "aib:claude-code:catgpu", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (_, said) = wake_run(&h, row());
        assert_eq!(
            h.w.keys(),
            [
                format!("type {}", board_nudge(101, "catgpu")),
                "Enter".to_owned()
            ],
            "{said:?}"
        );
        let posts = h.posts.borrow();
        assert_eq!(
            posts.len(),
            1,
            "the notify fallback, not silence: {posts:?}"
        );
        assert_eq!(
            (posts[0].0.as_str(), posts[0].1.as_str()),
            ("claude-code", "catgpu")
        );
        assert!(posts[0].3.contains("no response"), "{}", posts[0].3);
        drop(posts);
        let actions = wake_actions(&h);
        assert!(
            actions.iter().any(|a| a == "board-no-response:#101"),
            "{actions:?}"
        );
        assert!(actions.iter().any(|a| a == "notified"), "{actions:?}");
        // dealt with under the cursor alone: never typed again for the same batch
        assert_eq!(board_state(&h).unwrap().cursor, 101);
        assert!(
            said.iter().any(|l| l.contains("; board: no-response #101")),
            "{said:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_board_wake_carries_the_prefix_and_the_afk_sentence_and_a_pending_batch_keeps_its_text() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        assert_eq!(wake_run(&h, row()).0, 0);
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: crate::fleet::rfc3339_utc(h.now.get().saturating_sub(3600)),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        let sent = &h.w.sent()[0].1;
        assert!(sent.starts_with(&board_nudge(101, "catgpu")), "{sent}");
        assert!(sent.contains("（監督 AFK，自 "), "{sent}");
        assert_eq!(sent.matches("[claudecat wake]").count(), 1, "{sent}");
        // a batch already pending keeps its stored text exactly -- here a text from before
        // the prefix existed, typed while AFK: neither the prefix nor the sentence is added
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        assert_eq!(wake_run(&h, row()).0, 0);
        write_pending(&h, 101, 1, "看 claude-code 板 #101 起給 catgpu 的新訊息");
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: crate::fleet::rfc3339_utc(h.now.get().saturating_sub(3600)),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent(),
            [(
                pane_id,
                "看 claude-code 板 #101 起給 catgpu 的新訊息".to_owned()
            )]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_message_for_another_name_or_our_own_post_wakes_nobody() {
        let h = H::new();
        idle_on_board(&h);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu,NUC");
        wake_run(&h, row());
        // one message for another name, a broadcast the session sent itself, one of claudecat's
        // own posts addressed to the row
        board_reply(
            &h,
            vec![
                board_msg(101, "a@b", "someone-else"),
                board_msg(102, "bsr", "all"),
                board_msg(103, "claudecat@gpu", "catgpu"),
            ],
        );
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        // the cursor still moves past them, and the quiet round asks no receipt and logs
        // nothing about one: the read brought no message for the row
        assert_eq!(board_state(&h).unwrap().cursor, 103);
        assert_eq!(wake_actions(&h), ["board-cursor-set"]);
        assert!(
            h.board_receipt_calls.borrow().is_empty(),
            "a quiet round asks nothing"
        );
        assert!(h.posts.borrow().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_claude_is_not_typed_into_and_the_cursor_waits() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        wake_run(&h, row());
        // the claude is at work when the message arrives: the board is not read, nothing moves
        claude_files(&h, claude, "busy", &format!("{}/bsr", h.home()), &[]);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(h.board_reads.borrow().len(), 1, "the board was not read");
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        // idle again: the same message wakes it
        claude_files(&h, claude, "idle", &format!("{}/bsr", h.home()), &[]);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        let pane_id = h.w.panes.borrow().last().unwrap().pane_id.clone();
        assert_eq!(h.w.sent(), [(pane_id, board_nudge(101, "catgpu"))]);
        assert_eq!(board_state(&h).unwrap().cursor, 101);
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#101");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_whose_file_says_idle_but_whose_screen_works_gets_no_key() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        wake_run(&h, row());
        h.w.working.set(true);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(board_state(&h).unwrap().cursor, 100);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stuck_row_with_a_wake_on_gets_only_the_stuck_wake() {
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[compact_line(&h, "c-1", 60)]);
        let (code, said) = wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(code, 0, "{said:?}");
        // the stuck wake alone: the default nudge, once, and the board never read
        assert_eq!(h.w.sent(), [(pane_id, DEFAULT_NUDGE.to_owned())]);
        assert!(
            h.board_reads.borrow().is_empty(),
            "{:?}",
            h.board_reads.borrow()
        );
        assert_eq!(board_state(&h), None, "no cursor is kept");
        assert_eq!(wake_actions(&h), [WOKEN]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_board_nudge_not_submitted_is_entered_only_until_three_tries_give_up() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        h.w.swallow_enter.set(true);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        wake_run(&h, row());
        // three rounds, each reading the same message for the row
        for _ in 0..3 {
            board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
            let (code, said) = wake_run(&h, row());
            assert_eq!(
                code, 0,
                "a board wake never changes the exit code: {said:?}"
            );
            assert_eq!(reported(&h).wake, None, "nor the WAKE column");
        }
        let keys = h.w.keys();
        // the first round typed the nudge and pressed Enter three times; the later rounds found
        // the copy in the box and pressed Enter only, never retyping
        assert_eq!(
            keys,
            [
                format!("type {}", board_nudge(101, "catgpu")),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned(),
            ]
        );
        assert_eq!(h.w.sent().len(), 1, "the nudge was typed once");
        // the third try is the max: that round says its own failure and the giving up after it,
        // the cursor moves past the batch, and nothing is posted
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.pending.is_none()), (101, true));
        assert_eq!(
            wake_actions(&h),
            [
                "board-cursor-set",
                "board-receipt-none",
                "not-submitted",
                "board-receipt-none",
                "not-submitted",
                "board-receipt-none",
                "not-submitted",
                "board-gave-up:#101",
            ]
        );
        assert!(h.posts.borrow().is_empty());
        // and the next round reads from the new cursor: the message is gone for good
        board_reply(&h, vec![]);
        wake_run(&h, row());
        assert_eq!(
            h.board_reads.borrow().last(),
            Some(&("claude-code".to_owned(), Some(101)))
        );
    }

    /// A state file whose board wake of `bsr` is pending: `first`, `tries` and the nudge `text`
    /// (empty is a file from before the text was kept), the cursor at 100.
    #[cfg(target_os = "linux")]
    fn write_pending(h: &H, first: u64, tries: u32, text: &str) {
        let mut state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        state.boards.get_mut("bsr").unwrap().pending = Some(crate::fleet_wake::PendingBoardWake {
            first,
            tries,
            nudge: text.to_owned(),
        });
        state.save(&h.paths(&Opts::default()).state()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_confirmed_board_wake_is_on_disk_before_the_run_ends() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        stuck_session(&h, "bsr2", "idle", &[]);
        let both = || {
            vec![
                board_cells("bsr", "aib:claude-code:catgpu"),
                board_cells("bsr2", "aib:claude-code:catgpu"),
            ]
        };
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        h.push(both());
        h.run(&Opts::default());
        // the second row's board read happens after the first row's wake: what the state file
        // says then is what a run killed on that row would leave
        let seen = Rc::new(RefCell::new(None));
        let (at, into, calls) = (
            h.paths(&Opts::default()).state(),
            Rc::clone(&seen),
            Cell::new(0),
        );
        *h.on_board_read.borrow_mut() = Some(Box::new(move |_| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                *into.borrow_mut() =
                    Some(StateFile::read(&at).and_then(|s| s.boards.get("bsr").cloned()));
            }
        }));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        board_reply(&h, vec![]);
        h.push(both());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "{said:?}");
        let seen = seen.borrow().clone().expect("the second row was read");
        assert_eq!(
            seen.map(|b| (b.cursor, b.pending)),
            Some((101, None)),
            "the outcome was saved before the next row"
        );
    }

    /// Two idle rows on one board with `bsr` (cursor 100) holding a pending wake of `first`
    /// 101 with `tries` tries; one message for the row waits. The run is made, and what the
    /// state file said of `bsr` as the second row's board was read is returned: what a run
    /// killed on that row would leave. `after` runs once the first round is set up.
    #[cfg(target_os = "linux")]
    fn on_disk_at_the_next_row(
        h: &H,
        tries: u32,
        after: impl FnOnce(&H),
    ) -> Option<crate::fleet_wake::BoardState> {
        stuck_session(h, "bsr", "idle", &[]);
        stuck_session(h, "bsr2", "idle", &[]);
        let both = || {
            vec![
                board_cells("bsr", "aib:claude-code:catgpu"),
                board_cells("bsr2", "aib:claude-code:catgpu"),
            ]
        };
        board_reply(h, vec![board_msg(100, "a@b", "other")]);
        board_reply(h, vec![board_msg(100, "a@b", "other")]);
        h.push(both());
        h.run(&Opts::default());
        write_pending(h, 101, tries, &board_nudge(101, "catgpu"));
        after(h);
        let seen = Rc::new(RefCell::new(None));
        let (at, into, calls) = (
            h.paths(&Opts::default()).state(),
            Rc::clone(&seen),
            Cell::new(0),
        );
        *h.on_board_read.borrow_mut() = Some(Box::new(move |_| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                *into.borrow_mut() =
                    Some(StateFile::read(&at).and_then(|s| s.boards.get("bsr").cloned()));
            }
        }));
        board_reply(h, vec![board_msg(101, "a@b", "catgpu")]);
        board_reply(h, vec![]);
        h.push(both());
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        let seen = seen.borrow().clone();
        seen.expect("the second row was read")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_try_taken_back_before_any_key_is_taken_back_on_disk_too() {
        let h = H::new();
        let b = on_disk_at_the_next_row(&h, 2, |h| {
            // the session becomes held after the try was saved, before the second check
            let (at, set) = (h.paths(&Opts::default()).state(), Cell::new(false));
            *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |w| {
                let saved = StateFile::read(&at)
                    .and_then(|s| s.boards.get("bsr").and_then(|b| b.pending.clone()));
                if !set.get() && saved.is_some_and(|p| p.tries == 3) {
                    set.set(true);
                    w.flag("bsr", |p| p.held = true);
                }
            }));
        });
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        let b = b.expect("the row has a board state");
        assert_eq!(
            (b.cursor, b.pending.map(|p| (p.first, p.tries))),
            (100, Some((101, 2))),
            "the try that no key went with is not on disk"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_state_file_from_before_the_nudge_was_kept_still_reads_and_types_from_first() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        // the file as an older claudecat wrote it: the pending wake has no `nudge`
        let path = h.paths(&Opts::default()).state();
        let mut json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        json["boards"]["bsr"]["pending"] =
            serde_json::from_str(r#"{"first":101,"tries":1}"#).unwrap();
        let literal = serde_json::to_string(&json).unwrap();
        assert!(!literal.contains("nudge"), "{literal}");
        fs::write(&path, &literal).unwrap();
        let read = StateFile::read(&path).expect("a file without `nudge` parses");
        let p = read.boards["bsr"].pending.clone().unwrap();
        assert_eq!((p.first, p.tries, p.nudge.as_str()), (101, 1, ""));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent()[0].1, board_nudge(101, "catgpu"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_batch_given_up_at_entry_is_on_disk_before_the_run_ends() {
        let h = H::new();
        let b = on_disk_at_the_next_row(&h, 3, |_| {}).expect("the row has a board state");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        assert_eq!((b.cursor, b.pending), (101, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_batch_given_up_on_its_third_try_is_on_disk_before_the_run_ends() {
        let h = H::new();
        let b = on_disk_at_the_next_row(&h, 2, |h| h.w.swallow_enter.set(true))
            .expect("the row has a board state");
        assert_eq!((b.cursor, b.pending), (101, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_batch_still_pending_is_on_disk_before_the_run_ends() {
        let h = H::new();
        let b = on_disk_at_the_next_row(&h, 0, |h| h.w.swallow_enter.set(true))
            .expect("the row has a board state");
        assert_eq!(
            (b.cursor, b.pending.map(|p| (p.first, p.tries))),
            (100, Some((101, 1)))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pending_batch_whose_try_is_taken_back_is_on_disk_before_the_run_ends() {
        let h = H::new();
        // a draft in the box: no key goes, so the try saved before the keys is taken back
        let b = on_disk_at_the_next_row(&h, 1, |h| {
            *h.w.input.borrow_mut() = vec!["A-DRAFT".to_owned()];
        })
        .expect("the row has a board state");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        assert_eq!(
            (b.cursor, b.pending.map(|p| (p.first, p.tries))),
            (100, Some((101, 1)))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pending_batch_at_the_max_is_given_up_with_no_key() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        write_pending(&h, 101, 3, &board_nudge(101, "catgpu"));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(
            wake_actions(&h),
            [
                "board-cursor-set",
                "board-receipt-none",
                "board-gave-up:#101"
            ]
        );
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.pending), (101, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_pending_text_stays_when_the_rows_to_changes() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        h.w.swallow_enter.set(true);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(
            h.w.sent(),
            [(
                h.w.panes.borrow()[0].pane_id.clone(),
                board_nudge(101, "catgpu")
            )]
        );
        let keys_before = h.w.keys().len();
        // `to` becomes NUC on the same board and a message for NUC arrives: the stored text is
        // what is in the box, so it gets the Enter only, never a retype
        h.w.swallow_enter.set(false);
        board_reply(&h, vec![board_msg(102, "a@b", "NUC")]);
        let (code, said) = wake_run(&h, board_cells("bsr", "aib:claude-code:NUC"));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.keys()[keys_before..], ["Enter".to_owned()]);
        assert_eq!(h.w.sent().len(), 1, "no retype");
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#101");
        // a pending state from before the text was kept builds it from `first`
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        write_pending(&h, 101, 1, "");
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(h.w.sent()[0].1, board_nudge(101, "catgpu"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_draft_in_the_box_is_no_try_and_the_batch_waits() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        *h.w.input.borrow_mut() = vec!["SECRET-DRAFT-OF-A-PERSON".to_owned()];
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(
            wake_actions(&h),
            [
                "board-cursor-set",
                "board-receipt-none",
                "skip:input-has-draft"
            ]
        );
        // no try is counted and the cursor stays: the batch waits for the box to be free
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.pending.as_ref().map(|p| (p.first, p.tries))),
            (100, Some((101, 0)))
        );
        // the draft is in no file of ensure, and not in what it said
        let paths = h.paths(&Opts::default());
        for file in [paths.log(), paths.state()] {
            let text = fs::read_to_string(&file).unwrap_or_default();
            assert!(!text.contains("SECRET-DRAFT"), "{file:?}");
        }
        assert!(said.iter().all(|l| !l.contains("SECRET-DRAFT")), "{said:?}");
        // the box free again: the batch is woken, from its own first id
        h.w.input.borrow_mut().clear();
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(h.w.sent()[0].1, board_nudge(101, "catgpu"));
        assert_eq!(board_state(&h).unwrap().cursor, 101);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_changed_to_ends_the_pending_batch_and_the_next_counts_from_zero() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        h.w.swallow_enter.set(true);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        // one try for a message to catgpu, not submitted
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(
            board_state(&h).unwrap().pending,
            Some(crate::fleet_wake::PendingBoardWake {
                first: 101,
                tries: 1,
                nudge: board_nudge(101, "catgpu"),
            })
        );
        // the row's wake_on changes its to on the same board: the message is no longer for the
        // row, the cursor moves past it and the pending batch is over
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, board_cells("bsr", "aib:claude-code:NUC"));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "no new keys for another name");
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.board.as_str(), b.cursor, b.pending.is_none()),
            ("claude-code", 101, true)
        );
        // a message for the new to starts its own batch: one try, not two
        h.w.swallow_enter.set(false);
        h.w.input.borrow_mut().clear();
        board_reply(&h, vec![board_msg(102, "a@b", "NUC")]);
        wake_run(&h, board_cells("bsr", "aib:claude-code:NUC"));
        assert_eq!(h.w.sent().len(), 2);
        assert_eq!(h.w.sent()[1].1, board_nudge(102, "NUC"));
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#102");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_board_read_that_fails_is_logged_and_changes_nothing() {
        let h = H::new();
        idle_on_board(&h);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        wake_run(&h, row());
        h.board_replies
            .borrow_mut()
            .push_back(Err("llm4cc exited 4".to_owned()));
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert_eq!(
            wake_actions(&h),
            ["board-cursor-set", "board-read-failed: llm4cc exited 4"]
        );
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        assert!(h.posts.borrow().is_empty());
        // the first sight failing is the same: nothing is set, nothing woken
        let h = H::new();
        idle_on_board(&h);
        h.board_replies
            .borrow_mut()
            .push_back(Err("llm4cc cannot be run: not found".to_owned()));
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty(), "{said:?}");
        assert_eq!(
            wake_actions(&h),
            ["board-read-failed: llm4cc cannot be run: not found"]
        );
        assert_eq!(board_state(&h), None);
    }

    /// The row of the board tests, its `updated_at` as a `sessions set` would have changed it.
    #[cfg(target_os = "linux")]
    fn board_row_at(session: &str, wake_on: &str, updated_at: &str) -> Vec<Value> {
        with(board_cells(session, wake_on), 9, text(updated_at))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_set_does_not_reset_the_cursor_and_a_cursor_with_no_row_wake_on_is_dropped() {
        let h = H::new();
        idle_on_board(&h);
        let wake_on = "aib:claude-code:catgpu";
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, board_row_at("bsr", wake_on, "2026-11-29T00:00:00Z"));
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        // `sessions set` (a new nudge, say) changes the row's updated_at and with it the key of
        // its state: the cursor is still 100, and 101-105 are not history
        board_reply(
            &h,
            vec![
                board_msg(101, "a@b", "catgpu"),
                board_msg(102, "a@b", "other"),
                board_msg(103, "a@b", "catgpu"),
                board_msg(104, "a@b", "other"),
                board_msg(105, "a@b", "other"),
            ],
        );
        let (code, said) = wake_run(&h, board_row_at("bsr", wake_on, "2026-12-01T00:00:00Z"));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.board_reads.borrow().as_slice(),
            [
                ("claude-code".to_owned(), None),
                ("claude-code".to_owned(), Some(100)),
            ]
        );
        assert_eq!(h.w.sent().len(), 1, "{said:?}");
        assert_eq!(h.w.sent()[0].1, board_nudge(101, "catgpu"));
        assert_eq!(board_state(&h).unwrap().cursor, 105);
        // the wake_on removed: no cursor stays behind
        wake_run(
            &h,
            board_row_at("bsr", wake_on, "2026-12-02T00:00:00Z")[..12].to_vec(),
        );
        assert_eq!(
            board_state(&h),
            None,
            "a row without wake_on keeps no cursor"
        );
        // set again: a first sight, as for a new row
        board_reply(&h, vec![board_msg(200, "a@b", "catgpu")]);
        wake_run(&h, board_row_at("bsr", wake_on, "2026-12-03T00:00:00Z"));
        assert_eq!(
            h.board_reads.borrow().last(),
            Some(&("claude-code".to_owned(), None))
        );
        assert_eq!(board_state(&h).unwrap().cursor, 200);
        // the row gone from the host's rows: no cursor stays behind either
        wake_run(&h, cells("other-session", "~/other-session"));
        assert_eq!(board_state(&h), None, "a row that is gone keeps no cursor");
        assert!(StateFile::read(&h.paths(&Opts::default()).state())
            .unwrap()
            .boards
            .is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_nudge_of_a_pending_batch_is_made_of_its_own_first_id() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        h.w.swallow_enter.set(true);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        wake_run(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        let pending = board_state(&h).unwrap().pending;
        assert_eq!(
            pending,
            Some(crate::fleet_wake::PendingBoardWake {
                first: 101,
                tries: 1,
                nudge: board_nudge(101, "catgpu"),
            })
        );
        let keys_before = h.w.keys().len();
        // the board now returns only 102 for the row (101 is gone from it): the batch is still
        // 101's, its copy is in the box, and it gets the Enter alone, never a retype
        h.w.swallow_enter.set(false);
        board_reply(&h, vec![board_msg(102, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.keys()[keys_before..], ["Enter".to_owned()]);
        assert_eq!(h.w.sent().len(), 1, "no retype");
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.pending), (102, None));
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#101");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_try_is_on_disk_before_the_keys_and_a_file_that_cannot_be_written_means_no_keys() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        // what the state file says at the moment of the first key
        let seen = Rc::new(RefCell::new(None));
        let (at, into) = (h.paths(&Opts::default()).state(), Rc::clone(&seen));
        after_press(&h, 0, move |_| {
            *into.borrow_mut() =
                Some(StateFile::read(&at).and_then(|s| s.boards.get("bsr").cloned()));
        });
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            seen.borrow().clone(),
            Some(Some(crate::fleet_wake::BoardState {
                board: "claude-code".to_owned(),
                cursor: 100,
                pending: Some(crate::fleet_wake::PendingBoardWake {
                    first: 101,
                    tries: 1,
                    nudge: board_nudge(101, "catgpu"),
                }),
                told: None,
                notify_at: None,
                first_sight: Some(100),
            })),
            "the try was saved before the first key"
        );
        assert_eq!(board_state(&h).unwrap().cursor, 101);
        // a state file that cannot be written: no keys, the stuck wake's reason, no try
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        let dir = h
            .paths(&Opts::default())
            .state()
            .parent()
            .unwrap()
            .to_owned();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (_, said) = wake_run(&h, row());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("; board: skip:state-unwritable")),
            "{said:?}"
        );
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.pending), (100, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_machine_is_read_again_after_the_board_read_and_a_change_waits_with_no_try() {
        let h = H::new();
        let (_, claude, _) = stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        // the claude goes to work while the board is read: not typed into, the batch waits
        let home = h.home();
        *h.on_board_read.borrow_mut() = Some(Box::new(move |_| set_status(&home, claude, "busy")));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.pending),
            (100, None),
            "no try, the cursor stays"
        );
        assert_eq!(
            wake_actions(&h).last().unwrap(),
            "skip:changed-since-board-read"
        );
        // the session is held while the board is read: the same
        set_status(&h.home(), claude, "idle");
        *h.on_board_read.borrow_mut() = Some(Box::new(|w| w.flag("bsr", |p| p.held = true)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty(), "{said:?}");
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.pending),
            (100, None),
            "a held session is no try"
        );
        assert_eq!(wake_actions(&h).last().unwrap(), "skip:held");
        // nothing in the way: woken for the same message
        *h.on_board_read.borrow_mut() = None;
        h.w.flag("bsr", |p| p.held = false);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(board_state(&h).unwrap().cursor, 101);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_truncated_read_moves_the_cursor_to_the_highest_id_and_the_rest_is_read_next_round() {
        // `--since` gives the OLDEST messages after the id and `truncated` says newer ones may
        // exist: the highest id read is where the next round starts
        let h = H::new();
        idle_on_board(&h);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_reply(
            &h,
            vec![
                board_msg(101, "a@b", "other"),
                board_msg(102, "a@b", "other"),
                board_msg(103, "a@b", "other"),
            ],
        );
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 103);
        assert!(h.w.sent().is_empty());
        // the next round reads from 103 and finds the rest, a message for the row among it
        board_reply(
            &h,
            vec![
                board_msg(104, "a@b", "other"),
                board_msg(105, "a@b", "catgpu"),
            ],
        );
        wake_run(&h, row());
        assert_eq!(
            h.board_reads.borrow().last(),
            Some(&("claude-code".to_owned(), Some(103)))
        );
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(h.w.sent()[0].1, board_nudge(105, "catgpu"));
        assert_eq!(board_state(&h).unwrap().cursor, 105);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_author_of_a_message_is_in_no_file_and_no_line_ensure_wrote() {
        let h = H::new();
        idle_on_board(&h);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "SECRET-AUTHOR-0@host", "other")]);
        wake_run(&h, row());
        board_reply(
            &h,
            vec![
                board_msg(101, "SECRET-AUTHOR-1@host", "catgpu"),
                board_msg(102, "SECRET-AUTHOR-2@host", "other"),
            ],
        );
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1);
        let paths = h.paths(&Opts::default());
        for file in [paths.log(), paths.state()] {
            let text = fs::read_to_string(&file).unwrap_or_default();
            assert!(!text.contains("SECRET-AUTHOR"), "{file:?}: {text}");
        }
        assert!(
            said.iter().all(|l| !l.contains("SECRET-AUTHOR")),
            "{said:?}"
        );
        assert!(h.posts.borrow().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dialog_a_disabled_row_and_a_dry_run_read_no_board_and_move_no_cursor() {
        // a dialog row: the stuck path's, no board read
        let h = H::new();
        stuck_session(&h, "bsr", "waiting", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, board_cells("bsr", "aib:claude-code:catgpu"));
        assert_eq!(code, 0, "{said:?}");
        assert!(h.board_reads.borrow().is_empty());
        assert_eq!(board_state(&h), None);
        assert!(h.w.keys().is_empty());
        // an enabled row sets its cursor; then neither a disabled row nor a dry run reads
        let h = H::new();
        idle_on_board(&h);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        assert_eq!(h.board_reads.borrow().len(), 1);
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let off = with(row(), 8, json!({"type": "integer", "value": "0"}));
        wake_run(&h, off.clone());
        h.push(vec![off]);
        h.run(&Opts {
            include_disabled: true,
            ..Opts::default()
        });
        h.w.server.set(true);
        h.push(vec![row()]);
        h.run(&Opts {
            dry_run: true,
            ..Opts::default()
        });
        assert_eq!(h.board_reads.borrow().len(), 1, "no read");
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.pending),
            (100, None),
            "the cursor did not move"
        );
        // enabled again: the message that waited is woken for
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(board_state(&h).unwrap().cursor, 101);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn already_read_messages_are_not_woken_and_partly_read_names_the_lowest_unread() {
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        assert!(
            h.board_receipt_calls.borrow().is_empty(),
            "the first sight asks no receipt"
        );
        // the claude has read to 102 itself: 101 and 102 are never woken for, and the
        // cursor still moves past everything read
        board_receipt(&h, Ok(Some(102)));
        board_reply(
            &h,
            vec![
                board_msg(101, "a@b", "catgpu"),
                board_msg(102, "a@b", "catgpu"),
                board_msg(103, "a@b", "other"),
            ],
        );
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.sent().is_empty(), "{said:?}");
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (103, None));
        assert_eq!(
            h.board_receipt_calls.borrow().as_slice(),
            [("claude-code".to_owned(), "bsr".to_owned())]
        );
        // the receipt (102) is at or above the cursor (100): not behind, and no further
        // read is made to tell — the only reads are the sight's and this round's
        assert_eq!(
            h.board_reads.borrow().as_slice(),
            [
                ("claude-code".to_owned(), None),
                ("claude-code".to_owned(), Some(100)),
            ]
        );
        // partly read: 104 read, 105 not — the nudge names the lowest unread, 105, and a
        // confirmed receipt nudge keeps the cursor where it was and sets `told`
        let at = h.now.get();
        board_receipt(&h, Ok(Some(104)));
        board_reply(
            &h,
            vec![
                board_msg(104, "a@b", "catgpu"),
                board_msg(105, "a@b", "catgpu"),
            ],
        );
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent(),
            [(pane_id, board_nudge_receipt(105, "catgpu", 104))]
        );
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.pending, b.told),
            (
                103,
                None,
                Some(crate::fleet_wake::ToldBoardWake {
                    highest: 105,
                    at,
                    reminders: 0,
                })
            )
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_confirmed_nudge_not_read_is_reminded_twice_then_given_up_on() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        // t0: nudged for 101, confirmed; the cursor stays at 100 and `told` is set
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        let told = board_state(&h).unwrap().told.expect("a told is kept");
        assert_eq!((told.highest, told.reminders), (101, 0));
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        // still unread, but not yet 30 minutes: no reminder, nothing moves
        for (wait, sent) in [(10, 1), (19, 1)] {
            minutes(&h, wait);
            board_receipt(&h, Ok(Some(100)));
            board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
            wake_run(&h, row());
            assert_eq!(h.w.sent().len(), sent, "after {wait} more minutes");
            assert_eq!(board_state(&h).unwrap().told, Some(told.clone()));
        }
        // at 30 minutes: the first reminder, of the same lowest unread id
        minutes(&h, 1);
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 2);
        assert_eq!(h.w.sent()[1].1, board_nudge_receipt(101, "catgpu", 100));
        let told = board_state(&h).unwrap().told.expect("a told is kept");
        assert_eq!((told.highest, told.reminders), (101, 1));
        assert_eq!(told.at, h.now.get(), "reminded at this round");
        // 29 minutes later: nothing; at 30: the second and last reminder
        minutes(&h, 29);
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 2);
        minutes(&h, 1);
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 3, "the second reminder");
        let told = board_state(&h).unwrap().told.expect("a told is kept");
        assert_eq!(told.reminders, 2);
        // 30 minutes more, still unread: given up on — `board-unread`, the cursor past
        // `told`, nothing posted, no more keys ever for 101
        minutes(&h, 30);
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 3);
        assert_eq!(wake_actions(&h).last().unwrap(), "board-unread:#101");
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.pending, b.told), (101, None, None));
        assert!(h.posts.borrow().is_empty());
        // the next round reads from past 101
        board_receipt(&h, Ok(Some(101)));
        board_reply(&h, vec![board_msg(102, "a@b", "other")]);
        wake_run(&h, row());
        assert_eq!(
            h.board_reads.borrow().last(),
            Some(&("claude-code".to_owned(), Some(101)))
        );
        assert_eq!(board_state(&h).unwrap().cursor, 102);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nudged_and_then_read_needs_no_reminder() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        // past the reminder interval, but the receipt has reached 101: read, dealt with
        minutes(&h, 40);
        board_receipt(&h, Ok(Some(101)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "no reminder for what was read");
        assert!(!wake_actions(&h)
            .iter()
            .any(|a| a.starts_with("board-unread")));
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (101, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_newer_unread_message_is_nudged_now_naming_the_lowest_unread() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        // five minutes later — well before any reminder — 102 arrived, both still unread:
        // a new nudge now, naming the lowest unread id, and `told` starts over at 102
        minutes(&h, 5);
        board_receipt(&h, Ok(Some(100)));
        board_reply(
            &h,
            vec![
                board_msg(101, "a@b", "catgpu"),
                board_msg(102, "a@b", "catgpu"),
            ],
        );
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 2);
        assert_eq!(h.w.sent()[1].1, board_nudge_receipt(101, "catgpu", 100));
        let told = board_state(&h).unwrap().told.expect("a told is kept");
        assert_eq!((told.highest, told.reminders), (102, 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn no_receipt_and_a_failed_receipt_go_by_the_cursor_with_one_line_each() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        // no receipt told: today's behaviour — nudged, the cursor moves past, no `told`
        board_receipt(&h, Ok(None));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1);
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (101, None));
        assert_eq!(
            wake_actions(&h),
            ["board-cursor-set", "board-receipt-none", "board-woken:#101"]
        );
        // asking failed: the same, with its reason, and still exactly one line
        board_receipt(&h, Err("llm4cc exited 4".to_owned()));
        board_reply(&h, vec![board_msg(102, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 2);
        assert_eq!(h.w.sent()[1].1, board_nudge(102, "catgpu"));
        assert_eq!(board_state(&h).unwrap().cursor, 102);
        let actions = wake_actions(&h);
        assert_eq!(
            actions
                .iter()
                .filter(|a| a.starts_with("board-receipt"))
                .count(),
            2,
            "one line per such round: {actions:?}"
        );
        assert_eq!(actions[3], "board-receipt-failed: llm4cc exited 4");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_receipt_lost_after_told_counts_what_is_below_told_as_dealt_with() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert!(board_state(&h).unwrap().told.is_some());
        // the receipt is lost: 101 (at `told`) is not nudged for again; 102 is, as today —
        // confirmed under the cursor alone, so the cursor moves past and `told` is gone
        board_receipt(&h, Err("llm4cc exited 4".to_owned()));
        board_reply(
            &h,
            vec![
                board_msg(101, "a@b", "catgpu"),
                board_msg(102, "a@b", "catgpu"),
            ],
        );
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 2);
        assert_eq!(
            h.w.sent()[1].1,
            board_nudge(102, "catgpu"),
            "nothing nudged twice for 101"
        );
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (102, None));
        assert!(wake_actions(&h)
            .iter()
            .any(|a| a == "board-receipt-failed: llm4cc exited 4"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cursor_from_before_receipts_is_the_baseline_and_older_unread_is_history() {
        // a state file as today's build wrote it (cursor only, no `told` in it) for a board
        // whose reader still stands 35 messages behind the cursor: those 35 are history,
        // read from the cursor they are never even seen, let alone woken for
        let h = H::new();
        idle_on_board(&h);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(135, "a@b", "catgpu")]);
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 135);
        let path = h.paths(&Opts::default()).state();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("told"),
            "the old shape carries no told: {text}"
        );
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(136, "a@b", "other")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.sent().is_empty(), "{said:?}");
        assert_eq!(
            h.board_reads.borrow().last(),
            Some(&("claude-code".to_owned(), Some(135))),
            "read from the cursor, not from the receipt"
        );
        // the read brought nothing for the row, so the receipt was not even asked
        assert!(
            h.board_receipt_calls.borrow().is_empty(),
            "a quiet round asks nothing"
        );
        assert_eq!(
            h.board_receipts.borrow().len(),
            1,
            "the scripted receipt was not consumed"
        );
        assert_eq!(board_state(&h).unwrap().cursor, 136);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_reader_is_the_first_name_of_the_rows_aib_name_not_the_wake_on_name() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        // the wake-on names the alias `mgpu`; the row's AIB_NAME is `bsr,fin,mgpu,NUC`, and
        // the receipt belongs to its first name alone
        let mut row = board_cells("bsr", "aib:claude-code:mgpu");
        row.push(text("fin"));
        row.push(text("[\"mgpu\",\"NUC\"]"));
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row.clone());
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "mgpu")]);
        let (code, said) = wake_run(&h, row);
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.board_receipt_calls.borrow().as_slice(),
            [("claude-code".to_owned(), "bsr".to_owned())]
        );
        assert_eq!(h.w.sent().len(), 1);
        // the command names every name of the row (`mgpu` is already among the AIB_NAME
        // names, so it is not repeated), under the reader `bsr`
        assert_eq!(
            h.w.sent()[0].1,
            board_nudge_receipt_names(101, "mgpu", 100, "bsr", "bsr,fin,mgpu,NUC")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_without_an_aib_name_asks_no_receipt_and_wakes_as_today() {
        let h = H::new();
        h.aib_env_allow.set(true);
        stuck_session(&h, "bsr", "idle", &[]);
        // the row's own AIB_NAME has no first name: no reader, no receipt, the cursor alone
        let row = || {
            with(
                board_cells("bsr", "aib:claude-code:catgpu"),
                10,
                text("{\"AIB_NAME\":\",,\"}"),
            )
        };
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_receipt(&h, Ok(Some(0)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1, "woken as today: {said:?}");
        assert!(h.board_receipt_calls.borrow().is_empty(), "never asked");
        assert_eq!(
            h.board_receipts.borrow().len(),
            1,
            "the scripted receipt was not consumed"
        );
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (101, None));
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-none"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_crash_between_the_saved_try_and_the_keys_keeps_the_try_and_tells_no_told() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        h.push(vec![row()]);
        let (code, _) = h.run(&Opts {
            crash: true,
            ..Opts::default()
        });
        assert_eq!(code, CRASHED);
        assert!(h.w.keys().is_empty() && h.w.sent().is_empty());
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.pending.map(|p| (p.first, p.tries)), b.told),
            (100, Some((101, 1)), None),
            "the try saved before the keys is on disk; nothing was confirmed"
        );
        // the next round retries the pending batch and, confirmed, sets `told`
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 1);
        let b = board_state(&h).unwrap();
        assert_eq!(b.pending, None);
        assert_eq!(b.told.map(|t| (t.highest, t.reminders)), Some((101, 0)));
    }

    #[test]
    fn a_file_with_told_reads_as_the_old_shape_and_one_without_reads_with_none() {
        use serde::Deserialize;
        // the old build's board state: board, cursor, pending — and nothing else
        #[derive(Deserialize)]
        struct OldBoardState {
            board: String,
            cursor: u64,
            pending: Option<crate::fleet_wake::PendingBoardWake>,
        }
        let mut state = StateFile::default();
        state.boards.insert(
            "bsr".into(),
            crate::fleet_wake::BoardState {
                board: "claude-code".into(),
                cursor: 101,
                pending: None,
                told: Some(crate::fleet_wake::ToldBoardWake {
                    highest: 101,
                    at: 42,
                    reminders: 1,
                }),
                notify_at: None,
                first_sight: None,
            },
        );
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"told\""), "{json}");
        // this build's file read through the old shape: the extra field is simply not there
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let old: OldBoardState = serde_json::from_value(value["boards"]["bsr"].clone()).unwrap();
        assert_eq!(
            (old.board.as_str(), old.cursor, old.pending),
            ("claude-code", 101, None)
        );
        // and the old shape read by this build: `told` none, the cursor the baseline
        let old_json =
            r#"{"boot":"b","rows":{},"boards":{"bsr":{"board":"claude-code","cursor":101}}}"#;
        let read: StateFile = serde_json::from_str(old_json).unwrap();
        let b = &read.boards["bsr"];
        assert_eq!(
            (b.cursor, b.pending.is_none(), b.told.is_none()),
            (101, true, true)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_running_the_nudges_command_is_clean_next_round_with_others_and_more_than_200_between(
    ) {
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 100);
        // 250 messages to others stand between the receipt (100) and the one for the row
        for id in 101..=350 {
            server_add(&h, id, "a@b", "other");
        }
        server_add(&h, 351, "a@b", "catgpu");
        // the first round reads the oldest 200 after the cursor — none for the row: quiet,
        // the cursor moves, and no receipt is asked
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 300);
        assert!(
            h.board_receipt_calls.borrow().is_empty(),
            "a quiet round asks nothing"
        );
        assert!(h.w.sent().is_empty());
        // the next read reaches 351: nudged by its receipt, naming 351 and `--since 100`
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent(),
            [(pane_id, board_nudge_receipt(351, "catgpu", 100))]
        );
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.told.map(|t| t.highest)),
            (300, Some(351)),
            "the cursor stays so the message stays readable from it"
        );
        // the claude does what the nudge says: `aib read --since 100 --reader bsr
        // --to bsr,catgpu`, following the hint, reads contiguously from its receipt,
        // over the more than 200 messages to others
        claude_runs_nudge_command(&h);
        assert_eq!(server_receipt(&h), 351);
        // clean next round: nothing unread, no second nudge, `told` cleared, cursor past
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent().len(),
            1,
            "no reminder for what was read: {said:?}"
        );
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.pending, b.told), (351, None, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reading_since_first_minus_one_leaves_the_receipt_standing_still() {
        // why the nudge carries `--since <receipt>` and not `--since <first-1>`: the latter
        // skips the messages to others between the receipt and `first`, the receipt does
        // not move, and the claude is never clean again
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        server_add(&h, 101, "a@b", "other");
        server_add(&h, 102, "a@b", "other");
        server_add(&h, 103, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(h.w.sent()[0].1, board_nudge_receipt(103, "catgpu", 100));
        assert_eq!(board_state(&h).unwrap().told.map(|t| t.highest), Some(103));
        // instead of the nudge's command the claude reads from `first - 1`
        claude_reads_since(&h, 102);
        assert_eq!(
            server_receipt(&h),
            100,
            "skipped over 101 and 102: the receipt stands"
        );
        // next round: still unread, still told — not clean, and no reminder is due yet
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told.map(|t| t.highest)), (100, Some(103)));
        // running the nudge's own command does move it, and the next round is clean
        claude_runs_nudge_command(&h);
        assert_eq!(server_receipt(&h), 103);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (103, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reader_behind_the_cursor_is_woken_as_today_with_no_reminder_until_it_catches_up() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        // the reader stands at 100; 150 for the row is unread history at or below the
        // cursor the first sight sets (200)
        server_board(
            &h,
            100,
            vec![
                board_msg(100, "a@b", "other"),
                board_msg(150, "a@b", "catgpu"),
                board_msg(200, "a@b", "other"),
            ],
        );
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 200);
        server_add(&h, 201, "a@b", "catgpu");
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        // as today: the plain text (no command sending it to history), no `told`, and one
        // `board-receipt-behind` line
        assert_eq!(h.w.sent()[0].1, board_nudge(201, "catgpu"));
        assert!(!h.w.sent()[0].1.contains("aib read"), "{}", h.w.sent()[0].1);
        assert_eq!(
            wake_actions(&h),
            [
                "board-cursor-set",
                "board-receipt-behind",
                "board-woken:#201"
            ]
        );
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (201, None));
        // no reminder ever: past the reminder interval a quiet round asks nothing either
        minutes(&h, 31);
        server_add(&h, 202, "a@b", "other");
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1, "no reminder behind the cursor");
        assert_eq!(
            h.board_receipt_calls.borrow().len(),
            1,
            "the quiet round asked nothing"
        );
        assert!(!wake_actions(&h)
            .iter()
            .any(|a| a.starts_with("board-unread")));
        // caught up by itself: the receipt mode — and its command — is back
        server_catch_up(&h, 202);
        server_add(&h, 203, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 2);
        assert_eq!(h.w.sent()[1].1, board_nudge_receipt(203, "catgpu", 202));
        assert_eq!(board_state(&h).unwrap().told.map(|t| t.highest), Some(203));
        assert_eq!(
            wake_actions(&h)
                .iter()
                .filter(|a| *a == "board-receipt-behind")
                .count(),
            1
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn history_for_the_readers_own_name_is_behind_where_the_row_is_woken_by_an_alias() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        // woken by `catgpu`, read as `bsr`: the command's `--to` names `bsr` too, so the
        // old message for `bsr` is history it is behind on
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        server_board(
            &h,
            100,
            vec![board_msg(150, "a@b", "bsr"), board_msg(200, "a@b", "other")],
        );
        wake_run(&h, row());
        server_add(&h, 201, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(h.w.sent()[0].1, board_nudge(201, "catgpu"));
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-behind"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claudecats_own_unread_posts_are_not_behind() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        // claudecat's own post to the row stands unread below the cursor: the row's own
        // notices are never history it is behind on
        server_board(
            &h,
            100,
            vec![
                board_msg(100, "a@b", "other"),
                board_msg(150, "claudecat@gpu", "catgpu"),
                board_msg(200, "a@b", "other"),
            ],
        );
        wake_run(&h, row());
        server_add(&h, 201, "a@b", "catgpu");
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent()[0].1, board_nudge_receipt(201, "catgpu", 100));
        assert!(!wake_actions(&h).iter().any(|a| a == "board-receipt-behind"));
        assert_eq!(board_state(&h).unwrap().told.map(|t| t.highest), Some(201));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn after_board_unread_a_new_message_is_as_today_until_the_reader_catches_up() {
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        server_add(&h, 101, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(h.w.sent()[0].1, board_nudge_receipt(101, "catgpu", 100));
        for _ in 0..2 {
            minutes(&h, 30);
            wake_run(&h, row());
        }
        assert_eq!(h.w.sent().len(), 3, "the nudge and its two reminders");
        minutes(&h, 30);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 3, "given up on: no more keys for 101");
        assert_eq!(wake_actions(&h).last().unwrap(), "board-unread:#101");
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (101, None));
        // a new message: the given-up 101 is still unread at the cursor, so the reader is
        // behind — today's text, no command, no `told`
        server_add(&h, 102, "a@b", "catgpu");
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 4);
        assert_eq!(h.w.sent()[3].1, board_nudge(102, "catgpu"));
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (102, None));
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-behind"));
        // caught up by itself, the next message is judged by the receipt again
        server_catch_up(&h, 102);
        server_add(&h, 103, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(h.w.sent()[4].1, board_nudge_receipt(103, "catgpu", 102));
        assert_eq!(board_state(&h).unwrap().told.map(|t| t.highest), Some(103));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_in_the_box_is_ours_with_either_nudge_text() {
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        // Each case puts the OTHER text in the box — not the pending batch's stored one,
        // which is what this round types — so recognizing it needs `also_own`: without it
        // the copy reads as a person's draft and nothing is typed.
        //
        // The receipt text in the box (typed under a receipt), the stored text the plain
        // one, now judged by a receipt: the copy is ours, cleared, and the stored plain
        // text typed in its place
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        write_pending(&h, 101, 1, &board_nudge(101, "catgpu"));
        *h.w.input.borrow_mut() = vec![board_nudge_receipt(101, "catgpu", 100)];
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent(),
            [(pane_id, board_nudge(101, "catgpu"))],
            "the stored text typed after clearing ours: {said:?}"
        );
        assert_eq!(h.w.keys()[0], "C-u", "our other copy cleared: {said:?}");
        assert!(!wake_actions(&h).iter().any(|a| a == "skip:input-has-draft"));
        assert_eq!(board_state(&h).unwrap().told.map(|t| t.highest), Some(101));
        // The plain text in the box, the stored text the receipt one, now under the
        // cursor alone: the same — cleared, the stored receipt text typed, and the
        // cursor moves past as today
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        write_pending(&h, 101, 1, &board_nudge_receipt(101, "catgpu", 100));
        *h.w.input.borrow_mut() = vec![board_nudge(101, "catgpu")];
        board_receipt(&h, Ok(None));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent(),
            [(pane_id, board_nudge_receipt(101, "catgpu", 100))],
            "the stored text typed after clearing ours: {said:?}"
        );
        assert_eq!(h.w.keys()[0], "C-u", "our other copy cleared: {said:?}");
        assert!(!wake_actions(&h).iter().any(|a| a == "skip:input-has-draft"));
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (101, None));
        assert_eq!(wake_actions(&h).last().unwrap(), "board-woken:#101");
        // a file from before the text was kept (none stored) whose box holds the plain
        // text, now judged by a receipt: the copy is ours too — cleared, and this round's
        // text typed in its place, never left as a draft
        let h = H::new();
        let (_, _, pane_id) = stuck_session(&h, "bsr", "idle", &[]);
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        write_pending(&h, 101, 1, "");
        *h.w.input.borrow_mut() = vec![board_nudge(101, "catgpu")];
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent(),
            [(pane_id, board_nudge_receipt(101, "catgpu", 100))],
            "{said:?}"
        );
        assert_eq!(
            h.w.keys()[0],
            "C-u",
            "our other copy cleared, not a draft: {said:?}"
        );
        assert!(!wake_actions(&h).iter().any(|a| a == "skip:input-has-draft"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_alias_outside_aib_name_goes_by_the_cursor_alone_though_the_receipt_has_passed_it() {
        // `catgpu` is in the row's wake-on `to` but not in its `AIB_NAME` (`bsr`): no
        // receipt mode for this row — another read of that claude (`aib wait --to-me`,
        // its own `aib read --to-me`) moves the `bsr` receipt without having shown the
        // alias's mail, so judging by it could lose the wake. The row goes by the cursor
        // alone, the plain text, and `pending` is never asked — even though the receipt
        // has already passed the message (here the claude read the board itself, to 102,
        // which shows it nothing for `catgpu`).
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        server_add(&h, 101, "a@b", "other");
        server_add(&h, 102, "a@b", "catgpu");
        server_catch_up(&h, 102);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.w.sent()[0].1,
            board_nudge(102, "catgpu"),
            "woken by the cursor alone, the plain text"
        );
        assert!(
            h.board_receipt_calls.borrow().is_empty(),
            "no pending is asked: {:?}",
            h.board_receipt_calls.borrow()
        );
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-none"));
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (102, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn history_for_a_second_aib_name_is_behind() {
        // the row's `to` is `catgpu`, in its `AIB_NAME` (`bsr,fin,catgpu`: `fin` its
        // group, `catgpu` an alias) so the row is judged by a receipt; `fin` is only a
        // second name of that `AIB_NAME`: unread history for `fin` below the cursor
        // still makes it behind, for the nudge's `--to` would show it
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let mut cells = board_cells("bsr", "aib:claude-code:catgpu");
        cells.push(text("fin"));
        cells.push(text("[\"catgpu\"]"));
        let row = || cells.clone();
        server_board(
            &h,
            100,
            vec![board_msg(150, "a@b", "fin"), board_msg(200, "a@b", "other")],
        );
        wake_run(&h, row());
        server_add(&h, 201, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(h.w.sent()[0].1, board_nudge(201, "catgpu"));
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-behind"));
        assert_eq!(board_state(&h).unwrap().told, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn after_board_unread_of_a_second_name_the_next_round_is_behind() {
        // `fin` is the second name of the row's `AIB_NAME` and its wake-on `to`: a batch
        // for it given up on (`board-unread`) leaves it unread at the new cursor, so the
        // next round is behind — plain text, no `told` — until it catches up by itself
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let mut cells = board_cells("bsr", "aib:claude-code:fin");
        cells.push(text("fin"));
        let row = || cells.clone();
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        server_add(&h, 101, "a@b", "fin");
        wake_run(&h, row());
        assert_eq!(
            h.w.sent()[0].1,
            board_nudge_receipt_names(101, "fin", 100, "bsr", "bsr,fin")
        );
        for _ in 0..2 {
            minutes(&h, 30);
            wake_run(&h, row());
        }
        minutes(&h, 30);
        wake_run(&h, row());
        assert_eq!(wake_actions(&h).last().unwrap(), "board-unread:#101");
        assert_eq!(board_state(&h).unwrap().cursor, 101);
        server_add(&h, 102, "a@b", "fin");
        wake_run(&h, row());
        assert_eq!(h.w.sent().last().unwrap().1, board_nudge(102, "fin"));
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-behind"));
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (102, None));
        server_catch_up(&h, 102);
        server_add(&h, 103, "a@b", "fin");
        wake_run(&h, row());
        assert_eq!(
            h.w.sent().last().unwrap().1,
            board_nudge_receipt_names(103, "fin", 102, "bsr", "bsr,fin")
        );
        assert_eq!(board_state(&h).unwrap().told.map(|t| t.highest), Some(103));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn not_following_the_hint_is_reminded_never_lost_and_never_endless() {
        // more than 200 messages between the receipt (100) and the one for the row (351):
        // the nudge's command reads one page, and a claude that does not follow the
        // further-page hint stops at that page's end (300) — reminded later, the batch
        // never lost, and given up on after its reminders rather than nudged for ever
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        server_board(&h, 100, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        for id in 101..=350 {
            server_add(&h, id, "a@b", "other");
        }
        server_add(&h, 351, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 300);
        wake_run(&h, row());
        assert_eq!(h.w.sent()[0].1, board_nudge_receipt(351, "catgpu", 100));
        let shown = claude_runs_nudge_command_no_hint(&h);
        assert!(!shown.contains(&351), "one page only: {shown:?}");
        assert_eq!(
            server_receipt(&h),
            300,
            "the receipt stops at the page's end"
        );
        // not lost: `told` still holds 351 and the cursor still reads from 300; no
        // reminder is due yet
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 1);
        let b = board_state(&h).unwrap();
        assert_eq!(
            (b.cursor, b.told.map(|t| t.highest)),
            (300, Some(351)),
            "still there to be reminded of"
        );
        // reminded twice, thirty minutes apart, naming the new receipt (300)
        for _ in 0..2 {
            minutes(&h, 30);
            wake_run(&h, row());
        }
        assert_eq!(h.w.sent().len(), 3, "the nudge and its two reminders");
        assert_eq!(h.w.sent()[1].1, board_nudge_receipt(351, "catgpu", 300));
        assert_eq!(h.w.sent()[2].1, board_nudge_receipt(351, "catgpu", 300));
        // then given up on, never endless: `board-unread`, the cursor past 351
        minutes(&h, 30);
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 3);
        assert_eq!(wake_actions(&h).last().unwrap(), "board-unread:#351");
        assert_eq!(board_state(&h).unwrap().cursor, 351);
        server_add(&h, 352, "a@b", "other");
        wake_run(&h, row());
        assert_eq!(h.w.sent().len(), 3, "no more keys for 351");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_page_that_does_not_reach_the_cursor_is_behind() {
        // the receipt stands at 100, the cursor at 500: the one read from the receipt
        // gives the oldest 200 (101..=300), full but not reaching the cursor, so what
        // stands past — a message for the row at 450, unseen in that page — cannot be
        // told apart from none: behind, by the cursor alone
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        let mut messages = vec![board_msg(100, "a@b", "other")];
        for id in 101..=500 {
            messages.push(board_msg(
                id,
                "a@b",
                if id == 450 { "catgpu" } else { "other" },
            ));
        }
        server_board(&h, 100, messages);
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 500);
        server_add(&h, 501, "a@b", "catgpu");
        wake_run(&h, row());
        assert_eq!(h.w.sent()[0].1, board_nudge(501, "catgpu"));
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-behind"));
        assert_eq!(board_state(&h).unwrap().told, None);
        assert!(
            h.board_reads
                .borrow()
                .iter()
                .any(|r| *r == ("claude-code".to_owned(), Some(100))),
            "the telling read is from the receipt: {:?}",
            h.board_reads.borrow()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_behind_read_goes_by_the_cursor_with_receipt_failed() {
        // receipt 100 below the cursor 200: the one read that tells whether the reader
        // is behind fails, and the round goes by the cursor alone with its one line
        let h = H::new();
        stuck_session(&h, "bsr", "idle", &[]);
        let row = || board_cells_with_to_in_aib_name("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(200, "a@b", "other")]);
        wake_run(&h, row());
        assert_eq!(board_state(&h).unwrap().cursor, 200);
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(201, "a@b", "catgpu")]);
        h.board_replies
            .borrow_mut()
            .push_back(Err("llm4cc exited 4".to_owned()));
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent()[0].1, board_nudge(201, "catgpu"));
        assert_eq!(
            h.board_reads.borrow().as_slice(),
            [
                ("claude-code".to_owned(), None),
                ("claude-code".to_owned(), Some(200)),
                ("claude-code".to_owned(), Some(100)),
            ],
            "the main read, then the telling read from the receipt"
        );
        let actions = wake_actions(&h);
        assert_eq!(
            actions
                .iter()
                .filter(|a| a.starts_with("board-receipt"))
                .count(),
            1,
            "exactly one receipt line: {actions:?}"
        );
        assert!(actions
            .iter()
            .any(|a| a == "board-receipt-failed: llm4cc exited 4"));
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (201, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_with_a_character_outside_the_aib_set_means_no_receipt_mode() {
        // a name the nudge's command cannot carry (a space, in the reader's place or
        // after it; `catgpu` is among the names, so it is the character that holds the
        // row out of receipt mode): no receipt is even asked for, and the row wakes by
        // the cursor alone
        for aib in ["bsr,catgpu,odd name", "odd name,bsr,catgpu"] {
            let h = H::new();
            h.aib_env_allow.set(true);
            stuck_session(&h, "bsr", "idle", &[]);
            let row = || {
                with(
                    board_cells("bsr", "aib:claude-code:catgpu"),
                    10,
                    text(&format!("{{\"AIB_NAME\":\"{aib}\"}}")),
                )
            };
            board_reply(&h, vec![board_msg(100, "a@b", "other")]);
            wake_run(&h, row());
            board_receipt(&h, Ok(Some(100)));
            board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
            let (code, said) = wake_run(&h, row());
            assert_eq!(code, 0, "{aib}: {said:?}");
            assert_eq!(h.w.sent()[0].1, board_nudge(101, "catgpu"), "{aib}");
            assert!(
                h.board_receipt_calls.borrow().is_empty(),
                "{aib}: never asked"
            );
            assert_eq!(
                h.board_receipts.borrow().len(),
                1,
                "{aib}: the scripted receipt was not consumed"
            );
            assert!(
                wake_actions(&h).iter().any(|a| a == "board-receipt-none"),
                "{aib}"
            );
            let b = board_state(&h).unwrap();
            assert_eq!((b.cursor, b.told), (101, None), "{aib}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_receipt_nudge_past_the_limit_means_no_receipt_mode() {
        // every name is a legal aib name, but the command naming them all would pass
        // `NUDGE_MAX_CHARS`: no receipt mode, the plain text by the cursor alone
        let h = H::new();
        h.aib_env_allow.set(true);
        stuck_session(&h, "bsr", "idle", &[]);
        let aib = format!("bsr,catgpu,{}", vec!["a".repeat(60); 10].join(","));
        let row = || {
            with(
                board_cells("bsr", "aib:claude-code:catgpu"),
                10,
                text(&format!("{{\"AIB_NAME\":\"{aib}\"}}")),
            )
        };
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        wake_run(&h, row());
        board_receipt(&h, Ok(Some(100)));
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let (code, said) = wake_run(&h, row());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            h.board_receipt_calls.borrow().as_slice(),
            [("claude-code".to_owned(), "bsr".to_owned())],
            "the receipt was asked for, then held out of receipt mode"
        );
        assert_eq!(h.w.sent()[0].1, board_nudge(101, "catgpu"));
        assert!(
            h.w.sent()[0].1.chars().count() <= crate::fleet_sessions::NUDGE_MAX_CHARS,
            "{}",
            h.w.sent()[0].1
        );
        assert!(wake_actions(&h).iter().any(|a| a == "board-receipt-none"));
        let b = board_state(&h).unwrap();
        assert_eq!((b.cursor, b.told), (101, None));
    }

    #[test]
    fn the_board_cursor_is_a_state_of_the_row_that_old_files_do_not_have() {
        // a state file from before the board wake loads, its rows as they were
        let old = r#"{"boot":"b","rows":{"k":{"failures":1,"started":[5],"last_result":"ok","last_at":9,"missing_since":null,"wake":{"episode":{"key":"u","health":"api-error","wakes":0,"last_wake_at":null,"gave_up":false,"claude":null},"dialog":null}}}}"#;
        let state: StateFile = serde_json::from_str(old).unwrap();
        assert!(state.boards.is_empty());
        // and a row with no cursor does not write one
        assert!(!serde_json::to_string(&state).unwrap().contains("board"));
        // a cursor survives the file
        let mut state = state;
        state.boards.insert(
            "bsr".into(),
            crate::fleet_wake::BoardState {
                board: "claude-code".into(),
                cursor: 8166,
                pending: Some(crate::fleet_wake::PendingBoardWake {
                    first: 8166,
                    tries: 1,
                    nudge: String::new(),
                }),
                told: None,
                notify_at: None,
                first_sight: None,
            },
        );
        let back: StateFile =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(back, state);
    }

    #[test]
    fn the_wake_is_a_state_of_the_row_that_old_files_do_not_have() {
        // a state file from before the wake loads, its rows as they were
        let old = r#"{"boot":"b","rows":{"k":{"failures":1,"started":[5],"last_result":"ok","last_at":9,"missing_since":null}}}"#;
        let state: StateFile = serde_json::from_str(old).unwrap();
        let row = &state.rows["k"];
        assert_eq!((row.failures, row.wake.is_empty()), (1, true));
        // and a row with no wake does not write one
        assert!(!serde_json::to_string(&state).unwrap().contains("wake"));
        // an episode, a dialog and a draft survive the file
        let mut state = state;
        state.rows.get_mut("k").unwrap().wake = crate::fleet_wake::WakeState {
            episode: Some(crate::fleet_wake::Episode {
                key: "u".into(),
                health: "api-error".into(),
                wakes: 2,
                last_wake_at: Some(7),
                gave_up: false,
                notified_at: None,
                claude: Some(crate::fleet_wake::ClaudeId {
                    pid: 5,
                    start: Some(6),
                }),
                last: Some(crate::fleet_wake::NOT_SUBMITTED.into()),
                nudge: Some("[claudecat wake] go on".into()),
            }),
            dialog: Some(crate::fleet_wake::Dialog {
                since: 3,
                claude: None,
                stuck: true,
                notified_at: Some(4),
                asks: false,
            }),
            draft: Some(crate::fleet_wake::Draft {
                since: 3,
                claude: crate::fleet_wake::ClaudeId {
                    pid: 5,
                    start: Some(6),
                },
                stuck: true,
                notified_at: Some(4),
                rounds: 0,
            }),
            unreadable: Some(crate::fleet_wake::Draft {
                since: 3,
                claude: crate::fleet_wake::ClaudeId {
                    pid: 5,
                    start: Some(6),
                },
                stuck: false,
                notified_at: None,
                rounds: 2,
            }),
        };
        let back: StateFile =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(back, state);
        assert_eq!(back.rows["k"].wake.label(), Some(DIALOG_STUCK));
    }

    #[test]
    fn a_cannot_wake_or_dialog_stuck_row_is_exit_5_between_attention_and_no_rc() {
        let row = |state: &'static str, wake: Option<&'static str>| RowOutcome {
            session: "bsr".to_owned(),
            window: None,
            state,
            detail: String::new(),
            long_missing: false,
            typed: false,
            attempted: false,
            wake,
            started: None,
            died_after_start: false,
            last_start_cause: None,
            failed_twice: false,
        };
        assert_eq!(WAKE_EXIT, 5);
        assert_eq!(
            exit_code(&[row(OK, Some(WOKEN))]),
            0,
            "a woken row is no finding"
        );
        assert_eq!(exit_code(&[row(OK, Some(CANNOT_WAKE))]), WAKE_EXIT);
        assert_eq!(
            exit_code(&[row(OK, Some(DIALOG_STUCK)), row(BUSY, None)]),
            WAKE_EXIT
        );
        assert_eq!(
            exit_code(&[row(OK, Some(CANNOT_WAKE)), row(NO_RC, None)]),
            NO_RC_EXIT
        );
        assert_eq!(
            exit_code(&[row(OK, Some(CANNOT_WAKE)), row(FAILED, None)]),
            1
        );
    }

    // ---- boot ensure: waits, retries, the check after, the reports ----

    fn booting() -> Opts {
        Opts {
            boot: true,
            no_marker: true,
            ..Opts::default()
        }
    }

    /// A row of `me` that notifies `target`.
    fn telling(session: &str, target: &str) -> Vec<Value> {
        wake_cells(session, None, Some(target))
    }

    /// The machine as its boot script leaves it: a server with the one session `0`.
    fn booted_machine() -> H {
        let h = H::new();
        h.w.server.set(true);
        h.w.pane("0", "0", "bash", None);
        h
    }

    fn waited(h: &H) -> u64 {
        h.clock.0.get() - h.now.get()
    }

    /// `(board, to, body)` of what was posted.
    fn posted(h: &H) -> Vec<(String, String, String)> {
        h.posts
            .borrow()
            .iter()
            .map(|(board, to, author, body)| {
                assert_eq!(author, "claudecat@me");
                (board.clone(), to.clone(), body.clone())
            })
            .collect()
    }

    fn one_post(h: &H) -> String {
        let posts = posted(h);
        assert_eq!(posts.len(), 1, "{posts:?}");
        posts[0].2.clone()
    }

    /// The claude a start makes dies at the second reading of the tree that shows it (the first
    /// confirms the start), as many times as `times`.
    fn claude_dies_after_its_start(h: &H, times: usize) {
        let (seen, left) = (Cell::new(0), Cell::new(times));
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |w: &W| {
            let Some(pid) = w.claude_pids().first().copied() else {
                return;
            };
            seen.set(seen.get() + 1);
            if seen.get() == 2 && left.get() > 0 {
                left.set(left.get() - 1);
                seen.set(0);
                w.kill(pid);
            }
        }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boot_waits_while_tmux_has_no_session_yet_then_goes_on() {
        let h = booted_machine();
        h.w.hidden.set(2);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!((code, state(&said, "bsr")), (0, "started"), "{said:?}");
        assert_eq!(waited(&h), 2 + 5, "two polls, then the stable pane set");
        assert!(
            !h.w.calls().iter().any(|c| c.contains("claudecat-boot")),
            "{:?}",
            h.w.calls()
        );
        let body = one_post(&h);
        assert!(body.contains("嘗試次數：1"), "{body}");
        assert!(body.contains("接回：bsr"), "{body}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boot_still_without_a_session_after_the_wait_starts_one_or_fails_that_attempt() {
        // no server at all: after `tmux_wait`, the temporary session as before, and no failure
        let h = H::new();
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&booting());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(waited(&h), 120 + 5);
        assert!(h
            .w
            .calls()
            .iter()
            .any(|c| c == "start-session claudecat-boot"));
        // a server that is there and has had no session for the whole wait: that attempt is a
        // failure (the rows are still handled), and the next one finds sessions
        let h = H::new();
        h.w.server.set(true);
        h.w.hidden.set(121);
        h.push(vec![telling("bsr", NOTIFY)]);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!((code, h.reads.get()), (0, 2), "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.contains("tmux has no session after 120 s")),
            "{said:?}"
        );
        assert!(one_post(&h).contains("嘗試次數：2"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_restore_that_never_settles_fails_every_attempt_and_the_boot_is_still_marked_done() {
        let h = booted_machine();
        h.w.churn.set(true);
        for _ in 0..3 {
            h.push(vec![telling("bsr", NOTIFY)]);
        }
        let (code, said) = h.run(&booting());
        assert_eq!((code, h.reads.get()), (1, 3), "{said:?}");
        assert_eq!(
            waited(&h),
            3 * 60 + 2 * 60,
            "three settle waits, two retry waits"
        );
        assert!(h.marker().exists());
        assert_eq!(h.pushes.get(), 1, "pushed once, at the end of the run");
        let body = one_post(&h);
        assert!(
            body.contains("tmux restore not settled after 60 s"),
            "{body}"
        );
        assert!(body.contains("嘗試次數：3"), "{body}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_whose_claude_dies_after_its_start_is_started_again_by_the_boot_retry() {
        let h = booted_machine();
        claude_dies_after_its_start(&h, 1);
        h.push(vec![telling("bsr", NOTIFY)]);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!((code, h.w.sent().len()), (0, 2), "{said:?}");
        assert!(
            said.iter().any(|l| l.contains("bsr failed: claude (pid ")),
            "{said:?}"
        );
        assert_eq!(waited(&h), 5 + 60 + 5, "one retry wait between the two");
        let body = one_post(&h);
        assert!(body.contains("嘗試次數：2"), "{body}");
        assert!(body.contains("接回：bsr"), "{body}");
        assert!(body.contains("失敗：無"), "{body}");
    }

    /// A claude seen alive at the start's confirmation and dead at the check after ensure is a
    /// failed start: the attempt counted before the keys is not reset, no start goes into the
    /// flapping window, and two of them stop the third send like two failed starts. The run
    /// itself stays what the post-check failure makes it (exit `6`); the third, refused before
    /// the keys, is the two-failure stop (`1`).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_that_dies_after_its_start_counts_as_a_failed_start_and_stops_the_third_send() {
        let h = H::new();
        claude_dies_after_its_start(&h, 2);
        for failure in [1, 2] {
            h.push(my_rows(&["bsr"]));
            let (code, said) = h.run(&Opts::default());
            assert_eq!(
                (code, state(&said, "bsr")),
                (POSTCHECK_FAILED, "started"),
                "{said:?}"
            );
            assert!(
                said.iter()
                    .any(|l| l.starts_with("  bsr failed: claude (pid ")
                        && l.ends_with(") died after it was started")),
                "{said:?}"
            );
            let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
            let entry = saved.rows.values().next().unwrap();
            assert_eq!(
                (
                    entry.failures,
                    entry.started.len(),
                    entry.last_result.as_deref(),
                    entry.attempting
                ),
                (failure, 0, Some(FAILED), None),
                "{saved:?}"
            );
            assert!(
                entry
                    .last_start_cause
                    .as_deref()
                    .is_some_and(|c| c.starts_with("claude (pid ")
                        && c.ends_with(") died after it was started")),
                "{saved:?}"
            );
            assert_eq!(h.w.sent().len(), failure as usize, "{said:?}");
        }
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (1, "failed"), "{said:?}");
        assert!(
            said.iter().any(|l| l.contains("failed twice in this boot")),
            "{said:?}"
        );
        assert!(
            said.iter().any(|l| l.contains("; last start: claude (pid ")
                && l.ends_with(") died after it was started")),
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 2, "not sent a third time: {said:?}");
        let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        let entry = saved.rows.values().next().unwrap();
        assert_eq!((entry.failures, entry.started.len()), (2, 0), "{saved:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_whose_claude_dies_after_every_start_stops_sending_after_two_and_still_marks_the_boot_done(
    ) {
        let h = booted_machine();
        claude_dies_after_its_start(&h, 3);
        for _ in 0..3 {
            h.push(vec![telling("bsr", NOTIFY)]);
        }
        let (code, said) = h.run(&booting());
        // two died-after-start attempts count as two failed starts, so the third boot attempt
        // is the two-failure stop and never types: exit 1, as for a claude that never appears
        assert_eq!(
            (code, h.reads.get(), h.w.sent().len()),
            (1, 3, 2),
            "{said:?}"
        );
        assert!(h.marker().exists(), "finished, though not well");
        let body = one_post(&h);
        assert!(
            body.contains(
                "失敗：\n  bsr: claude is not running in the pane (ensure: failed); last start: claude (pid "
            ) && body.contains(") died after it was started"),
            "{body}"
        );
        // a minute after the boot the regular ensure acts: the marker is there
        h.later();
        h.push(my_rows(&["other"]));
        let (_, said) = h.run(&Opts {
            no_marker: true,
            ..Opts::default()
        });
        assert_eq!(state(&said, "other"), "started", "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_start_that_succeeds_clears_the_cause_of_the_last_failed_start() {
        let h = H::new();
        h.w.never_spawns.set(true);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (1, "failed"), "{said:?}");
        let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert_eq!(
            saved
                .rows
                .values()
                .next()
                .unwrap()
                .last_start_cause
                .as_deref(),
            Some("start not confirmed"),
            "{saved:?}"
        );
        assert!(
            fs::read_to_string(h.paths(&Opts::default()).state())
                .unwrap()
                .contains("last_start_cause"),
            "the cause is written down"
        );
        h.later();
        h.w.never_spawns.set(false);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (0, "started"), "{said:?}");
        let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        let entry = saved.rows.values().next().unwrap();
        assert_eq!(
            (entry.failures, entry.last_start_cause.as_deref()),
            (0, None),
            "{saved:?}"
        );
        assert!(
            !fs::read_to_string(h.paths(&Opts::default()).state())
                .unwrap()
                .contains("last_start_cause"),
            "no cause: nothing is written"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retry_clears_the_cause_of_the_last_failed_start() {
        let h = H::new();
        claude_dies_after_its_start(&h, 2);
        for _ in 0..2 {
            h.push(my_rows(&["bsr"]));
            let (code, said) = h.run(&Opts::default());
            assert_eq!(
                (code, state(&said, "bsr")),
                (POSTCHECK_FAILED, "started"),
                "{said:?}"
            );
        }
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (1, "failed"), "{said:?}");
        assert!(
            said.iter().any(|l| l.contains("died after it was started")),
            "{said:?}"
        );
        assert_eq!(h.w.sent().len(), 2, "stopped: {said:?}");
        // --retry forgets the entry, cause included: the next typed start is a first failure
        // again, with its own cause and not the died one
        h.w.never_spawns.set(true);
        h.push(my_rows(&["bsr"]));
        let o = Opts {
            retry: Some("bsr".into()),
            ..Opts::default()
        };
        let (code, said) = h.run(&o);
        assert_eq!((code, state(&said, "bsr")), (1, "failed"), "{said:?}");
        assert_eq!(h.w.sent().len(), 3, "typed again after --retry: {said:?}");
        let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        let entry = saved.rows.values().next().unwrap();
        assert_eq!(
            (entry.failures, entry.last_start_cause.as_deref()),
            (1, Some("start not confirmed")),
            "{saved:?}"
        );
    }

    /// An attempt counted before the keys clears the cause of the failure before it in the same
    /// save: a run that stops during that second attempt (a crash) leaves the cause unknown, so
    /// the next run's two-failure stop does not name the first attempt's cause as the last one's.
    /// Unknown is told as no `; last start:` at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_crash_in_the_second_attempt_leaves_the_last_start_cause_unknown() {
        let h = H::new();
        h.w.never_spawns.set(true);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (1, "failed"), "{said:?}");
        let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert_eq!(
            saved
                .rows
                .values()
                .next()
                .unwrap()
                .last_start_cause
                .as_deref(),
            Some("start not confirmed"),
            "{saved:?}"
        );
        // the second attempt is counted before the keys, and the run stops there (a crash)
        h.later();
        h.push(my_rows(&["bsr"]));
        let (code, _) = h.run(&Opts {
            crash: true,
            ..Opts::default()
        });
        assert_eq!(code, CRASHED);
        // the state as the crash leaves it: the second attempt counted, its cause not told
        let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        let entry = saved.rows.values().next().unwrap();
        assert_eq!(
            (
                entry.failures,
                entry.attempting.is_some(),
                entry.last_start_cause.as_deref()
            ),
            (2, true, None),
            "{saved:?}"
        );
        // the next run stops at the two failures, and names no last start
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, state(&said, "bsr")), (1, "failed"), "{said:?}");
        assert!(
            said.iter().any(|l| l.contains("failed twice in this boot")),
            "{said:?}"
        );
        assert!(
            !said.iter().any(|l| l.contains("; last start:")),
            "the first attempt's cause is not the last one's: {said:?}"
        );
        assert_eq!(h.w.sent().len(), 1, "not sent a third time: {said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_regular_failure_report_at_the_two_failure_stop_names_the_last_start() {
        let h = H::new();
        h.w.never_spawns.set(true);
        for _ in 0..3 {
            h.push(vec![telling("bsr", NOTIFY)]);
            h.run(&Opts::default());
            h.later();
        }
        let posts = posted(&h);
        let body = &posts.last().unwrap().2;
        assert!(
            body.starts_with("claudecat ensure 失敗回報：me\n"),
            "{body}"
        );
        assert!(
            body.contains(
                "失敗：\n  bsr: claude is not running in the pane (ensure: failed); last start: start not confirmed"
            ),
            "{body}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_check_after_ensure_says_why_a_row_has_no_running_claude() {
        let check = |said: &[String]| -> Vec<String> {
            said.iter()
                .filter_map(|l| l.strip_prefix("  ").map(str::to_owned))
                .collect()
        };
        // dead pid
        let h = H::new();
        claude_dies_after_its_start(&h, 1);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, POSTCHECK_FAILED, "{said:?}");
        assert!(
            check(&said)[0].starts_with("bsr failed: claude (pid ")
                && check(&said)[0].ends_with(") died after it was started"),
            "{said:?}"
        );
        let body = one_post(&h);
        assert!(
            body.starts_with("claudecat ensure 失敗回報：me\n"),
            "{body}"
        );
        assert!(!body.contains("~/"), "no directory, no args: {body}");
        // not claude in the foreground: claude is below the pane, suspended behind its shell
        let h = H::new();
        let shell = h.w.pane("bsr", "0", "bash", None);
        let pid = h.w.prog(shell, "claude", Some("/x"));
        h.w.proc(pid, shell, "claude", pid, shell, Some("/x".to_owned()));
        h.w.proc(shell, 1, "bash", shell, shell, None);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, POSTCHECK_FAILED, "{said:?}");
        assert_eq!(
            check(&said),
            ["bsr failed: claude is not the foreground program of its pane"]
        );
        // never appeared: the error it already was stays 1
        let h = H::new();
        h.w.never_spawns.set(true);
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 1, "{said:?}");
        assert_eq!(
            check(&said),
            ["bsr failed: claude is not running in the pane (ensure: failed)"]
        );
        // left alone for a reason of its own: said as that, no failure and no post
        let h = H::new();
        h.w.pane("bsr", "0", "bash", None);
        h.w.flag("bsr", |p| p.held = true);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!((code, check(&said)), (0, vec!["bsr held".to_owned()]));
        assert!(posted(&h).is_empty(), "{said:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_whose_pane_is_gone_at_the_check_has_no_pane() {
        // the second listing after the keys is the check's own: from it on nothing is there
        let h = H::new();
        let hide = Cell::new(false);
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |w: &W| {
            if !w.claude_pids().is_empty() && !hide.replace(true) {
                w.hidden.set(usize::MAX);
            }
        }));
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, POSTCHECK_FAILED, "{said:?}");
        assert!(
            said.iter().any(|l| l == "  bsr failed: no tmux pane"),
            "{said:?}"
        );
    }

    /// The whole session gone at the check after ensure is the started claude gone with it: the
    /// start counts as a failed start, as when only the claude is found dead. The attempt counted
    /// before the keys is not reset, no start goes into the flapping window, and the log's detail
    /// says the claude died after it was started; the check still says there is no pane.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_whose_session_is_gone_at_the_check_counts_as_a_failed_start() {
        // the second listing after the keys is the check's own: from it on nothing is there, but
        // the claude's confirmation reading just before it had found the claude started
        let h = H::new();
        let hide = Cell::new(false);
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |w: &W| {
            if !w.claude_pids().is_empty() && !hide.replace(true) {
                w.hidden.set(usize::MAX);
            }
        }));
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, POSTCHECK_FAILED, "{said:?}");
        assert!(
            said.iter().any(|l| l == "  bsr failed: no tmux pane"),
            "{said:?}"
        );
        let saved = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        let entry = saved.rows.values().next().unwrap();
        assert_eq!(
            (
                entry.failures,
                entry.started.len(),
                entry.last_result.as_deref(),
                entry.attempting
            ),
            (1, 0, Some(FAILED), None),
            "{saved:?}"
        );
        let log = fs::read_to_string(h.paths(&Opts::default()).log()).unwrap();
        assert!(log.contains("died after it was started"), "{log}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_check_compares_the_remote_control_name_and_leaves_no_rc_as_it_was() {
        let rc = |name: Option<&str>, bridge: Value| {
            let h = H::new();
            let shell = h.w.pane("bsr", "0", "bash", None);
            let pid = h.w.prog(shell, "claude", Some("/x"));
            if let Some(name) = name {
                h.w.rc_names.borrow_mut().insert(pid, name.to_owned());
            }
            session_file(&h, pid, json!({"pid": pid, "bridgeSessionId": bridge}));
            // `telling`'s row, asking for remote control
            h.push(vec![with(
                telling("bsr", NOTIFY),
                7,
                text(r#"["--remote-control","bsr"]"#),
            )]);
            let (code, said) = h.run(&Opts::default());
            let line = said
                .iter()
                .find_map(|l| l.strip_prefix("  ").map(str::to_owned))
                .unwrap();
            (code, line, posted(&h).len())
        };
        let asked = "bsr".to_owned();
        assert_eq!(rc(Some(&asked), json!("b1")), (0, "bsr ok".to_owned(), 0));
        // a name that cannot be told is not a wrong one
        assert_eq!(rc(None, json!("b1")), (0, "bsr ok".to_owned(), 0));
        assert_eq!(
            rc(Some("another"), json!("b1")),
            (
                POSTCHECK_FAILED,
                "bsr failed: remote control name differs from the row's".to_owned(),
                1
            )
        );
        // off stays what it was: exit 4, not a failure besides
        assert_eq!(
            rc(Some(&asked), json!(null)),
            (NO_RC_EXIT, "bsr no-rc".to_owned(), 0)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_board_a_row_of_this_host_names_is_told_once() {
        let off = |row: Vec<Value>| with(row, 8, json!({"type": "integer", "value": "0"}));
        let h = booted_machine();
        h.push(vec![
            telling("a", NOTIFY),
            telling("b", NOTIFY),
            off(telling("c", "aib:other:mgpu")),
            cells("d", "~/d"),
        ]);
        let (code, said) = h.run(&booting());
        assert_eq!(code, 0, "{said:?}");
        let posts = posted(&h);
        let to: Vec<(&str, &str)> = posts.iter().map(|p| (p.0.as_str(), p.1.as_str())).collect();
        assert_eq!(to, [("claude-code", "NUC"), ("other", "mgpu")], "{said:?}");
        assert_eq!(posts[0].2, posts[1].2);
        let body = &posts[0].2;
        assert!(body.starts_with("claudecat 開機回報：me\n"), "{body}");
        assert!(body.contains("接回：a, b, d"), "{body}");
        assert!(body.contains("  c: disabled"), "{body}");
        let (_, booted_at) = boot_identity(&h.runtime()).unwrap();
        assert!(
            body.contains(&format!(
                "開機時間：{}",
                crate::fleet_report::local_time(booted_at)
            )),
            "{body}"
        );
        // nobody to tell: said, and nothing posted
        let h = booted_machine();
        h.push(my_rows(&["bsr"]));
        let (code, said) = h.run(&booting());
        assert_eq!(code, 0, "{said:?}");
        assert!(posted(&h).is_empty());
        assert!(
            said.iter()
                .any(|l| l.contains("no row of this host has a notify")),
            "{said:?}"
        );
        // a post that fails is logged and changes no exit code
        let h = booted_machine();
        h.post_fails.set(true);
        h.push(vec![telling("a", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!(code, 0, "{said:?}");
        assert!(
            said.iter().any(|l| l.contains("notify-failed: llm4cc")),
            "{said:?}"
        );
        let log = fs::read_to_string(h.paths(&Opts::default()).log()).unwrap();
        assert!(log.contains("notify-failed: llm4cc"), "{log}");
        // a dry run tells nobody and writes no list
        let h = booted_machine();
        h.push(vec![telling("a", NOTIFY)]);
        h.run(&Opts {
            dry_run: true,
            ..booting()
        });
        assert!(posted(&h).is_empty());
        assert!(!h.paths(&Opts::default()).claude_panes().exists());
        assert!(!h.marker().exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_boot_report_lists_the_claude_panes_of_before_the_boot_that_no_row_brings_back() {
        // the list of before: written by an ensure of the boot before
        let h = H::new();
        // `off` has a row, disabled: its claude is not brought back, and it is not "unmanaged"
        let off = || {
            with(
                cells("off", "~/off"),
                8,
                json!({"type": "integer", "value": "0"}),
            )
        };
        for (session, window) in [
            ("wf gpu", "claude"),
            ("bsr", "0"),
            ("back", "w"),
            ("off", "0"),
        ] {
            let shell = h.w.pane(session, window, "bash", None);
            h.w.prog(shell, "claude", Some("/x"));
        }
        h.push(vec![cells("bsr", "~/bsr"), off()]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        let file = h.paths(&Opts::default()).claude_panes();
        assert_eq!(mode(&file), 0o600);
        // the machine boots: only `back` is restored by tmux with its claude
        h.w.panes.borrow_mut().clear();
        *h.w.procs.borrow_mut() = ProcSnapshot::default();
        h.w.server.set(true);
        let shell = h.w.pane("back", "w", "bash", None);
        h.w.prog(shell, "claude", Some("/y"));
        let new_boot = Opts {
            new_boot: true,
            ..booting()
        };
        h.push(vec![telling("bsr", NOTIFY), off()]);
        let (code, said) = h.run(&new_boot);
        assert_eq!(code, 0, "{said:?}");
        let body = one_post(&h);
        assert!(
            body.ends_with("未管理的 pane：\n  wf gpu:claude — 未管理，需人工重開"),
            "{body}"
        );
        // a second `--boot` of the same boot still knows what was there before it
        h.posts.borrow_mut().clear();
        h.push(vec![telling("bsr", NOTIFY), off()]);
        h.run(&booting());
        assert!(one_post(&h).contains("wf gpu:claude — 未管理"));
        // no file, or one that cannot be read: unknown, nothing made up
        for written in [None, Some("not json")] {
            let h = booted_machine();
            if let Some(text) = written {
                write_private(&h.paths(&Opts::default()).claude_panes(), text.as_bytes()).unwrap();
            }
            h.push(vec![telling("bsr", NOTIFY)]);
            h.run(&booting());
            let body = one_post(&h);
            assert!(
                body.ends_with("未管理的 pane：unknown（沒有這次開機前的紀錄）"),
                "{body}"
            );
        }
    }

    /// `--include-disabled` starts a disabled row, and the check goes by what ensure did.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_disabled_row_that_ensure_handled_is_checked_like_an_enabled_one() {
        let off = || {
            with(
                telling("bsr", NOTIFY),
                8,
                json!({"type": "integer", "value": "0"}),
            )
        };
        let h = H::new();
        claude_dies_after_its_start(&h, 1);
        h.push(vec![off()]);
        let (code, said) = h.run(&Opts {
            include_disabled: true,
            ..Opts::default()
        });
        assert_eq!(code, POSTCHECK_FAILED, "{said:?}");
        assert!(
            said.iter()
                .any(|l| l.starts_with("  bsr failed: claude (pid ")),
            "{said:?}"
        );
        // not asked for: ensure leaves the row alone, and so does the check
        let h = H::new();
        h.push(vec![off()]);
        let (code, said) = h.run(&Opts::default());
        assert_eq!(code, 0, "{said:?}");
        assert!(said.iter().any(|l| l == "  bsr disabled"), "{said:?}");
    }

    #[test]
    fn the_readme_has_the_boot_units_timeout_and_exit_code_6() {
        let readme = include_str!("../README.md");
        let unit = readme
            .split("```ini")
            .find(|block| block.contains("claudecat-fleet-ensure.service"))
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        assert!(
            unit.contains(&format!("\nTimeoutStartSec={BOOT_UNIT_TIMEOUT}\n")),
            "{unit}"
        );
        assert!(unit.contains("\nSuccessExitStatus=3 4 5\n"), "{unit}");
        // every wait of a boot that does not depend on how many rows there are fits in it, with
        // time over for the rows
        let t = Timing::default();
        let waits = t.lock_wait
            + BOOT_ATTEMPTS
                * (t.tmpfiles_wait + t.turso_retry_total + t.tmux_wait + t.continuum_wait)
            + (BOOT_ATTEMPTS - 1) * t.boot_retry_every
            + t.turso_retry_total
            + t.boot_wake_wait
            + t.boot_moved_wait;
        assert_eq!(waits, Duration::from_secs(41 * 60), "as the comment says");
        // the boot's lock wait is longer than a scheduled round's longest hold of
        // the lock by a margin, derived from ROUND_TOTAL so they cannot part again
        assert_eq!(t.lock_wait, BOOT_LOCK_WAIT);
        assert_eq!(
            BOOT_LOCK_WAIT,
            crate::fleet_wake_timer::ROUND_TOTAL + Duration::from_secs(5 * 60)
        );
        assert!(
            BOOT_LOCK_WAIT > crate::fleet_wake_timer::ROUND_TOTAL,
            "a scheduled round holding the lock for ROUND_TOTAL cannot outlast a boot's wait"
        );
        let minutes: u64 = BOOT_UNIT_TIMEOUT
            .strip_suffix("min")
            .unwrap()
            .parse()
            .unwrap();
        let rows = 12;
        let per_row = BOOT_ATTEMPTS * (t.pane_start + t.confirm_timeout);
        // a post for the recipient of each row and one for the patrol watcher, and the push, one
        // request; as much again is the slack
        let posts = (rows + 1) * crate::fleet_wake::POST_TIMEOUT;
        let push = Duration::from_secs(crate::fleet_cmd::DEFAULT_TIMEOUT_SECS);
        assert!(
            Duration::from_secs(minutes * 60) >= waits + rows * per_row + 2 * (posts + push),
            "{BOOT_UNIT_TIMEOUT}"
        );
        // the boot wake types one session after another, each up to its submit's longest
        // (about 35 s, the idle-confirm interval included); with every row a session of its
        // own it still fits, without the slack
        let typing = rows * Duration::from_secs(35);
        assert!(
            Duration::from_secs(minutes * 60) >= waits + rows * per_row + typing + posts + push,
            "{BOOT_UNIT_TIMEOUT}"
        );
        let row = readme
            .lines()
            .find(|l| l.starts_with("| `claudecat fleet ensure "))
            .unwrap();
        assert!(
            row.contains(&format!("`{POSTCHECK_FAILED}` 補完後的檢查")),
            "{row}"
        );
    }

    // ---- the patrol watcher, the failures not said again, the lock a boot waits for ----

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_report_of_a_wsl_tells_of_windows_without_changing_how_the_boot_went() {
        let h = booted_machine();
        watched(&h);
        h.wsl.set(Some(crate::fleet_wsl::BootFacts {
            windows_booted_at: Some(1_000),
            wsl_boots: Some(3),
        }));
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        assert_eq!(h.wsl_reads.get(), 1);
        let posts = posted(&h);
        assert_eq!(posts.len(), 2, "{posts:?}");
        for post in &posts {
            for part in [
                format!(
                    "\nWindows 開機時間：{}\n",
                    crate::fleet_report::local_time(1_000)
                ),
                "\nWSL 近 10 分鐘開機次數：3\n".to_owned(),
                "\n注意：WSL 在 10 分鐘內開機 3 次".to_owned(),
                "\n注意：Windows 比這個 WSL 早開機".to_owned(),
            ] {
                assert!(post.2.contains(&part), "{part}\n{}", post.2);
            }
        }
        // a boot that gives up before its rows tells the watcher the same
        let h = booted_machine();
        watched(&h);
        h.wsl.set(Some(crate::fleet_wsl::BootFacts {
            windows_booted_at: None,
            wsl_boots: None,
        }));
        let (code, _) = h.run(&Opts {
            no_runtime: true,
            ..booting()
        });
        assert_eq!(code, 1);
        assert!(one_post(&h).contains("Windows 開機時間：unknown"));
        assert_eq!(h.wsl_reads.get(), 1);
        // a machine that is no WSL: no such line
        let h = booted_machine();
        h.push(vec![telling("bsr", NOTIFY)]);
        h.run(&booting());
        assert!(!one_post(&h).contains("Windows"));

        // Windows is asked only by a boot that tells its lines: a regular ensure -- one that
        // runs to its end and one that gives up at once -- and a dry run ask nothing of it
        let facts = crate::fleet_wsl::BootFacts {
            windows_booted_at: Some(1_000),
            wsl_boots: Some(3),
        };
        let h = booted_machine();
        h.wsl.set(Some(facts));
        h.push(my_rows(&["bsr"]));
        let (code, _) = h.run(&Opts::default());
        assert_eq!(code, 0);
        assert_eq!(h.wsl_reads.get(), 0);
        let h = booted_machine();
        h.wsl.set(Some(facts));
        let (code, _) = h.run(&Opts {
            no_runtime: true,
            ..Opts::default()
        });
        assert_eq!(code, 1);
        assert_eq!(h.wsl_reads.get(), 0);
        let h = booted_machine();
        h.wsl.set(Some(facts));
        let (code, _) = h.run(&Opts {
            no_runtime: true,
            dry_run: true,
            ..booting()
        });
        assert_eq!(code, 1);
        assert_eq!(h.wsl_reads.get(), 0);
    }

    const WATCHER: &str = "aib:fleet:watch";

    fn watched(h: &H) {
        *h.watcher.borrow_mut() = Ok(Some(WATCHER.to_owned()));
    }

    /// The first line of the one post the patrol watcher got.
    fn watcher_line(h: &H) -> String {
        let posts = posted(h);
        let bodies: Vec<&String> = posts
            .iter()
            .filter(|p| p.0 == "fleet" && p.1 == "watch")
            .map(|p| &p.2)
            .collect();
        assert_eq!(bodies.len(), 1, "{posts:?}");
        bodies[0].lines().next().unwrap().to_owned()
    }

    fn first_line(h: &H, went: &str) -> String {
        let (_, booted_at) = boot_identity(&h.runtime()).unwrap();
        format!(
            "[boot-recover] me {} {went}",
            crate::fleet_report::local_time(booted_at)
        )
    }

    /// A session `good` whose claude runs already.
    fn with_good(h: &H) {
        let shell = h.w.pane("good", "0", "bash", None);
        h.w.prog(shell, "claude", Some("/good"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_boot_tells_the_patrol_watcher_how_it_went_in_its_first_line() {
        // ok: after the rows' own post, the same report under the first line
        let h = booted_machine();
        watched(&h);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        let posts = posted(&h);
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert_eq!(
            (posts[0].0.as_str(), posts[0].1.as_str()),
            ("claude-code", "NUC")
        );
        assert_eq!(
            posts[1].2,
            format!("{}\n{}", first_line(&h, "ok"), posts[0].2)
        );
        // partial: one row ok, one that never starts
        let h = booted_machine();
        watched(&h);
        with_good(&h);
        h.w.never_spawns.set(true);
        for _ in 0..3 {
            h.push(vec![cells("good", "~/good"), cells("bad", "~/bad")]);
        }
        let (code, said) = h.run(&booting());
        assert_eq!(code, 1, "{said:?}");
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
        // partial too: every row ok, the attempt failed for a reason of its own
        let h = booted_machine();
        watched(&h);
        with_good(&h);
        h.w.churn.set(true);
        for _ in 0..3 {
            h.push(vec![cells("good", "~/good")]);
        }
        h.run(&booting());
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
        // failed: no row ok and one failed
        let h = booted_machine();
        watched(&h);
        h.w.never_spawns.set(true);
        for _ in 0..3 {
            h.push(my_rows(&["bad"]));
        }
        h.run(&booting());
        assert_eq!(watcher_line(&h), first_line(&h, "failed"));
        // failed: the rows never checked
        let h = booted_machine();
        watched(&h);
        let (code, said) = h.run(&booting());
        assert_eq!(code, 1, "{said:?}");
        assert_eq!(watcher_line(&h), first_line(&h, "failed"));
        assert_eq!(posted(&h).len(), 1);
        // a run that ends before anything of it: the boot time cannot be told
        let h = booted_machine();
        watched(&h);
        let (code, said) = h.run(&Opts {
            no_runtime: true,
            ..booting()
        });
        assert_eq!(code, 1, "{said:?}");
        assert_eq!(watcher_line(&h), "[boot-recover] me - failed");
        // a regular ensure and a dry run tell the watcher nothing
        for o in [
            Opts::default(),
            Opts {
                dry_run: true,
                ..booting()
            },
        ] {
            let h = booted_machine();
            watched(&h);
            h.w.never_spawns.set(true);
            h.push(vec![telling("bad", NOTIFY)]);
            h.run(&o);
            assert!(
                posted(&h).iter().all(|p| p.0 != "fleet"),
                "{:?}",
                posted(&h)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_patrol_watcher_is_told_once_and_without_one_the_rows_are_still_told() {
        // a row notifies the watcher too: one post there, the patrol one
        let h = booted_machine();
        watched(&h);
        h.push(vec![telling("a", WATCHER), telling("b", NOTIFY)]);
        h.run(&booting());
        assert_eq!(posted(&h).len(), 2, "{:?}", posted(&h));
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        // unset, unreadable, not a recipient: said, and the rows' posts as ever
        for (value, said_so) in [
            (Ok(None), "the patrol notify is not set"),
            (
                Err("cannot reach Turso".to_owned()),
                "the patrol notify cannot be read (cannot reach Turso)",
            ),
            (
                Ok(Some("nonsense".to_owned())),
                "the patrol notify is not a recipient",
            ),
        ] {
            let h = booted_machine();
            let unreadable = value.is_err();
            *h.watcher.borrow_mut() = value;
            h.push(vec![telling("a", NOTIFY)]);
            let (code, said) = h.run(&booting());
            assert_eq!(code, 0, "{said:?}");
            assert!(said.iter().any(|l| l.contains(said_so)), "{said:?}");
            assert!(one_post(&h).starts_with("claudecat 開機回報：me\n"));
            // the retry of the rows: a minute of it
            assert_eq!(waited(&h), 5 + if unreadable { 60 } else { 0 });
        }
    }

    /// A regular ensure a minute later over these rows; what it posted.
    fn round(h: &H, rows: &[Vec<Value>]) -> Vec<(String, String, String)> {
        h.later();
        h.posts.borrow_mut().clear();
        h.push(rows.to_vec());
        h.run(&Opts::default());
        posted(h)
    }

    /// Claude starts by hand in `session`'s pane.
    fn recovers(h: &H, session: &str) {
        let shell =
            h.w.panes
                .borrow()
                .iter()
                .find(|p| p.session == session)
                .map(|p| p.pane_pid)
                .unwrap();
        h.w.prog(shell, "claude", Some(&format!("/hand/{session}")));
    }

    fn an_hour_later(h: &H) {
        h.now
            .set(h.now.get() + crate::fleet_wake::NOTIFY_REPEAT_MIN * 60);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_same_failures_are_not_told_again_within_the_hour_and_their_end_is_told_once() {
        let h = H::new();
        h.w.never_spawns.set(true);
        let one = [telling("bsr", NOTIFY)];
        let two = [telling("bsr", NOTIFY), telling("api", NOTIFY)];
        assert_eq!(round(&h, &one).len(), 1);
        let file = h.paths(&Opts::default()).failures_posted();
        assert_eq!(mode(&file), 0o600);
        assert!(round(&h, &one).is_empty());
        // another set of failures
        let posts = round(&h, &two);
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].2.starts_with("claudecat ensure 失敗回報：me\n"));
        assert!(round(&h, &two).is_empty());
        // the same an hour on
        an_hour_later(&h);
        assert_eq!(round(&h, &two).len(), 1);
        // over: said once, with what each row is now
        recovers(&h, "bsr");
        recovers(&h, "api");
        let posts = round(&h, &two);
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(
            posts[0].2,
            "claudecat ensure 已恢復：me\n原本失敗的 session，現在沒有失敗：\n  api: ok\n  bsr: ok"
        );
        assert!(round(&h, &two).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_report_that_fails_to_post_is_tried_again_the_next_round() {
        let h = H::new();
        h.w.never_spawns.set(true);
        let rows = [telling("bsr", NOTIFY), telling("api", "aib:other:mgpu")];
        // one board refuses: only that one is tried again
        *h.refused_board.borrow_mut() = "other".to_owned();
        assert_eq!(round(&h, &rows).len(), 1);
        h.refused_board.borrow_mut().clear();
        let posts = round(&h, &rows);
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0].0, "other");
        // and so the report that it is over
        recovers(&h, "bsr");
        recovers(&h, "api");
        h.post_fails.set(true);
        assert!(round(&h, &rows).is_empty());
        h.post_fails.set(false);
        let posts = round(&h, &rows);
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(posts.iter().all(|p| p.2.contains("已恢復")), "{posts:?}");
        assert!(round(&h, &rows).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_that_dies_at_every_start_is_one_failure_whatever_its_pid() {
        let h = H::new();
        claude_dies_after_its_start(&h, 2);
        let rows = [telling("bsr", NOTIFY)];
        assert_eq!(round(&h, &rows).len(), 1);
        assert!(round(&h, &rows).is_empty());
        assert_eq!(h.w.sent().len(), 2, "started, and died, both times");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rows_that_were_not_checked_are_not_over_and_a_row_left_alone_is_not_called_ok() {
        let h = H::new();
        h.w.never_spawns.set(true);
        let rows = [telling("bsr", NOTIFY)];
        assert_eq!(round(&h, &rows).len(), 1);
        // the rows cannot be read at all: nothing is known to be over
        fs::remove_file(h.paths(&Opts::default()).cache()).unwrap();
        h.later();
        h.posts.borrow_mut().clear();
        assert_eq!(h.run(&Opts::default()).0, 1);
        assert!(posted(&h).is_empty());
        // the rows are read and not checked (just booted, the boot ensure not finished): the same
        h.later();
        h.push(rows.to_vec());
        let (_, said) = h.run(&Opts {
            new_boot: true,
            no_marker: true,
            ..Opts::default()
        });
        assert!(
            said.iter().any(|l| l.contains("has not finished")),
            "{said:?}"
        );
        assert!(posted(&h).is_empty(), "{said:?}");
        // held: nothing fails, and the row is said to be held
        h.w.flag("bsr", |p| p.held = true);
        let posts = round(&h, &rows);
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].2.ends_with("\n  bsr: held"), "{posts:?}");
        // a file of what was told that cannot be read: said, and the failure told again
        h.w.flag("bsr", |p| p.held = false);
        write_private(&h.paths(&Opts::default()).failures_posted(), b"not json").unwrap();
        assert_eq!(round(&h, &rows).len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_report_is_never_held_back_and_is_what_the_next_round_goes_by() {
        let h = booted_machine();
        h.w.never_spawns.set(true);
        let rows = [telling("bsr", NOTIFY)];
        // told a minute before by a regular ensure: the boot tells it all the same
        assert_eq!(round(&h, &rows).len(), 1);
        h.posts.borrow_mut().clear();
        for _ in 0..3 {
            h.push(rows.to_vec());
        }
        h.run(&booting());
        assert!(one_post(&h).starts_with("claudecat 開機回報"));
        // the same boot's failures: an hour after the boot report, not before
        an_hour_later(&h);
        h.posts.borrow_mut().clear();
        for _ in 0..3 {
            h.push(rows.to_vec());
        }
        h.run(&booting());
        assert_eq!(posted(&h).len(), 1);
        assert!(round(&h, &rows).is_empty());
        // a boot that finds all well: nothing is left to call over
        recovers(&h, "bsr");
        h.push(rows.to_vec());
        h.run(&booting());
        assert!(round(&h, &rows).is_empty());
    }

    /// Another ensure holds the lock until `waits` waits of this run were taken.
    fn hold_the_lock(h: &H, waits: usize) {
        let dir = h.runtime().join("claudecat");
        fs::create_dir_all(&dir).unwrap();
        let lock = take_lock(&dir.join(LOCK_FILE)).unwrap().unwrap();
        *h.clock.2.borrow_mut() = Some((waits, lock));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_waits_for_the_lock_of_another_ensure_and_goes_on() {
        let h = booted_machine();
        hold_the_lock(&h, 3);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!((code, state(&said, "bsr")), (0, "started"), "{said:?}");
        assert_eq!(waited(&h), 3 + 5, "three polls for the lock, then as ever");
        assert!(one_post(&h).contains("接回：bsr"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_that_never_gets_the_lock_marks_itself_done_and_tells_everyone() {
        let h = booted_machine();
        watched(&h);
        hold_the_lock(&h, usize::MAX);
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&booting());
        assert_eq!(code, 1, "{said:?}");
        assert_eq!(waited(&h), BOOT_LOCK_WAIT.as_secs());
        assert!(h.marker().exists());
        assert!(h.w.sent().is_empty() && h.pushes.get() == 0, "{said:?}");
        let posts = posted(&h);
        assert_eq!(posts.len(), 2, "{posts:?}");
        for post in &posts {
            assert!(
                post.2.contains(&format!(
                    "lock held by another ensure for {} s",
                    BOOT_LOCK_WAIT.as_secs()
                )),
                "{posts:?}"
            );
        }
        assert_eq!(watcher_line(&h), first_line(&h, "failed"));
        // a regular ensure and a dry run of a boot do not wait, and tell nobody
        for o in [
            Opts::default(),
            Opts {
                dry_run: true,
                ..booting()
            },
        ] {
            h.posts.borrow_mut().clear();
            let (code, said) = h.run(&o);
            assert_eq!((code, waited(&h)), (0, 0), "{said:?}");
            assert!(posted(&h).is_empty());
        }
    }

    /// The boot's lock wait counts what it slept, not the wall clock: a step of the
    /// clock an hour back stretches nothing past the wait, a step an hour forward
    /// cuts nothing from it -- the slept polls add up to `BOOT_LOCK_WAIT` either way,
    /// and so does the wait the report is told of.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_lock_wait_counts_what_it_slept_not_the_wall_clock() {
        for step in [-3600i64, 3600] {
            let h = booted_machine();
            watched(&h);
            hold_the_lock(&h, usize::MAX);
            h.push(vec![telling("bsr", NOTIFY)]);
            h.clock.3.borrow_mut().push_back(step);
            let (code, said) = h.run(&booting());
            assert_eq!(code, 1, "step {step}: {said:?}");
            let slept: u64 = h.clock.1.borrow().iter().map(|d| d.as_secs()).sum();
            assert_eq!(
                slept,
                BOOT_LOCK_WAIT.as_secs(),
                "step {step}: the polls slept add up to the wait, whatever the wall clock did"
            );
            assert_eq!(
                h.clock.0.get() as i64 - h.now.get() as i64,
                BOOT_LOCK_WAIT.as_secs() as i64 + step,
                "step {step}: the clock really stepped in the wait"
            );
            assert!(h.marker().exists(), "step {step}");
            let posts = posted(&h);
            assert_eq!(posts.len(), 2, "step {step}: {posts:?}");
            for post in &posts {
                assert!(
                    post.2.contains(&format!(
                        "lock held by another ensure for {} s",
                        BOOT_LOCK_WAIT.as_secs()
                    )),
                    "step {step}: {posts:?}"
                );
            }
        }
    }

    // ---- the boot wake ----

    /// A session whose claude is back after the reboot, at its prompt: its claude's pid and its
    /// pane's id. The harness lets the boot wake at it.
    #[cfg(target_os = "linux")]
    fn restored(h: &H, session: &str) -> (u32, String) {
        h.w.server.set(true);
        h.boot_wakes.set(true);
        let (_, claude, pane) = stuck_session(h, session, "idle", &[]);
        (claude, pane)
    }

    /// The pid file of `session`'s claude says `status`; the transcript is left as it is.
    #[cfg(target_os = "linux")]
    fn status_is(home: &str, session: &str, pid: u32, status: &str) {
        fs::write(
            Path::new(home).join(format!(".claude/sessions/{pid}.json")),
            json!({"pid": pid, "sessionId": "s1", "cwd": format!("{home}/{session}"),
                   "status": status})
            .to_string(),
        )
        .unwrap();
    }

    /// One more line of `session`'s transcript.
    #[cfg(target_os = "linux")]
    fn transcript_gains(home: &str, session: &str, line: &Value) {
        let slug: String = format!("{home}/{session}")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let mut file = OpenOptions::new()
            .append(true)
            .open(Path::new(home).join(format!(".claude/projects/{slug}/s1.jsonl")))
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    /// After the boot wake's Enter (press 1) the claude goes busy and `line` lands in its
    /// transcript; once the error has been read busy (the confirm reading, then the watch's
    /// first look), it is idle again at the next reading. `sightings` counts the readings
    /// that already see `line`'s uuid in the transcript.
    #[cfg(target_os = "linux")]
    fn busy_then_line(h: &H, session: &str, pid: u32, line: Value) {
        works_after(h, 1, session, pid);
        let home = h.home();
        let (session2, line2) = (session.to_owned(), line.clone());
        after_press(h, 1, move |_| transcript_gains(&home, &session2, &line2));
        let uuid = line["uuid"].as_str().unwrap_or("").to_owned();
        let (home, session, marker, sightings) =
            (h.home(), session.to_owned(), h.marker(), Cell::new(0));
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |_| {
            if !marker.exists() {
                return;
            }
            let slug: String = format!("{home}/{session}")
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let text = fs::read_to_string(
                Path::new(&home).join(format!(".claude/projects/{slug}/s1.jsonl")),
            )
            .unwrap_or_default();
            if text.contains(&uuid) {
                sightings.set(sightings.get() + 1);
                if sightings.get() == 3 {
                    status_is(&home, &session, pid, "idle");
                }
            }
        }));
    }

    /// A boot wake busy a moment, refused by the quota, idle again at the reset half an
    /// hour on. Returns the claude, its pane and the reset time.
    #[cfg(target_os = "linux")]
    fn refused_boot(h: &H) -> (u32, String, u64) {
        watched(h);
        let (claude, pane) = restored(h, "bsr");
        let resets_at = h.now.get() + 1800;
        busy_then_line(h, "bsr", claude, rate_limit_line("r-1", Some(resets_at)));
        let (code, said) = boot(h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(
            boot_actions(h),
            ["boot-wake:woken", "boot-wake:refused:rate_limit"]
        );
        (claude, pane, resets_at)
    }

    /// The claude takes the Enter that is press `n` and goes to work.
    #[cfg(target_os = "linux")]
    fn works_after(h: &H, n: usize, session: &str, pid: u32) {
        let (home, session) = (h.home(), session.to_owned());
        after_press(h, n, move |_| status_is(&home, &session, pid, "busy"));
    }

    /// Another claude takes the pane of `pane_id`: the claude `old` is gone and a new one runs
    /// there at its prompt, its own pid file saying so. The world change of a test, run between
    /// two readings or two presses.
    #[cfg(target_os = "linux")]
    fn replace_claude(h: &H, pane_id: &str, session: &str, old: u32) -> impl Fn(&W) + 'static {
        let (pane_id, home, session) = (pane_id.to_owned(), h.home(), session.to_owned());
        let dir = format!("{home}/{session}");
        move |w: &W| {
            let shell = w.pane_pid(&pane_id);
            w.kill(old);
            let new = w.prog(shell, "claude", Some(&dir));
            if let Some(p) = w.procs.borrow_mut().procs.get_mut(&new) {
                p.start = Some(222);
            }
            status_is(&home, &session, new, "idle");
        }
    }

    /// The start time the fake world gives `pid`.
    #[cfg(target_os = "linux")]
    fn start_is(w: &W, pid: u32, start: u64) {
        if let Some(p) = w.procs.borrow_mut().procs.get_mut(&pid) {
            p.start = Some(start);
        }
    }

    /// The text of the boot wake, with `read` as what it asks to be read.
    #[cfg(target_os = "linux")]
    fn boot_text(h: &H, read: &str) -> String {
        let (_, booted_at) = boot_identity(&h.runtime()).unwrap();
        format!(
            "[claudecat wake] 開機 {}，機器剛重開：你的背景工作、值守、定時提醒都斷了。{read}、核對沒做完的、重派並掛回",
            crate::fleet_afk::local_hhmm(&rfc3339_utc(booted_at))
        )
    }

    #[cfg(target_os = "linux")]
    fn boot(h: &H, rows: Vec<Vec<Value>>) -> (i32, Vec<String>) {
        h.posts.borrow_mut().clear();
        h.push(rows);
        h.run(&booting())
    }

    #[cfg(target_os = "linux")]
    fn marked(h: &H) -> Vec<String> {
        StateFile::read(&h.paths(&Opts::default()).state())
            .map(|s| s.boot_woken.into_iter().collect())
            .unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    fn boot_actions(h: &H) -> Vec<String> {
        wake_actions(h)
            .into_iter()
            .filter(|a| a.starts_with("boot-wake:"))
            .collect()
    }

    /// The report's wake lines, from `叫醒後有動` to the line before `失敗`.
    #[cfg(target_os = "linux")]
    fn wake_lines(body: &str) -> &str {
        let from = body.find("叫醒後有動").expect(body);
        let to = body.find("\n失敗").expect(body);
        &body[from..to]
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_restored_row_is_typed_the_boot_text_once_and_a_claude_seen_busy_has_moved() {
        let h = H::new();
        watched(&h);
        let (claude, pane) = restored(&h, "bsr");
        works_after(&h, 1, "bsr", claude);
        // as the keys go: the boot is marked done already, and the lock is still held
        let seen = Rc::new(Cell::new((false, false)));
        let (at, marker, lock) = (
            Rc::clone(&seen),
            h.marker(),
            h.runtime().join("claudecat").join(LOCK_FILE),
        );
        after_press(&h, 0, move |_| {
            at.set((marker.exists(), take_lock(&lock).unwrap().is_none()));
        });
        // the row's own nudge is not what a boot types
        let (code, said) = boot(&h, vec![wake_cells("bsr", Some("my own"), Some(NOTIFY))]);
        assert_eq!(code, 0, "{said:?}");
        let text = boot_text(&h, "請讀板");
        assert_eq!(h.w.sent(), [(pane, text.clone())]);
        assert_eq!(h.w.keys(), [format!("type {text}"), "Enter".to_owned()]);
        assert!(h.w.guards().iter().all(|g| g.3 == "claude"));
        assert_eq!(seen.get(), (true, true));
        assert_eq!(marked(&h), ["bsr"]);
        let body = &posted(&h)[0].2;
        assert!(
            body.contains("\n接回：bsr\n叫醒後有動：bsr\n叫醒後沒動：無\n沒有叫醒：無\n失敗："),
            "{body}"
        );
        assert!(!body.contains("已恢復"), "{body}");
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        assert_eq!(boot_actions(&h), ["boot-wake:woken", "boot-wake:moved"]);
        // the pane set's stable wait and the typing's waits (the idle-confirm interval, the
        // settle after the typing and one confirm poll), then the claude's own moved window
        // to its deadline: `busy` with a readable transcript and no line yet is not decided
        // at once, so the whole window is waited out before it is movement
        assert_eq!(waited(&h), 5 + 2 + 1 + 1 + 120);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_boot_text_names_the_rows_board_and_carries_the_afk_sentence() {
        let h = H::new();
        let (claude, pane) = restored(&h, "bsr");
        works_after(&h, 1, "bsr", claude);
        let since = rfc3339_utc(h.now.get() - 3600);
        *h.supervisor.borrow_mut() = crate::fleet_afk::Supervisor::Afk {
            since: since.clone(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        let (code, said) = boot(&h, vec![board_cells("bsr", "aib:claude-code:catgpu")]);
        assert_eq!(code, 0, "{said:?}");
        let text = format!(
            "{} （監督 AFK，自 {}，自己決定，不行就放 cort question，不要停下來等）",
            boot_text(&h, "請讀 claude-code 板給 catgpu 的訊息"),
            crate::fleet_afk::local_hhmm(&since)
        );
        assert_eq!(h.w.sent(), [(pane, text)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_disabled_a_held_and_a_failed_row_get_no_key() {
        let off = |row: Vec<Value>| with(row, 8, json!({"type": "integer", "value": "0"}));
        let h = H::new();
        restored(&h, "off");
        restored(&h, "kept");
        h.w.flag("kept", |p| p.held = true);
        // `bad` never starts: `never_spawns` is set
        let rows = || {
            vec![
                off(telling("off", NOTIFY)),
                telling("kept", NOTIFY),
                telling("bad", NOTIFY),
            ]
        };
        h.push(rows());
        h.push(rows());
        let (code, said) = boot(&h, rows());
        assert_eq!(code, 1, "{said:?}");
        assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
        assert!(marked(&h).is_empty());
        assert_eq!(
            wake_lines(&one_post(&h)),
            "叫醒後有動：無\n叫醒後沒動：無\n沒有叫醒：\n  kept: session 被 --hold"
        );
        // a disabled row that ensure was asked to handle is checked, and still not woken
        let h = H::new();
        restored(&h, "off");
        h.push(vec![off(telling("off", NOTIFY))]);
        let (code, said) = h.run(&Opts {
            include_disabled: true,
            ..booting()
        });
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
        assert_eq!(
            wake_lines(&one_post(&h)),
            "叫醒後有動：無\n叫醒後沒動：無\n沒有叫醒：\n  off: 列停用中"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_wakes_once_and_the_next_boot_wakes_again() {
        let h = H::new();
        watched(&h);
        let (claude, _) = restored(&h, "bsr");
        works_after(&h, 1, "bsr", claude);
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(h.w.keys().len(), 2);
        status_is(&h.home(), "bsr", claude, "idle");
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(h.w.keys().len(), 2, "a second --boot of the same boot");
        // seen moving in the first run, its own mark says so here too
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：bsr\n叫醒後沒動：無\n沒有叫醒：無"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        h.push(vec![telling("bsr", NOTIFY)]);
        h.run(&Opts {
            new_boot: true,
            ..booting()
        });
        assert_eq!(h.w.sent().len(), 2, "another boot: woken again");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_crash_after_the_mark_types_no_second_time_and_an_unwritable_state_types_nothing() {
        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        h.push(vec![telling("bsr", NOTIFY)]);
        let (code, said) = h.run(&Opts {
            crash: true,
            ..booting()
        });
        assert_eq!(code, CRASHED, "{said:?}");
        assert_eq!(marked(&h), ["bsr"], "written down before the keys");
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
        // whether it was typed is not known: said so, and not as a session that was woken
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 這次開機已經叫醒過，但沒有確認送出；不重打\n沒有叫醒：無"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));

        let h = H::new();
        restored(&h, "bsr");
        fs::create_dir_all(h.paths(&Opts::default()).state()).unwrap();
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
        assert_eq!(
            wake_lines(&one_post(&h)),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 沒有打字：狀態檔寫不進去\n沒有叫醒：無"
        );
        assert_eq!(boot_actions(&h), ["boot-wake:skip:state-unwritable"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_boot_after_a_not_submitted_wake_retypes_nothing_and_says_not_confirmed() {
        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        h.w.swallow_enter.set(true);
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(boot_actions(&h), ["boot-wake:not-submitted"]);
        let keys = h.w.keys().len();
        assert!(keeps_a_boot_text(&h), "the text may still be in the box");
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(
            h.w.keys().len(),
            keys,
            "a second --boot types nothing again"
        );
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 這次開機已經叫醒過，但沒有確認送出；不重打\n沒有叫醒：無"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_seen_moving_with_its_text_still_kept_is_moved_on_the_second_boot() {
        let h = H::new();
        watched(&h);
        let (claude, _) = restored(&h, "bsr");
        // busy from remote input right after the text went in: no Enter is pressed into it,
        // the text stays kept, and the claude is seen moving all the same
        works_after(&h, 0, "bsr", claude);
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(h.w.sent().len(), 1);
        assert_eq!(h.w.keys().len(), 1, "the text, no Enter: {:?}", h.w.keys());
        assert!(
            keeps_a_boot_text(&h),
            "boot_left is not dropped on movement"
        );
        assert!(
            StateFile::read(&h.paths(&Opts::default()).state())
                .unwrap()
                .boot_moved
                .contains("bsr"),
            "its own seen-moving mark is written"
        );
        assert!(posted(&h)[0].2.contains("\n叫醒後有動：bsr\n"));
        let sends = fs::read_to_string(h.paths(&Opts::default()).wake_sends()).unwrap();
        assert!(
            sends.contains("\"wake\":\"boot\"") && sends.contains("\"outcome\":\"given-up\""),
            "{sends}"
        );
        status_is(&h.home(), "bsr", claude, "idle");
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(h.w.keys().len(), 1, "a second --boot types nothing again");
        // moved by its own mark, not "not confirmed" by the text still kept
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：bsr\n叫醒後沒動：無\n沒有叫醒：無"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        assert!(
            keeps_a_boot_text(&h),
            "still kept: the text may still be in the box"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_run_started_more_than_the_limit_after_the_boot_types_nothing() {
        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        // the run starts more than an hour after this boot: its text would say the machine
        // has just restarted, so nothing is typed, no mark is written, and `ok` stays
        minutes(&h, 61);
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
        assert!(marked(&h).is_empty(), "no mark is written");
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：無\n沒有叫醒：\n  bsr: 這次開機已經很久了，不叫醒"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        assert_eq!(boot_actions(&h), ["boot-wake:skip:too-late"]);
        // within the limit: typed as before
        let h = H::new();
        watched(&h);
        let (claude, _) = restored(&h, "bsr");
        works_after(&h, 1, "bsr", claude);
        minutes(&h, 30);
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(h.w.sent().len(), 1);
        assert!(posted(&h)[0].2.contains("\n叫醒後有動：bsr\n"));
    }

    #[test]
    fn a_state_file_from_before_the_boot_wake_reads_and_one_with_no_mark_is_written_as_before() {
        let old: StateFile = serde_json::from_str(r#"{"boot":"b","rows":{}}"#).unwrap();
        assert!(old.boot_woken.is_empty() && old.boot_left.is_empty() && old.boot_moved.is_empty());
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"boot":"b","rows":{}}"#
        );
        // a file holding the removed `boot_refused` field still loads (it is simply not read)
        let kept: StateFile = serde_json::from_str(
            r#"{"boot":"b","rows":{},"boot_refused":{"bsr":{"claude":{"pid":7,"start":null},"error":"rate_limit","resets_at":1798765432,"nudge":"x","transcript_path":"/nowhere","transcript_offset":12}}}"#,
        )
        .unwrap();
        assert_eq!(kept.boot, "b");
        assert_eq!(
            serde_json::to_string(&kept).unwrap(),
            r#"{"boot":"b","rows":{}}"#,
            "the removed field is not written back"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_assistant_line_is_movement_and_an_old_or_a_failed_one_is_not() {
        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        let home = h.home();
        after_press(&h, 1, move |_| {
            transcript_gains(&home, "bsr", &answer_line("new"));
        });
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert!(posted(&h)[0].2.contains("\n叫醒後有動：bsr\n"), "{said:?}");
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        // an answer that was there before the keys, and a failed call after them: not movement
        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        transcript_gains(&h.home(), "bsr", &answer_line("old"));
        let home = h.home();
        after_press(&h, 1, move |_| {
            transcript_gains(&home, "bsr", &api_error_line("a-1"));
        });
        boot(&h, vec![telling("bsr", NOTIFY)]);
        // the failed call alone is a refusal, not the old "no movement": its line carries
        // no error word, so the report names no error
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 叫醒了，但 claude 回 API 錯誤（API 錯誤）\n沒有叫醒：無"
        );
        assert!(!posted(&h)[0].2.contains("SECRET-TRANSCRIPT-TEXT"));
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
        assert_eq!(
            boot_actions(&h),
            ["boot-wake:woken", "boot-wake:refused:API 錯誤"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn busy_then_a_rate_limit_line_is_refused_not_moved_and_the_reset_is_reported() {
        let h = H::new();
        watched(&h);
        let (claude, _) = restored(&h, "bsr");
        let resets_at = h.now.get() + 1800;
        busy_then_line(&h, "bsr", claude, rate_limit_line("r-1", Some(resets_at)));
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        let clock = crate::fleet_afk::local_hhmm(&rfc3339_utc(resets_at));
        let same_day = crate::fleet_report::local_time(h.now.get()).get(..10)
            == crate::fleet_report::local_time(resets_at).get(..10);
        let words = if same_day {
            format!("叫醒了，但額度用完，{clock} 重置")
        } else {
            format!(
                "叫醒了，但額度用完，{} {clock} 重置",
                crate::fleet_report::local_time(resets_at)
                    .get(..10)
                    .unwrap()
            )
        };
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            format!("叫醒後有動：無\n叫醒後沒動：\n  bsr: {words}\n沒有叫醒：無")
        );
        assert!(!posted(&h)[0].2.contains("SECRET-TRANSCRIPT-TEXT"));
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
        assert_eq!(
            boot_actions(&h),
            ["boot-wake:woken", "boot-wake:refused:rate_limit"]
        );
        let state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert!(!state.boot_moved.contains("bsr"), "not moved");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn busy_then_other_refusals_are_refused_with_their_words() {
        for (line, words, logged) in [
            (
                auth_failed_line("a-1"),
                "叫醒了，但 claude 回 API 錯誤（authentication_failed）",
                "boot-wake:refused:authentication_failed",
            ),
            (
                rate_limit_line("r-1", None),
                "叫醒了，但額度用完，重置時間不明",
                "boot-wake:refused:rate_limit",
            ),
        ] {
            let h = H::new();
            watched(&h);
            let (claude, _) = restored(&h, "bsr");
            busy_then_line(&h, "bsr", claude, line);
            let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
            assert_eq!(code, 0, "{said:?}");
            assert_eq!(
                wake_lines(&posted(&h)[0].2),
                format!("叫醒後有動：無\n叫醒後沒動：\n  bsr: {words}\n沒有叫醒：無")
            );
            assert!(!posted(&h)[0].2.contains("SECRET-TRANSCRIPT-TEXT"));
            assert_eq!(watcher_line(&h), first_line(&h, "partial"));
            assert_eq!(boot_actions(&h), ["boot-wake:woken", logged]);
            let state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
            assert!(!state.boot_moved.contains("bsr"), "not moved");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_line_after_a_rate_limit_error_is_moved() {
        let h = H::new();
        watched(&h);
        let (claude, _) = restored(&h, "bsr");
        busy_then_line(
            &h,
            "bsr",
            claude,
            rate_limit_line("r-1", Some(h.now.get() + 1800)),
        );
        // the retry answers: a real line after the error, at the reading after busy saw it
        let home = h.home();
        let readings = Cell::new(0);
        let marker = h.marker();
        let uuid_home = home.clone();
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |_| {
            if !marker.exists() {
                return;
            }
            let slug: String = format!("{uuid_home}/bsr")
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let text = fs::read_to_string(
                Path::new(&uuid_home).join(format!(".claude/projects/{slug}/s1.jsonl")),
            )
            .unwrap_or_default();
            if text.contains("r-1") {
                readings.set(readings.get() + 1);
                if readings.get() == 3 {
                    status_is(&uuid_home, "bsr", claude, "idle");
                    transcript_gains(&uuid_home, "bsr", &answer_line("a-real"));
                }
            }
        }));
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert!(posted(&h)[0].2.contains("\n叫醒後有動：bsr\n"), "{said:?}");
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        assert_eq!(boot_actions(&h), ["boot-wake:woken", "boot-wake:moved"]);
        let state = StateFile::read(&h.paths(&Opts::default()).state()).unwrap();
        assert!(state.boot_moved.contains("bsr"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_wake_refused_by_the_quota_is_woken_by_an_ordinary_ensure_only_after_the_reset() {
        let h = H::new();
        let (_, _, resets_at) = refused_boot(&h);
        let keys = h.w.keys();
        // before the reset: an ordinary ensure types nothing -- the quota is still used up, so
        // the ordinary stuck wake waits for the reset instead of spending a try on a refusal;
        // the episode is made, but nothing is counted and nobody is told
        let (code, said) = wake_run(&h, telling("bsr", NOTIFY));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.keys(), keys, "before resetsAt");
        assert!(
            wake_actions(&h)
                .last()
                .unwrap()
                .starts_with("skip:quota-until-"),
            "{:?}",
            wake_actions(&h)
        );
        let ep = wake_state(&h).episode.expect("the episode is still made");
        assert_eq!((ep.wakes, ep.gave_up, ep.notified_at), (0, false, None));
        // at the reset: the ordinary stuck wake (the row's own nudge, not the boot text) types
        // exactly one nudge, and counts it
        minutes(&h, 31);
        assert!(h.now.get() >= resets_at);
        let sent_before = h.w.sent().len();
        let (code, said) = wake_run(&h, telling("bsr", NOTIFY));
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), sent_before + 1, "exactly one nudge");
        assert_eq!(h.w.sent().last().unwrap().1, DEFAULT_NUDGE);
        assert_eq!(
            h.w.keys()[keys.len()..],
            [format!("type {DEFAULT_NUDGE}"), "Enter".to_owned()]
        );
        assert_eq!(wake_state(&h).episode.unwrap().wakes, 1);
        // and no second nudge inside the retry interval
        let keys_len = h.w.keys().len();
        wake_run(&h, telling("bsr", NOTIFY));
        assert_eq!(h.w.keys().len(), keys_len);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn each_session_has_its_own_moved_deadline_from_its_own_submission() {
        let h = H::new();
        watched(&h);
        restored(&h, "early");
        let (late, _) = restored(&h, "late");
        status_is(&h.home(), "late", late, "busy");
        // `early` is submitted at once, `late` comes to its prompt half a minute on. Then
        // both answer at one moment: after the window of `early` closed, inside `late`'s
        let sent = Rc::new(Cell::new(None));
        let (at, clock) = (Rc::clone(&sent), Rc::clone(&h.clock.0));
        after_press(&h, 1, move |_| at.set(Some(clock.get())));
        let (clock, home) = (Rc::clone(&h.clock.0), h.home());
        let (prompted, answered) = (Cell::new(false), Cell::new(false));
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |_| {
            let Some(sent) = sent.get() else {
                return;
            };
            if clock.get() >= sent + 30 && !prompted.replace(true) {
                status_is(&home, "late", late, "idle");
            }
            if clock.get() >= sent + 130 && !answered.replace(true) {
                transcript_gains(&home, "early", &answer_line("e"));
                transcript_gains(&home, "late", &answer_line("l"));
            }
        }));
        let (code, said) = boot(&h, vec![telling("early", NOTIFY), telling("late", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent().len(), 2, "{said:?}");
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：late\n叫醒後沒動：\n  early: 已送出，2 分鐘內沒有動靜\n沒有叫醒：無"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_boot_does_not_call_a_refused_session_ok() {
        let h = H::new();
        refused_boot(&h);
        let keys = h.w.keys();
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.keys(), keys, "nothing is typed again");
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 這次開機已經送過叫醒字句，結果沒有再讀一次\n沒有叫醒：無"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_screen_that_changes_while_status_and_transcript_do_not_has_not_moved() {
        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        h.w.enter_works_on_screen.set(true);
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "the exit code is not changed: {said:?}");
        let body = &posted(&h)[0].2;
        assert_eq!(
            wake_lines(body),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 已送出，2 分鐘內沒有動靜\n沒有叫醒：無"
        );
        assert!(!body.contains("esc to interrupt"), "{body}");
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
        assert_eq!(
            boot_actions(&h),
            ["boot-wake:woken", "boot-wake:no-movement"]
        );
        assert_eq!(waited(&h), 5 + 2 + 1 + 1 + 120);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_nudge_not_submitted_and_a_claude_gone_after_it_are_said_as_that() {
        let h = H::new();
        restored(&h, "bsr");
        h.w.swallow_enter.set(true);
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(
            wake_lines(&one_post(&h)),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: not-submitted（字打了，Enter 沒被收）\n沒有叫醒：無"
        );
        assert_eq!(marked(&h), ["bsr"], "keys went");
        assert_eq!(boot_actions(&h), ["boot-wake:not-submitted"]);

        let h = H::new();
        let (claude, _) = restored(&h, "bsr");
        after_press(&h, 1, move |w| w.kill(claude));
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(
            wake_lines(&one_post(&h)),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 無法判斷\n沒有叫醒：無"
        );
        assert_eq!(
            waited(&h),
            5 + 2 + 1 + 1,
            "a claude that is gone is not waited for"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_not_yet_at_its_prompt_is_waited_for() {
        let h = H::new();
        let (claude, pane) = restored(&h, "bsr");
        status_is(&h.home(), "bsr", claude, "busy");
        // at the prompt at the third reading after the boot was marked done
        let (home, marker, readings) = (h.home(), h.marker(), Cell::new(0));
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |_| {
            if marker.exists() {
                readings.set(readings.get() + 1);
                if readings.get() == 3 {
                    status_is(&home, "bsr", claude, "idle");
                }
            }
        }));
        works_after(&h, 1, "bsr", claude);
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert_eq!(h.w.sent(), [(pane, boot_text(&h, "請讀板"))]);
        assert!(posted(&h)[0].2.contains("\n叫醒後有動：bsr\n"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claudes_never_at_their_prompts_share_one_wait_and_so_do_the_ones_that_do_not_move() {
        let names = ["a", "b", "c"];
        let rows = || names.map(|s| telling(s, NOTIFY)).to_vec();
        let h = H::new();
        watched(&h);
        for s in names {
            let (claude, _) = restored(&h, s);
            status_is(&h.home(), s, claude, "waiting");
        }
        let (code, said) = boot(&h, rows());
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty());
        assert_eq!(waited(&h), 5 + 60, "not 60 for each");
        let why = "沒有打字：claude 一直沒回到提示字元";
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            format!(
                "叫醒後有動：無\n叫醒後沒動：\n  a: {why}\n  b: {why}\n  c: {why}\n沒有叫醒：無"
            )
        );
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
        assert!(marked(&h).is_empty());

        let h = H::new();
        for s in names {
            restored(&h, s);
        }
        boot(&h, rows());
        assert_eq!(h.w.sent().len(), 3);
        // each typing waits idle-confirm 2 + settle 1 + one confirm poll 1; then one moved
        // window from the last submission (the windows overlap), not 120 for each
        assert_eq!(waited(&h), 5 + 3 * 4 + 120, "not 120 for each");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_still_busy_at_the_end_of_the_wait_is_working_and_no_problem() {
        let h = H::new();
        watched(&h);
        let (claude, _) = restored(&h, "bsr");
        status_is(&h.home(), "bsr", claude, "busy");
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert!(h.w.keys().is_empty());
        assert_eq!(waited(&h), 5 + 60, "it may still come to its prompt");
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：無\n沒有叫醒：\n  bsr: 正在工作"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        assert_eq!(boot_actions(&h), ["boot-wake:skip:not-idle (busy)"]);
        assert!(marked(&h).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn any_other_status_that_never_came_to_the_prompt_is_a_problem_and_logged() {
        let why = "叫醒後有動：無\n叫醒後沒動：\n  bsr: 沒有打字：claude 一直沒回到提示字元\n沒有叫醒：無";
        for (status, logged) in [
            (Some("waiting"), "waiting"),
            (Some("frobnicate"), "frobnicate"),
            // no pid file of its own: it cannot be told
            (None, "cannot be told"),
        ] {
            let h = H::new();
            watched(&h);
            let (claude, _) = restored(&h, "bsr");
            // busy first: the last reading is what counts
            status_is(&h.home(), "bsr", claude, "busy");
            let (home, marker, readings) = (h.home(), h.marker(), Cell::new(0));
            *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |_| {
                if marker.exists() {
                    readings.set(readings.get() + 1);
                    if readings.get() == 3 {
                        match status {
                            Some(status) => status_is(&home, "bsr", claude, status),
                            None => fs::remove_file(
                                Path::new(&home).join(format!(".claude/sessions/{claude}.json")),
                            )
                            .unwrap(),
                        }
                    }
                }
            }));
            boot(&h, vec![telling("bsr", NOTIFY)]);
            assert!(h.w.keys().is_empty());
            assert_eq!(wake_lines(&posted(&h)[0].2), why, "{logged}");
            assert_eq!(watcher_line(&h), first_line(&h, "partial"));
            assert_eq!(
                boot_actions(&h),
                [format!("boot-wake:skip:not-idle ({logged})")]
            );
        }
    }

    /// A boot whose text was typed and its Enters not taken: the claude's pid, the text, and
    /// the box as the boot left it.
    #[cfg(target_os = "linux")]
    fn left_in_the_box(h: &H, row: Vec<Value>) -> (u32, String) {
        let (claude, _) = restored(h, "bsr");
        h.w.swallow_enter.set(true);
        boot(h, vec![row]);
        assert_eq!(boot_actions(h), ["boot-wake:not-submitted"]);
        let text = h.w.sent()[0].1.clone();
        assert_eq!(h.w.input.borrow().as_slice(), std::slice::from_ref(&text));
        h.w.swallow_enter.set(false);
        (claude, text)
    }

    /// The claude stops after a compaction: a stuck wake is due.
    #[cfg(target_os = "linux")]
    fn stops(h: &H, claude: u32) {
        claude_files(
            h,
            claude,
            "idle",
            &format!("{}/bsr", h.home()),
            &[compact_line(h, "c-1", 60)],
        );
    }

    /// Whether the state file still keeps a boot text as maybe in a box.
    #[cfg(target_os = "linux")]
    fn keeps_a_boot_text(h: &H) -> bool {
        fs::read_to_string(h.paths(&Opts::default()).state())
            .unwrap()
            .contains("\"boot_left\"")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_text_left_in_the_box_is_cleared_by_a_stuck_wake() {
        let h = H::new();
        let row = || wake_cells("bsr", None, Some(NOTIFY));
        let (claude, _) = left_in_the_box(&h, row());
        assert!(keeps_a_boot_text(&h));
        stops(&h, claude);
        let before = h.w.keys().len();
        wake_run(&h, row());
        assert_eq!(
            h.w.keys()[before..],
            ["C-u".to_owned(), typed(DEFAULT_NUDGE), "Enter".to_owned()]
        );
        assert_eq!(wake_actions(&h).last().map(String::as_str), Some(WOKEN));
        assert!(!keeps_a_boot_text(&h));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_text_left_in_the_box_is_cleared_by_a_board_wake() {
        let h = H::new();
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        left_in_the_box(&h, row());
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        let before = h.w.keys().len();
        wake_run(&h, row());
        assert_eq!(
            h.w.keys()[before..],
            [
                "C-u".to_owned(),
                typed(&board_nudge(101, "catgpu")),
                "Enter".to_owned()
            ]
        );
        assert!(!keeps_a_boot_text(&h));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_text_wrapped_over_lines_is_cleared_line_by_line() {
        let h = H::new();
        let row = || wake_cells("bsr", None, None);
        let (claude, text) = left_in_the_box(&h, row());
        // as a narrow box shows it: C-u takes one line, and what is left is the start of it
        let at = text.char_indices().nth(30).unwrap().0;
        *h.w.input.borrow_mut() = vec![text[..at].to_owned(), text[at..].to_owned()];
        stops(&h, claude);
        let before = h.w.keys().len();
        wake_run(&h, row());
        assert_eq!(
            h.w.keys()[before..],
            [
                "C-u".to_owned(),
                "C-u".to_owned(),
                "C-u".to_owned(),
                typed(DEFAULT_NUDGE),
                "Enter".to_owned()
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_text_with_a_persons_words_is_a_draft_and_is_kept_in_mind() {
        let h = H::new();
        let row = || board_cells("bsr", "aib:claude-code:catgpu");
        board_reply(&h, vec![board_msg(100, "a@b", "other")]);
        let (claude, text) = left_in_the_box(&h, row());
        let both = format!("{text} and my words");
        *h.w.input.borrow_mut() = vec![both.clone()];
        let before = h.w.keys().len();
        board_reply(&h, vec![board_msg(101, "a@b", "catgpu")]);
        wake_run(&h, row());
        stops(&h, claude);
        wake_run(&h, row());
        assert_eq!(h.w.keys().len(), before, "no key into a person's draft");
        assert_eq!(*h.w.input.borrow(), [both]);
        assert_eq!(
            wake_actions(&h).last().map(String::as_str),
            Some("skip:input-has-draft")
        );
        // the person takes their words out again: the text alone is claudecat's own still
        *h.w.input.borrow_mut() = vec![text];
        wake_run(&h, row());
        assert_eq!(
            h.w.keys()[before..],
            ["C-u".to_owned(), typed(DEFAULT_NUDGE), "Enter".to_owned()]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_text_once_seen_gone_from_the_box_is_forgotten() {
        let h = H::new();
        let row = || wake_cells("bsr", None, None);
        let (claude, text) = left_in_the_box(&h, row());
        draft_appears(&h.w);
        stops(&h, claude);
        wake_run(&h, row());
        assert!(!keeps_a_boot_text(&h));
        // the same words again are somebody else's by now
        *h.w.input.borrow_mut() = vec![text];
        let before = h.w.keys().len();
        wake_run(&h, row());
        assert_eq!(h.w.keys().len(), before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn two_copies_of_the_boot_text_are_a_persons_draft() {
        let h = H::new();
        let row = || wake_cells("bsr", None, None);
        let (claude, text) = left_in_the_box(&h, row());
        // the boot text twice: only the exact one copy is claudecat's to clear, the second
        // copy is not cleared over
        *h.w.input.borrow_mut() = vec![text.clone(), text.clone()];
        stops(&h, claude);
        let before = h.w.keys().len();
        wake_run(&h, row());
        assert_eq!(h.w.keys().len(), before, "no key into two copies");
        assert_eq!(
            wake_actions(&h).last().map(String::as_str),
            Some("skip:input-has-draft")
        );
        // the exact one copy alone is still cleared by the next wake
        *h.w.input.borrow_mut() = vec![text];
        wake_run(&h, row());
        assert_eq!(
            h.w.keys()[before..],
            ["C-u".to_owned(), typed(DEFAULT_NUDGE), "Enter".to_owned()]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_replaced_between_the_boot_text_and_its_enter_gets_no_enter() {
        let h = H::new();
        watched(&h);
        let (claude, pane) = restored(&h, "bsr");
        start_is(&h.w, claude, 111);
        // the text is typed (press 0); before its Enter another claude is at the prompt in
        // the same pane, the old one's stale pid file still idle
        after_press(&h, 0, replace_claude(&h, &pane, "bsr", claude));
        boot(&h, vec![telling("bsr", NOTIFY)]);
        let text = boot_text(&h, "請讀板");
        assert_eq!(
            h.w.keys(),
            [format!("type {text}")],
            "the text, and no Enter"
        );
        assert_eq!(
            boot_actions(&h),
            ["boot-wake:skip:changed-mid-wake", "boot-wake:cannot-tell"]
        );
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 無法判斷\n沒有叫醒：無"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pid_taken_by_another_claude_gets_no_enter() {
        let h = H::new();
        let (claude, _) = restored(&h, "bsr");
        start_is(&h.w, claude, 111);
        after_press(&h, 0, move |w| start_is(w, claude, 222));
        boot(&h, vec![telling("bsr", NOTIFY)]);
        let text = boot_text(&h, "請讀板");
        assert_eq!(
            h.w.keys(),
            [format!("type {text}")],
            "the text, and no Enter"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claude_that_moves_and_is_idle_again_while_another_is_waited_for_has_moved() {
        let h = H::new();
        watched(&h);
        let (fast, _) = restored(&h, "fast");
        let (slow, _) = restored(&h, "slow");
        status_is(&h.home(), "slow", slow, "waiting");
        // readings of the tree after the boot was marked done: `fast` goes busy for a few of
        // them while `slow` is still waited for, then is idle again, and only then does `slow`
        // come to its prompt -- busy seen only after that wait would see `fast` idle again
        let (home, marker, readings) = (h.home(), h.marker(), Cell::new(0));
        *h.w.at_snapshot.borrow_mut() = Some(Box::new(move |_| {
            if marker.exists() {
                readings.set(readings.get() + 1);
                match readings.get() {
                    12 => status_is(&home, "fast", fast, "busy"),
                    16 => {
                        status_is(&home, "fast", fast, "idle");
                        status_is(&home, "slow", slow, "idle");
                    }
                    _ => {}
                }
            }
        }));
        boot(&h, vec![telling("fast", NOTIFY), telling("slow", NOTIFY)]);
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：fast\n叫醒後沒動：\n  slow: 已送出，2 分鐘內沒有動靜\n沒有叫醒：無"
        );
        // `fast` was seen busy with a readable transcript and no line: not decided until
        // its own deadline, which is before `slow`'s (it was submitted first)
        assert_eq!(
            boot_actions(&h),
            [
                "boot-wake:woken",
                "boot-wake:woken",
                "boot-wake:moved",
                "boot-wake:no-movement"
            ]
        );
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_boot_wake_stopped_half_way_keeps_its_text_and_one_submitted_or_untyped_does_not() {
        // the Enter is refused: the text is in the box
        let h = H::new();
        let row = || wake_cells("bsr", None, None);
        let (claude, _) = restored(&h, "bsr");
        h.w.refuse_press.set(Some(1));
        boot(&h, vec![row()]);
        assert!(keeps_a_boot_text(&h));
        h.w.refuse_press.set(None);
        stops(&h, claude);
        wake_run(&h, row());
        assert_eq!(h.w.keys().last().map(String::as_str), Some("Enter"));
        assert_eq!(wake_actions(&h).last().map(String::as_str), Some(WOKEN));

        let h = H::new();
        let (claude, _) = restored(&h, "bsr");
        works_after(&h, 1, "bsr", claude);
        boot(&h, vec![row()]);
        assert!(!keeps_a_boot_text(&h), "submitted");

        let h = H::new();
        restored(&h, "bsr");
        h.w.refuse_press.set(Some(0));
        boot(&h, vec![row()]);
        assert!(h.w.keys().is_empty());
        assert!(!keeps_a_boot_text(&h), "no key went");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_attended_session_is_left_alone_and_a_draft_is_never_typed_over() {
        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        h.w.client("bsr", h.now.get());
        boot(&h, vec![telling("bsr", NOTIFY)]);
        assert!(h.w.keys().is_empty());
        assert_eq!(
            wake_lines(&posted(&h)[0].2),
            "叫醒後有動：無\n叫醒後沒動：無\n沒有叫醒：\n  bsr: 有人在用"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "ok"));
        assert_eq!(boot_actions(&h), ["boot-wake:skip:attended"]);
        assert_eq!(waited(&h), 5, "a person at it is not waited for");

        let h = H::new();
        watched(&h);
        restored(&h, "bsr");
        draft_appears(&h.w);
        let (code, said) = boot(&h, vec![telling("bsr", NOTIFY)]);
        assert_eq!(code, 0, "{said:?}");
        assert!(h.w.keys().is_empty());
        let body = &posted(&h)[0].2;
        assert_eq!(
            wake_lines(body),
            "叫醒後有動：無\n叫醒後沒動：\n  bsr: 沒有打字：輸入框裡有沒送出的字\n沒有叫醒：無"
        );
        assert_eq!(watcher_line(&h), first_line(&h, "partial"));
        assert!(marked(&h).is_empty(), "no key went: the mark is taken back");
        let log = fs::read_to_string(h.paths(&Opts::default()).log()).unwrap();
        assert!(!log.contains("SECRET") && !body.contains("SECRET"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_whose_claude_cannot_be_told_apart_or_is_in_another_window_is_not_typed() {
        // two claudes in the row's window: which one is the row's is not guessed
        let h = H::new();
        h.w.server.set(true);
        h.boot_wakes.set(true);
        let shell = h.w.pane("duo", "one", "zsh", None);
        for dir in ["/one", "/two"] {
            h.w.prog(shell, "claude", Some(dir));
        }
        boot(&h, vec![with(telling("duo", NOTIFY), 2, text("one"))]);
        assert!(h.w.keys().is_empty());
        assert_eq!(
            wake_lines(&one_post(&h)),
            "叫醒後有動：無\n叫醒後沒動：\n  duo/one: 沒有打字：session 裡不只一個 claude，分不出是哪一個\n沒有叫醒：無"
        );
        // one claude, in a window the row does not name: that window is not the row's
        // `claude`, which is not there, so ensure judges the row running-elsewhere — not
        // ok — and the boot wake never selects it (its own window guard is left for what
        // changes between the check and the wake)
        let h = H::new();
        restored(&h, "bsr");
        boot(&h, vec![with(telling("bsr", NOTIFY), 2, text("claude"))]);
        assert!(h.w.keys().is_empty());
        assert_eq!(
            wake_lines(&one_post(&h)),
            "叫醒後有動：無\n叫醒後沒動：無\n沒有叫醒：無"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_regular_ensure_and_a_dry_run_never_boot_wake() {
        for o in [
            Opts::default(),
            Opts {
                dry_run: true,
                ..booting()
            },
        ] {
            let h = H::new();
            restored(&h, "bsr");
            h.push(vec![telling("bsr", NOTIFY)]);
            h.run(&o);
            assert!(h.w.keys().is_empty(), "{:?}", h.w.keys());
            assert!(marked(&h).is_empty());
            assert!(boot_actions(&h).is_empty());
        }
    }
}
