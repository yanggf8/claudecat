//! `claudecat fleet ssh config`: this machine's SSH client config for the fleet, made from the
//! host registry (`claudecat_fleet_hosts`) and the nicknames, so that a plain `ssh`, `scp`,
//! `rsync` or git over ssh goes to the registered address, user and port.
//!
//! Two files change, and only with `--apply`: `~/.ssh/claudecat.conf`, which claudecat owns
//! whole, and `~/.ssh/config`, where one `Include` line of ours stands first and every other
//! byte is the user's. Keys, `known_hosts` and host key checking are never touched.
//!
//! The result is put to the real `ssh -G` twice: a copy before anything is written, and the
//! files themselves after, when the old ones come back if ssh does not go where it should.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::fleet_nicks::NickList;
use crate::fleet_ops::Scratch;
use crate::fleet_sessions::{is_control, is_invisible_format, printable, split_ssh, ListedHost};
use crate::fleet_ssh_lan::{is_ours, proxy_command, share_a_lan};

/// The command that brings this machine's SSH config in line with the registry.
pub(crate) const FIX: &str = "claudecat fleet ssh config --apply";
const GENERATED: &str = "claudecat.conf";
/// `~` and not the home spelled out: a config shared between machines by a link keeps working
/// where the home is another, and ssh expands it alike on Linux and macOS.
const INCLUDE_ARG: &str = "~/.ssh/claudecat.conf";
const OWNED: &str = "# Written by `claudecat fleet ssh config`";
const HEADER: &str = "# Written by `claudecat fleet ssh config` from the fleet host registry (`claudecat fleet hosts`).
# claudecat owns this whole file: an edit here is lost at the next `claudecat fleet ssh config --apply`.
# To take it away: `claudecat fleet ssh config --remove --apply`.
";
/// The mode of every file made here: ssh refuses a config that others can write.
const FILE_MODE: u32 = 0o600;
/// How deep ssh itself follows `Include`.
const INCLUDE_DEPTH: usize = 16;

// ---- the registry ------------------------------------------------------------------

/// One registered host: the names that lead to it, and where they lead.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    host: String,
    patterns: Vec<String>,
    to: Endpoint,
    /// The `ProxyCommand` that tries the LAN this machine shares with it first.
    lan: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    user: String,
    address: String,
    port: u16,
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}:{}", self.user, self.address, self.port)
    }
}

/// A name that is one literal `Host` pattern and nothing else to ssh: of ASCII only letters,
/// digits, `.`, `_` and `-`, and not an option (`-x`). Other scripts are let through (`紅機`):
/// ssh compares them byte by byte.
fn check_pattern(host: &str, what: &str, value: &str) -> Result<(), String> {
    let plain = |c: char| {
        if c.is_ascii() {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
        } else {
            !c.is_whitespace() && !is_control(c) && !is_invisible_format(c)
        }
    };
    if value.is_empty() || value.starts_with('-') || !value.chars().all(plain) {
        return Err(format!(
            "the {what} {} of {} cannot be a name in an SSH config: in ASCII only letters, digits, `.`, `_` and `-`, and no `-` first",
            printable(value),
            printable(host)
        ));
    }
    Ok(())
}

/// `localhost` in its spellings: on every machine it is that machine.
fn is_localhost(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let name = name.trim_end_matches('.');
    matches!(name, "localhost" | "ip6-localhost" | "ip6-loopback")
        || name.starts_with("localhost.")
        || name.ends_with(".localhost")
}

/// An IPv4 address in any form the resolver takes: one to four numbers, hexadecimal ones too
/// (`127.1`, `0x7f.1`, `2130706433`). One of IPv6 has a `:`, which no name may have.
fn is_ip_literal(name: &str) -> bool {
    let number = |l: &str| match l.strip_prefix("0x").or_else(|| l.strip_prefix("0X")) {
        Some(hex) => hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()),
    };
    let name = name.trim_end_matches('.');
    name.split('.').count() <= 4 && name.split('.').all(number)
}

/// A name must not take over a destination that is not this host's: the machine's own
/// `localhost`, or the IP address of another.
fn check_destination(host: &str, what: &str, name: &str, address: &str) -> Result<(), String> {
    let taken = if is_localhost(name) {
        "every machine's own name for itself"
    } else if name != address && is_ip_literal(name) {
        "an IP address other than its registered one"
    } else if name == address && is_ip_literal(name) {
        match name.parse::<std::net::Ipv4Addr>() {
            Ok(ip) if ip.is_loopback() || ip.is_unspecified() => {
                "every machine's own address for itself"
            }
            Ok(_) => return Ok(()),
            Err(_) => "not an IP address written in full",
        }
    } else {
        return Ok(());
    };
    Err(format!(
        "the {what} {name} of {} is {taken}: `ssh {name}` would go elsewhere than it says",
        printable(host)
    ))
}

/// What the registry says, whole: one row or nickname that cannot be used refuses all of it, as
/// does a name two hosts claim. `ssh BoxA` and `ssh boxa` going to two machines would be a trap,
/// so names are held apart without regard to case, though ssh itself would tell them apart.
/// `me` is this machine's own name, `program` the claudecat its ssh is to run.
fn entries(
    rows: &[ListedHost],
    (nicks, skipped): &NickList,
    me: &str,
    program: &Path,
) -> Result<Vec<Entry>, String> {
    if rows.is_empty() {
        return Err("no host is registered; add one with `claudecat fleet hosts set`".to_owned());
    }
    if let Some((host, reason)) = skipped.first() {
        return Err(format!(
            "the nickname of {} cannot be used: {reason}",
            printable(host)
        ));
    }
    let mut owners: BTreeMap<String, &str> = BTreeMap::new();
    let short = me.split('.').next().unwrap_or(me);
    let is_me = |name: &str| name.eq_ignore_ascii_case(me) || name.eq_ignore_ascii_case(short);
    let my_caps = rows
        .iter()
        .find(|r| is_me(&r.host))
        .and_then(|r| r.caps.clone())
        .unwrap_or_default();
    let mut entries = Vec::new();
    for listed in rows {
        let host = listed.host.as_str();
        let row = listed.row().ok_or_else(|| {
            format!(
                "the registered row of {} cannot be used: {}",
                printable(host),
                printable(listed.reason.as_deref().unwrap_or("it is incomplete"))
            )
        })?;
        let (user, address, port) = split_ssh(&row.ssh)
            .ok_or_else(|| format!("the registered address of {} is invalid", printable(host)))?;
        let nick = nicks.get(host).map(String::as_str);
        let lower = host.to_lowercase();
        let mut patterns: Vec<String> = Vec::new();
        for (what, name) in [
            ("host name", Some(host)),
            ("host name", Some(lower.as_str())),
            ("nickname", nick),
            ("address", Some(address)),
        ] {
            let Some(name) = name else { continue };
            check_pattern(host, what, name)?;
            check_destination(host, what, name, address)?;
            if is_me(name) && !is_me(host) {
                return Err(format!(
                    "the {what} {name} of {host} is this machine's own name: `ssh {name}` would leave it"
                ));
            }
            if patterns.iter().any(|p| p == name) {
                continue;
            }
            match owners.insert(name.to_lowercase(), host) {
                Some(other) if other != host => {
                    return Err(format!(
                        "both {other} and {host} claim the name {name}: change one with `claudecat fleet nick` or `claudecat fleet hosts`"
                    ));
                }
                _ => patterns.push(name.to_owned()),
            }
        }
        entries.push(Entry {
            host: host.to_owned(),
            patterns,
            to: Endpoint {
                user: user.to_owned(),
                address: address.to_owned(),
                port: port.unwrap_or(22) as u16,
            },
            lan: (!is_me(host) && share_a_lan(&my_caps, &row.caps))
                .then(|| proxy_command(program, host))
                .transpose()?,
        });
    }
    Ok(entries)
}

/// The whole of `~/.ssh/claudecat.conf`.
fn render(entries: &[Entry]) -> String {
    let mut out = HEADER.to_owned();
    for e in entries {
        out.push_str(&format!(
            "\nHost {}\n    HostName {}\n    User {}\n    Port {}\n",
            e.patterns.join(" "),
            e.to.address,
            e.to.user,
            e.to.port
        ));
        if let Some(command) = &e.lan {
            out.push_str(&format!("    ProxyCommand {command}\n"));
        }
    }
    out
}

// ---- reading an ssh_config ---------------------------------------------------------

/// A line as ssh reads it: the keyword in lower case and its arguments. `None` for a blank line
/// or a comment.
fn directive(line: &[u8]) -> Option<(String, Vec<String>)> {
    let line = String::from_utf8_lossy(line);
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let keyword = line[..end].to_ascii_lowercase();
    // one `=` may stand between the keyword and its arguments
    let rest = line[end..].trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    Some((keyword, arguments(rest)))
}

fn arguments(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        match chars.peek() {
            None | Some('#') => return out,
            Some(_) => {}
        }
        let mut arg = String::new();
        let mut quote = None;
        while let Some(c) = chars.next() {
            match (quote, c) {
                (None, c) if c.is_whitespace() => break,
                (None, '"' | '\'') => quote = Some(c),
                (Some(q), c) if c == q => quote = None,
                (_, '\\') if chars.peek().is_some_and(|n| matches!(n, '"' | '\'' | '\\')) => {
                    arg.extend(chars.next());
                }
                (_, c) => arg.push(c),
            }
        }
        out.push(arg);
    }
}

/// Whether a line includes our file, in any of the ways to write its path: the user may have
/// written it.
fn includes_ours(line: &[u8], ssh_dir: &Path) -> bool {
    directive(line).is_some_and(|(keyword, args)| {
        keyword == "include"
            && matches!(args.as_slice(), [a] if a == INCLUDE_ARG || a == GENERATED
                || Path::new(a) == ssh_dir.join(GENERATED))
    })
}

/// Whether a line is the very one claudecat writes: only that is ours to move or take away.
fn is_our_line(line: &[u8]) -> bool {
    line.strip_suffix(b"\n").unwrap_or(line) == format!("Include {INCLUDE_ARG}").as_bytes()
}

fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split_inclusive(|b| *b == b'\n')
}

/// `config` with our `Include` as the first thing ssh reads in it: below a `Host` or `Match` it
/// would belong to that block, and below an option that option would win. One that stands lower
/// down moves up; every other byte stays.
fn with_include(config: &[u8], ssh_dir: &Path) -> Vec<u8> {
    let first = lines(config).find(|l| directive(l).is_some());
    if first.is_some_and(|l| includes_ours(l, ssh_dir)) {
        return config.to_vec();
    }
    let mut out = format!("Include {INCLUDE_ARG}\n").into_bytes();
    out.extend(without_include(config));
    out
}

fn without_include(config: &[u8]) -> Vec<u8> {
    lines(config)
        .filter(|l| !is_our_line(l))
        .flatten()
        .copied()
        .collect()
}

// ---- entries of the user's own -----------------------------------------------------

/// One directive of the user's config, with what an `Include` brings in.
struct Line {
    at: String,
    keyword: String,
    args: Vec<String>,
    included: Vec<Vec<Line>>,
}

/// The user's config, the files it includes but ours among them, and the bytes of each as read:
/// what the check for conflicts went by.
#[derive(Default)]
struct OwnConfig {
    lines: Vec<Line>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl OwnConfig {
    fn read(ssh_dir: &Path) -> Result<OwnConfig, String> {
        let mut own = OwnConfig::default();
        let path = ssh_dir.join("config");
        if let Some((text, _)) = read_current(&path)?.held {
            own.lines = own.file(text, path, ssh_dir, 0)?;
        }
        Ok(own)
    }

    fn file(
        &mut self,
        text: Vec<u8>,
        path: PathBuf,
        ssh_dir: &Path,
        depth: usize,
    ) -> Result<Vec<Line>, String> {
        if depth > INCLUDE_DEPTH {
            return Err(format!("{}: too many nested Includes", path.display()));
        }
        let ours = fs::canonicalize(ssh_dir.join(GENERATED)).ok();
        let mut out = Vec::new();
        for (i, line) in lines(&text).enumerate() {
            let Some((keyword, args)) = directive(line) else {
                continue;
            };
            let at = format!("{}:{}", path.display(), i + 1);
            let mut included = Vec::new();
            if keyword == "include" {
                for arg in &args {
                    for file in include_files(arg, ssh_dir).map_err(|e| format!("{at}: {e}"))? {
                        // ours, by whatever path; ssh reads nothing from a directory a wildcard
                        // meets
                        let is_ours = ours.is_some() && fs::canonicalize(&file).ok() == ours;
                        if is_ours || file.is_dir() {
                            continue;
                        }
                        let text =
                            fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
                        included.push(self.file(text, file, ssh_dir, depth + 1)?);
                    }
                }
            }
            out.push(Line {
                at,
                keyword,
                args,
                included,
            });
        }
        self.files.push((path, text));
        Ok(out)
    }

    /// Whether any `Match` runs a command to tell whether it holds.
    fn has_exec(&self) -> bool {
        fn any(lines: &[Line]) -> bool {
            lines.iter().any(|l| {
                l.keyword == "match" && l.args.iter().any(|a| a.to_lowercase().contains("exec"))
                    || l.included.iter().any(|f| any(f))
            })
        }
        any(&self.lines)
    }

    /// Nothing that was looked at has changed since.
    fn check_unchanged(&self, ssh_dir: &Path) -> Result<(), String> {
        let now = OwnConfig::read(ssh_dir)?;
        if now.files == self.files {
            return Ok(());
        }
        Err(format!(
            "{} or a file it includes changed in the meantime: run it again",
            ssh_dir.join("config").display()
        ))
    }
}

/// An `Include` argument with `${VAR}`, `%d`, `%u` and `%%` filled in, as the ssh versions that
/// do so at all fill them in. Other tokens depend on the destination.
fn expand(arg: &str) -> Result<String, String> {
    let cannot = |why: String| format!("cannot tell which files `Include {arg}` names: {why}");
    let mut out = String::new();
    let mut rest = arg;
    while let Some(i) = rest.find(['$', '%']) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some(after) = rest.strip_prefix("${") {
            let (name, after) = after
                .split_once('}')
                .ok_or_else(|| cannot("a `${` without its `}`".to_owned()))?;
            let value = std::env::var(name).map_err(|_| cannot(format!("{name} is not set")))?;
            out.push_str(&value);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
        } else {
            let token: String = rest.chars().take(2).collect();
            match token.as_str() {
                "%%" => out.push('%'),
                "%d" => out.push_str(
                    &passwd_home()
                        .ok_or_else(|| cannot("this user has no home".to_owned()))?
                        .to_string_lossy(),
                ),
                "%u" => out.push_str(
                    &crate::fleet_wsl::user_name()
                        .ok_or_else(|| cannot("this user has no name".to_owned()))?,
                ),
                _ => return Err(cannot(format!("`{token}` depends on the destination"))),
            }
            rest = &rest[token.len()..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// This user's home as the passwd entry has it, which is where ssh looks, whatever `$HOME` says.
fn passwd_home() -> Option<PathBuf> {
    // SAFETY: `geteuid` has no preconditions; `getpwuid` returns null or a record that stays
    // valid until the next such call, and nothing here makes one meanwhile.
    let record = unsafe { libc::getpwuid(libc::geteuid()) };
    if record.is_null() {
        return None;
    }
    // SAFETY: as above; `pw_dir` of a record is a C string.
    let dir = unsafe { std::ffi::CStr::from_ptr((*record).pw_dir) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

/// The files an `Include` argument names: relative to `~/.ssh`, wildcards and all.
fn include_files(arg: &str, ssh_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let arg = expand(arg)?;
    if arg.starts_with('~') && !arg.starts_with("~/") {
        return Err(format!("cannot tell which files `Include {arg}` names"));
    }
    let path = match arg.strip_prefix("~/") {
        Some(rest) => ssh_dir.parent().unwrap_or(ssh_dir).join(rest),
        None => ssh_dir.join(&arg),
    };
    let pattern = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "a NUL in an Include".to_owned())?;
    // SAFETY: `glob_t` is plain data that `glob` fills in; the paths are read while it lives and
    // `globfree` is called once, after a call to `glob` whatever it returned.
    unsafe {
        let mut found: libc::glob_t = std::mem::zeroed();
        let code = libc::glob(pattern.as_ptr(), 0, None, &mut found);
        let files = (0..if code == 0 {
            found.gl_pathc as usize
        } else {
            0
        })
            .map(|i| {
                let path = std::ffi::CStr::from_ptr(*found.gl_pathv.add(i));
                PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes()))
            })
            .collect();
        libc::globfree(&mut found);
        match code {
            0 | libc::GLOB_NOMATCH => Ok(files),
            _ => Err(format!("cannot list `Include {arg}`")),
        }
    }
}

/// Whether a block holds for a name. `Maybe`: a `Match` this does not evaluate (`exec`, `user`).
/// Ordered, so that the smaller of two is both together.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Holds {
    No,
    Maybe,
    Yes,
}

fn wildcard(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            wildcard(&pattern[1..], name) || (!name.is_empty() && wildcard(pattern, &name[1..]))
        }
        (Some(b'?'), Some(_)) => wildcard(&pattern[1..], &name[1..]),
        (Some(p), Some(n)) if p == n => wildcard(&pattern[1..], &name[1..]),
        _ => false,
    }
}

/// A pattern list: one that matches, and no negated one that does.
fn listed<'a>(patterns: impl Iterator<Item = &'a str>, name: &str) -> Holds {
    let mut holds = Holds::No;
    for p in patterns {
        match p.strip_prefix('!') {
            Some(p) if wildcard(p.as_bytes(), name.as_bytes()) => return Holds::No,
            None if wildcard(p.as_bytes(), name.as_bytes()) => holds = Holds::Yes,
            _ => {}
        }
    }
    holds
}

/// The directives an entry of the user's own must not lead elsewhere by.
const LEADS: [&str; 5] = ["hostname", "user", "port", "proxyjump", "proxycommand"];

/// The block a line stands in.
#[derive(Clone, Copy)]
struct Block {
    holds: Holds,
    /// It is for some hosts only. `Host *`, and what stands above any `Host`, are the user's
    /// defaults, which ours go before.
    narrow: bool,
    /// A command says whether it holds.
    exec: bool,
}

/// One value ssh may come to take for a directive.
struct Given {
    value: String,
    at: String,
    narrow: bool,
}

/// What the user's own config, without ours, has for `name`.
struct Own<'a> {
    name: &'a str,
    to: &'a Endpoint,
    /// Read as ssh will once ours comes first: the `HostName` is the registered address.
    installed: bool,
    /// Where the first entry that names `name` itself stands.
    entry: Option<String>,
    /// The first of [`LEADS`] in a block that may hold if a command says so, and where.
    exec: Option<(String, String)>,
    /// By directive, the values that may count: those of blocks that may hold, up to the first
    /// that surely does, and whether there was one.
    given: BTreeMap<&'a str, (Vec<Given>, bool)>,
}

impl<'a> Own<'a> {
    fn of(lines: &[Line], name: &'a str, to: &'a Endpoint, installed: bool) -> Own<'a> {
        let mut own = Own {
            name,
            to,
            installed,
            entry: None,
            exec: None,
            given: LEADS.map(|key| (key, (Vec::new(), false))).into(),
        };
        own.read(
            lines,
            Block {
                holds: Holds::Yes,
                narrow: false,
                exec: false,
            },
        );
        own
    }

    fn read(&mut self, lines: &[Line], outer: Block) {
        let mut block = outer;
        for line in lines {
            match line.keyword.as_str() {
                "host" => {
                    let names = line.args.iter().map(String::as_str);
                    block = Block {
                        holds: outer.holds.min(listed(names, self.name)),
                        narrow: outer.narrow || line.args.iter().any(|p| p != "*"),
                        exec: outer.exec,
                    };
                    if line.args.iter().any(|p| p == self.name) {
                        self.named(line, block);
                    }
                }
                "match" => {
                    let (this, names_it) = self.matches(&line.args);
                    block = Block {
                        holds: outer.holds.min(this.holds),
                        narrow: outer.narrow || this.narrow,
                        exec: outer.exec || this.exec,
                    };
                    // one that only may hold is judged by what it sets, not as an entry that
                    // has to be whole
                    if names_it && block.holds == Holds::Yes {
                        self.named(line, block);
                    }
                }
                "include" => line.included.iter().for_each(|f| self.read(f, block)),
                key => {
                    let Some((given, settled)) = self.given.get_mut(key) else {
                        continue;
                    };
                    if block.holds != Holds::No && block.exec {
                        self.exec
                            .get_or_insert_with(|| (line.at.clone(), key.to_owned()));
                    }
                    if block.holds != Holds::No && !*settled {
                        let value = if key == "proxycommand" {
                            line.args.join(" ")
                        } else {
                            line.args.first().cloned().unwrap_or_default()
                        };
                        given.push(Given {
                            value,
                            at: line.at.clone(),
                            narrow: block.narrow,
                        });
                        *settled = block.holds == Holds::Yes;
                    }
                }
            }
        }
    }

    fn named(&mut self, line: &Line, block: Block) {
        if block.holds != Holds::No {
            self.entry.get_or_insert_with(|| line.at.clone());
        }
    }

    /// Of a `Match` line: its block (narrow when it goes by the host), and whether it names
    /// `name` itself. Every criterion is looked at, in whatever order they stand. Only those on
    /// the host are evaluated; any other may or may not hold, and nothing is run to find out.
    fn matches(&self, args: &[String]) -> (Block, bool) {
        let mut names_it = false;
        let mut block = Block {
            holds: Holds::Yes,
            narrow: false,
            exec: false,
        };
        let mut args = args.iter().map(String::as_str);
        while let Some(criterion) = args.next() {
            let (criterion, value) = match criterion.split_once('=') {
                Some((c, v)) => (c, Some(v).filter(|v| !v.is_empty())),
                None => (criterion, None),
            };
            let lower = criterion.to_ascii_lowercase();
            let (negated, which) = match lower.strip_prefix('!') {
                Some(which) => (true, which),
                None => (false, lower.as_str()),
            };
            let this = match which {
                "all" => Holds::Yes,
                "canonical" | "final" => Holds::Maybe,
                _ => {
                    let list = value.or_else(|| args.next()).unwrap_or("");
                    match which {
                        "host" | "originalhost" => {
                            block.narrow |= list != "*";
                            names_it |= !negated
                                && list.split(',').any(|p| p.eq_ignore_ascii_case(self.name));
                            self.listed_host(which, list)
                        }
                        _ => {
                            block.exec |= which == "exec";
                            Holds::Maybe
                        }
                    }
                }
            };
            block.holds = block.holds.min(match (negated, this) {
                (true, Holds::Yes) => Holds::No,
                (true, Holds::No) => Holds::Yes,
                (_, this) => this,
            });
        }
        (block, names_it)
    }

    /// `originalhost` goes by the name as typed, `host` by the `HostName` found so far;
    /// both without regard to case, unlike `Host`.
    fn listed_host(&self, which: &str, list: &str) -> Holds {
        let (given, settled) = &self.given["hostname"];
        let mut may_be: Vec<String> = Vec::new();
        if which == "host" && self.installed {
            may_be.push(self.to.address.clone());
        } else if which == "host" {
            may_be.extend(given.iter().map(|g| self.host_name(&g.value)));
        }
        if which != "host" || !(self.installed || *settled) {
            may_be.push(self.name.to_owned());
        }
        let list = list.to_ascii_lowercase();
        let found: Vec<Holds> = may_be
            .iter()
            .map(|n| listed(list.split(','), &n.to_ascii_lowercase()))
            .collect();
        match found.first() {
            Some(first) if found.iter().all(|h| h == first) => *first,
            _ => Holds::Maybe,
        }
    }

    fn host_name(&self, value: &str) -> String {
        value.replace("%h", self.name).replace("%%", "%")
    }

    /// Whether `value` for `key` is what the registry says, or no proxy.
    fn agrees(&self, key: &str, value: &str) -> bool {
        match key {
            "hostname" => self.host_name(value).eq_ignore_ascii_case(&self.to.address),
            "user" => value == self.to.user,
            "port" => value.parse() == Ok(self.to.port),
            _ => value.eq_ignore_ascii_case("none"),
        }
    }

    /// Why it cannot be told where `name` goes, when a command has a say in it.
    fn exec_conflict(&self) -> Option<String> {
        let (at, key) = self.exec.as_ref()?;
        Some(format!(
            "{at} sets `{key}` where a `Match exec` holds, and whether it does for {} cannot be told, as its command is never run",
            self.name
        ))
    }

    /// Why ours would cover an entry that goes elsewhere, when it would.
    fn conflict(&self, local_user: Option<&str>) -> Option<String> {
        // an entry for the name itself has to go to the registered place, whole
        if let Some(at) = &self.entry {
            let part = |key: &str, default: Option<String>| {
                let (given, settled) = &self.given[key];
                let mut may_be: Vec<String> = given.iter().map(|g| g.value.clone()).collect();
                if !settled {
                    may_be.push(default.unwrap_or("?".to_owned()));
                }
                let agrees = may_be.iter().all(|v| self.agrees(key, v));
                let shown = match may_be.as_slice() {
                    [one] if key == "hostname" => printable(&self.host_name(one)),
                    [one] => printable(one),
                    _ => "?".to_owned(),
                };
                (agrees, shown)
            };
            let (user_agrees, user) = part("user", local_user.map(str::to_owned));
            let (address_agrees, address) = part("hostname", Some(self.name.to_owned()));
            let (port_agrees, port) = part("port", Some("22".to_owned()));
            if !(user_agrees && address_agrees && port_agrees) {
                return Some(format!(
                    "{at} has an entry of its own for {}, which goes to {user}@{address}:{port}, not to the registered {}",
                    self.name, self.to
                ));
            }
        }
        // any other block for some hosts only must not lead this one elsewhere
        self.given.iter().find_map(|(key, (given, _))| {
            let g = given
                .iter()
                .find(|g| g.narrow && !self.agrees(key, &g.value))?;
            Some(format!(
                "{} sets `{key} {}` for {}, which is registered as {}",
                g.at,
                printable(&g.value),
                self.name,
                self.to
            ))
        })
    }
}

/// Refuse when the user's own config has an entry for a name of ours that goes elsewhere: ours
/// would be read first and cover it without a word.
fn check_own_entries(own: &OwnConfig, entries: &[Entry]) -> Result<(), String> {
    let local_user = crate::fleet_wsl::user_name();
    let conflicts: Vec<String> = entries
        .iter()
        .flat_map(|e| e.patterns.iter().map(move |name| (name, &e.to)))
        .filter_map(|(name, to)| {
            let now = Own::of(&own.lines, name, to, false);
            now.exec_conflict()
                .or_else(|| Own::of(&own.lines, name, to, true).exec_conflict())
                .or_else(|| now.conflict(local_user.as_deref()))
        })
        .collect();
    if conflicts.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{}\nnothing is written: take these names out of those entries, or make them agree with `claudecat fleet hosts`, and run it again",
        conflicts.join("\n")
    ))
}

// ---- the real ssh ------------------------------------------------------------------

/// The ssh of this machine, when it has one.
struct Ssh(PathBuf);

/// What `ssh -G` says of one name.
struct Answer {
    name: String,
    out: String,
}

impl Answer {
    /// Nothing is printed for a proxy where there is none.
    fn value(&self, key: &str) -> &str {
        self.out
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
            .unwrap_or("none")
    }
}

/// What to ask ssh.
#[derive(Clone, Copy)]
struct Question<'a> {
    /// As typed: a name, or `user@name`.
    names: &'a [String],
    /// A `Match exec` may be in what it reads.
    has_exec: bool,
    /// The hosts whose registered values are given on the command line, where they come before
    /// any config: what ours will do to it, wherever it is.
    with: &'a [Entry],
}

/// The host that `typed`, a name or `user@name`, leads to.
fn entry_of<'a>(entries: &'a [Entry], typed: &str) -> Option<&'a Entry> {
    let name = typed.rsplit('@').next()?;
    entries
        .iter()
        .find(|e| e.patterns.iter().any(|p| p == name))
}

/// `user@name` with the registered user, for each name where that may say more than the name
/// alone: a `Match` may go by the user. It says the same where the registered user is the local
/// one, whom ssh goes by until a `User` is read, and the one it ends up with, as it `said`.
fn with_user(entries: &[Entry], local_user: Option<&str>, said: &[Answer]) -> Vec<String> {
    let mut typed: Vec<String> = said
        .iter()
        .filter_map(|a| Some((a, &entry_of(entries, &a.name)?.to.user)))
        .filter(|(a, user)| a.value("user") != *user || local_user != Some(user.as_str()))
        .map(|(a, user)| format!("{user}@{}", a.name))
        .collect();
    // one name's answers stand together
    typed.dedup();
    typed
}

impl Ssh {
    fn find() -> Option<Ssh> {
        let path = std::env::var_os("PATH");
        crate::gate::find_executable_on_path("ssh", path.as_deref()).map(Ssh)
    }

    /// `ssh -G <name>` with the config at `file`, or with its own when `None`: its exit code and
    /// the two outputs. `env` sets more of the environment, `options` are ssh's.
    fn run(
        &self,
        file: Option<&Path>,
        name: &str,
        env: &[&str],
        options: &[String],
    ) -> Result<(Option<i32>, String, String), String> {
        let (program, path) = (
            self.0.to_string_lossy(),
            file.map(|f| f.to_string_lossy().into_owned()),
        );
        let mut args = [env, &[program.as_ref(), "-G"]].concat();
        if let Some(path) = &path {
            args.extend(["-F", path]);
        }
        args.extend(options.iter().map(String::as_str));
        args.extend(["--", name]);
        crate::fleet_tmux::run_bounded_with_stderr("/usr/bin/env", &args, Duration::from_secs(10))
            .map(|(status, out, err, _)| (status.code(), out, what_ssh_said(&err)))
            .ok_or_else(|| format!("`ssh -G {name}` did not start or did not finish"))
    }

    /// What it says of every name.
    ///
    /// ssh runs the command of a `Match exec` by `$SHELL -c`. It is given a `SHELL` that runs
    /// nothing: `false`, so that no such block holds, and then `true`, so that each does.
    fn ask(&self, file: Option<&Path>, question: Question) -> Result<Vec<Answer>, String> {
        let shells: &[&str] = if question.has_exec {
            &["false", "true"]
        } else {
            &["false"]
        };
        let shells = shells
            .iter()
            .map(|shell| {
                ["/usr/bin", "/bin"]
                    .iter()
                    .map(|dir| format!("SHELL={dir}/{shell}"))
                    .find(|p| Path::new(&p["SHELL=".len()..]).exists())
                    .ok_or_else(|| format!("this machine has no `{shell}` to ask ssh with"))
            })
            .collect::<Result<Vec<String>, String>>()?;
        let mut answers = Vec::new();
        for name in question.names {
            let options = entry_of(question.with, name).map_or(Vec::new(), |e| {
                let lan = e.lan.iter().map(|c| format!("-oProxyCommand={c}"));
                [
                    format!("-oHostName={}", e.to.address),
                    format!("-oUser={}", e.to.user),
                    format!("-oPort={}", e.to.port),
                ]
                .into_iter()
                .chain(lan)
                .collect()
            });
            for shell in &shells {
                let (code, out, err) = self.run(file, name, &[shell], &options)?;
                if code != Some(0) {
                    return Err(format!("`ssh -G {name}` fails: {err}"));
                }
                answers.push(Answer {
                    name: name.clone(),
                    out,
                });
            }
        }
        Ok(answers)
    }
}

/// Every name goes where the registry says, by the proxy it had without ours, if any: a proxy for
/// every host is the user's default, but our `HostName` must not make a `Match` hold that brings
/// one in. One of ours, of now or of an earlier run, takes the place of none.
fn check_answers(entries: &[Entry], before: &[Answer], after: &[Answer]) -> Result<(), String> {
    for (b, a) in before.iter().zip(after) {
        let Some(e) = entry_of(entries, &a.name) else {
            continue;
        };
        let (user, address, port) = (a.value("user"), a.value("hostname"), a.value("port"));
        if user != e.to.user
            || !address.eq_ignore_ascii_case(&e.to.address)
            || port != e.to.port.to_string()
        {
            return Err(format!(
                "with the result `ssh {}` goes to {}@{}:{}, not to the registered {}",
                a.name,
                printable(user),
                printable(address),
                printable(port),
                e.to
            ));
        }
        if let Some(command) = &e.lan {
            if a.value("proxycommand") != command {
                return Err(format!(
                    "with the result `ssh {}` has the proxycommand {}, not the one that tries the LAN first",
                    a.name,
                    printable(a.value("proxycommand"))
                ));
            }
        }
        let theirs = |answer: &Answer, key: &str| {
            Some(answer.value(key))
                .filter(|v| !is_ours(v))
                .unwrap_or("none")
                .to_owned()
        };
        for key in ["proxyjump", "proxycommand"] {
            if theirs(a, key) != theirs(b, key) {
                return Err(format!(
                    "with the result `ssh {}` has the {key} {}, and without it {}: a Match in the config, the user's or the system's, goes by the address",
                    a.name,
                    printable(a.value(key)),
                    printable(b.value(key))
                ));
            }
        }
    }
    Ok(())
}

/// `config` with every line that includes our file naming `generated` in full instead.
fn spelled_out(config: &[u8], ssh_dir: &Path, generated: &Path) -> Vec<u8> {
    let spelled = format!("Include \"{}\"\n", generated.display());
    lines(config)
        .flat_map(|l| {
            if includes_ours(l, ssh_dir) {
                spelled.as_bytes()
            } else {
                l
            }
        })
        .copied()
        .collect()
}

/// A name that is not written, and what ssh said to it.
#[derive(serde::Serialize)]
struct LeftOut {
    host: String,
    name: String,
    reason: String,
}

/// How ssh refuses a host name on its command line (OpenSSH since 9.6, and Apple's).
const REFUSED_NAME: &str = "hostname contains invalid characters";

/// Take out the names that are not ASCII and that the ssh of this machine refuses on its command
/// line whatever its config says: not all do, so it is asked, with no config at all. Only that
/// refusal takes a name out, and only while ssh takes the host's address; any other failure is
/// one of the whole run.
fn leave_out_refused(ssh: &Ssh, entries: &mut [Entry]) -> Result<Vec<LeftOut>, String> {
    let ask = |name: &str| ssh.run(Some(Path::new("/dev/null")), name, &[], &[]);
    let failed = |name: &str, err: &str| Err(format!("`ssh -G {name}` fails: {err}"));
    let mut left_out = Vec::new();
    for e in entries {
        for name in e.patterns.clone().into_iter().filter(|n| !n.is_ascii()) {
            let (code, _, reason) = ask(&name)?;
            match code {
                Some(0) => continue,
                Some(255) if reason.contains(REFUSED_NAME) => {}
                _ => return failed(&name, &reason),
            }
            let (code, _, err) = ask(&e.to.address)?;
            if code != Some(0) {
                return failed(&e.to.address, &err);
            }
            e.patterns.retain(|p| *p != name);
            left_out.push(LeftOut {
                host: e.host.clone(),
                name,
                reason,
            });
        }
    }
    Ok(left_out)
}

fn what_ssh_said(stderr: &str) -> String {
    let said: Vec<String> = stderr
        .lines()
        .filter(|l| !l.starts_with("Pseudo-terminal"))
        .map(printable)
        .collect();
    said.join("; ")
}

// ---- the two files -----------------------------------------------------------------

/// A file as it stands: where its bytes are (the target, when it is a link), them and its mode.
struct Current {
    target: PathBuf,
    held: Option<(Vec<u8>, u32)>,
}

impl Current {
    fn bytes(&self) -> Option<&[u8]> {
        self.held.as_ref().map(|(b, _)| b.as_slice())
    }
}

/// Read `path`. A link is followed to the file it names; one that leads nowhere, a file that is
/// not plain and one of another user's are refused.
fn read_current(path: &Path) -> Result<Current, String> {
    let shown = path.display();
    let target = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Current {
                target: path.to_owned(),
                held: None,
            })
        }
        Err(e) => return Err(format!("{shown}: {e}")),
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path)
            .map_err(|e| format!("{shown} is a symlink that cannot be followed: {e}"))?,
        Ok(_) => path.to_owned(),
    };
    let meta = fs::metadata(&target).map_err(|e| format!("{shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a plain file"));
    }
    if meta.uid() != euid() {
        return Err(format!("{shown} is not this user's"));
    }
    let bytes = fs::read(&target).map_err(|e| format!("{shown}: {e}"))?;
    Ok(Current {
        target,
        held: Some((bytes, meta.mode() & 0o7777)),
    })
}

fn euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

/// What is to become of one file.
struct Change {
    path: PathBuf,
    now: Current,
    /// It stands where ours would and is not ours: left alone.
    foreign: bool,
    /// The bytes and mode it is to have; `None`: it is to be gone.
    then: Option<(Vec<u8>, u32)>,
}

impl Change {
    fn changes(&self) -> bool {
        self.now.held != self.then
    }

    fn action(&self) -> &'static str {
        match (&self.now.held, &self.then) {
            _ if self.foreign => "kept (not written by claudecat)",
            (now, then) if now == then => "unchanged",
            (None, _) => "create",
            (_, None) => "delete",
            _ => "update",
        }
    }

    /// The changed lines, `+` or `-` first. Lines that stay are not shown: in `config` they are
    /// the user's. `around`: show them too, two spaces in.
    fn diff(&self, around: bool) -> Vec<String> {
        let empty = (Vec::new(), FILE_MODE);
        let (now, now_mode) = self.now.held.as_ref().unwrap_or(&empty);
        let (then, then_mode) = self.then.as_ref().unwrap_or(&empty);
        let mut out = Vec::new();
        if self.now.held.is_some() && self.then.is_some() && now_mode != then_mode {
            out.push(format!("mode {now_mode:04o} -> {then_mode:04o}"));
        }
        out.extend(
            diff_lines(now, then)
                .into_iter()
                .filter(|(mark, _)| around || *mark != ' ')
                .map(|(mark, line)| {
                    let line = String::from_utf8_lossy(line);
                    format!("{mark}{}", printable(line.trim_end_matches(['\r', '\n'])))
                }),
        );
        out
    }

    /// The directory the file really is in, and whether others could put a file of theirs in the
    /// place of ours there.
    fn check_dir(&self) -> Result<(), String> {
        let dir = self.now.target.parent().unwrap_or(Path::new("/"));
        let shown = dir.display();
        let meta = match fs::metadata(dir) {
            // ~/.ssh, which is made
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            meta => meta.map_err(|e| format!("{shown}: {e}"))?,
        };
        if meta.uid() != euid() && meta.uid() != 0 {
            return Err(format!("{shown} is not this user's: nothing is written"));
        }
        // in a sticky directory only the owner of a file can put another in its place
        if meta.mode() & 0o1000 != 0 {
            return Ok(());
        }
        crate::fleet_keys::check_others_cannot_write(dir, &meta)
    }

    /// Bring the file to what it is to be, whole or not at all. `last_check` runs when all that
    /// is left to do is the step itself.
    fn write(&self, last_check: &dyn Fn() -> Result<(), String>) -> Result<(), String> {
        let shown = self.path.display();
        // an editor may have saved the file since it was read
        let unchanged = || match read_current(&self.path) {
            Ok(c) if c.held == self.now.held && c.target == self.now.target => Ok(()),
            Ok(_) => Err(format!("{shown} changed in the meantime: run it again")),
            Err(e) => Err(e),
        };
        let check = || last_check().and_then(|()| unchanged());
        match &self.then {
            None => {
                check()?;
                fs::remove_file(&self.now.target).map_err(|e| format!("{shown}: {e}"))
            }
            Some((bytes, mode)) => replace(&self.now.target, bytes, *mode, &|_| check()),
        }
    }

    /// The change back, to be written the same way: a file saved since is left alone.
    fn reversed(&self) -> Change {
        Change {
            path: self.path.clone(),
            now: Current {
                target: self.now.target.clone(),
                held: self.then.clone(),
            },
            foreign: false,
            then: self.now.held.clone(),
        }
    }
}

/// The lines of both texts in order, marked `-`, `+` or ` ` (in both): a longest common
/// subsequence of what is between the lines they start and end with alike.
fn diff_lines<'a>(old: &'a [u8], new: &'a [u8]) -> Vec<(char, &'a [u8])> {
    let (old, new): (Vec<_>, Vec<_>) = (lines(old).collect(), lines(new).collect());
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    let mut common = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = if a[i] == b[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let mut out: Vec<(char, &[u8])> = old[..head].iter().map(|l| (' ', *l)).collect();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out.push((' ', a[i]));
            (i, j) = (i + 1, j + 1);
        } else if j == b.len() || (i < a.len() && common[i + 1][j] >= common[i][j + 1]) {
            out.push(('-', a[i]));
            i += 1;
        } else {
            out.push(('+', b[j]));
            j += 1;
        }
    }
    out.extend(old[old.len() - tail..].iter().map(|l| (' ', *l)));
    out
}

/// A new file at `path` with exactly this mode, whatever the umask, and its bytes on the disk.
fn write_new(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path)?;
    let written = f
        .write_all(bytes)
        .and_then(|()| f.set_permissions(fs::Permissions::from_mode(mode)))
        .and_then(|()| f.sync_all());
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// Put `bytes` at `target` in one step: a temporary file beside it, synced, then renamed over
/// it. Whatever fails, `target` is the old file whole and the temporary file is gone.
fn replace(
    target: &Path,
    bytes: &[u8],
    mode: u32,
    before_rename: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let said = |e: std::io::Error| format!("{}: {e}", target.display());
    let dir = target.parent().unwrap_or(Path::new("/"));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(
        ".claudecat-ssh-config.{}.{nanos}.tmp",
        std::process::id()
    ));
    write_new(&tmp, bytes, mode).map_err(said)?;
    if let Err(e) = before_rename(&tmp).and_then(|()| fs::rename(&tmp, target).map_err(said)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    // the rename itself on the disk; the file is whole either way
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

/// Both files, the generated one first.
struct Plan {
    ssh_dir: PathBuf,
    generated: Change,
    config: Change,
}

impl Plan {
    /// `text`: what `claudecat.conf` is to hold; `None` takes it and our `Include` away.
    fn new(ssh_dir: &Path, text: Option<String>) -> Result<Plan, String> {
        match fs::metadata(ssh_dir) {
            Ok(m) if !m.is_dir() => {
                return Err(format!("{} is not a directory", ssh_dir.display()))
            }
            Ok(m) if m.uid() != euid() => {
                return Err(format!("{} is not this user's", ssh_dir.display()))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", ssh_dir.display())),
        }
        let path = ssh_dir.join(GENERATED);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "{} is a symlink, not the file claudecat writes: move it away",
                path.display()
            ));
        }
        let now = read_current(&path)?;
        let foreign = now
            .bytes()
            .is_some_and(|b| !b.starts_with(OWNED.as_bytes()));
        let remove = text.is_none();
        if foreign && !remove {
            return Err(format!(
                "{} was not written by claudecat: move it away",
                path.display()
            ));
        }
        let generated = Change {
            path,
            foreign,
            then: if foreign {
                now.held.clone()
            } else {
                text.map(|t| (t.into_bytes(), FILE_MODE))
            },
            now,
        };
        let path = ssh_dir.join("config");
        let now = read_current(&path)?;
        let then = match (&now.held, remove) {
            // only a file of ours says that the line is ours too
            (held, true) if generated.foreign || generated.now.held.is_none() => held.clone(),
            (None, true) => None,
            (None, false) => Some((with_include(b"", ssh_dir), FILE_MODE)),
            (Some((b, mode)), true) => Some((without_include(b), *mode)),
            (Some((b, mode)), false) => Some((with_include(b, ssh_dir), *mode)),
        };
        Ok(Plan {
            ssh_dir: ssh_dir.to_owned(),
            generated,
            config: Change {
                path,
                now,
                foreign: false,
                then,
            },
        })
    }

    fn changes(&self) -> bool {
        self.generated.changes() || self.config.changes()
    }

    /// `ok`, `missing` (no generated file, or no `Include` of it) or `differs`.
    fn state(&self) -> &'static str {
        let included = self
            .config
            .now
            .bytes()
            .is_some_and(|b| lines(b).any(|l| includes_ours(l, &self.ssh_dir)));
        if self.generated.now.held.is_none() || !included {
            "missing"
        } else if self.changes() {
            "differs"
        } else {
            "ok"
        }
    }

    fn check_dirs(&self) -> Result<(), String> {
        [&self.generated, &self.config]
            .into_iter()
            .filter(|c| c.changes())
            .try_for_each(Change::check_dir)
    }

    /// Ask ssh about `config` as it would be with `generated` for our file, both as copies in a
    /// directory of claudecat's own.
    fn ask_about_copy(
        &self,
        ssh: &Ssh,
        config: &[u8],
        generated: &[u8],
        question: Question,
    ) -> Result<Vec<Answer>, String> {
        let scratch = Scratch::new()?;
        let (file, ours) = (scratch.0.join("config"), scratch.0.join(GENERATED));
        write_new(&ours, generated, FILE_MODE)
            .and_then(|()| {
                let copied = spelled_out(config, &self.ssh_dir, &ours);
                write_new(&file, &copied, FILE_MODE)
            })
            .map_err(|e| format!("{}: {e}", scratch.0.display()))?;
        ssh.ask(Some(&file), question)
    }

    /// Ask ssh about the files as they now are: as it is run by anyone, when they are the ones
    /// it reads.
    fn ask_about_files(&self, ssh: &Ssh, question: Question) -> Result<Vec<Answer>, String> {
        if self.not_read_by_ssh().is_none() {
            return ssh.ask(None, question);
        }
        let bytes = |path: &Path| Ok::<_, String>(read_current(path)?.held.unwrap_or_default().0);
        self.ask_about_copy(
            ssh,
            &bytes(&self.config.path)?,
            &bytes(&self.generated.path)?,
            question,
        )
    }

    /// The `~/.ssh` ssh reads, when it is not the one of `$HOME`.
    fn not_read_by_ssh(&self) -> Option<PathBuf> {
        let its = passwd_home()?.join(".ssh");
        let same = its == self.ssh_dir
            || fs::canonicalize(&its)
                .is_ok_and(|i| fs::canonicalize(&self.ssh_dir).ok() == Some(i));
        (!same).then_some(its)
    }

    /// Write what changes; the path of the backup of `config`, when one was made. `last_check`
    /// runs right before each file is put in place, `verify` once all are: when anything fails,
    /// what was there before is put back.
    fn apply(
        &self,
        last_check: &dyn Fn() -> Result<(), String>,
        verify: &dyn Fn() -> Result<(), String>,
    ) -> Result<Option<PathBuf>, String> {
        if !self.changes() {
            return Ok(None);
        }
        let made_dir = !self.ssh_dir.exists();
        if made_dir {
            let shown = self.ssh_dir.display();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&self.ssh_dir)
                .and_then(|()| {
                    fs::set_permissions(&self.ssh_dir, fs::Permissions::from_mode(0o700))
                })
                .map_err(|e| format!("{shown} cannot be made: {e}"))?;
        }
        let mut backup = None;
        let mut written: Vec<&Change> = Vec::new();
        let outcome = (|| {
            last_check()?;
            if let Some(bytes) = self.config.now.bytes().filter(|_| self.config.changes()) {
                backup = Some(self.back_up(bytes)?);
            }
            // the file before the line that names it, and the line away before the file
            let mut steps = [&self.generated, &self.config];
            if self.generated.then.is_none() {
                steps.reverse();
            }
            for step in steps.into_iter().filter(|s| s.changes()) {
                step.write(last_check)?;
                written.push(step);
            }
            verify()
        })();
        let Err(why) = outcome else {
            return Ok(backup);
        };
        let failed: Vec<String> = written
            .iter()
            .rev()
            .filter_map(|step| step.reversed().write(&|| Ok(())).err())
            .collect();
        if failed.is_empty() {
            if let Some(b) = &backup {
                let _ = fs::remove_file(b);
            }
            if made_dir {
                // only when nothing else has come to stand in it
                let _ = fs::remove_dir(&self.ssh_dir);
            }
            return Err(format!(
                "{why}\nnothing is changed: the files are as before"
            ));
        }
        let kept = backup.map_or(String::new(), |b| {
            format!("; the old config is in {}", b.display())
        });
        Err(format!(
            "{why}\nthe old files could not all be put back: {}{kept}",
            failed.join("; ")
        ))
    }

    /// Copy `config` to a new file beside it, of this user alone. The dot in front keeps it out of
    /// an `Include config.*` of the user's own, by which it would include itself.
    fn back_up(&self, bytes: &[u8]) -> Result<PathBuf, String> {
        let stamp = crate::fleet_config::backup_stamp(crate::gate::unix_now());
        for n in 0.. {
            let more = if n == 0 {
                String::new()
            } else {
                format!("-{n}")
            };
            let path = self
                .ssh_dir
                .join(format!(".claudecat-backup-config-{stamp}{more}"));
            // empty at first, which harms nobody who includes it: one that did would include itself
            match write_new(&path, b"", FILE_MODE) {
                Ok(()) => {
                    let done = self
                        .check_not_included(&path)
                        .and_then(|()| replace(&path, bytes, FILE_MODE, &|_| Ok(())));
                    if let Err(e) = done {
                        let _ = fs::remove_file(&path);
                        return Err(e);
                    }
                    return Ok(path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        unreachable!("the loop has no end but a return")
    }

    fn check_not_included(&self, backup: &Path) -> Result<(), String> {
        let own = OwnConfig::read(&self.ssh_dir)?;
        let is_it = |file: &PathBuf| fs::canonicalize(file).ok() == fs::canonicalize(backup).ok();
        if own.files.iter().any(|(file, _)| is_it(file)) {
            return Err(format!(
                "an Include in {} would read the backup, {}: make it narrower",
                self.config.path.display(),
                backup.display()
            ));
        }
        Ok(())
    }
}

// ---- the commands ------------------------------------------------------------------

fn load() -> Result<(Vec<ListedHost>, NickList), String> {
    crate::fleet_cmd::with_store("ssh config", |s| Ok((s.list_hosts()?, s.list_nicks()?)))
}

/// A change every check before the write has passed.
struct Prepared {
    plan: Plan,
    own: OwnConfig,
    entries: Vec<Entry>,
    left_out: Vec<LeftOut>,
    ssh: Option<Ssh>,
    /// What ssh is asked of the files themselves, and what it says by them as they were, the
    /// system's config included.
    typed: Vec<String>,
    before: Vec<Answer>,
}

/// An address of nobody's (RFC 5737), to see that ssh takes a config at all.
const NOBODY: &str = "192.0.2.1";

/// The question for the files ssh reads itself. The system's config is not looked into, so there
/// may always be a `Match exec`.
fn all_of<'a>(names: &'a [String], with: &'a [Entry]) -> Question<'a> {
    Question {
        names,
        has_exec: true,
        with,
    }
}

/// Everything that is to hold before a write, for what the registry says, or for taking ours away
/// when `None`.
fn prepare(registry: Option<(Vec<ListedHost>, NickList)>) -> Result<Prepared, String> {
    let dir = Path::new(&crate::fleet_cmd::home()?).join(".ssh");
    let ssh = Ssh::find();
    let (mut registered, mut left_out, mut text) = (Vec::new(), Vec::new(), None);
    if let Some((rows, nicks)) = registry {
        let me = crate::fleet_cmd::host_arg(".")?;
        let program = std::env::current_exe()
            .map_err(|e| format!("claudecat's own path cannot be told: {e}"))?;
        registered = entries(&rows, &nicks, &me, &program)?;
        if let Some(ssh) = &ssh {
            left_out = leave_out_refused(ssh, &mut registered)?;
        }
        text = Some(render(&registered));
    }
    let remove = text.is_none();
    let plan = Plan::new(&dir, text)?;
    let own = OwnConfig::read(&dir)?;
    check_own_entries(&own, &registered)?;
    if plan.changes() {
        plan.check_dirs()?;
    }
    let names: Vec<String> = if remove {
        vec![NOBODY.to_owned()]
    } else {
        registered.iter().flat_map(|e| e.patterns.clone()).collect()
    };
    let mut typed = names.clone();
    let mut before = Vec::new();
    if let Some(ssh) = ssh.as_ref().filter(|_| !remove || plan.changes()) {
        let asked = Question {
            names: &names,
            has_exec: own.has_exec(),
            with: &[],
        };
        let bytes = |held: &Option<(Vec<u8>, u32)>| held.clone().unwrap_or_default().0;
        let mut without_ours = Vec::new();
        if !remove {
            let without: Vec<u8> = lines(&bytes(&plan.config.now.held))
                .filter(|l| !includes_ours(l, &dir))
                .flatten()
                .copied()
                .collect();
            let as_it_is = |e| format!("ssh does not take the config as it is: {e}");
            without_ours = plan
                .ask_about_copy(ssh, &without, b"", asked)
                .map_err(as_it_is)?;
            // a copy leaves out the system's config, so the files themselves are asked as well,
            // and what ours will do to them is told before they are there
            before = plan
                .ask_about_files(ssh, all_of(&names, &[]))
                .map_err(as_it_is)?;
            let more = with_user(
                &registered,
                crate::fleet_wsl::user_name().as_deref(),
                &before,
            );
            before.extend(
                plan.ask_about_files(ssh, all_of(&more, &[]))
                    .map_err(as_it_is)?,
            );
            typed.extend(more);
            plan.ask_about_files(ssh, all_of(&typed, &registered))
                .and_then(|after| check_answers(&registered, &before, &after))
                .map_err(|e| format!("{e}\nnothing is written"))?;
        }
        let (config, generated) = (bytes(&plan.config.then), bytes(&plan.generated.then));
        plan.ask_about_copy(ssh, &config, &generated, asked)
            .map_err(|e| format!("ssh does not take the result: {e}"))
            .and_then(|after| check_answers(&registered, &without_ours, &after))
            .map_err(|e| format!("{e}\nnothing is written"))?;
    }
    Ok(Prepared {
        plan,
        own,
        entries: registered,
        left_out,
        ssh,
        typed,
        before,
    })
}

impl Prepared {
    /// Write it, and see that ssh then goes by the files themselves where it should.
    fn apply(&self) -> Result<Option<PathBuf>, String> {
        let verify = || {
            let Some(ssh) = &self.ssh else { return Ok(()) };
            let after = self
                .plan
                .ask_about_files(ssh, all_of(&self.typed, &[]))
                .map_err(|e| format!("ssh does not take the files as written: {e}"))?;
            check_answers(&self.entries, &self.before, &after)
        };
        // what the user's files say is no matter to taking ours away
        let unchanged = || match self.plan.generated.then {
            Some(_) => self.own.check_unchanged(&self.plan.ssh_dir),
            None => Ok(()),
        };
        self.plan.apply(&unchanged, &verify)
    }
}

/// `fleet ssh config`: preview, or with `apply` write; with `remove` take ours away, for which
/// the registry is not read.
pub(crate) fn run(apply: bool, remove: bool, as_json: bool) -> Result<(), String> {
    let said = |e: String| format!("fleet ssh config: {e}");
    let registry = if remove { None } else { Some(load()?) };
    let prepared = prepare(registry).map_err(said)?;
    let Prepared { plan, left_out, .. } = &prepared;
    for l in left_out {
        eprintln!(
            "fleet ssh config: {} of {} is left out, as ssh here does not take it for a host name: {}",
            l.name, l.host, l.reason
        );
    }
    let mut notes = Vec::new();
    if prepared.ssh.is_none() {
        notes.push("ssh is not installed here, so the result is not checked with it".to_owned());
    }
    if let Some(its) = plan.not_read_by_ssh() {
        notes.push(format!(
            "ssh reads {}, the home of this user's passwd entry, and not the $HOME these files are in",
            its.display()
        ));
    }
    let changed = plan.changes();
    let kept = |b: &[u8]| lines(b).any(is_our_line);
    if remove
        && plan.generated.then == plan.generated.now.held
        && plan.config.now.bytes().is_some_and(kept)
    {
        notes.push(format!(
            "the Include line is kept: {} is not there as claudecat writes it, so the line may be yours",
            plan.generated.path.display()
        ));
    }
    let backup = if apply {
        prepared.apply().map_err(said)?
    } else {
        None
    };
    let files = [(&plan.generated, true), (&plan.config, false)];
    if as_json {
        let files: Vec<Value> = files
            .iter()
            .map(|(c, _)| {
                json!({
                    "path": c.path.display().to_string(),
                    "target": c.now.target.display().to_string(),
                    "action": c.action(),
                    "diff": c.diff(false),
                })
            })
            .collect();
        println!(
            "{}",
            crate::fleet_sessions::shown_value(&json!({
                "remove": remove,
                "changed": changed,
                "applied": apply && changed,
                "backup": backup.map(|b| b.display().to_string()),
                "files": files,
                "notes": notes,
                "left_out": left_out,
            }))
        );
        return Ok(());
    }
    for (c, around) in files {
        let link = if c.now.target == c.path {
            String::new()
        } else {
            format!(" (a link to {})", c.now.target.display())
        };
        println!("{}: {}{link}", c.path.display(), c.action());
        if c.changes() {
            for line in c.diff(around) {
                println!("{line}");
            }
        }
    }
    for note in notes {
        println!("note: {note}");
    }
    if let Some(b) = backup {
        println!("backup: {}", b.display());
    }
    match (changed, apply) {
        (false, _) => println!("nothing to change"),
        (true, true) => println!("written"),
        (true, false) => println!("preview: nothing is written; add --apply to write it"),
    }
    Ok(())
}

/// For `fleet ssh status`, whether this machine's files match the registry: `ok`, `missing`,
/// `differs`, `conflict` when `fleet ssh config` would refuse, or `unknown` when the registry
/// cannot be read; and the reason for the last two.
pub(crate) fn state() -> (&'static str, Option<String>) {
    let registry = match load() {
        Ok(registry) => registry,
        Err(e) => return ("unknown", Some(e)),
    };
    match prepare(Some(registry)) {
        Ok(prepared) => (prepared.plan.state(), None),
        Err(e) => ("conflict", Some(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Stopped at the last moment before the rename, the file is the old one whole and the new
    /// bytes stand only in a temporary file beside it; a failure there leaves no such file.
    #[test]
    fn an_interrupted_write_leaves_the_old_file_whole() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("config");
        fs::write(&path, "old").unwrap();
        let mode = fs::metadata(&path).unwrap().mode() & 0o7777;
        let change = Change {
            now: read_current(&path).unwrap(),
            then: Some((b"new and longer".to_vec(), mode)),
            path: path.clone(),
            foreign: false,
        };
        let e = change
            .write(&|| {
                let all = names(t.path());
                let tmp = all.iter().find(|n| n.ends_with(".tmp")).unwrap();
                assert_eq!(fs::read(t.path().join(tmp)).unwrap(), b"new and longer");
                assert_eq!(fs::read(&path).unwrap(), b"old");
                Err("stopped".to_owned())
            })
            .unwrap_err();
        assert_eq!(e, "stopped");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names(t.path()), ["config"]);

        // saved by an editor in between: theirs stays
        let e = change
            .write(&|| fs::write(&path, "theirs").map_err(|e| e.to_string()))
            .unwrap_err();
        assert!(e.contains("changed in the meantime"), "{e}");
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(names(t.path()), ["config"]);
    }

    /// The way back checks at the same last moment: what an editor saved while the old bytes were
    /// on their way stays.
    #[test]
    fn a_file_saved_during_the_way_back_is_left_alone() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("config");
        for old in [Some("old"), None] {
            let _ = fs::remove_file(&path);
            if let Some(old) = old {
                write_new(&path, old.as_bytes(), FILE_MODE).unwrap();
            }
            let change = Change {
                now: read_current(&path).unwrap(),
                then: Some((b"new".to_vec(), FILE_MODE)),
                path: path.clone(),
                foreign: false,
            };
            change.write(&|| Ok(())).unwrap();
            let e = change
                .reversed()
                .write(&|| fs::write(&path, "theirs").map_err(|e| e.to_string()))
                .unwrap_err();
            assert!(e.contains("changed in the meantime"), "{e}");
            assert_eq!(fs::read(&path).unwrap(), b"theirs");
            assert_eq!(names(t.path()), ["config"]);

            fs::write(&path, "new").unwrap();
            change.reversed().write(&|| Ok(())).unwrap();
            assert_eq!(fs::read(&path).ok().as_deref(), old.map(str::as_bytes));
        }
    }

    #[test]
    fn a_failed_rename_leaves_no_temporary_file() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("config");
        fs::create_dir(&target).unwrap();
        assert!(replace(&target, b"x", FILE_MODE, &|_| Ok(())).is_err());
        assert_eq!(names(t.path()), ["config"]);
    }

    #[test]
    fn a_line_is_read_as_ssh_reads_it() {
        let read = |l: &str| directive(l.as_bytes());
        let is =
            |k: &str, a: &[&str]| Some((k.to_owned(), a.iter().map(|s| (*s).to_owned()).collect()));
        assert_eq!(read("  Host a  b\r\n"), is("host", &["a", "b"]));
        assert_eq!(read("HOST = \"a b\" c # d"), is("host", &["a b", "c"]));
        assert_eq!(read("Port=22"), is("port", &["22"]));
        assert_eq!(read("  # Host a"), None);
        assert_eq!(read(" \r\n"), None);
    }

    #[test]
    fn an_entry_goes_elsewhere_only_by_what_ssh_could_take() {
        let to = Endpoint {
            user: "me".to_owned(),
            address: "a.example".to_owned(),
            port: 7,
        };
        let dir = Path::new("/nonexistent/.ssh");
        let conflict = |text: &str| {
            let mut own = OwnConfig::default();
            let path = dir.join("config");
            let lines = own.file(text.as_bytes().to_vec(), path, dir, 0).unwrap();
            Own::of(&lines, "a", &to, false).conflict(Some("me"))
        };
        assert_eq!(conflict(""), None);
        assert_eq!(conflict("Match all\n Port 9\n"), None);
        assert_eq!(conflict("Host b\n Port 9\nHost * !a\n User u\n"), None);
        // `host` goes by the HostName found so far, here the registered one
        let named = "Host a\n HostName %h.example\nMatch host a.example\n Port";
        assert_eq!(conflict(&format!("{named} 7\n")), None);
        let said = conflict(&format!("{named} 9\n")).unwrap();
        assert!(
            said.contains("config:1") && said.contains("me@a.example:9"),
            "{said}"
        );
        // what may or may not hold leaves both open
        let said = conflict("Match user x\n Port 9\nHost a\n HostName a.example\n Port 7\n");
        assert!(said.unwrap().contains("me@a.example:?"));
    }

    #[test]
    fn the_registered_user_is_typed_only_where_it_may_say_more() {
        let entries = [Entry {
            host: "a".to_owned(),
            patterns: vec!["a".to_owned(), "b".to_owned()],
            to: Endpoint {
                user: "ann".to_owned(),
                address: "192.0.2.10".to_owned(),
                port: 22,
            },
            lan: None,
        }];
        let said = |name: &str, user: &str| Answer {
            name: name.to_owned(),
            out: format!("user {user}\n"),
        };
        let answers = [
            said("a", "ann"),
            said("a", "ann"),
            said("b", "me"),
            said("b", "me"),
        ];
        assert_eq!(with_user(&entries, Some("ann"), &answers), ["ann@b"]);
        assert_eq!(
            with_user(&entries, Some("me"), &answers),
            ["ann@a", "ann@b"]
        );
        assert_eq!(with_user(&entries, None, &answers), ["ann@a", "ann@b"]);
        assert_eq!(entry_of(&entries, "ann@b").unwrap().host, "a");
    }

    #[test]
    fn the_diff_shows_the_lines_that_change() {
        let shown: String = diff_lines(b"a\nb\nc\n", b"a\nx\nc\nd\n")
            .into_iter()
            .map(|(m, l)| format!("{m}{}", String::from_utf8_lossy(l)))
            .collect();
        assert_eq!(shown, " a\n-b\n+x\n c\n+d\n");
    }
}
