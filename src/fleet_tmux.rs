//! tmux for `fleet ensure`, behind a trait (design 4.1 step 5.2). Sessions and windows are found
//! by name here and then addressed by id (`$n`, `@n`, `%n`), never by a name tmux could read as
//! an index or a special target. A command that could start a tmux server goes through a
//! `ScopeRunner`: in a scope of its own, outside the cgroup of whatever runs ensure (6.1).
use crate::fleet_sessions::printable;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One pane of every session, as `list-panes -a` tells it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pane {
    pub session: String,
    pub session_id: String,
    pub window_id: String,
    pub pane_id: String,
    pub pane_pid: u32,
    /// `#{pane_in_mode}`: copy-mode and the like.
    pub in_mode: bool,
    pub dead: bool,
    /// `#{session_attached}`: clients attached to the session, whenever they last typed.
    pub attached: usize,
    /// The session has `@claudecat-hold` set.
    pub held: bool,
    pub window_index: u32,
    /// The pane its window shows (`#{pane_active}`).
    pub active: bool,
    pub window: String,
}

/// tmux escapes every control character a value holds (`\037`, `\n`), so no separator can be
/// one of them: it would be escaped too. One tmux run lists the panes once per field, the
/// commands chained with `;`: first the fixed fields as space-separated tokens (none of them
/// has a space in it), then by `PANE_FIELDS`: the session names, the `@claudecat-hold` values and
/// the window names, one line each. A line per pane and per command, so the chunks are told
/// apart by their size.
pub const PANE_TOKENS: &str = "#{session_id} #{window_id} #{pane_id} #{pane_pid} #{pane_in_mode} #{pane_dead} #{session_attached} #{window_index} #{pane_active}";
pub const PANE_FIELDS: [&str; 3] = ["#{session_name}", "#{@claudecat-hold}", "#{window_name}"];

fn is_id(s: &str, sigil: char) -> bool {
    s.strip_prefix(sigil)
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// What `list-panes -a` wrote for `PANE_TOKENS` and `PANE_FIELDS`. Output not shaped as
/// expected is an error: nothing is then addressed by an id that was not certainly read.
pub fn parse_panes(out: &str) -> Result<Vec<Pane>, String> {
    let lines: Vec<&str> = out.lines().collect();
    const CHUNKS: usize = 1 + PANE_FIELDS.len();
    if !lines.len().is_multiple_of(CHUNKS) {
        return Err(format!(
            "`tmux list-panes` wrote {} lines, not {CHUNKS} per pane",
            lines.len()
        ));
    }
    let per_chunk = lines.len() / CHUNKS;
    let field = |chunk: usize, i: usize| lines[chunk * per_chunk + i];
    let flag = |s: &str| match s {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(format!("a pane flag is {s:?}, not 0 or 1")),
    };
    (0..per_chunk)
        .map(|i| {
            let t: Vec<&str> = field(0, i).split(' ').collect();
            if t.len() != 9 {
                return Err(format!(
                    "a pane's fixed fields came as {} words, not 9",
                    t.len()
                ));
            }
            if !(is_id(t[0], '$') && is_id(t[1], '@') && is_id(t[2], '%')) {
                return Err("a pane line names no tmux ids".to_owned());
            }
            Ok(Pane {
                session: field(1, i).to_owned(),
                session_id: t[0].to_owned(),
                window_id: t[1].to_owned(),
                pane_id: t[2].to_owned(),
                pane_pid: t[3]
                    .parse()
                    .map_err(|_| format!("a pane's pid is {:?}", printable(t[3])))?,
                in_mode: flag(t[4])?,
                dead: flag(t[5])?,
                attached: t[6]
                    .parse()
                    .map_err(|_| "session_attached is not a number".to_owned())?,
                held: !field(2, i).is_empty(),
                window_index: t[7]
                    .parse()
                    .map_err(|_| "window_index is not a number".to_owned())?,
                active: flag(t[8])?,
                window: field(3, i).to_owned(),
            })
        })
        .collect()
}

/// A client attached to a session, and when it was last active (`#{client_activity}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    pub session: String,
    pub activity: u64,
    /// The window it is shown (`#{window_id}`: the current one of its session). `None`: tmux
    /// did not say, or said something that is no window id, and it may be any window of the
    /// session.
    pub window_id: Option<String>,
}

/// A client's last activity, the window it is shown, then the session it is attached to: the
/// first two have no space in them, the name may.
pub const CLIENT_FORMAT: &str = "#{client_activity} #{window_id} #{client_session}";

/// Whether somebody uses window `window_id` of `session`: a client that looks at it, in
/// whatever session (grouped sessions share their windows), and was active less than `within`
/// seconds before `now`. A client whose window tmux did not say counts for every window of its
/// session.
pub fn attended(clients: &[Client], session: &str, window_id: &str, now: u64, within: u64) -> bool {
    clients.iter().any(|c| {
        let looks = match &c.window_id {
            Some(shown) => shown == window_id,
            None => c.session == session,
        };
        looks && now.saturating_sub(c.activity) < within
    })
}

pub fn parse_clients(out: &str) -> Result<Vec<Client>, String> {
    out.lines()
        .map(|line| {
            let (activity, rest) = line.split_once(' ').unwrap_or((line, ""));
            let (window_id, session) = rest.split_once(' ').unwrap_or((rest, ""));
            let activity = activity
                .parse::<u64>()
                .map_err(|_| format!("client_activity is {:?}", printable(activity)))?;
            // a token that is no window id says nothing of which window is shown
            let window_id = is_id(window_id, '@').then(|| window_id.to_owned());
            Ok(Client {
                session: session.to_owned(),
                activity,
                window_id,
            })
        })
        .collect()
}

/// What tmux itself checks at the very moment the keys go. The processes are read right before
/// too, but that is another instant: between it and the write to the pty a person's keystroke, a
/// copy-mode or a new pane can land, and only tmux is there to see that.
///
/// What is left of the race, and is not closed:
///
/// - A keystroke that lands between tmux evaluating the guard and writing the line to the pty.
///   It is one write of a few hundred bytes, a millisecond or so, against the minutes a person
///   is away from a pane.
/// - tmux cannot see which process group is in the foreground of a pane. A job whose process is
///   a shell as well (a subshell, a script) is a name like the pane's own shell to it, so the
///   job that comes to the foreground of a pane after the last reading of `/proc` and before
///   tmux's write is seen by nobody. That reading is the last thing ensure does before the send
///   (the attempt is written down before it; no file is synced and nothing is asked over the
///   network after it), so the window is the making of one tmux client, a few milliseconds.
///   Narrower still where somebody is attached: the keys that started such a job are activity,
///   and the attached branch refuses a session with activity since the cutoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guard {
    /// The pane's process as it was read: the pane was not closed and made anew since.
    pub pane_pid: u32,
    /// A session whose last activity is at or before this moment (seconds) counts as unattended.
    ///
    /// Somebody uses the pane while a session that has its window as the current one is
    /// attached and was active since then (`guard_condition`); what happens in a session that
    /// shows another window is not counted. Every session is asked, so a grouped session, or a
    /// window linked into another, counts for its own clients.
    ///
    /// tmux has no client's last keystroke in a pane's formats. What it has is `session_activity`,
    /// the last time anything happened in the session (a key of any of its clients, a window
    /// chosen): stricter than the client's own `client_activity` the row was judged by, so a
    /// client idle at the window while another of the same session types is left alone
    /// (`attended`). What it cannot say is where the keys went before the window was changed:
    /// a line half typed in a window the person has left is not seen here. On a tmux without
    /// `session_activity` (older than 3.1) an attached session is always left alone: an empty
    /// activity is refused, not read as an old one. Where tmux does not loop over sessions,
    /// windows and panes (`#{S:}`), the pane's session is asked as a whole, as before.
    ///
    /// The comparison is tmux's `<=` on two moments as epoch seconds. Both have ten digits
    /// until 2286, so they sort the same way read as numbers or as a string of digits.
    pub idle_since: u64,
    /// The pane's process as the last reading of the tree named it (`comm`).
    pub comm: String,
}

/// Whether a send's keys went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    Typed,
    /// The guard did not hold at that instant; nothing was typed.
    Refused,
}

/// One key press of the wake (`Tmux::send_keys`), each its own tmux run: Claude Code takes
/// text and an Enter that arrive in one burst for a paste and swallows the Enter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keys<'a> {
    /// `C-u`: clears the line of the input box the cursor is on.
    ClearLine,
    /// `-l -- <text>`: the text as typed, with no Enter.
    Literal(&'a str),
    /// `Enter`, alone.
    Enter,
}

/// What the one command says on each side of the guard.
pub const TYPED: &str = "claudecat-typed";
pub const REFUSED: &str = "claudecat-refused";

/// `s` as one word of a tmux command string: in single quotes, and each quote of its own as
/// `'\''`, which tmux reads as the shell does. A `;`, `#`, `{` or `$` inside is nobody's.
pub fn tmux_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The format `if-shell -F` is given: true only while the pane is as it was read, is nobody's to
/// use, and is a shell the line is written for. tmux's comparisons and conjunctions take their
/// two sides between commas.
pub fn guard_condition(guard: &Guard, pane_id: &str) -> String {
    let same = |what: &str, value: &str| format!("#{{==:#{{{what}}},{value}}}");
    let and = |all: String, term: String| format!("#{{&&:{all},{term}}}");
    // an activity that cannot be read is not an old one: without the first term an empty one
    // compared as 0 and let the keys go into an attached session. The wake's own presses do
    // not move it: `session_activity` does not change on `send-keys` or on the pane's output,
    // only `window_activity` does (measured on a real tmux), so the guard does not refuse the
    // second press of a wake after its first
    let idle = format!(
        "#{{&&:#{{!=:#{{session_activity}},}},#{{<=:#{{session_activity}},{}}}}}",
        // tmux counts in signed 64 bits: a moment beyond them is any moment at all
        i64::try_from(guard.idle_since).unwrap_or(i64::MAX / 2)
    );
    let here = same("pane_id", pane_id);
    // one `y` for each place the pane is listed: nothing where tmux cannot loop
    let found = format!("#{{S:#{{W:#{{P:#{{?{here},y,}}}}}}}}");
    // one `x` for each attached session that shows the pane's window and was active since
    let used = format!(
        "#{{S:#{{?#{{!=:#{{session_attached}},0}},#{{W:#{{?window_active,#{{P:#{{?{here},#{{?{idle},,x}},}}}},}}}},}}}}"
    );
    let whole_session = format!("#{{||:{},{idle}}}", same("session_attached", "0"));
    let mut terms = vec![
        same("pane_in_mode", "0"),
        same("pane_dead", "0"),
        same("pane_pid", &guard.pane_pid.to_string()),
        format!("#{{?#{{!=:{found},}},#{{==:{used},}},{whole_session}}}"),
    ];
    if cfg!(target_os = "linux") {
        // `pane_current_command` is tmux's name for the process in front of the pane, which on
        // Linux it reads from /proc. For a pane at its prompt it is the shell's `comm` (`sh`,
        // `bash`, `zsh` for a login shell, whatever argv[0] says; measured on tmux 3.4). It has
        // to be exactly the one the tree read: a job whose process is a shell too (a subshell, a
        // script, `bash` typed into zsh) is another name, where any shell's name let it pass.
        terms.push(same("pane_current_command", &guard.comm));
    }
    terms
        .into_iter()
        .rev()
        .reduce(|all, term| and(term, all))
        .unwrap_or_default()
}

pub trait Tmux {
    /// Only synthetic tmux implementations lack a server inventory.
    #[cfg(test)]
    fn inbox_inventory(&self, _session: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    #[cfg(not(test))]
    fn inbox_inventory(&self, session: &str) -> Result<Option<String>, String>;

    /// Whether this is tmux's default socket. Only there can the socket be lost (4.1 step 4.2).
    fn is_default_socket(&self) -> bool;
    /// The server's pid; `None` when no server answers on the socket. Asking starts none.
    fn server_pid(&self) -> Result<Option<u32>, String>;
    fn panes(&self) -> Result<Vec<Pane>, String>;
    fn clients(&self) -> Result<Vec<Client>, String>;
    /// `new-session -d -s <session> -c <dir>`. May start a server, so it runs in a scope. The
    /// session's first window keeps its name (`automatic-rename` off).
    fn start_session(&self, session: &str, dir: &str) -> Result<(), String>;
    /// `new-window -d -t <$id> -n <window> -c <dir>`, in a scope; the window keeps its name.
    fn new_window(&self, session_id: &str, window: &str, dir: &str) -> Result<(), String>;
    /// `rename-window -t <@id> <window>`; the window keeps its name (`automatic-rename` off).
    /// A tmux that cannot rename it says so: the default.
    fn rename_window(&self, _window_id: &str, _window: &str) -> Result<(), String> {
        Err("rename-window is not supported".to_owned())
    }
    /// `send-keys -t <%id> -l -- '<line>'`, then `Enter`, in one tmux command that tmux runs
    /// only while `guard` holds at that instant. `Ok(Refused)`: nothing was typed.
    fn send(&self, pane_id: &str, line: &str, guard: &Guard) -> Result<Sent, String>;
    /// One press of `keys` in the pane, in one tmux command that tmux runs only while `guard`
    /// holds at that instant (as `send`). `Ok(Refused)`: nothing was pressed.
    fn send_keys(&self, pane_id: &str, keys: Keys, guard: &Guard) -> Result<Sent, String>;
    /// `capture-pane -p -e -t <pane>`: the screen as text, with the escape sequences that say
    /// what is dim or coloured (the input box's placeholder is grey).
    fn capture(&self, pane_id: &str) -> Result<String, String>;
    /// Set or unset `@claudecat-hold` on a session.
    fn set_hold(&self, session_id: &str, on: bool) -> Result<(), String>;
    fn kill_session(&self, session: &str) -> Result<(), String>;
    /// Every pane and every client, for the report (4.7): within `budget` altogether. With no
    /// server at all: nothing, which is an answer.
    fn report_view(&self, _budget: Duration) -> Result<(Vec<Pane>, Vec<Client>), String> {
        Ok((self.panes()?, self.clients()?))
    }
}

/// Runs a tmux command that could start a server, outside the cgroup of the caller.
pub trait ScopeRunner: Send + Sync {
    /// Run `<program> <socket…> <args…>`. `Err` when it could not be run that way or failed:
    /// there is no falling back to running it directly.
    fn run_tmux(&self, program: &str, socket: &[String], args: &[&str]) -> Result<(), String>;
}

fn run_scoped(
    runner: &Path,
    scope: &[&str],
    program: &str,
    socket: &[String],
    args: &[&str],
) -> Result<(), String> {
    let mut command = Command::new(runner);
    command
        .args(scope)
        .arg(program)
        .args(socket)
        .args(args)
        .stdin(Stdio::null());
    let output: Output = command
        .output()
        .map_err(|e| format!("cannot run {} ({runner:?}): {e}", scope.join(" ")))?;
    if output.status.success() {
        return Ok(());
    }
    let said = printable(String::from_utf8_lossy(&output.stderr).trim());
    Err(format!(
        "{} {} {program} failed ({}): {said}",
        runner.display(),
        scope.join(" "),
        output.status
    ))
}

/// `systemd-run --user --scope tmux …`: the server lands in a scope of its own, which the end
/// of a `Type=oneshot` unit does not kill.
pub struct SystemdScope {
    pub program: PathBuf,
}

impl ScopeRunner for SystemdScope {
    fn run_tmux(&self, program: &str, socket: &[String], args: &[&str]) -> Result<(), String> {
        run_scoped(&self.program, &["--user", "--scope"], program, socket, args)
    }
}

/// Only for a machine without systemd at all.
pub struct DirectScope;

impl ScopeRunner for DirectScope {
    fn run_tmux(&self, program: &str, socket: &[String], args: &[&str]) -> Result<(), String> {
        let mut command = Command::new(program);
        command.args(socket).args(args).stdin(Stdio::null());
        command
            .status()
            .map_err(|e| format!("cannot run {program}: {e}"))
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("tmux {} failed ({status})", args[0]))
                }
            })
    }
}

/// Whether the machine has systemd, and where its boot has got to.
pub trait Systemd {
    /// systemd is booted here (`/run/systemd/system` is there): what a tmux server is started
    /// through is then `systemd-run`, and nothing else.
    fn present(&self) -> bool;
    /// The user's manager answers `systemctl --user`: what `systemd-run --user` needs.
    fn user_manager(&self) -> Result<bool, String>;
    /// `systemd-tmpfiles-setup.service` is active. Where there is no `systemctl` to ask: not.
    fn tmpfiles_active(&self) -> Result<bool, String>;
}

/// The machine's systemd: `systemctl` on PATH, and `root` is `/run`, under which `systemd/system`
/// is a directory for as long as systemd is booted (what sd_booted(3) looks at).
pub struct SystemdHost {
    pub systemctl: PathBuf,
    pub root: PathBuf,
}

impl SystemdHost {
    pub fn new(systemctl: PathBuf, root: PathBuf) -> SystemdHost {
        SystemdHost { systemctl, root }
    }

    fn systemctl(&self, args: &[&str]) -> Result<bool, String> {
        Command::new(&self.systemctl)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .map_err(|e| format!("cannot run {}: {e}", self.systemctl.display()))
    }
}

impl Systemd for SystemdHost {
    fn present(&self) -> bool {
        self.root.join("systemd/system").is_dir()
    }

    fn user_manager(&self) -> Result<bool, String> {
        self.systemctl(&["--user", "show-environment"])
    }

    fn tmpfiles_active(&self) -> Result<bool, String> {
        Ok(self
            .systemctl(&["is-active", "systemd-tmpfiles-setup.service"])
            .unwrap_or(false))
    }
}

/// `tmux`'s command line: the socket (`-L x` in tests, nothing for the default socket), then
/// the command.
pub fn tmux_args(socket: &[String], args: &[&str]) -> Vec<String> {
    socket
        .iter()
        .map(String::as_str)
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect()
}

/// Wait for `child`, at most `budget`. On timeout the child is killed and reaped, and `Err`
/// says so: the caller never leaves it running.
pub fn wait_with_timeout(child: &mut Child, budget: Duration) -> Result<(), String> {
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(e) => return Err(format!("cannot wait for the child: {e}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "timed out after {} ms; the child was killed",
                budget.as_millis()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// How a bounded run ended. `NotFound` is told apart from the rest because a program that is not
/// there says something different from one that was there and could not be read: the fleet tools
/// probe reports the first as the binary being absent, and the second as a probe that failed.
#[derive(Clone, Debug)]
pub enum BoundedOutcome {
    /// The program ran: its exit status, and what it wrote to stdout (capped; stderr is dropped).
    Ran(std::process::ExitStatus, String),
    /// The program could not be found on the PATH.
    NotFound,
    /// The program could not be started for another reason, timed out, or could not be waited for.
    Failed,
}

/// The most of a bounded run's stdout that is kept: 64 KiB. Named, and computed apart from the
/// room left, since `64 * 1024usize.saturating_sub(len)` reads as `64 * (1024 - len)` and kept
/// only the first read of the pipe (a `wsl-keepalive status` answer was cut at 4864 bytes).
pub const BOUNDED_STDOUT_CAP: usize = 64 * 1024;

/// The most of a bounded run's stderr that is kept, where a caller asks for it: 8 KiB, named
/// apart from the stdout cap. Kept stderr is a message, not a list -- a few KiB of it is the
/// whole of tmux's no-server words -- and more than the cap is drained and dropped, as stdout
/// is, so the child is never blocked on a full pipe.
pub const BOUNDED_STDERR_CAP: usize = 8 * 1024;

/// How the one bounded runner ended, before a caller shapes it into its own outcome: the
/// program ran (its exit status, stdout and, where it was asked for, stderr, and whether
/// stdout was cut at its cap), was not found, or failed, timed out, or could not be waited
/// for.
enum BoundedInner {
    Ran(std::process::ExitStatus, String, String, bool),
    NotFound,
    Failed,
}

/// The one bounded runner behind `run_bounded` and `run_bounded_with_stderr`: run `program`
/// with `args` (an argv array, never a shell), taking at most `budget`. Stdin is null and
/// stdout is piped and capped at `stdout_cap` (more is drained and dropped, so the
/// child is never blocked on a full pipe); stderr is null, unless `keep_stderr`, where it is
/// piped and capped at [`BOUNDED_STDERR_CAP`] the same way. The child runs in a process group
/// of its own and the whole group is killed past the budget, as the patrol kills its children,
/// so nothing it started is left behind, and every pipe there is has to have come to its end
/// by the deadline, or the run is `Failed` and nothing it wrote is used.
fn run_bounded_inner(
    program: &str,
    args: &[&str],
    budget: Duration,
    keep_stderr: bool,
    path: Option<&std::ffi::OsStr>,
    stdout_cap: usize,
) -> BoundedInner {
    use std::os::unix::process::CommandExt;
    if budget.is_zero() {
        return BoundedInner::Failed;
    }
    let began = Instant::now();
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if keep_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .process_group(0);
    // A caller that resolved `program` to a file in a bin directory the collector's PATH has
    // not (an nvm shim whose `#!/usr/bin/env node` lives beside it) puts that directory first
    // on the child's PATH here; with no override the child inherits this process's PATH.
    if let Some(path) = path {
        command.env("PATH", path);
    }
    // wrangler writes a log file per run, `--version` too: asked every minute, they pile up.
    if std::path::Path::new(program).file_name() == Some("wrangler".as_ref()) {
        command.env("WRANGLER_WRITE_LOGS", "false");
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BoundedInner::NotFound,
        Err(_) => return BoundedInner::Failed,
    };
    // A capped pump on a thread of its own, per pipe there is: a grandchild that inherited a
    // pipe would hold a plain read open past the child's death, so the reads, like the wait,
    // are bounded by the budget. What is past a pipe's cap is drained and dropped.
    let pump = |pipe: Box<dyn Read + Send>, cap: usize| {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let mine = Arc::clone(&buffer);
        let (done, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut pipe = pipe;
            let mut chunk = [0u8; 8192];
            // told as soon as any byte is dropped at the cap: what was kept is then a
            // prefix of what was written, whole nowhere past it
            let mut cut = false;
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut kept = mine.lock().unwrap();
                        let room = cap.saturating_sub(kept.len());
                        let taken = n.min(room);
                        kept.extend_from_slice(&chunk[..taken]);
                        cut |= taken < n;
                    }
                }
            }
            let _ = done.send(cut);
        });
        (buffer, told)
    };
    let out_pump = child
        .stdout
        .take()
        .map(|pipe| pump(Box::new(pipe), stdout_cap));
    let err_pump = if keep_stderr {
        child
            .stderr
            .take()
            .map(|pipe| pump(Box::new(pipe), BOUNDED_STDERR_CAP))
    } else {
        None
    };
    let kill_group = |child: &mut Child| {
        if let Ok(pid) = i32::try_from(child.id()) {
            if pid > 0 {
                // SAFETY: `kill(2)` takes a process group and a signal; the child was started in
                // a group of its own (`process_group(0)`), whose id is its pid.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                kill_group(&mut child);
                return BoundedInner::Failed;
            }
        }
        if began.elapsed() >= budget {
            kill_group(&mut child);
            return BoundedInner::Failed;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // Every pipe there is has to have come to its end by the deadline, as in `within`: what a
    // child of the child's wrote is not known to be whole until the pipe closes, so none of it
    // is used. A pipe that could not be taken is one that never came to an end.
    let read = |buffer: &Arc<Mutex<Vec<u8>>>| {
        String::from_utf8_lossy(&buffer.lock().unwrap()).into_owned()
    };
    let (out, out_cut) = match &out_pump {
        Some((buffer, done)) => match done.recv_timeout(budget.saturating_sub(began.elapsed())) {
            Ok(cut) => (read(buffer), cut),
            Err(_) => {
                kill_group(&mut child);
                return BoundedInner::Failed;
            }
        },
        _ => {
            kill_group(&mut child);
            return BoundedInner::Failed;
        }
    };
    let err = if keep_stderr {
        match &err_pump {
            Some((buffer, done))
                if done
                    .recv_timeout(budget.saturating_sub(began.elapsed()))
                    .is_ok() =>
            {
                read(buffer)
            }
            _ => {
                kill_group(&mut child);
                return BoundedInner::Failed;
            }
        }
    } else {
        String::new()
    };
    BoundedInner::Ran(status, out, err, out_cut)
}

/// Run `program` with `args` (an argv array, never a shell), taking at most `budget`. Stdin and
/// stderr are null, stdout is piped and capped at 64 KiB (more is drained and dropped, so the
/// child is never blocked on a full pipe). The child runs in a process group of its own and the
/// whole group is killed past the budget, as the patrol kills its children, so nothing it started
/// is left behind.
pub fn run_bounded(program: &str, args: &[&str], budget: Duration) -> BoundedOutcome {
    run_bounded_capped(program, args, budget, BOUNDED_STDOUT_CAP)
}

/// [`run_bounded`] with another cap on stdout, for an answer that can be longer and is of no use
/// cut.
pub fn run_bounded_capped(
    program: &str,
    args: &[&str],
    budget: Duration,
    stdout_cap: usize,
) -> BoundedOutcome {
    match run_bounded_inner(program, args, budget, false, None, stdout_cap) {
        BoundedInner::Ran(status, out, _, _) => BoundedOutcome::Ran(status, out),
        BoundedInner::NotFound => BoundedOutcome::NotFound,
        BoundedInner::Failed => BoundedOutcome::Failed,
    }
}

/// [`run_bounded`] with the child's `PATH` replaced by `path`: for a resolved program that is a
/// shim (`#!/usr/bin/env node`) whose interpreter sits in its own bin directory, which the PATH
/// in effect for this process does not name -- the run then finds it there first.
pub fn run_bounded_with_path(
    program: &str,
    args: &[&str],
    budget: Duration,
    path: &std::ffi::OsStr,
) -> BoundedOutcome {
    match run_bounded_inner(program, args, budget, false, Some(path), BOUNDED_STDOUT_CAP) {
        BoundedInner::Ran(status, out, _, _) => BoundedOutcome::Ran(status, out),
        BoundedInner::NotFound => BoundedOutcome::NotFound,
        BoundedInner::Failed => BoundedOutcome::Failed,
    }
}

/// Run `program` with `args` within `budget`, keeping stderr as well as stdout: stdout capped
/// at [`BOUNDED_STDOUT_CAP`] and stderr at [`BOUNDED_STDERR_CAP`] (more on either is drained
/// and dropped, so the child is never blocked on a full pipe). `Some((status, stdout, stderr,
/// cut))` where the program ran and both pipes came to an end within the budget, `None` where
/// it could not be found or started, timed out, or a pipe was still open at the deadline -- in
/// every such case nothing it wrote is used. `cut` is told where stdout lost bytes past its
/// cap: what was kept is then a prefix, never the whole of what was written, at a line end as
/// much as inside a line. The pane list runs this way: tmux's no-server words are on stderr,
/// and dropped stderr cannot tell them from a failure -- and a pane list cut at the cap must
/// not be read as the whole list.
pub fn run_bounded_with_stderr(
    program: &str,
    args: &[&str],
    budget: Duration,
) -> Option<(std::process::ExitStatus, String, String, bool)> {
    match run_bounded_inner(program, args, budget, true, None, BOUNDED_STDOUT_CAP) {
        BoundedInner::Ran(status, out, err, cut) => Some((status, out, err, cut)),
        _ => None,
    }
}

/// The pid of the tmux child a listing waits for, so that a report past its deadline kills it.
#[derive(Clone, Default)]
pub struct ChildWatch(std::sync::Arc<std::sync::Mutex<Option<u32>>>);

impl ChildWatch {
    pub fn new() -> ChildWatch {
        ChildWatch::default()
    }

    fn set(&self, pid: Option<u32>) {
        *self.0.lock().unwrap() = pid;
    }

    /// Kills the child, if one is still noted: a listing past its deadline is not left running.
    pub fn kill(&self) -> bool {
        let Some(pid) = self.0.lock().unwrap().take() else {
            return false;
        };
        // SAFETY: `kill(2)` takes a pid and a signal; it has no other precondition.
        unsafe { libc::kill(i32::try_from(pid).unwrap_or(-1), libc::SIGKILL) == 0 }
    }
}

/// A pipe read on a thread of its own, as what it gives comes: what was read is everyone's to
/// take at any moment (a `read_to_end` would give nothing until the last writer closed it), and
/// the thread says when it is done.
fn pump(pipe: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, std::sync::mpsc::Receiver<()>) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let mine = Arc::clone(&buffer);
    let (done, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut pipe = pipe;
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => mine.lock().unwrap().extend_from_slice(&chunk[..n]),
            }
        }
        let _ = done.send(());
    });
    (buffer, told)
}

pub struct RealTmux<'a> {
    pub program: PathBuf,
    pub socket: Vec<String>,
    pub scope: &'a dyn ScopeRunner,
    pub child: ChildWatch,
}

/// `work`, with one deadline over all of it: the report's reading of tmux and of the processes
/// is not more than its budget, whatever inside it hangs. A tmux still running when the deadline
/// passes is killed (`child` holds its pid), and `Err` says that nothing could be told: never a
/// late or a partial report.
pub fn within_deadline<T: Send + 'static>(
    work: std::thread::JoinHandle<T>,
    child: &ChildWatch,
    budget: Duration,
) -> Result<T, String> {
    let began = Instant::now();
    while !work.is_finished() {
        if began.elapsed() >= budget {
            child.kill();
            return Err(format!(
                "not told within {} s: the report's tmux was stopped",
                budget.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    work.join()
        .map_err(|_| "the report's thread stopped with a panic".to_owned())
}

impl RealTmux<'_> {
    fn args(&self, args: &[&str]) -> Vec<String> {
        tmux_args(&self.socket, args)
    }

    fn run(&self, args: &[&str]) -> Result<Output, String> {
        Command::new(&self.program)
            .args(self.args(args))
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run tmux ({}): {e}", self.program.display()))
    }

    /// `list-panes` once per field, in one tmux run.
    fn listing(&self) -> Vec<&'static str> {
        let mut args = vec!["list-panes", "-a", "-F", PANE_TOKENS];
        for field in PANE_FIELDS {
            args.extend([";", "list-panes", "-a", "-F", field]);
        }
        args
    }

    /// Run tmux and collect what it wrote, taking at most `budget`.
    fn within(&self, args: &[&str], budget: Duration) -> Result<Output, String> {
        let began = Instant::now();
        let mut command = Command::new(&self.program);
        command
            .args(self.args(args))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot run tmux ({}): {e}", self.program.display()))?;
        self.child.set(Some(child.id()));
        let (out, err) = (child.stdout.take(), child.stderr.take());
        // Each pipe on a thread of its own, and waited for only until the deadline: a child of
        // tmux's that inherited the pipe (it forked and left) would hold a plain read open long
        // past it. The threads end when the pipe does; they hold nothing but the pipe.
        let (stdout, out_done) = pump(out.unwrap());
        let (stderr, err_done) = pump(err.unwrap());
        let waited = wait_with_timeout(&mut child, budget.saturating_sub(began.elapsed()));
        self.child.set(None);
        let status = child.wait().map_err(|e| format!("tmux: {e}"))?;
        waited?;
        let left = || budget.saturating_sub(began.elapsed());
        // Both pipes have to have come to their end by the deadline. A child of tmux's that
        // inherited one and did not close it may be writing still, so what came is not known
        // to be whole: none of it is used. (It used to be, which made half a report.)
        let closed = |told| matches!(told, Ok(()));
        if !(closed(out_done.recv_timeout(left())) && closed(err_done.recv_timeout(left()))) {
            return Err(format!(
                "tmux did not finish writing within {} ms: a pipe it wrote to is still open, so what came is not known to be whole and none of it is used",
                budget.as_millis()
            ));
        }
        let read = |buffer: &Arc<Mutex<Vec<u8>>>| buffer.lock().unwrap().clone();
        Ok(Output {
            status,
            stdout: read(&stdout),
            stderr: read(&stderr),
        })
    }

    /// stdout of a listing; `None` when there is nothing to list — no server there, or one that
    /// has no session yet — which is an answer.
    fn listed(&self, output: Output, what: &str) -> Result<Option<String>, String> {
        let said = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
        }
        // tmux's own words for a socket nothing listens on, and for a server with no session
        // (as one is while a boot script or a restore is still filling it)
        if said.contains("no server running")
            || said.contains("error connecting")
            || said.contains("no current target")
            || said.contains("no sessions")
        {
            return Ok(None);
        }
        Err(format!(
            "tmux {what} failed ({}): {}",
            output.status,
            printable(said.trim())
        ))
    }

    /// stdout on success; stderr, made printable, on failure.
    fn checked(&self, args: &[&str]) -> Result<String, String> {
        let output = self.run(args)?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(format!(
            "tmux {} failed ({}): {}",
            args[0],
            output.status,
            printable(String::from_utf8_lossy(&output.stderr).trim())
        ))
    }

    fn pin_window_name(&self, window_id: &str) -> Result<(), String> {
        self.checked(&[
            "set-window-option",
            "-t",
            window_id,
            "automatic-rename",
            "off",
        ])
        .map(|_| ())
    }

    /// The one window of `target` (a session) called `window`; `None` when there is no such one.
    fn window_named(&self, target: &str, window: &str) -> Result<Option<String>, String> {
        let listed = self.checked(&[
            "list-windows",
            "-t",
            target,
            "-F",
            "#{window_id} #{window_name}",
        ])?;
        Ok(listed
            .lines()
            .filter_map(|l| l.split_once(' '))
            .find(|(_, name)| *name == window)
            .map(|(id, _)| id.to_owned()))
    }
}

impl Tmux for RealTmux<'_> {
    fn inbox_inventory(&self, session: &str) -> Result<Option<String>, String> {
        let out = self.run(&[
            "list-panes",
            "-s",
            "-t",
            &format!("={session}"),
            "-F",
            crate::fleet_inbox::route::FORMAT,
        ])?;
        if !out.status.success() {
            return Err("tmux session unavailable".into());
        }
        String::from_utf8(out.stdout)
            .map(Some)
            .map_err(|_| "invalid tmux inventory".into())
    }

    fn is_default_socket(&self) -> bool {
        self.socket.is_empty()
    }

    fn server_pid(&self) -> Result<Option<u32>, String> {
        // display-message needs a server; it does not start one
        match self.run(&["display-message", "-p", "#{pid}"]) {
            Ok(output) if output.status.success() => {
                let pid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                pid.parse()
                    .map(Some)
                    .map_err(|_| format!("tmux did not tell its server's pid: {pid:?}"))
            }
            Ok(_) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Every pane. No server on the socket, or a server with no session, is no panes, not an error: an ensure that is not
    /// `--boot` has to be able to make the first server (a socket whose server is running and
    /// does not answer is the loss 4.1 step 4.2 stops on, and `prepare` looks for that).
    fn panes(&self) -> Result<Vec<Pane>, String> {
        match self.listed(self.run(&self.listing())?, "list-panes")? {
            Some(text) => parse_panes(&text),
            None => Ok(Vec::new()),
        }
    }

    fn clients(&self) -> Result<Vec<Client>, String> {
        match self.listed(
            self.run(&["list-clients", "-F", CLIENT_FORMAT])?,
            "list-clients",
        )? {
            Some(text) => parse_clients(&text),
            None => Ok(Vec::new()),
        }
    }

    fn start_session(&self, session: &str, dir: &str) -> Result<(), String> {
        let target = format!("={session}");
        self.scope.run_tmux(
            &self.program.to_string_lossy(),
            &self.socket,
            &["new-session", "-d", "-s", session, "-c", dir],
        )?;
        // Claude not running yet would have the window renamed after the shell, and the next
        // ensure would open a second one: the first window keeps its name.
        let listed = self.checked(&["list-windows", "-t", &target, "-F", "#{window_id}"])?;
        let first = listed
            .lines()
            .next()
            .filter(|id| is_id(id, '@'))
            .ok_or_else(|| format!("session {session} has no window to keep its name"))?;
        self.pin_window_name(first)
    }

    fn new_window(&self, session_id: &str, window: &str, dir: &str) -> Result<(), String> {
        self.scope.run_tmux(
            &self.program.to_string_lossy(),
            &self.socket,
            &[
                "new-window",
                "-d",
                "-t",
                session_id,
                "-n",
                window,
                "-c",
                dir,
            ],
        )?;
        let created = self
            .window_named(session_id, window)?
            .ok_or_else(|| format!("the new window `{window}` is not in session {session_id}"))?;
        self.pin_window_name(&created)
    }

    fn rename_window(&self, window_id: &str, window: &str) -> Result<(), String> {
        self.checked(&["rename-window", "-t", window_id, window])
            .map(|_| ())?;
        self.pin_window_name(window_id)
    }

    fn send(&self, pane_id: &str, line: &str, guard: &Guard) -> Result<Sent, String> {
        // one tmux run: the guard is tmux's own, read when the keys go, not a moment before.
        // The line is one word of tmux's command string (`tmux_quote`), so a `;`, `#`, `{`, `$`
        // or quote of its own is nothing to tmux; `;` and not `&&`, which tmux reads as a word
        // here. What tmux then says decides whether the keys went.
        let keys = format!(
            "send-keys -t {pane_id} -l -- {} ; send-keys -t {pane_id} Enter ; display-message -p {TYPED}",
            tmux_quote(line)
        );
        let said = self.checked(&[
            "if-shell",
            "-F",
            "-t",
            pane_id,
            &guard_condition(guard, pane_id),
            &keys,
            &format!("display-message -p {REFUSED}"),
        ])?;
        match said.trim() {
            TYPED => Ok(Sent::Typed),
            REFUSED => Ok(Sent::Refused),
            other => Err(format!(
                "tmux did not say whether the keys went: {}",
                printable(other)
            )),
        }
    }

    fn send_keys(&self, pane_id: &str, keys: Keys, guard: &Guard) -> Result<Sent, String> {
        // as `send`: tmux's own guard at the instant of the keys, the text one word of the command
        let press = match keys {
            Keys::ClearLine => format!("send-keys -t {pane_id} C-u"),
            Keys::Literal(text) => format!("send-keys -t {pane_id} -l -- {}", tmux_quote(text)),
            Keys::Enter => format!("send-keys -t {pane_id} Enter"),
        };
        let said = self.checked(&[
            "if-shell",
            "-F",
            "-t",
            pane_id,
            &guard_condition(guard, pane_id),
            &format!("{press} ; display-message -p {TYPED}"),
            &format!("display-message -p {REFUSED}"),
        ])?;
        match said.trim() {
            TYPED => Ok(Sent::Typed),
            REFUSED => Ok(Sent::Refused),
            other => Err(format!(
                "tmux did not say whether the keys went: {}",
                printable(other)
            )),
        }
    }

    fn capture(&self, pane_id: &str) -> Result<String, String> {
        self.checked(&["capture-pane", "-p", "-e", "-t", pane_id])
    }

    fn set_hold(&self, session_id: &str, on: bool) -> Result<(), String> {
        if on {
            self.checked(&["set-option", "-t", session_id, "@claudecat-hold", "on"])
                .map(|_| ())
        } else {
            self.checked(&["set-option", "-t", session_id, "-u", "@claudecat-hold"])
                .map(|_| ())
        }
    }

    fn kill_session(&self, session: &str) -> Result<(), String> {
        self.checked(&["kill-session", "-t", &format!("={session}")])
            .map(|_| ())
    }

    fn report_view(&self, budget: Duration) -> Result<(Vec<Pane>, Vec<Client>), String> {
        let began = Instant::now();
        let Some(panes) = self.listed(self.within(&self.listing(), budget)?, "list-panes")? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let rest = budget.saturating_sub(began.elapsed());
        let clients = match self.listed(
            self.within(&["list-clients", "-F", CLIENT_FORMAT], rest)?,
            "list-clients",
        )? {
            Some(text) => parse_clients(&text)?,
            None => Vec::new(),
        };
        Ok((parse_panes(&panes)?, clients))
    }
}

/// For tests: a program that is a shell script, mode 755. It is written by a child process,
/// never by this one: a child that a parallel test forks in the meantime would inherit the
/// file open for writing until it execs, and exec'ing a file that is open for writing fails
/// with `Text file busy`.
/// For tests of other modules too: a program that appends its argv, one per line, then `---`, to
/// `record`, and exits 0.
#[cfg(test)]
pub(crate) fn write_program_to(record: &Path) -> PathBuf {
    let path = record.with_extension("program");
    write_program(
        &path,
        &format!(
            "#!/bin/sh\nR={}\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"$R\"; done\nprintf -- '---\\n' >> \"$R\"\n",
            crate::fleet_sessions::quote(&record.to_string_lossy())
        ),
    );
    path
}

#[cfg(test)]
pub(crate) fn write_program(path: &Path, script: &str) {
    use std::io::Write;
    let mut child = Command::new("sh")
        .args(["-c", "umask 022; cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// What one tmux run writes for panes given in the struct's order of fields.
    fn listed(panes: &[[&str; 12]]) -> String {
        let mut out = String::new();
        for p in panes {
            out.push_str(&[p[0], p[2], p[3], p[4], p[5], p[6], p[7], p[9], p[10]].join(" "));
            out.push('\n');
        }
        for index in [1, 8, 11] {
            for p in panes {
                out.push_str(p[index]);
                out.push('\n');
            }
        }
        out
    }

    #[test]
    fn wrangler_alone_is_run_with_its_own_log_file_off() {
        let dir = tempfile::tempdir().unwrap();
        let told = |name: &str| {
            let program = dir.path().join(name);
            write_program(
                &program,
                "#!/bin/sh\necho \"${WRANGLER_WRITE_LOGS-unset}\"\n",
            );
            let program = program.to_string_lossy().into_owned();
            let budget = Duration::from_secs(10);
            let path = std::ffi::OsStr::new("/usr/bin:/bin");
            [
                run_bounded(&program, &["--version"], budget),
                run_bounded_with_path(&program, &["--version"], budget, path),
            ]
            .map(|outcome| match outcome {
                BoundedOutcome::Ran(_, out) => out.trim().to_owned(),
                other => panic!("{other:?}"),
            })
        };
        assert_eq!(told("wrangler"), ["false", "false"]);
        // another tool's environment is what it was
        let inherited = std::env::var("WRANGLER_WRITE_LOGS").unwrap_or_else(|_| "unset".into());
        assert_eq!(told("codex"), [inherited.clone(), inherited]);
    }

    #[test]
    fn panes_are_parsed_by_id_and_every_other_shape_is_an_error() {
        let first = [
            "$0", "bsr", "@0", "%0", "1234", "0", "0", "1", "", "0", "1", "zsh",
        ];
        let second = [
            "$1",
            "other session",
            "@3",
            "%5",
            "99",
            "1",
            "1",
            "0",
            "on",
            "3",
            "0",
            "we\\037ird",
        ];
        let panes = parse_panes(&listed(&[first, second])).unwrap();
        assert_eq!(
            panes[0],
            Pane {
                session: "bsr".to_owned(),
                session_id: "$0".to_owned(),
                window_id: "@0".to_owned(),
                pane_id: "%0".to_owned(),
                pane_pid: 1234,
                in_mode: false,
                dead: false,
                attached: 1,
                held: false,
                window_index: 0,
                active: true,
                window: "zsh".to_owned(),
            }
        );
        assert_eq!(
            (
                panes[1].session.as_str(),
                panes[1].in_mode,
                panes[1].dead,
                panes[1].held,
                panes[1].attached,
                panes[1].window_index,
                panes[1].active,
                panes[1].window.as_str()
            ),
            ("other session", true, true, true, 0, 3, false, "we\\037ird")
        );
        assert!(parse_panes("").unwrap().is_empty());
        for (i, value) in [
            (0, "s"),
            (2, "{last}"),
            (2, ""),
            (4, "x"),
            (4, "-1"),
            (5, "2"),
            (6, "n"),
            (7, "n"),
            (9, "base"),
            (10, "2"),
        ] {
            let mut bad = first;
            bad[i] = value;
            let err = match parse_panes(&listed(&[bad])) {
                Err(err) => err,
                Ok(panes) => panic!("{i}={value:?} was accepted: {panes:?}"),
            };
            assert!(!err.is_empty(), "{i}={value:?}");
        }
        // not one line per pane and per field
        let whole = listed(&[first, second]);
        let short: String = whole.lines().take(7).collect::<Vec<_>>().join("\n");
        assert!(parse_panes(&short).is_err(), "{short:?}");
    }

    #[test]
    fn clients_are_parsed_with_their_last_activity() {
        let out =
            "1764700000 @1 bsr\n1764700001 @12 other session\n1764700002  \n1764700003 @x bsr\n";
        let client = |session: &str, activity, window: Option<&str>| Client {
            session: session.to_owned(),
            activity,
            window_id: window.map(str::to_owned),
        };
        assert_eq!(
            parse_clients(out).unwrap(),
            vec![
                client("bsr", 1_764_700_000, Some("@1")),
                client("other session", 1_764_700_001, Some("@12")),
                // a window tmux did not say is not a window that is someone else's
                client("", 1_764_700_002, None),
                // nor is one that is no window id
                client("bsr", 1_764_700_003, None),
            ]
        );
        assert!(parse_clients("").unwrap().is_empty());
        for bad in ["x @1 bsr", "12x @1 bsr", "yesterday"] {
            assert!(parse_clients(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn somebody_uses_a_window_only_while_a_client_looks_at_it_and_was_active() {
        let client = |session: &str, window: Option<&str>, activity| {
            [Client {
                session: session.to_owned(),
                activity,
                window_id: window.map(str::to_owned),
            }]
        };
        let used = |c: &[Client]| attended(c, "bsr", "@2", 1000, 900);
        assert!(used(&client("bsr", Some("@2"), 101)));
        // a grouped session's client at the same window
        assert!(used(&client("grp", Some("@2"), 101)));
        // the same session, another window
        assert!(!used(&client("bsr", Some("@1"), 1000)));
        // idle for the whole window
        assert!(!used(&client("bsr", Some("@2"), 100)));
        // its window not told: any window of its session, and of no other
        assert!(used(&client("bsr", None, 1000)));
        assert!(!used(&client("other", None, 1000)));
    }

    #[test]
    fn the_command_line_puts_the_socket_first() {
        let socket: Vec<String> = ["-L", "private"].map(str::to_owned).to_vec();
        assert_eq!(
            tmux_args(&socket, &["list-panes", "-a"]),
            vec!["-L", "private", "list-panes", "-a"]
        );
        assert_eq!(tmux_args(&[], &["kill-server"]), vec!["kill-server"]);
    }

    #[test]
    fn a_command_that_overruns_its_budget_is_killed_and_reaped() {
        let mut slow = Command::new("sleep").arg("30").spawn().unwrap();
        let err = wait_with_timeout(&mut slow, Duration::from_millis(50)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(slow.try_wait().unwrap().is_some(), "left running");
        let mut quick = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        assert_eq!(
            wait_with_timeout(&mut quick, Duration::from_secs(5)),
            Ok(())
        );
        assert_eq!(quick.wait().unwrap().code(), Some(3));
    }

    #[test]
    fn a_bounded_run_tells_a_missing_program_from_a_failed_probe_and_a_timeout() {
        // not there at all
        assert!(matches!(
            run_bounded(
                "claudecat-no-such-program-for-bounded-run",
                &[],
                Duration::from_secs(2)
            ),
            BoundedOutcome::NotFound
        ));
        // ran, and its exit status and stdout are told; stderr is dropped, never stored
        match run_bounded(
            "sh",
            &[
                "-c",
                "printf 'out-line\\nsecond\\n'; printf err >&2; exit 3",
            ],
            Duration::from_secs(2),
        ) {
            BoundedOutcome::Ran(status, out) => {
                assert_eq!(status.code(), Some(3));
                assert_eq!(out, "out-line\nsecond\n");
            }
            other => panic!("ran: {other:?}"),
        }
        // a long stdout, written in many pieces, is kept whole up to the cap, and cut there
        for (written, kept) in [(40_000usize, 40_000usize), (200_000, BOUNDED_STDOUT_CAP)] {
            let script = format!(
                "i=0; while [ $i -lt {} ]; do printf '%0999d\\n' 0; i=$((i+1)); done",
                written / 1000
            );
            match run_bounded("sh", &["-c", &script], Duration::from_secs(20)) {
                BoundedOutcome::Ran(status, out) => {
                    assert!(status.success());
                    assert_eq!(out.len(), kept, "{written} bytes written");
                }
                other => panic!("ran: {other:?}"),
            }
        }
        // past the budget: killed whole, and told as failed, promptly
        let began = Instant::now();
        assert!(matches!(
            run_bounded("sleep", &["30"], Duration::from_millis(50)),
            BoundedOutcome::Failed
        ));
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        // no budget: nothing is started
        assert!(matches!(
            run_bounded("sleep", &["30"], Duration::ZERO),
            BoundedOutcome::Failed
        ));
    }

    #[test]
    fn an_env_node_shim_runs_when_its_own_dir_is_put_on_the_child_path() {
        // The nvm shape of issue #11: the installed `codex` is a `#!/usr/bin/env node` script
        // whose `node` sits beside it in the same bin directory. Under a collector PATH with no
        // nvm bin on it the shim cannot start (`env: node: No such file`), so the probe reads
        // unknown on a host that has the tool. Putting that directory first on the child's PATH
        // is what lets it run.
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for (name, text) in [
            ("codex", "#!/usr/bin/env node\n"),
            ("node", "#!/bin/sh\necho codex-cli 0.177.4\n"),
        ] {
            let p = bin.join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let program = bin.join("codex");
        match run_bounded_with_path(
            &program.to_string_lossy(),
            &["--version"],
            Duration::from_secs(5),
            bin.as_os_str(),
        ) {
            BoundedOutcome::Ran(status, out) => {
                assert!(status.success(), "the shim ran: {out}");
                assert_eq!(out, "codex-cli 0.177.4\n");
            }
            other => panic!("ran the shim: {other:?}"),
        }
    }

    /// `run_bounded_with_stderr` keeps stderr apart from stdout, capped as stdout is, and a
    /// grandchild that holds only stderr open past the budget is not told: the run is `None`,
    /// promptly, with its whole group killed.
    #[test]
    fn a_run_with_stderr_keeps_it_capped_and_a_grandchild_holding_only_stderr_is_not_told() {
        // kept, apart from stdout, with the exit status
        match run_bounded_with_stderr(
            "sh",
            &[
                "-c",
                "printf 'out-line\\nsecond\\n'; printf err >&2; exit 3",
            ],
            Duration::from_secs(5),
        ) {
            Some((status, out, err, cut)) => {
                assert_eq!(status.code(), Some(3));
                assert_eq!(out, "out-line\nsecond\n");
                assert_eq!(err, "err");
                assert!(!cut, "stdout under the cap was not cut");
            }
            other => panic!("ran: {other:?}"),
        }
        // capped: written in many pieces, kept whole up to the cap and cut there, the rest
        // drained so the writer is never blocked on a full pipe
        for (written, kept) in [(4_000usize, 4_000usize), (20_000, BOUNDED_STDERR_CAP)] {
            let script = format!(
                "i=0; while [ $i -lt {} ]; do printf '%0999d\\n' 0; i=$((i+1)); done >&2",
                written / 1000
            );
            match run_bounded_with_stderr("sh", &["-c", &script], Duration::from_secs(20)) {
                Some((status, out, err, _)) => {
                    assert!(status.success());
                    assert!(out.is_empty(), "{out:?}");
                    assert_eq!(err.len(), kept, "{written} bytes written");
                }
                other => panic!("ran: {other:?}"),
            }
        }
        // a grandchild holding only stderr open (`sleep`'s stdout is /dev/null): the child's
        // own stdout comes to its end, stderr does not by the deadline, so nothing is told
        // and the group, grandchild included, is killed
        let t = tempfile::tempdir().unwrap();
        let pid_file = t.path().join("grandchild.pid");
        // a guard for the grandchild, killed on every exit path, panic included: until the
        // run has been told `None` its pid is not known, and the read below names it
        struct GrandchildGuard(Option<u32>);

        impl Drop for GrandchildGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    // SAFETY: `kill(2)` takes a pid and a signal; it has no other precondition.
                    unsafe {
                        libc::kill(i32::try_from(pid).unwrap_or(-1), libc::SIGKILL);
                    }
                }
            }
        }
        let mut guard = GrandchildGuard(None);
        let script = format!(
            "sleep 30 >/dev/null 2>&2 & echo $! > {}; printf 'out\\n'; printf 'err\\n' >&2",
            crate::fleet_sessions::quote(&pid_file.to_string_lossy())
        );
        let began = Instant::now();
        let not_told = run_bounded_with_stderr("sh", &["-c", &script], Duration::from_secs(2));
        // the guard learns the grandchild's pid first, so no assertion below can leave it
        // running on a panic path with nobody knowing its pid
        let pid: u32 = fs::read_to_string(&pid_file)
            .unwrap_or_else(|e| panic!("the grandchild wrote no pid file: {e}"))
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("the grandchild's pid file holds no pid"));
        guard.0 = Some(pid);
        assert!(
            not_told.is_none(),
            "a pipe still open at the deadline is not told: {not_told:?}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
        // the grandchild is gone: `kill(pid, 0)` answers nothing on either system once
        // the group is killed, where a `/proc` check would say nothing on macOS
        for _ in 0..40 {
            // SAFETY: `kill(2)` takes a pid and a signal; 0 only asks whether it is there.
            let there = unsafe { libc::kill(i32::try_from(pid).unwrap_or(-1), 0) == 0 };
            if !there {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the grandchild ({pid}) is still running after the timeout");
    }

    /// `run_bounded_with_stderr` says where stdout was cut at its cap: exactly the cap is
    /// whole, one byte past it is cut there -- at a line end, which kept text alone cannot
    /// tell from a whole list.
    #[test]
    fn a_run_with_stderr_says_when_its_stdout_was_cut_at_the_cap() {
        // lines of 1024 bytes: 64 of them are exactly the cap
        let lines = |count: usize, extra: &str| {
            format!(
                "i=0; while [ $i -lt {count} ]; do printf '%01023d\\n' 0; i=$((i+1)); done; printf '{extra}'"
            )
        };
        for (script, want_cut, want_kept) in [
            (lines(63, ""), false, 63 * 1024),
            (lines(64, ""), false, BOUNDED_STDOUT_CAP),
            (lines(64, "extra\\n"), true, BOUNDED_STDOUT_CAP),
            (lines(65, ""), true, BOUNDED_STDOUT_CAP),
        ] {
            match run_bounded_with_stderr("sh", &["-c", &script], Duration::from_secs(20)) {
                Some((status, out, err, cut)) => {
                    assert!(status.success(), "{script}");
                    assert!(err.is_empty(), "{err:?}");
                    assert_eq!(out.len(), want_kept, "{script}");
                    assert_eq!(cut, want_cut, "{script}");
                    if want_cut {
                        assert!(
                            out.ends_with('\n'),
                            "cut at the cap after a whole line: {:?}…",
                            &out[out.len().saturating_sub(8)..]
                        );
                    }
                }
                other => panic!("ran: {other:?}"),
            }
        }
    }

    fn lines(expected: &[&[&str]]) -> Vec<String> {
        expected
            .iter()
            .flat_map(|a| a.iter())
            .map(|s| s.to_string())
            .collect()
    }

    /// A program that appends its argv, one per line, then `---`, to `record`, prints what
    /// `answer` prints, and exits with `exit`.
    fn fake(record: &std::path::Path, answer: &str, exit: i32) -> PathBuf {
        let path = record.with_extension("program");
        write_program(
            &path,
            &format!(
                "#!/bin/sh\nR={}\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"$R\"; done\nprintf -- '---\\n' >> \"$R\"\n{answer}\nexit {exit}\n",
                crate::fleet_sessions::quote(&record.to_string_lossy())
            ),
        );
        path
    }

    fn recorded(record: &std::path::Path) -> Vec<String> {
        fs::read_to_string(record)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[derive(Default)]
    #[allow(clippy::type_complexity)]
    struct Recording(std::sync::Mutex<Vec<(String, Vec<String>, Vec<String>)>>);

    impl ScopeRunner for Recording {
        fn run_tmux(&self, program: &str, socket: &[String], args: &[&str]) -> Result<(), String> {
            self.0.lock().unwrap().push((
                program.to_owned(),
                socket.to_vec(),
                args.iter().map(|a| a.to_string()).collect(),
            ));
            Ok(())
        }
    }

    #[test]
    fn a_session_is_started_through_the_scope_runner_and_its_first_window_keeps_its_name() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("tmux.args");
        let program = fake(
            &record,
            "case \" $* \" in *\" list-windows \"*) printf '@7\\n';; esac",
            0,
        );
        let scope = Recording::default();
        // the script is `sh`'s first argument, which also keeps it from being executed as a program
        let (program, socket) = (
            PathBuf::from("sh"),
            vec![
                program.to_string_lossy().into_owned(),
                "-L".to_owned(),
                "private".to_owned(),
            ],
        );
        let tmux = RealTmux {
            program: program.clone(),
            socket: socket.clone(),
            scope: &scope,
            child: ChildWatch::new(),
        };
        assert!(!tmux.is_default_socket());
        tmux.start_session("bsr", "/home/u/w").unwrap();
        assert_eq!(
            scope.0.lock().unwrap().as_slice(),
            [(
                program.to_string_lossy().into_owned(),
                socket,
                ["new-session", "-d", "-s", "bsr", "-c", "/home/u/w"]
                    .map(String::from)
                    .to_vec()
            )]
        );
        // tmux itself ran no new-session: the new session's window was listed, then pinned
        assert_eq!(
            recorded(&record),
            lines(&[
                &[
                    "-L",
                    "private",
                    "list-windows",
                    "-t",
                    "=bsr",
                    "-F",
                    "#{window_id}",
                    "---"
                ],
                &[
                    "-L",
                    "private",
                    "set-window-option",
                    "-t",
                    "@7",
                    "automatic-rename",
                    "off",
                    "---"
                ],
            ])
        );
    }

    #[test]
    fn a_window_is_added_by_the_sessions_id_and_keeps_its_name() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("tmux.args");
        let program = fake(
            &record,
            "case \" $* \" in *\" list-windows \"*) printf '@1 zsh\\n@2 claude\\n';; esac",
            0,
        );
        let tmux = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![program.to_string_lossy().into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        tmux.new_window("$0", "claude", "/w").unwrap();
        assert_eq!(
            recorded(&record),
            lines(&[
                &[
                    "new-window",
                    "-d",
                    "-t",
                    "$0",
                    "-n",
                    "claude",
                    "-c",
                    "/w",
                    "---"
                ],
                &[
                    "list-windows",
                    "-t",
                    "$0",
                    "-F",
                    "#{window_id} #{window_name}",
                    "---"
                ],
                &[
                    "set-window-option",
                    "-t",
                    "@2",
                    "automatic-rename",
                    "off",
                    "---"
                ],
            ])
        );
    }

    #[test]
    fn the_keys_go_in_one_command_that_tmux_runs_only_while_the_guard_holds() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("tmux.args");
        let tmux = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, "echo claudecat-typed", 0)
                .to_string_lossy()
                .into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        let line = "cd -- '/o'\\''brien' && { 'claude' '-n' 'x; y #z {w} $v' || true; }";
        let guard = Guard {
            pane_pid: 42,
            idle_since: 1_700_000_000,
            comm: "bash".to_owned(),
        };
        assert_eq!(tmux.send("%3", line, &guard), Ok(Sent::Typed));
        // one word for tmux whatever the line holds: each quote of its own is `'\''`
        assert_eq!(
            tmux_quote(line),
            "'cd -- '\\''/o'\\''\\'\\'''\\''brien'\\'' && { '\\''claude'\\'' '\\''-n'\\'' '\\''x; y #z {w} $v'\\'' || true; }'"
        );
        let condition = guard_condition(&guard, "%3");
        // The last term is Linux's only: there tmux's name for the pane's process is the one the
        // tree read, from /proc. Elsewhere it is not compared, as `guard_condition` says.
        // the clients are asked session by session, only those that show the pane's window;
        // the pane's own session as a whole only where tmux cannot loop
        let attended = "#{?#{!=:#{S:#{W:#{P:#{?#{==:#{pane_id},%3},y,}}}},},#{==:#{S:#{?#{!=:#{session_attached},0},#{W:#{?window_active,#{P:#{?#{==:#{pane_id},%3},#{?#{&&:#{!=:#{session_activity},},#{<=:#{session_activity},1700000000}},,x},}},}},}},},#{||:#{==:#{session_attached},0},#{&&:#{!=:#{session_activity},},#{<=:#{session_activity},1700000000}}}}";
        let start =
            "#{&&:#{==:#{pane_in_mode},0},#{&&:#{==:#{pane_dead},0},#{&&:#{==:#{pane_pid},42},";
        let compared =
            format!("{start}#{{&&:{attended},#{{==:#{{pane_current_command}},bash}}}}}}}}}}");
        let not_compared = format!("{start}{attended}}}}}}}");
        assert_eq!(
            condition,
            if cfg!(target_os = "linux") {
                compared
            } else {
                not_compared
            }
        );
        assert_eq!(
            recorded(&record),
            lines(&[&[
                "if-shell",
                "-F",
                "-t",
                "%3",
                &condition,
                &format!(
                    "send-keys -t %3 -l -- {} ; send-keys -t %3 Enter ; display-message -p {TYPED}",
                    tmux_quote(line)
                ),
                &format!("display-message -p {REFUSED}"),
                "---",
            ]])
        );
        // what tmux says decides; anything else is not a send that can be counted
        let odd = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, "echo nothing of the kind", 0)
                .to_string_lossy()
                .into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        assert!(odd.send("%3", line, &guard).is_err());
        let refused = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, "echo claudecat-refused", 0)
                .to_string_lossy()
                .into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        assert_eq!(refused.send("%3", line, &guard), Ok(Sent::Refused));
    }

    #[test]
    fn systemd_runs_tmux_in_a_scope_and_a_failure_is_an_error_not_a_fallback() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("systemd-run.args");
        let scope = SystemdScope {
            program: fake(&record, "echo 'Failed to start scope' >&2", 0),
        };
        scope
            .run_tmux(
                "tmux",
                &["-L".to_owned(), "x".to_owned()],
                &["new-session", "-d", "-s", "claudecat-boot", "-c", "/home/u"],
            )
            .unwrap();
        assert_eq!(
            recorded(&record),
            lines(&[&[
                "--user",
                "--scope",
                "tmux",
                "-L",
                "x",
                "new-session",
                "-d",
                "-s",
                "claudecat-boot",
                "-c",
                "/home/u",
                "---"
            ]])
        );
        // systemd-run itself failing is an error that says what it said
        let failing = SystemdScope {
            program: fake(&record, "echo 'Failed to start scope' >&2", 5),
        };
        let err = failing.run_tmux("tmux", &[], &["new-session"]).unwrap_err();
        assert!(
            err.contains("systemd-run") && err.contains("Failed to start scope"),
            "{err}"
        );
        // a missing systemd-run is an error too
        let absent = SystemdScope {
            program: PathBuf::from("/nonexistent/systemd-run"),
        };
        assert!(absent.run_tmux("tmux", &[], &["new-session"]).is_err());
    }

    #[test]
    fn systemd_is_present_where_it_is_booted_and_the_user_manager_is_asked_apart() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("systemctl.args");
        let booted = t.path().join("run");
        fs::create_dir_all(booted.join("systemd/system")).unwrap();
        let not_booted = t.path().join("elsewhere");
        fs::create_dir_all(&not_booted).unwrap();
        // booted, and the user's manager answers
        let up = SystemdHost::new(fake(&record, "", 0), booted.clone());
        assert!(up.present());
        assert_eq!(up.user_manager(), Ok(true));
        assert_eq!(up.tmpfiles_active(), Ok(true));
        // booted, but the user's manager does not answer: systemd is there all the same, so
        // nothing may be started without a scope
        let cut_off = SystemdHost::new(fake(&record, "", 1), booted);
        assert!(
            cut_off.present(),
            "systemd is booted, whatever systemctl says"
        );
        assert_eq!(cut_off.user_manager(), Ok(false));
        assert_eq!(cut_off.tmpfiles_active(), Ok(false));
        // not booted at all, whatever systemctl would say
        let down = SystemdHost::new(fake(&record, "", 0), not_booted);
        assert!(!down.present());
        let absent = SystemdHost::new(
            PathBuf::from("/nonexistent/systemctl"),
            PathBuf::from("/run"),
        );
        assert!(absent.present() == PathBuf::from("/run/systemd/system").is_dir());
        assert!(absent.user_manager().is_err(), "no systemctl to ask");
        assert_eq!(
            recorded(&record),
            lines(&[
                &["--user", "show-environment", "---"],
                &["is-active", "systemd-tmpfiles-setup.service", "---"],
                &["--user", "show-environment", "---"],
                &["is-active", "systemd-tmpfiles-setup.service", "---"],
            ])
        );
    }

    #[test]
    fn a_server_that_is_not_there_is_an_empty_view_not_an_error() {
        // a non-boot ensure has to be able to make the first server: "nothing answers" is an
        // answer, and only a socket whose server is running is a loss
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("tmux.args");
        let tmux = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(
                &record,
                "echo 'no server running on /tmp/tmux-1000/default' >&2",
                1,
            )
            .to_string_lossy()
            .into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        assert_eq!(tmux.panes(), Ok(Vec::new()));
        assert_eq!(tmux.clients(), Ok(Vec::new()));
        // so is a server that has no session yet
        for said in ["no current target", "no sessions"] {
            let empty = RealTmux {
                program: PathBuf::from("sh"),
                socket: vec![fake(&record, &format!("echo '{said}' >&2"), 1)
                    .to_string_lossy()
                    .into_owned()],
                scope: &DirectScope,
                child: ChildWatch::new(),
            };
            assert_eq!(empty.panes(), Ok(Vec::new()), "{said}");
        }
        // any other failure is still an error
        let broken = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, "echo 'lost the server' >&2", 1)
                .to_string_lossy()
                .into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        assert!(broken.panes().unwrap_err().contains("lost the server"));
    }

    #[test]
    fn a_grandchild_holding_the_pipe_does_not_hold_a_listing_past_its_deadline() {
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("tmux.args");
        // the child answers at once and exits; a child of its own keeps the pipe open past the
        // deadline. What came may be half of a listing, so none of it is used: an error
        let holder = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, "(sleep 4 &) ; printf 'partial\\n'", 0)
                .to_string_lossy()
                .into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        let began = Instant::now();
        let err = holder
            .within(&["list-panes"], Duration::from_millis(300))
            .unwrap_err();
        assert!(err.contains("still open"), "{err}");
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        // a tmux that does not answer at all is killed at the deadline and said so
        let sleeping = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, "sleep 4", 0).to_string_lossy().into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        let began = Instant::now();
        let err = sleeping
            .within(&["list-panes"], Duration::from_millis(300))
            .unwrap_err();
        assert!(err.contains("timed out") && err.contains("killed"), "{err}");
        assert!(began.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn one_deadline_covers_the_whole_report_and_stops_tmux_when_it_passes() {
        // a process standing in for a tmux nobody waits for any more
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut tmux = Kill(Command::new("sleep").arg("30").spawn().unwrap());
        let watch = ChildWatch::new();
        watch.set(Some(tmux.0.id()));
        let began = Instant::now();
        let slow = std::thread::spawn(|| -> Result<(), String> {
            std::thread::sleep(Duration::from_secs(4));
            Ok(())
        });
        let err = within_deadline(slow, &watch, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("not told within"), "{err}");
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        // it was killed, and is nobody's to kill twice
        assert!(tmux.0.wait().unwrap().code().is_none(), "it was not killed");
        assert!(!watch.kill());
        // work that is done in time is returned as it is
        let quick = std::thread::spawn(|| Ok::<_, String>(vec!["bsr".to_owned()]));
        assert_eq!(
            within_deadline(quick, &watch, Duration::from_secs(2)),
            Ok(Ok(vec!["bsr".to_owned()]))
        );
        let panicking = std::thread::spawn(|| -> () { panic!("in the report's thread") });
        assert!(within_deadline(panicking, &watch, Duration::from_secs(2)).is_err());
    }

    /// A private tmux server of this test, killed when the guard is dropped, panic or not.
    struct Server(String);

    impl Server {
        fn new() -> Option<Server> {
            Command::new("tmux")
                .args(["-V"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok()?;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .subsec_nanos();
            Some(Server(format!(
                "claudecat-test-{}-{nanos}",
                std::process::id()
            )))
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["-f", "/dev/null", "-L", &self.0, "kill-server"])
                .stderr(Stdio::null())
                .status();
            // the socket file outlives the server that made it: the tests leave none behind
            let _ = fs::remove_file(socket_file(&self.0));
        }
    }

    /// The shell the private server runs in its panes, and the name tmux and the process table
    /// give it. Not `/bin/sh` on macOS: there it is a shim that runs bash, which both then name
    /// `bash` (CI run 48564192149; on the Mac host). `/bin/bash` names itself, and is a shell
    /// the guard supports (`Shell::is_supported`), as `sh` is.
    #[cfg(not(target_os = "macos"))]
    const PRIVATE_SHELL_PATH: &str = "/bin/sh";
    #[cfg(not(target_os = "macos"))]
    const PRIVATE_SHELL: &str = "sh";
    #[cfg(target_os = "macos")]
    const PRIVATE_SHELL_PATH: &str = "/bin/bash";
    #[cfg(target_os = "macos")]
    const PRIVATE_SHELL: &str = "bash";
    /// The prompt the private server's shells print, set for the server so that it does not
    /// depend on who runs the tests (root's default is `# `) or on an inherited `PS1`. A login
    /// bash on macOS may still read the system `/etc/profile`, which can set its own `PS1`;
    /// `wait_prompt` only needs the line to end in `$`, which that one does too.
    const PRIVATE_PROMPT: &str = "$ ";

    /// A private server whose `HOME` is `home`'s, so no startup file of the user's is read, and
    /// whose panes from here on are `PRIVATE_SHELL_PATH`. A first session keeps the server up.
    fn private(home: &Path) -> Option<(Server, RealTmux<'static>)> {
        let server = Server::new()?;
        fs::create_dir_all(home).ok()?;
        fs::write(home.join(".zshrc"), "").ok()?;
        fs::write(home.join(".motd_shown"), "").ok()?;
        let tmux = RealTmux {
            program: PathBuf::from("env"),
            socket: vec![
                format!("HOME={}", home.display()),
                format!("PS1={PRIVATE_PROMPT}"),
                "tmux".to_owned(),
                "-f".to_owned(),
                "/dev/null".to_owned(),
                "-L".to_owned(),
                server.0.clone(),
            ],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        tmux.start_session("setup", home.to_str()?).ok()?;
        tmux.checked(&["set-option", "-g", "default-shell", PRIVATE_SHELL_PATH])
            .ok()?;
        Some((server, tmux))
    }

    /// Whether the pane's process is in the foreground of the pane's terminal, as an idle
    /// prompt is: its process group is the terminal's foreground one. Read from /proc on Linux
    /// and from `ps` elsewhere, macOS having no /proc.
    fn shell_in_front(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                let fields: Vec<&str> = stat
                    .rsplit_once(") ")
                    .unwrap_or_default()
                    .1
                    .split(' ')
                    .collect();
                fields.len() > 5
                    && fields[2] == fields[5]
                    && !fields[5].is_empty()
                    && fields[5] != "-1"
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Command::new("ps")
                .args(["-o", "pgid=,tpgid=", "-p", &pid.to_string()])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .is_some_and(|out| {
                    let fields: Vec<&str> = out.split_whitespace().collect();
                    fields.len() == 2
                        && fields[0] == fields[1]
                        && !fields[1].is_empty()
                        && fields[1] != "-1"
                })
        }
    }

    /// The pane's process as the system names it (`comm`), which a `Guard` carries: /proc on
    /// Linux, `ps` elsewhere.
    fn pane_comm(pid: u32) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|comm| comm.trim().to_owned())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Command::new("ps")
                .args(["-o", "ucomm=", "-p", &pid.to_string()])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|comm| !comm.is_empty())
        }
    }

    fn wait_idle(pid: u32) -> bool {
        wait_until(|| shell_in_front(pid))
    }

    /// The shell in front of `pane`, once it is the private server's own shell: it owns the
    /// terminal's foreground (`wait_idle`) and both tmux and /proc name it `PRIVATE_SHELL`.
    /// `wait_idle` alone is true from tmux's fork of the pane child, before it execs the
    /// shell, and then both name the forked tmux child -- so agreeing is not enough, the name
    /// has to be the shell's (board #8570; Codex review). Nor is the name: a login shell is in
    /// front between the commands of its startup files too, and runs them as jobs of their own
    /// -- Ubuntu's /etc/profile.d/update-motd.sh runs `find`, which tmux names in front for a few
    /// milliseconds, and a guard read then refused the keys (2026-12-21, about half the runs of
    /// a test alone). So it ends with the prompt, which the shell prints only when they are done.
    /// The name returned is the one checked.
    fn settled_shell(tmux: &RealTmux<'_>, pane: &Pane) -> String {
        assert!(wait_idle(pane.pane_pid), "the pane's shell is not in front");
        let mut seen = None;
        assert!(
            wait_until(|| {
                let tmux_says = tmux
                    .checked(&[
                        "display-message",
                        "-p",
                        "-t",
                        &pane.pane_id,
                        "#{pane_current_command}",
                    ])
                    .map(|c| c.trim().to_owned());
                let proc_says = pane_comm(pane.pane_pid);
                let shell = tmux_says.as_deref() == Ok(PRIVATE_SHELL)
                    && proc_says.as_deref() == Some(PRIVATE_SHELL);
                seen = Some((tmux_says, proc_says));
                shell
            }),
            "tmux and /proc never both named {PRIVATE_SHELL} in front: {seen:?}"
        );
        wait_prompt(tmux, pane);
        PRIVATE_SHELL.to_owned()
    }

    /// Waits until the pane shows the private server's prompt: the shell is about to read.
    fn wait_prompt(tmux: &RealTmux<'_>, pane: &Pane) {
        let prompt = PRIVATE_PROMPT.trim_end();
        assert!(
            wait_until(|| tmux
                .capture(&pane.pane_id)
                .is_ok_and(|s| s.trim_end().ends_with(prompt))),
            "the pane's shell never showed its prompt {prompt:?}: {:?}",
            tmux.capture(&pane.pane_id)
        );
    }

    /// Whether `ok` came true within 10 s. The answer that ends the wait is the one returned:
    /// asked once more after it, a condition true for a moment only was said never to have been.
    fn wait_until(mut ok: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if ok() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The wake types into a pane whose foreground is Claude, not a shell: the guard names
    /// `claude`, which tmux reads from /proc on Linux, and is refused for any other name. A
    /// program called `claude` (a copy of `cat`, which writes what it is typed to a file) stands
    /// in for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_a_private_socket_the_guard_types_into_a_pane_whose_foreground_is_claude() {
        let t = tempfile::tempdir().unwrap();
        let Some((_server, tmux)) = private(&t.path().join("home")) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        tmux.start_session("probe", t.path().join("home/w").to_str().unwrap())
            .unwrap();
        let panes = tmux.panes().unwrap();
        let pane = panes.iter().find(|p| p.session == "probe").unwrap().clone();
        let bin = t.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let (claude, out) = (bin.join("claude"), t.path().join("said"));
        // a copy of python3 stands in: it runs the script it is given whatever it is called (a
        // copy of `cat` does not where coreutils is one program that goes by its name, as on
        // Ubuntu 26.04), and writes each line typed to it to `said`
        let python = Command::new("sh")
            .args(["-c", "command -v python3"])
            .output()
            .unwrap();
        let python = String::from_utf8(python.stdout).unwrap();
        if python.trim().is_empty() {
            eprintln!("SKIP: python3 is not installed");
            return;
        }
        let python = fs::canonicalize(python.trim()).unwrap();
        let shell = settled_shell(&tmux, &pane);
        let script = format!(
            "import sys\nf = open({:?}, 'a')\nfor l in sys.stdin:\n    f.write(l)\n    f.flush()\n",
            out.to_str().unwrap()
        );
        let script_path = t.path().join("echo.py");
        fs::write(&script_path, script).unwrap();
        // started by its name, as a launcher is: tmux 3.4 names the foreground program by its
        // argv[0], so a path there would be the name tmux says. PATH is set by itself first:
        // dash looks a command up by the PATH it has, not by one assigned in front of it
        let start = format!(
            "cp {} {} && PATH={}:\"$PATH\" && claude -u {}",
            crate::fleet_sessions::quote(python.to_str().unwrap()),
            crate::fleet_sessions::quote(claude.to_str().unwrap()),
            crate::fleet_sessions::quote(bin.to_str().unwrap()),
            crate::fleet_sessions::quote(script_path.to_str().unwrap())
        );
        let shell_guard = Guard {
            pane_pid: pane.pane_pid,
            idle_since: u64::MAX,
            comm: shell,
        };
        assert_eq!(
            tmux.send(&pane.pane_id, &start, &shell_guard),
            Ok(Sent::Typed)
        );
        // tmux's word for what is in front of the pane is `claude`
        let said = || {
            tmux.checked(&[
                "display-message",
                "-p",
                "-t",
                &pane.pane_id,
                "#{pane_current_command} #{pane_pid}",
            ])
        };
        assert!(
            wait_until(|| said().is_ok_and(|c| c.split(' ').next() == Some("claude"))),
            "tmux does not name the foreground program claude: it says {:?}; the screen: {:?}; the processes: {}",
            said(),
            tmux.checked(&["capture-pane", "-p", "-t", &pane.pane_id]),
            String::from_utf8_lossy(
                &Command::new("ps")
                    .args(["-o", "pid,ppid,pgid,tpgid,comm,args", "-g"])
                    .arg(pane.pane_pid.to_string())
                    .output()
                    .map(|o| o.stdout)
                    .unwrap_or_default()
            )
        );
        // the guard of the shell no longer holds: the keys would land in a program that is not
        // the shell the line was written for
        assert_eq!(
            tmux.send(&pane.pane_id, "must not be typed", &shell_guard),
            Ok(Sent::Refused)
        );
        let claude_guard = Guard {
            pane_pid: pane.pane_pid,
            idle_since: u64::MAX,
            comm: "claude".to_owned(),
        };
        // a pane that was made anew since the reading is another pane
        let moved = Guard {
            pane_pid: pane.pane_pid + 1,
            ..claude_guard.clone()
        };
        assert_eq!(
            tmux.send(&pane.pane_id, "must not be typed", &moved),
            Ok(Sent::Refused)
        );
        // the line, literally (`;` and `$` are nothing to tmux), then Enter
        let nudge = "claudecat wake: go on; $HOME `x` 'q' #{pane_id}. Not a reply.";
        assert_eq!(
            tmux.send(&pane.pane_id, nudge, &claude_guard),
            Ok(Sent::Typed)
        );
        let want = format!("{nudge}\n");
        assert!(
            wait_until(|| fs::read_to_string(&out).is_ok_and(|t| t == want)),
            "{:?}",
            fs::read_to_string(&out)
        );
    }

    /// The wake's presses and its reading of the input box, through a real tmux: a stand-in for
    /// Claude Code (a copy of python3 called `claude`, on a raw terminal) draws a screen like
    /// Claude Code's -- the rules, `❯`, the grey placeholder with the cursor over its first
    /// character -- and takes `C-u` and Enter as keys. `capture-pane -e` has to carry what tells
    /// the placeholder from typed text.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_a_private_socket_the_input_box_is_read_cleared_typed_into_and_submitted_in_presses() {
        let t = tempfile::tempdir().unwrap();
        let Some((_server, tmux)) = private(&t.path().join("home")) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        tmux.start_session("probe", t.path().join("home/w").to_str().unwrap())
            .unwrap();
        let panes = tmux.panes().unwrap();
        let pane = panes.iter().find(|p| p.session == "probe").unwrap().clone();
        let python = Command::new("sh")
            .args(["-c", "command -v python3"])
            .output()
            .unwrap();
        let python = String::from_utf8(python.stdout).unwrap();
        if python.trim().is_empty() {
            eprintln!("SKIP: python3 is not installed");
            return;
        }
        let python = fs::canonicalize(python.trim()).unwrap();
        let bin = t.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let (claude, out) = (bin.join("claude"), t.path().join("submitted"));
        let script_path = t.path().join("box.py");
        fs::write(
            &script_path,
            r#"import os, sys, tty
tty.setraw(0)
lines = ['']
def draw():
    rule = '─' * 40
    o = '\x1b[2J\x1b[H✻ Worked for 4s\r\n\r\n\x1b[38;5;244m' + '─' * 30 + ' catgpu ──\r\n'
    if lines == ['']:
        o += '\x1b[39m❯\u00a0\x1b[7mT\x1b[0m\x1b[2mry "fix lint errors"\x1b[0m\r\n'
    else:
        for i, l in enumerate(lines):
            o += ('\x1b[39m❯\u00a0' if i == 0 else '  ') + l + '\r\n'
    o += rule + '\r\n  ⏵⏵ auto mode on (shift+tab to cycle)\r\n'
    sys.stdout.write(o)
    sys.stdout.flush()
draw()
while True:
    for ch in os.read(0, 1024).decode():
        if ch == '\r':
            open(sys.argv[1], 'a').write('\n'.join(lines) + '\n')
            lines = ['']
        elif ch == '\x15':
            lines.pop()
            if not lines:
                lines = ['']
        else:
            lines[-1] += ch
    draw()
"#,
        )
        .unwrap();
        let shell = settled_shell(&tmux, &pane);
        let start = format!(
            "cp {} {} && PATH={}:\"$PATH\" && claude -u {} {}",
            crate::fleet_sessions::quote(python.to_str().unwrap()),
            crate::fleet_sessions::quote(claude.to_str().unwrap()),
            crate::fleet_sessions::quote(bin.to_str().unwrap()),
            crate::fleet_sessions::quote(script_path.to_str().unwrap()),
            crate::fleet_sessions::quote(out.to_str().unwrap())
        );
        let shell_guard = Guard {
            pane_pid: pane.pane_pid,
            idle_since: u64::MAX,
            comm: shell,
        };
        assert_eq!(
            tmux.send(&pane.pane_id, &start, &shell_guard),
            Ok(Sent::Typed)
        );
        let claude_guard = Guard {
            pane_pid: pane.pane_pid,
            idle_since: u64::MAX,
            comm: "claude".to_owned(),
        };
        let input = || {
            tmux.capture(&pane.pane_id)
                .ok()
                .and_then(|c| crate::fleet_wake::parse_screen(&c).input)
        };
        // the empty box: its grey placeholder is not input
        assert!(
            wait_until(|| input() == Some(vec![])),
            "{:?}",
            tmux.capture(&pane.pane_id)
        );
        // a press that the guard refuses types nothing
        let refused = Guard {
            pane_pid: pane.pane_pid + 1,
            ..claude_guard.clone()
        };
        assert_eq!(
            tmux.send_keys(&pane.pane_id, Keys::Literal("nope"), &refused),
            Ok(Sent::Refused)
        );
        // text alone, as typed (`;`, `$`, quotes are nothing to tmux): in the box, not submitted
        let nudge = "go on; $HOME 'q' #{pane_id}";
        assert_eq!(
            tmux.send_keys(&pane.pane_id, Keys::Literal(nudge), &claude_guard),
            Ok(Sent::Typed)
        );
        assert!(
            wait_until(|| input() == Some(vec![nudge.to_owned()])),
            "{:?}",
            tmux.capture(&pane.pane_id)
        );
        assert!(!out.exists(), "submitted without an Enter");
        // C-u takes it away, and the box is read as empty again
        assert_eq!(
            tmux.send_keys(&pane.pane_id, Keys::ClearLine, &claude_guard),
            Ok(Sent::Typed)
        );
        assert!(wait_until(|| input() == Some(vec![])));
        // typed again and Enter as a press of its own: submitted, the box empty
        for keys in [Keys::Literal(nudge), Keys::Enter] {
            assert_eq!(
                tmux.send_keys(&pane.pane_id, keys, &claude_guard),
                Ok(Sent::Typed)
            );
        }
        let want = format!("{nudge}\n");
        assert!(
            wait_until(|| fs::read_to_string(&out).is_ok_and(|t| t == want)),
            "{:?}",
            fs::read_to_string(&out)
        );
        assert!(wait_until(|| input() == Some(vec![])));
    }

    #[test]
    fn on_a_private_socket_a_session_is_started_listed_typed_into_and_held() {
        let t = tempfile::tempdir().unwrap();
        let Some((_server, tmux)) = private(&t.path().join("home")) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        assert!(!tmux.is_default_socket());
        // asking for the server starts none: not this one, and none is there
        assert!(tmux.server_pid().unwrap().unwrap() > 0);
        tmux.start_session("probe", t.path().join("home/w").to_str().unwrap())
            .unwrap();
        let panes = tmux.panes().unwrap();
        let pane = &panes.iter().find(|p| p.session == "probe").unwrap();
        assert!(
            pane.session_id.starts_with('$')
                && pane.window_id.starts_with('@')
                && pane.pane_id.starts_with('%'),
            "{pane:?}"
        );
        assert!(!pane.in_mode && !pane.dead && !pane.held, "{pane:?}");
        // the pane's process is a shell the line is written for, whatever argv[0] says, and its
        // name as the system gives it is what a `Guard` carries. On Linux, where tmux's guard
        // compares that name with the tree's: to /proc it is `sh`, while argv[0] says `-sh`. (On a
        // Mac the private server runs `/bin/bash`, which `ps` names `bash`.) Read once the shell
        // is settled: straight after the start it can still be tmux's forked child (`tmux:
        // server`), and the guard below would carry that name (Ember review, as #8570).
        let comm = settled_shell(&tmux, pane);
        assert!(
            crate::fleet_sessions::Shell::from_comm(&comm).is_supported(),
            "{pane:?}: {comm}"
        );
        #[cfg(target_os = "linux")]
        {
            assert_eq!(comm, "sh", "{pane:?}");
            assert!(
                fs::read(format!("/proc/{}/cmdline", pane.pane_pid))
                    .unwrap()
                    .starts_with(b"-"),
                "argv[0] of the pane's shell"
            );
        }
        // the first window keeps its name
        let rename = tmux
            .checked(&[
                "show-window-options",
                "-t",
                &pane.window_id,
                "automatic-rename",
            ])
            .unwrap();
        assert_eq!(rename.trim(), "automatic-rename off");
        assert!(tmux.clients().unwrap().is_empty());
        let out = t.path().join("out");
        let line = format!(
            "printf 'typed' > {}",
            crate::fleet_sessions::quote(out.to_str().unwrap())
        );
        wait_prompt(&tmux, pane);
        assert_eq!(
            tmux.send(
                &pane.pane_id,
                &line,
                &Guard {
                    pane_pid: pane.pane_pid,
                    idle_since: u64::MAX,
                    comm: comm.clone(),
                }
            ),
            Ok(Sent::Typed)
        );
        // by what the file holds, not by its being there: the shell makes the file before it
        // writes to it, and under load this was read in between
        assert!(
            wait_until(|| fs::read_to_string(&out).is_ok_and(|t| t == "typed")),
            "the line was not run: {:?}",
            fs::read_to_string(&out)
        );
        // tmux's own word for the pane's process has to be the one the tree read, not any
        // shell's name: a guard that names another shell is refused, and nothing is typed.
        // Linux only, as the term that compares them is (`guard_condition`): only there does
        // tmux read that name from /proc
        #[cfg(target_os = "linux")]
        {
            let other = t.path().join("other");
            let line = format!(
                "printf 'typed' > {}",
                crate::fleet_sessions::quote(other.to_str().unwrap())
            );
            let another = Guard {
                pane_pid: pane.pane_pid,
                idle_since: u64::MAX,
                comm: "bash".to_owned(),
            };
            assert_eq!(tmux.send(&pane.pane_id, &line, &another), Ok(Sent::Refused));
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                !other.exists(),
                "typed although the guard named another process"
            );
        }
        tmux.new_window(&pane.session_id, "w2", "/tmp").unwrap();
        let panes = tmux.panes().unwrap();
        assert_eq!(
            panes.iter().filter(|p| p.window == "w2").count(),
            1,
            "{panes:?}"
        );
        tmux.set_hold(&pane.session_id, true).unwrap();
        assert!(tmux
            .panes()
            .unwrap()
            .iter()
            .filter(|p| p.session == "probe")
            .all(|p| p.held));
        tmux.set_hold(&pane.session_id, false).unwrap();
        assert!(!tmux
            .panes()
            .unwrap()
            .iter()
            .any(|p| p.session == "probe" && p.held));
        // the report's view: one run, both lists
        assert_eq!(
            tmux.report_view(Duration::from_secs(2))
                .map(|(p, c)| (p.len(), c.len())),
            Ok((3, 0))
        );
        // a window name with control characters cannot break the lines. (A newer tmux refuses
        // such a name altogether -- 3.7 does, as a Mac gets from Homebrew --: then the listing
        // is simply as it was, and the refusal says that and nothing else.)
        let w2 = panes.iter().find(|p| p.window == "w2").unwrap();
        let renamed = tmux.checked(&["rename-window", "-t", &w2.window_id, "a\nb\u{1f}c"]);
        let panes = tmux.panes().unwrap();
        assert_eq!(panes.len(), 3, "{panes:?}");
        match renamed {
            Ok(_) => assert!(panes.iter().any(|p| p.window.starts_with("a")), "{panes:?}"),
            Err(e) => assert!(e.contains("invalid window name"), "{e}"),
        }
        tmux.kill_session("probe").unwrap();
        assert!(
            wait_until(|| !tmux.panes().unwrap().iter().any(|p| p.session == "probe")),
            "the session outlived its end"
        );
    }

    /// #46: who is using a pane is who looks at its window, not who types anywhere in its
    /// session. A real client (the pane of a second private server, attached to the first)
    /// types in one window while the guard is asked about the other; then it looks at that
    /// one, and then a client of a grouped session does while the first is away.
    #[test]
    fn only_a_client_looking_at_the_target_window_keeps_the_keys_out() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let Some((server, tmux)) = private(&home) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        let Some((_outer_server, outer)) = private(&t.path().join("outer")) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        tmux.start_session("bsr", home.to_str().unwrap()).unwrap();
        let session_id = tmux
            .panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == "bsr")
            .unwrap()
            .session_id;
        tmux.new_window(&session_id, "claude", home.to_str().unwrap())
            .unwrap();
        let panes = tmux.panes().unwrap();
        let pane = |window: bool| {
            panes
                .iter()
                .find(|p| p.session == "bsr" && (p.window == "claude") == window)
                .unwrap()
                .clone()
        };
        let (other, target) = (pane(false), pane(true));
        // a terminal of its own that attaches, so that its keys are a client's keys
        let attach = |session: &str| {
            outer
                .start_session(session, home.to_str().unwrap())
                .unwrap();
            let shown = outer
                .panes()
                .unwrap()
                .into_iter()
                .find(|p| p.session == session)
                .unwrap();
            wait_prompt(&outer, &shown);
            let line = format!(
                "env -u TMUX tmux -f /dev/null -L {} attach -t {session}",
                server.0
            );
            outer
                .checked(&["send-keys", "-t", &shown.pane_id, &line, "Enter"])
                .unwrap();
            assert!(
                wait_until(|| tmux.clients().unwrap().iter().any(|c| c.session == session)),
                "no client attached to {session}"
            );
            shown
        };
        let typist = attach("bsr");
        let comm = settled_shell(&tmux, &target);
        wait_prompt(&tmux, &target);
        let guard = || Guard {
            pane_pid: target.pane_pid,
            idle_since: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                - 900,
            comm: comm.clone(),
        };
        let types = || {
            outer
                .checked(&["send-keys", "-t", &typist.pane_id, "-l", "x"])
                .unwrap();
        };
        let window_of = |session: &str| {
            tmux.clients()
                .unwrap()
                .into_iter()
                .find(|c| c.session == session)
                .unwrap()
                .window_id
        };
        let send = || tmux.send_keys(&target.pane_id, Keys::Literal("y"), &guard());
        let show = |session: &str, window_id: &str| {
            tmux.checked(&["select-window", "-t", &format!("{session}:{window_id}")])
                .unwrap();
        };

        // typing in the other window of the same session
        show("bsr", &other.window_id);
        types();
        assert_eq!(window_of("bsr"), Some(other.window_id.clone()));
        assert_eq!(
            send(),
            Ok(Sent::Typed),
            "typing elsewhere held the keys back"
        );
        // looking at the target window, recently active
        show("bsr", &target.window_id);
        types();
        assert_eq!(window_of("bsr"), Some(target.window_id.clone()));
        assert_eq!(
            send(),
            Ok(Sent::Refused),
            "typed under the client looking at it"
        );
        // the first client is away again; one of a grouped session looks at the target
        show("bsr", &other.window_id);
        tmux.checked(&["new-session", "-d", "-s", "grp", "-t", "bsr"])
            .unwrap();
        show("grp", &target.window_id);
        attach("grp");
        assert_eq!(window_of("grp"), Some(target.window_id.clone()));
        // the first types after that, so tmux takes its session, which shows the other
        // window, for the pane's: the grouped one still counts
        types();
        assert_eq!(
            send(),
            Ok(Sent::Refused),
            "a grouped session's client was missed"
        );
        show("grp", &other.window_id);
        assert_eq!(send(), Ok(Sent::Typed), "nobody looks at it now");
    }

    #[test]
    fn in_one_guarded_command_the_line_arrives_intact_and_a_refusal_types_nothing() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let Some((_server, tmux)) = private(&home) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        // a directory the line has to quote its way into
        let dir = t.path().join("it's {x}");
        fs::create_dir_all(&dir).unwrap();
        tmux.start_session("bsr", dir.to_str().unwrap()).unwrap();
        let pane = tmux
            .panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == "bsr")
            .unwrap();
        // `wait_idle` is true from tmux's fork of the pane child, before it execs `PRIVATE_SHELL_PATH`,
        // and the guard below rightly refuses until tmux names the shell; then the keys go to a
        // shell that is reading its prompt, not one on its way (seen once in a full suite)
        let shell = settled_shell(&tmux, &pane);
        wait_prompt(&tmux, &pane);
        let out = t.path().join("out");
        // quotes of both kinds, a `;` that would split commands, a `#` that would start a
        // comment, braces, a dollar tmux or a shell could read, a backslash, and `#{…}` that
        // tmux could take for a format
        let line = format!(
            "cd -- {} && {{ printf '%s\\n' 'a'\\'';b' 'c;d' '#e' '{{f}}' '$g' \"h;#\" '#{{pane_id}}' 'i\\j' > {} || true; }}",
            crate::fleet_sessions::quote(&dir.to_string_lossy()),
            crate::fleet_sessions::quote(out.to_str().unwrap())
        );
        let guard = Guard {
            pane_pid: pane.pane_pid,
            idle_since: u64::MAX,
            comm: shell.clone(),
        };
        assert_eq!(tmux.send(&pane.pane_id, &line, &guard), Ok(Sent::Typed));
        // waited for by what the file holds, not by its being there: the shell makes the file
        // before it writes to it
        let expected = "a';b\nc;d\n#e\n{f}\n$g\nh;#\n#{pane_id}\ni\\j\n";
        assert!(
            wait_until(|| fs::read_to_string(&out).is_ok_and(|t| t == expected)),
            "the line was not run whole: {:?} pane: {:?}",
            fs::read_to_string(&out),
            tmux.capture(&pane.pane_id)
        );
        // the guard as it was read is not the pane's any more: nothing is typed
        fs::remove_file(&out).unwrap();
        let gone = Guard {
            pane_pid: pane.pane_pid + 1,
            idle_since: u64::MAX,
            comm: shell,
        };
        assert_eq!(tmux.send(&pane.pane_id, &line, &gone), Ok(Sent::Refused));
        // in copy-mode: refused as well
        tmux.checked(&["copy-mode", "-t", &pane.pane_id]).unwrap();
        assert_eq!(tmux.send(&pane.pane_id, &line, &guard), Ok(Sent::Refused));
        assert!(!out.exists(), "a refused send typed all the same");
    }

    #[test]
    fn a_listing_whose_pipe_stays_open_past_the_deadline_is_an_error_not_half_a_report() {
        // a tmux that wrote one pane whole, then forked and left without closing its stdout:
        // the rest of the listing may still be coming, so the one pane is not the report
        let t = tempfile::tempdir().unwrap();
        let record = t.path().join("tmux.args");
        let answer = "case \" $* \" in *\" list-clients \"*) exit 0;; esac; printf '$0 @0 %%0 100 0 0 0 0 1\\nbsr\\n\\nsh\\n'";
        let half = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, &format!("{answer}; (sleep 4 &)"), 0)
                .to_string_lossy()
                .into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        let began = Instant::now();
        let err = half
            .within(&half.listing(), Duration::from_millis(300))
            .unwrap_err();
        assert!(err.contains("still open"), "{err}");
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        // and so the report is an error, never the one pane
        let err = half.report_view(Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("still open"), "{err}");
        // the same output with its pipe closed is the whole report
        let whole = RealTmux {
            program: PathBuf::from("sh"),
            socket: vec![fake(&record, answer, 0).to_string_lossy().into_owned()],
            scope: &DirectScope,
            child: ChildWatch::new(),
        };
        assert_eq!(
            whole
                .report_view(Duration::from_secs(2))
                .map(|(p, c)| (p.len(), c.len())),
            Ok((1, 0))
        );
    }

    /// Where a private server of these tests has its socket.
    fn socket_file(name: &str) -> PathBuf {
        let base =
            std::env::var_os("TMUX_TMPDIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
        // SAFETY: `geteuid` has no preconditions.
        base.join(format!("tmux-{}/{name}", unsafe { libc::geteuid() }))
    }

    #[test]
    fn a_private_server_leaves_no_socket_file_behind() {
        // two dead `claudecat-test-*` sockets were left in /tmp/tmux-<uid> by every run of
        // the tests that start a server of their own here
        let t = tempfile::tempdir().unwrap();
        let Some((server, tmux)) = private(&t.path().join("home")) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        let file = socket_file(&server.0);
        assert!(tmux.server_pid().unwrap().is_some());
        assert!(file.exists(), "no socket at {}", file.display());
        drop(server);
        assert!(
            !file.exists(),
            "the socket file outlived its server: {}",
            file.display()
        );
    }

    /// Whether tmux itself, on a real server, would run the keys for `guard` on `pane`: the
    /// condition as `guard_condition` writes it, with its atoms for the clients attached to
    /// the session and its last activity replaced by `attached` and `activity` (a number, or a
    /// format that comes to nothing, as `session_activity` does where there is none).
    fn holds(tmux: &RealTmux, pane: &Pane, guard: &Guard, attached: &str, activity: &str) -> bool {
        let condition = guard_condition(guard, &pane.pane_id)
            .replace("#{session_attached}", attached)
            .replace("#{session_activity}", activity);
        let said = tmux
            .checked(&[
                "if-shell",
                "-F",
                "-t",
                &pane.pane_id,
                &condition,
                "display-message -p YES",
                "display-message -p NO",
            ])
            .unwrap();
        assert!(matches!(said.trim(), "YES" | "NO"), "{said:?}");
        said.trim() == "YES"
    }

    #[test]
    fn an_attached_session_whose_activity_cannot_be_read_is_left_alone_as_one_active_since_the_cutoff(
    ) {
        // found by the review of batch 2: `#{<=:,<moment>}` is true, so an attached session
        // whose activity could not be read passed the guard, which is the one case it is for
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let Some((_server, tmux)) = private(&home) else {
            eprintln!("SKIP: tmux is not installed");
            return;
        };
        tmux.start_session("bsr", home.to_str().unwrap()).unwrap();
        let pane = tmux
            .panes()
            .unwrap()
            .into_iter()
            .find(|p| p.session == "bsr")
            .unwrap();
        // the private server's own shell, settled and named so by tmux and the process table:
        // a name read straight after `wait_idle` can be tmux's forked child before it execs the
        // shell (`tmux: server`), which tmux then never names (CI run 48599233695; as #8570)
        let comm = settled_shell(&tmux, &pane);
        // and at its prompt: a program its profile runs can be in front before that, and the guard
        // then rightly refuses (seen once on Ubuntu 26.04)
        wait_prompt(&tmux, &pane);
        let activity: u64 = tmux
            .checked(&[
                "display-message",
                "-p",
                "-t",
                &pane.pane_id,
                "#{session_activity}",
            ])
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let guard = |idle_since: u64| Guard {
            pane_pid: pane.pane_pid,
            idle_since,
            comm: comm.clone(),
        };
        let real = ("#{session_attached}", "#{session_activity}");
        // nobody attached (the atoms as they are): typed into, whatever the session's activity
        for idle_since in [0, activity - 3600, activity + 3600] {
            assert!(
                holds(&tmux, &pane, &guard(idle_since), real.0, real.1),
                "unattached, idle_since {idle_since}"
            );
        }
        // attached, and active since the cutoff: left alone
        assert!(
            !holds(&tmux, &pane, &guard(activity - 3600), "1", real.1),
            "typed into an attached session somebody used since the cutoff"
        );
        // attached, last activity before the cutoff: typed into
        assert!(
            holds(&tmux, &pane, &guard(activity + 3600), "1", real.1),
            "an attached session idle for long enough was left alone"
        );
        // attached, and the activity cannot be read: left alone, whatever the cutoff
        for idle_since in [0, activity + 3600, u64::MAX] {
            assert!(
                !holds(&tmux, &pane, &guard(idle_since), "1", "#{claudecat_nothing}"),
                "typed into an attached session whose activity cannot be read, idle_since {idle_since}"
            );
        }
        // with nobody attached the activity is not asked for
        assert!(holds(&tmux, &pane, &guard(0), "0", "#{claudecat_nothing}"));
        // a tmux that cannot loop over the panes (the loop comes to nothing): the pane's
        // session is asked as a whole, so nothing is typed into a used one for want of a loop
        let looping = guard_condition(&guard(activity - 3600), &pane.pane_id);
        let found = format!(
            "#{{S:#{{W:#{{P:#{{?#{{==:#{{pane_id}},{}}},y,}}}}}}}}",
            pane.pane_id
        );
        assert!(looping.contains(&found), "{looping}");
        let cannot = looping
            .replace(&found, "#{claudecat_nothing}")
            .replace("#{session_attached}", "1");
        let said = tmux
            .checked(&[
                "if-shell",
                "-F",
                "-t",
                &pane.pane_id,
                &cannot,
                "display-message -p YES",
                "display-message -p NO",
            ])
            .unwrap();
        assert_eq!(said.trim(), "NO", "{cannot}");
    }
}
