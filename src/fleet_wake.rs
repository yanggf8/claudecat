//! `fleet ensure` wakes a session whose claude stopped after a compaction or an API error, and
//! says when it cannot. Process level only: the pane's claude is judged by Claude Code's own
//! files (`fleet_actual`), a wake is one line typed into its pane and then, as a press of its
//! own, the Enter after it (`submit_nudge`: Claude Code takes text and Enter in one burst for a
//! paste and swallows the Enter). The only screen read is the input box and the words `esc to
//! interrupt`, to see what is typed there and whether it was submitted; nothing here reads a
//! transcript's text, and a board is read only for a row with `wake_on` — its `To:` lines and
//! its ids, and of a message nothing but its id is ever written anywhere — with one
//! exception: a row with a squad also mirrors each read into that squad's coordinator
//! tables (`sync_board_read`), where a message's item carries its id and the capped first
//! meaningful line of its body as the title. The mirror never moves a cursor, a receipt
//! or a `told`, and its failure is only logged.
//!
//! Per row, per episode — one stop of one conversation, told by the `uuid` of the line that
//! stopped it — the wake is tried at most `CLAUDECAT_WAKE_MAX` times, `CLAUDECAT_WAKE_RETRY_MIN`
//! minutes apart; a claude still stopped after the last try and the interval is `cannot-wake`.
//! A dialog on its screen is never typed into: one that lasts `CLAUDECAT_DIALOG_STUCK_MIN`
//! minutes is `dialog-stuck`. Both are told once per episode, and again every hour while they
//! last, to the board the row names (`notify`), through `llm4cc`; a post that fails is tried
//! again by the next round and never fails ensure.
//!
//! A row with `wake_on` has its idle claude — or the codex in front of its pane, whose box
//! and Working line `submit_codex_nudge` reads instead of a pid file, with a typed /
//! responded / no-response grading and the row's `notify` as the fallback where no response
//! is seen — woken for the board messages addressed to it
//! (`board_round`): the board is read from a cursor kept in the state file, history is never
//! woken for, and the nudge says only the board, the first id and the row's `to`. Every read
//! ensure makes carries `--reader claudecat-ensure`, a receipt of its own nobody uses, so a
//! read marks the board read for `claudecat-ensure` only, never for a real name (removing
//! `AIB_NAME` from ensure's environment would not be enough: llm4cc falls back to
//! `~/.secrets`). Where the board tells how far the claude itself has read (its receipt,
//! from a `pending` that marks nothing read), only the unread messages are woken for; the
//! nudge ends with the command that moves that receipt, naming the reader and exactly the
//! names of the claude's `AIB_NAME` (`--since <receipt> --reader <reader> --to <names>`: a
//! receipt moves only where the read is contiguous from it, and the `--to` list filters on
//! the claude's side, after the page) — but only where every name of the row's `to` is
//! among those `AIB_NAME` names: a `to` name outside them (an alias this claude was not
//! started with) is judged by the cursor alone, for another read of that claude (its own
//! `aib read --to-me`, a background `aib wait`) would move the same receipt without having
//! shown the alias's mail, and the wake would be lost. A confirmed nudge is remembered
//! (`told`) so one it did not act on is reminded of, a few times, and then given up on. A
//! claude whose unread history reaches back to at or below the cursor
//! is behind: it is woken by the cursor alone, as before, until it has caught up by itself.
//! A board wake never changes ensure's exit code.
//!
//! A `--boot` run also wakes each restored session once, to say that its background work is gone,
//! and looks whether it moved (`boot_wake`): a real assistant line is movement at once, also
//! where an API error follows it, in the same poll or a later one; an API-error line with no
//! real line before or after it is a refusal, and a momentary `busy` alone is decided only at
//! its deadline.
use crate::fleet::rfc3339_utc;
use crate::fleet_actual::{
    at_prompt, cap_unknown_status, classify_program, claude_files, claudes_below, cwd_of,
    outermost, own_pid_file, quota_resets_at, status_of, stuck_compact_minutes, transcript_path,
    unknown_status, wakeable_idle, ClaudeFiles, API_ERROR, BUSY, COMPACT_STUCK, DIALOG, IDLE,
    IDLE_SHELLS, STATUS_BUSY,
};
use crate::fleet_afk::Supervisor;
use crate::fleet_ensure::{append_log, write_private, Env, RowOutcome, StateFile};
use crate::fleet_proc::{ProcSnapshot, ProcTree};
use crate::fleet_report::{BootWake, Check, Verdict, Woke};
use crate::fleet_sessions::{
    exported_aib_name, parse_notify, parse_wake_on, printable, Listed, SessionRow, DEFAULT_NUDGE,
    NUDGE_MAX_CHARS,
};
use crate::fleet_tmux::{Guard, Keys, Pane, Sent};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub mod on_demand;
pub mod remind;

/// At most this many wakes of one episode.
pub const WAKE_MAX_ENV: &str = "CLAUDECAT_WAKE_MAX";
pub const WAKE_MAX_DEFAULT: u64 = 3;
/// At least this many minutes between two wakes of one episode, and after the last one before it
/// is `cannot-wake`.
pub const WAKE_RETRY_MIN_ENV: &str = "CLAUDECAT_WAKE_RETRY_MIN";
pub const WAKE_RETRY_MIN_DEFAULT: u64 = 15;
/// A dialog on the screen this many minutes in a row is `dialog-stuck`.
pub const DIALOG_STUCK_MIN_ENV: &str = "CLAUDECAT_DIALOG_STUCK_MIN";
pub const DIALOG_STUCK_MIN_DEFAULT: u64 = 10;
/// A notice that is still true is told again after this many minutes, not before.
pub const NOTIFY_REPEAT_MIN: u64 = 60;
/// A `--boot` run that started more than this many minutes after the machine booted types no
/// boot wake: its text says the machine has just restarted, which long after the boot it has
/// not. A value that is not a positive whole number is ignored with one line on stderr and
/// the default used, read the way `CLAUDECAT_PATROL_SILENT_DAYS` is (`fleet_patrol`).
pub const BOOT_WAKE_MAX_AGE_MIN_ENV: &str = "CLAUDECAT_BOOT_WAKE_MAX_AGE_MIN";
/// The limit above where `BOOT_WAKE_MAX_AGE_MIN_ENV` says nothing usable: one hour.
pub const BOOT_WAKE_MAX_AGE_MIN_DEFAULT: u64 = 60;
/// The two readings that must both see a claude idle before the first key of a wake
/// (`submit_nudge`) are this far apart.
const IDLE_CONFIRM_INTERVAL: Duration = Duration::from_secs(2);
/// At most this many bytes of the wake-send record (`record_send`): past it the old half
/// goes and the record is rewritten whole from what is left.
pub const WAKE_SENDS_MAX_BYTES: u64 = 1 << 20;
/// Which wake a `submit_nudge` sending belongs to, as the wake-send record says it.
pub const SEND_STUCK: &str = "stuck";
pub const SEND_BOARD: &str = "board";
pub const SEND_BOOT: &str = "boot";
/// A `cort remind` that came due (`remind`).
pub const SEND_REMIND: &str = "remind";
/// Which wake a supervisor-return sending belongs to (#16), as the wake-send record says it.
pub const SEND_RETURN: &str = "return";

/// The text typed for one wake: `base` under the fixed prefix and, where the supervisor is
/// AFK (`（監督 AFK，自 HH:MM，自己決定，不行就放 cort question，不要停下來等）`) or cannot be told
/// (`（監督在不在：不知道）`), that sentence after it; while present, nothing is appended. A
/// `base` that already starts with the prefix is not doubled, and a board batch that is
/// already pending keeps its stored text in `board_round` instead of coming here, because
/// that text is what was typed; a stuck episode keeps its text the same way, in
/// `Episode::nudge`, once its first try has built it -- until a try ends `woken`, which
/// clears it (see there). `submit_nudge` compares the box against exactly this text.
///
/// `NUDGE_MAX_CHARS` (the row nudge limit, `NUDGE_RULE`) applies to what is typed: where
/// prefix + text + sentence would pass it, the sentence gives way to its short form
/// (`（監督 AFK）`), and to nothing where that does not fit either -- never cut mid-way, and
/// never the row's own text. A text
/// (prefix included) already past the limit stays past it: shortening it would cut the row's
/// words, which the limit already held when the row was set.
pub fn wake_text(base: &str, supervisor: &Supervisor) -> String {
    let mut text = prefixed(base);
    let sentence = match supervisor {
        Supervisor::Afk { since, .. } => {
            format!(
                "（監督 AFK，自 {}，自己決定，不行就放 cort question，不要停下來等）",
                crate::fleet_afk::local_hhmm(since)
            )
        }
        Supervisor::Unknown { .. } => "（監督在不在：不知道）".to_owned(),
        Supervisor::Present => String::new(),
    };
    if sentence.is_empty() {
        return text;
    }
    // a sentence cut mid-way says nothing: the whole one where it fits, else the short form,
    // else none (the row's own text is never shortened)
    let short = match supervisor {
        Supervisor::Afk { .. } => "（監督 AFK）",
        _ => "（監督在不在：不知道）",
    };
    let room = NUDGE_MAX_CHARS.saturating_sub(text.chars().count());
    if let Some(fits) = [sentence.as_str(), short]
        .into_iter()
        .find(|s| s.chars().count() < room)
    {
        text.push(' ');
        text.push_str(fits);
    }
    text
}

/// What `wake` reports of a row.
pub const WOKEN: &str = "woken";
pub const CANNOT_WAKE: &str = "cannot-wake";
pub const DIALOG_STUCK: &str = "dialog-stuck";
/// The nudge was typed and Enter pressed 1 + `ENTER_RETRIES` times, and it is still in the input
/// box. It counts as a wake; the next round finds one copy there and presses Enter only.
pub const NOT_SUBMITTED: &str = "not-submitted";
/// Between two presses of one wake the claude was no longer idle (a dialog), or the box was not
/// what the step expects.
const CHANGED_MID_WAKE: &str = "skip:changed-mid-wake";

/// At most this many tries at submitting the board nudge of one batch of messages; then the
/// batch is given up on — the cursor moves past it, so those messages are never woken for
/// again — and nothing is posted. A constant, not an env var: nobody asked for the knob, and a
/// silent one is worse than none.
const BOARD_WAKE_MAX: u32 = 3;
/// How long after a confirmed board nudge the claude may still not have read the messages it
/// named before it is reminded of them, and how many such reminders at most: then the batch
/// is given up on (`board-unread`), so nobody is nudged for the same unread messages for
/// ever — a receipt can stand still while the claude works. Constants beside
/// `BOARD_WAKE_MAX`, for the same reason: nobody asked for the knobs.
const BOARD_UNREAD_REMIND_SECS: u64 = 30 * 60;
const BOARD_UNREAD_REMINDERS_MAX: u32 = 2;
/// The log actions of the board wake: the cursor set at the first sight of a board; a read
/// that failed (`: <reason>`); a batch submitted (`:#<first id>`); a batch given up on after
/// `BOARD_WAKE_MAX` tries (`:#<first id>`); no receipt told, no reader, a name of the row's
/// `to` outside its `AIB_NAME`, a name outside `[A-Za-z0-9._@-]` or a receipt nudge past
/// `NUDGE_MAX_CHARS` (`board-receipt-none`) or a
/// receipt asked for in vain, the read that tells whether the reader is behind included
/// (`board-receipt-failed: <reason>`), each once a round in which the board read brought a
/// message for the row, the round then going by the cursor alone; a reader behind the cursor
/// (`board-receipt-behind`), the round likewise by the cursor alone; a batch still unread
/// after its reminders (`:#<first id>`).
const BOARD_CURSOR_SET: &str = "board-cursor-set";
const BOARD_READ_FAILED: &str = "board-read-failed";
const BOARD_WOKEN: &str = "board-woken";
const BOARD_GAVE_UP: &str = "board-gave-up";
const BOARD_RECEIPT_NONE: &str = "board-receipt-none";
const BOARD_RECEIPT_FAILED: &str = "board-receipt-failed";
const BOARD_RECEIPT_BEHIND: &str = "board-receipt-behind";
const BOARD_UNREAD: &str = "board-unread";
/// A codex board wake that was typed and entered but never seen responding within the
/// watch window (`:#<first id>`), and one seen responding and back at idle
/// (`board-responded:#<first id>`). Claude's confirmed wake keeps `board-woken`.
const BOARD_NO_RESPONSE: &str = "board-no-response";
const BOARD_RESPONDED: &str = "board-responded";
/// Mirroring a board read into the coordinator tables failed: logged with no
/// reason attached (the store's words are not carried anywhere new), and the
/// board wake goes on exactly as it would have without the mirror.
const BOARD_COORDINATOR_FAILED: &str = "board-coordinator-failed";
/// The longest title a mirrored board message gets, in characters: the first
/// meaningful line of its body, `printable`-escaped and cut here.
const BOARD_TITLE_MAX_CHARS: usize = 80;
/// The reader every `board read` of ensure carries: its receipt is its own and nobody uses
/// it, so an ensure read marks nothing read for a real name — whatever `AIB_NAME` ensure's
/// environment or `~/.secrets` would otherwise name (removing the variable is not enough:
/// llm4cc falls back to the secrets file, and a `--to` list without the reader's own name
/// carries no reader at all).
pub(crate) const ENSURE_READER: &str = "claudecat-ensure";
/// How many messages one `llm4cc board read --since` page holds, oldest first: a full page
/// is told by a hint to read on with `--since` its last id, and nothing past it is seen.
const BOARD_PAGE: usize = 200;

/// The waits of the wake: after typing, before the box is read (Claude Code has to have taken the
/// keys in); between two readings of the screen after an Enter; how many readings that is
/// (`CONFIRM_POLLS` x `POLL` = 10 s); and how many more Enters, and never a retyping, after the
/// first when the box does not empty.
const SETTLE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_secs(1);
const CONFIRM_POLLS: u32 = 10;
/// After a `C-u`, before the box is read: Claude Code has to have redrawn it.
const SETTLE_KEY: Duration = Duration::from_millis(300);
const ENTER_RETRIES: u32 = 2;
/// What Claude Code shows while it works; its presence in the footer just below the input box
/// means the nudge was taken.
const WORKING: &str = "esc to interrupt";

/// How long an `llm4cc` post may take before it is given up (and tried again next round).
pub(crate) const POST_TIMEOUT: Duration = Duration::from_secs(30);

/// The numbers of the wake, from the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakeConfig {
    pub max_wakes: u32,
    pub retry_secs: u64,
    pub dialog_secs: u64,
    /// `CLAUDECAT_STUCK_COMPACT_MIN` in seconds: how old a compaction is to be stuck.
    pub stuck_secs: u64,
    /// `CLAUDECAT_BOOT_WAKE_MAX_AGE_MIN` in seconds: how long after the boot a `--boot` run
    /// may start and still type the boot wake.
    pub boot_wake_max_age_secs: u64,
}

impl Default for WakeConfig {
    fn default() -> WakeConfig {
        WakeConfig {
            max_wakes: WAKE_MAX_DEFAULT as u32,
            retry_secs: WAKE_RETRY_MIN_DEFAULT * 60,
            dialog_secs: DIALOG_STUCK_MIN_DEFAULT * 60,
            stuck_secs: crate::fleet_actual::STUCK_COMPACT_MIN_DEFAULT * 60,
            boot_wake_max_age_secs: BOOT_WAKE_MAX_AGE_MIN_DEFAULT * 60,
        }
    }
}

/// A positive whole number in the variable `name`, `default` where it is not set; where it is
/// set to anything else that value is ignored after `warn` says one line: ensure never fails
/// for it.
fn positive(
    get: &dyn Fn(&str) -> Option<String>,
    warn: &dyn Fn(&str),
    name: &str,
    default: u64,
) -> u64 {
    let Some(said) = get(name) else {
        return default;
    };
    match said.parse::<u64>() {
        Ok(n) if n > 0 => n,
        _ => {
            warn(&format!(
                "fleet ensure: {name} is `{}`, not a positive whole number: ignored, using {default}",
                printable(&said)
            ));
            default
        }
    }
}

impl WakeConfig {
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>, warn: &dyn Fn(&str)) -> WakeConfig {
        WakeConfig {
            max_wakes: u32::try_from(positive(get, warn, WAKE_MAX_ENV, WAKE_MAX_DEFAULT))
                .unwrap_or(u32::MAX),
            retry_secs: positive(get, warn, WAKE_RETRY_MIN_ENV, WAKE_RETRY_MIN_DEFAULT)
                .saturating_mul(60),
            dialog_secs: positive(get, warn, DIALOG_STUCK_MIN_ENV, DIALOG_STUCK_MIN_DEFAULT)
                .saturating_mul(60),
            stuck_secs: stuck_compact_minutes(get, warn).saturating_mul(60),
            boot_wake_max_age_secs: positive(
                get,
                warn,
                BOOT_WAKE_MAX_AGE_MIN_ENV,
                BOOT_WAKE_MAX_AGE_MIN_DEFAULT,
            )
            .saturating_mul(60),
        }
    }
}

/// One running claude: its pid and the process's start (`Proc::start`, the 22nd field of
/// `/proc/<pid>/stat`; `None` where it cannot be read). A pid alone is reused; the same pair
/// is the same process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeId {
    pub pid: u32,
    pub start: Option<u64>,
}

/// One stop of one conversation, and what was done about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    /// The `uuid` of the line that stopped it (`fleet_actual::Health::episode`).
    pub key: String,
    /// `compact-stuck` or `api-error`.
    pub health: String,
    /// Wakes typed, counted before the keys go.
    pub wakes: u32,
    pub last_wake_at: Option<u64>,
    /// The max was used and it was still stopped after the interval: kept until it is over.
    #[serde(default)]
    pub gave_up: bool,
    /// When the board was last told of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_at: Option<u64>,
    /// The claude it belongs to: an episode ends when that process is replaced. A state file
    /// from before this has none, which is a different claude.
    #[serde(default)]
    pub claude: Option<ClaudeId>,
    /// How the last wake that was counted ended, when it ended in one of `woken` or
    /// `not-submitted` (a wake that stopped half way says nothing): what the WAKE column shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
    /// The wake text typed for this episode, fixed when its first try was saved before the
    /// keys (the same save, and taken back with the count where no key went): every later
    /// try of the same episode types and compares against exactly this text, even where
    /// the supervisor state -- and so the sentence `wake_text` would build now -- changed
    /// meanwhile, so a copy an earlier try left in the box is recognised as this wake's
    /// own and never read as a person's draft. It is kept only while an earlier try's text
    /// may still be in the box: a try that ended `woken` (the Enter confirmed, the box
    /// empty) clears it, so the next try of the same episode builds its text again from
    /// the row's nudge and the supervisor state then; `not-submitted`, and a try whose
    /// outcome is unknown, keep it. A new episode builds its text again; a state file
    /// from before this field has none, and its first try builds it as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nudge: Option<String>,
}

/// A dialog on the screen, since when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dialog {
    pub since: u64,
    /// The claude it is on the screen of (as `Episode::claude`).
    #[serde(default)]
    pub claude: Option<ClaudeId>,
    /// It lasted `CLAUDECAT_DIALOG_STUCK_MIN` minutes.
    #[serde(default)]
    pub stuck: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_at: Option<u64>,
    /// The question of `asks_to_run`, not one the claude's status tells of.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asks: bool,
}

/// What the wake keeps of one row in the ensure state file. A file written before the wake has
/// none of it and reads as empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode: Option<Episode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog: Option<Dialog>,
}

/// A board wake that was tried and not confirmed: the first id of the batch it is of, and how
/// many tries sent keys. A skip or a draft sends none and waits instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingBoardWake {
    /// The lowest id of the batch: the nudge names it, and while the batch waits the cursor
    /// does not move, so this stays the same and the nudge with it.
    pub first: u64,
    /// Tries that sent keys.
    pub tries: u32,
    /// The nudge text of the batch, fixed when it started: it is made of the board, `first`,
    /// the row's `to` and, where the batch was judged by a receipt, that receipt with the
    /// reader and the row's names (never message content), and while the batch waits it is
    /// what is typed and what a copy in the
    /// box is compared with, even if the row's `to` was changed meanwhile. Which of the two
    /// texts a batch carries is the judgement of the round that started it; a copy of either
    /// text in the box is recognised as ours (`board_round` hands `submit_nudge` the other
    /// alongside it). A file from before this field has none: the text is built from `first`.
    #[serde(default)]
    pub nudge: String,
}

/// A board nudge that was confirmed (typed and its Enter taken), kept so that what it named
/// is watched until the claude has read it: the highest id it was nudged for, when it went,
/// and how many reminders of the same unread messages have gone since. Set only where the
/// batch was judged by a receipt (`board_round`); a confirmed nudge under the cursor alone
/// moves the cursor past its batch as before and sets none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToldBoardWake {
    /// The highest id nudged for.
    pub highest: u64,
    /// When the last nudge or reminder of it was confirmed.
    pub at: u64,
    /// Reminders of the same unread messages confirmed since.
    pub reminders: u32,
}

/// What the board wake keeps of one row in the ensure state file: the board of the row's
/// `wake_on` this is the cursor of (another board, after `set` changed the row, starts afresh),
/// where that board was read to, a wake that did not take, and a confirmed nudge its messages
/// have not been read past yet. A file from before `wake_on` has none, and a row without
/// `wake_on` keeps none; a file from before `told` reads with none, its cursor the baseline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardState {
    pub board: String,
    /// The last id dealt with; 0 where the board was empty at its first sight. History is
    /// never woken for. A batch judged by a receipt does not move it: the messages stay
    /// readable from it until they are read, reminded of to the limit, or given up on.
    pub cursor: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingBoardWake>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<ToldBoardWake>,
    /// When the board was last told a codex wake could not be delivered or was not
    /// answered (`notify_board_fallback`'s throttle, as an episode's `notified_at`): a
    /// file from before this has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_at: Option<u64>,
    /// Nobody was woken for what is at or below this id: where the patrol's first sight put the
    /// cursor, until a delivering watcher, which knows what of it is unread, goes back (#44).
    /// `watch_round` then clears it, or with no receipt lowers it to where it starts. A file
    /// from before this has none, and its cursor stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_sight: Option<u64>,
}

impl WakeState {
    pub fn is_empty(&self) -> bool {
        self.episode.is_none() && self.dialog.is_none()
    }

    /// What the row's wake is as of now, while an episode lasts: `dialog-stuck`, `cannot-wake`,
    /// `not-submitted` (the last wake was typed and not taken), `woken` (a wake was typed and the
    /// episode is not over), or none.
    pub fn label(&self) -> Option<&'static str> {
        if self.dialog.as_ref().is_some_and(|d| d.stuck) {
            Some(DIALOG_STUCK)
        } else if self.episode.as_ref().is_some_and(|e| e.gave_up) {
            Some(CANNOT_WAKE)
        } else if self.episode.as_ref().is_some_and(|e| e.wakes > 0) {
            let not_submitted = self
                .episode
                .as_ref()
                .is_some_and(|e| e.last.as_deref() == Some(NOT_SUBMITTED));
            Some(if not_submitted { NOT_SUBMITTED } else { WOKEN })
        } else {
            None
        }
    }
}

/// The board a notice is posted to, and read from. A seam: the tests' is a fake that touches no
/// network.
pub trait Board {
    /// `llm4cc board post <board> --to <to> --author <author> --body <body>`.
    fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String>;
    /// `llm4cc board read <board> --since <since> --reader claudecat-ensure --json`, or
    /// `--last 1` where `since` is `None` (the first read of a board), the reader always
    /// `ENSURE_READER`: its messages, each (id, author, body). `Err` says why they cannot be
    /// read, in words that are none of their text.
    fn read(&self, board: &str, since: Option<u64>) -> Result<Vec<BoardMessage>, String>;
    /// `llm4cc board pending <board> --to <reader> --json`: how far the reader `reader` has
    /// read this board (its receipt; `None` where the server has none, a `null` receipt).
    /// Only the receipt is kept: of the reply's pending messages nothing is read, for
    /// whether the reader is behind is told by a `read` from the receipt (`board_round`).
    /// `Err` says why it cannot be told, in the words `read` uses. Asking marks nothing read.
    fn pending(&self, board: &str, reader: &str) -> Result<Option<u64>, String>;
    /// `llm4cc board dispatch list <board> --to <to> [--reader <reader>] --json`: the marked
    /// dispatches for these names that nobody has taken. Asking marks nothing read.
    fn dispatches(
        &self,
        board: &str,
        to: &str,
        reader: Option<&str>,
    ) -> Result<Vec<MarkedDispatch>, String> {
        let _ = (board, to, reader);
        Err("this board lists no dispatches".to_owned())
    }
}

/// An open marked dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkedDispatch {
    pub id: u64,
    /// When it was marked, in seconds.
    pub marked_at: u64,
    /// The reader asked for has read it.
    pub read: bool,
}

/// One message of a board as `Board::read` gives it: (id, author, body). The author and the
/// body are read for the `To:` match only; of a message nothing but its id is ever written
/// anywhere (`wake_on`'s rule).
pub type BoardMessage = (u64, String, String);

/// The messages of a board reply's rows, each (id, author, body) as `Board::read` gives them;
/// a row of any other shape is `why`, in words that are none of its text.
fn board_messages(rows: &[serde_json::Value], why: &str) -> Result<Vec<BoardMessage>, String> {
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let (Some(id), Some(author), Some(body)) = (
            row["id"].as_u64(),
            row["author"].as_str(),
            row["body"].as_str(),
        ) else {
            return Err(why.to_owned());
        };
        messages.push((id, author.to_owned(), body.to_owned()));
    }
    Ok(messages)
}

/// `llm4cc`, the program that posts and reads (under the PATH of a systemd user unit it is not
/// on, so `search` is put in front of the PATH: `~/.local/bin` and `~/.cargo/bin`).
#[derive(Clone)]
pub struct Llm4cc {
    pub program: PathBuf,
    pub search: Vec<PathBuf>,
}

impl Llm4cc {
    /// The command as it is run: its stdio closed but for what the caller opens, and the search
    /// path in front of the PATH.
    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut path: Vec<PathBuf> = self.search.clone();
        if let Some(rest) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&rest));
        }
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            // ensure's own environment names no reader either — but that alone keeps no
            // `read` from marking anything read: llm4cc falls back to `~/.secrets` for a
            // reader, so every read carries `--reader claudecat-ensure` itself (`read`
            // below). Posts name their author already (`--author`).
            .env_remove("AIB_NAME")
            .env_remove("AIB_SELF")
            .env_remove("AIB_AUTHOR");
        if let Ok(joined) = std::env::join_paths(path) {
            command.env("PATH", joined);
        }
        command
    }
}

/// `llm4cc` run to its end, its stdout as `command` has it: `Ok` what it wrote there (nothing,
/// where it is closed); `Err` why its answer cannot be used. Over `POST_TIMEOUT` it is killed
/// and the read is tried again by the next round.
pub(crate) fn run(command: Command) -> Result<Vec<u8>, String> {
    match run_bounded(command, POST_TIMEOUT)? {
        (Some(0), said, _) => Ok(said),
        (_, _, true) => Err("permission-denied".into()),
        (Some(code), _, _) => Err(format!("llm4cc exited {code}")),
        (None, _, _) => Err("llm4cc was killed by a signal".to_owned()),
    }
}

/// Like [`run`], but for a call that is expected to block on its own clock (a
/// `board wait` listening for its `--timeout`): it is killed and reaped only
/// past `timeout`, and the exit code is returned with the stdout instead of
/// being turned into an error, so 124 (a normal timeout) and 2 (usage) stay
/// distinguishable from a failure.
pub(crate) fn run_with_timeout(
    command: Command,
    timeout: Duration,
) -> Result<(Option<i32>, Vec<u8>), String> {
    run_bounded(command, timeout).map(|(code, said, _)| (code, said))
}

/// One `llm4cc` run under `timeout`, sharing [`run`]'s spawn, stderr sniff and
/// stdout reader: `(exit code, stdout, permission-denied seen on stderr)`.
/// Over the timeout the child is killed and waited for (reaped) here, so no
/// caller is left with a zombie or a load-bearing orphan.
fn run_bounded(
    mut command: Command,
    timeout: Duration,
) -> Result<(Option<i32>, Vec<u8>, bool), String> {
    let mut child = command
        .spawn()
        .map_err(|e| format!("llm4cc cannot be run: {e}"))?;
    // Doctor opts into stderr only to classify access failures. Drain the pipe
    // concurrently and never forward board diagnostics or credentials.
    let denied = child.stderr.take().map(|mut stderr| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.by_ref().take(8192).read_to_end(&mut buf);
            let text = String::from_utf8_lossy(&buf).to_lowercase();
            let _ = tx.send(
                [
                    "permission denied",
                    "unauthorized",
                    "forbidden",
                    "401 unauthorized",
                    "403 forbidden",
                ]
                .iter()
                .any(|s| text.contains(s)),
            );
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        });
        rx
    });
    let deadline = Instant::now() + timeout;
    // Its stdout is read while it runs: a reply past the pipe's buffer (a read of a board can be
    // 150 KB) blocks llm4cc on its write for as long as nobody reads, and it would never exit.
    let (sender, reader) = std::sync::mpsc::channel();
    match child.stdout.take() {
        Some(mut stdout) => {
            std::thread::spawn(move || {
                let mut said = Vec::new();
                let _ = stdout.read_to_end(&mut said);
                let _ = sender.send(said);
            });
        }
        None => drop(sender),
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let denied = !status.success()
                    && denied
                        .is_some_and(|rx| rx.recv_timeout(Duration::from_millis(200)) == Ok(true));
                // the pipe ends with the child; a process of its own that holds it open is
                // waited for no longer than the deadline (at least a second)
                let left = if status.success() {
                    deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_secs(1))
                } else {
                    // a failed run is told at once, whatever still holds its pipe
                    Duration::from_secs(1)
                };
                // closed (no pipe was asked for) is nothing said
                let said = match reader.recv_timeout(left) {
                    Ok(said) => said,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Vec::new(),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) if status.success() => {
                        return Err(format!("llm4cc did not end within {} s", timeout.as_secs()));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Vec::new(),
                };
                return Ok((status.code(), said, denied));
            }
            Ok(None) => {}
            Err(e) => return Err(format!("llm4cc cannot be waited for: {e}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("llm4cc did not end within {} s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Board for Llm4cc {
    fn post(&self, board: &str, to: &str, author: &str, body: &str) -> Result<(), String> {
        let mut command = self.command(&[
            "board", "post", board, "--to", to, "--author", author, "--body", body,
        ]);
        command.stdout(Stdio::null());
        run(command).map(|_| ())
    }

    fn read(&self, board: &str, since: Option<u64>) -> Result<Vec<BoardMessage>, String> {
        let since = since.map(|id| id.to_string());
        // `--reader ENSURE_READER` on every read, the first sight's `--last 1` included: an
        // explicit reader is the only thing that keeps llm4cc from marking the board read
        // for the machine's default name (its environment, else `~/.secrets`)
        let args: Vec<&str> = match since.as_deref() {
            Some(id) => vec![
                "board",
                "read",
                board,
                "--since",
                id,
                "--reader",
                ENSURE_READER,
                "--json",
            ],
            None => vec![
                "board",
                "read",
                board,
                "--last",
                "1",
                "--reader",
                ENSURE_READER,
                "--json",
            ],
        };
        let mut command = self.command(&args);
        command.stdout(Stdio::piped());
        let said = run(command)?;
        // the reply's shape is llm4cc's own; anything else is a short reason, never a piece of
        // the messages it may have carried
        let reply: serde_json::Value =
            serde_json::from_slice(&said).map_err(|_| "llm4cc did not answer JSON".to_owned())?;
        let rows = reply["messages"]
            .as_array()
            .ok_or_else(|| "llm4cc did not answer its messages".to_owned())?;
        board_messages(rows, "llm4cc did not answer its messages")
    }

    fn pending(&self, board: &str, reader: &str) -> Result<Option<u64>, String> {
        let mut command = self.command(&["board", "pending", board, "--to", reader, "--json"]);
        command.stdout(Stdio::piped());
        let said = run(command)?;
        // as `read`: the reply's shape is llm4cc's own; of it only the receipt of the board
        // asked for is kept — its pending messages are never read here (whether the reader
        // is behind is told by a `read` from the receipt, `board_round`)
        let reply: serde_json::Value =
            serde_json::from_slice(&said).map_err(|_| "llm4cc did not answer JSON".to_owned())?;
        let wrong = || "llm4cc did not answer its receipt".to_owned();
        let boards = reply["boards"].as_array().ok_or_else(wrong)?;
        let entry = boards
            .iter()
            .find(|row| row["board"].as_str() == Some(board))
            .ok_or_else(wrong)?;
        match entry.get("receipt") {
            Some(serde_json::Value::Null) => Ok(None),
            Some(receipt) => receipt.as_u64().ok_or_else(wrong).map(Some),
            None => Err(wrong()),
        }
    }

    fn dispatches(
        &self,
        board: &str,
        to: &str,
        reader: Option<&str>,
    ) -> Result<Vec<MarkedDispatch>, String> {
        let mut args = vec!["board", "dispatch", "list", board, "--to", to];
        args.extend(reader.into_iter().flat_map(|r| ["--reader", r]));
        args.push("--json");
        let mut command = self.command(&args);
        command.stdout(Stdio::piped());
        let said = run(command)?;
        let wrong = || "llm4cc did not answer its dispatches".to_owned();
        let reply: serde_json::Value = serde_json::from_slice(&said).map_err(|_| wrong())?;
        if reply["truncated"].as_bool() == Some(true) {
            return Err("llm4cc did not answer all the dispatches".to_owned());
        }
        reply["dispatches"]
            .as_array()
            .ok_or_else(wrong)?
            .iter()
            .filter(|d| d["state"].as_str() == Some("open"))
            .map(|d| {
                Some(MarkedDispatch {
                    id: d["id"].as_u64()?,
                    marked_at: d["marked_at"].as_u64()? / 1000,
                    read: d["read"].as_bool()?,
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(wrong)
    }
}

/// One decision of a row's wake as it is written down: a line of the ensure log, with the row,
/// the health, the episode key and the action. Nothing of a transcript or a pane.
struct Log<'a, 'e> {
    env: &'a Env<'e>,
    session: &'a str,
    health: &'a str,
}

impl Log<'_, '_> {
    fn line(&self, episode: Option<&str>, action: &str) {
        let line = json!({
            "ts": rfc3339_utc(self.env.clock.now()),
            "kind": "wake",
            "session": self.session,
            "health": self.health,
            "episode": episode,
            "action": printable(action),
        });
        if let Err(e) = append_log(&self.env.paths.log(), &line.to_string()) {
            (self.env.say)(&format!(
                "fleet ensure: a line could not be appended to {} ({e}).",
                self.env.paths.log().display()
            ));
        }
    }
}

/// One round of a dialog that stands on the screen of the row's claude: once it has stood for
/// `CLAUDECAT_DIALOG_STUCK_MIN` minutes the row's `notify` is told, or the fleet's `patrol_notify`
/// where the row has none. `asks`: it is the question of `asks_to_run`.
#[allow(clippy::too_many_arguments)]
fn dialog(
    env: &Env,
    state: &mut StateFile,
    key: &str,
    row: &SessionRow,
    claude: ClaudeId,
    log: &Log,
    now: u64,
    asks: bool,
) -> String {
    let wake = &mut state.rows.entry(key.to_owned()).or_default().wake;
    // the one kind answered and the other come since: another question, told of afresh
    wake.dialog.take_if(|d| d.asks != asks);
    let dialog = wake.dialog.get_or_insert(Dialog {
        since: now,
        claude: Some(claude),
        stuck: false,
        notified_at: None,
        asks,
    });
    let stood = now.saturating_sub(dialog.since);
    let minutes = stood / 60;
    if stood < env.wake.dialog_secs {
        let action = format!("dialog-waiting:{minutes}-min");
        log.line(None, &action);
        return action;
    }
    dialog.stuck = true;
    log.line(None, DIALOG_STUCK);
    let mut text = match asks {
        true => format!("停在「Run anyway?」已 {minutes} 分鐘，等監督回答"),
        false => format!("dialog for {minutes} min"),
    };
    if row.notify.is_some() {
        notify(env, log, row, None, &text, &mut dialog.notified_at);
    } else if notice_due(dialog.notified_at, now) {
        match default_recipients(env, row) {
            Ok(Some((board, to))) => {
                text.push_str("。請轉告監督，不要代按");
                // the first is to wake who it is for; the hourly ones after it are not
                // and one to everybody would wake the row itself
                let all = to
                    .split(',')
                    .any(|n| n == "*" || n.eq_ignore_ascii_case("all"));
                let author = if dialog.notified_at.is_none() && !all {
                    crate::fleet_dispatch::AUTHOR.to_owned()
                } else {
                    notice_author(env)
                };
                let at = &mut dialog.notified_at;
                post_notice(env, log, row, None, (&board, &to), &author, &text, at);
            }
            Ok(None) => {}
            Err(e) => log.line(None, &format!("notify-failed: {e}")),
        }
    }
    DIALOG_STUCK.to_owned()
}

/// The fleet's `patrol_notify` without the names `row` itself is woken for: a wake typed into it
/// would take the question away. `None` where that leaves nobody.
fn default_recipients(env: &Env, row: &SessionRow) -> Result<Option<(String, String)>, String> {
    let Some(target) = (env.patrol_notify)()? else {
        return Ok(None);
    };
    let (board, to) = parse_notify(&target)?;
    let own = match row.wake_on.as_deref().map(parse_wake_on) {
        Some(Ok((own_board, own))) if own_board == board => own,
        _ => String::new(),
    };
    let others: Vec<&str> = to
        .split(',')
        .filter(|name| !name.is_empty() && !own.split(',').any(|o| o.eq_ignore_ascii_case(name)))
        .collect();
    Ok((!others.is_empty()).then(|| (board, others.join(","))))
}

/// The author of a notice that wakes nobody (`is_for_row`).
fn notice_author(env: &Env) -> String {
    let host = env.self_host.as_deref().unwrap_or("?");
    format!("claudecat@{}", printable(host))
}

/// Whether a notice last given at `notified_at` is due again.
fn notice_due(notified_at: Option<u64>, now: u64) -> bool {
    notified_at.is_none_or(|at| now.saturating_sub(at) >= NOTIFY_REPEAT_MIN * 60)
}

/// Tell the board of `row` — when the row names one — that `text` is so, unless it was told less
/// than `NOTIFY_REPEAT_MIN` minutes ago (`notified_at`). A post that fails is logged and
/// `notified_at` is left as it was, so the next round tries again.
fn notify(
    env: &Env,
    log: &Log,
    row: &SessionRow,
    episode: Option<&str>,
    text: &str,
    notified_at: &mut Option<u64>,
) {
    let Some(target) = row.notify.as_deref() else {
        return;
    };
    let now = env.clock.now();
    if !notice_due(*notified_at, now) {
        return;
    }
    let Ok((board, to)) = parse_notify(target) else {
        log.line(
            episode,
            "notify-failed: the row's notify is not aib:<board>:<to>",
        );
        return;
    };
    let author = notice_author(env);
    let to = (board.as_str(), to.as_str());
    post_notice(env, log, row, episode, to, &author, text, notified_at);
}

#[allow(clippy::too_many_arguments)]
fn post_notice(
    env: &Env,
    log: &Log,
    row: &SessionRow,
    episode: Option<&str>,
    (board, to): (&str, &str),
    author: &str,
    text: &str,
    notified_at: &mut Option<u64>,
) {
    let host = env.self_host.as_deref().unwrap_or("?");
    // a notice that needs a person gains the AFK line while the supervisor is away; it still
    // goes to the board the row names -- claudecat writes no cort question
    let body = format!(
        "{}/{}: {text}{}",
        printable(host),
        row.session,
        env.supervisor.notice_suffix()
    );
    match env.board.post(board, to, author, &body) {
        Ok(()) => {
            *notified_at = Some(env.clock.now());
            log.line(episode, "notified");
        }
        Err(e) => log.line(episode, &format!("notify-failed: {e}")),
    }
}

/// What this run's latest attempt found of the way from the board to a row whose agent runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Works,
    /// Until somebody chooses a pane: the reason word (`route::needs_choice`).
    Blocked(&'static str),
    /// Cannot be told.
    Unknown,
}

/// A row whose board messages do not reach its running agent, in the ensure state file until they
/// do again (`tell_unreached`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unreached {
    /// The first of the `rounds` ensure runs in a row that found it so.
    pub since: u64,
    pub rounds: u32,
    /// When somebody was last told, whatever the reason was then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<u64>,
    /// The (board, to, author) the notice of `told` could not be posted with, tried again each round
    /// as they are: who is the author says whether it wakes them, whatever the row has now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owed: Vec<(String, String, String)>,
}

/// Runs in a row that find a row unreached before anybody is told: an agent that is being
/// restarted is not news.
const UNREACHED_ROUNDS: u32 = 2;
/// How long nobody is told of the same row again.
const UNREACHED_REPEAT_SECS: u64 = 24 * 60 * 60;

/// Tell somebody of each row whose board messages wait for a pane to be chosen, by what `wake_row`
/// found (`StateFile::reach`), once a run and never on a dry one: the row's `notify`, else those
/// who can help (`fleet_dispatch::helpers`). The squad's rows are read only when a notice is due.
/// What could not be read or posted is logged and tried by the next run.
pub fn tell_unreached(env: &Env, state: &mut StateFile, listed: &[Listed]) {
    let now = env.clock.now();
    let before = state.unreached.clone();
    let mut squads = None;
    for row in listed.iter().filter_map(Listed::row) {
        let reason = match state.reach.remove(&row.session) {
            Some(Reach::Blocked(reason)) => reason,
            Some(Reach::Works) => {
                state.unreached.remove(&row.session);
                continue;
            }
            Some(Reach::Unknown) => continue,
            // its agent does not run: whatever comes after is not in a row with what was before
            None => {
                if let Some(u) = state.unreached.get_mut(&row.session) {
                    u.rounds = 0;
                }
                continue;
            }
        };
        let u = state.unreached.entry(row.session.clone()).or_default();
        if u.rounds == 0 {
            u.since = now;
        }
        u.rounds = u.rounds.saturating_add(1);
        let quiet = u
            .told
            .is_some_and(|at| now.saturating_sub(at) < UNREACHED_REPEAT_SECS);
        if u.rounds < UNREACHED_ROUNDS || (quiet && u.owed.is_empty()) {
            continue;
        }
        let log = Log {
            env,
            session: &row.session,
            health: "-",
        };
        let to = if quiet {
            std::mem::take(&mut u.owed)
        } else {
            match unreached_recipients(env, &row, &mut squads) {
                Ok(to) => to,
                Err(e) => {
                    log.line(None, &format!("notify-failed: {e}"));
                    continue;
                }
            }
        };
        if to.is_empty() {
            let why = format!(
                "unreached:{reason}: nobody to tell: no notify, and no enabled flagship or other row of its squad to wake"
            );
            log.line(None, &why);
            eprintln!("fleet ensure: {}: {why}", row.session);
            continue;
        }
        let host = printable(env.self_host.as_deref().unwrap_or("?"));
        let session = &row.session;
        let body = format!(
            "{host}/{session}：從 {} 起，板上給它的訊息送不到（{reason}）。\
             請在 {host} 先預覽 `claudecat fleet inbox target --session {session}`，\
             確認是哪個 pane 後套用 `claudecat fleet inbox target --session {session} --pane %ID --apply`。{}",
            crate::fleet_report::local_time(u.since),
            env.supervisor.notice_suffix()
        );
        let all = to.len();
        let mut failed = Vec::new();
        for (board, name, author) in to {
            match env.board.post(&board, &name, &author, &body) {
                Ok(()) => log.line(None, "notified"),
                Err(e) => {
                    log.line(None, &format!("notify-failed: {e}"));
                    failed.push((board, name, author));
                }
            }
        }
        if quiet {
            u.owed = failed;
        } else if failed.len() < all {
            u.told = Some(now);
            u.owed = failed;
        }
        // a run killed at a later row must not tell of this one again
        save_outcome(env, state, &log);
    }
    if state.unreached == before {
        return;
    }
    if let Err(e) = state.save(&env.paths.state()) {
        (env.say)(&format!(
            "fleet ensure: the state file {} could not be written ({e}).",
            env.paths.state().display()
        ));
    }
}

/// The (board, to, author) to tell that `row` is not reached. `claudecat@...` wakes nobody, as for
/// every notice to a `notify`; those who are to help are to be woken. `squads` keeps the one reading
/// of the squads' rows for the other rows of the run.
fn unreached_recipients(
    env: &Env,
    row: &SessionRow,
    squads: &mut Option<Result<Vec<Listed>, String>>,
) -> Result<Vec<(String, String, String)>, String> {
    if let Some(notify) = &row.notify {
        let (board, to) = parse_notify(notify)?;
        let host = printable(env.self_host.as_deref().unwrap_or("?"));
        return Ok(vec![(board, to, format!("claudecat@{host}"))]);
    }
    let (Some(squad), Some(wake_on)) = (&row.squad, &row.wake_on) else {
        return Ok(Vec::new());
    };
    let (board, _) = parse_wake_on(wake_on)?;
    match squads.get_or_insert_with(|| (env.squads)()) {
        Ok(rows) => {
            Ok(
                crate::fleet_dispatch::helpers(rows, &row.host, &row.session, squad, &board)
                    .into_iter()
                    .map(|(board, to)| (board, to, crate::fleet_dispatch::AUTHOR.to_owned()))
                    .collect(),
            )
        }
        Err(e) => Err(format!("the squad's rows cannot be read: {e}")),
    }
}

/// The pane of `session` the claude `pid` runs below: exactly one, or `None`.
fn pane_of<'p>(procs: &ProcSnapshot, panes: &[&'p Pane], pid: u32) -> Option<&'p Pane> {
    match panes
        .iter()
        .copied()
        .filter(|p| procs.is_below(pid, p.pane_pid))
        .collect::<Vec<_>>()
        .as_slice()
    {
        [one] => Some(one),
        _ => None,
    }
}

/// Whether a client that looks at the window of `pane` typed within `attended_window`
/// (`fleet_tmux::attended`). `Err`: the skip, as it is logged.
fn attended(env: &Env, pane: &Pane) -> Result<bool, String> {
    let clients = env
        .tmux
        .clients()
        .map_err(|_| "skip:clients-unreadable".to_owned())?;
    Ok(crate::fleet_tmux::attended(
        &clients,
        &pane.session,
        &pane.window_id,
        env.clock.now(),
        env.timing.attended_window,
    ))
}

/// One reading of a session: the process tree, its panes and its outermost claudes.
struct Look {
    procs: ProcSnapshot,
    panes: Vec<Pane>,
    claudes: Vec<u32>,
}

impl Look {
    fn now(env: &Env, session: &str) -> Look {
        let procs = env.procs.snapshot();
        let mut panes = env.tmux.panes().unwrap_or_default();
        panes.retain(|p| p.session == session);
        let pane_pids: Vec<u32> = panes.iter().map(|p| p.pane_pid).collect();
        let claudes = outermost(&procs, &claudes_below(&procs, &pane_pids));
        Look {
            procs,
            panes,
            claudes,
        }
    }

    /// The same reading narrowed to the row's own panes (`in_row_window`): a claude of
    /// another window is not counted.
    fn in_row(mut self, row: &SessionRow) -> Look {
        let own: Vec<u32> = in_row_window(row, &self.panes())
            .iter()
            .map(|p| p.pane_pid)
            .collect();
        self.panes.retain(|p| own.contains(&p.pane_pid));
        self.claudes = outermost(&self.procs, &claudes_below(&self.procs, &own));
        self
    }

    /// The reading for a board wake: the separately pinned pane where one is, which may be in
    /// any window, else the row's own panes.
    fn for_board(env: &Env, row: &SessionRow, pid: u32) -> Result<Self, String> {
        let mut look = Self::now(env, &row.session);
        if let Some(target) = crate::fleet_inbox::route::patrol(env, row, &look.procs, false)? {
            if target.pid != pid || look.panes.iter().any(|p| p.held) {
                return Err("skip:target-changed-or-held".into());
            }
            look.panes
                .retain(|p| p.pane_id == target.pane && p.pane_pid == target.pane_pid);
            if look.panes.len() != 1 {
                return Err("skip:target-changed".into());
            }
            look.claudes = outermost(&look.procs, &claudes_below(&look.procs, &[target.pane_pid]));
            return Ok(look);
        }
        Ok(look.in_row(row))
    }

    fn panes(&self) -> Vec<&Pane> {
        self.panes.iter().collect()
    }
}

/// What the claude `pid`'s own files say of it now.
fn files_of(env: &Env, procs: &ProcSnapshot, pid: u32) -> ClaudeFiles {
    claude_files(
        env.procs,
        procs,
        &env.home,
        pid,
        env.clock.now(),
        env.wake.stuck_secs,
    )
}

/// tmux's guard for keys into the pane of `pane_pid`, whose foreground is `comm`.
fn guard_of(env: &Env, pane_pid: u32, comm: String) -> Guard {
    Guard {
        pane_pid,
        idle_since: env.clock.now().saturating_sub(env.timing.attended_window),
        comm,
    }
}

/// What stands in the way of typing into `pid`'s pane, from one reading of the machine: `Ok` the
/// pane and the claude's own name for tmux's guard, `Err` the reason to skip, as it is logged.
/// Claude is idle at its prompt (its pid file's status), the session is not held, no client that looks at
/// its window typed within `attended_window`, the pane is not in a mode and not dead, and the claude is the
/// foreground process of the pane's terminal, so the keys land in its prompt and in nothing else.
fn can_type<'p>(
    env: &Env,
    panes: &[&'p Pane],
    procs: &ProcSnapshot,
    pid: u32,
    files: &ClaudeFiles,
) -> Result<(&'p Pane, String), String> {
    if !at_prompt(files.status.as_deref()) {
        return Err("skip:not-idle".to_owned());
    }
    if panes.iter().any(|p| p.held) {
        return Err("skip:held".to_owned());
    }
    let Some(pane) = pane_of(procs, panes, pid) else {
        return Err("skip:no-single-pane".to_owned());
    };
    if attended(env, pane)? {
        return Err("skip:attended".to_owned());
    }
    if pane.in_mode || pane.dead {
        return Err("skip:pane-busy".to_owned());
    }
    let comm = procs.comm(pid).unwrap_or_default();
    if !crate::fleet::is_claude_comm(comm) || !procs.is_foreground(pid) {
        return Err("skip:claude-not-in-foreground".to_owned());
    }
    Ok((pane, comm.to_owned()))
}

/// The wake of one row whose claude runs in its session (`Judged::ClaudeHere`), once, as ensure
/// goes over its rows: the state of the row's episode and dialog updated, what was decided
/// written to the log, the board told where the row says so, and `outcome.wake` set. Never on a
/// dry run, which types nothing and writes nothing.
pub fn wake_row(env: &Env, state: &mut StateFile, row: &SessionRow, outcome: &mut RowOutcome) {
    let panes = match env.tmux.panes() {
        Ok(panes) => panes,
        Err(_) => return,
    };
    let session_panes: Vec<&Pane> = panes.iter().filter(|p| p.session == row.session).collect();
    let procs = env.procs.snapshot();
    let pane_pids: Vec<u32> = session_panes.iter().map(|p| p.pane_pid).collect();
    // Recovery types only into the row's window, where it names one. Only the board may follow
    // a separately pinned pane, even when the original Claude is still running.
    let claudes = outermost(&procs, &claudes_below(&procs, &pane_pids));
    let own_pids: Vec<u32> = in_row_window(row, &session_panes)
        .iter()
        .map(|p| p.pane_pid)
        .collect();
    let own = outermost(&procs, &claudes_below(&procs, &own_pids));
    let mut allow_board = row.wake_on.is_some();
    if allow_board {
        let found = crate::fleet_inbox::route::patrol(env, row, &procs, true);
        let reach = match &found {
            Ok(_) => Reach::Works,
            Err(why) => {
                crate::fleet_inbox::route::needs_choice(why).map_or(Reach::Unknown, Reach::Blocked)
            }
        };
        state.reach.insert(row.session.clone(), reach);
        match found {
            Err(reason) => {
                outcome
                    .detail
                    .push_str(&printable(&format!("; board: skip:{reason}")));
                allow_board = false;
            }
            Ok(Some(target))
                if !claudes.is_empty()
                    && (target.program == "codex" || claudes.len() > 1 || own != claudes) =>
            {
                allow_board = false;
                let waker = if target.program == "codex" {
                    BoardWaker::Codex
                } else {
                    BoardWaker::Claude
                };
                let pid = target.pid;
                if waker == BoardWaker::Codex
                    || (claudes.contains(&pid)
                        && wakeable_idle(files_of(env, &procs, pid).health.as_deref()))
                {
                    let id = ClaudeId {
                        pid,
                        start: procs.procs.get(&pid).and_then(|p| p.start),
                    };
                    let log = Log {
                        env,
                        session: &row.session,
                        health: &target.program,
                    };
                    if let Some(action) = board_round(env, state, row, &id, &log, waker) {
                        outcome
                            .detail
                            .push_str(&printable(&format!("; board: {action}")));
                    }
                }
            }
            Ok(Some(target)) if target.program == "codex" => {
                codex_wake_row(env, state, row, &[target.pane_pid], &procs, outcome);
                return;
            }
            Ok(Some(target)) => allow_board = claudes == [target.pid],
            Ok(None) => {}
        }
    }
    let pid = match own.as_slice() {
        [one] => *one,
        [] => {
            // a claude of another window is not this row's: left alone, and said
            if !claudes.is_empty() {
                let log = Log {
                    env,
                    session: &row.session,
                    health: "-",
                };
                log.line(None, NOT_IN_ROW_WINDOW);
                outcome
                    .detail
                    .push_str(&format!("; wake: {NOT_IN_ROW_WINDOW}"));
            }
            if allow_board {
                codex_wake_row(env, state, row, &own_pids, &procs, outcome);
            }
            return;
        }
        _ => return,
    };
    let now = env.clock.now();
    let files = claude_files(env.procs, &procs, &env.home, pid, now, env.wake.stuck_secs);
    let key = StateFile::key(&row.session, row.window.as_deref(), &row.updated_at);
    let health = files.health.clone();
    let name = health.as_deref().unwrap_or("-");
    let log = Log {
        env,
        session: &row.session,
        health: name,
    };
    let claude = ClaudeId {
        pid,
        start: procs.procs.get(&pid).and_then(|p| p.start),
    };
    // an episode and a dialog belong to one claude process: another one in the session (it was
    // restarted) starts afresh
    if let Some(entry) = state.rows.get_mut(&key) {
        let wake = &mut entry.wake;
        let other = wake
            .episode
            .as_ref()
            .is_some_and(|e| e.claude != Some(claude))
            || wake
                .dialog
                .as_ref()
                .is_some_and(|d| d.claude != Some(claude));
        if other {
            let dropped = wake.episode.take();
            wake.dialog = None;
            log.line(dropped.as_ref().map(|e| e.key.as_str()), "claude-restarted");
        }
    }
    let mut said: Option<String> = None;
    let mut board_said: Option<String> = None;
    let mut remind_said: Option<String> = None;
    let mut resume_said: Option<String> = None;
    match health.as_deref() {
        Some(h @ (COMPACT_STUCK | API_ERROR)) => {
            let action = stuck(
                env,
                state,
                &key,
                row,
                h,
                &files,
                &session_panes,
                &claude,
                &log,
            );
            said = Some(action);
        }
        Some(DIALOG) => {
            let action = dialog(env, state, &key, row, claude, &log, now, false);
            said = Some(action);
        }
        Some(IDLE | IDLE_SHELLS) => {
            {
                let wake = &mut state.rows.entry(key.clone()).or_default().wake;
                // an episode is over once the claude is idle with no stop left in its transcript
                if let Some(over) = wake.episode.take() {
                    log.line(Some(&over.key), "recovered");
                }
            }
            // the row's board messages, only now that the claude is idle and no episode or
            // dialog is live: the stuck wake acts in its own arms and never in this round
            if allow_board {
                board_said = board_round(env, state, row, &claude, &log, BoardWaker::Claude);
            }
            // one wake a round: a reminder waits for the next where the board had something
            if board_said.is_none() {
                remind_said = remind::round(env, state, row, &claude, &log);
            }
            if row.on_demand && board_said.is_none() && remind_said.is_none() {
                resume_said = on_demand::resume(env, state, row, &claude, &log);
            }
            // a question Claude Code asks beside an idle prompt: its status says nothing of it. It
            // is told of as a dialog is, but keeps no wake away, and one that was typed has
            // taken it off the screen
            let asks = pane_of(&procs, &session_panes, pid)
                .and_then(|p| env.tmux.capture(&p.pane_id).ok())
                .map(|capture| asks_to_run(&capture));
            if asks == Some(true) {
                said = Some(dialog(env, state, &key, row, claude, &log, now, true));
            } else {
                // a screen that could not be read says nothing of the question seen before
                let wake = &mut state.rows.entry(key.clone()).or_default().wake;
                wake.dialog.take_if(|d| asks.is_some() || !d.asks);
            }
        }
        // a claude at work: any dialog is gone; the episode stays, for it may stop again at the
        // same line
        Some(BUSY) => {
            state.rows.entry(key.clone()).or_default().wake.dialog = None;
        }
        // cannot be told: nothing is changed (an unknown status is still said in the detail)
        _ => {}
    }
    if let Some(unknown) = unknown_status(&files) {
        outcome.detail.push_str(&printable(&format!(
            "; health cannot be told: status {unknown}"
        )));
    }
    outcome.wake = state.rows.get(&key).and_then(|e| e.wake.label());
    if let Some(action) = said {
        outcome
            .detail
            .push_str(&printable(&format!("; wake {name}: {action}")));
    }
    // a board wake or a reminder's is never an outcome of the wake column or of the exit code:
    // it says itself in the row's detail, as the stuck wake does
    if let Some(action) = board_said {
        outcome
            .detail
            .push_str(&printable(&format!("; board: {action}")));
    }
    if let Some(action) = remind_said {
        outcome
            .detail
            .push_str(&printable(&format!("; remind: {action}")));
    }
    if let Some(action) = resume_said {
        outcome
            .detail
            .push_str(&printable(&format!("; resume: {action}")));
    }
}

/// Whether a board wake may type into a codex where `can_type` (the claude's own checks:
/// its pid-file status at the prompt) cannot judge one: the process in front of a pane is
/// classified codex (`fleet_actual::classify_program`, the hint telling an nvm `node` from
/// any other node). The claude and codex are the only programs the board wake types into;
/// anything else keeps its `notify`-only answer.
fn is_codex(tree: &dyn ProcTree, procs: &ProcSnapshot, pid: u32) -> bool {
    procs.comm(pid).is_some_and(|comm| {
        classify_program(comm, tree.program_hint(pid).as_deref()).as_deref() == Some("codex")
    })
}

/// The codex processes in front of the panes `pane_pids` — the foreground process of a
/// pane, or the pane's own where it is the codex (a pane started with codex as its
/// command) — each once, lowest pid first.
pub(crate) fn codex_pids(tree: &dyn ProcTree, procs: &ProcSnapshot, pane_pids: &[u32]) -> Vec<u32> {
    let mut found: Vec<u32> = Vec::new();
    for &pane_pid in pane_pids {
        let candidates = [procs.foreground_pid(pane_pid), Some(pane_pid)];
        for cand in candidates.into_iter().flatten() {
            if cand == pane_pid && !procs.is_foreground(cand) {
                continue;
            }
            if is_codex(tree, procs, cand) && !found.contains(&cand) {
                found.push(cand);
            }
        }
    }
    found.sort_unstable();
    found
}

/// The board wake of a row whose session runs a codex instead of a claude
/// (`Judged::CodexHere`): only the `wake_on` round, through `board_round` with a codex
/// waker. No episode or dialog of a claude's is kept for it — a kept one of another
/// process is dropped, as a restarted claude's is in `wake_row`. The outcome's `wake`
/// column is untouched, as every board wake's is; what was decided says itself in the
/// row's detail (`; board: …`).
fn codex_wake_row(
    env: &Env,
    state: &mut StateFile,
    row: &SessionRow,
    pane_pids: &[u32],
    procs: &ProcSnapshot,
    outcome: &mut RowOutcome,
) {
    if row.wake_on.is_none() {
        return;
    }
    let pid = match codex_pids(env.procs, procs, pane_pids).as_slice() {
        [one] => *one,
        _ => return,
    };
    let codex = ClaudeId {
        pid,
        start: procs.procs.get(&pid).and_then(|p| p.start),
    };
    let key = StateFile::key(&row.session, row.window.as_deref(), &row.updated_at);
    let log = Log {
        env,
        session: &row.session,
        health: "codex",
    };
    if let Some(entry) = state.rows.get_mut(&key) {
        let wake = &mut entry.wake;
        let other = wake
            .episode
            .as_ref()
            .is_some_and(|e| e.claude != Some(codex))
            || wake
                .dialog
                .as_ref()
                .is_some_and(|d| d.claude != Some(codex));
        if other {
            wake.episode = None;
            wake.dialog = None;
            log.line(None, "codex-changed");
        }
    }
    if let Some(action) = board_round(env, state, row, &codex, &log, BoardWaker::Codex) {
        outcome
            .detail
            .push_str(&printable(&format!("; board: {action}")));
    }
}

/// The skip of a row that names a window while the claude or codex there is runs elsewhere.
const NOT_IN_ROW_WINDOW: &str = "skip:not-in-row-window";

/// The row's own panes among those of its session: those of the window it names, else all of
/// them. What is judged of the row's claude or codex, and typed into it, goes by these
/// (`fleet_ensure` too).
pub(crate) fn in_row_window<'p>(row: &SessionRow, session: &[&'p Pane]) -> Vec<&'p Pane> {
    session
        .iter()
        .copied()
        .filter(|p| row.window.as_ref().is_none_or(|w| *w == p.window))
        .collect()
}

/// Type the supervisor-return summary `text` into `row`'s pane, where that can safely be
/// done (#16): the same typing paths as a board wake — a claude through `can_type` +
/// `submit_nudge`, a codex (the manual-takeover case) through `fresh_codex_target` +
/// `submit_codex_nudge` — idle and alone in front of its pane, the session not held and
/// not attended. Where the row names a window, only the claude or codex of that window is
/// the row's (`skip:not-in-row-window` where there is one only elsewhere). `Ok(())` is 已通知： the text went into the box and was submitted
/// (a claude `woken`; a codex responded or its box emptied with the prompt taken in).
/// Anything else is `Err` with the skip as it is logged, and nothing is retried here:
/// the caller keeps the summary pending and tries again on a later tick. No `wake_on`
/// is required of the row, and no board is read.
pub fn deliver_return_text(env: &Env, row: &SessionRow, text: &str) -> Result<(), String> {
    let panes = env
        .tmux
        .panes()
        .map_err(|e| format!("skip:panes-unreadable ({e})"))?;
    let session_panes: Vec<&Pane> = panes.iter().filter(|p| p.session == row.session).collect();
    if session_panes.iter().any(|p| p.held) {
        return Err("skip:held".to_owned());
    }
    let procs = env.procs.snapshot();
    let session_pids: Vec<u32> = session_panes.iter().map(|p| p.pane_pid).collect();
    let own = in_row_window(row, &session_panes);
    let pane_pids: Vec<u32> = own.iter().map(|p| p.pane_pid).collect();
    // a claude below the row's panes: exactly one, idle, through `can_type`
    let claudes = outermost(&procs, &claudes_below(&procs, &pane_pids));
    if let [pid] = claudes.as_slice() {
        let pid = *pid;
        let files = files_of(env, &procs, pid);
        let (pane, comm) = can_type(env, &own, &procs, pid, &files)?;
        let claude = ClaudeId {
            pid,
            start: procs.procs.get(&pid).and_then(|p| p.start),
        };
        let guard = guard_of(env, pane.pane_pid, comm);
        return match submit_nudge(
            env,
            &pane.pane_id,
            &claude,
            text,
            &mut None,
            &[],
            &row.session,
            SEND_RETURN,
            &guard,
        ) {
            Ok(WOKEN) => Ok(()),
            Ok(other) => Err(format!("skip:{other}")),
            Err(stop) => Err(stop.action),
        };
    }
    if !claudes.is_empty() {
        return Err("skip:several-claudes".to_owned());
    }
    // a codex in front of a pane (the #17 path)
    match codex_pids(env.procs, &procs, &pane_pids).as_slice() {
        [pid] => {
            let pid = *pid;
            let codex = ClaudeId {
                pid,
                start: procs.procs.get(&pid).and_then(|p| p.start),
            };
            let (pane_id, pane_pid, comm) =
                fresh_codex_target(env, &codex, Look::now(env, &row.session).in_row(row))?;
            let guard = Guard {
                pane_pid,
                idle_since: env.clock.now().saturating_sub(env.timing.attended_window),
                comm,
            };
            match submit_codex_nudge(env, &pane_id, &codex, text, &row.session, &guard) {
                CodexOutcome::Responded | CodexOutcome::NoResponse => Ok(()),
                CodexOutcome::NotSubmitted => Err("skip:not-submitted".to_owned()),
                CodexOutcome::Skip { action, .. } => Err(action),
            }
        }
        [] if row.window.is_some()
            && (!claudes_below(&procs, &session_pids).is_empty()
                || !codex_pids(env.procs, &procs, &session_pids).is_empty()) =>
        {
            Err(NOT_IN_ROW_WINDOW.to_owned())
        }
        [] => Err("skip:no-claude-or-codex".to_owned()),
        _ => Err("skip:several-codex".to_owned()),
    }
}

/// Why a session is not typed into, and whether that may pass within the wait: a claude only just
/// started may not be at its prompt, or have drawn its box, yet.
fn may_pass(why: &str) -> bool {
    !matches!(
        why,
        "skip:attended" | "skip:held" | "skip:input-has-draft" | "skip:state-unwritable"
    )
}

/// A `skip:` reason of the boot wake in the report's words: fixed ones, never an error's text.
fn plain(why: &str) -> &str {
    match why.split(" (").next().unwrap_or(why) {
        "skip:not-idle" => "claude 一直沒回到提示字元",
        "skip:no-claude" => "找不到 claude",
        "skip:several-claudes" => "session 裡不只一個 claude，分不出是哪一個",
        "skip:not-in-row-window" => "claude 不在列指定的 window",
        "skip:no-single-pane" => "分不出 claude 在哪個 pane",
        "skip:pane-busy" => "pane 在 copy-mode 之類的模式或已經死了",
        "skip:claude-not-in-foreground" => "claude 不在 pane 的前景",
        "skip:clients-unreadable" => "讀不到 tmux 的 client",
        "skip:state-unwritable" => "狀態檔寫不進去",
        "skip:input-unreadable" => "輸入框讀不出來",
        "skip:input-has-draft" => "輸入框裡有沒送出的字",
        "skip:input-not-cleared" => "輸入框清不掉",
        "skip:typed-not-seen" => "打了字但輸入框裡看不到",
        "skip:changed-before-keys" => "打字前機器變了",
        "skip:changed-mid-wake" => "打字途中狀態或畫面變了",
        "skip:guard" => "tmux 的 guard 拒絕",
        "skip:send-failed" => "tmux 指令失敗",
        _ => why,
    }
}

/// The base of the boot wake's text: that the machine started again at `booted_at` and what died
/// with it, and what to read — the board of the row's `wake_on` where it has one.
fn boot_base(row: &SessionRow, booted_at: u64) -> String {
    let read = row
        .wake_on
        .as_deref()
        .and_then(|target| parse_wake_on(target).ok())
        .map_or_else(
            || "請讀板".to_owned(),
            |(board, to)| format!("請讀 {board} 板給 {to} 的訊息"),
        );
    format!(
        "開機 {}，機器剛重開：你的背景工作、值守、定時提醒都斷了。{read}、核對沒做完的、重派並掛回",
        crate::fleet_afk::local_hhmm(&rfc3339_utc(booted_at))
    )
}

/// One session the boot wake is for, by its row (a host has one row per session), enabled and
/// `ok` at its last check.
struct Sleeper {
    row: SessionRow,
    /// `session[/window]`, as the report names the row.
    who: String,
    /// The health of its claude as last read, for the log.
    health: Option<String>,
    /// The status in its claude's own pid file as last read.
    status: Option<String>,
}

impl Sleeper {
    fn log<'a, 'e>(&'a self, env: &'a Env<'e>) -> Log<'a, 'e> {
        Log {
            env,
            session: &self.row.session,
            health: self.health.as_deref().unwrap_or("-"),
        }
    }
}

/// The claude of a session as it can be typed into now.
struct BootTarget {
    claude: ClaudeId,
    pane_id: String,
    guard: Guard,
    nudge: String,
}

/// One reading for the boot wake. The row's claude is the one outermost claude of its own panes
/// (`in_row_window`: those of the window it names, else the session's); where several run there
/// none is chosen, and one only in another window is `skip:not-in-row-window`. A hold of any pane
/// of the session stands. Then `can_type`. `Err` is the skip, as it is logged.
fn boot_target(env: &Env, sleeper: &mut Sleeper, booted_at: u64) -> Result<BootTarget, String> {
    let row = &sleeper.row;
    let look = Look::now(env, &row.session);
    // asked before the claude's status: a person at it is no reason to wait for its prompt
    if look.panes.iter().any(|p| p.held) {
        return Err("skip:held".to_owned());
    }
    let elsewhere = !look.claudes.is_empty();
    let look = look.in_row(row);
    let panes = look.panes();
    let pid = match look.claudes.as_slice() {
        [one] => *one,
        [] if elsewhere => return Err(NOT_IN_ROW_WINDOW.to_owned()),
        [] => return Err("skip:no-claude".to_owned()),
        _ => return Err("skip:several-claudes".to_owned()),
    };
    let Some(pane) = pane_of(&look.procs, &panes, pid) else {
        return Err("skip:no-single-pane".to_owned());
    };
    // asked before the claude's status, as `held`
    if attended(env, pane)? {
        return Err("skip:attended".to_owned());
    }
    let nudge = wake_text(&boot_base(row, booted_at), &env.supervisor);
    let files = files_of(env, &look.procs, pid);
    sleeper.health = files.health.clone();
    sleeper.status = files.status.clone();
    let (pane, comm) = can_type(env, &panes, &look.procs, pid, &files)?;
    Ok(BootTarget {
        claude: ClaudeId {
            pid,
            start: look.procs.procs.get(&pid).and_then(|p| p.start),
        },
        pane_id: pane.pane_id.clone(),
        guard: guard_of(env, pane.pane_pid, comm),
        nudge,
    })
}

/// What one try at a session's boot wake came to.
enum Try {
    /// Not a key went; the skip.
    NotTyped(String),
    /// Keys went, and the claude may have taken them: to be watched. `stopped` is the skip that
    /// ended the typing half way.
    Typed {
        watch: Box<Watch>,
        stopped: Option<String>,
    },
    /// The text is in the box and no Enter was taken.
    NotSubmitted,
}

/// One try: the session written down as woken and the file saved before the keys (a run that
/// stops in between does not type twice, and a file that cannot be written means no keys), the
/// machine read once more after that, `submit_nudge`, and the name taken back where no key went.
fn boot_try(env: &Env, state: &mut StateFile, sleeper: &mut Sleeper, booted_at: u64) -> Try {
    let first = match boot_target(env, sleeper, booted_at) {
        Ok(target) => target,
        Err(why) => return Try::NotTyped(why),
    };
    state.boot_woken.insert(sleeper.row.session.clone());
    // from the first key on the text may be in the box
    state
        .boot_left
        .insert(sleeper.row.session.clone(), first.nudge.clone());
    if state.save(&env.paths.state()).is_err() {
        state.boot_woken.remove(&sleeper.row.session);
        state.boot_left.remove(&sleeper.row.session);
        return Try::NotTyped("skip:state-unwritable".to_owned());
    }
    let save = |state: &StateFile, sleeper: &Sleeper| {
        if let Err(e) = state.save(&env.paths.state()) {
            sleeper
                .log(env)
                .line(None, &format!("boot-wake:state-unwritable: {e}"));
        }
    };
    let take_back = |state: &mut StateFile, sleeper: &Sleeper| {
        state.boot_woken.remove(&sleeper.row.session);
        state.boot_left.remove(&sleeper.row.session);
        save(state, sleeper);
    };
    // the last reading before the keys, after the file was synced (which is slow)
    let target = match boot_target(env, sleeper, booted_at) {
        Ok(target) if target.claude == first.claude => target,
        other => {
            take_back(state, sleeper);
            return Try::NotTyped(
                other
                    .err()
                    .unwrap_or_else(|| "skip:changed-before-keys".to_owned()),
            );
        }
    };
    // where its transcript ends now: what comes after is after the wake. Its moved window
    // starts at its own submission, set below where the keys' outcome is known.
    let transcript = Transcript::end_of(env, target.claude.pid);
    let mut watch = Watch {
        claude: target.claude,
        transcript,
        deadline: 0,
        busy_seen: false,
        refusal: None,
    };
    let sent = submit_nudge(
        env,
        &target.pane_id,
        &target.claude,
        &target.nudge,
        // nothing of this boot's is in the box before the one boot wake
        &mut None,
        &[],
        &sleeper.row.session,
        SEND_BOOT,
        &target.guard,
    );
    match sent {
        Ok(WOKEN) => {
            state.boot_left.remove(&sleeper.row.session);
            save(state, sleeper);
            watch.deadline = env.clock.now() + env.timing.boot_moved_wait.as_secs();
            Try::Typed {
                watch: Box::new(watch),
                stopped: None,
            }
        }
        Ok(_) => Try::NotSubmitted,
        Err(stop) if stop.revert => {
            take_back(state, sleeper);
            Try::NotTyped(stop.action)
        }
        Err(stop) => {
            watch.deadline = env.clock.now() + env.timing.boot_moved_wait.as_secs();
            Try::Typed {
                watch: Box::new(watch),
                stopped: Some(stop.action),
            }
        }
    }
}

/// A claude's transcript and where its reading of it has got to. Only which kind of line comes
/// after is read, never its text. The reading goes on in bounded steps (`answered`): the
/// offset read so far and the file's identity (device and inode) are kept, each step reads on
/// from there through a fixed-size buffer and judges only complete lines -- a partial last
/// line waits for its newline, kept in `pending`, and a line over `TRANSCRIPT_LINE_MAX` is
/// skipped, not held -- so a transcript of any size is never held in memory whole, and nothing
/// already read is read again. One step reads at most `TRANSCRIPT_POLL_MAX` bytes; what is
/// left waits for the next step. Another file at the path (a replaced or compacted transcript),
/// or one shorter than the offset, is "cannot be told", never judged from the offset on. A
/// truncate-and-regrow past the offset between two polls keeps the inode and a length past
/// the offset, so identity and length alone do not tell it: each step also keeps a hash of
/// the last `TRANSCRIPT_TAIL_WINDOW` bytes up to the offset and re-reads them at the next
/// step's start -- a mismatch is cannot be told. What that does not tell: a replacement that
/// leaves that tail window byte for byte as it was (only earlier bytes changed) is not seen.
struct Transcript {
    path: PathBuf,
    /// Bytes read so far: the next step reads on from here.
    offset: u64,
    /// (device, inode) of the file `offset` is in; `None` where the file was not there yet, and
    /// the first step then adopts the identity of the file it finds.
    id: Option<(u64, u64)>,
    /// Hash of the last bytes up to `offset` (`tail_hash` of the file), checked at the next
    /// step before anything is read on from `offset`; `None` where not taken yet (the first
    /// step then takes it), and where `offset` is 0.
    tail: Option<u64>,
    /// The bytes of the line being read, up to `TRANSCRIPT_LINE_MAX`; empty at a line boundary.
    pending: Vec<u8>,
    /// The line being read passed `TRANSCRIPT_LINE_MAX`: its rest is dropped at its newline.
    skipping: bool,
}

/// How much of a transcript one step of `Transcript::answered` reads at a time.
const TRANSCRIPT_CHUNK: usize = 8 * 1024;
/// How much of a transcript one poll of `Transcript::answered` reads at most: a poll reads
/// to the end of the file as it now is, but no further than this; the rest is the next poll's.
const TRANSCRIPT_POLL_MAX: u64 = 4 << 20;
/// How many of the bytes just before the offset the tail hash covers (`Transcript::tail`).
const TRANSCRIPT_TAIL_WINDOW: u64 = 4096;

/// FNV-1a (64-bit) of `bytes`: the tail hash. Handwritten because nothing else here hashes:
/// a stored fingerprint only has to agree with itself at the next poll, never with another
/// program's.
fn tail_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// The tail hash of the file `file` reads, for the bytes just before `offset` (the last
/// `TRANSCRIPT_TAIL_WINDOW` of them): `None` where they cannot be read.
fn end_hash(file: &mut std::fs::File, offset: u64) -> Option<u64> {
    use std::io::{Read as _, Seek as _};
    let start = offset.saturating_sub(TRANSCRIPT_TAIL_WINDOW);
    let mut bytes = vec![0u8; usize::try_from(offset - start).ok()?];
    file.seek(SeekFrom::Start(start)).ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(tail_hash(&bytes))
}
/// A line of a transcript longer than this is skipped (never judged, never held): real lines
/// are far smaller, and one longer than this is not where movement is read from.
const TRANSCRIPT_LINE_MAX: usize = 1024 * 1024;

/// Whether `line` is an assistant line of the conversation itself. A failed API call is written
/// as one too and is not one, nor is a line Claude Code writes by itself where it resumes a
/// conversation that was cut off (model `<synthetic>`): the claude did nothing.
fn assistant_line(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|v| {
        v["type"] == "assistant"
            && v["isSidechain"] != true
            && v["isApiErrorMessage"] != true
            && v["message"]["model"] != "<synthetic>"
    })
}

/// An API-error line of the conversation itself: what the refusal was (`error`, already
/// reduced to a plain word or `API 錯誤`) and, for a `rate_limit`, when the quota resets
/// (`resets_at`, a usable unix time or `None`). Nothing else of the line is kept, and the
/// message text never is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ApiRefusal {
    error: String,
    resets_at: Option<u64>,
}

/// What one poll of a transcript since the last offset found: a real assistant line, and
/// the last API-error line if any (`None` where neither came). `more` says unread data
/// remains: the offset is short of the length the file had when this poll opened it, so
/// what this poll found is an incomplete reading.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TranscriptPoll {
    real: bool,
    refusal: Option<ApiRefusal>,
    more: bool,
}

/// `error` where it is a plain word (`[a-z_]{1,40}`), and `API 錯誤` otherwise: the one
/// word a transcript line may contribute to a report or a log, never its message text.
fn plain_error(error: &str) -> String {
    let plain = !error.is_empty()
        && error.chars().count() <= 40
        && error.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if plain {
        error.to_owned()
    } else {
        "API 錯誤".to_owned()
    }
}

/// Whether `line` is a failed API call of the conversation itself, and what it refused with.
/// A sidechain line is not one; a `<synthetic>` model is exactly what a refusal is written
/// with. `quotaLimits.resetsAt` is kept only for a `rate_limit` and only where it is usable
/// as of `now` (`fleet_actual::quota_resets_at`).
fn api_refusal_line(line: &[u8], now: u64) -> Option<ApiRefusal> {
    let v: serde_json::Value = serde_json::from_slice(line).ok()?;
    if v["type"] != "assistant" || v["isSidechain"] == true || v["isApiErrorMessage"] != true {
        return None;
    }
    let raw = v["error"].as_str().unwrap_or("");
    let resets_at = quota_resets_at(&v, now);
    Some(ApiRefusal {
        error: plain_error(raw),
        resets_at,
    })
}

impl Transcript {
    /// The transcript the claude `pid`'s own pid file names, where `fleet_actual` finds it. One
    /// not written yet ends at 0, with no identity adopted yet. `None`: it cannot be told.
    fn end_of(env: &Env, pid: u32) -> Option<Transcript> {
        use std::os::unix::fs::MetadataExt;
        let procs = env.procs.snapshot();
        let (config, file) = own_pid_file(env.procs, &procs, &env.home, pid)?;
        let cwd = cwd_of(&file, &procs, pid)?;
        let path = transcript_path(&config, &cwd, file["sessionId"].as_str()?);
        let (offset, id) = match std::fs::metadata(&path) {
            Ok(meta) => (meta.len(), Some((meta.dev(), meta.ino()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (0, None),
            Err(_) => return None,
        };
        let tail = match (offset, std::fs::File::open(&path)) {
            (0, _) => None,
            (_, Ok(mut file)) => Some(end_hash(&mut file, offset)?),
            _ => return None,
        };
        Some(Transcript {
            path,
            offset,
            id,
            tail,
            pending: Vec::new(),
            skipping: false,
        })
    }

    /// One stretch of the line being read, ended by a newline where `complete` says so.
    fn feed(&mut self, part: &[u8], complete: bool, now: u64, found: &mut TranscriptPoll) {
        if self.skipping {
            if complete {
                self.skipping = false;
            }
            return;
        }
        if self.pending.len() + part.len() > TRANSCRIPT_LINE_MAX {
            // over the cap: the line is skipped, and its rest dropped until its newline
            self.pending.clear();
            self.skipping = !complete;
            return;
        }
        self.pending.extend_from_slice(part);
        if complete {
            if assistant_line(&self.pending) {
                found.real = true;
            } else if let Some(refusal) = api_refusal_line(&self.pending, now) {
                found.refusal = Some(refusal);
            }
            self.pending.clear();
        }
    }

    /// Whether an assistant line of the conversation itself came after the offset last time,
    /// over `poll`: kept for the reading steps that judge that alone.
    #[cfg(test)]
    fn answered(&mut self) -> Option<bool> {
        self.poll(crate::gate::unix_now()).map(|p| p.real)
    }

    /// What came after the offset last time -- a real assistant line, an API-error line, or
    /// nothing -- reading on from there to the end of the file as it now is, at most
    /// `TRANSCRIPT_POLL_MAX` bytes this poll. A real line ends the poll at its chunk, as
    /// `answered` always has; an API-error line does not, for a real line may follow it in
    /// the same stretch (the claude retried). `None`: it cannot be told -- the file is another
    /// one than the offset is in, or shorter than the offset, or unreadable, or the bytes just
    /// before the offset are no longer the ones the last poll ended on (truncated and regrown
    /// past the offset, which length alone would not tell). The poll that is returned says
    /// in `more` whether the offset is still short of the length the file had when this
    /// poll opened it.
    fn poll(&mut self, now: u64) -> Option<TranscriptPoll> {
        use std::os::unix::fs::MetadataExt;
        let mut file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && self.offset == 0
                    && self.id.is_none() =>
            {
                return Some(TranscriptPoll::default())
            }
            Err(_) => return None,
        };
        let meta = file.metadata().ok()?;
        let opened_len = meta.len();
        let id = (meta.dev(), meta.ino());
        match self.id {
            None => self.id = Some(id),
            Some(kept) if kept != id => return None,
            Some(_) => {}
        }
        if meta.len() < self.offset {
            return None;
        }
        // the tail the last poll ended on is still there: a file truncated and regrown past
        // the offset between polls fails here, where inode and length would both pass. Where
        // no hash was taken yet (a Transcript built at the end of a file), take it now.
        if self.offset > 0 {
            match self.tail {
                Some(kept) if end_hash(&mut file, self.offset)? != kept => return None,
                Some(_) => {}
                None => self.tail = Some(end_hash(&mut file, self.offset)?),
            }
        }
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut found = TranscriptPoll::default();
        let mut read_now: u64 = 0;
        let mut buf = [0u8; TRANSCRIPT_CHUNK];
        // `read` returns `io::Result` (`std::io::Read` is in scope at the module top)
        loop {
            if read_now >= TRANSCRIPT_POLL_MAX {
                break;
            }
            let want = usize::try_from((TRANSCRIPT_POLL_MAX - read_now).min(buf.len() as u64))
                .unwrap_or(buf.len());
            let n = file.read(&mut buf[..want]).ok()?;
            if n == 0 {
                break;
            }
            read_now += n as u64;
            self.offset += n as u64;
            let chunk = &buf[..n];
            let mut start = 0;
            while let Some(at) = chunk[start..].iter().position(|&b| b == b'\n') {
                self.feed(&chunk[start..start + at], true, now, &mut found);
                start += at + 1;
            }
            self.feed(&chunk[start..], false, now, &mut found);
            if found.real {
                break;
            }
        }
        if self.offset > 0 {
            self.tail = Some(end_hash(&mut file, self.offset)?);
        }
        found.more = self.offset < opened_len;
        Some(found)
    }
}

/// A claude that was typed into, to be seen moving.
struct Watch {
    claude: ClaudeId,
    transcript: Option<Transcript>,
    /// When its own moved window ends: its submission plus `boot_moved_wait`. Each session's
    /// window starts at its own submission, not at one deadline shared by all of them.
    deadline: u64,
    /// `busy` was seen since the wake, with neither a real line nor an API error decided yet.
    busy_seen: bool,
    /// The last API-error line since the wake, where one came and no real line followed it.
    refusal: Option<ApiRefusal>,
}

enum Seen {
    Moved,
    /// The API refused the wake's call and no real assistant line followed the error: it has
    /// not moved, however busy it was a moment ago.
    Refused(ApiRefusal),
    /// Not so far; `told` is whether both its status and its transcript could be read.
    Still {
        told: bool,
    },
    /// The claude that was woken is not there any more.
    Gone,
}

impl Watch {
    /// By the claude's own files, never by its screen: a spinner or a clock in a status line
    /// changes that with nothing done. A real assistant line is movement at once, also
    /// where an API error follows it, in the same poll or a later one: the claude did work,
    /// and the stop after it belongs to the ordinary ensure, which waits for the reset. An
    /// API-error line with no real line before or after it is a refusal, once the claude is
    /// no longer busy (while it is busy it may still retry into a real line) and at the
    /// deadline at the latest: a momentary `busy` alone is not movement. `busy` with
    /// neither line is not decided at once: watched to the deadline, it is movement there
    /// if no API error came. Where the transcript cannot be read, `busy` counts as
    /// movement, as it always has. While a poll stopped short of the end of the file as it
    /// opened it (`TranscriptPoll::more`), what was read is incomplete: it never decides
    /// a refusal -- not while the claude is idle, and at the deadline it says only that it
    /// cannot be told (`Still { told: false }`), never a refusal or movement from the
    /// incomplete reading; a real line found is still movement at once.
    fn look(&mut self, env: &Env) -> Seen {
        let procs = env.procs.snapshot();
        let pid = self.claude.pid;
        let there = procs.comm(pid).is_some_and(crate::fleet::is_claude_comm)
            && procs.procs.get(&pid).and_then(|p| p.start) == self.claude.start;
        let status = there.then(|| files_of(env, &procs, pid).status).flatten();
        let now = env.clock.now();
        let poll = self.transcript.as_mut().and_then(|t| t.poll(now));
        if let Some(refusal) = poll.as_ref().and_then(|p| p.refusal.clone()) {
            self.refusal = Some(refusal);
        }
        let busy = status.as_deref() == Some(STATUS_BUSY);
        if busy {
            self.busy_seen = true;
        }
        if poll.as_ref().is_some_and(|p| p.real) {
            return Seen::Moved;
        }
        if !there {
            return Seen::Gone;
        }
        // no transcript to read at all, or none readable this poll: `busy` is all there is
        if busy && (self.transcript.is_none() || poll.is_none()) {
            return Seen::Moved;
        }
        // unread data remains past this poll: the reading is incomplete, so no refusal is
        // decided from it -- at the deadline it cannot be told, never refused or moved
        if poll.as_ref().is_some_and(|p| p.more) {
            return Seen::Still { told: false };
        }
        let expired = self.deadline > 0 && env.clock.now() >= self.deadline;
        if let Some(refusal) = &self.refusal {
            if expired || (status.is_some() && !busy) {
                return Seen::Refused(refusal.clone());
            }
        }
        if expired && self.busy_seen {
            return Seen::Moved;
        }
        Seen::Still {
            told: status.is_some() && poll.is_some(),
        }
    }
}

/// The `叫醒後沒動` words of a refusal: a `rate_limit` names when the quota resets again
/// (the date too where it is not today, in the report's own local time; `重置時間不明`
/// where no usable reset time came), any other API error names the error alone.
fn refused_words(now: u64, refusal: &ApiRefusal) -> String {
    if refusal.error == "rate_limit" {
        return match refusal.resets_at {
            Some(at) => {
                let shown = crate::fleet_report::local_time(at);
                let clock = shown.get(11..16).unwrap_or("-");
                if shown.get(..10) == crate::fleet_report::local_time(now).get(..10) {
                    format!("叫醒了，但額度用完，{clock} 重置")
                } else {
                    format!(
                        "叫醒了，但額度用完，{} {clock} 重置",
                        shown.get(..10).unwrap_or("-")
                    )
                }
            }
            None => "叫醒了，但額度用完，重置時間不明".to_owned(),
        };
    }
    format!("叫醒了，但 claude 回 API 錯誤（{}）", refusal.error)
}

const CANNOT_TELL: &str = "無法判斷";

/// Look at the claudes already typed into once: one that moved, or is gone, is done and said.
/// Shared by the two waits of `boot_wake`: while the claudes not yet at their prompts are still
/// being waited for, and after that wait. Each watched claude has its own moved deadline from
/// its own submission (`Watch::deadline`): a still one stays watched until its own deadline,
/// where a still one that could be told is done as not moved (and one that could not, as
/// cannot be told). Watching starts with the typing, not after it: a claude that went busy and
/// idle again while another was still waited for is seen moving, and is not reported on activity
/// long after its wake in the second wait alone. A claude seen moving is written into
/// `StateFile::boot_moved` -- a mark separate from `boot_left`, which is not dropped here: the
/// text may still be in the box, the claude busy from remote input.
fn poll_watched(
    env: &Env,
    state: &mut StateFile,
    sleepers: &[Sleeper],
    came_to: &mut [Option<Woke>],
    watched: &mut Vec<(usize, Watch, Option<String>)>,
) {
    watched.retain_mut(|(i, watch, stopped)| {
        let expired = env.clock.now() >= watch.deadline;
        let (action, woke): (String, Woke) = match watch.look(env) {
            Seen::Moved => ("moved".to_owned(), Woke::Moved),
            Seen::Refused(refusal) => (
                format!("refused:{}", refusal.error),
                Woke::Still(refused_words(env.clock.now(), &refusal)),
            ),
            Seen::Still { .. } if !expired => return true,
            Seen::Still { told: true } => (
                "no-movement".to_owned(),
                Woke::Still(match stopped {
                    Some(why) => format!("打字途中停住：{}", plain(why)),
                    None => format!(
                        "已送出，{} 分鐘內沒有動靜",
                        env.timing.boot_moved_wait.as_secs() / 60
                    ),
                }),
            ),
            Seen::Still { told: false } if !expired => return true,
            Seen::Still { told: false } | Seen::Gone => (
                "cannot-tell".to_owned(),
                Woke::Still(CANNOT_TELL.to_owned()),
            ),
        };
        if woke == Woke::Moved {
            state.boot_moved.insert(sleepers[*i].row.session.clone());
            if let Err(e) = state.save(&env.paths.state()) {
                sleepers[*i]
                    .log(env)
                    .line(None, &format!("boot-wake:state-unwritable: {e}"));
            }
        }
        sleepers[*i]
            .log(env)
            .line(None, &format!("boot-wake:{action}"));
        came_to[*i] = Some(woke);
        false
    });
}

/// Whether a `--boot` run that started at `started_at` is too late to type the boot wake,
/// `max_age_secs` being the setting's limit: the run's own start against the boot's time.
/// The time the boot wake itself begins is not the test -- a run started in time that was
/// slow past the limit by then still wakes.
fn too_late_to_wake(started_at: u64, booted_at: u64, max_age_secs: u64) -> bool {
    started_at.saturating_sub(booted_at) > max_age_secs
}

/// The one wake of a `--boot` run, after its last attempt: what ran in the sessions before the
/// reboot — background jobs, board watches, timers — died with the machine, and a claude brought
/// back sits at its prompt. The session of each enabled row whose last check was `ok` is typed
/// one text and submitted, once per boot (`StateFile::boot_woken`), by the path of every wake
/// (`can_type`, the second reading, tmux's guard, `submit_nudge`); the row's `--nudge` is not used.
/// Claudes not at their prompts yet are waited for `boot_wake_wait` (one deadline for all of
/// them); the ones typed into are watched for being at work from their typing on, in those same
/// rounds and then each up to `boot_moved_wait` from its own submission -- polling goes on
/// between submissions, so an early wake's window is its own, not measured from the last one.
/// Each decision and its outcome is a line of the ensure log. What each session came to,
/// in the rows' order.
///
/// Too late is told from when this run started (`started_at`, read at the run's start in
/// `fleet_ensure::run`) as well as from the boot's own time read here, when the boot wake
/// begins: a run that started more than `boot_wake_max_age_secs` after the boot types
/// nothing, writes no mark and lists its sessions under 沒有叫醒 -- its text says the machine
/// has just restarted. A run that itself started in time but was slow (its attempts took it
/// past the limit by the time this begins, up to the unit's 85 minutes) still wakes: it is
/// told apart by its start, which the boot's own remaining time cannot show.
pub fn boot_wake(
    env: &Env,
    state: &mut StateFile,
    listed: &[Listed],
    checks: &[Check],
    booted_at: u64,
    started_at: u64,
) -> Vec<BootWake> {
    let too_late = too_late_to_wake(started_at, booted_at, env.wake.boot_wake_max_age_secs);
    let mut sleepers: Vec<Sleeper> = Vec::new();
    // a disabled row that `--include-disabled` had ensure handle is checked, and not woken
    let mut disabled = Vec::new();
    for (l, check) in listed.iter().zip(checks) {
        let (Some(row), Verdict::Ok) = (l.row(), &check.verdict) else {
            continue;
        };
        let who = check.who.clone();
        if row.enabled {
            sleepers.push(Sleeper {
                row,
                who,
                health: None,
                status: None,
            });
        } else {
            disabled.push(BootWake {
                who,
                woke: Woke::Left("列停用中"),
            });
        }
    }
    let mut came_to: Vec<Option<Woke>> = sleepers.iter().map(|_| None).collect();
    let mut watched: Vec<(usize, Watch, Option<String>)> = Vec::new();
    // each with why it was last not typed into
    let mut waiting: Vec<(usize, String)> = Vec::new();
    for (i, sleeper) in sleepers.iter().enumerate() {
        if state.boot_moved.contains(&sleeper.row.session) {
            // seen moving after this boot's keys, its own mark (`boot_left` may still hold
            // its text, and is not dropped for that): moved, not "not confirmed"
            sleeper.log(env).line(None, "boot-wake:skip:already-moved");
            came_to[i] = Some(Woke::Moved);
        } else if state.boot_woken.contains(&sleeper.row.session) {
            // its text still kept: that wake was not submitted, or ended half way
            let confirmed = !state.boot_left.contains_key(&sleeper.row.session);
            let (action, woke) = if confirmed {
                // what it came to is not stored (a refusal, say), and is not read again: said
                // as that, among those not seen moving
                (
                    "already-woken",
                    Woke::Still("這次開機已經送過叫醒字句，結果沒有再讀一次".to_owned()),
                )
            } else {
                (
                    "earlier-not-confirmed",
                    Woke::Still("這次開機已經叫醒過，但沒有確認送出；不重打".to_owned()),
                )
            };
            sleeper
                .log(env)
                .line(None, &format!("boot-wake:skip:{action}"));
            came_to[i] = Some(woke);
        } else if too_late {
            // this run started too long after the boot: no key, no mark written
            sleeper.log(env).line(None, "boot-wake:skip:too-late");
            came_to[i] = Some(Woke::Left("這次開機已經很久了，不叫醒"));
        } else {
            waiting.push((i, String::new()));
        }
    }
    let deadline = env.clock.now() + env.timing.boot_wake_wait.as_secs();
    loop {
        // read before the round, so that each one is looked at once more after the deadline
        let last = env.clock.now() >= deadline;
        let mut later = Vec::new();
        for (i, _) in waiting {
            let tried = boot_try(env, state, &mut sleepers[i], booted_at);
            let log = sleepers[i].log(env);
            match tried {
                Try::NotTyped(why) if may_pass(&why) && !last => later.push((i, why)),
                Try::NotTyped(why) => {
                    // which status it was that never came to the prompt
                    let status = sleepers[i].status.as_deref();
                    let which = match (why.as_str(), status) {
                        ("skip:not-idle", Some(status)) => {
                            format!(" ({})", cap_unknown_status(status))
                        }
                        ("skip:not-idle", None) => " (cannot be told)".to_owned(),
                        _ => String::new(),
                    };
                    log.line(None, &format!("boot-wake:{why}{which}"));
                    came_to[i] = Some(match why.as_str() {
                        // a claude at work is not one that did not move
                        "skip:not-idle" if status == Some(STATUS_BUSY) => Woke::Left("正在工作"),
                        "skip:attended" => Woke::Left("有人在用"),
                        "skip:held" => Woke::Left("session 被 --hold"),
                        _ => Woke::Still(format!("沒有打字：{}", plain(&why))),
                    });
                }
                Try::Typed { watch, stopped } => {
                    let said = stopped.as_deref().unwrap_or(WOKEN);
                    log.line(None, &format!("boot-wake:{said}"));
                    watched.push((i, *watch, stopped));
                }
                Try::NotSubmitted => {
                    log.line(None, &format!("boot-wake:{NOT_SUBMITTED}"));
                    came_to[i] = Some(Woke::Still(format!(
                        "{NOT_SUBMITTED}（字打了，Enter 沒被收）"
                    )));
                }
            }
            // the ones already typed into are looked at in these rounds too, not only after
            // this wait: one that moved is done here, while the others are still waited for
            poll_watched(env, state, &sleepers, &mut came_to, &mut watched);
        }
        waiting = later;
        if waiting.is_empty() {
            break;
        }
        env.clock.sleep(env.timing.poll_every);
    }
    while !watched.is_empty() {
        poll_watched(env, state, &sleepers, &mut came_to, &mut watched);
        if !watched.is_empty() {
            env.clock.sleep(env.timing.poll_every);
        }
    }
    let mut woke: Vec<BootWake> = sleepers
        .into_iter()
        .zip(came_to)
        .filter_map(|(sleeper, woke)| {
            Some(BootWake {
                who: sleeper.who,
                woke: woke?,
            })
        })
        .collect();
    woke.extend(disabled);
    woke
}

/// The fixed prefix of every line claudecat types into a claude: the stuck wake's
/// `DEFAULT_NUDGE`, a row's own `--nudge` text and the board wake's nudge. The wake is typed
/// into the pane, so Claude Code takes it as a user message; cort's AFK hook (board #8550,
/// #8552) reads this prefix and does not take a wake for the supervisor coming back.
pub const WAKE_PREFIX: &str = "[claudecat wake] ";

/// The text typed for one wake: `base` under `WAKE_PREFIX`, not doubled where `base` already
/// begins with it. The prefix is added when typed, never stored in a row; the screen checks
/// compare the box against exactly this text.
pub fn prefixed(base: &str) -> String {
    if base.starts_with(WAKE_PREFIX) {
        base.to_owned()
    } else {
        format!("{WAKE_PREFIX}{base}")
    }
}

/// The `To:` names of a message body, by the board's own contract (`aib readme`, as `aib wait
/// --to` reads it): the header is the first line when it starts with `To:`, or the second when
/// the first, trimmed, is exactly `Re #<digits>` and the second starts with `To:`; no other
/// shape. `To:` is read in any case, a BOM at the start of the body is skipped and a CRLF line
/// end is a line end. The names are the comma-separated ones, trimmed, the empty ones left out.
pub(crate) fn to_names(body: &str) -> Vec<&str> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut lines = body.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let after_to = |line: &'_ str| -> Option<usize> {
        line.get(..3)
            .filter(|head| head.eq_ignore_ascii_case("to:"))
            .map(|_| 3)
    };
    let first = lines.next().unwrap_or("");
    let header = match after_to(first) {
        Some(_) => Some(first),
        None => {
            let re = first.trim().strip_prefix("Re #");
            match re {
                Some(digits)
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    lines.next().filter(|second| after_to(second).is_some())
                }
                _ => None,
            }
        }
    };
    header
        .map(|line| {
            line[3..]
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a board message is for the row: claudecat's own posts (author `claudecat@…`) are
/// never for it — a row would be woken for its own notice — and its `To:` header (`to_names`)
/// has to be a broadcast (`all` or `*`) or have a name equal to one of the row's `to` names (a
/// comma list as the row is written, its empty names left out too), ASCII case-insensitively.
fn is_for_row((_, author, body): &BoardMessage, to: &str) -> bool {
    if author.starts_with("claudecat@") {
        return false;
    }
    let mine: Vec<&str> = to
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    to_names(body).into_iter().any(|name| {
        name.eq_ignore_ascii_case("all")
            || name == "*"
            || mine.iter().any(|m| m.eq_ignore_ascii_case(name))
    })
}

/// Which program a board wake is typed into: the row's claude, or the codex in front of
/// its pane. Only `board_round` branches on it; the cursor, receipt and pending rules are
/// the same for both.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BoardWaker {
    Claude,
    Codex,
}

/// The pane to type into for `waker`, from a reading made now (`fresh_target` /
/// `fresh_codex_target`).
fn fresh_board_target(
    env: &Env,
    row: &SessionRow,
    id: &ClaudeId,
    waker: BoardWaker,
) -> Result<(String, u32, String), String> {
    match waker {
        BoardWaker::Claude => fresh_target(env, row, id),
        BoardWaker::Codex => fresh_codex_target(env, id, Look::for_board(env, row, id.pid)?),
    }
}

/// `fresh_target` for a codex: the same process still classified codex and alone in front
/// of its session's panes (no claude below them), the session not held and not attended,
/// the pane its own, not in a mode and not dead, the codex in its foreground — and its
/// screen shows the input box and no work in progress (the `esc to interrupt` line above
/// the box: a busy codex is not typed into, and the batch waits for a later round). The
/// comm handed to tmux's guard is the raw one (an nvm codex's is `node`, which is what
/// `pane_current_command` reads back).
fn fresh_codex_target(
    env: &Env,
    codex: &ClaudeId,
    look: Look,
) -> Result<(String, u32, String), String> {
    let pid = codex.pid;
    let pane_pids: Vec<u32> = look.panes.iter().map(|p| p.pane_pid).collect();
    let same = look.procs.procs.get(&pid).and_then(|p| p.start) == codex.start
        && look.claudes.is_empty()
        && codex_pids(env.procs, &look.procs, &pane_pids) == [pid];
    if !same {
        return Err("skip:changed-since-board-read".to_owned());
    }
    let mine = look.panes();
    if mine.iter().any(|p| p.held) {
        return Err("skip:held".to_owned());
    }
    let Some(pane) = pane_of(&look.procs, &mine, pid) else {
        return Err("skip:no-single-pane".to_owned());
    };
    if attended(env, pane)? {
        return Err("skip:attended".to_owned());
    }
    if pane.in_mode || pane.dead {
        return Err("skip:pane-busy".to_owned());
    }
    if pane.pane_pid != pid && !look.procs.is_foreground(pid) {
        return Err("skip:codex-not-in-foreground".to_owned());
    }
    let screen = match env.tmux.capture(&pane.pane_id) {
        Ok(c) => parse_codex_screen(&c),
        Err(_) => return Err("skip:input-unreadable".to_owned()),
    };
    if screen.input.is_none() || screen.dialog {
        return Err("skip:input-unreadable".to_owned());
    }
    if screen.working {
        return Err("skip:codex-busy".to_owned());
    }
    let comm = look.procs.comm(pid).unwrap_or_default();
    Ok((pane.pane_id.clone(), pane.pane_pid, comm.to_owned()))
}

/// Tell the board the row's `notify` names that a codex board wake could not be
/// delivered or was not answered, throttled by the board state's `notify_at` as an
/// episode's notice is (`notify`): visible in the log either way, never silent.
fn notify_board_fallback(
    env: &Env,
    state: &mut StateFile,
    log: &Log,
    row: &SessionRow,
    text: &str,
) {
    let mut at = state.boards.get(&row.session).and_then(|b| b.notify_at);
    notify(env, log, row, None, text, &mut at);
    if let Some(b) = state.boards.get_mut(&row.session) {
        b.notify_at = at;
    }
}

/// The pane to type into, from a reading of the machine made now: the same claude (`pid`) alone
/// in its session, idle, and `can_type`'s checks (the session not held, not attended, the pane
/// its own and the claude in its foreground). `Err` is the reason to skip, as it is logged.
/// The board is read in up to `POST_TIMEOUT`, and the state file is synced, which is slow:
/// what was read before is not what is there now.
fn fresh_target(
    env: &Env,
    row: &SessionRow,
    claude: &ClaudeId,
) -> Result<(String, u32, String), String> {
    let look = Look::for_board(env, row, claude.pid)?;
    let files = files_of(env, &look.procs, claude.pid);
    typeable(env, &look, &files, claude, "skip:changed-since-board-read")
}

/// The pane of `claude` in the reading `look`, where it is still that very process, alone and
/// idle, and `can_type` agrees; `changed` is the reason given where it is not.
fn typeable(
    env: &Env,
    look: &Look,
    files: &ClaudeFiles,
    claude: &ClaudeId,
    changed: &str,
) -> Result<(String, u32, String), String> {
    let pid = claude.pid;
    let same = look.claudes == [pid]
        && look.procs.procs.get(&pid).and_then(|p| p.start) == claude.start
        && wakeable_idle(files.health.as_deref());
    if !same {
        return Err(changed.to_owned());
    }
    let mine = look.panes();
    let (pane, comm) = can_type(env, &mine, &look.procs, pid, files)?;
    Ok((pane.pane_id.clone(), pane.pane_pid, comm))
}

/// The board nudge of a batch starting at `first`, for the row's `to` on `board`, under the
/// wake prefix and the supervisor's sentence (`wake_text`):
/// `看 <board> 板 #<first> 起給 <to> 的新訊息`. Judged by a receipt `r` (`receipt` is
/// `(r, reader, names)`) it ends with the command that moves that receipt —
/// `（aib read <board> --since <r> --reader <reader> --to <names>；有下一頁的提示就帶同樣的 --reader、--to 接著讀完）`
/// — because a receipt moves only where the read is contiguous from it: reading from
/// `first - 1` would skip whoever's messages stand between `r` and `first`, the receipt
/// would stand still, and the claude would be reminded of what it has read and never be
/// clean again. `--since <r>` reads contiguously from the receipt itself; `--reader` names
/// the one reader whose receipt it is; and `--to <names>` — exactly the names of the
/// claude's `AIB_NAME`, itself named rather than `--to-me` — filters on the claude's side,
/// after the page, so messages to others in between still count toward moving it. A
/// continued read after a further-page hint carries the same `--reader` and `--to`, and
/// the text says so. Without a receipt the
/// text is the plain one. Made of the board, the row's `to`, the reader, the names and ids
/// alone, never of a message's text or author. `board_round` holds a text past
/// `NUDGE_MAX_CHARS` out of receipt mode altogether (`wake_text` drops only the appended
/// sentence, never the row's words), so the limit holds for the longest names the rules
/// allow too.
fn board_nudge_text(
    board: &str,
    to: &str,
    first: u64,
    receipt: Option<(u64, &str, &str)>,
    supervisor: &Supervisor,
) -> String {
    let base = match receipt {
        Some((read_to, reader, names)) => format!(
            "看 {board} 板 #{first} 起給 {to} 的新訊息\
             （aib read {board} --since {read_to} --reader {reader} --to {names}；\
             有下一頁的提示就帶同樣的 --reader、--to 接著讀完）"
        ),
        None => format!("看 {board} 板 #{first} 起給 {to} 的新訊息"),
    };
    wake_text(&base, supervisor)
}

/// The reader and the names for judging a row by its receipt: the reader is the first
/// name of the `AIB_NAME` the row's claude would be started with (`exported_aib_name`),
/// spelled as there — a receipt belongs to that one name, and the group names and aliases
/// after it are never asked for. The names are exactly all of that `AIB_NAME`'s names
/// (split at commas, trimmed, empties out, order kept) — the names in the nudge's command
/// are these, not the row's `to` names added to them. `None` — no receipt mode for the
/// row, the cursor alone (`board-receipt-none`) — where there is no reader, any name has
/// a character outside `[A-Za-z0-9._@-]` (such a name cannot be carried by the command
/// the nudge spells out), or every name of the row's `to` is not among the `AIB_NAME`
/// names, compared without case: a `to` alias outside `AIB_NAME` could be passed by
/// another read of that claude (`aib wait --to-me`, its own `aib read --to-me`) moving
/// the same receipt without having shown the alias's mail, and the wake would be lost —
/// so such a row is woken although the receipt has already passed the message, by the
/// cursor alone.
fn board_receipt_names(row: &SessionRow, to: &str, home: &str) -> Option<(String, Vec<String>)> {
    let names: Vec<String> = exported_aib_name(row, home)?
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    let reader = names.first()?.clone();
    let to_outside = to
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .any(|name| !names.iter().any(|n| n.eq_ignore_ascii_case(name)));
    if to_outside {
        return None;
    }
    if names.iter().any(|name| {
        !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'))
    }) {
        return None;
    }
    Some((reader, names))
}

/// The coordinator error kind of a failed board read, from the shapes `read`
/// already gives (`run` above): the program could not be run or waited for, it
/// did not end in time, or it exited (or was killed) — the transport itself —
/// is `unreachable`; anything else (it answered, but not in the shape a read
/// is made of) is `read_failed`. The reason itself is never stored: only this
/// coarse kind reaches the coordinator tables.
fn board_error_kind(why: &str) -> &'static str {
    if why.starts_with("llm4cc cannot be run")
        || why.starts_with("llm4cc cannot be waited for")
        || why.starts_with("llm4cc exited")
        || why.contains("killed by a signal")
        || why.contains("did not end within")
    {
        "unreachable"
    } else {
        "read_failed"
    }
}

/// The title a board message is mirrored under: the first meaningful line of
/// its body — past a leading `Re #<id>`/`To:` header pair and blank lines, as
/// `to_names` reads them — `printable`-escaped and cut at
/// `BOARD_TITLE_MAX_CHARS` characters. A body with no such line (a bare
/// header) falls back to the board and id, which are all the wake ever
/// writes of a message elsewhere.
fn board_item_title(body: &str, board: &str, id: u64) -> String {
    let header = |line: &str| -> bool {
        let line = line.trim();
        line.get(..3)
            .is_some_and(|head| head.eq_ignore_ascii_case("to:"))
            || line.strip_prefix("Re #").is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            })
    };
    let meaningful = body
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .skip_while(|line| line.trim().is_empty() || header(line))
        .map(str::trim)
        .find(|line| !line.is_empty());
    let title: String = meaningful
        .map(printable)
        .unwrap_or_default()
        .chars()
        .take(BOARD_TITLE_MAX_CHARS)
        .collect();
    let title = title.trim();
    if title.is_empty() {
        format!("aib:{board} #{id}")
    } else {
        title.to_owned()
    }
}

/// Mirror one board read of `row` into its squad's coordinator tables, through
/// `env.coordinator_board` (`fleet_coordinator::sync_board` in production):
/// a successful read that brought messages for the row records the source ok
/// and one received item per message; a failed read records the source error
/// kind. A row with no squad mirrors nothing. A failed mirror is one
/// `board-coordinator-failed` log line — no reason attached — and never
/// touches the wake: the cursor, the receipt and the typing go on as they
/// would have without it.
fn sync_board_read(
    env: &Env,
    log: &Log,
    row: &SessionRow,
    board: &str,
    error_kind: Option<&'static str>,
    messages: Vec<crate::fleet_coordinator::BoardMessageSync>,
) {
    let Some(squad) = row.squad.as_deref() else {
        return;
    };
    let sync = crate::fleet_coordinator::BoardSync {
        squad: squad.to_owned(),
        source: format!("aib:{board}"),
        owner: format!("{}/{}", row.host, row.session),
        now: env.clock.now(),
        error_kind: error_kind.map(str::to_owned),
        messages,
    };
    if (env.coordinator_board)(&sync).is_err() {
        log.line(None, BOARD_COORDINATOR_FAILED);
    }
}

/// Save the state file right after a board wake's outcome is applied, not at the end of the run:
/// the keys went, and a run killed on a later row must not type again or try past the max. A
/// save that fails is logged and the run goes on.
fn save_outcome(env: &Env, state: &StateFile, log: &Log) {
    if let Err(e) = state.save(&env.paths.state()) {
        log.line(None, &format!("board-state-unwritable: {e}"));
    }
}

/// Called under the regular ensure lock, after pending IDs are durable.
/// Use the same receipt, deduplication, draft checks and guarded submission
/// as patrol. A cursor goes back only for unread mail (`oldest` is the lowest such id known) at
/// or below the mark `first_sight`: a watcher restart never rewinds it. The board is then read,
/// as is one with no cursor yet, from the reader's receipt, which covers all that is unread, and
/// the mark is spent; or, with no receipt, from just before `oldest`, and the mark goes down to
/// there, for older mail may still be found. So each way back lowers the mark, and the next one
/// needs an unread id older than any known before.
///
/// How often the same mail is named while nothing new comes, for one first sight of the board (a
/// boot, or the row's `wake_on` taken out and put back, makes another): once without a receipt,
/// since the cursor passes a confirmed batch; with one, once and `BOARD_UNREAD_REMINDERS_MAX`
/// times more. Each way back may add as much again for the mail after it. A batch that does not
/// take is typed at most `BOARD_WAKE_MAX` times.
pub(crate) fn watch_round(
    env: &Env,
    state: &mut StateFile,
    row: &SessionRow,
    receipt: Option<u64>,
    oldest: u64,
) -> Result<(), String> {
    let (board, to) = parse_wake_on(row.wake_on.as_deref().ok_or("missing wake_on")?)?;
    let (reader, _) =
        board_receipt_names(row, &to, &env.home).ok_or("wake_on aliases incomplete")?;
    if reader.eq_ignore_ascii_case(ENSURE_READER) {
        return Err("reserved reader".into());
    }
    // Before the target is looked at: a wake put off here must not leave the board to the
    // patrol's first sight, which takes everything on it for history (#44). Where that first
    // sight came before (it held the lock, or the mail was there already) and took unread mail
    // with it, the board is read again from before that mail, as a new batch: a nudge made or
    // told meanwhile starts past it. Until then the mark stays: where `pending` was cut short, a
    // later poll may still find older mail.
    let base = receipt.unwrap_or(oldest.saturating_sub(1));
    let mark = receipt.is_none().then_some(base).filter(|at| *at > 0);
    match state.boards.get_mut(&row.session) {
        Some(b) if b.board == board => {
            // a nudge whose keys went may still be in the box: it comes to its end first
            let typed = b.pending.as_ref().is_some_and(|p| p.tries > 0);
            if !typed && b.first_sight.is_some_and(|seen| oldest <= seen) {
                b.first_sight = mark;
                b.cursor = b.cursor.min(base);
                b.pending = None;
                b.told = None;
            }
        }
        _ => {
            state.boards.insert(
                row.session.clone(),
                BoardState {
                    board,
                    cursor: base,
                    pending: None,
                    told: None,
                    notify_at: None,
                    first_sight: mark,
                },
            );
        }
    }
    let procs = env.procs.snapshot();
    let target =
        crate::fleet_inbox::route::patrol(env, row, &procs, true)?.ok_or("no delivery target")?;
    let pid = target.pid;
    let id = ClaudeId {
        pid,
        start: procs.procs.get(&pid).and_then(|p| p.start),
    };
    let waker = if target.program == "codex" {
        BoardWaker::Codex
    } else {
        BoardWaker::Claude
    };
    fresh_board_target(env, row, &id, waker).map_err(|_| "target not ready")?;
    let log = Log {
        env,
        session: &row.session,
        health: &target.program,
    };
    board_round(env, state, row, &id, &log, waker);
    Ok(())
}

/// One round of the row's board wake (`wake_on`), for a claude that is idle with no live
/// episode or dialog. The board is read from the cursor kept in the state file (by the row's
/// session, so that a `set` does not lose it) — the first sight of a board sets the cursor to
/// its newest message and wakes nothing, for history is never woken for (a delivering watcher
/// puts that first cursor back for unread mail, `watch_round`) — and the messages for
/// the row (`is_for_row`) are woken as one batch, through `submit_nudge` with their own nudge.
/// The nudge text is fixed for a batch: it is made of the board, the batch's first id, the
/// row's `to` and, where the batch is judged by a receipt, that receipt with its reader
/// and the row's names, and the first
/// id is the pending wake's while one waits (the board may no longer return that message, and
/// a copy left in the box by an earlier round must still be known for ours and get the Enter
/// only — of either text, the plain one or the one with the command, the stored text stays
/// the one typed and `submit_nudge` is handed the other alongside it); a batch with none
/// pending starts at the lowest new id.
///
/// Past the first sight the round asks for the claude's receipt (`Board::pending`, for the
/// reader of `board_receipt_names`) only where the board read brought a message for the
/// row: a quiet round asks nothing and logs nothing about a receipt. `pending` gives only
/// the receipt `r`. At or above the cursor the reader is not behind and no further call is
/// made; below it, one `board read --since r` tells: behind if a message at or below the
/// cursor is for any name of the row (claudecat's own posts excepted, as `is_for_row`), or
/// the page is full and does not reach the cursor — what stands past it cannot be told, so
/// it counts as behind too. A failure of that read is `board-receipt-failed`, the cursor
/// alone. Where a receipt judges the round, the batch is the messages for the row with an
/// id above it — what the claude has read itself is never woken for again — the nudge ends
/// with the command that moves the receipt (`board_nudge_text`), and a confirmed nudge
/// sets `told` instead of moving the cursor past its batch, so the messages stay readable
/// from the cursor until they are read. What is then still unread at or below `told` is
/// reminded of only after `BOARD_UNREAD_REMIND_SECS`, at most
/// `BOARD_UNREAD_REMINDERS_MAX` times, and then given up on (`board-unread`, the cursor
/// past `told`); something unread above `told` is nudged when a round reads it, naming the
/// lowest unread id — `told` holds the cursor, and a read from it is one page of the
/// oldest 200, so a newer message more than a page past it is seen only in a later round.
/// Behind, the round goes by the cursor alone, as before: one `board-receipt-behind` line,
/// the plain nudge text, and no `told` set — unread history it cannot become clean without
/// reading, and must not be sent to. A kept `told`'s messages stand above the cursor, so
/// they are not history either. That is also where a row comes back to after
/// `board-unread`: the given-up messages are at or below the new cursor, so the row goes
/// by the cursor alone until its claude has caught up by itself. Where no receipt is told,
/// none can be had (no reader, a name of `to` outside the row's `AIB_NAME`, a name outside
/// `[A-Za-z0-9._@-]`, or the nudge with its command past `NUDGE_MAX_CHARS`) or asking
/// fails, the round likewise goes by the cursor
/// alone, as before — one `board-receipt-none` / `board-receipt-failed` line — except that
/// what is at or below a kept `told` counts as dealt with, so nothing is nudged twice for
/// it; it must never stop the waking.
///
/// Otherwise the cursor moves to the highest id read once the messages are dealt with. Where
/// the board's reply is `truncated` that is still right: `--since` gives the OLDEST messages
/// after the id (up to 200), so the newer ones that may exist are after the highest id and
/// are read by the next round.
///
/// A try is written down and the file saved before the keys go (as `type_nudge` does for the
/// stuck wake: a run that stops in between keeps the try, a file that cannot be written means
/// no keys), and taken back when no key went. A batch is tried at most `BOARD_WAKE_MAX` times
/// that sent keys; a skip before any key, a draft in the box or a busy claude is not a try and
/// waits. At the max the batch is given up on — the cursor moves past it — and nothing is
/// posted. A read that fails is logged and changes nothing. Of the messages nothing but their
/// ids is written anywhere: not to the log, the state file, the board or the pane — except
/// the coordinator mirror (`sync_board_read`): for a row with a squad, a read that brought
/// messages for the row records the source ok and one received item per message (id as the
/// ref, the capped first meaningful line as the title), and a failed read records the
/// source's error kind; a mirror that cannot be written is only logged
/// (`board-coordinator-failed`) and none of the above changes for it.
///
/// The action as it goes into the row's report (`; board: …`), or `None` where nothing was
/// done that says anything.
fn board_round(
    env: &Env,
    state: &mut StateFile,
    row: &SessionRow,
    claude: &ClaudeId,
    log: &Log,
    waker: BoardWaker,
) -> Option<String> {
    let target = row.wake_on.as_deref()?;
    let Ok((board, to)) = parse_wake_on(target) else {
        // a row that reaches the wake was held to this rule when it was read; still it is said,
        // never silently dropped
        log.line(
            None,
            &format!("{BOARD_READ_FAILED}: the row's wake-on is not aib:<board>:<to>"),
        );
        return None;
    };
    let session = row.session.as_str();
    // the cursor of this board; another board (the row's `wake_on` was changed) starts afresh
    let kept = state.boards.get(session).cloned();
    let first_sight = kept.as_ref().is_none_or(|b| b.board != board);
    let since = match &kept {
        Some(b) if !first_sight => Some(b.cursor),
        _ => None,
    };
    let result = env.board.read(&board, since);
    crate::fleet_inbox::board_check(
        &env.paths.data_dir,
        row,
        &board,
        env.clock.now(),
        result.is_err(),
    );
    let messages = match result {
        Ok(messages) => messages,
        Err(why) => {
            // the source's health mirrors the read (a failed query is never
            // zero items); the mirror's own failure is only logged, inside
            // sync_board_read, and changes none of what follows
            sync_board_read(
                env,
                log,
                row,
                &board,
                Some(board_error_kind(&why)),
                Vec::new(),
            );
            log.line(None, &format!("{BOARD_READ_FAILED}: {why}"));
            return None;
        }
    };
    let highest = messages.iter().map(|(id, ..)| *id).max();
    if first_sight {
        state.boards.insert(
            session.to_owned(),
            BoardState {
                board: board.to_owned(),
                cursor: highest.unwrap_or(0),
                pending: None,
                told: None,
                notify_at: None,
                first_sight: Some(highest.unwrap_or(0)),
            },
        );
        log.line(None, BOARD_CURSOR_SET);
        return None;
    }
    let kept = kept.expect("not the first sight");
    let cursor = kept.cursor;
    // where the cursor goes once these messages are dealt with
    let past = highest.unwrap_or(cursor).max(cursor);
    let now = env.clock.now();
    // the ids of the messages for the row: from here a body or an author is never touched again
    let addressed: Vec<u64> = messages
        .iter()
        .filter(|m| is_for_row(m, &to))
        .map(|(id, ..)| *id)
        .collect();
    let set = |state: &mut StateFile,
               cursor: u64,
               pending: Option<PendingBoardWake>,
               told: Option<ToldBoardWake>| {
        if let Some(b) = state.boards.get_mut(session) {
            b.cursor = cursor;
            b.pending = pending;
            b.told = told;
        }
    };
    // a quiet round asks nothing: no message for the row was brought by this read, so there
    // is nothing to judge by a receipt and nothing to say about one — the cursor moves past
    // what was read, as it always has
    if addressed.is_empty() {
        set(state, past, None, None);
        return None;
    }
    // the messages this read brought for the row mirror into the squad's
    // coordinator items (source ok, one received item each; a repeat round
    // re-mirrors the same ids and the items' natural key keeps one row per
    // message). Only a read that brought something for the row mirrors, so a
    // quiet round writes nothing; a failed mirror is only logged above and
    // the wake below goes on untouched — cursor, receipt and told alike.
    sync_board_read(
        env,
        log,
        row,
        &board,
        None,
        messages
            .iter()
            .filter(|m| is_for_row(m, &to))
            .map(|(id, _, body)| crate::fleet_coordinator::BoardMessageSync {
                id: *id,
                title: board_item_title(body, &board, *id),
                next_step: format!("看 {board} 板 #{id} 起給 {to} 的新訊息"),
            })
            .collect(),
    );
    // how far the claude itself has read this board, asked only now that the read brought a
    // message for the row: `pending` gives only the receipt `r`. `receipt` is the one this
    // round may judge by — told, not behind, and its nudge within the limit — and
    // `told_receipt` the one told even where the reader is behind or the telling read
    // failed (the other nudge text of a pending batch is built from it below). Behind,
    // none told, none to be had, or asking failed, the round goes by the cursor alone (one
    // line either way, and never a reason not to wake)
    let names_of_row = board_receipt_names(row, &to, &env.home);
    let (told_receipt, mut receipt): (Option<u64>, Option<u64>) = match &names_of_row {
        None => {
            log.line(None, BOARD_RECEIPT_NONE);
            (None, None)
        }
        Some((reader, names)) => {
            let names_csv = names.join(",");
            match env.board.pending(&board, reader) {
                Ok(Some(read_to)) if read_to >= cursor => (Some(read_to), Some(read_to)),
                Ok(Some(read_to)) => match env.board.read(&board, Some(read_to)) {
                    Ok(page) => {
                        // behind: unread history, at or below the cursor, for any of the
                        // `AIB_NAME` names — the reader's or a second one's alike, for the
                        // nudge's `--to` names exactly those (receipt mode is only had
                        // where every `to` name is among them); `is_for_row` keeps
                        // claudecat's own posts out, and a kept `told`'s messages are
                        // above the cursor. A full page that
                        // does not reach the cursor cannot tell what stands past it: behind
                        let history = page
                            .iter()
                            .any(|m| m.0 <= cursor && is_for_row(m, &names_csv));
                        let page_max = page.iter().map(|m| m.0).max();
                        let cannot_tell =
                            page.len() >= BOARD_PAGE && page_max.is_none_or(|max| max < cursor);
                        if history || cannot_tell {
                            log.line(None, BOARD_RECEIPT_BEHIND);
                            (Some(read_to), None)
                        } else {
                            (Some(read_to), Some(read_to))
                        }
                    }
                    Err(why) => {
                        log.line(None, &format!("{BOARD_RECEIPT_FAILED}: {why}"));
                        (Some(read_to), None)
                    }
                },
                Ok(None) => {
                    log.line(None, BOARD_RECEIPT_NONE);
                    (None, None)
                }
                Err(why) => {
                    log.line(None, &format!("{BOARD_RECEIPT_FAILED}: {why}"));
                    (None, None)
                }
            }
        }
    };
    // a nudge with its command past the limit is no receipt mode either: the plain text,
    // the cursor alone, one `board-receipt-none` line. The `first` it would name is the
    // pending batch's while one waits, else the lowest unread above the receipt
    if let (Some(read_to), Some((reader, names))) = (receipt, &names_of_row) {
        let names_csv = names.join(",");
        let tentative = kept
            .pending
            .as_ref()
            .map(|p| p.first)
            .or_else(|| addressed.iter().copied().filter(|id| *id > read_to).min());
        if let Some(first) = tentative {
            let text = board_nudge_text(
                &board,
                &to,
                first,
                Some((read_to, reader, &names_csv)),
                &env.supervisor,
            );
            if text.chars().count() > NUDGE_MAX_CHARS {
                log.line(None, BOARD_RECEIPT_NONE);
                receipt = None;
            }
        }
    }
    let told = kept.told.clone();
    // the ids still to wake for, and whether confirming it is a reminder of a kept `told`
    let (unread, reminder): (Vec<u64>, bool) = if let Some(read_to) = receipt {
        let unread: Vec<u64> = addressed
            .iter()
            .copied()
            .filter(|id| *id > read_to)
            .collect();
        if unread.is_empty() {
            // nothing unread for the row (read itself, or nothing there): dealt with, and
            // nothing is said — a kept `told`'s messages were taken and read
            set(state, past, None, None);
            return None;
        }
        let mut reminder = false;
        if let Some(kept_told) = &told {
            if unread.iter().all(|id| id <= &kept_told.highest) {
                // taken but not read yet: again only after the interval, at most the
                // reminders, then given up on here — unless a try is already pending, which
                // goes on by the pending rules below
                if kept.pending.is_none() {
                    if now.saturating_sub(kept_told.at) < BOARD_UNREAD_REMIND_SECS {
                        return None;
                    }
                    if kept_told.reminders >= BOARD_UNREAD_REMINDERS_MAX {
                        let first = *unread.iter().min().expect("not empty");
                        set(state, cursor.max(kept_told.highest), None, None);
                        log.line(None, &format!("{BOARD_UNREAD}:#{first}"));
                        save_outcome(env, state, log);
                        return Some(format!("unread #{first}"));
                    }
                }
                reminder = true;
            }
        }
        (unread, reminder)
    } else {
        // no receipt: by the cursor alone, as before — except that what is at or below a
        // kept `told` counts as dealt with, so it is not nudged for twice
        let unread: Vec<u64> = addressed
            .iter()
            .copied()
            .filter(|id| told.as_ref().is_none_or(|t| *id > t.highest))
            .collect();
        if unread.is_empty() {
            set(state, past, None, None);
            return None;
        }
        (unread, false)
    };
    let lowest = unread.iter().min().copied()?;
    let batch_highest = *unread.iter().max().expect("not empty");
    let first = kept.pending.as_ref().map_or(lowest, |p| p.first);
    // a batch that is pending keeps its stored text exactly (it is what was typed, prefix and
    // any AFK sentence included), whichever of the two texts it is — plain under the cursor
    // alone, or with the receipt command where a receipt judged it; a new one is built for
    // this round's judgement. The other text is built alongside it (`also_own`, handed to
    // `submit_nudge` below) so a copy of either text an earlier round typed is known for
    // ours and never read as a person's draft: where the stored text is kept, the other is
    // this round's; where a file from before the text was kept has none, the stored one is
    // this round's and the other is the plain text — or, behind, the receipt text built
    // from the receipt that was told
    let stored = kept
        .pending
        .as_ref()
        .map(|p| p.nudge.as_str())
        .filter(|text| !text.is_empty());
    let names_csv = names_of_row.as_ref().map(|(_, names)| names.join(","));
    let with_receipt = |read_to: u64| {
        board_nudge_text(
            &board,
            &to,
            first,
            names_of_row.as_ref().map(|(reader, _)| {
                (
                    read_to,
                    reader.as_str(),
                    names_csv.as_deref().unwrap_or_default(),
                )
            }),
            &env.supervisor,
        )
    };
    let built = match receipt {
        Some(read_to) => with_receipt(read_to),
        None => board_nudge_text(&board, &to, first, None, &env.supervisor),
    };
    let other = match receipt {
        Some(_) => Some(board_nudge_text(&board, &to, first, None, &env.supervisor)),
        None => told_receipt
            .filter(|_| names_of_row.is_some())
            .map(with_receipt),
    };
    let (nudge, also_own) = match (kept.pending.is_some(), stored) {
        (true, Some(text)) => (text.to_owned(), (built != text).then_some(built)),
        (true, None) => (built.clone(), other),
        (false, _) => (built, None),
    };
    // a batch that used its tries is over, even if a run was killed before it said so: no key
    if kept
        .pending
        .as_ref()
        .is_some_and(|p| p.tries >= BOARD_WAKE_MAX)
    {
        set(state, past, None, None);
        log.line(None, &format!("{BOARD_GAVE_UP}:#{first}"));
        if waker == BoardWaker::Codex {
            notify_board_fallback(
                env,
                state,
                log,
                row,
                &format!("codex board wake #{first} could not be delivered"),
            );
        }
        save_outcome(env, state, log);
        return Some(format!("gave-up #{first}"));
    }
    // the machine as it is now, after the read: a skip is no try and the batch waits
    if let Err(why) = fresh_board_target(env, row, claude, waker) {
        log.line(None, &why);
        return Some(why);
    }
    // the try is written down first; a file that cannot be written means no keys
    let before = kept.pending.clone();
    let tries_before = before.as_ref().map_or(0, |p| p.tries);
    set(
        state,
        cursor,
        Some(PendingBoardWake {
            first,
            tries: tries_before + 1,
            nudge: nudge.clone(),
        }),
        told.clone(),
    );
    if state.save(&env.paths.state()).is_err() {
        set(state, cursor, before, told.clone());
        let why = "skip:state-unwritable".to_owned();
        log.line(None, &why);
        return Some(why);
    }
    // the last reading before the keys, after the file was synced (which is slow)
    let (pane_id, pane_pid, comm) = match fresh_board_target(env, row, claude, waker) {
        Ok(found) => found,
        Err(why) => {
            // the try was saved before this check and no key went: take it back on disk too,
            // or a run killed now leaves a try that never happened
            set(state, cursor, before, told.clone());
            log.line(None, &why);
            save_outcome(env, state, log);
            return Some(why);
        }
    };
    let guard = guard_of(env, pane_pid, comm);
    // `no_response` is the codex outcome between typed and responded: the keys went and
    // the box emptied (the nudge was taken in), but no Working line and no echoed prompt
    // were seen within the watch — dealt with below by the notify fallback, never silently
    let (action, keys_went, confirmed, no_response) = match waker {
        BoardWaker::Claude => {
            let sent = submit_over_boot_text(
                env,
                state,
                session,
                &pane_id,
                claude,
                &nudge,
                also_own.as_deref(),
                SEND_BOARD,
                &guard,
            );
            match sent {
                Ok(WOKEN) => (format!("{WOKEN} #{first}"), true, true, false),
                Ok(_) => (NOT_SUBMITTED.to_owned(), true, false, false),
                Err(stop) => (stop.action, !stop.revert, false, false),
            }
        }
        BoardWaker::Codex => {
            match submit_codex_nudge(env, &pane_id, claude, &nudge, session, &guard) {
                CodexOutcome::Responded => (format!("responded #{first}"), true, true, false),
                CodexOutcome::NotSubmitted => (NOT_SUBMITTED.to_owned(), true, false, false),
                CodexOutcome::NoResponse => (format!("no-response #{first}"), true, false, true),
                CodexOutcome::Skip { action, keys_went } => (action, keys_went, false, false),
            }
        }
    };
    // where a confirmed (or, for a codex, a typed-but-unanswered) batch leaves the cursor
    // and `told`: judged by a receipt it sets `told` and the cursor stays, so the messages
    // stay readable until they are read (a reminder of the same unread messages counts
    // up); under the cursor alone the cursor moves past everything read, as before
    let (set_cursor, set_told) = if receipt.is_none() {
        (past, None)
    } else if reminder {
        let kept_told = told.clone().expect("a reminder has a told");
        (
            cursor,
            Some(ToldBoardWake {
                highest: kept_told.highest,
                at: now,
                reminders: kept_told.reminders + 1,
            }),
        )
    } else {
        (
            cursor,
            Some(ToldBoardWake {
                highest: batch_highest,
                at: now,
                reminders: 0,
            }),
        )
    };
    let save_delivery = |status| {
        if row.squad.is_none() {
            return;
        }
        let ids: Vec<_> = messages
            .iter()
            .filter(|m| unread.contains(&m.0) && crate::fleet_dispatch::explicit(&m.2))
            .map(|m| m.0)
            .collect();
        if !ids.is_empty()
            && (env.dispatch_delivery)(&crate::fleet_dispatch::Delivery {
                board: &board,
                host: &row.host,
                session,
                status,
                ids,
            })
            .is_err()
        {
            log.line(None, "board-dispatch-delivery-failed");
        }
    };
    if confirmed {
        set(state, set_cursor, None, set_told);
        let word = if waker == BoardWaker::Codex {
            BOARD_RESPONDED
        } else {
            BOARD_WOKEN
        };
        log.line(None, &format!("{word}:#{first}"));
        save_outcome(env, state, log);
        save_delivery(if waker == BoardWaker::Codex {
            "responded"
        } else {
            "woken"
        });
        return Some(action);
    }
    if no_response {
        log.line(None, &format!("{BOARD_NO_RESPONSE}:#{first}"));
        notify_board_fallback(
            env,
            state,
            log,
            row,
            &format!("codex board wake #{first} typed but no response seen"),
        );
        set(state, set_cursor, None, set_told);
        save_outcome(env, state, log);
        save_delivery("no-response");
        return Some(action);
    }
    log.line(None, &action);
    // a try counts only where keys were sent; the one written down before is taken back if none
    let tried = tries_before + u32::from(keys_went);
    if tried >= BOARD_WAKE_MAX {
        // the max is used: these messages are given up on, the cursor moves past them, and
        // nothing is posted (a codex's notify fallback just above is the exception)
        set(state, past, None, None);
        log.line(None, &format!("{BOARD_GAVE_UP}:#{first}"));
        if waker == BoardWaker::Codex {
            notify_board_fallback(
                env,
                state,
                log,
                row,
                &format!("codex board wake #{first} could not be delivered"),
            );
        }
        save_outcome(env, state, log);
        save_delivery("gave-up");
        return Some(format!("gave-up #{first}"));
    }
    set(
        state,
        cursor,
        Some(PendingBoardWake {
            first,
            tries: tried,
            nudge,
        }),
        told,
    );
    save_outcome(env, state, log);
    save_delivery(if keys_went { "typed" } else { "not-submitted" });
    Some(action)
}

/// The `skip:quota-until-…` action of a `rate_limit` whose reset `at` is still ahead: its local
/// clock, with the date where it is not today (the report's own `local_time`).
fn quota_until(now: u64, at: u64) -> String {
    let shown = crate::fleet_report::local_time(at);
    let clock = shown.get(11..16).unwrap_or("-");
    if shown.get(..10) == crate::fleet_report::local_time(now).get(..10) {
        format!("skip:quota-until-{clock}")
    } else {
        format!(
            "skip:quota-until-{} {clock}",
            shown.get(..10).unwrap_or("-")
        )
    }
}

/// An idle claude that stopped (`health` is `compact-stuck` or `api-error`): the episode it is
/// in, and the wake of it, or why not. The action as it is logged.
#[allow(clippy::too_many_arguments)]
fn stuck(
    env: &Env,
    state: &mut StateFile,
    key: &str,
    row: &SessionRow,
    health: &str,
    files: &ClaudeFiles,
    session_panes: &[&Pane],
    claude: &ClaudeId,
    log: &Log,
) -> String {
    let now = env.clock.now();
    let Some(episode_key) = files.episode.clone() else {
        log.line(None, "skip:no-episode-key");
        return "skip:no-episode-key".to_owned();
    };
    let config = env.wake;
    let wake = &mut state.rows.entry(key.to_owned()).or_default().wake;
    wake.dialog = None;
    // A compaction is a new episode when a new one comes (the claude went on and stopped again).
    // A failed call is not: a wake makes the claude call again, and while the API is down each
    // try writes a new failed line under a new uuid -- the episode is the same outage, counted
    // on, until the claude is idle with nothing wrong (`recovered`).
    let same = |e: &Episode| e.health == health && (health == API_ERROR || e.key == episode_key);
    if wake.episode.as_ref().is_none_or(|e| !same(e)) {
        wake.episode = Some(Episode {
            key: episode_key.clone(),
            health: health.to_owned(),
            wakes: 0,
            last_wake_at: None,
            gave_up: false,
            notified_at: None,
            claude: Some(*claude),
            last: None,
            nudge: None,
        });
    }
    let episode = wake.episode.as_mut().expect("set above");
    // The quota is still used up (`api-error` health, `Health::quota_resets_at`): typing now
    // would only be refused again and spend the episode's tries on it, so nothing is typed
    // and nothing is counted -- `wakes`, `last_wake_at`, `gave_up` and `notified_at` all stay
    // as they are, and no notice is sent. The episode above is still made or kept. This is
    // before the give-up check below: tries used before the refusal do not give up, and are
    // not told of, while the reset is still ahead; at or after it everything goes on as usual
    // with the tries it had.
    if let Some(resets_at) = files.quota_resets_at {
        if resets_at > now {
            let action = quota_until(now, resets_at);
            log.line(Some(&episode_key), &action);
            return action;
        }
    }
    let since_last = episode.last_wake_at.map(|t| now.saturating_sub(t));
    let waited = since_last.is_none_or(|s| s >= config.retry_secs);
    // the max is used: still stopped after the interval is the end of trying
    if episode.gave_up || (episode.wakes >= config.max_wakes && waited) {
        episode.gave_up = true;
        let tries = episode.wakes;
        let mut at = episode.notified_at;
        log.line(Some(&episode_key), CANNOT_WAKE);
        notify(
            env,
            log,
            row,
            Some(&episode_key),
            &format!("{health} not woken after {tries} tries"),
            &mut at,
        );
        if let Some(e) = state
            .rows
            .entry(key.to_owned())
            .or_default()
            .wake
            .episode
            .as_mut()
        {
            e.notified_at = at;
        }
        return CANNOT_WAKE.to_owned();
    }
    if episode.wakes >= config.max_wakes || !waited {
        let action = format!(
            "skip:retry-in-{}-min",
            config
                .retry_secs
                .saturating_sub(since_last.unwrap_or(0))
                .div_ceil(60)
        );
        log.line(Some(&episode_key), &action);
        return action;
    }
    let counted = |state: &StateFile| {
        state
            .rows
            .get(key)
            .and_then(|e| e.wake.episode.as_ref())
            .map_or(0, |e| e.wakes)
    };
    let before = counted(state);
    let done = type_nudge(
        env,
        state,
        key,
        row,
        files,
        session_panes,
        claude,
        &episode_key,
    );
    // how a wake that was counted ended; one that was not leaves what the last one said
    if counted(state) != before {
        if let Some(e) = state
            .rows
            .get_mut(key)
            .and_then(|e| e.wake.episode.as_mut())
        {
            e.last = done.as_ref().ok().map(|d| (*d).to_owned());
        }
    }
    let action = match done {
        Ok(done) => done.to_owned(),
        Err(why) => why,
    };
    log.line(Some(&episode_key), &action);
    action
}

/// Type the nudge into the pane of the claude `pid` and submit it: the count and the moment
/// written down first (a run that stops between the keys and its end does not lose them), the
/// machine read once more after that, and tmux's own guard at the instant of the keys. `Err`:
/// the reason nothing was typed (a skip, and no count) or that it is not known whether the keys
/// went (counted). `Ok`: `woken`, or `not-submitted` (counted).
#[allow(clippy::too_many_arguments)]
fn type_nudge(
    env: &Env,
    state: &mut StateFile,
    key: &str,
    row: &SessionRow,
    files: &ClaudeFiles,
    session_panes: &[&Pane],
    claude: &ClaudeId,
    episode_key: &str,
) -> Result<&'static str, String> {
    let pid = claude.pid;
    let now = env.clock.now();
    let procs = env.procs.snapshot();
    can_type(env, session_panes, &procs, pid, files)?;
    // counted before the keys; a file that cannot be written means no keys. The text of
    // this episode is fixed in the same save (built where the episode has none yet, as a
    // file from before the field): later tries type and compare against it exactly, so
    // a copy this try leaves in the box stays recognisable as ours even where the
    // supervisor state changed before the retry -- and where no key goes, the revert
    // below takes the text back with the count, nothing having been typed. A try that
    // ends `woken` clears the text again below: the box is empty, nothing of it can
    // still be there to recognise, and the next try builds it from the state then.
    let before = {
        let episode = state
            .rows
            .get_mut(key)
            .and_then(|e| e.wake.episode.as_mut())
            .expect("the episode is there");
        let before = (episode.wakes, episode.last_wake_at, episode.nudge.clone());
        episode.wakes = episode.wakes.saturating_add(1);
        episode.last_wake_at = Some(now);
        if episode.nudge.is_none() {
            // the prefix is added here, when typed, never stored in the row;
            // `DEFAULT_NUDGE` already carries it, which `wake_text` does not double
            episode.nudge = Some(wake_text(
                row.nudge.as_deref().unwrap_or(DEFAULT_NUDGE),
                &env.supervisor,
            ));
        }
        before
    };
    let nudge = state
        .rows
        .get(key)
        .and_then(|e| e.wake.episode.as_ref())
        .and_then(|e| e.nudge.clone())
        .expect("the episode's text is there");
    let revert = |state: &mut StateFile| {
        if let Some(episode) = state
            .rows
            .get_mut(key)
            .and_then(|e| e.wake.episode.as_mut())
        {
            (episode.wakes, episode.last_wake_at, episode.nudge) = before.clone();
        }
    };
    if state.save(&env.paths.state()).is_err() {
        revert(state);
        return Err("skip:state-unwritable".to_owned());
    }
    // the last reading before the keys, after the file was synced (which is slow): the same
    // claude, in the same state, at the same stop, in a pane that is its own
    let look = Look::now(env, &row.session).in_row(row);
    let again = files_of(env, &look.procs, pid);
    let same = look.claudes == [pid]
        && look.procs.procs.get(&pid).and_then(|p| p.start) == claude.start
        && again.health == files.health
        && again.episode.as_deref() == Some(episode_key);
    let fresh = look.panes();
    let target = if same {
        can_type(env, &fresh, &look.procs, pid, &again)
    } else {
        Err("skip:changed-before-keys".to_owned())
    };
    let (pane, comm) = match target {
        Ok(found) => found,
        Err(why) => {
            revert(state);
            return Err(why);
        }
    };
    let guard = guard_of(env, pane.pane_pid, comm);
    // the episode's own text, fixed when the try was saved above -- never rebuilt here,
    // so the box is compared against exactly what an earlier try typed
    match submit_over_boot_text(
        env,
        state,
        &row.session,
        &pane.pane_id,
        claude,
        &nudge,
        None,
        SEND_STUCK,
        &guard,
    ) {
        Ok(WOKEN) => {
            // the Enter was confirmed and the box is empty: no copy of this text can
            // still be there, so nothing needs recognising any more -- clear it, and the
            // next try of this episode builds its text again from the row's nudge and
            // the supervisor state then. `not-submitted` (below, `Ok(done)`) and a try
            // whose outcome is unknown (`Err`) keep it, as an earlier copy may sit in
            // the box. Saved with the rest of the run's state at its end.
            if let Some(episode) = state
                .rows
                .get_mut(key)
                .and_then(|e| e.wake.episode.as_mut())
            {
                episode.nudge = None;
            }
            Ok(WOKEN)
        }
        Ok(done) => Ok(done),
        Err(stop) => {
            if stop.revert {
                revert(state);
            }
            Err(stop.action)
        }
    }
}

/// The status of the claude `claude` (pid and start) in its own pid file, where it is still
/// that very process: the pid is there, its start is the one `claude` was read with (where a
/// start is known), and it is a claude. `None` where it is not that process or its status
/// cannot be told -- in particular a claude that ended and another that took its pane (or its
/// pid) is not `claude`, whatever the pid file of the pid now says, so no key of `submit_nudge`
/// is pressed for it. This is the reading on the key path, in this order: the process snapshot
/// and the identity in it, then the pid file, accepted only where it is the process's own
/// (`fleet_actual::own_pid_file`), and its status (`fleet_actual::status_of`). The pid file
/// is the last thing read: no transcript, nothing else.
fn same_claude_status(env: &Env, claude: &ClaudeId) -> Option<String> {
    let procs = env.procs.snapshot();
    let proc = procs.procs.get(&claude.pid)?;
    if claude.start.is_some() && proc.start != claude.start {
        return None;
    }
    if !procs
        .comm(claude.pid)
        .is_some_and(crate::fleet::is_claude_comm)
    {
        return None;
    }
    own_pid_file(env.procs, &procs, &env.home, claude.pid).and_then(|(_, file)| status_of(&file))
}

/// `submit_nudge` for a wake that comes after the boot wake's: the boot text the state file keeps
/// of `session` is claudecat's own where it is still in the box, and is forgotten once the box
/// was seen without it. So are the reminders' texts it keeps (`remind_left`), forgotten once the
/// box is known to be empty or to hold this wake's text; a send that stopped keeps them all.
/// `also_own` is one more text of this wake's own (the board wake's other nudge text,
/// `board_round`): a single copy of it in the box is claudecat's too. Saved with the wake's own
/// outcome.
#[allow(clippy::too_many_arguments)]
fn submit_over_boot_text(
    env: &Env,
    state: &mut StateFile,
    session: &str,
    pane_id: &str,
    claude: &ClaudeId,
    nudge: &str,
    also_own: Option<&str>,
    kind: &str,
    guard: &Guard,
) -> Result<&'static str, Stop> {
    let mut left = state.boot_left.get(session).cloned();
    let reminders = state.remind_left.get(session).into_iter().flatten();
    let own: Vec<&str> = also_own
        .into_iter()
        .chain(reminders.map(String::as_str))
        .collect();
    let sent = submit_nudge(
        env, pane_id, claude, nudge, &mut left, &own, session, kind, guard,
    );
    if left.is_none() {
        state.boot_left.remove(session);
    }
    if sent.is_ok() {
        state.remind_left.remove(session);
    }
    sent
}

/// Why `submit_nudge` stopped: the action to log, and whether the wake is not counted (no key
/// had gone, and nothing is not known about that).
struct Stop {
    action: String,
    revert: bool,
}

/// What the input box of Claude Code and the screen around it show, read from a capture with its
/// escape sequences (`Tmux::capture`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Screen {
    /// The box's input, one trimmed line each with the empty ones left out; `None` where no box
    /// can be found (no two rules, `─` at the start of a line and no `❯` in it, with a `❯` line between them) -- not an empty one.
    pub(crate) input: Option<Vec<String>>,
    /// `esc to interrupt` is in the footer just below the box: Claude is working on something.
    pub(crate) working: bool,
    /// A dialog of some kind is on the screen: a menu in the box or just below it, or a ruled
    /// screen whose first line is not the box's prompt. A screen with no rules at all has no
    /// box to tell a dialog from; it is unreadable (`input` is `None`), which no key treats
    /// any better. No key is ever pressed into a screen that says dialog.
    pub(crate) dialog: bool,
}

/// What an input box holds, against the nudge of the row.
#[derive(Debug, PartialEq, Eq)]
enum Held {
    Empty,
    /// This many copies of the nudge and nothing else.
    Nudges(usize),
    /// Anything else: a person's text.
    Draft,
}

/// The input without its whitespace: a text longer than the box is wide is wrapped on screen.
fn flat(s: &str) -> String {
    s.split_whitespace().collect()
}

impl Screen {
    fn held(&self, nudge: &str) -> Option<Held> {
        let input = self.input.as_ref()?;
        if input.is_empty() {
            return Some(Held::Empty);
        }
        // lines are compared with their whitespace left out (`flat`)
        let (had, one) = (flat(&input.join(" ")), flat(nudge));
        Some(match had.len().checked_div(one.len()) {
            Some(n) if n > 0 && had == one.repeat(n) => Held::Nudges(n),
            _ => Held::Draft,
        })
    }

    /// Whether the input, wrapped or not, has `text` anywhere in it.
    fn contains(&self, text: &str) -> bool {
        self.input
            .as_ref()
            .is_some_and(|input| flat(&input.join(" ")).contains(&flat(text)))
    }

    /// Whether the input is the start of `text` and nothing else: what `C-u`, which takes one
    /// line, leaves of a text over several.
    fn begins(&self, text: &str) -> bool {
        self.input
            .as_ref()
            .is_some_and(|input| flat(text).starts_with(&flat(&input.join(" "))))
    }
}

/// The text of `line` that is plain input, and the whole of it: what an escape sequence says is
/// not input is the grey placeholder (dim, or a colour of its own) and the cursor (inverse video).
/// Claude Code draws what is typed in the default colour, so a character is input only while no
/// SGR of those is on. Each pair is a character and whether it is input. Escape sequences are
/// skipped as ECMA-48 has them: a CSI up to its final byte (0x40-0x7E), an OSC up to BEL or
/// `ESC \`, any other escape with its intermediate bytes (0x20-0x2F) and one final one; the
/// arguments of an extended colour (`38;5;n`, `38;2;r;g;b`, and the `48` ones) are no SGR codes.
fn styled(line: &str) -> Vec<(char, bool)> {
    let (mut dim, mut colour, mut inverse) = (false, false, false);
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push((c, !dim && !colour && !inverse));
            continue;
        }
        match chars.peek() {
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        // `ESC \` ends it; an escape of anything else is left to be read
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
                continue;
            }
            Some('[') => {}
            _ => {
                while chars
                    .next_if(|c| ('\u{20}'..='\u{2f}').contains(c))
                    .is_some()
                {}
                chars.next();
                continue;
            }
        }
        chars.next();
        let mut params = String::new();
        let mut last = None;
        for c in chars.by_ref() {
            if ('\u{40}'..='\u{7e}').contains(&c) {
                last = Some(c);
                break;
            }
            params.push(c);
        }
        if last != Some('m') {
            continue;
        }
        let mut codes = params.split(';');
        while let Some(code) = codes.next() {
            let n = code.split(':').next().unwrap_or("");
            match n.parse::<u32>().unwrap_or(0) {
                0 => (dim, colour, inverse) = (false, false, false),
                2 => dim = true,
                22 => dim = false,
                7 => inverse = true,
                27 => inverse = false,
                39 => colour = false,
                30..=37 | 90..=97 => colour = true,
                extended @ (38 | 48) => {
                    colour |= extended == 38;
                    // `38;5;n` and `38;2;r;g;b` carry their numbers in the next parameters
                    // (the colon form carries them in this one)
                    if !code.contains(':') {
                        let skip = match codes.next() {
                            Some("5") => 1,
                            Some("2") => 3,
                            _ => 0,
                        };
                        for _ in 0..skip {
                            codes.next();
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// How many `─` a line starts with to be a rule of the input box.
const RULE_MIN: usize = 6;
/// The lines just below the box's bottom rule: a dialog's footer is there, and so is the
/// footer line a working Claude Code says `esc to interrupt` in.
const FOOTER_LINES: usize = 3;
/// The prompt of the input box at the start of its first line: `❯` and a no-break space. The
/// selection lists of Claude Code's dialogs are indented and have `❯` and a plain space.
const PROMPT: [char; 2] = ['\u{276f}', '\u{a0}'];

/// Whether `line` is a line of a menu, which an input box has none of: a numbered choice, or
/// the footer that says how to answer a dialog.
fn menu_line(line: &str) -> bool {
    let t = line.trim();
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    (digits > 0 && t[digits..].starts_with('.'))
        || t.contains("Enter to confirm")
        || t.contains("Esc to cancel")
}

/// Whether Claude Code asks `Run anyway?` of a command that auto mode blocked. The question is a
/// box of its own right above the input box, from `╭ Run anyway?` to a line `╰` that names the
/// key to deny it, every line at column 0; what a conversation quotes of it is indented.
/// Measured on a pane of 2026-12-29.
pub(crate) fn asks_to_run(capture: &str) -> bool {
    let lines: Vec<String> = capture
        .lines()
        .map(|l| styled(l).iter().map(|(c, _)| *c).collect())
        .collect();
    let is_rule = |l: &String| l.chars().take_while(|&c| c == '\u{2500}').count() >= RULE_MIN;
    let Some(bottom) = lines.iter().rposition(is_rule) else {
        return false;
    };
    let Some(top) = lines[..bottom].iter().rposition(is_rule) else {
        return false;
    };
    let mut above = lines[..top]
        .iter()
        .rev()
        .skip_while(|l| l.trim().is_empty());
    above
        .next()
        .is_some_and(|l| l.starts_with('\u{2570}') && l.contains(" deny"))
        && above
            .find(|l| !l.starts_with('\u{2502}'))
            .is_some_and(|l| l.starts_with("\u{256d} Run anyway?"))
}

/// The screen as `Screen`: the input box is between the last two rules of `─` of the capture,
/// its first line at column 0 (after the escape sequences) `❯` and a no-break space and the
/// others as they are. A screen with a menu in the box or just below it is a dialog, not a box:
/// unreadable, whatever its active item's colour makes of it.
pub(crate) fn parse_screen(capture: &str) -> Screen {
    let lines: Vec<Vec<(char, bool)>> = capture.lines().map(styled).collect();
    let text = |l: &[(char, bool)]| l.iter().map(|(c, _)| *c).collect::<String>();
    let plain: Vec<String> = lines.iter().map(|l| text(l)).collect();
    // a rule may carry a label (the session's name) in it, so it is a run of `─` at its start
    let is_rule = |l: &String| {
        let t = l.trim();
        !t.contains('\u{276f}') && t.chars().take_while(|&c| c == '\u{2500}').count() >= RULE_MIN
    };
    let rules: Vec<usize> = (0..plain.len()).filter(|&i| is_rule(&plain[i])).collect();
    let none = Screen {
        input: None,
        working: false,
        dialog: false,
    };
    let [.., top, bottom] = rules.as_slice() else {
        return none;
    };
    let (top, bottom) = (*top, *bottom);
    let inside = &lines[top + 1..bottom];
    // `bottom` is a rule after `top`, so the box may have no line at all
    let prompt_at_column_0 = inside
        .first()
        .is_some_and(|l| l.iter().map(|(c, _)| *c).take(2).eq(PROMPT));
    let below = bottom + 1..plain.len().min(bottom + 1 + FOOTER_LINES);
    // the first line is looked at as it is and without its prompt: `❯ 1. Yes` is a choice
    let unprompted: String = plain[top + 1].chars().skip(PROMPT.len()).collect();
    let menu =
        menu_line(&unprompted) || (top + 1..bottom).chain(below).any(|i| menu_line(&plain[i]));
    if !prompt_at_column_0 || menu {
        return Screen {
            dialog: true,
            ..none
        };
    }
    let mut input = Vec::new();
    for (i, l) in (top + 1..bottom).zip(inside) {
        let from = if i == top + 1 { PROMPT.len() } else { 0 };
        let typed: String = l[from..]
            .iter()
            .filter(|(_, p)| *p)
            .map(|(c, _)| *c)
            .collect();
        if !typed.trim().is_empty() {
            input.push(typed.trim().to_owned());
        }
    }
    // `esc to interrupt` is in the footer just below the box's bottom rule; above the top rule
    // the same words are transcript text
    let working = plain[bottom + 1..plain.len().min(bottom + 1 + FOOTER_LINES)]
        .iter()
        .any(|l| l.contains(WORKING));
    Screen {
        input: Some(input),
        working,
        dialog: false,
    }
}

/// The prompt of the codex input box at the start of its first line: `›` (or a `❯`) and a
/// space. Measured on codex-cli 0.177.4 (spike for this wake): the box is between the same
/// `─` rules as Claude Code's, its placeholder dim text, and its working line — `• Working
/// (1s • esc to interrupt)` — above the top rule, where Claude's `esc to interrupt` sits in
/// the footer below the box.
const CODEX_PROMPTS: [char; 2] = ['\u{203a}', '\u{276f}'];

/// The screen of a codex pane, as `Screen` (`parse_screen`'s shape): the box between the
/// last two rules, its first line at column 0 the codex prompt and a space, the dim
/// placeholder not input. Working is `esc to interrupt` in the few lines above the top
/// rule (the Working line), or in the footer just below the box, and likewise the
/// `esc cancel` of the `Waiting for startup` footer seen right after a submit. A menu in
/// or below the box, or no box at all, is a dialog / unreadable — never typed into.
pub(crate) fn parse_codex_screen(capture: &str) -> Screen {
    let lines: Vec<Vec<(char, bool)>> = capture.lines().map(styled).collect();
    let text = |l: &[(char, bool)]| l.iter().map(|(c, _)| *c).collect::<String>();
    let plain: Vec<String> = lines.iter().map(|l| text(l)).collect();
    let is_rule = |l: &String| {
        let t = l.trim();
        !t.contains('\u{276f}')
            && !t.contains('\u{203a}')
            && t.chars().take_while(|&c| c == '\u{2500}').count() >= RULE_MIN
    };
    let rules: Vec<usize> = (0..plain.len()).filter(|&i| is_rule(&plain[i])).collect();
    let none = Screen {
        input: None,
        working: false,
        dialog: false,
    };
    let [.., top, bottom] = rules.as_slice() else {
        return none;
    };
    let (top, bottom) = (*top, *bottom);
    let inside = &lines[top + 1..bottom];
    let first_two: Vec<char> = plain
        .get(top + 1)
        .map(|l| l.chars().take(2).collect())
        .unwrap_or_default();
    let prompt_at_column_0 = first_two.len() == 2
        && CODEX_PROMPTS.contains(&first_two[0])
        && (first_two[1] == ' ' || first_two[1] == '\u{a0}');
    let below = bottom + 1..plain.len().min(bottom + 1 + FOOTER_LINES);
    let unprompted: String = plain
        .get(top + 1)
        .map(|l| l.chars().skip(2).collect())
        .unwrap_or_default();
    let menu = menu_line(&unprompted)
        || (top + 1..bottom)
            .chain(below.clone())
            .any(|i| menu_line(&plain[i]));
    if !prompt_at_column_0 || menu {
        return Screen {
            dialog: true,
            ..none
        };
    }
    let mut input = Vec::new();
    for (i, l) in (top + 1..bottom).zip(inside) {
        let from = if i == top + 1 { 2 } else { 0 };
        let typed: String = l
            .iter()
            .skip(from)
            .filter(|(_, p)| *p)
            .map(|(c, _)| *c)
            .collect();
        if !typed.trim().is_empty() {
            input.push(typed.trim().to_owned());
        }
    }
    let above_lo = top.saturating_sub(4);
    let working = (above_lo..top).any(|i| plain[i].contains(WORKING))
        || below
            .clone()
            .any(|i| plain[i].contains(WORKING) || plain[i].contains("esc cancel"));
    Screen {
        input: Some(input),
        working,
        dialog: false,
    }
}

/// The plain lines of `capture` above the input box's top rule: where a submitted user
/// message stands once it has been taken in (`› <text>`).
fn above_box_lines(capture: &str) -> Vec<String> {
    let plain: Vec<String> = capture
        .lines()
        .map(|l| styled(l).iter().map(|(c, _)| *c).collect())
        .collect();
    let is_rule = |l: &String| {
        let t = l.trim();
        !t.contains('\u{276f}')
            && !t.contains('\u{203a}')
            && t.chars().take_while(|&c| c == '\u{2500}').count() >= RULE_MIN
    };
    let rules: Vec<usize> = (0..plain.len()).filter(|&i| is_rule(&plain[i])).collect();
    match rules.as_slice() {
        [.., top, _] => plain[..*top].to_vec(),
        _ => Vec::new(),
    }
}

/// Whether the nudge already stands above the box as a submitted message: the prompt a
/// codex echoes when it has taken a submit in, seen even where its Working line came and
/// went between two polls.
fn codex_echo(capture: &str, nudge: &str) -> bool {
    flat(&above_box_lines(capture).join(" ")).contains(&flat(nudge))
}

/// Whether `codex` (pid and start) is still that very process and still a codex: the pid
/// is there, its start is the one it was read with (where a start is known), and it
/// classifies codex. As `same_claude_status`, the check before every key.
fn same_codex(env: &Env, codex: &ClaudeId) -> bool {
    let procs = env.procs.snapshot();
    let Some(proc) = procs.procs.get(&codex.pid) else {
        return false;
    };
    if codex.start.is_some() && proc.start != codex.start {
        return false;
    }
    is_codex(env.procs, &procs, codex.pid)
}

/// What one `submit_codex_nudge` came to.
#[derive(Debug, PartialEq, Eq)]
enum CodexOutcome {
    /// Typed (or already in the box), entered, seen working or echoed, and back at an
    /// idle box: the codex responded.
    Responded,
    /// Enter pressed `1 + ENTER_RETRIES` times and the text is still in the box.
    NotSubmitted,
    /// The box emptied — the nudge was taken in — but within the watch no Working line
    /// and no echoed prompt was seen, so no response can be told.
    NoResponse,
    /// Nothing further was pressed; `keys_went` where a key had already gone.
    Skip { action: String, keys_went: bool },
}

/// One press of the codex wake: the process identity verified immediately before it, as
/// `submit_nudge`'s presses.
fn codex_press(
    env: &Env,
    pane_id: &str,
    codex: &ClaudeId,
    keys: Keys,
    guard: &Guard,
    went: &mut bool,
) -> Result<(), CodexOutcome> {
    if !same_codex(env, codex) {
        return Err(CodexOutcome::Skip {
            action: CHANGED_MID_WAKE.to_owned(),
            keys_went: *went,
        });
    }
    match env.tmux.send_keys(pane_id, keys, guard) {
        Ok(Sent::Typed) => {
            *went = true;
            Ok(())
        }
        Ok(Sent::Refused) => Err(CodexOutcome::Skip {
            action: "skip:guard".to_owned(),
            keys_went: *went,
        }),
        Err(e) => Err(CodexOutcome::Skip {
            action: format!("skip:send-failed ({e})"),
            keys_went: true,
        }),
    }
}

/// One capture of the codex pane, parsed; a failed capture after keys went counts as tried.
fn codex_read(env: &Env, pane_id: &str, went: bool) -> Result<(String, Screen), CodexOutcome> {
    match env.tmux.capture(pane_id) {
        Ok(c) => {
            let screen = parse_codex_screen(&c);
            Ok((c, screen))
        }
        Err(e) => Err(CodexOutcome::Skip {
            action: format!("skip:send-failed ({e})"),
            keys_went: went,
        }),
    }
}

/// The board nudge into a codex's box, submitted and watched for its response — the
/// codex counterpart of `submit_nudge`, smaller on purpose (spike, codex-cli 0.177.4):
/// text and Enter are separate presses of their own (a burst is a paste), the box is read
/// before the typing and again after it, a person's draft and several copies of our own
/// text are never cleared or typed over (codex clearing keys were not measured; a copy
/// an earlier try left gets the Enter only). After each Enter the screen is read every
/// `POLL`, up to `CONFIRM_POLLS` times and `ENTER_RETRIES` Enters in all: the Working
/// line seen and then gone, or the submitted prompt echoed above the box, is the
/// response; the box still holding the text at the end is `NotSubmitted`; the box empty
/// with neither seen is `NoResponse`. A busy codex (Working line on the first reading)
/// gets no key at all. One record of the sending goes to the wake-send record.
#[allow(clippy::too_many_arguments)]
fn submit_codex_nudge(
    env: &Env,
    pane_id: &str,
    codex: &ClaudeId,
    nudge: &str,
    session: &str,
    guard: &Guard,
) -> CodexOutcome {
    let outcome = submit_codex_nudge_inner(env, pane_id, codex, nudge, guard);
    let word = match &outcome {
        CodexOutcome::Responded | CodexOutcome::NoResponse => "submitted",
        CodexOutcome::NotSubmitted => "not-submitted",
        CodexOutcome::Skip { .. } => "given-up",
    };
    record_send(env, session, SEND_BOARD, None, word);
    outcome
}

fn submit_codex_nudge_inner(
    env: &Env,
    pane_id: &str,
    codex: &ClaudeId,
    nudge: &str,
    guard: &Guard,
) -> CodexOutcome {
    let mut went = false;
    let skip = |action: &str, keys_went: bool| CodexOutcome::Skip {
        action: action.to_owned(),
        keys_went,
    };
    // the first reading, before any key: the same codex, a box that can be read, not working
    let first = match env.tmux.capture(pane_id) {
        Ok(c) => parse_codex_screen(&c),
        Err(_) => return skip("skip:input-unreadable", went),
    };
    if !same_codex(env, codex) {
        return skip(CHANGED_MID_WAKE, went);
    }
    if first.input.is_none() {
        return skip("skip:input-unreadable", went);
    }
    if first.working {
        return skip("skip:codex-busy", went);
    }
    match first.held(nudge) {
        // a person's draft, or several copies of our own text (never cleared here)
        Some(Held::Draft | Held::Nudges(0 | 2..)) => {
            return skip("skip:input-has-draft", went);
        }
        Some(Held::Nudges(1)) => {}
        Some(Held::Empty) => {
            if let Err(stop) =
                codex_press(env, pane_id, codex, Keys::Literal(nudge), guard, &mut went)
            {
                return stop;
            }
            env.clock.sleep(SETTLE);
            let (_, screen) = match codex_read(env, pane_id, went) {
                Ok(found) => found,
                Err(stop) => return stop,
            };
            match screen.held(nudge) {
                Some(Held::Draft) => return skip("skip:input-has-draft", went),
                Some(Held::Nudges(1))
                    if screen.input.is_some() && !screen.working && !screen.dialog => {}
                _ => return skip("skip:typed-not-seen", went),
            }
        }
        None => return skip("skip:input-unreadable", went),
    }
    let mut saw_working = false;
    let mut emptied = false;
    for _retry in 0..=ENTER_RETRIES {
        let (raw, screen) = match codex_read(env, pane_id, went) {
            Ok(found) => found,
            Err(stop) => return stop,
        };
        if screen.working {
            saw_working = true;
        } else {
            match screen.held(nudge) {
                Some(Held::Empty) => {
                    emptied = true;
                    if saw_working || codex_echo(&raw, nudge) {
                        return CodexOutcome::Responded;
                    }
                }
                Some(Held::Nudges(1)) if screen.input.is_some() && !screen.dialog => {
                    if let Err(stop) =
                        codex_press(env, pane_id, codex, Keys::Enter, guard, &mut went)
                    {
                        return stop;
                    }
                }
                Some(Held::Draft) | Some(Held::Nudges(_)) => {
                    return skip("skip:input-has-draft", went);
                }
                None => return skip("skip:input-unreadable", went),
            }
        }
        for _ in 0..CONFIRM_POLLS {
            env.clock.sleep(POLL);
            let (raw, screen) = match codex_read(env, pane_id, went) {
                Ok(found) => found,
                Err(stop) => return stop,
            };
            if screen.working {
                saw_working = true;
                continue;
            }
            match screen.held(nudge) {
                Some(Held::Empty) => {
                    emptied = true;
                    if saw_working || codex_echo(&raw, nudge) {
                        return CodexOutcome::Responded;
                    }
                }
                Some(Held::Nudges(_)) => {}
                Some(Held::Draft) => return skip("skip:input-has-draft", went),
                None => {
                    if saw_working {
                        return CodexOutcome::Responded;
                    }
                    return skip("skip:input-unreadable", went);
                }
            }
        }
    }
    if emptied {
        CodexOutcome::NoResponse
    } else {
        CodexOutcome::NotSubmitted
    }
}

/// What the trim of the wake-send record keeps: the old half goes, so the whole lines after
/// the first newline at or past the middle. With no newline from the middle on there is no
/// whole line there to keep, and nothing is kept.
fn newer_half(all: &[u8]) -> &[u8] {
    let half = all.len() / 2;
    let from = all[half..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(all.len(), |at| half + at + 1);
    &all[from..]
}

/// One line of the wake-send record (`Paths::wake_sends`): when, the host, the session, which
/// wake (`SEND_STUCK`/`SEND_BOARD`/`SEND_BOOT`), the status read before the first key (`-`
/// where it could not be told) and how it ended (`submitted`, `not-submitted`, `given-up`).
/// Appended to the record file in the data directory; past `WAKE_SENDS_MAX_BYTES` the old
/// half goes and the rest is rewritten whole. Nothing of a screen and nothing of a board
/// message is ever in it: the host, session and status are the only words from outside, each
/// printable-escaped (the status capped, as statuses are carried elsewhere). A record that
/// cannot be written changes nothing else: one line on stderr saying so. The ensure log
/// already carries each wake decision's action, but not this, per sending: the host, which
/// wake sent it, the status read before, and the one ended word -- hence this file.
fn record_send(env: &Env, session: &str, kind: &str, status: Option<&str>, outcome: &str) {
    let file = env.paths.wake_sends();
    let line = json!({
        "ts": rfc3339_utc(env.clock.now()),
        "host": env.self_host.as_deref().map_or("-".to_owned(), printable),
        "session": printable(session),
        "wake": kind,
        "status": status.map_or_else(|| "-".to_owned(), |s| printable(&cap_unknown_status(s))),
        "outcome": outcome,
    });
    let written = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut handle = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&file)?;
        handle.write_all(line.to_string().as_bytes())?;
        handle.write_all(b"\n")?;
        drop(handle);
        if std::fs::metadata(&file).is_ok_and(|m| m.len() > WAKE_SENDS_MAX_BYTES) {
            let all = std::fs::read(&file)?;
            write_private(&file, newer_half(&all))?;
        }
        Ok(())
    })();
    if let Err(e) = written {
        (env.say)(&format!(
            "fleet ensure: the wake-send record {} could not be written ({e}): the wake itself is unchanged.",
            file.display()
        ));
    }
}

/// The nudge into the input box of the claude's pane, and submitted (the ticket's steps):
/// 1. the box is read, with the claude's status: unreadable, a person's draft, or a claude no
///    longer idle is a skip, with no key pressed; one copy of the nudge is what an earlier wake
///    typed and did not submit (Enter only); several copies are cleared with `C-u`, which takes
///    the text of the line the cursor is on, and on an empty line joins it to the one above: `n`
///    lines take `2n - 1` presses, so at most `2n + 1` are pressed, `SETTLE_KEY` waited and the
///    box read after each, and the clearing stopped once it is empty; an empty box is typed into.
///    `left` is a text an earlier boot wake may have left in the box (`StateFile::boot_left`): a
///    box of exactly one copy of that text and nothing else is claudecat's own too and is
///    cleared the same way (what remains between the presses being the start of it), while
///    anything more -- a second copy included -- is a draft. `left`
///    is set to `None` once the box was seen without it. `also_own` is the same for
///    more texts of claudecat's own (the board wake's other nudge text, reminders' texts): a
///    box of exactly one copy of one of them is ours too, cleared the same way — the copy an
///    earlier round typed is never read as a person's draft;
/// 2. the nudge is typed alone, `SETTLE` is waited and the screen is read again: the wake
///    text really in the box, no dialog of any kind on the screen and the claude still at its
///    prompt, or no Enter is pressed and this sending ends, the text left for the next round;
/// 3. Enter is pressed as a press of its own, on that reading alone (below), and the screen
///    is read every `POLL`, up to `CONFIRM_POLLS` times, for the box empty or
///    `esc to interrupt`; if not, the screen is read again the same way and Enter only then,
///    up to `ENTER_RETRIES` times more, and never a retyping. Before the first key of all,
///    two readings `IDLE_CONFIRM_INTERVAL` apart must both see the claude idle (step 1's
///    first reading and the one after the interval); a claude waiting for an answer or an
///    approval -- here `waiting` or unknown, unknown counting as waiting -- or a screen that
///    shows a dialog gets no key at all. One record of the sending goes to the wake-send
///    record (`record_send`) whatever it came to.
///
/// Every press is its own tmux run under tmux's own guard, and the reading before it -- the
/// first one for the first press, the one after the press before for the rest -- is of the
/// claude's pid file as well as of the box: the claude is still idle (a dialog is `waiting`) and
/// the box is as the step expects -- copies of the nudge before a `C-u`, empty before the
/// typing, exactly one copy before an Enter. A draft at any point stops the wake and is never
/// touched; anything else that changed is `skip:changed-mid-wake`, counted when a key had gone.
/// `Ok`: `woken`, or `not-submitted`.
///
/// The claude of those readings is the one claude it started for, by pid and start time
/// (`same_claude_status`), and `press` reads it once more immediately before every key but
/// Enter -- the text and each `C-u` -- and presses nothing where another claude has taken the
/// pane (or the pid) meanwhile: the tmux guard alone only knows the pane and the name in
/// front of it, not which claude it is. An Enter is pressed on the verified reading just
/// before it -- screen, process snapshot and identity, then the status -- with nothing
/// between the check and the tmux run: no second capture, no sleep, no further status
/// reading. For every key the status in the pid file is the last thing read before the tmux
/// run, and no transcript is read there. The status can still change between that reading and
/// tmux taking the key, and nothing outside Claude Code can make the two one step; that gap,
/// very short, is left.
///
/// Known limit, accepted: a clear that is cut off half way -- some `C-u`s gone, then this wake
/// stops before the box is empty (a crash, a failed press) -- leaves the start of the boot
/// text in the box. This call still recognises that remainder as the boot text (`begins`, in
/// the clearing loop), but the next wake sees a box without the full text, forgets `left`, and
/// takes the remainder for a person's draft from then on, so that session is not woken over
/// it. That is accepted rather than recognised across wakes: the start of a text could be a
/// person's own words, and a person's text is never cleared.
#[allow(clippy::too_many_arguments)]
fn submit_nudge(
    env: &Env,
    pane_id: &str,
    claude: &ClaudeId,
    nudge: &str,
    left: &mut Option<String>,
    also_own: &[&str],
    session: &str,
    kind: &str,
    guard: &Guard,
) -> Result<&'static str, Stop> {
    let mut status_before: Option<String> = None;
    let result = submit_nudge_inner(
        env,
        pane_id,
        claude,
        nudge,
        left,
        also_own,
        &mut status_before,
        guard,
    );
    let outcome = match &result {
        Ok(WOKEN) => "submitted",
        Ok(_) => "not-submitted",
        Err(_) => "given-up",
    };
    record_send(env, session, kind, status_before.as_deref(), outcome);
    result
}

/// `submit_nudge`'s own work; `status_before` is where it leaves, for the record
/// `submit_nudge` writes, the status of the reading just before the first key -- the one that
/// key was pressed on, never overwritten by a later one; where no key went, of the last
/// reading before it gave up. `None` where that status could not be told.
#[allow(clippy::too_many_arguments)]
fn submit_nudge_inner(
    env: &Env,
    pane_id: &str,
    claude: &ClaudeId,
    nudge: &str,
    left: &mut Option<String>,
    also_own: &[&str],
    status_before: &mut Option<String>,
    guard: &Guard,
) -> Result<&'static str, Stop> {
    let mut went = false;
    let press = |keys: Keys, went: &mut bool, status_before: &mut Option<String>| {
        // immediately before the key: still the same claude, still at its prompt
        let status = same_claude_status(env, claude);
        if !*went {
            status_before.clone_from(&status);
        }
        if !at_prompt(status.as_deref()) {
            return Err(Stop {
                action: CHANGED_MID_WAKE.to_owned(),
                revert: !*went,
            });
        }
        match env.tmux.send_keys(pane_id, keys, guard) {
            Ok(Sent::Typed) => {
                *went = true;
                Ok(())
            }
            Ok(Sent::Refused) => Err(Stop {
                action: "skip:guard".to_owned(),
                revert: !*went,
            }),
            // whether the keys went is not known: it stays counted
            Err(e) => Err(Stop {
                action: format!("skip:send-failed ({e})"),
                revert: false,
            }),
        }
    };
    // the box, and the claude's status in its pid file read at the same moment
    let read = || {
        let screen = env
            .tmux
            .capture(pane_id)
            .map(|c| parse_screen(&c))
            .map_err(|e| Stop {
                action: format!("skip:send-failed ({e})"),
                revert: false,
            })?;
        Ok((screen, same_claude_status(env, claude)))
    };
    let stop = |action: &str, went: bool| Stop {
        action: action.to_owned(),
        revert: !went,
    };
    // nothing has gone yet: a capture that fails here is not a wake that was tried. Two
    // readings in a row, `IDLE_CONFIRM_INTERVAL` apart, must both see this claude at its
    // prompt before any key: this first of the two, and the operative `first` below. A
    // status that is not known counts as waiting, like every other non-prompt status.
    let probe_status = match env.tmux.capture(pane_id) {
        Ok(_) => same_claude_status(env, claude),
        Err(_) => return Err(stop("skip:input-unreadable", went)),
    };
    *status_before = probe_status.clone();
    if !at_prompt(probe_status.as_deref()) {
        return Err(stop(CHANGED_MID_WAKE, went));
    }
    env.clock.sleep(IDLE_CONFIRM_INTERVAL);
    let first = match env.tmux.capture(pane_id) {
        Ok(c) => parse_screen(&c),
        Err(_) => return Err(stop("skip:input-unreadable", went)),
    };
    // the claude's status at the same moment, the same reader `can_type` uses: this reading is
    // the one before the first press, as every later reading is the one before the press after it
    let first_status = same_claude_status(env, claude);
    *status_before = first_status.clone();
    if first.input.is_some() && left.as_ref().is_some_and(|text| !first.contains(text)) {
        *left = None;
    }
    let held = first.held(nudge);
    // another text of ours and nothing else — the boot wake's left in the box, or this
    // wake's other text (`also_own`, the board wake's plain text beside the one with the
    // receipt command and the other way round): exactly one copy of it is ours, to be
    // cleared as copies of the nudge are; several copies are a draft (a person's second
    // copy is not claudecat's to clear), however the copies of this wake's own nudge are
    // treated above
    let boot_text = match held {
        Some(Held::Draft) => left
            .iter()
            .map(String::as_str)
            .chain(also_own.iter().copied())
            .map(str::to_owned)
            .find(|text| matches!(first.held(text), Some(Held::Nudges(1)))),
        _ => None,
    };
    // the reading the first Enter is pressed on: the one just after the typing where this
    // round typed, taken fresh at the Enter where it did not (an earlier round's copy)
    let mut ready: Option<(Screen, Option<String>)> = None;
    match held {
        None => return Err(stop("skip:input-unreadable", went)),
        Some(Held::Draft) if boot_text.is_none() => return Err(stop("skip:input-has-draft", went)),
        // a dialog came up between the reading before the keys and this one: no key has gone
        _ if !at_prompt(first_status.as_deref()) || first.dialog => {
            return Err(stop(CHANGED_MID_WAKE, went))
        }
        Some(Held::Nudges(1)) => {}
        held => {
            if held != Some(Held::Empty) {
                let ours = boot_text.as_deref().unwrap_or(nudge);
                let lines = first.input.as_ref().map_or(0, Vec::len);
                let mut cleared = false;
                for _ in 0..2 * lines + 1 {
                    press(Keys::ClearLine, &mut went, status_before)?;
                    env.clock.sleep(SETTLE_KEY);
                    let (screen, status) = read()?;
                    let part = boot_text.is_some() && screen.begins(ours);
                    match screen.held(ours) {
                        None => return Err(stop("skip:input-unreadable", went)),
                        Some(Held::Draft) if !part => {
                            return Err(stop("skip:input-has-draft", went))
                        }
                        Some(Held::Empty) if at_prompt(status.as_deref()) => {
                            *left = None;
                            cleared = true;
                            break;
                        }
                        Some(Held::Nudges(_) | Held::Draft) if at_prompt(status.as_deref()) => {}
                        Some(_) => return Err(stop(CHANGED_MID_WAKE, went)),
                    }
                }
                if !cleared {
                    return Err(stop("skip:input-not-cleared", went));
                }
            }
            press(Keys::Literal(nudge), &mut went, status_before)?;
            env.clock.sleep(SETTLE);
            // the second step of the two: the text was sent, so the screen is read again and
            // the wake text must really be in the box, no dialog on it and the claude still
            // at its prompt, before any Enter (`ready`, pressed on in the loop below with
            // nothing between this reading and the key)
            let (screen, status) = read()?;
            match screen.held(nudge) {
                Some(Held::Draft) => return Err(stop("skip:input-has-draft", went)),
                Some(Held::Nudges(1))
                    if at_prompt(status.as_deref()) && !screen.dialog && !screen.working =>
                {
                    ready = Some((screen, status));
                }
                _ if !at_prompt(status.as_deref()) => return Err(stop(CHANGED_MID_WAKE, went)),
                _ => return Err(stop("skip:typed-not-seen", went)),
            }
        }
    }
    for _retry in 0..=ENTER_RETRIES {
        // the same reading before each Enter, retries included: the post-typing one where
        // this round typed (`ready`), a fresh one where it did not and before every retry.
        // It must hold exactly one copy of the nudge, no dialog on the screen and the claude
        // at its prompt; anything else -- a draft, a dialog, a status that is not known,
        // which counts as waiting -- presses nothing and leaves the text for the next round.
        let (screen, status) = match ready.take() {
            Some(found) => found,
            None => read()?,
        };
        if !went {
            status_before.clone_from(&status);
        }
        match screen.held(nudge) {
            Some(Held::Draft) => return Err(stop("skip:input-has-draft", went)),
            Some(Held::Nudges(1))
                if at_prompt(status.as_deref()) && !screen.dialog && !screen.working => {}
            _ => return Err(stop(CHANGED_MID_WAKE, went)),
        }
        // nothing avoidable between that check and the key: no second capture, no sleep, no
        // further status reading -- the tmux run goes now, on this reading alone. (What a
        // status change between the reading and tmux taking the key still leaves is not
        // avoidable from outside Claude Code, and the README says so plainly.)
        match env.tmux.send_keys(pane_id, Keys::Enter, guard) {
            Ok(Sent::Typed) => went = true,
            Ok(Sent::Refused) => return Err(stop("skip:guard", went)),
            Err(e) => {
                return Err(Stop {
                    action: format!("skip:send-failed ({e})"),
                    revert: false,
                })
            }
        }
        for _ in 0..CONFIRM_POLLS {
            env.clock.sleep(POLL);
            let (screen, status) = read()?;
            if screen.held(nudge) == Some(Held::Draft) {
                return Err(stop("skip:input-has-draft", went));
            }
            // a dialog (`waiting`) is not a nudge taken, whatever the box looks like
            if !(at_prompt(status.as_deref()) || status.as_deref() == Some(STATUS_BUSY)) {
                return Err(stop(CHANGED_MID_WAKE, went));
            }
            if screen.working || screen.input.as_ref().is_some_and(Vec::is_empty) {
                return Ok(WOKEN);
            }
        }
    }
    Ok(NOT_SUBMITTED)
}

/// The program `Llm4cc` runs where no test says otherwise.
pub const LLM4CC: &str = "llm4cc";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_typed_begins_with_the_wake_prefix_once() {
        // a row's own text gains it, one that already has it is not doubled, and the default
        // text carries it itself (cort's AFK hook reads it: board #8550, #8552)
        assert_eq!(prefixed("go on, please"), "[claudecat wake] go on, please");
        assert_eq!(
            prefixed("[claudecat wake] go on, please"),
            "[claudecat wake] go on, please"
        );
        assert!(DEFAULT_NUDGE.starts_with(WAKE_PREFIX));
        assert_eq!(prefixed(DEFAULT_NUDGE), DEFAULT_NUDGE);
        assert_eq!(prefixed(DEFAULT_NUDGE).matches("claudecat wake").count(), 1);
    }
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::fs;

    fn boxed(inside: &str) -> String {
        let rule = "\u{2500}".repeat(40);
        format!(
            "\u{273b} Worked for 4s \u{b7} done 3:54 PM\n\n{rule}\n{inside}\n{rule}\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n"
        )
    }

    /// A box with the footer of a working Claude just below its bottom rule.
    fn boxed_working(inside: &str) -> String {
        let rule = "\u{2500}".repeat(40);
        format!(
            "{rule}\n{inside}\n{rule}\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} esc to interrupt \u{b7} \u{2026}\n"
        )
    }

    fn input_of(screen: &str) -> Option<Vec<String>> {
        parse_screen(screen).input
    }

    #[test]
    fn every_wake_text_starts_with_the_fixed_prefix_and_is_not_doubled() {
        for base in ["go on, please", DEFAULT_NUDGE, "[claudecat wake] go on"] {
            let got = wake_text(base, &Supervisor::Present);
            assert!(got.starts_with(WAKE_PREFIX), "{got}");
            assert_eq!(got.matches("[claudecat wake]").count(), 1, "{got}");
        }
        assert_eq!(
            wake_text("go on, please", &Supervisor::Present),
            "[claudecat wake] go on, please"
        );
        assert_eq!(
            wake_text("[claudecat wake] go on", &Supervisor::Present),
            "[claudecat wake] go on"
        );
        assert!(DEFAULT_NUDGE.starts_with(WAKE_PREFIX));
    }

    #[test]
    fn the_wake_text_gains_the_afk_or_unknown_sentence_and_nothing_while_present() {
        let afk = Supervisor::Afk {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        let got = wake_text("go on", &afk);
        assert!(
            got.starts_with("[claudecat wake] go on （監督 AFK，自 "),
            "{got}"
        );
        assert!(
            got.ends_with("，自己決定，不行就放 cort question，不要停下來等）"),
            "{got}"
        );
        let unknown = Supervisor::Unknown {
            reason: "cort not found".to_owned(),
        };
        assert_eq!(
            wake_text("go on", &unknown),
            "[claudecat wake] go on （監督在不在：不知道）"
        );
        assert_eq!(
            wake_text("go on", &Supervisor::Present),
            "[claudecat wake] go on"
        );
    }

    #[test]
    fn the_wake_text_is_capped_at_500_by_shortening_the_sentence_never_the_rows_text() {
        let afk = Supervisor::Afk {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        // a row text that with the prefix fills the limit leaves no room: the sentence is
        // dropped whole and the row text stands complete
        let full = "x".repeat(NUDGE_MAX_CHARS - WAKE_PREFIX.chars().count());
        let got = wake_text(&full, &afk);
        assert_eq!(got, format!("{WAKE_PREFIX}{full}"));
        assert_eq!(got.chars().count(), NUDGE_MAX_CHARS);
        // a row text with room for the short form only: it gets `（監督 AFK）`, never a cut
        // sentence, and every character of the row text stays
        let roomy = "y".repeat(NUDGE_MAX_CHARS - WAKE_PREFIX.len() - 10);
        let got = wake_text(&roomy, &afk);
        assert_eq!(got, format!("{WAKE_PREFIX}{roomy} （監督 AFK）"));
        assert!(got.chars().count() <= NUDGE_MAX_CHARS, "{got}");
        // room for neither: nothing is appended
        let tight = "z".repeat(NUDGE_MAX_CHARS - WAKE_PREFIX.len() - 3);
        assert_eq!(wake_text(&tight, &afk), format!("{WAKE_PREFIX}{tight}"));
        // while present nothing is appended, so a long text stands as the prefix plus itself
        assert_eq!(
            wake_text(&roomy, &Supervisor::Present).chars().count(),
            NUDGE_MAX_CHARS - 10
        );
    }

    #[test]
    fn the_input_box_is_read_between_the_last_two_rules() {
        // the ticket's example: a line and a continuation line, indent and prompt not input
        assert_eq!(
            input_of(&boxed("\u{276f}\u{a0}some text\n  second line")),
            Some(vec!["some text".to_owned(), "second line".to_owned()])
        );
        // no `❯` line, one rule, no rule at all: no box, which is not an empty box
        assert_eq!(input_of(&boxed("  1. Yes")), None);
        assert_eq!(
            input_of("\u{2500}\u{2500}\u{2500}\n\u{276f}\u{a0}x\n"),
            None
        );
        assert_eq!(input_of(""), None);
        // an earlier box higher up the screen is not the one
        let two = format!(
            "{}{}",
            boxed("\u{276f}\u{a0}old"),
            boxed("\u{276f}\u{a0}new")
        );
        assert_eq!(input_of(&two), Some(vec!["new".to_owned()]));
        assert!(!parse_screen(&two).working);
        // `esc to interrupt` is read where the box is, and only in the footer below it
        assert!(parse_screen(&boxed_working("\u{276f}\u{a0}")).working);
    }

    #[test]
    fn the_grey_placeholder_and_the_cursor_are_not_input_but_default_coloured_text_is() {
        let empty = [
            "\u{276f}\u{a0}".to_owned(),
            // dim, its first character under the cursor
            "\u{276f}\u{a0}\u{1b}[7mT\u{1b}[0m\u{1b}[2mry \"fix lint errors\"\u{1b}[0m".to_owned(),
            "\u{276f}\u{a0}\u{1b}[2mTry something\u{1b}[22m".to_owned(),
            // a colour of its own: 256-colour, true colour, the 16 and the bright ones
            "\u{276f}\u{a0}\u{1b}[38;5;244mTry something\u{1b}[39m".to_owned(),
            "\u{276f}\u{a0}\u{1b}[38;2;136;136;136mTry something\u{1b}[0m".to_owned(),
            "\u{276f}\u{a0}\u{1b}[90mTry something\u{1b}[0m".to_owned(),
            "\u{1b}[35m\u{276f}\u{1b}[0m\u{a0}\u{1b}[2mTry something\u{1b}[0m".to_owned(),
        ];
        for inside in &empty {
            assert_eq!(input_of(&boxed(inside)), Some(vec![]), "{inside:?}");
        }
        // typed text, the cursor after it, the prompt coloured
        assert_eq!(
            input_of(&boxed(
                "\u{1b}[35m\u{276f}\u{1b}[0m\u{a0}hello \u{1b}[7m \u{1b}[0m"
            )),
            Some(vec!["hello".to_owned()])
        );
        // the 38;5 parameters are not read as colours on their own: 7 after them is inverse
        assert_eq!(
            input_of(&boxed("\u{276f}\u{a0}\u{1b}[38;5;7mx\u{1b}[0my")),
            Some(vec!["y".to_owned()])
        );
    }

    #[test]
    fn a_dialog_is_not_a_box_even_when_its_active_item_is_coloured() {
        let rule = "\u{2500}".repeat(40);
        let screens = [
            // a selection list between the rules, the active item coloured: its `❯` is not at
            // column 0 followed by a no-break space, and it is a numbered choice
            format!("{rule}\n\u{1b}[36m\u{276f} 1. Yes\u{1b}[0m\n  2. No\n{rule}\n"),
            format!(
                "{rule}\n \u{276f} No, exit\n{rule}\n  Enter to confirm \u{b7} Esc to cancel\n"
            ),
            // the prompt alone is not enough: a numbered choice inside the rules, a footer below
            format!("{rule}\n\u{276f}\u{a0}1. Yes\n  2. No\n{rule}\n"),
            format!("{rule}\n\u{276f}\u{a0}\n  2. No\n{rule}\n"),
            format!("{rule}\n\u{276f}\u{a0}\n{rule}\n  Enter to confirm\n"),
            format!("{rule}\n\u{276f}\u{a0}\n{rule}\n\n\n  Esc to cancel\n"),
        ];
        for screen in &screens {
            assert_eq!(input_of(screen), None, "{screen:?}");
        }
        // the same prompt with a plain space is no box; with a no-break space it is one, and so
        // is one with a footer more than three lines below
        assert_eq!(input_of(&format!("{rule}\n\u{276f} \n{rule}\n")), None);
        assert_eq!(
            input_of(&format!(
                "{rule}\n\u{276f}\u{a0}\n{rule}\n\n\n\nEnter to confirm\n"
            )),
            Some(vec![])
        );
        // an indented `❯` is not at column 0, whatever escapes come before it
        assert_eq!(
            input_of(&format!("{rule}\n\u{1b}[39m  \u{276f}\u{a0}x\n{rule}\n")),
            None
        );
    }

    #[test]
    fn escape_sequences_are_skipped_whole_and_a_cursor_is_not_input() {
        let read = |line: &str| input_of(&boxed(line));
        // the 48 series carry numbers that are no SGR codes: 7 in them is not the cursor
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[48;5;7mx\u{1b}[0my"),
            Some(vec!["xy".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[48;2;7;7;7mx\u{1b}[0my"),
            Some(vec!["xy".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[38;2;7;2;2mx\u{1b}[39my"),
            Some(vec!["y".to_owned()])
        );
        // a 48 one does not make the text after it grey
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}[48;5;244;2mx"),
            Some(vec![]),
            "the 2 after it is dim"
        );
        // an OSC, up to BEL or to `ESC \`, is not text; another escape is its final byte long
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}]0;a title\u{7}abc"),
            Some(vec!["abc".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}]8;;http://x\u{1b}\\abc\u{1b}]8;;\u{1b}\\"),
            Some(vec!["abc".to_owned()])
        );
        assert_eq!(
            read("\u{276f}\u{a0}\u{1b}(Babc\u{1b}[2Kd"),
            Some(vec!["abcd".to_owned()])
        );
        // the cursor after typed text is not input (and its space is no text), a cursor over a
        // character of the text is that character left out
        assert_eq!(
            read("\u{276f}\u{a0}abc\u{1b}[7m \u{1b}[0m"),
            Some(vec!["abc".to_owned()])
        );
        assert_eq!(read("\u{276f}\u{a0}\u{1b}[7m \u{1b}[0m"), Some(vec![]));
        assert_eq!(
            read("\u{276f}\u{a0}abc\u{1b}[7md\u{1b}[27m"),
            Some(vec!["abc".to_owned()])
        );
    }

    #[test]
    fn esc_to_interrupt_counts_in_the_footer_below_the_box_only() {
        let rule = "\u{2500}".repeat(40);
        let box_ = format!("{rule}\n\u{276f}\u{a0}\n{rule}\n");
        // up to three lines below the bottom rule
        for gap in 0..3 {
            let screen = format!("{box_}{}esc to interrupt\n", "\n".repeat(gap));
            assert!(parse_screen(&screen).working, "gap {gap}");
        }
        // four lines below the bottom rule: not
        let far = format!("{box_}{}esc to interrupt\n", "\n".repeat(3));
        assert!(!parse_screen(&far).working);
        // above the top rule is transcript text, at any distance
        for gap in 0..5 {
            let screen = format!("esc to interrupt\n{}{box_}", "\n".repeat(gap));
            assert!(!parse_screen(&screen).working, "gap {gap}");
        }
        let said = format!("said: esc to interrupt\n{}{box_}", "\n".repeat(4));
        assert!(!parse_screen(&said).working);
        // where no box can be found there is nothing to say it of
        assert!(!parse_screen("\u{273b} Working (esc to interrupt)\n").working);
    }

    /// A capture as Claude Code draws it (`capture-pane -p -e`): the top rule is labelled with
    /// the session's name in grey, its colour reset at the start of the next line, the prompt is
    /// `❯` and a no-break space; below the bottom rule the footer, which says `esc to interrupt`
    /// while Claude works.
    fn real_shape(prompt_line: &str, working: bool) -> String {
        let bar = "\u{2500}".repeat(30);
        let footer = if working {
            "  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} esc to interrupt \u{b7} \u{2026}"
        } else {
            "  \u{23f5}\u{23f5} auto mode on"
        };
        format!(
            "\u{273b} Worked for 4s\n\u{1b}[38;5;244m{bar} catgpu \u{2500}\u{2500}\n\u{1b}[39m{prompt_line}\n{bar}\n{footer}\n"
        )
    }

    #[test]
    fn a_labelled_top_rule_and_a_no_break_space_after_the_prompt_are_read() {
        let nudge = "continue the work in progress, please";
        // a dim suggestion is empty
        let dim = real_shape(
            "\u{276f}\u{a0}\u{1b}[2mTry \"fix lint errors\"\u{1b}[22m",
            false,
        );
        assert_eq!(input_of(&dim), Some(vec![]));
        // default-colour text is a draft
        let draft = real_shape("\u{276f}\u{a0}my own words", false);
        assert_eq!(input_of(&draft), Some(vec!["my own words".to_owned()]));
        assert_eq!(parse_screen(&draft).held(nudge), Some(Held::Draft));
        // the nudge, one copy
        let one = real_shape(&format!("\u{276f}\u{a0}{nudge}"), false);
        assert_eq!(parse_screen(&one).held(nudge), Some(Held::Nudges(1)));
        // working: the footer below the box says so
        let busy = real_shape("\u{276f}\u{a0}", true);
        assert!(parse_screen(&busy).working);
        assert_eq!(input_of(&busy), Some(vec![]));
        assert!(!parse_screen(&dim).working);
        // a `❯` line with a run of `─` at its start is not a rule; a short run is not either
        let fake = format!(
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} \u{276f}\u{a0}x\n\u{276f}\u{a0}y\n{}\n",
            "\u{2500}".repeat(9)
        );
        assert_eq!(input_of(&fake), None);
        let short = format!(
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} x\n\u{276f}\u{a0}y\n{}\n",
            "\u{2500}".repeat(9)
        );
        assert_eq!(input_of(&short), None);
    }

    #[test]
    fn a_box_holds_the_nudge_a_number_of_times_or_a_draft() {
        let nudge = "continue the work in progress, please";
        let held = |inside: &str| parse_screen(&boxed(inside)).held(nudge);
        assert_eq!(held("\u{276f}\u{a0}"), Some(Held::Empty));
        assert_eq!(
            held("\u{276f}\u{a0}  continue the work in progress, please "),
            Some(Held::Nudges(1))
        );
        assert_eq!(
            held("\u{276f}\u{a0}continue the work in progress, please\n  continue the work in progress, please"),
            Some(Held::Nudges(2))
        );
        // wrapped by the box's width: still one copy
        assert_eq!(
            held("\u{276f}\u{a0}continue the work in\n  progress, please"),
            Some(Held::Nudges(1))
        );
        assert_eq!(held("\u{276f}\u{a0}continue"), Some(Held::Draft));
        assert_eq!(held("\u{276f}\u{a0}hello"), Some(Held::Draft));
        assert_eq!(
            held("\u{276f}\u{a0}continue the work in progress, please and more"),
            Some(Held::Draft)
        );
        assert_eq!(parse_screen("nothing").held(nudge), None);
        // a row whose nudge is nothing holds no copies of it
        assert_eq!(
            parse_screen(&boxed("\u{276f}\u{a0}hello")).held(""),
            Some(Held::Draft)
        );
    }

    #[test]
    fn the_config_is_three_wakes_fifteen_minutes_apart_and_ten_minutes_of_dialog() {
        let none = |_: &str| None;
        let said = RefCell::new(Vec::new());
        let config = WakeConfig::from_env(&none, &|l| said.borrow_mut().push(l.to_owned()));
        assert_eq!(config, WakeConfig::default());
        assert_eq!(
            (
                config.max_wakes,
                config.retry_secs,
                config.dialog_secs,
                config.stuck_secs,
                config.boot_wake_max_age_secs
            ),
            (3, 15 * 60, 10 * 60, 10 * 60, 60 * 60)
        );
        assert!(said.borrow().is_empty());
        let env: BTreeMap<&str, &str> = BTreeMap::from([
            (WAKE_MAX_ENV, "5"),
            (WAKE_RETRY_MIN_ENV, "20"),
            (DIALOG_STUCK_MIN_ENV, "3"),
            ("CLAUDECAT_STUCK_COMPACT_MIN", "7"),
        ]);
        let get = |k: &str| env.get(k).map(|v| (*v).to_owned());
        let config = WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
        assert_eq!(
            (
                config.max_wakes,
                config.retry_secs,
                config.dialog_secs,
                config.stuck_secs,
                config.boot_wake_max_age_secs
            ),
            (5, 20 * 60, 3 * 60, 7 * 60, 60 * 60)
        );
        assert!(said.borrow().is_empty());
    }

    #[test]
    fn a_value_that_is_not_a_positive_whole_number_is_ignored_with_one_line() {
        for bad in ["0", "-1", "abc", "", "1.5", "3 "] {
            let said = RefCell::new(Vec::new());
            let get = |k: &str| (k == WAKE_MAX_ENV).then(|| bad.to_owned());
            let config = WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
            assert_eq!(config.max_wakes, 3, "{bad:?}");
            let said = said.into_inner();
            assert_eq!(said.len(), 1, "{bad:?}: {said:?}");
            assert!(
                said[0].contains(WAKE_MAX_ENV) && said[0].contains("using 3"),
                "{said:?}"
            );
        }
        // a control character in the value does not reach the terminal
        let said = RefCell::new(Vec::new());
        let get = |k: &str| (k == DIALOG_STUCK_MIN_ENV).then(|| "\u{1b}[2J".to_owned());
        WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
        assert!(!said.borrow()[0].contains('\u{1b}'));
    }

    #[test]
    fn the_wake_state_is_labelled_dialog_then_cannot_wake_then_woken() {
        let mut w = WakeState::default();
        assert_eq!((w.is_empty(), w.label()), (true, None));
        w.episode = Some(Episode {
            key: "k".into(),
            health: "api-error".into(),
            wakes: 0,
            last_wake_at: None,
            gave_up: false,
            notified_at: None,
            claude: None,
            last: None,
            nudge: None,
        });
        assert_eq!(
            w.label(),
            None,
            "an episode nobody was woken for says nothing"
        );
        w.episode.as_mut().unwrap().wakes = 1;
        assert_eq!(w.label(), Some(WOKEN));
        // the last wake was typed and not taken
        w.episode.as_mut().unwrap().last = Some(NOT_SUBMITTED.to_owned());
        assert_eq!(w.label(), Some(NOT_SUBMITTED));
        w.episode.as_mut().unwrap().last = Some(WOKEN.to_owned());
        assert_eq!(w.label(), Some(WOKEN));
        w.episode.as_mut().unwrap().gave_up = true;
        assert_eq!(w.label(), Some(CANNOT_WAKE));
        w.dialog = Some(Dialog {
            since: 1,
            claude: None,
            stuck: false,
            notified_at: None,
            asks: false,
        });
        assert_eq!(
            w.label(),
            Some(CANNOT_WAKE),
            "a dialog not yet stuck says nothing"
        );
        w.dialog.as_mut().unwrap().stuck = true;
        assert_eq!(w.label(), Some(DIALOG_STUCK));
    }

    fn board(dir: &std::path::Path, script: &str) -> Llm4cc {
        let program = dir.join("llm4cc");
        crate::fleet_tmux::write_program(&program, script);
        Llm4cc {
            program,
            search: vec![],
        }
    }

    #[test]
    fn llm4cc_is_run_with_the_board_post_arguments_and_nothing_else() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("argv");
        let program = crate::fleet_tmux::write_program_to(&record);
        let llm4cc = Llm4cc {
            program,
            search: vec![],
        };
        llm4cc
            .post(
                "claude-code",
                "NUC,mgpu",
                "claudecat@gpu",
                "gpu/bsr: api-error not woken after 3 tries",
            )
            .unwrap();
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "board\npost\nclaude-code\n--to\nNUC,mgpu\n--author\nclaudecat@gpu\n--body\ngpu/bsr: api-error not woken after 3 tries\n---\n"
        );
    }

    #[test]
    fn llm4cc_failing_or_missing_is_an_error_not_a_panic() {
        let t = tempfile::tempdir().unwrap();
        let failing = board(t.path(), "#!/bin/sh\nexit 3\n");
        assert_eq!(
            failing.post("b", "t", "a", "x"),
            Err("llm4cc exited 3".to_owned())
        );
        let missing = Llm4cc {
            program: t.path().join("nothing-here"),
            search: vec![],
        };
        let e = missing.post("b", "t", "a", "x").unwrap_err();
        assert!(e.starts_with("llm4cc cannot be run:"), "{e}");
        // the search path is put in front of the PATH: a program named by its bare name is found
        // there
        let found = board(t.path(), "#!/bin/sh\nexit 0\n");
        let by_name = Llm4cc {
            program: PathBuf::from("llm4cc"),
            search: vec![t.path().to_owned()],
        };
        assert_eq!(by_name.post("b", "t", "a", "x"), Ok(()));
        let _ = found;
    }

    #[test]
    fn llm4cc_is_read_with_since_or_last_1_and_its_json_is_the_messages() {
        use crate::fleet_tmux::write_program;
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("argv");
        let program = crate::fleet_tmux::write_program_to(&record);
        // the reply shape as llm4cc gives it (`--json`): the messages with their ids
        let reply = t.path().join("reply");
        fs::write(
            &reply,
            "{\"board\":\"claude-code\",\"messages\":[{\"author\":\"claude-code@nuc11i5\",\
             \"body\":\"To: catgpu\\nRe #8165\",\"created_at\":1796837626952,\"id\":8166}],\
             \"oldest_id\":8166,\"truncated\":false}\n",
        )
        .unwrap();
        write_program(
            &program,
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {record}; done\n\
                 printf -- '---\\n' >> {record}\ncat {reply}\n",
                record = crate::fleet_sessions::quote(&record.to_string_lossy()),
                reply = crate::fleet_sessions::quote(&reply.to_string_lossy()),
            ),
        );
        let llm4cc = Llm4cc {
            program,
            search: vec![],
        };
        assert_eq!(
            llm4cc.read("claude-code", Some(8160)).unwrap(),
            vec![(
                8166,
                "claude-code@nuc11i5".to_owned(),
                "To: catgpu\nRe #8165".to_owned()
            )]
        );
        // every read carries `--reader claudecat-ensure`: an explicit reader of its own
        // that nobody uses is what keeps the read from marking the board read for the
        // machine's default name (ensure's environment, else `~/.secrets` — removing the
        // variable alone would not)
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "board\nread\nclaude-code\n--since\n8160\n--reader\nclaudecat-ensure\n--json\n---\n"
        );
        // the first read asks for the newest message alone, under the same reader
        fs::remove_file(&record).unwrap();
        llm4cc.read("claude-code", None).unwrap();
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "board\nread\nclaude-code\n--last\n1\n--reader\nclaudecat-ensure\n--json\n---\n"
        );
        // `truncated` says newer messages may exist beyond the ones given: the messages are all
        // there is to read, the rest is for the next `--since`
        let truncated = board(
            t.path(),
            "#!/bin/sh\nprintf '{\"messages\":[{\"id\":3,\"author\":\"a\",\"body\":\"x\"}],\"truncated\":true}'\n",
        );
        assert_eq!(
            truncated.read("b", Some(1)),
            Ok(vec![(3, "a".to_owned(), "x".to_owned())])
        );
        // an empty board is no message, not an error
        let empty = board(
            t.path(),
            "#!/bin/sh\nprintf '{\"board\":\"b\",\"messages\":[],\"oldest_id\":null}'\n",
        );
        assert_eq!(empty.read("b", None), Ok(Vec::new()));
    }

    #[test]
    fn llm4cc_read_failing_bad_json_or_a_wrong_shape_is_an_error_without_the_text() {
        let t = tempfile::tempdir().unwrap();
        let failing = board(t.path(), "#!/bin/sh\nexit 4\n");
        assert_eq!(
            failing.read("b", Some(1)),
            Err("llm4cc exited 4".to_owned())
        );
        let missing = Llm4cc {
            program: t.path().join("nothing-here"),
            search: vec![],
        };
        let e = missing.read("b", None).unwrap_err();
        assert!(e.starts_with("llm4cc cannot be run:"), "{e}");
        // not JSON, JSON without the messages, a message without its id: each a short reason
        // that carries none of what the reply said
        let not_json = board(
            t.path(),
            "#!/bin/sh\nprintf 'To: catgpu is asked something'\n",
        );
        assert_eq!(
            not_json.read("b", Some(1)),
            Err("llm4cc did not answer JSON".to_owned())
        );
        let no_messages = board(t.path(), "#!/bin/sh\nprintf '{\"board\":\"b\"}'\n");
        assert_eq!(
            no_messages.read("b", Some(1)).unwrap_err(),
            "llm4cc did not answer its messages"
        );
        let no_id = board(
            t.path(),
            "#!/bin/sh\nprintf '{\"messages\":[{\"author\":\"a\",\"body\":\"To: catgpu\"}]}'\n",
        );
        assert_eq!(
            no_id.read("b", Some(1)).unwrap_err(),
            "llm4cc did not answer its messages"
        );
    }

    #[test]
    fn llm4cc_receipt_is_asked_with_pending_and_only_the_receipt_is_kept_of_it() {
        use crate::fleet_tmux::write_program;
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("argv");
        let program = crate::fleet_tmux::write_program_to(&record);
        // the pending reply as llm4cc gives it: messages the reader has not read, and the
        // receipt — how far it has read. Only the receipt is kept; the pending messages are
        // not read at all here (whether the reader is behind is told by a `read` from the
        // receipt), so nothing of them reaches anywhere.
        let reply = t.path().join("reply");
        fs::write(
            &reply,
            "{\"boards\":[{\"board\":\"claude-code\",\"pending\":[{\"id\":8871,\
             \"author\":\"a@b\",\"body\":\"SECRET-PENDING-BODY\"}],\"receipt\":8870}],\
             \"name\":\"bsr\"}\n",
        )
        .unwrap();
        write_program(
            &program,
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {record}; done\n\
                 printf -- '---\\n' >> {record}\ncat {reply}\n",
                record = crate::fleet_sessions::quote(&record.to_string_lossy()),
                reply = crate::fleet_sessions::quote(&reply.to_string_lossy()),
            ),
        );
        let llm4cc = Llm4cc {
            program,
            search: vec![],
        };
        assert_eq!(
            llm4cc.pending("claude-code", "bsr"),
            Ok(Some(8870)),
            "only the receipt of the board asked for; its pending messages are not kept"
        );
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            "board\npending\nclaude-code\n--to\nbsr\n--json\n---\n"
        );
        // a `null` receipt is none told, not an error
        let none = board(
            t.path(),
            "#!/bin/sh\nprintf '{\"boards\":[{\"board\":\"b\",\"pending\":[],\"receipt\":null}],\"name\":\"x\"}'\n",
        );
        assert_eq!(none.pending("b", "x"), Ok(None));
        // no pending list at all is fine too: nothing of it is read
        let bare = board(
            t.path(),
            "#!/bin/sh\nprintf '{\"boards\":[{\"board\":\"b\",\"receipt\":9}]}'\n",
        );
        assert_eq!(bare.pending("b", "x"), Ok(Some(9)));
        // failing, not JSON, another board's reply, a missing or a wrong receipt: each the
        // short reason, never a piece of the reply — a secret in its pending list included
        let failing = board(t.path(), "#!/bin/sh\nexit 4\n");
        assert_eq!(failing.pending("b", "x"), Err("llm4cc exited 4".to_owned()));
        for script in [
            "#!/bin/sh\nprintf 'not json'\n",
            "#!/bin/sh\nprintf '{\"boards\":[{\"board\":\"other\",\"pending\":[],\"receipt\":9}]}'\n",
            "#!/bin/sh\nprintf '{\"boards\":[{\"board\":\"b\",\"pending\":[]}]}'\n",
            "#!/bin/sh\nprintf '{\"boards\":[{\"board\":\"b\",\"pending\":[{\"id\":1,\"author\":\"SECRET\"}],\"receipt\":\"9\"}]}'\n",
            "#!/bin/sh\nprintf '{\"name\":\"x\"}'\n",
        ] {
            let bad = board(t.path(), script);
            let why = bad.pending("b", "x").unwrap_err();
            assert!(
                why == "llm4cc did not answer JSON" || why == "llm4cc did not answer its receipt",
                "{script}: {why}"
            );
            assert!(!why.contains("SECRET"), "{why}");
        }
    }

    #[test]
    fn the_board_nudge_with_its_receipt_command_at_the_longest_names_and_ids_is_past_nudge_max() {
        // the longest board, `to` and reader the rules allow (64 each, the names list
        // reader+to) and the widest ids (20 digits): the text with the command that moves
        // the receipt — `--since` the receipt, not `first - 1`, `--reader` and `--to` the
        // row's names — is past `NUDGE_MAX_CHARS`, which is why `board_round` holds a text
        // past the limit out of receipt mode (tested there) instead of typing it. At the
        // same longest names with ids of the width a board actually reaches it fits, with
        // the appended sentence shortened or dropped whole as usual; without a receipt it
        // is the plain text.
        let board = "b".repeat(64);
        let to = "t".repeat(64);
        let reader = "r".repeat(64);
        let names = format!("{reader},{to}");
        let first = u64::MAX;
        let receipt = u64::MAX - 1;
        let afk = Supervisor::Afk {
            since: "2026-01-01T00:00:00Z".to_owned(),
            until: None,
            note: None,
            maybe_back_at: None,
        };
        for supervisor in [
            &Supervisor::Present,
            &afk,
            &Supervisor::Unknown {
                reason: "cort not found".to_owned(),
            },
        ] {
            let got = board_nudge_text(
                &board,
                &to,
                first,
                Some((receipt, &reader, &names)),
                supervisor,
            );
            assert!(
                got.contains(&format!(
                    "（aib read {board} --since {receipt} --reader {reader} --to {names}；\
                     有下一頁的提示就帶同樣的 --reader、--to 接著讀完）"
                )),
                "{got}"
            );
            assert!(
                got.chars().count() > NUDGE_MAX_CHARS,
                "{} chars: {got}",
                got.chars().count()
            );
            let plain = board_nudge_text(&board, &to, first, None, supervisor);
            assert!(!plain.contains("aib read"), "{plain}");
            assert!(plain.chars().count() <= NUDGE_MAX_CHARS, "{plain}");
            // the same longest names at ids of a real width fit under the limit, every
            // supervisor state (the sentence gives way whole where it would not fit);
            // seven digits: the command now also says to carry `--reader`/`--to` on, and
            // at nine digits even the bare text stands past the limit at these names
            let fits = board_nudge_text(
                &board,
                &to,
                1_234_567,
                Some((1_234_566, &reader, &names)),
                supervisor,
            );
            assert!(
                fits.chars().count() <= NUDGE_MAX_CHARS,
                "{} chars: {fits}",
                fits.chars().count()
            );
        }
        // and at ordinary names the receipt text is exactly today's plus the command,
        // prefix and sentence in their places
        assert_eq!(
            board_nudge_text(
                "claude-code",
                "catgpu",
                101,
                Some((100, "bsr", "bsr,catgpu")),
                &Supervisor::Present
            ),
            "[claudecat wake] 看 claude-code 板 #101 起給 catgpu 的新訊息\
             （aib read claude-code --since 100 --reader bsr --to bsr,catgpu；\
             有下一頁的提示就帶同樣的 --reader、--to 接著讀完）"
        );
        assert_eq!(
            board_nudge_text("claude-code", "catgpu", 101, None, &Supervisor::Present),
            "[claudecat wake] 看 claude-code 板 #101 起給 catgpu 的新訊息"
        );
    }

    #[test]
    fn every_llm4cc_command_runs_without_the_aib_names_of_ensures_environment() {
        // a person or a claude running `fleet ensure` by hand has these set: every llm4cc
        // command ensure runs — post, read and pending alike — goes without them (a
        // further guard, not the one a `read` relies on: that carries `--reader
        // claudecat-ensure` itself, argv-tested with `read` above, since llm4cc falls back
        // to `~/.secrets` for a reader). Read off the
        // command itself (`get_envs` says `None` for a removed variable): this test binary
        // is threaded and other tests run children meanwhile, so it must never `set_var`
        // them into the shared environment to see it
        let llm4cc = Llm4cc {
            program: PathBuf::from("llm4cc"),
            search: vec![],
        };
        for args in [
            vec![
                "board", "post", "b", "--to", "t", "--author", "a", "--body", "x",
            ],
            vec!["board", "read", "b", "--since", "1", "--json"],
            vec!["board", "pending", "b", "--to", "bsr", "--json"],
        ] {
            let command = llm4cc.command(&args);
            for key in ["AIB_NAME", "AIB_SELF", "AIB_AUTHOR"] {
                assert!(
                    command
                        .get_envs()
                        .any(|(name, value)| name == key && value.is_none()),
                    "{args:?} does not remove {key}: {:?}",
                    command.get_envs().collect::<Vec<_>>()
                );
            }
        }
        // and no other variable is removed: the removals are exactly those three
        let command = llm4cc.command(&["board", "read", "b", "--json"]);
        let mut removed: Vec<String> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        removed.sort();
        assert_eq!(removed, ["AIB_AUTHOR", "AIB_NAME", "AIB_SELF"]);
    }

    #[test]
    fn a_message_is_for_the_row_by_its_to_header_and_never_our_own_post() {
        let m = |author: &str, body: &str| (8166, author.to_owned(), body.to_owned());
        let yes = |body: &str, to: &str| is_for_row(&m("a@b", body), to);
        // the row's to as written, a comma list of its own
        for to in ["catgpu", "catgpu,NUC", " catgpu "] {
            assert!(
                is_for_row(&m("claude-code@nuc11i5", "To: catgpu\nRe #8165"), to),
                "{to}"
            );
        }
        // several names on the line, either side of the comma: one match is enough, trimmed
        assert!(yes("To: NUC, catgpu\nx", "catgpu"));
        assert!(yes("To: catgpu ,NUC", "NUC,catgpu"));
        assert!(!yes("To: catgpu2", "catgpu"));
        assert!(!yes("To: acatgpu", "catgpu"));
        // names are compared ASCII case-insensitively, and `To:` itself too
        assert!(yes("To: Catgpu", "catgpu"));
        assert!(yes("to: CATGPU", "catgpu"));
        assert!(yes("TO:catgpu", "catgpu"));
        // the header is the second line behind a `Re #<digits>` line, and nowhere else
        assert!(yes("Re #8165\nTo: catgpu", "catgpu"));
        assert!(yes("  Re #8165  \nTo: catgpu", "catgpu"));
        assert!(!yes("Re #1\nRe #2\nTo: catgpu", "catgpu"));
        assert!(!yes("Re #x\nTo: catgpu", "catgpu"));
        assert!(!yes("Re #\nTo: catgpu", "catgpu"));
        assert!(!yes("Hello\nTo: catgpu", "catgpu"));
        assert!(!yes("\nTo: catgpu", "catgpu"));
        assert!(!yes("Re #8165", "catgpu"));
        // a BOM at the start of line 1 is skipped, CRLF line ends are line ends
        assert!(yes("\u{feff}To: catgpu\nx", "catgpu"));
        assert!(yes("\u{feff}Re #5\r\nTo: catgpu\r\nx", "catgpu"));
        assert!(yes("To: catgpu\r\nx", "catgpu"));
        assert!(yes("Re #5\r\nTo: catgpu\r\n", "catgpu"));
        // `all` and `*` are broadcasts: for every row
        assert!(yes("To: all", "catgpu"));
        assert!(yes("To: ALL\nx", "catgpu"));
        assert!(yes("To: *", "catgpu"));
        assert!(yes("Re #9\nTo: NUC, *", "catgpu"));
        // empty names are left out, on either side: `x,` is `x` and no more
        assert!(!yes("To: x,", "catgpu"));
        assert!(!yes("To: ,", "catgpu"));
        assert!(!yes("To:", "catgpu"));
        assert!(yes("To: ,catgpu,,", "catgpu"));
        assert!(yes("To: catgpu", "x,,catgpu,"));
        assert!(!yes("To: ", ",,"));
        // claudecat's own posts are never for the row, whatever their To: line
        assert!(!is_for_row(
            &m("claudecat@gpu", "To: catgpu\napi-error not woken"),
            "catgpu"
        ));
        assert!(!is_for_row(&m("claudecat@gpu", "To: all"), "catgpu"));
        // no header, no message for anyone
        assert!(!yes("XTo: catgpu", "catgpu"));
        assert!(!yes("", "catgpu"));
    }

    #[test]
    fn a_reply_larger_than_the_pipe_is_read_while_llm4cc_runs() {
        // 2 MB in one message, valid JSON: past the pipe's buffer (64 KB) llm4cc blocks on its
        // write until someone reads, so a read taken only after it exits never sees it end
        let t = tempfile::tempdir().unwrap();
        let big = board(
            t.path(),
            "#!/bin/sh\nprintf '{\"messages\":[{\"id\":7,\"author\":\"a\",\"body\":\"'\n\
             head -c 2000000 /dev/zero | tr '\\0' x\nprintf '\"}]}'\n",
        );
        let started = Instant::now();
        let messages = big.read("b", Some(1)).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(messages.len(), 1);
        assert_eq!((messages[0].0, messages[0].2.len()), (7, 2_000_000));
    }

    #[test]
    fn only_a_line_the_claude_itself_said_is_movement() {
        let said = |line: &str| assistant_line(line.as_bytes());
        assert!(said(
            r#"{"type":"assistant","message":{"model":"claude-x"}}"#
        ));
        assert!(said(r#"{"type":"assistant"}"#));
        for not in [
            r#"{"type":"assistant","message":{"model":"<synthetic>"}}"#,
            r#"{"type":"assistant","isApiErrorMessage":true}"#,
            r#"{"type":"assistant","isSidechain":true}"#,
            r#"{"type":"user"}"#,
            "not json",
        ] {
            assert!(!said(not), "{not}");
        }
    }

    #[test]
    fn quota_until_names_the_local_clock_and_the_date_where_it_is_not_today() {
        let now = crate::gate::unix_now();
        let clock = |at: u64| crate::fleet_report::local_time(at)[11..16].to_owned();
        let today = crate::fleet_report::local_time(now)
            .get(..10)
            .unwrap()
            .to_owned();
        let at = now + 1800;
        let want = if crate::fleet_report::local_time(at).get(..10) == Some(today.as_str()) {
            format!("skip:quota-until-{}", clock(at))
        } else {
            format!(
                "skip:quota-until-{} {}",
                crate::fleet_report::local_time(at)[..10].to_owned(),
                clock(at)
            )
        };
        assert_eq!(quota_until(now, at), want);
        // a day on carries its date, whatever the clock does
        let far = now + 25 * 3600;
        assert_eq!(
            quota_until(now, far),
            format!(
                "skip:quota-until-{} {}",
                crate::fleet_report::local_time(far)[..10].to_owned(),
                clock(far)
            )
        );
    }

    #[test]
    fn an_api_error_line_is_told_apart_with_only_its_error_and_a_usable_reset() {
        let now = crate::gate::unix_now();
        let refusal = |line: &str| api_refusal_line(line.as_bytes(), now);
        let at = now + 1800;
        // a reset is believed up to eight days ahead, and not a second further
        let far = now + 8 * 24 * 3600;
        for (resets_at, believed) in [(far, Some(far)), (far + 1, None)] {
            let line = json!({"type": "assistant", "isApiErrorMessage": true,
                              "error": "rate_limit", "quotaLimits": {"resetsAt": resets_at}});
            assert_eq!(
                refusal(&line.to_string()).expect("a refusal").resets_at,
                believed
            );
        }
        // the real quota shape, message text and all: only the error and the reset are kept
        let quota = format!(
            r#"{{"type":"assistant","isSidechain":false,"isApiErrorMessage":true,"error":"rate_limit","message":{{"model":"<synthetic>","content":"SECRET-MESSAGE-TEXT"}},"quotaLimits":{{"status":"rejected","resetsAt":{at},"rateLimitType":"five_hour"}}}}"#
        );
        let got = refusal(&quota);
        assert_eq!(
            got,
            Some(ApiRefusal {
                error: "rate_limit".to_owned(),
                resets_at: Some(at),
            })
        );
        assert!(
            !format!("{got:?}").contains("SECRET"),
            "no message text is kept: {got:?}"
        );
        // another refusal, no quota at all
        assert_eq!(
            refusal(
                r#"{"type":"assistant","isApiErrorMessage":true,"error":"authentication_failed"}"#
            ),
            Some(ApiRefusal {
                error: "authentication_failed".to_owned(),
                resets_at: None,
            })
        );
        // no quota limits, a reset of the wrong shape or outside a sane range, or a reset
        // on an error that is not rate_limit: no usable reset time
        for line in [
            r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit"}"#.to_owned(),
            format!(
                r#"{{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","quotaLimits":{{"resetsAt":"{at}"}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","quotaLimits":{{"resetsAt":{at}.5}}}}"#
            ),
            r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","quotaLimits":{"resetsAt":-1}}"#.to_owned(),
            r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","quotaLimits":{"resetsAt":0}}"#.to_owned(),
            json!({"type": "assistant", "isApiErrorMessage": true, "error": "rate_limit",
                   "quotaLimits": {"resetsAt": now + crate::fleet_actual::QUOTA_RESET_MAX_AHEAD_SECS + 1}})
            .to_string(),
            format!(
                r#"{{"type":"assistant","isApiErrorMessage":true,"error":"authentication_failed","quotaLimits":{{"resetsAt":{at}}}}}"#
            ),
        ] {
            let got = refusal(&line).expect("a refusal");
            assert_eq!(got.resets_at, None, "{line}");
        }
        // an error that is no plain word is `API 錯誤`, and a real or a sidechain line is
        // no refusal at all
        for line in [
            r#"{"type":"assistant","isApiErrorMessage":true,"error":"Rate Limit!"}"#,
            r#"{"type":"assistant","isApiErrorMessage":true,"error":""}"#,
            r#"{"type":"assistant","isApiErrorMessage":true}"#,
        ] {
            assert_eq!(
                refusal(line).map(|r| r.error),
                Some("API 錯誤".to_owned()),
                "{line}"
            );
        }
        let long = format!("\"{}\"", "a".repeat(41));
        assert_eq!(
            refusal(&format!(
                r#"{{"type":"assistant","isApiErrorMessage":true,"error":{long}}}"#
            ))
            .map(|r| r.error),
            Some("API 錯誤".to_owned())
        );
        for not in [
            r#"{"type":"assistant","error":"rate_limit"}"#,
            r#"{"type":"assistant","isApiErrorMessage":true,"isSidechain":true,"error":"rate_limit"}"#,
            r#"{"type":"user","isApiErrorMessage":true,"error":"rate_limit"}"#,
            r#"{"type":"assistant","message":{"model":"claude-x"}}"#,
            "not json",
        ] {
            assert_eq!(refusal(not), None, "{not}");
        }
        // and the report words: the reset's clock (today) or date and clock, the unknown
        // reset, and the other error naming itself
        let now = crate::gate::unix_now();
        let clock = crate::fleet_afk::local_hhmm(&rfc3339_utc(now + 1800));
        assert_eq!(
            refused_words(
                now,
                &ApiRefusal {
                    error: "rate_limit".to_owned(),
                    resets_at: Some(now + 1800),
                }
            ),
            // within the day, unless the half hour crosses local midnight: then the date
            // belongs there, and the same words say so
            if crate::fleet_report::local_time(now).get(..10)
                == crate::fleet_report::local_time(now + 1800).get(..10)
            {
                format!("叫醒了，但額度用完，{clock} 重置")
            } else {
                format!(
                    "叫醒了，但額度用完，{} {clock} 重置",
                    crate::fleet_report::local_time(now + 1800)
                        .get(..10)
                        .unwrap_or("-")
                )
            }
        );
        // either way the reset's time stands in the words, and a far-off day carries its date
        assert!(refused_words(
            now,
            &ApiRefusal {
                error: "rate_limit".to_owned(),
                resets_at: Some(now + 25 * 3600),
            }
        )
        .contains(&crate::fleet_report::local_time(now + 25 * 3600)[..16]));
        assert_eq!(
            refused_words(
                now,
                &ApiRefusal {
                    error: "rate_limit".to_owned(),
                    resets_at: None,
                }
            ),
            "叫醒了，但額度用完，重置時間不明"
        );
        assert_eq!(
            refused_words(
                now,
                &ApiRefusal {
                    error: "authentication_failed".to_owned(),
                    resets_at: None,
                }
            ),
            "叫醒了，但 claude 回 API 錯誤（authentication_failed）"
        );
    }

    #[test]
    fn a_transcript_poll_tells_a_real_line_from_an_api_error_line() {
        use std::io::Write;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s1.jsonl");
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        let mut tr = transcript_at(&path);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let at = crate::gate::unix_now() + 1800;
        file.write_all(
            format!(
                "{{\"type\":\"assistant\",\"isApiErrorMessage\":true,\"error\":\"rate_limit\",\"quotaLimits\":{{\"resetsAt\":{at}}}}}\n"
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            tr.poll(crate::gate::unix_now()),
            Some(TranscriptPoll {
                real: false,
                refusal: Some(ApiRefusal {
                    error: "rate_limit".to_owned(),
                    resets_at: Some(at),
                }),
                more: false,
            })
        );
        assert_eq!(tr.answered(), Some(false));
        // a real line after the error: the retry, read as movement
        file.write_all(b"{\"type\":\"assistant\",\"uuid\":\"w\"}\n")
            .unwrap();
        assert_eq!(
            tr.poll(crate::gate::unix_now()),
            Some(TranscriptPoll {
                real: true,
                refusal: None,
                more: false,
            })
        );
    }

    /// A transcript at the end of `path`, as `Transcript::end_of` leaves one there.
    fn transcript_at(path: &std::path::Path) -> Transcript {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path).unwrap();
        let tail = (meta.len() > 0)
            .then(|| end_hash(&mut fs::File::open(path).unwrap(), meta.len()).unwrap());
        Transcript {
            path: path.to_owned(),
            offset: meta.len(),
            id: Some((meta.dev(), meta.ino())),
            tail,
            pending: Vec::new(),
            skipping: false,
        }
    }

    #[test]
    fn a_transcript_line_arriving_in_two_parts_is_judged_only_when_complete() {
        use std::io::Write;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s1.jsonl");
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        let mut tr = transcript_at(&path);
        // an assistant line whose newline has not arrived yet -- first half of it, then the
        // whole line with no newline: neither is judged until the newline comes
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"type\":\"assistan").unwrap();
        assert_eq!(tr.answered(), Some(false));
        file.write_all(b"t\",\"uuid\":\"x\"}").unwrap();
        assert_eq!(tr.answered(), Some(false));
        file.write_all(b"\n").unwrap();
        assert_eq!(tr.answered(), Some(true));
    }

    #[test]
    fn a_transcript_line_over_the_cap_is_skipped_not_held() {
        use std::io::Write;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s1.jsonl");
        fs::write(&path, "").unwrap();
        let mut tr = transcript_at(&path);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        // an assistant line past the cap: skipped, though it is one, and nothing of it held
        file.write_all(b"{\"type\":\"assistant\",\"pad\":\"")
            .unwrap();
        file.write_all("x".repeat(TRANSCRIPT_LINE_MAX).as_bytes())
            .unwrap();
        file.write_all(b"\"}\n").unwrap();
        assert_eq!(tr.answered(), Some(false));
        assert!(
            tr.pending.is_empty() && !tr.skipping,
            "nothing of the line is held"
        );
        // and the reading goes on past it
        file.write_all(b"{\"type\":\"assistant\",\"uuid\":\"y\"}\n")
            .unwrap();
        assert_eq!(tr.answered(), Some(true));
    }

    #[test]
    fn a_replaced_transcript_longer_than_the_offset_cannot_be_told() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s1.jsonl");
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        let mut tr = transcript_at(&path);
        // another file at the path, already longer than the offset, with an assistant line in
        // it: not movement -- it is not the file the offset is in
        let other = t.path().join("other.jsonl");
        fs::write(
            &other,
            "{\"type\":\"assistant\",\"uuid\":\"z\"}\n{\"type\":\"user\",\"pad\":\"padding\"}\n",
        )
        .unwrap();
        fs::rename(&other, &path).unwrap();
        assert_eq!(tr.answered(), None);
        // and one shorter than the offset is cannot be told as well
        fs::write(&path, "{\"type\":\"assistant\"}\n").unwrap();
        assert_eq!(tr.answered(), None);
    }

    #[test]
    fn the_boot_wake_age_limit_is_sixty_minutes_unless_the_setting_says_a_positive_number() {
        // unset: the default, silently
        let said = RefCell::new(Vec::new());
        let config = WakeConfig::from_env(&|_| None, &|l| said.borrow_mut().push(l.to_owned()));
        assert_eq!(config.boot_wake_max_age_secs, 60 * 60);
        assert!(said.borrow().is_empty());
        // set to a positive whole number of minutes: that many minutes
        let get = |k: &str| (k == BOOT_WAKE_MAX_AGE_MIN_ENV).then(|| "30".to_owned());
        let config = WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
        assert_eq!(config.boot_wake_max_age_secs, 30 * 60);
        assert!(said.borrow().is_empty(), "{:?}", said.borrow());
        // anything else: one line, and the default
        for bad in ["0", "-1", "abc", "1.5", ""] {
            let said = RefCell::new(Vec::new());
            let get = |k: &str| (k == BOOT_WAKE_MAX_AGE_MIN_ENV).then(|| bad.to_owned());
            let config = WakeConfig::from_env(&get, &|l| said.borrow_mut().push(l.to_owned()));
            assert_eq!(config.boot_wake_max_age_secs, 60 * 60, "{bad:?}");
            let said = said.into_inner();
            assert_eq!(said.len(), 1, "{bad:?}: {said:?}");
            assert!(
                said[0].contains(BOOT_WAKE_MAX_AGE_MIN_ENV) && said[0].contains("using 60"),
                "{said:?}"
            );
        }
    }

    #[test]
    fn too_late_is_told_by_when_the_run_started_not_by_when_the_wake_begins() {
        let booted = 1_000_000;
        let hour = 3600;
        // started in time, and the wake begins long past the limit (a slow run): still wakes
        assert!(!too_late_to_wake(booted + 120, booted, hour));
        // started exactly at the limit: still wakes
        assert!(!too_late_to_wake(booted + hour, booted, hour));
        // started past the limit (a manual --boot long after the boot): too late
        assert!(too_late_to_wake(booted + hour + 1, booted, hour));
        assert!(too_late_to_wake(booted + 70 * 60, booted, hour));
    }

    #[test]
    fn the_record_trim_ends_and_keeps_whole_lines_of_the_newer_half() {
        assert_eq!(newer_half(b"ab\ncd\nef\n"), b"ef\n");
        // no newline at all, and none from the middle on: no whole line there, nothing kept
        assert_eq!(newer_half(b"abcdefghij"), b"");
        assert_eq!(newer_half(b"a\nbcdefghij"), b"");
        assert_eq!(newer_half(b""), b"");
    }

    #[test]
    fn a_dialog_screen_says_dialog_and_a_box_does_not() {
        let rule = "\u{2500}".repeat(40);
        let dialog = format!("{rule}\n\u{1b}[36m\u{276f} 1. Yes\u{1b}[0m\n  2. No\n{rule}\n");
        assert!(parse_screen(&dialog).dialog);
        assert_eq!(parse_screen(&dialog).input, None);
        let boxed = boxed("\u{276f}\u{a0}hello");
        assert!(!parse_screen(&boxed).dialog);
        assert_eq!(parse_screen(&boxed).input, Some(vec!["hello".to_owned()]));
    }

    #[test]
    fn a_transcript_truncated_and_regrown_past_the_offset_is_cannot_be_told() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s1.jsonl");
        fs::write(&path, "{\"type\":\"user\",\"pad\":\"aaaaaaaaaaaaaaaa\"}\n").unwrap();
        let mut tr = transcript_at(&path);
        // the same inode, longer than the offset, different bytes where the offset ends: a
        // truncate-and-regrow between polls. Length and inode alone would pass it.
        fs::write(
            &path,
            "{\"type\":\"user\",\"pad\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}\n\
             {\"type\":\"assistant\",\"uuid\":\"z\"}\n",
        )
        .unwrap();
        assert_eq!(
            tr.answered(),
            None,
            "regrown past the offset is not read on from it"
        );
    }

    #[test]
    fn one_poll_reads_at_most_the_named_limit_and_the_next_poll_reads_on() {
        use std::io::Write;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s1.jsonl");
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        let at = fs::metadata(&path).unwrap().len();
        let mut tr = transcript_at(&path);
        let user = format!("{{\"type\":\"user\",\"pad\":\"{}\"}}\n", "x".repeat(1000));
        let lines = (TRANSCRIPT_POLL_MAX / user.len() as u64 + 2) as usize;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        for _ in 0..lines {
            file.write_all(user.as_bytes()).unwrap();
        }
        drop(file);
        assert_eq!(tr.answered(), Some(false));
        assert_eq!(
            tr.offset,
            at + TRANSCRIPT_POLL_MAX,
            "one poll stops at the named limit, not at the end of the file"
        );
        // the next poll reads on from there to the end of what is there
        assert_eq!(tr.answered(), Some(false));
        assert_eq!(tr.offset, at + lines as u64 * user.len() as u64);
    }

    #[test]
    fn a_large_transcript_tail_is_read_once_and_not_again() {
        use std::io::{Seek, SeekFrom, Write};
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("s1.jsonl");
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        let at = fs::metadata(&path).unwrap().len();
        let mut tr = transcript_at(&path);
        // a tail of a few thousand lines: read once, in bounded steps
        let user = format!("{{\"type\":\"user\",\"pad\":\"{}\"}}\n", "x".repeat(40));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        for _ in 0..2000 {
            file.write_all(user.as_bytes()).unwrap();
        }
        assert_eq!(tr.answered(), Some(false));
        assert_eq!(tr.offset, at + 2000 * user.len() as u64);
        // rewriting a line already read, in place, is not read again
        let assistant = format!(
            "{{\"type\":\"assistant\",\"pad\":\"{}\"}}\n",
            "y".repeat(user.len() - "{\"type\":\"assistant\",\"pad\":\"\"}\n".len())
        );
        assert_eq!(assistant.len(), user.len());
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(assistant.as_bytes()).unwrap();
        assert_eq!(tr.answered(), Some(false));
        // but a line really appended after that is seen
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"type\":\"assistant\",\"uuid\":\"w\"}\n")
            .unwrap();
        assert_eq!(tr.answered(), Some(true));
    }

    /// A clock a `Watch` test turns itself.
    struct WatchClock(std::cell::Cell<u64>);

    impl crate::fleet_ensure::Clock for WatchClock {
        fn now(&self) -> u64 {
            self.0.get()
        }

        fn sleep(&self, d: Duration) {
            self.0.set(self.0.get() + d.as_secs().max(1));
        }
    }

    /// A tmux that does nothing: `Watch::look` asks it nothing.
    struct NoTmux;

    impl crate::fleet_tmux::Tmux for NoTmux {
        fn is_default_socket(&self) -> bool {
            false
        }

        fn server_pid(&self) -> Result<Option<u32>, String> {
            Ok(None)
        }

        fn panes(&self) -> Result<Vec<Pane>, String> {
            Ok(Vec::new())
        }

        fn clients(&self) -> Result<Vec<crate::fleet_tmux::Client>, String> {
            Ok(Vec::new())
        }

        fn start_session(&self, _session: &str, _dir: &str) -> Result<(), String> {
            Err("unused".to_owned())
        }

        fn new_window(&self, _session_id: &str, _window: &str, _dir: &str) -> Result<(), String> {
            Err("unused".to_owned())
        }

        fn send(&self, _pane_id: &str, _line: &str, _guard: &Guard) -> Result<Sent, String> {
            Err("unused".to_owned())
        }

        fn send_keys(&self, _pane_id: &str, _keys: Keys, _guard: &Guard) -> Result<Sent, String> {
            Err("unused".to_owned())
        }

        fn capture(&self, _pane_id: &str) -> Result<String, String> {
            Err("unused".to_owned())
        }

        fn set_hold(&self, _session_id: &str, _on: bool) -> Result<(), String> {
            Err("unused".to_owned())
        }

        fn kill_session(&self, _session: &str) -> Result<(), String> {
            Err("unused".to_owned())
        }
    }

    struct NoSystemd;

    impl crate::fleet_tmux::Systemd for NoSystemd {
        fn present(&self) -> bool {
            false
        }

        fn user_manager(&self) -> Result<bool, String> {
            Ok(false)
        }

        fn tmpfiles_active(&self) -> Result<bool, String> {
            Ok(false)
        }
    }

    /// A board that does nothing: `Watch::look` posts and reads none.
    struct NoBoard;

    impl Board for NoBoard {
        fn post(&self, _board: &str, _to: &str, _author: &str, _body: &str) -> Result<(), String> {
            Err("unused".to_owned())
        }

        fn read(&self, _board: &str, _since: Option<u64>) -> Result<Vec<BoardMessage>, String> {
            Ok(Vec::new())
        }

        fn pending(&self, _board: &str, _reader: &str) -> Result<Option<u64>, String> {
            Ok(None)
        }
    }

    fn no_coordinator_board(_: &crate::fleet_coordinator::BoardSync) -> Result<(), String> {
        Ok(())
    }

    fn no_rows() -> Result<Vec<Vec<serde_json::Value>>, String> {
        Err("no rows".to_owned())
    }

    fn no_wsl_boot() -> Option<crate::fleet_wsl::BootFacts> {
        None
    }

    fn no_patrol_notify() -> Result<Option<String>, String> {
        Ok(None)
    }

    fn no_say(_: &str) {}

    /// The least `Env` a `Watch` test needs: one claude (pid 4242, started at 777) whose
    /// own pid file says `status`, and nothing else of the world.
    struct WatchHarness {
        tmp: tempfile::TempDir,
        home: String,
        procs: crate::fleet_proc::Fixed,
        clock: WatchClock,
        allow: crate::fleet_allow::Allow,
        paths: crate::fleet_ensure::Paths,
        tmux: NoTmux,
        systemd: NoSystemd,
        board: NoBoard,
    }

    impl WatchHarness {
        fn new(status: &str) -> WatchHarness {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let sessions = home.join(".claude").join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            fs::write(
                sessions.join("4242.json"),
                format!(
                    "{{\"pid\":4242,\"procStart\":777,\"status\":\"{status}\",\
                     \"cwd\":\"/work\",\"sessionId\":\"s1\"}}\n"
                ),
            )
            .unwrap();
            let mut procs = BTreeMap::new();
            procs.insert(
                4242,
                crate::fleet_proc::Proc {
                    comm: "claude".to_owned(),
                    pgid: 4242,
                    tpgid: Some(4242),
                    cwd: Some("/work".to_owned()),
                    default_socket_tmux: false,
                    start: Some(777),
                },
            );
            let paths = crate::fleet_ensure::Paths {
                wsl_boot: None,
                runtime_dir: None,
                runtime_base: tmp.path().join("run"),
                uid: 0,
                data_dir: tmp.path().join("data"),
                state_dir: tmp.path().join("state"),
                claude_json: tmp.path().join("home/.claude.json"),
                claude_sessions: sessions,
            };
            WatchHarness {
                home: home.to_string_lossy().into_owned(),
                procs: crate::fleet_proc::Fixed(ProcSnapshot::new(procs, BTreeMap::new())),
                clock: WatchClock(std::cell::Cell::new(2_000_000)),
                allow: crate::fleet_allow::Allow::default(),
                paths,
                tmux: NoTmux,
                systemd: NoSystemd,
                board: NoBoard,
                tmp,
            }
        }

        fn env(&self) -> Env<'_> {
            Env {
                os: "linux",
                boot: false,
                dry_run: false,
                include_disabled: false,
                hold: None,
                release: None,
                retry: None,
                restart: None,
                paths: self.paths.clone(),
                home: self.home.clone(),
                allow: &self.allow,
                self_host: Some("me".to_owned()),
                procs: &self.procs,
                tmux: &self.tmux,
                systemd: &self.systemd,
                clock: &self.clock,
                timing: crate::fleet_ensure::Timing::default(),
                rows: &no_rows,
                wsl_boot: &no_wsl_boot,
                patrol_notify: &no_patrol_notify,
                push: None,
                keys: None,
                say: &no_say,
                wake: WakeConfig::default(),
                board: &self.board,
                dispatch_delivery: &|_| Ok(()),
                coordinator_board: &no_coordinator_board,
                reminders: &|_| Err("not read here".to_owned()),
                squads: &|| Ok(Vec::new()),
                supervisor: Supervisor::Present,
            }
        }

        fn now(&self) -> u64 {
            self.clock.0.get()
        }

        /// A transcript at `path` after `initial`, and a `Watch` of the harness's claude
        /// over it, its deadline at `deadline`.
        fn watched(&self, initial: &str, deadline: u64) -> (std::path::PathBuf, Watch) {
            let path = self.tmp.path().join("s1.jsonl");
            fs::write(&path, initial).unwrap();
            (
                path.clone(),
                Watch {
                    claude: ClaudeId {
                        pid: 4242,
                        start: Some(777),
                    },
                    transcript: Some(transcript_at(&path)),
                    deadline,
                    busy_seen: false,
                    refusal: None,
                },
            )
        }
    }

    const ERROR_LINE: &str =
        "{\"type\":\"assistant\",\"isApiErrorMessage\":true,\"error\":\"overloaded\"}\n";
    const REAL_LINE: &str = "{\"type\":\"assistant\",\"uuid\":\"w\"}\n";

    /// Append to `path` an API-error line, then more than one poll's worth of other
    /// lines, then a real assistant line.
    fn append_beyond_one_poll(path: &std::path::Path) {
        use std::io::Write;
        let user = format!("{{\"type\":\"user\",\"pad\":\"{}\"}}\n", "x".repeat(1000));
        let lines = (TRANSCRIPT_POLL_MAX / user.len() as u64 + 2) as usize;
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(ERROR_LINE.as_bytes()).unwrap();
        for _ in 0..lines {
            file.write_all(user.as_bytes()).unwrap();
        }
        file.write_all(REAL_LINE.as_bytes()).unwrap();
    }

    #[test]
    fn watch_never_refuses_on_an_incomplete_reading_and_moves_once_the_real_line_is_read() {
        let h = WatchHarness::new("idle");
        let (path, mut watch) = h.watched("{\"type\":\"user\"}\n", h.now() + 3600);
        append_beyond_one_poll(&path);
        let env = h.env();
        // the first poll stops at the named limit with the error read and the real line
        // still unread: idle, but not a refusal -- the reading is incomplete
        assert!(
            matches!(watch.look(&env), Seen::Still { told: false }),
            "an incomplete reading decides no refusal"
        );
        // reading on, the real line is reached: movement, and never a refusal on the way
        let mut moved = false;
        for _ in 0..10 {
            match watch.look(&env) {
                Seen::Moved => {
                    moved = true;
                    break;
                }
                Seen::Refused(refusal) => {
                    panic!("refused from an incomplete reading: {refusal:?}")
                }
                Seen::Still { .. } => {}
                Seen::Gone => panic!("the claude is gone"),
            }
        }
        assert!(moved, "the real line past one poll's worth is movement");
    }

    #[test]
    fn watch_at_its_deadline_with_unread_data_says_it_cannot_be_told_not_refused() {
        let h = WatchHarness::new("idle");
        let (path, mut watch) = h.watched("{\"type\":\"user\"}\n", h.now());
        append_beyond_one_poll(&path);
        let env = h.env();
        assert!(
            matches!(watch.look(&env), Seen::Still { told: false }),
            "at the deadline with data unread: cannot be told, never refused or moved"
        );
    }

    #[test]
    fn watch_moves_on_a_real_line_whichever_side_of_an_api_error_it_stands() {
        use std::io::Write;
        // a real line, then an API error in the same poll: the claude did work
        for (what, tail) in [
            ("real then error", format!("{REAL_LINE}{ERROR_LINE}")),
            ("error then real", format!("{ERROR_LINE}{REAL_LINE}")),
        ] {
            let h = WatchHarness::new("idle");
            let (path, mut watch) = h.watched("{\"type\":\"user\"}\n", h.now() + 3600);
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(tail.as_bytes()).unwrap();
            drop(file);
            let env = h.env();
            assert!(
                matches!(watch.look(&env), Seen::Moved),
                "{what} in one poll is movement"
            );
        }
        // an API error alone, the claude idle: a refusal
        let h = WatchHarness::new("idle");
        let (path, mut watch) = h.watched("{\"type\":\"user\"}\n", h.now() + 3600);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(ERROR_LINE.as_bytes()).unwrap();
        drop(file);
        let env = h.env();
        assert!(
            matches!(&watch.look(&env), Seen::Refused(r) if r.error == "overloaded"),
            "an API error alone, idle, is a refusal"
        );
    }

    // ---- codex board wake (`submit_codex_nudge`) -------------------------------------

    /// A codex pane as capture-pane draws it: the Working line above the box while it
    /// works, the `›` box, and the dim placeholder where nothing is typed.
    fn codex_screen(input: &str, working: bool, above: &[String]) -> String {
        let rule = "\u{2500}".repeat(40);
        let mut out = String::new();
        for line in above {
            out.push_str(line);
            out.push('\n');
        }
        if working {
            out.push_str("\u{2022} Working (1s \u{2022} esc to interrupt)\n");
        }
        out.push_str(&format!("{rule}\n"));
        if input.is_empty() {
            out.push_str("\u{203a} \u{1b}[2mAsk Codex to do anything\u{1b}[0m\n");
        } else {
            out.push_str(&format!("\u{203a} {input}\n"));
        }
        out.push_str(&format!("{rule}\n"));
        out.push_str("  ? for shortcuts\n");
        out
    }

    #[test]
    fn codex_screen_reads_its_box_and_the_working_line_above_it() {
        let idle = parse_codex_screen(&codex_screen("", false, &[]));
        assert_eq!(idle.input, Some(Vec::new()), "the placeholder is not input");
        assert!(!idle.working && !idle.dialog, "{idle:?}");
        let typed = parse_codex_screen(&codex_screen("hello codex", false, &[]));
        assert_eq!(typed.input, Some(vec!["hello codex".to_owned()]));
        let busy = parse_codex_screen(&codex_screen("", true, &[]));
        assert!(busy.working, "esc to interrupt above the box: {busy:?}");
        assert_eq!(busy.input, Some(Vec::new()));
        let dialog = parse_codex_screen("  Hooks need review\n\n\u{203a} 1. Review hooks\n");
        assert!(dialog.input.is_none(), "no box: {dialog:?}");
    }

    /// A tmux whose pane is a codex: the box holds `input`, an Enter submits it (unless
    /// swallowed), and the Working line shows for `working_after_enter` captures after it.
    struct ScriptTmux {
        input: RefCell<String>,
        above: RefCell<Vec<String>>,
        working_polls: Cell<i64>,
        working_after_enter: Cell<i64>,
        swallow_enter: Cell<bool>,
        echo: Cell<bool>,
        keys: RefCell<Vec<String>>,
        panes: RefCell<Vec<Pane>>,
        /// The pane's program is a claude: its box is drawn, and the guard names it.
        claude: Cell<bool>,
    }

    impl ScriptTmux {
        fn new() -> ScriptTmux {
            ScriptTmux {
                input: RefCell::new(String::new()),
                above: RefCell::new(Vec::new()),
                working_polls: Cell::new(0),
                working_after_enter: Cell::new(0),
                swallow_enter: Cell::new(false),
                echo: Cell::new(false),
                keys: RefCell::new(Vec::new()),
                panes: RefCell::new(Vec::new()),
                claude: Cell::new(false),
            }
        }

        fn screen(&self) -> String {
            if self.claude.get() {
                let rule = "\u{2500}".repeat(40);
                return format!("{rule}\n\u{276f}\u{a0}{}\n{rule}\n", self.input.borrow());
            }
            let working = self.working_polls.get() > 0;
            if working {
                self.working_polls.set(self.working_polls.get() - 1);
            }
            codex_screen(&self.input.borrow(), working, &self.above.borrow().clone())
        }
    }

    impl crate::fleet_tmux::Tmux for ScriptTmux {
        fn is_default_socket(&self) -> bool {
            false
        }

        fn server_pid(&self) -> Result<Option<u32>, String> {
            Ok(None)
        }

        fn panes(&self) -> Result<Vec<Pane>, String> {
            Ok(self.panes.borrow().clone())
        }

        fn clients(&self) -> Result<Vec<crate::fleet_tmux::Client>, String> {
            Ok(Vec::new())
        }

        fn start_session(&self, _session: &str, _dir: &str) -> Result<(), String> {
            Err("unused".to_owned())
        }

        fn new_window(&self, _session_id: &str, _window: &str, _dir: &str) -> Result<(), String> {
            Err("unused".to_owned())
        }

        fn send(&self, _pane_id: &str, _line: &str, _guard: &Guard) -> Result<Sent, String> {
            Err("unused".to_owned())
        }

        fn send_keys(&self, _pane_id: &str, keys: Keys, guard: &Guard) -> Result<Sent, String> {
            let comm = if self.claude.get() { "claude" } else { "codex" };
            assert_eq!(guard.comm, comm, "the guard names the pane's program");
            let name = match keys {
                Keys::ClearLine => "C-u".to_owned(),
                Keys::Literal(text) => {
                    self.input.borrow_mut().push_str(text);
                    format!("type {text}")
                }
                Keys::Enter => {
                    if !self.swallow_enter.get() {
                        let echoed = format!("\u{203a} {}", self.input.borrow());
                        if self.echo.get() {
                            self.above.borrow_mut().push(echoed);
                        }
                        self.input.borrow_mut().clear();
                        self.working_polls.set(self.working_after_enter.get());
                    }
                    "Enter".to_owned()
                }
            };
            self.keys.borrow_mut().push(name);
            Ok(Sent::Typed)
        }

        fn capture(&self, _pane_id: &str) -> Result<String, String> {
            Ok(self.screen())
        }

        fn set_hold(&self, _session_id: &str, _on: bool) -> Result<(), String> {
            Err("unused".to_owned())
        }

        fn kill_session(&self, _session: &str) -> Result<(), String> {
            Err("unused".to_owned())
        }
    }

    /// The least `Env` a codex submit test needs: a shell pane (pid 100) with a codex
    /// (pid 4242, started at 777) in its foreground.
    struct CodexHarness {
        _tmp: tempfile::TempDir,
        home: String,
        procs: crate::fleet_proc::Fixed,
        clock: WatchClock,
        allow: crate::fleet_allow::Allow,
        paths: crate::fleet_ensure::Paths,
        systemd: NoSystemd,
        board: NoBoard,
    }

    impl CodexHarness {
        fn new() -> CodexHarness {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let sessions = home.join(".claude").join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            let proc = |comm: &str, pgid: u32, tpgid: u32| crate::fleet_proc::Proc {
                comm: comm.to_owned(),
                pgid,
                tpgid: Some(tpgid),
                cwd: Some("/work".to_owned()),
                default_socket_tmux: false,
                start: Some(777),
            };
            let mut procs = BTreeMap::new();
            procs.insert(100, proc("zsh", 100, 4242));
            procs.insert(4242, proc("codex", 4242, 4242));
            let ppids = BTreeMap::from([(100, 1), (4242, 100)]);
            let paths = crate::fleet_ensure::Paths {
                wsl_boot: None,
                runtime_dir: None,
                runtime_base: tmp.path().join("run"),
                uid: 0,
                data_dir: tmp.path().join("data"),
                state_dir: tmp.path().join("state"),
                claude_json: tmp.path().join("home/.claude.json"),
                claude_sessions: sessions,
            };
            CodexHarness {
                home: home.to_string_lossy().into_owned(),
                procs: crate::fleet_proc::Fixed(ProcSnapshot::new(procs, ppids)),
                clock: WatchClock(std::cell::Cell::new(2_000_000)),
                allow: crate::fleet_allow::Allow::default(),
                paths,
                systemd: NoSystemd,
                board: NoBoard,
                _tmp: tmp,
            }
        }

        fn env<'a>(&'a self, tmux: &'a ScriptTmux) -> Env<'a> {
            Env {
                os: "linux",
                boot: false,
                dry_run: false,
                include_disabled: false,
                hold: None,
                release: None,
                retry: None,
                restart: None,
                paths: self.paths.clone(),
                home: self.home.clone(),
                allow: &self.allow,
                self_host: Some("me".to_owned()),
                procs: &self.procs,
                tmux,
                systemd: &self.systemd,
                clock: &self.clock,
                timing: crate::fleet_ensure::Timing::default(),
                rows: &no_rows,
                wsl_boot: &no_wsl_boot,
                patrol_notify: &no_patrol_notify,
                push: None,
                keys: None,
                say: &no_say,
                wake: WakeConfig::default(),
                board: &self.board,
                dispatch_delivery: &|_| Ok(()),
                coordinator_board: &no_coordinator_board,
                reminders: &|_| Err("not read here".to_owned()),
                squads: &|| Ok(Vec::new()),
                supervisor: Supervisor::Present,
            }
        }

        fn submit(&self, tmux: &ScriptTmux, nudge: &str) -> CodexOutcome {
            let env = self.env(tmux);
            submit_codex_nudge(
                &env,
                "%1",
                &ClaudeId {
                    pid: 4242,
                    start: Some(777),
                },
                nudge,
                "bsr",
                &Guard {
                    pane_pid: 100,
                    idle_since: 0,
                    comm: "codex".to_owned(),
                },
            )
        }
    }

    const CODEX_NUDGE: &str = "[claudecat wake] 看 claude-code 板 #101 起給 catgpu 的新訊息";

    #[test]
    fn a_codex_nudge_is_typed_then_entered_as_its_own_press_and_seen_responding() {
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        tmux.working_after_enter.set(2);
        let outcome = h.submit(&tmux, CODEX_NUDGE);
        assert_eq!(outcome, CodexOutcome::Responded);
        assert_eq!(
            tmux.keys.borrow().as_slice(),
            [format!("type {CODEX_NUDGE}"), "Enter".to_owned()],
            "text and Enter are separate presses, in that order"
        );
    }

    #[test]
    fn a_busy_codex_gets_no_key() {
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        tmux.working_polls.set(1_000_000);
        let outcome = h.submit(&tmux, CODEX_NUDGE);
        assert_eq!(
            outcome,
            CodexOutcome::Skip {
                action: "skip:codex-busy".to_owned(),
                keys_went: false
            }
        );
        assert!(
            tmux.keys.borrow().is_empty(),
            "nothing typed into a busy codex"
        );
    }

    #[test]
    fn a_codex_draft_is_never_touched() {
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        tmux.input.borrow_mut().push_str("a person's own words");
        let outcome = h.submit(&tmux, CODEX_NUDGE);
        assert!(matches!(
            outcome,
            CodexOutcome::Skip { ref action, keys_went: false } if action == "skip:input-has-draft"
        ));
        assert!(tmux.keys.borrow().is_empty());
    }

    #[test]
    fn a_codex_nudge_left_in_the_box_by_an_earlier_try_gets_enter_only() {
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        tmux.input.borrow_mut().push_str(CODEX_NUDGE);
        tmux.working_after_enter.set(1);
        let outcome = h.submit(&tmux, CODEX_NUDGE);
        assert_eq!(outcome, CodexOutcome::Responded);
        assert_eq!(
            tmux.keys.borrow().as_slice(),
            ["Enter".to_owned()],
            "our own copy already there: never typed twice"
        );
    }

    #[test]
    fn a_codex_nudge_taken_with_no_working_seen_but_its_prompt_echoed_is_responded() {
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        tmux.echo.set(true);
        let outcome = h.submit(&tmux, CODEX_NUDGE);
        assert_eq!(outcome, CodexOutcome::Responded);
        assert_eq!(
            tmux.keys.borrow().as_slice(),
            [format!("type {CODEX_NUDGE}"), "Enter".to_owned()]
        );
    }

    #[test]
    fn a_codex_nudge_submitted_but_never_seen_responding_is_no_response() {
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        // the Enter clears the box (taken) but no Working line and no echo ever show
        let outcome = h.submit(&tmux, CODEX_NUDGE);
        assert_eq!(outcome, CodexOutcome::NoResponse);
        assert_eq!(
            tmux.keys.borrow().as_slice(),
            [format!("type {CODEX_NUDGE}"), "Enter".to_owned()]
        );
    }

    #[test]
    fn a_return_summary_is_delivered_into_a_manual_takeover_codex_pane() {
        // #16/#17: the flagship row registers claude but a codex actually runs in
        // front of its pane (the manual-takeover case): the return summary goes
        // through the codex typing path, text and Enter as separate presses.
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        tmux.working_after_enter.set(1);
        *tmux.panes.borrow_mut() = vec![Pane {
            session: "main".to_owned(),
            session_id: "$1".to_owned(),
            window_id: "@1".to_owned(),
            pane_id: "%1".to_owned(),
            pane_pid: 100,
            in_mode: false,
            dead: false,
            attached: 0,
            held: false,
            window_index: 0,
            active: true,
            window: "w".to_owned(),
        }];
        let env = h.env(&tmux);
        let row = SessionRow {
            host: "me".to_owned(),
            session: "main".to_owned(),
            window: None,
            dir: "/work".to_owned(),
            name: "flagship".to_owned(),
            start: crate::fleet_sessions::Start::Continue,
            launcher: "claude".to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: Vec::new(),
            on_demand: false,
            enabled: true,
            updated_at: "2026-12-14T00:00:00Z".to_owned(),
            squad: Some("bsr".to_owned()),
        };
        let text = "監督回來摘要（bsr）：進行中 T-1";
        assert_eq!(deliver_return_text(&env, &row, text), Ok(()));
        assert_eq!(
            tmux.keys.borrow().as_slice(),
            [format!("type {text}"), "Enter".to_owned()],
            "the summary is typed, then entered as its own press"
        );
        // a busy codex: nothing typed, the caller keeps the summary pending
        let tmux = ScriptTmux::new();
        tmux.working_polls.set(1_000_000);
        *tmux.panes.borrow_mut() = vec![Pane {
            session: "main".to_owned(),
            session_id: "$1".to_owned(),
            window_id: "@1".to_owned(),
            pane_id: "%1".to_owned(),
            pane_pid: 100,
            in_mode: false,
            dead: false,
            attached: 0,
            held: false,
            window_index: 0,
            active: true,
            window: "w".to_owned(),
        }];
        let env = h.env(&tmux);
        let err = deliver_return_text(&env, &row, text).unwrap_err();
        assert!(err.contains("codex-busy"), "{err}");
        assert!(
            tmux.keys.borrow().is_empty(),
            "nothing typed into a busy codex"
        );
    }

    #[test]
    fn a_return_summary_goes_only_to_the_rows_window() {
        let pane = |window: &str, n: u32, pane_pid: u32| Pane {
            session: "main".to_owned(),
            session_id: "$1".to_owned(),
            window_id: format!("@{n}"),
            pane_id: format!("%{n}"),
            pane_pid,
            in_mode: false,
            dead: false,
            attached: 0,
            held: false,
            window_index: n,
            active: true,
            window: window.to_owned(),
        };
        let row = |window: &str| SessionRow {
            host: "me".to_owned(),
            session: "main".to_owned(),
            window: Some(window.to_owned()),
            dir: "/work".to_owned(),
            name: "flagship".to_owned(),
            start: crate::fleet_sessions::Start::Continue,
            launcher: "claude".to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
            nudge: None,
            notify: None,
            wake_on: None,
            group: None,
            aib_aliases: Vec::new(),
            on_demand: false,
            enabled: true,
            updated_at: "2026-12-14T00:00:00Z".to_owned(),
            squad: Some("bsr".to_owned()),
        };
        let text = "監督回來摘要（bsr）：進行中 T-1";
        // the one idle claude, or the one codex, runs in window `dev`
        for program in ["claude", "codex"] {
            let mut h = CodexHarness::new();
            h.procs.0.procs.get_mut(&4242).unwrap().comm = program.to_owned();
            fs::write(
                std::path::Path::new(&h.home).join(".claude/sessions/4242.json"),
                r#"{"pid":4242,"sessionId":"s1","cwd":"/work","status":"idle"}"#,
            )
            .unwrap();
            // the row's window `claude` is gone, then there with a shell only
            for panes in [
                vec![pane("dev", 1, 100)],
                vec![pane("dev", 1, 100), pane("claude", 2, 200)],
            ] {
                let tmux = ScriptTmux::new();
                tmux.claude.set(program == "claude");
                *tmux.panes.borrow_mut() = panes;
                let env = h.env(&tmux);
                assert_eq!(
                    deliver_return_text(&env, &row("claude"), text),
                    Err("skip:not-in-row-window".to_owned()),
                    "{program}"
                );
                assert!(tmux.keys.borrow().is_empty(), "{program}");
            }
            // the same reading with the row on that window does type
            let tmux = ScriptTmux::new();
            tmux.claude.set(program == "claude");
            tmux.working_after_enter.set(1);
            *tmux.panes.borrow_mut() = vec![pane("dev", 1, 100)];
            let env = h.env(&tmux);
            let done = deliver_return_text(&env, &row("dev"), text);
            assert!(!tmux.keys.borrow().is_empty(), "{program}: {done:?}");
            // and beside a claude of another window, which is not this row's
            let other = h.procs.0.procs[&4242].clone();
            h.procs.0.procs.insert(
                5555,
                crate::fleet_proc::Proc {
                    comm: "claude".to_owned(),
                    ..other
                },
            );
            h.procs.0.ppids.insert(5555, 200);
            let tmux = ScriptTmux::new();
            tmux.claude.set(program == "claude");
            tmux.working_after_enter.set(1);
            *tmux.panes.borrow_mut() = vec![pane("dev", 1, 100), pane("claude", 2, 200)];
            let env = h.env(&tmux);
            let done = deliver_return_text(&env, &row("dev"), text);
            assert!(!tmux.keys.borrow().is_empty(), "{program}: {done:?}");
        }
    }

    #[test]
    fn a_codex_nudge_whose_enter_is_swallowed_is_not_submitted() {
        let h = CodexHarness::new();
        let tmux = ScriptTmux::new();
        tmux.swallow_enter.set(true);
        let outcome = h.submit(&tmux, CODEX_NUDGE);
        assert_eq!(outcome, CodexOutcome::NotSubmitted);
        assert_eq!(
            tmux.keys.borrow().as_slice(),
            [
                format!("type {CODEX_NUDGE}"),
                "Enter".to_owned(),
                "Enter".to_owned(),
                "Enter".to_owned()
            ],
            "Enters only, retries included, never a retype"
        );
    }
}
