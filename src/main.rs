use claudecat::gate::{self, Kind};
use claudecat::memory_eval;

use clap::{Parser, Subcommand};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "claudecat",
    version = claudecat::VERSION_LINE,
    about = "ClaudeCat V3 — 重工的資源把關（gate）與各機器艦隊（fleet）"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

// Parsed once per run: `fleet sessions set`, the largest variant (it grew with --squad and
// --flagship), costs a few hundred bytes of stack, and boxing it would only reshape the parsing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Commands {
    /// Check whether a heavy task may start
    Gate {
        #[command(subcommand)]
        action: GateAction,
    },
    /// Fleet reports and 旗艦交接 (fleet coordinator transfer --squad NAME --to HOST/SESSION)
    Fleet {
        #[command(subcommand)]
        action: Option<FleetAction>,
        #[arg(long)]
        json: bool,
    },
    /// Show machine resources, gate run holders, compilers, and orphan brokers
    Status {
        #[arg(long)]
        json: bool,
    },
    /// 查詢或記錄有來源的專案記憶；使用 Turso Database 同步
    #[command(
        after_help = "其餘子指令（configure、record、recall、status、sync 等）原樣轉交給 cort；用法見 `cort memory --help`。"
    )]
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
}

// The same as `Commands`: `sessions set` grew again (--nudge, --notify, --wake-on, --group,
// --aib-alias), and it is
// parsed once.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum FleetAction {
    /// Deploy a clean claudecat main commit, preview unless --apply
    Rollout(claudecat::fleet_ops::Rollout),
    /// Open a right-hand tmux pane for a reviewed script, with interactive sudo
    Sudo(claudecat::fleet_ops::Sudo),
    /// Inspect current SSH connectivity, listener, guard and alerts
    #[command(subcommand)]
    Ssh(claudecat::fleet_ops::Ssh),
    /// Check the local session's AIB inbox or start a manual Codex with its own reader
    Inbox(claudecat::fleet_inbox::Inbox),
    /// Collect this machine's snapshot and upsert its row in Turso
    Push {
        /// HTTP timeout in seconds
        #[arg(long, default_value_t = claudecat::fleet_cmd::DEFAULT_TIMEOUT_SECS, hide = true)]
        timeout_secs: u64,
    },
    /// Hosts ordered by fitness for a new job (not blocked, most load headroom first, then most memory; no-route and stale hosts last)
    Pick {
        /// Deprecated, goes away in the next version. The runs to start there: gradle for build and test, other for dispatch and scripts. Sets what --need-mb and --need-load ask for
        #[arg(long, value_enum)]
        kind: Option<claudecat::fleet_view::Pool>,
        /// Memory the job needs, in MB
        #[arg(long)]
        need_mb: Option<u64>,
        /// Load, in cores, the job needs
        #[arg(long)]
        need_load: Option<f64>,
        /// Leave out the hosts there is no route to: not this machine and no usable row in `claudecat fleet hosts`
        #[arg(long)]
        routable: bool,
        /// Leave out the hosts whose report is older than CLAUDECAT_FLEET_STALE_MIN minutes (120 by default; any other value is an error)
        #[arg(long)]
        fresh: bool,
        /// Require each checkout
        #[arg(long)]
        checkout: Vec<String>,
        /// Require each declared capability
        #[arg(long)]
        cap: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Sessions each host should keep running (the desired state; `set` writes one)
    Sessions {
        #[command(subcommand)]
        action: Option<SessionsAction>,
        /// Only this host's sessions (`.` is this machine)
        #[arg(long)]
        host: Option<String>,
        /// Only this squad's sessions
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: Option<String>,
        /// Every column, not only what a person reads first
        #[arg(long, conflicts_with = "json")]
        wide: bool,
        #[arg(long)]
        json: bool,
    },
    /// How old a host's report may be before `fleet` and `fleet sessions` stop showing what it
    /// said as now: shown (the minutes in effect), set or removed
    ReportStaleMin {
        #[command(subcommand)]
        action: Option<ReportStaleMinAction>,
        #[arg(long)]
        json: bool,
    },
    /// Start the desired sessions this machine is missing and leave the rest alone; says what each row came to
    Ensure {
        /// Run by the boot unit: waits for the network and for tmux, and marks the boot done
        #[arg(long)]
        boot: bool,
        /// Say what each row would come to; no session is created, nothing is typed or written.
        /// Not with --hold, --release or --retry: those act, and a dry run acts on nothing
        #[arg(long, conflicts_with_all = ["hold", "release", "retry"])]
        dry_run: bool,
        /// Also the rows disabled with `sessions set --disable`
        #[arg(long)]
        include_disabled: bool,
        /// Stop starting a session automatically until `--release` lifts it
        #[arg(long)]
        hold: Option<String>,
        /// Lift a `--hold`
        #[arg(long)]
        release: Option<String>,
        /// Start a session again although it failed twice this boot
        #[arg(long)]
        retry: Option<String>,
        #[arg(long, hide = true)]
        confirm_timeout_secs: Option<u64>,
        #[arg(long, hide = true)]
        now: Option<u64>,
        #[arg(long, hide = true)]
        tmux_wait_secs: Option<u64>,
    },
    /// Run one patrol round: ask every host with enabled sessions to ensure them (this machine does its own here, the others over ssh); exit 1 when something is an error
    Patrol {
        #[command(subcommand)]
        action: Option<PatrolAction>,
    },
    /// The fleet's ssh public keys: each machine publishes its own, and lets one in only after
    /// trusting it here by its fingerprint (`trust`, then `sync`)
    Keys {
        #[command(subcommand)]
        action: Option<KeysAction>,
        #[arg(long)]
        json: bool,
    },
    /// How each host is reached, for commands run on it from another machine
    Hosts {
        #[command(subcommand)]
        action: Option<HostsAction>,
        #[arg(long)]
        json: bool,
    },
    /// What people call each machine: a nickname, shown beside its name in the `fleet` table
    Nick {
        #[command(subcommand)]
        action: Option<NickAction>,
        #[arg(long)]
        json: bool,
    },
    /// Hosts expected to be asleep: shown in the `fleet` table and `--json`, so a stale or
    /// unreachable report of such a host reads as asleep, not as a fault
    Asleep {
        #[command(subcommand)]
        action: Option<AsleepAction>,
        #[arg(long)]
        json: bool,
    },
    /// Keep WSL alive from the Windows side: a scheduled task at Windows' startup that holds one
    /// wsl.exe (WSL only)
    WslKeepalive {
        #[command(subcommand)]
        action: WslKeepaliveAction,
    },
    /// A machine allowed to sleep wakes itself on a schedule and does one ensure round
    /// (the setting from any machine; install/status/uninstall/round on the machine itself, WSL only)
    WakeTimer {
        #[command(subcommand)]
        action: WakeTimerAction,
    },
    /// Sync this machine's CLAUDE.md, fleet agents, CODER workflow and claudecat skills from the
    /// copies built into claudecat (settings, program state and hooks -- cort's --
    /// deliberately untouched)
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// The coordinator of a squad: its runbook, source health and open items, in Turso
    Coordinator {
        #[command(subcommand)]
        action: CoordinatorAction,
    },
    /// Track a cort target or apply it on this machine
    Cort(claudecat::fleet_cort::Rollout),
    /// Inspect or explicitly manage Codex defaults for the executing account
    CodexAccess(claudecat::fleet_codex::Access),
    /// Which squad looks after a project: shown, registered, or filled in from the session rows
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// The fleet's roles: a squad's captain, a host's coordinator and the steward
    Role {
        #[command(subcommand)]
        action: RoleAction,
    },
    /// Put a session in the squad that looks after its project
    Join {
        /// The project's directory; the current one when not given
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The session that joins (`.` as HOST is this machine)
        #[arg(long = "as", value_name = "HOST/SESSION")]
        owner: String,
        #[arg(long)]
        json: bool,
    },
    /// What a session is: its squad, the captain, its host's coordinator and the steward
    Whoami {
        /// The session asked about (`.` as HOST is this machine)
        #[arg(long = "as", value_name = "HOST/SESSION")]
        owner: String,
        #[arg(long)]
        json: bool,
    },
    /// The cort, codex, turso, wrangler and agy versions each machine reports, and whether codex,
    /// turso and wrangler are logged in
    #[command(args_conflicts_with_subcommands = true)]
    Tools {
        #[command(subcommand)]
        action: Option<claudecat::fleet_wrangler::Action>,
        /// Only this host's tools (`.` is this machine)
        #[arg(long)]
        host: Option<String>,
        /// Also probe the named host once over non-interactive ssh: can its tools be run
        /// there at all (needs `--host`; without this flag no ssh is made)
        #[arg(long)]
        check_ssh: bool,
        #[arg(long)]
        json: bool,
    },
}

// The same as `Commands`: `set` is the large variant, parsed once per run.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum SessionsAction {
    /// Create or replace one desired session (replacing every field of an existing row; to change some of them use `edit`)
    Set {
        /// Host the session runs on (`.` is this machine)
        host: String,
        /// tmux session name (1-64 of A-Z a-z 0-9 _ -)
        session: String,
        /// Working directory, as given (`~/` allowed)
        #[arg(long)]
        dir: String,
        /// Conversation name (1-128 characters, not starting with -)
        #[arg(long)]
        name: String,
        /// tmux window to type in (1-64 of A-Z a-z 0-9 _ -); the session's first window when not given
        #[arg(long)]
        window: Option<String>,
        /// continue: the project's latest conversation; new; resume: the conversation called NAME
        #[arg(long, value_enum, default_value = "continue")]
        start: claudecat::fleet_sessions::Start,
        /// Program started in the pane: a bare name, and one of the allowlist of the machine that runs it
        #[arg(long, default_value = "claude")]
        launcher: String,
        /// One flag of the launcher with its one value (`--remote-control finance-engineering`); repeat for each flag
        #[arg(long = "arg", num_args = 2, action = clap::ArgAction::Append, allow_hyphen_values = true)]
        args: Vec<String>,
        /// One environment variable for the launcher with its value (`CLAUDE_CONFIG_DIR=~/.claude-work`), the first `=` splits; repeat for each. Carried on the next start only, and only a key of the allowlist of the machine that runs it
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// The line typed to wake the session when it stops after a compaction or an API error (1-500 characters, no control character); without it the default line is typed
        #[arg(long, allow_hyphen_values = true)]
        nudge: Option<String>,
        /// Where the host tells that it could not wake the session: `aib:BOARD:TO` (each 1-64 of A-Z a-z 0-9 . _ , -); without it the failure is only logged
        #[arg(long, value_name = "aib:BOARD:TO")]
        notify: Option<String>,
        /// The board whose new messages addressed to the row wake its idle claude: `aib:BOARD:TO` (each 1-64 of A-Z a-z 0-9 . _ , -); without it no board is read for this row
        #[arg(long, value_name = "aib:BOARD:TO")]
        wake_on: Option<String>,
        /// The repo group the session also answers to on aib (1-32 of a-z 0-9 -, not starting with -); without it the row has none
        #[arg(long, value_name = "NAME")]
        group: Option<String>,
        /// A further aib name of the session (1-32 of A-Z a-z 0-9 -, not starting with -); repeat for each, the order is kept; without it the row has none
        #[arg(long = "aib-alias", value_name = "NAME")]
        aib_aliases: Vec<String>,
        /// Start the session only when there is something for it (a due reminder that names it, an unread dispatch on its --wake-on board, a claude that did not end properly), and close it once it said `fleet sessions done`
        #[arg(long)]
        on_demand: bool,
        /// Keep the row but do not start the session
        #[arg(long)]
        disable: bool,
        /// The squad the session sails in (1-32 of a-z 0-9 -); without it the row is in none
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: Option<String>,
        /// The row is its squad's flagship (one per squad); needs --squad
        #[arg(long, requires = "squad")]
        flagship: bool,
    },
    /// Change some fields of an existing session and keep the rest; the change is only shown unless --apply
    Edit {
        /// Host the session runs on (`.` is this machine)
        host: String,
        session: String,
        #[command(flatten)]
        edit: Box<claudecat::fleet_sessions_edit::Changes>,
    },
    /// Stop starting a session automatically (a session running now is not stopped)
    Rm {
        /// Host the session runs on (`.` is this machine)
        host: String,
        session: String,
    },
    /// Restart a session on this machine to apply its row as it stands now: exit its idle
    /// claude (`/exit`) and start it again through ensure; a busy claude or one with a
    /// dialog waiting is refused, with nothing typed
    Restart {
        /// Host the session runs on (`.` is this machine; another host is refused)
        host: String,
        session: String,
    },
    /// Say, from inside an on-demand session, that its work is done: the patrol closes it once
    /// it is idle, nobody uses it and nothing waits for it. Any new input takes this back
    Done {
        /// Take it back
        #[arg(long)]
        cancel: bool,
    },
    /// Run by the hooks of an on-demand session's claude; not to be typed
    #[command(hide = true)]
    Hook {
        dir: std::path::PathBuf,
        session: String,
    },
}

#[derive(Subcommand)]
enum ProjectAction {
    /// The project of a directory and the squad registered for it
    Show {
        /// The project's directory; the current one when not given
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Register a project to a squad (the first registration stands)
    Register {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The project key (`host/owner/repo`, or `dir:PATH`)
        #[arg(long, required_unless_present = "dir", conflicts_with = "dir")]
        project: Option<String>,
        /// The directory whose project is registered
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The session that registers (`.` as HOST is this machine)
        #[arg(
            long = "as",
            value_name = "HOST/SESSION",
            required_unless_present = "by",
            conflicts_with = "by"
        )]
        owner: Option<String>,
        /// The supervisor registers; needs --quote
        #[arg(long, value_parser = ["supervisor"], requires = "quote")]
        by: Option<String>,
        /// The supervisor's words
        #[arg(long, requires = "by")]
        quote: Option<String>,
        /// Write over another squad's registration (only with --by supervisor)
        #[arg(long)]
        replace: bool,
    },
    /// The registrations this machine's session rows speak for: a preview unless --apply
    Backfill {
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum RoleAction {
    /// Register as the reserve captain of a squad for a project (first come, first served)
    Candidate {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The project's directory; the current one when not given
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The session that registers (`.` as HOST is this machine)
        #[arg(long = "as", value_name = "HOST/SESSION")]
        owner: String,
    },
    /// The reserve captain asks to be elected (the squad must be on two hosts or more)
    Elect {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The reserve captain (`.` as HOST is this machine)
        #[arg(long = "as", value_name = "HOST/SESSION")]
        owner: String,
    },
    /// The supervisor names a squad's captain
    Appoint {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The session that becomes captain (`.` as HOST is this machine)
        #[arg(long, value_name = "HOST/SESSION")]
        to: String,
        #[arg(long, required = true, value_parser = ["supervisor"])]
        by: String,
        /// The supervisor's words
        #[arg(long)]
        quote: String,
    },
    /// Object to a squad's captain: the registration is revoked and the squad is told
    Object {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The squad member that objects (`.` as HOST is this machine)
        #[arg(
            long = "as",
            value_name = "HOST/SESSION",
            required_unless_present = "by",
            conflicts_with = "by"
        )]
        owner: Option<String>,
        /// The supervisor objects
        #[arg(long, value_parser = ["supervisor"])]
        by: Option<String>,
        /// The reason, or the supervisor's words
        #[arg(long)]
        quote: String,
    },
    /// The one session that handles a machine's own affairs
    HostCoordinator {
        #[command(subcommand)]
        action: HostCoordinatorAction,
    },
    /// The steward of the fleet, named by the supervisor
    Steward {
        #[command(subcommand)]
        action: StewardAction,
    },
    /// Every squad's captain, the host coordinators and the steward
    Show {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum HostCoordinatorAction {
    /// Take a machine's coordinator where nobody holds it (the supervisor may reassign)
    Claim {
        /// The machine (`.`, or not given, is this one)
        #[arg(long)]
        host: Option<String>,
        /// The session that becomes coordinator, on that machine
        #[arg(long = "as", value_name = "HOST/SESSION")]
        owner: String,
        /// The supervisor assigns; needs --quote
        #[arg(long, value_parser = ["supervisor"], requires = "quote")]
        by: Option<String>,
        /// The supervisor's words
        #[arg(long, requires = "by")]
        quote: Option<String>,
    },
    /// Give up the coordinator this session holds
    Release {
        /// The holder (`.` as HOST is this machine)
        #[arg(long = "as", value_name = "HOST/SESSION")]
        owner: String,
    },
    /// Who coordinates a machine
    Show {
        /// The machine (`.`, or not given, is this one)
        #[arg(long)]
        host: Option<String>,
    },
}

#[derive(Subcommand)]
enum StewardAction {
    /// The supervisor names the steward and what it looks after
    Set {
        /// The session that becomes steward (`.` as HOST is this machine)
        #[arg(long, value_name = "HOST/SESSION")]
        to: String,
        #[arg(long, required = true, value_parser = ["supervisor"])]
        by: String,
        /// The supervisor's words
        #[arg(long)]
        quote: String,
    },
    /// Who the steward is and what it looks after
    Show,
}

#[derive(Subcommand)]
enum CoordinatorAction {
    /// Publish or change a squad's runbook, backup or cort role name (at least one field; an empty --backup/--role clears it)
    Set {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The runbook file to publish whole (at most 1 MiB, never empty)
        #[arg(long)]
        file: Option<PathBuf>,
        /// The backup notice target, `aib:BOARD:TO`; empty clears it
        #[arg(long, value_name = "aib:BOARD:TO")]
        backup: Option<String>,
        /// The cort role name (display only); empty clears it
        #[arg(long)]
        role: Option<String>,
    },
    /// Flagship, wake capability, tools login, runbook, source health and open items of a squad, in one view
    Show {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// Print the runbook text whole (the hash stands without it)
        #[arg(long)]
        full: bool,
        #[arg(long)]
        json: bool,
    },
    /// Hand the flagship of a squad to another of its rows and reassign its open items
    Transfer {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The row taking over, HOST/SESSION (`.` is this machine)
        #[arg(long, value_name = "HOST/SESSION")]
        to: String,
        /// A note echoed in the report only (nothing is stored)
        #[arg(long, allow_hyphen_values = true)]
        note: Option<String>,
    },
    /// Report whether a source answered
    Source {
        #[command(subcommand)]
        action: CoordinatorSourceAction,
    },
    /// The open items of a squad
    Items {
        #[command(subcommand)]
        action: CoordinatorItemsAction,
    },
    /// Watch this workstation for the supervisor's return (Windows+WSL, opt-in via
    /// ~/.config/claudecat/fleet-return.toml) and deliver a summary to the flagship once
    /// per return; `--simulate-return` injects one event for testing (not a detection result)
    ReturnWatch {
        /// The squad to report on (defaults to the config file's squad)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: Option<String>,
        /// Inject one return event now instead of sampling (test entry point)
        #[arg(long)]
        simulate_return: bool,
    },
    /// Assemble and print the supervisor-return summary (reads only: writes no state)
    ReturnPreview {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
    },
    /// Confirm the delivered return summary was reported (delivered -> acked)
    ReturnAck {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
    },
}

#[derive(Subcommand)]
enum CoordinatorSourceAction {
    /// Say a source answered (`--ok`, clearing its error) or failed (`--error KIND`)
    Set {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The source name, as reported (free string)
        #[arg(long)]
        source: String,
        /// The source answered just now
        #[arg(long)]
        ok: bool,
        /// The source failed just now, with its kind (for example `login_expired`)
        #[arg(long, value_name = "KIND")]
        error: Option<String>,
    },
}

#[derive(Subcommand)]
enum CoordinatorItemsAction {
    /// Run a command and report its exit to this open item and its aib board
    Run(claudecat::fleet_item_run::ReportRun),
    /// Record an item (a repeated source+ref reports the stored row instead)
    Add {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The source the item came from (free string)
        #[arg(long)]
        source: String,
        /// The item's reference within the source (its natural key with the source)
        #[arg(long = "ref", value_name = "REF")]
        source_ref: String,
        /// What the item is about
        #[arg(long, allow_hyphen_values = true)]
        title: String,
        /// Who owns it, HOST/SESSION (`.` is this machine); the flagship by default
        #[arg(long, value_name = "HOST/SESSION")]
        owner: Option<String>,
        /// The next step; empty is none
        #[arg(long, allow_hyphen_values = true)]
        next: Option<String>,
        /// When it is due, epoch seconds
        #[arg(long, value_name = "EPOCH")]
        due: Option<String>,
    },
    /// List a squad's items (accepted ones only with --all)
    List {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// Include accepted items
        #[arg(long)]
        all: bool,
    },
    /// Change an item (any status to any status; accepted needs evidence)
    Update {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The source the item came from
        #[arg(long)]
        source: String,
        /// The item's reference within the source
        #[arg(long = "ref", value_name = "REF")]
        source_ref: String,
        /// received, read, working, waiting-evidence or accepted
        #[arg(long, value_name = "STATUS")]
        status: Option<String>,
        /// The next step; empty clears it
        #[arg(long, allow_hyphen_values = true)]
        next: Option<String>,
        /// The acceptance evidence; empty clears it
        #[arg(long, allow_hyphen_values = true)]
        evidence: Option<String>,
        /// When it is due, epoch seconds; empty clears it
        #[arg(long, value_name = "EPOCH")]
        due: Option<String>,
        /// Who owns it now, HOST/SESSION
        #[arg(long, value_name = "HOST/SESSION")]
        owner: Option<String>,
    },
    /// Accept an item: `update --status accepted`, evidence required
    Accept {
        /// The squad (1-32 of a-z 0-9 -)
        #[arg(long, value_parser = claudecat::fleet_sessions::parse_squad)]
        squad: String,
        /// The source the item came from
        #[arg(long)]
        source: String,
        /// The item's reference within the source
        #[arg(long = "ref", value_name = "REF")]
        source_ref: String,
        /// The acceptance evidence (stored evidence stands where none is given)
        #[arg(long, allow_hyphen_values = true)]
        evidence: Option<String>,
    },
}

#[derive(Subcommand)]
enum KeysAction {
    /// Register this machine's public key (~/.ssh/id_ed25519.pub, else id_ecdsa.pub, else id_rsa.pub) as its one key
    Publish {
        /// A public key file of another name (it must end in .pub)
        #[arg(long)]
        key: Option<PathBuf>,
    },
    /// Trust a host's key on this machine, by the fingerprint `ssh-keygen -lf` shows on that host
    Trust { host: String, fingerprint: String },
    /// Stop trusting a key: later syncs leave it out; a line already added stays and is printed
    Untrust { host: String, fingerprint: String },
    /// Append the trusted keys not yet in ~/.ssh/authorized_keys; nothing there is changed or removed
    Sync {
        /// Say what would be appended; write nothing
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Install the embedded CLAUDE.md, fleet agents, CODER workflow and claudecat skills into this
    /// machine's claude config directory; a differing file is backed up under
    /// `backups/claudecat-config-<timestamp>/` first. Never touches settings.json,
    /// settings.local.json, projects/ or hooks
    Install,
    /// Read-only: `ok` / `differ` / `missing` per synced file; exit 1 on any drift or missing
    Status,
}

#[derive(Subcommand)]
enum WslKeepaliveAction {
    /// Write the scripts and register the task; one UAC prompt, approved on this machine's desktop
    Install {
        /// The distro to keep ($WSL_DISTRO_NAME when not given)
        #[arg(long)]
        distro: Option<String>,
        /// Print both scripts and the elevation command; write nothing, start nothing
        #[arg(long)]
        print: bool,
    },
    /// What Windows has of it now, without elevation: exit 0 healthy, 3 needs a person, 1 unreadable
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Unregister the task (and the probe task); one UAC prompt
    Rm {
        /// Print the script and the elevation command; write nothing, start nothing
        #[arg(long)]
        print: bool,
    },
}

#[derive(Subcommand)]
enum WakeTimerAction {
    /// Show recent round receipts on this host or a named host
    History(claudecat::fleet_history::History),
    /// Show the setting (every host's, or one host's with HOST; `.` is this machine)
    Show {
        host: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Set one host's wake schedule (all four options required; times are Asia/Taipei)
    Set {
        /// Host the schedule is for (`.` is this machine)
        host: String,
        /// Days: `mon-fri` or `mon,wed,...`
        #[arg(long)]
        days: String,
        /// First wake of the day, HH:MM
        #[arg(long)]
        from: String,
        /// Last wake of the day, HH:MM
        #[arg(long)]
        to: String,
        /// Minutes between wakes (at least 5, at most the from-to window)
        #[arg(long)]
        every: String,
    },
    /// Take a host's wake schedule away
    Rm {
        /// Host whose schedule goes (`.` is this machine)
        host: String,
    },
    /// Register the Windows task on this machine (no elevation is ever asked):
    /// wakes at --from on the days and repeats to --to, then sleeps again by its own settings
    Install {
        /// Print the whole script; register nothing
        #[arg(long)]
        print: bool,
    },
    /// Unregister the Windows task on this machine
    Uninstall,
    /// What Windows has of it now, without elevation
    Status {
        #[arg(long)]
        json: bool,
    },
    /// What the task runs: record the last wake, then one ensure round
    Round,
}

#[derive(Subcommand)]
enum NickAction {
    /// Give a host a nickname, replacing the one it had
    Set {
        /// Host name (`.` is this machine)
        host: String,
        /// The nickname (1-16 characters, no whitespace)
        nick: String,
    },
    /// Take a host's nickname away
    Rm { host: String },
}

#[derive(Subcommand)]
enum AsleepAction {
    /// Mark a host expected asleep, replacing any mark it had
    Set {
        /// Host name (`.` is this machine)
        host: String,
        /// Why it may be asleep (at most 200 characters, no control, bidi or zero-width characters)
        #[arg(long, allow_hyphen_values = true)]
        note: Option<String>,
    },
    /// Take a host's expected-asleep mark away
    Rm { host: String },
}

#[derive(Subcommand)]
enum HostsAction {
    /// Create or replace how a host is reached
    Set {
        /// Host name (`.` is this machine)
        host: String,
        /// `user@addr[:port]` (port 1-65535; `local` is not accepted)
        ssh: String,
        /// Declared capability (repeatable)
        #[arg(long)]
        cap: Vec<String>,
    },
    /// Forget how a host is reached
    Rm { host: String },
}

#[derive(Subcommand)]
enum ReportStaleMinAction {
    /// Set the limit, in minutes (a positive integer)
    Set { minutes: String },
    /// Take the limit away; the default stands again
    Rm,
}

#[derive(Subcommand)]
enum PatrolNotifyAction {
    /// Name the recipient, `aib:<board>:<to>`
    Set { target: String },
    /// Tell nobody again
    Rm,
}

#[derive(Subcommand)]
enum PatrolAlwaysOnAction {
    /// Name the hosts expected to stay up, replacing the list there was (`.` is this machine)
    Set { hosts: Vec<String> },
    /// Claim nothing again
    Rm,
}

#[derive(Subcommand)]
enum PatrolAction {
    /// Who is told how every `fleet ensure --boot` of the fleet went: shown (`-`: nobody), set or
    /// removed
    Notify {
        #[command(subcommand)]
        action: Option<PatrolNotifyAction>,
        #[arg(long)]
        json: bool,
    },
    /// The hosts expected to stay up: shown (`-`: no list, nothing claimed), set as a whole
    /// list, or removed. The patrol warns of those whose Windows sleep timeout is not `never`
    AlwaysOn {
        #[command(subcommand)]
        action: Option<PatrolAlwaysOnAction>,
        #[arg(long)]
        json: bool,
    },
    /// The primary and the backup, and how long ago each last patrolled
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Name the two patrol machines. Each is asked over ssh first; a machine that is this one is looked at instead (its notification unit and AI_BOARD_KEY)
    Assign {
        /// The machine that patrols (`.` is this machine)
        #[arg(long)]
        primary: String,
        /// The machine that patrols only while the primary is stalled (`.` is this machine)
        #[arg(long)]
        backup: String,
        /// Assign without the check: for a machine from which the two cannot be reached over ssh
        #[arg(long)]
        skip_check: bool,
    },
    /// Check SSH and patrol notification readiness (unit and key). For SSH alone use fleet ssh status
    Check {
        /// Only this host (`.` is this machine)
        #[arg(long)]
        host: Option<String>,
    },
}

#[derive(Subcommand)]
enum GateAction {
    /// Check current resources (exit 0 or 75); to wait for room and then run, use `gate run --wait`
    Check {
        #[arg(long, value_enum, default_value = "other")]
        kind: Kind,
    },
    /// Run a command when load and memory allow, at low CPU priority
    Run {
        #[arg(long, value_enum, default_value = "other")]
        kind: Kind,
        /// Hold this many cores of load headroom for the whole life of the command (0 < N <= max_load)
        #[arg(long, allow_negative_numbers = true)]
        hold_load: Option<f64>,
        /// Denied, ask again until it may start or this long has passed (90s, 10m, 1h), then exit 75; without it a denial exits 75 at once
        #[arg(long, value_name = "TIME", value_parser = gate::parse_wait)]
        wait: Option<std::time::Duration>,
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<String>,
    },
    /// Check a Bash hook payload from stdin
    Hook,
    /// Summarize gate deny history
    Log {
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
    /// Summarize gate run resource usage (peak RSS, wall and CPU time per toolchain and task class)
    Usage {
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
    /// Register this executable with cort's hook gate
    Install,
    /// Remove cort's hook gate registration
    Uninstall,
}
/// ClaudeCat answers `eval-report` and the help of `memory` itself. Every other `memory`
/// subcommand（configure、record、recall、status、sync、usage …）goes to `cort memory` whole in
/// `main()`, before the arguments are parsed; so does `memory help <X>` for any of them.
#[derive(Subcommand)]
enum MemoryAction {
    /// 統計人工評分的成對試驗，檢查每筆原始輸出的 SHA-256
    EvalReport {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

/// What `main()` hands to `cort memory` before clap parses anything, or `None` when ClaudeCat
/// answers the arguments itself.
fn forwarded_to_cort(raw: &[OsString]) -> Option<Vec<OsString>> {
    if raw.first()?.as_os_str() != OsStr::new("memory") {
        return None;
    }
    match raw.get(1).and_then(|arg| arg.to_str()) {
        // ClaudeCat's own: `eval-report`, and the help of `memory` itself (`memory --help`
        // stays here: forwarded, it hid the verb only ClaudeCat answers).
        None | Some("eval-report" | "--help" | "-h") => None,
        // `memory help <X>`: clap would answer it, and it knows none of cort's verbs, so it
        // refused them. The help of any other verb is cort's to give: it is asked for as
        // `memory <X> --help`, with what followed the verb kept after it.
        Some("help") => match raw.get(2).and_then(|arg| arg.to_str()) {
            None | Some("eval-report") => None,
            Some(verb) if verb.starts_with('-') => None,
            Some(_) => {
                let mut args = vec![
                    OsString::from("memory"),
                    raw[2].clone(),
                    OsString::from("--help"),
                ];
                args.extend_from_slice(&raw[3..]);
                Some(args)
            }
        },
        Some(_) => Some(raw.to_vec()),
    }
}

fn main() {
    // Cortexyoung owns the shared memory database. ClaudeCat remains a client, forwarding the
    // memory verbs and their stdin unchanged so it cannot acquire a second active ledger.
    let raw: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(args) = forwarded_to_cort(&raw) {
        // the same lookup as every other call of cort: a service's PATH has no ~/.cargo/bin
        let bin = claudecat::gate::cort_program();
        match std::process::Command::new(bin).args(&args).status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(e) => {
                eprintln!("cannot run cort memory: {e}");
                std::process::exit(1);
            }
        }
    }
    let cli = Cli::parse();
    match cli.command {
        Commands::Gate { action } => std::process::exit(match action {
            GateAction::Check { kind } => gate::check(kind),
            GateAction::Run {
                kind,
                hold_load,
                wait,
                command,
            } => gate::run(kind, hold_load, wait, &command),
            GateAction::Hook => gate::hook(),
            GateAction::Log { json, days } => gate::log(json, days),
            GateAction::Usage { json, days } => claudecat::gate_stats::usage(json, days),
            GateAction::Install => gate::install(true),
            GateAction::Uninstall => gate::install(false),
        }),
        Commands::Status { json } => std::process::exit(gate::status(json)),
        Commands::Fleet { action, json } => std::process::exit(match action {
            None => claudecat::fleet_cmd::show(json),
            Some(FleetAction::Rollout(args)) => args.run(),
            Some(FleetAction::Sudo(args)) => args.run(),
            Some(FleetAction::Ssh(args)) => args.run(),
            Some(FleetAction::Inbox(args)) => args.run(),
            // a plain push retakes the Windows sleep reading when due (at most once an
            // hour, `fleet_cmd::refresh_sleep_reading`), unless it is the gate's
            // automatic background push, marked at its spawn (`fleet_cmd::push_with`)
            Some(FleetAction::Push { timeout_secs }) => {
                claudecat::fleet_cmd::push_with(timeout_secs, false)
            }
            Some(FleetAction::Pick {
                kind,
                need_mb,
                need_load,
                routable,
                fresh,
                checkout,
                cap,
                json,
            }) => claudecat::fleet_cmd::pick_cmd(
                kind,
                need_mb,
                need_load,
                routable,
                fresh,
                (checkout, cap),
                json,
            ),
            Some(FleetAction::Sessions {
                action,
                host,
                squad: squad_filter,
                wide,
                json,
            }) => match action {
                None => claudecat::fleet_cmd::sessions_cmd(host, squad_filter, wide, json),
                Some(SessionsAction::Set {
                    host: target,
                    session,
                    dir,
                    name,
                    window,
                    start,
                    launcher,
                    args,
                    env,
                    nudge,
                    notify,
                    wake_on,
                    group,
                    aib_aliases,
                    on_demand,
                    disable,
                    squad,
                    flagship,
                }) => claudecat::fleet_cmd::sessions_set(claudecat::fleet_cmd::SessionSet {
                    filter: host,
                    squad_filter,
                    host: target,
                    session,
                    dir,
                    name,
                    window,
                    start,
                    launcher,
                    args,
                    env,
                    nudge,
                    notify,
                    wake_on,
                    group,
                    aib_aliases,
                    on_demand,
                    disable,
                    squad,
                    flagship,
                }),
                Some(SessionsAction::Edit {
                    host: target,
                    session,
                    edit,
                }) => claudecat::fleet_sessions_edit::sessions_edit(
                    host.as_deref(),
                    squad_filter.as_deref(),
                    &target,
                    &session,
                    &edit,
                ),
                Some(SessionsAction::Rm {
                    host: target,
                    session,
                }) => claudecat::fleet_cmd::sessions_rm(
                    host.as_deref(),
                    squad_filter.as_deref(),
                    &target,
                    &session,
                ),
                Some(SessionsAction::Restart {
                    host: target,
                    session,
                }) => claudecat::fleet_cmd::sessions_restart(
                    host.as_deref(),
                    squad_filter.as_deref(),
                    &target,
                    &session,
                ),
                Some(SessionsAction::Done { cancel }) => {
                    claudecat::fleet_wake::on_demand::done_cmd(cancel)
                }
                Some(SessionsAction::Hook { dir, session }) => {
                    claudecat::fleet_wake::on_demand::hook(&dir, &session)
                }
            },
            Some(FleetAction::Ensure {
                boot,
                dry_run,
                include_disabled,
                hold,
                release,
                retry,
                confirm_timeout_secs,
                now,
                tmux_wait_secs,
            }) => claudecat::fleet_ensure::ensure_cmd(claudecat::fleet_ensure::EnsureArgs {
                boot,
                dry_run,
                include_disabled,
                hold,
                release,
                retry,
                restart: None,
                confirm_timeout: confirm_timeout_secs.map(std::time::Duration::from_secs),
                now,
                tmux_wait: tmux_wait_secs.map(std::time::Duration::from_secs),
            }),
            Some(FleetAction::ReportStaleMin { action, json }) => match action {
                None => claudecat::fleet_cmd::report_stale_show(json),
                Some(ReportStaleMinAction::Set { minutes }) => {
                    claudecat::fleet_cmd::report_stale_set(&minutes)
                }
                Some(ReportStaleMinAction::Rm) => claudecat::fleet_cmd::report_stale_rm(),
            },
            Some(FleetAction::Patrol { action }) => match action {
                None => claudecat::fleet_patrol::cmd_run(),
                Some(PatrolAction::Show { json }) => claudecat::fleet_patrol::cmd_show(json),
                Some(PatrolAction::Assign {
                    primary,
                    backup,
                    skip_check,
                }) => claudecat::fleet_patrol::cmd_assign(claudecat::fleet_patrol::AssignArgs {
                    primary,
                    backup,
                    skip_check,
                }),
                Some(PatrolAction::Check { host }) => claudecat::fleet_patrol::cmd_check(host),
                Some(PatrolAction::Notify { action, json }) => match action {
                    None => claudecat::fleet_cmd::patrol_notify_show(json),
                    Some(PatrolNotifyAction::Set { target }) => {
                        claudecat::fleet_cmd::patrol_notify_set(&target)
                    }
                    Some(PatrolNotifyAction::Rm) => claudecat::fleet_cmd::patrol_notify_rm(),
                },
                Some(PatrolAction::AlwaysOn { action, json }) => match action {
                    None => claudecat::fleet_cmd::patrol_always_on_show(json),
                    Some(PatrolAlwaysOnAction::Set { hosts }) => {
                        claudecat::fleet_cmd::patrol_always_on_set(&hosts)
                    }
                    Some(PatrolAlwaysOnAction::Rm) => claudecat::fleet_cmd::patrol_always_on_rm(),
                },
            },
            Some(FleetAction::Keys { action, json }) => match action {
                None => claudecat::fleet_keys::cmd_list(json),
                Some(KeysAction::Publish { key }) => claudecat::fleet_keys::cmd_publish(key),
                Some(KeysAction::Trust { host, fingerprint }) => {
                    claudecat::fleet_keys::cmd_trust(&host, &fingerprint)
                }
                Some(KeysAction::Untrust { host, fingerprint }) => {
                    claudecat::fleet_keys::cmd_untrust(&host, &fingerprint)
                }
                Some(KeysAction::Sync { dry_run }) => claudecat::fleet_keys::cmd_sync(dry_run),
            },
            Some(FleetAction::Hosts { action, json }) => match action {
                None => claudecat::fleet_cmd::hosts_cmd(json),
                Some(HostsAction::Set { host, ssh, cap }) => {
                    claudecat::fleet_cmd::hosts_set(&host, &ssh, cap)
                }
                Some(HostsAction::Rm { host }) => claudecat::fleet_cmd::hosts_rm(&host),
            },
            Some(FleetAction::Nick { action, json }) => match action {
                None => claudecat::fleet_cmd::nick_cmd(json),
                Some(NickAction::Set { host, nick }) => {
                    claudecat::fleet_cmd::nick_set(&host, &nick)
                }
                Some(NickAction::Rm { host }) => claudecat::fleet_cmd::nick_rm(&host),
            },
            Some(FleetAction::Asleep { action, json }) => match action {
                None => claudecat::fleet_cmd::asleep_cmd(json),
                Some(AsleepAction::Set { host, note }) => {
                    claudecat::fleet_cmd::asleep_set(&host, note.as_deref())
                }
                Some(AsleepAction::Rm { host }) => claudecat::fleet_cmd::asleep_rm(&host),
            },
            Some(FleetAction::WslKeepalive { action }) => match action {
                WslKeepaliveAction::Install { distro, print } => {
                    claudecat::fleet_wsl::cmd_install(distro, print)
                }
                WslKeepaliveAction::Status { json } => claudecat::fleet_wsl::cmd_status(json),
                WslKeepaliveAction::Rm { print } => claudecat::fleet_wsl::cmd_rm(print),
            },
            Some(FleetAction::WakeTimer { action }) => match action {
                WakeTimerAction::History(args) => args.run(),
                WakeTimerAction::Show { host, json } => {
                    claudecat::fleet_wake_timer::cmd_show(host, json)
                }
                WakeTimerAction::Set {
                    host,
                    days,
                    from,
                    to,
                    every,
                } => claudecat::fleet_wake_timer::cmd_set(&host, &days, &from, &to, &every),
                WakeTimerAction::Rm { host } => claudecat::fleet_wake_timer::cmd_rm(&host),
                WakeTimerAction::Install { print } => {
                    claudecat::fleet_wake_timer::cmd_install(print)
                }
                WakeTimerAction::Uninstall => claudecat::fleet_wake_timer::cmd_uninstall(),
                WakeTimerAction::Status { json } => claudecat::fleet_wake_timer::cmd_status(json),
                WakeTimerAction::Round => claudecat::fleet_wake_timer::cmd_round(),
            },
            Some(FleetAction::Config { action }) => match action {
                ConfigAction::Install => claudecat::fleet_cmd::config_install(),
                ConfigAction::Status => claudecat::fleet_cmd::config_status(),
            },
            Some(FleetAction::Project { action }) => match action {
                ProjectAction::Show { dir, json } => claudecat::fleet_role_cmd::show(dir, json),
                ProjectAction::Register {
                    squad,
                    project,
                    dir,
                    owner,
                    by: _,
                    quote,
                    replace,
                } => {
                    claudecat::fleet_role_cmd::register(squad, project, dir, owner, quote, replace)
                }
                ProjectAction::Backfill { apply } => claudecat::fleet_role_cmd::backfill_cmd(apply),
            },
            Some(FleetAction::Role { action }) => match action {
                RoleAction::Candidate { squad, dir, owner } => {
                    claudecat::fleet_role_cmd::candidate_cmd(squad, dir, owner)
                }
                RoleAction::Elect { squad, owner } => {
                    claudecat::fleet_role_cmd::elect_cmd(squad, owner)
                }
                RoleAction::Appoint {
                    squad,
                    to,
                    by: _,
                    quote,
                } => claudecat::fleet_role_cmd::appoint_cmd(squad, to, quote),
                RoleAction::Object {
                    squad,
                    owner,
                    by: _,
                    quote,
                } => claudecat::fleet_role_cmd::object_cmd(squad, owner, quote),
                RoleAction::HostCoordinator { action } => match action {
                    HostCoordinatorAction::Claim {
                        host,
                        owner,
                        by: _,
                        quote,
                    } => claudecat::fleet_role_cmd::host_claim_cmd(host, owner, quote),
                    HostCoordinatorAction::Release { owner } => {
                        claudecat::fleet_role_cmd::host_release_cmd(owner)
                    }
                    HostCoordinatorAction::Show { host } => {
                        claudecat::fleet_role_cmd::host_show_cmd(host)
                    }
                },
                RoleAction::Steward { action } => match action {
                    StewardAction::Set { to, by: _, quote } => {
                        claudecat::fleet_role_cmd::steward_set_cmd(to, quote)
                    }
                    StewardAction::Show => claudecat::fleet_role_cmd::steward_show_cmd(),
                },
                RoleAction::Show { json } => claudecat::fleet_role_cmd::role_show_cmd(json),
            },
            Some(FleetAction::Whoami { owner, json }) => {
                claudecat::fleet_role_cmd::whoami_cmd(owner, json)
            }
            Some(FleetAction::Join { dir, owner, json }) => {
                claudecat::fleet_role_cmd::join_cmd(dir, owner, json)
            }
            Some(FleetAction::Coordinator { action }) => match action {
                CoordinatorAction::Set {
                    squad,
                    file,
                    backup,
                    role,
                } => claudecat::fleet_cmd::coordinator_set(squad, file, backup, role),
                CoordinatorAction::Show { squad, full, json } => {
                    claudecat::fleet_cmd::coordinator_show(squad, full, json)
                }
                CoordinatorAction::Transfer { squad, to, note } => {
                    claudecat::fleet_cmd::coordinator_transfer(squad, to, note)
                }
                CoordinatorAction::Source {
                    action:
                        CoordinatorSourceAction::Set {
                            squad,
                            source,
                            ok,
                            error,
                        },
                } => claudecat::fleet_cmd::coordinator_source_set(squad, source, ok, error),
                CoordinatorAction::Items { action } => match action {
                    CoordinatorItemsAction::Run(run) => run.run(),
                    CoordinatorItemsAction::Add {
                        squad,
                        source,
                        source_ref,
                        title,
                        owner,
                        next,
                        due,
                    } => claudecat::fleet_cmd::coordinator_items_add(
                        squad, source, source_ref, title, owner, next, due,
                    ),
                    CoordinatorItemsAction::List { squad, all } => {
                        claudecat::fleet_cmd::coordinator_items_list(squad, all)
                    }
                    CoordinatorItemsAction::Update {
                        squad,
                        source,
                        source_ref,
                        status,
                        next,
                        evidence,
                        due,
                        owner,
                    } => claudecat::fleet_cmd::coordinator_items_update(
                        squad, source, source_ref, status, next, evidence, due, owner,
                    ),
                    CoordinatorItemsAction::Accept {
                        squad,
                        source,
                        source_ref,
                        evidence,
                    } => claudecat::fleet_cmd::coordinator_items_accept(
                        squad, source, source_ref, evidence,
                    ),
                },
                CoordinatorAction::ReturnWatch {
                    squad,
                    simulate_return,
                } => claudecat::fleet_cmd::coordinator_return_watch(squad, simulate_return),
                CoordinatorAction::ReturnPreview { squad } => {
                    claudecat::fleet_cmd::coordinator_return_preview(squad)
                }
                CoordinatorAction::ReturnAck { squad } => {
                    claudecat::fleet_cmd::coordinator_return_ack(squad)
                }
            },
            Some(FleetAction::Cort(action)) => claudecat::fleet_cmd::cort_rollout(action),
            Some(FleetAction::CodexAccess(action)) => action.run(),
            Some(FleetAction::Tools {
                action: Some(action),
                ..
            }) => action.run(),
            Some(FleetAction::Tools {
                action: None,
                host,
                check_ssh,
                json,
            }) => claudecat::fleet_cmd::tools_cmd(host, json, check_ssh),
        }),
        Commands::Memory { action } => match action {
            MemoryAction::EvalReport { file, json } => match memory_eval::report(&file) {
                Ok(report) if json => match serde_json::to_string_pretty(&report) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("memory eval-report JSON: {e}");
                        std::process::exit(1);
                    }
                },
                Ok(report) => {
                    println!(
                        "paired memory eval: trials={} complete_pairs={} incomplete_pairs={}",
                        report.total_trials,
                        report.complete_pairs,
                        report.incomplete_pairs.len()
                    );
                    println!(
                        "correct: on={} off={} improved={} regressed={} both_correct={} both_wrong={}",
                        report.overall.memory_on_correct,
                        report.overall.memory_off_correct,
                        report.overall.improved,
                        report.overall.regressed,
                        report.overall.both_correct,
                        report.overall.both_wrong
                    );
                    println!("{}", report.reading);
                }
                Err(e) => {
                    eprintln!("memory eval-report: {e}");
                    std::process::exit(1);
                }
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exit code clap gives the arguments after `fleet role`, `None` where they parse.
    fn refused(args: &str) -> Option<i32> {
        let all = ["claudecat", "fleet", "role"];
        Cli::try_parse_from(all.into_iter().chain(args.split(' ')))
            .err()
            .map(|e| e.exit_code())
    }

    #[test]
    fn appoint_requires_quote() {
        let full = "appoint --squad s --to h/s --by supervisor --quote q";
        assert_eq!(refused(full), None);
        assert_eq!(
            refused("appoint --squad s --to h/s --by supervisor"),
            Some(2)
        );
        assert_eq!(refused("appoint --squad s --to h/s --quote q"), Some(2));
        assert_eq!(
            refused("appoint --squad s --to h/s --by agent --quote q"),
            Some(2)
        );
    }

    #[test]
    fn object_takes_one_of_as_and_by_with_a_quote() {
        assert_eq!(refused("object --squad s --as h/s --quote q"), None);
        assert_eq!(refused("object --squad s --by supervisor --quote q"), None);
        assert_eq!(refused("object --squad s --quote q"), Some(2));
        assert_eq!(refused("object --squad s --as h/s"), Some(2));
        assert_eq!(
            refused("object --squad s --as h/s --by supervisor --quote q"),
            Some(2)
        );
    }
}
