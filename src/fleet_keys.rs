//! `claudecat fleet keys`: the fleet's ssh public keys, handed round through Turso
//! (`claudecat_fleet_keys`). The table only carries keys: no machine lets one in until a person
//! on that machine has trusted it by its fingerprint (`trust`), and `sync` only ever appends a
//! trusted key to `~/.ssh/authorized_keys`, never deleting or rewriting a line. Only public keys
//! are read, stored or printed: a file is opened only when its name ends in `.pub`.
use crate::fleet_sessions::{cell, check_key, is_control, printable, rows_of, unreadable, Cell};
use crate::fleet_store::{execute, text_arg, Http, Store};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

pub const CREATE_KEYS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_keys (host TEXT NOT NULL, fingerprint TEXT NOT NULL, key TEXT NOT NULL, comment TEXT, updated_at TEXT NOT NULL, PRIMARY KEY(host, fingerprint))";
pub const UPSERT_KEY_SQL: &str = "INSERT INTO claudecat_fleet_keys (host, fingerprint, key, comment, updated_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT(host, fingerprint) DO UPDATE SET key = excluded.key, comment = excluded.comment, updated_at = excluded.updated_at";
pub const DELETE_OTHER_KEYS_SQL: &str =
    "DELETE FROM claudecat_fleet_keys WHERE host = ? AND fingerprint <> ?";
pub const SELECT_KEYS_SQL: &str = "SELECT host, fingerprint, key, comment, updated_at FROM claudecat_fleet_keys ORDER BY host, fingerprint";

/// The file of this machine's trusted keys, in its data directory (never in Turso).
pub const TRUSTED_FILE: &str = "fleet-trusted-keys";
/// What a row that looks like a private key says instead of anything of it.
pub const PRIVATE_HIDDEN: &str = "looks like a private key; hidden";
/// What `sync` writes after the key in an `authorized_keys` line: `claudecat-fleet:<host>`.
pub const LINE_COMMENT_PREFIX: &str = "claudecat-fleet:";
/// The public key files `publish` looks for, in order.
pub const DEFAULT_KEY_FILES: [&str; 3] = ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"];
/// The fewest bits an `ssh-rsa` key may have.
pub const MIN_RSA_BITS: u32 = 3072;
/// The key types taken.
pub const ACCEPTED_TYPES: [&str; 5] = [
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "ssh-rsa",
];
/// How long `fleet keys trust`, `untrust` and `sync` wait for the trust file's lock.
pub const LOCK_WAIT_MANUAL: std::time::Duration = std::time::Duration::from_secs(30);
/// How long `fleet ensure`'s keys step waits for it.
pub const LOCK_WAIT_ENSURE: std::time::Duration = std::time::Duration::from_secs(5);
/// The most of a `.pub` file that is read: a 16384-bit RSA key is under 3 KiB.
const MAX_PUB_BYTES: u64 = 16 * 1024;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8], pad: bool) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(B64[((n >> (18 - 6 * i)) & 63) as usize]));
            } else if pad {
                out.push('=');
            }
        }
    }
    out
}

/// Standard base64 with its padding, and only as it is written canonically: text that would
/// not encode back to itself is refused, so one key has one text.
fn b64_decode(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || !text.len().is_multiple_of(4) {
        return None;
    }
    let bytes = text.as_bytes();
    let pads = bytes.iter().rev().take_while(|&&c| c == b'=').count();
    if pads > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in &bytes[..bytes.len() - pads] {
        let v = B64.iter().position(|&x| x == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (b64_encode(&out, true) == text).then_some(out)
}

/// The SSH wire format's `string`s, one after another.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn string(&mut self) -> Option<&'a [u8]> {
        let len = u32::from_be_bytes(self.0.get(..4)?.try_into().ok()?) as usize;
        let rest = &self.0[4..];
        if rest.len() < len {
            return None;
        }
        let (s, rest) = rest.split_at(len);
        self.0 = rest;
        Some(s)
    }
}

/// The bits of a positive mpint.
fn mpint_bits(n: &[u8]) -> u32 {
    let n: &[u8] = match n.iter().position(|&b| b != 0) {
        Some(i) => &n[i..],
        None => return 0,
    };
    (n.len() as u32 - 1) * 8 + (8 - n[0].leading_zeros())
}

/// One public key, checked: an accepted type, a blob of that type, no options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    pub kind: String,
    /// The key's base64, as written.
    pub blob_b64: String,
    pub comment: Option<String>,
    pub bits: u32,
    blob: Vec<u8>,
}

impl PublicKey {
    /// `type base64`: what a key is compared by, whatever its comment.
    pub fn body(&self) -> String {
        format!("{} {}", self.kind, self.blob_b64)
    }

    /// `SHA256:<base64 without padding>`, as `ssh-keygen -lf` prints it.
    pub fn fingerprint(&self) -> String {
        format!("SHA256:{}", b64_encode(&Sha256::digest(&self.blob), false))
    }
}

/// One line of a public key, as a `.pub` file or the table's `key` column holds it. No error
/// repeats the text it was given: a private key handed in by mistake is never echoed.
pub fn parse_public_key(line: &str) -> Result<PublicKey, String> {
    if line.contains("PRIVATE KEY") {
        return Err("this is a private key; only a public key is read".into());
    }
    let line = line.trim();
    if line.is_empty() {
        return Err("there is no key: the text is empty".into());
    }
    if line.contains(['\n', '\r']) {
        return Err("a public key is one line; this text has more".into());
    }
    if line.chars().any(|c| c != '\t' && is_control(c)) {
        return Err("the line has a control character".into());
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    let kind = words[0];
    if !ACCEPTED_TYPES.contains(&kind) {
        if words[1..].iter().any(|w| ACCEPTED_TYPES.contains(w)) {
            return Err("options before the key (command=, from=, no-pty, …) are not accepted: only a plain public key".into());
        }
        return Err(format!(
            "its first word is not an accepted key type ({})",
            ACCEPTED_TYPES.join(", ")
        ));
    }
    let b64 = words
        .get(1)
        .ok_or_else(|| format!("there is no key after `{kind}`"))?;
    let blob = b64_decode(b64).ok_or("the key is not base64")?;
    let mut r = Reader(&blob);
    let cut = || format!("the {kind} key is cut short");
    let inner = r.string().ok_or_else(cut)?;
    if inner != kind.as_bytes() {
        return Err(format!(
            "the key inside is of another type than `{kind}` on the line"
        ));
    }
    let bits = match kind {
        "ssh-ed25519" => {
            if r.string().ok_or_else(cut)?.len() != 32 {
                return Err("an ssh-ed25519 key is 32 bytes".into());
            }
            256
        }
        "ssh-rsa" => {
            let _e = r.string().ok_or_else(cut)?;
            let bits = mpint_bits(r.string().ok_or_else(cut)?);
            if bits < MIN_RSA_BITS {
                return Err(format!(
                    "an ssh-rsa key of {bits} bits: at least {MIN_RSA_BITS} are needed"
                ));
            }
            bits
        }
        _ => {
            let curve = kind.trim_start_matches("ecdsa-sha2-");
            if r.string().ok_or_else(cut)? != curve.as_bytes() {
                return Err(format!(
                    "the curve inside the key is not the type's {curve}"
                ));
            }
            let (bits, len) = match curve {
                "nistp256" => (256, 65),
                "nistp384" => (384, 97),
                _ => (521, 133),
            };
            let q = r.string().ok_or_else(cut)?;
            if q.len() != len || q[0] != 4 {
                return Err(format!(
                    "the {curve} point is not {len} bytes, uncompressed"
                ));
            }
            bits
        }
    };
    if !r.0.is_empty() {
        return Err(format!("the {kind} key has bytes after its end"));
    }
    let comment = (words.len() > 2).then(|| words[2..].join(" "));
    Ok(PublicKey {
        kind: kind.to_owned(),
        blob_b64: (*b64).to_owned(),
        comment,
        bits,
        blob,
    })
}

/// What follows the options of an `authorized_keys` line: they end at the first whitespace
/// outside double quotes (a quote may be escaped with a backslash inside them).
fn after_options(line: &str) -> &str {
    let (mut quoted, mut escaped) = (false, false);
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => return line[i..].trim_start(),
            _ => {}
        }
    }
    ""
}

/// The key bodies (`type base64`) of every key in an `authorized_keys` text, options or not.
pub fn installed_bodies(authorized: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for line in authorized.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let first = line.split_whitespace().next().unwrap_or_default();
        let key = if ACCEPTED_TYPES.contains(&first) {
            line
        } else {
            after_options(line)
        };
        let mut words = key.split_whitespace();
        if let (Some(kind), Some(b64)) = (words.next(), words.next()) {
            if ACCEPTED_TYPES.contains(&kind) {
                out.insert(format!("{kind} {b64}"));
            }
        }
    }
    out
}

/// One row of the table as it was read, held to the rules again: `invalid` says why it cannot
/// be used (it is listed, never used).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRow {
    pub host: String,
    pub fingerprint: String,
    pub key: Option<String>,
    pub comment: Option<String>,
    pub updated_at: Option<String>,
    pub invalid: Option<String>,
    pub parsed: Option<PublicKey>,
}

/// A row from its fields, checked: the host is a key, the key is a public key of an accepted
/// type, and the fingerprint is the one the key itself has.
pub fn key_row(
    host: &str,
    fingerprint: &str,
    key: Option<&str>,
    comment: Option<&str>,
    updated_at: Option<&str>,
) -> KeyRow {
    let mut row = KeyRow {
        host: host.to_owned(),
        fingerprint: fingerprint.to_owned(),
        key: key.map(str::to_owned),
        comment: comment.map(str::to_owned),
        updated_at: updated_at.map(str::to_owned),
        invalid: None,
        parsed: None,
    };
    let private = row.looks_private();
    let checked = (|| -> Result<PublicKey, String> {
        if private {
            return Err(PRIVATE_HIDDEN.into());
        }
        check_key("host", host)?;
        let parsed = parse_public_key(key.ok_or("the key is missing")?)?;
        let own = parsed.fingerprint();
        if own != fingerprint {
            return Err(format!(
                "the fingerprint on the table is {}, but the key's own is {own}",
                printable(fingerprint)
            ));
        }
        if comment.is_some_and(|c| c.chars().any(is_control)) {
            return Err("the comment has a control character".into());
        }
        Ok(parsed)
    })();
    match checked {
        Ok(parsed) => row.parsed = Some(parsed),
        Err(e) => row.invalid = Some(e),
    }
    row
}

impl KeyRow {
    /// Every text of the row as the table gave it, each of which may be printed. The fields are
    /// taken apart by name with nothing left over: a field added to `KeyRow` does not compile
    /// until it is put here or said not to be text from the table.
    fn table_texts(&self) -> [Option<&str>; 5] {
        let KeyRow {
            host,
            fingerprint,
            key,
            comment,
            updated_at,
            invalid: _, // ours: why the row is invalid
            parsed: _,  // ours: the key, parsed
        } = self;
        [
            Some(host.as_str()),
            Some(fingerprint.as_str()),
            key.as_deref(),
            comment.as_deref(),
            updated_at.as_deref(),
        ]
    }

    /// Whether any of its texts has a private key's words in it: then nothing of it is shown
    /// but its host and fingerprint, and those only when they are clear of them.
    pub fn looks_private(&self) -> bool {
        self.table_texts().into_iter().flatten().any(looks_private)
    }
}

/// Whether a text has a private key's words in it: nothing of it is shown.
fn looks_private(text: &str) -> bool {
    text.contains("PRIVATE KEY")
}

/// One row as Turso sent it.
fn read_key_cells(row: &Value) -> KeyRow {
    const COLUMNS: [(usize, &str, bool); 5] = [
        (0, "host", false),
        (1, "fingerprint", false),
        (2, "key", false),
        (3, "comment", true),
        (4, "updated_at", false),
    ];
    let cells: Vec<Cell> = (0..5).map(|i| cell(row, i)).collect();
    let text = |i: usize| cells[i].text();
    let mut read = key_row(
        text(0).unwrap_or_default(),
        text(1).unwrap_or_default(),
        text(2),
        text(3),
        text(4),
    );
    if read.invalid.as_deref() == Some(PRIVATE_HIDDEN) {
        return read;
    }
    if let Some(clauses) = unreadable(&cells, &COLUMNS) {
        read.invalid = Some(format!("cannot be read: {clauses}"));
        read.parsed = None;
    }
    read
}

/// One key this machine trusts: the host it was trusted for, its fingerprint and its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trusted {
    pub host: String,
    pub fingerprint: String,
    pub body: String,
}

fn euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

fn is_link_error(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::ELOOP)
}

/// `path`'s directory, `.` for a bare name.
fn dir_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Make `dir` and what is missing above it, each 0700 from its making.
fn make_dir(dir: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{} cannot be made: {e}", dir.display()))
}

/// `dir` and every directory above it, up to `/`, judged by `lstat` on the path resolved once:
/// each is this user's (or root's, above the home: inside the home only this user's), and none
/// could be written by group or other. The one exception is a directory of root's with the
/// sticky bit (`/tmp`): others may write it, so long as the directory below it is this user's
/// and written by no one else. Then no one but this user and root can rename or replace any
/// directory on the way, and the path judged is the path opened.
fn check_dirs(dir: &Path, home: &Path) -> Result<PathBuf, String> {
    let dir = fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let home = fs::canonicalize(home).ok();
    let me = euid();
    let chain: Vec<&Path> = dir.ancestors().collect();
    let mut below: Option<fs::Metadata> = None;
    for at in chain {
        let shown = at.display();
        let meta = fs::symlink_metadata(at).map_err(|e| format!("{shown}: {e}"))?;
        if !meta.is_dir() {
            return Err(format!("{shown} is not a directory"));
        }
        let in_home = home.as_deref().is_some_and(|h| at.starts_with(h));
        if meta.uid() != me && (in_home || meta.uid() != 0) {
            return Err(format!(
                "{shown} is neither this user's nor root's: nothing under it is trusted"
            ));
        }
        if meta.mode() & 0o022 != 0 {
            let sticky_root = meta.uid() == 0 && meta.mode() & 0o1000 != 0;
            let below_mine = below
                .as_ref()
                .is_some_and(|b| b.uid() == me && b.mode() & 0o022 == 0);
            if !(sticky_root && below_mine) {
                return Err(format!(
                    "others could write {shown} (mode {:04o}): nothing under it is trusted; `chmod go-w {shown}`, or keep claudecat's data directory elsewhere (CLAUDECAT_DATA_DIR)",
                    meta.mode() & 0o7777
                ));
            }
        }
        below = Some(meta);
    }
    Ok(dir)
}

/// The trust file at `path`, by its directory resolved once and judged by `check_dirs`: the
/// path every later open, lock and rename must use, never `path` again (a link on it could be
/// swapped after the check). `make`: the directory is made when it is not there; without it,
/// None for a directory that is not there.
fn resolve_trust(path: &Path, home: &Path, make: bool) -> Result<Option<PathBuf>, String> {
    let dir = dir_of(path);
    if make {
        make_dir(dir)?;
    } else if matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    let real = check_dirs(dir, home)?;
    Ok(Some(real.join(path.file_name().unwrap_or_default())))
}

/// The trusted keys in `path`: none when there is no file. The file is opened once, not
/// following a link, and held to the rules through that one descriptor: this user's, a plain
/// file, 0600; its directories up to `home` this user's and written by no one else.
pub fn load_trusted(path: &Path, home: &Path) -> Result<Vec<Trusted>, String> {
    let Some(path) = resolve_trust(path, home, false)? else {
        return Ok(Vec::new());
    };
    let path = path.as_path();
    let shown = path.display();
    let f = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) if is_link_error(&e) => {
            return Err(format!("{shown} is a link: only a plain file is read"))
        }
        Err(e) => return Err(format!("{shown} cannot be read: {e}")),
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("{shown} cannot be read: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a plain file"));
    }
    if meta.uid() != euid() {
        return Err(format!("{shown} is not this user's"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "others could read or write {shown} (mode {:04o}); make it 0600",
            meta.mode() & 0o7777
        ));
    }
    let mut text = String::new();
    (&f).read_to_string(&mut text)
        .map_err(|e| format!("{shown} cannot be read: {e}"))?;
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = || {
            format!(
                "line {} of {shown} is not `host fingerprint type base64`",
                n + 1
            )
        };
        let words: Vec<&str> = line.split_whitespace().collect();
        let [host, fingerprint, kind, b64] = words[..] else {
            return Err(bad());
        };
        let key = parse_public_key(&format!("{kind} {b64}")).map_err(|_| bad())?;
        if key.fingerprint() != fingerprint || check_key("host", host).is_err() {
            return Err(bad());
        }
        out.push(Trusted {
            host: host.to_owned(),
            fingerprint: fingerprint.to_owned(),
            body: key.body(),
        });
    }
    Ok(out)
}

/// The trust file's lock, held until it is dropped: `<file>.lock` beside it, `flock`ed
/// exclusively. Whoever reads the trusted keys to change them, or to write authorized_keys from
/// them, holds it from the reading to the end of the writing.
pub struct TrustLock {
    _file: fs::File,
}

pub fn lock_trusted(
    path: &Path,
    home: &Path,
    wait: std::time::Duration,
) -> Result<TrustLock, String> {
    let path = resolve_trust(path, home, true)?.unwrap_or_default();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let lock = dir_of(&path).join(format!("{name}.lock"));
    let shown = lock.display();
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock)
        .map_err(|e| format!("{shown} cannot be opened: {e}"))?;
    // tried without blocking, again and again, until `wait` is over: never waited on for good
    try_until(
        || {
            // SAFETY: the descriptor is open for as long as `f` is.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        },
        wait,
        &shown,
    )?;
    Ok(TrustLock { _file: f })
}

/// Call `try_once` until it is Ok or `wait` is over. A try that says held (EWOULDBLOCK) or
/// interrupted (EINTR) is tried again, and both look at the deadline; any other error ends it.
fn try_until(
    mut try_once: impl FnMut() -> std::io::Result<()>,
    wait: std::time::Duration,
    shown: &impl std::fmt::Display,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let Err(e) = try_once() else {
            return Ok(());
        };
        match e.raw_os_error() {
            Some(libc::EINTR) | Some(libc::EWOULDBLOCK) => {}
            _ => return Err(format!("{shown} cannot be locked: {e}")),
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "the lock {shown} is held by another fleet keys trust, untrust or sync, and was not let go within {} s: nothing was done; run it again once that one is done",
                wait.as_secs_f32()
            ));
        }
        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(50)));
    }
}

/// Read the trusted keys, change them with `f`, and write them back when they changed, all of
/// it under the trust file's lock. `after_read` is a seam of the tests: it runs between the
/// reading and the writing.
pub fn update_trusted<T>(
    path: &Path,
    home: &Path,
    wait: std::time::Duration,
    after_read: &dyn Fn(),
    f: impl FnOnce(&mut Vec<Trusted>) -> Result<T, String>,
) -> Result<T, String> {
    update_trusted_with(path, home, wait, &|| {}, after_read, f)
}

/// `update_trusted`, with `after_check` (a seam of the tests) run once the directory was
/// resolved and checked, before anything is opened: the lock, the reading and the writing all
/// go by that resolved path.
pub fn update_trusted_with<T>(
    path: &Path,
    home: &Path,
    wait: std::time::Duration,
    after_check: &dyn Fn(),
    after_read: &dyn Fn(),
    f: impl FnOnce(&mut Vec<Trusted>) -> Result<T, String>,
) -> Result<T, String> {
    let path = resolve_trust(path, home, true)?.unwrap_or_default();
    let path = path.as_path();
    after_check();
    let _lock = lock_trusted(path, home, wait)?;
    let mut list = load_trusted(path, home)?;
    let before = list.clone();
    after_read();
    let out = f(&mut list)?;
    if list != before {
        save_trusted(path, &list)?;
    }
    Ok(out)
}

/// Write the trusted keys to `path` whole: 0600 from its making, by a rename.
pub fn save_trusted(path: &Path, trusted: &[Trusted]) -> Result<(), String> {
    let shown = path.display();
    let fail = |e: std::io::Error| format!("{shown} cannot be written: {e}");
    let dir = dir_of(path);
    make_dir(dir)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
    let text: String = trusted
        .iter()
        .map(|t| format!("{} {} {}\n", t.host, t.fingerprint, t.body))
        .collect();
    let written = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.map_err(fail)
}

/// The `authorized_keys` line `sync` writes for `host`'s key.
pub fn authorized_line(host: &str, body: &str) -> String {
    format!("{body} {LINE_COMMENT_PREFIX}{host}")
}

fn is_trusted(host: &str, key: &PublicKey, trusted: &[Trusted]) -> bool {
    let (fingerprint, body) = (key.fingerprint(), key.body());
    trusted
        .iter()
        .any(|t| t.host == host && t.fingerprint == fingerprint && t.body == body)
}

/// How a row stands on this machine: `invalid`, `self`, `installed`, `trusted` or `untrusted`.
pub fn status(
    row: &KeyRow,
    me: Option<&str>,
    trusted: &[Trusted],
    installed: &HashSet<String>,
) -> &'static str {
    let Some(key) = &row.parsed else {
        return "invalid";
    };
    if me == Some(row.host.as_str()) {
        "self"
    } else if installed.contains(&key.body()) {
        "installed"
    } else if is_trusted(&row.host, key, trusted) {
        "trusted"
    } else {
        "untrusted"
    }
}

/// One key `sync` appends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Addition {
    pub host: String,
    pub fingerprint: String,
    pub line: String,
}

/// The keys to append: on the table, valid, not this machine's, trusted here for that host by
/// that very fingerprint and body, and not in `authorized_keys` yet. Each body once.
pub fn plan_sync(
    rows: &[KeyRow],
    me: Option<&str>,
    trusted: &[Trusted],
    installed: &HashSet<String>,
) -> Vec<Addition> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        if status(row, me, trusted, installed) != "trusted" {
            continue;
        }
        let Some(key) = &row.parsed else { continue };
        if seen.insert(key.body()) {
            out.push(Addition {
                host: row.host.clone(),
                fingerprint: key.fingerprint(),
                line: authorized_line(&row.host, &key.body()),
            });
        }
    }
    out
}

/// Trusted keys whose host has other keys on the table now and not this one: the trust stays
/// with the old key and does not carry over.
pub fn replaced(rows: &[KeyRow], trusted: &[Trusted]) -> Vec<(Trusted, Vec<String>)> {
    let mut out = Vec::new();
    for t in trusted {
        let now: Vec<&PublicKey> = rows
            .iter()
            .filter(|r| r.host == t.host)
            .filter_map(|r| r.parsed.as_ref())
            .collect();
        if !now.is_empty() && !now.iter().any(|k| k.fingerprint() == t.fingerprint) {
            out.push((t.clone(), now.iter().map(|k| k.fingerprint()).collect()));
        }
    }
    out
}

/// What to do about a refusal: claudecat will not go round it.
const BY_HAND: &str = "or add the key by hand: its line is `<type> <base64> claudecat-fleet:<host>`, the key as `claudecat fleet keys --json` shows it";

/// `authorized_keys`, opened once and judged through that descriptor, its text read from it.
pub struct Authorized {
    ssh_dir: PathBuf,
    /// None: there is no such file (or no `~/.ssh`) yet.
    file: Option<fs::File>,
    /// Opened to append as well as to read; false for a read-only file, or when asked to read.
    writable: bool,
    /// What it held when it was opened.
    pub text: String,
}

fn authorized_open_flags(o: &mut fs::OpenOptions) -> &mut fs::OpenOptions {
    o.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
}

/// The refusal of an `authorized_keys` that is a link.
fn authorized_link(shown: &impl std::fmt::Display) -> String {
    format!("{shown} is a symlink; claudecat writes only to a real authorized_keys file, never through a link: make it a plain file, {BY_HAND}")
}

/// Open `<ssh_dir>/authorized_keys` the one safe way, to plan by and, with `write`, to append to:
/// `~/.ssh` held to `check_ssh_dir` (not made: a missing one is an empty file), the file opened
/// once with `O_NOFOLLOW|O_NONBLOCK` (a link refused, a fifo not waited on), then by `fstat` on
/// that descriptor a plain file and this user's, and its text read from it. A file that may not
/// be written is opened to read: it is refused only when something is to be appended.
pub fn open_authorized(ssh_dir: &Path, write: bool) -> Result<Authorized, String> {
    open_authorized_with(ssh_dir, write, &|_| {})
}

/// `open_authorized`, with `after` (a seam of the tests) run with `"opened"` once the file is
/// open and checked, and with `"read"` once it was read.
pub fn open_authorized_with(
    ssh_dir: &Path,
    write: bool,
    after: &dyn Fn(&str),
) -> Result<Authorized, String> {
    let mut out = Authorized {
        ssh_dir: ssh_dir.to_owned(),
        file: None,
        writable: write,
        text: String::new(),
    };
    if !check_ssh_dir(ssh_dir, false)? {
        return Ok(out);
    }
    let path = ssh_dir.join("authorized_keys");
    let shown = path.display();
    let mut opened = authorized_open_flags(&mut fs::OpenOptions::new())
        .append(write)
        .open(&path);
    if write && matches!(&opened, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied) {
        out.writable = false;
        opened = authorized_open_flags(&mut fs::OpenOptions::new()).open(&path);
    }
    let f = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) if is_link_error(&e) => return Err(authorized_link(&shown)),
        Err(e) => return Err(format!("{shown} cannot be opened: {e}")),
    };
    check_authorized_fd(&f, &shown)?;
    after("opened");
    (&f).read_to_string(&mut out.text)
        .map_err(|e| format!("{shown} cannot be read: {e}"))?;
    after("read");
    if looks_private(&out.text) {
        // what it holds is not said, and not kept
        out.text.clear();
        return Err(format!(
            "{shown} holds a private key: claudecat reads and writes only a file of public keys, and shows nothing from it; take the private key out of it (it is not an authorized_keys) and run it again, {BY_HAND}"
        ));
    }
    out.file = Some(f);
    Ok(out)
}

/// The opened `authorized_keys`, by `fstat`: a plain file of this user's.
fn check_authorized_fd(f: &fs::File, shown: &impl std::fmt::Display) -> Result<(), String> {
    let meta = f.metadata().map_err(|e| format!("{shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!(
            "{shown} is not a plain file: nothing is read from it or written to it; make it a plain file, {BY_HAND}"
        ));
    }
    if meta.uid() != euid() {
        return Err(format!(
            "{shown} is not this user's: nothing is written; give it back to this user, {BY_HAND}"
        ));
    }
    if meta.nlink() > 1 {
        return Err(format!(
            "{shown} has {} names (hard links): it may be another file, a private key, under a second name, so nothing is read from it or written to it; make it a plain file of its own (copy it, remove the old name), {BY_HAND}",
            meta.nlink()
        ));
    }
    Ok(())
}

impl Authorized {
    /// Append the lines whose key is not there yet, through the descriptor it was read from:
    /// the file made (0600, `O_CREAT|O_EXCL`) and `~/.ssh` (0700) when they are not there.
    /// Nothing that is there is changed. Returns the lines appended.
    pub fn append(&mut self, lines: &[String]) -> Result<Vec<String>, String> {
        let mut have = installed_bodies(&self.text);
        let added: Vec<String> = lines
            .iter()
            .filter(|line| {
                installed_bodies(line)
                    .into_iter()
                    .next()
                    .is_some_and(|body| have.insert(body))
            })
            .cloned()
            .collect();
        if added.is_empty() {
            return Ok(added);
        }
        let path = self.ssh_dir.join("authorized_keys");
        let shown = path.display();
        if !self.writable {
            return Err(format!(
                "{shown} is read-only: claudecat only appends to an authorized_keys it may write, and never changes its mode; `chmod u+w {shown}` and sync again, {BY_HAND}"
            ));
        }
        if self.file.is_none() {
            check_ssh_dir(&self.ssh_dir, true)?;
            let made = authorized_open_flags(&mut fs::OpenOptions::new())
                .append(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            match made {
                Ok(f) => {
                    check_authorized_fd(&f, &shown)?;
                    self.file = Some(f);
                }
                // made by someone else in the meantime: opened and read the safe way, once
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let again = open_authorized(&self.ssh_dir, true)?;
                    if again.file.is_none() {
                        return Err(format!("{shown} came and went: nothing is written"));
                    }
                    *self = again;
                    return self.append(lines);
                }
                Err(e) if is_link_error(&e) => return Err(authorized_link(&shown)),
                Err(e) => return Err(format!("{shown} cannot be made: {e}")),
            }
        }
        let mut text = String::new();
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            text.push('\n');
        }
        for line in &added {
            text.push_str(line);
            text.push('\n');
        }
        // an O_APPEND descriptor: every write goes to the end
        let mut f = self.file.as_ref().ok_or("no file")?;
        f.write_all(text.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{shown} cannot be written: {e}"))?;
        self.text.push_str(&text);
        Ok(added)
    }
}

/// Append `lines` to `<ssh_dir>/authorized_keys`: the directory made 0700 when it is not there,
/// the file made 0600 when it is not there and opened to append when it is. A line whose key is
/// there already is skipped. Nothing that is there is changed. Returns the lines appended.
pub fn append_authorized(ssh_dir: &Path, lines: &[String]) -> Result<Vec<String>, String> {
    append_authorized_with(ssh_dir, lines, &|_| {})
}

/// `append_authorized`, with `after` (a seam of the tests) run with `"opened"` once the file is
/// open and checked, and with `"read"` once it was read.
pub fn append_authorized_with(
    ssh_dir: &Path,
    lines: &[String],
    after: &dyn Fn(&str),
) -> Result<Vec<String>, String> {
    open_authorized_with(ssh_dir, true, after)?.append(lines)
}

/// `~/.ssh`: whether it is there (made 0700 when it is not and `make`); refused when it is a
/// link, not a directory, not this user's, or others could write it.
fn check_ssh_dir(ssh_dir: &Path, make: bool) -> Result<bool, String> {
    let shown = ssh_dir.display();
    let meta = match fs::symlink_metadata(ssh_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !make => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(ssh_dir)
                .map_err(|e| format!("{shown} cannot be made: {e}"))?;
            fs::symlink_metadata(ssh_dir)
        }
        meta => meta,
    }
    .map_err(|e| format!("{shown}: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{shown} is a symlink; claudecat writes only to a real ~/.ssh directory, never through a link: make {shown} a real directory (0700), {BY_HAND}"
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{shown} is not a directory"));
    }
    if meta.uid() != euid() {
        return Err(format!(
            "{shown} is not this user's: nothing is written; give it back to this user, {BY_HAND}"
        ));
    }
    check_others_cannot_write(ssh_dir, &meta)?;
    Ok(true)
}

/// A directory that others could write is refused: they could put a file of theirs in the place
/// of the one written there.
pub(crate) fn check_others_cannot_write(dir: &Path, meta: &fs::Metadata) -> Result<(), String> {
    let shown = dir.display();
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "others could write {shown} (mode {:04o}): nothing is written; `chmod go-w {shown}`",
            meta.mode() & 0o7777
        ));
    }
    Ok(())
}

/// A public key file: opened only when its name ends in `.pub`, never through a link, and
/// only its first line read (up to 16 KiB).
fn read_pub(path: &Path) -> Result<PublicKey, String> {
    let shown = path.display();
    if path.extension().is_none_or(|e| e != "pub") {
        return Err(format!(
            "{shown}: only a public key file, whose name ends in .pub, is read"
        ));
    }
    let mut f = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if is_link_error(&e) => {
            return Err(format!("{shown} is a link: only a plain file is read"))
        }
        Err(e) => return Err(format!("{shown} cannot be read: {e}")),
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("{shown} cannot be read: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown} is not a plain file"));
    }
    pub_from(&mut f).map_err(|e| format!("{shown}: {e}"))
}

/// The public key on the first line of `r`: read a byte at a time up to its newline, so not a
/// byte after it is taken; a first line that is not a public key ends the reading.
pub fn pub_from(r: &mut impl Read) -> Result<PublicKey, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if line.len() as u64 >= MAX_PUB_BYTES => {
                return Err("its first line is longer than 16 KiB: not a public key".into())
            }
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("cannot be read: {e}")),
        }
    }
    let line = String::from_utf8(line).map_err(|_| "its first line is not text")?;
    parse_public_key(&line)
}

/// The public key to publish: `explicit` (a `.pub` file), or the first of `DEFAULT_KEY_FILES`
/// in `ssh_dir`. Never a file whose name does not end in `.pub`.
pub fn find_public_key(
    ssh_dir: &Path,
    explicit: Option<&Path>,
) -> Result<(PathBuf, PublicKey), String> {
    if let Some(path) = explicit {
        return read_pub(path).map(|key| (path.to_owned(), key));
    }
    for name in DEFAULT_KEY_FILES {
        let path = ssh_dir.join(name);
        if fs::symlink_metadata(&path).is_ok() {
            return read_pub(&path).map(|key| (path, key));
        }
    }
    Err(format!(
        "no public key in {}: none of {}; make one with `ssh-keygen -t ed25519`, or give --key",
        ssh_dir.display(),
        DEFAULT_KEY_FILES.join(", ")
    ))
}

/// What the commands work with: where this machine's keys and trust are, and its name.
pub struct Ctx {
    pub ssh_dir: PathBuf,
    pub trusted: PathBuf,
    pub me: Option<String>,
    pub now: String,
    /// The home: the trust file's directories are checked up to it.
    pub home: PathBuf,
    /// How long the trust file's lock is waited for before giving up.
    pub lock_wait: std::time::Duration,
}

impl Ctx {
    /// This machine's: `$HOME/.ssh`, the data directory's trust file, its host name.
    pub fn here() -> Result<Ctx, String> {
        let home = PathBuf::from(crate::fleet_cmd::home()?);
        Ok(Ctx {
            ssh_dir: home.join(".ssh"),
            trusted: crate::data_dir::data_dir().join(TRUSTED_FILE),
            me: crate::host::resolve_host(),
            now: crate::fleet::rfc3339_utc(crate::gate::unix_now()),
            home,
            lock_wait: LOCK_WAIT_MANUAL,
        })
    }

    fn authorized(&self) -> PathBuf {
        self.ssh_dir.join("authorized_keys")
    }
}

/// One row of the listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ListedKey {
    pub host: String,
    pub fingerprint: String,
    pub key: Option<String>,
    pub comment: Option<String>,
    pub updated_at: Option<String>,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl<H: Http> Store<'_, H> {
    /// Every row of the keys table, held to the rules again.
    pub fn list_keys(&self) -> Result<Vec<KeyRow>, String> {
        let results = self.pipeline(vec![execute(CREATE_KEYS_SQL), execute(SELECT_KEYS_SQL)])?;
        Ok(rows_of(&results[1]).iter().map(read_key_cells).collect())
    }

    /// Register `key` as `host`'s one key: written, then the host's other keys taken off.
    pub fn publish_key(&self, host: &str, key: &PublicKey, now: &str) -> Result<(), String> {
        let fingerprint = key.fingerprint();
        let upsert = json!({"type": "execute", "stmt": {
            "sql": UPSERT_KEY_SQL,
            "args": [
                text_arg(host),
                text_arg(&fingerprint),
                text_arg(&key.body()),
                key.comment.as_deref().map(text_arg).unwrap_or_else(|| json!({"type": "null"})),
                text_arg(now),
            ],
        }});
        let others = json!({"type": "execute", "stmt": {
            "sql": DELETE_OTHER_KEYS_SQL,
            "args": [text_arg(host), text_arg(&fingerprint)],
        }});
        self.pipeline(vec![execute(CREATE_KEYS_SQL), upsert, others])
            .map(|_| ())
    }
}

/// What `sync` did, or would do.
pub struct SyncReport {
    pub added: Vec<Addition>,
    pub notes: Vec<String>,
}

pub fn publish<H: Http>(
    store: &Store<'_, H>,
    ctx: &Ctx,
    key: Option<&Path>,
) -> Result<String, String> {
    let me = ctx
        .me
        .as_deref()
        .ok_or("this machine's host name cannot be determined")?;
    check_key("host", me)?;
    let (path, key) = find_public_key(&ctx.ssh_dir, key)?;
    store.publish_key(me, &key, &ctx.now)?;
    Ok(format!(
        "published: {me} {} ({}, {} bits) from {}",
        key.fingerprint(),
        key.kind,
        key.bits,
        path.display()
    ))
}

/// A row's fingerprint as it may be shown.
fn shown_fingerprint(row: &KeyRow) -> String {
    if looks_private(&row.fingerprint) {
        "(hidden)".into()
    } else {
        row.fingerprint.clone()
    }
}

/// A row as the listing shows it. Taken apart by name, so a field added to `KeyRow` is not
/// shown until it is decided here how; a private-looking row shows its host and fingerprint
/// only (each hidden in turn when it is the one with the words).
fn listed(row: KeyRow, state: &'static str) -> ListedKey {
    let private = row.looks_private();
    let hide = |t: String| {
        if looks_private(&t) {
            "(hidden)".into()
        } else {
            t
        }
    };
    let KeyRow {
        host,
        fingerprint,
        key,
        comment,
        updated_at,
        invalid,
        parsed,
    } = row;
    let shown = |t: Option<String>| if private { None } else { t };
    ListedKey {
        host: hide(host),
        fingerprint: hide(fingerprint),
        // an invalid row's key is never shown
        key: shown(parsed.is_some().then_some(key).flatten()),
        comment: shown(comment),
        updated_at: shown(updated_at),
        state,
        reason: invalid,
    }
}

/// The key bodies in authorized_keys, read the safe way (`open_authorized`, to read only). When
/// it is refused, none, and why: what is installed cannot be told then.
fn installed_here(ctx: &Ctx) -> (HashSet<String>, Option<String>) {
    match open_authorized(&ctx.ssh_dir, false) {
        Ok(a) => (installed_bodies(&a.text), None),
        Err(e) => (
            HashSet::new(),
            Some(format!("which keys are installed cannot be told: {e}")),
        ),
    }
}

/// The listing, and a note when authorized_keys could not be read the safe way.
pub fn list<H: Http>(
    store: &Store<'_, H>,
    ctx: &Ctx,
) -> Result<(Vec<ListedKey>, Option<String>), String> {
    let trusted = load_trusted(&ctx.trusted, &ctx.home)?;
    let (installed, note) = installed_here(ctx);
    let rows = store.list_keys()?;
    let listed = rows
        .into_iter()
        .map(|row| {
            let state = status(&row, ctx.me.as_deref(), &trusted, &installed);
            listed(row, state)
        })
        .collect();
    Ok((listed, note))
}

pub fn trust<H: Http>(
    store: &Store<'_, H>,
    ctx: &Ctx,
    host: &str,
    fingerprint: &str,
) -> Result<String, String> {
    let host = crate::fleet_cmd::host_arg(host)?;
    if ctx.me.as_deref() == Some(host.as_str()) {
        return Err(format!(
            "{host} is this machine: its own key needs no trust here"
        ));
    }
    let shown = printable(fingerprint);
    let rows = store.list_keys()?;
    let of_host: Vec<&KeyRow> = rows.iter().filter(|r| r.host == host).collect();
    if of_host.is_empty() {
        return Err(format!(
            "host {host} has no key on the table; on {host}, `claudecat fleet keys publish` puts it there"
        ));
    }
    let found = of_host
        .iter()
        .find_map(|r| r.parsed.as_ref().filter(|k| k.fingerprint() == fingerprint));
    let Some(key) = found else {
        let there: Vec<String> = of_host
            .iter()
            .map(|r| match &r.invalid {
                None => printable(&r.fingerprint),
                Some(why) => format!("{} (invalid: {why})", printable(&shown_fingerprint(r))),
            })
            .collect();
        return Err(format!(
            "no key of {host} on the table has the fingerprint {shown} (its own, computed from the key); the table has {}. Compare with `ssh-keygen -lf` on {host}",
            there.join(", ")
        ));
    };
    let entry = Trusted {
        host: host.clone(),
        fingerprint: key.fingerprint(),
        body: key.body(),
    };
    trust_entry(ctx, entry, &|| {})?;
    Ok(format!(
        "trusted: {host} {shown} ({}); `claudecat fleet keys sync` appends it to {}",
        key.kind,
        ctx.authorized().display()
    ))
}

/// Add `entry` to the trusted keys (once). `after_read` is a seam of the tests.
pub fn trust_entry(ctx: &Ctx, entry: Trusted, after_read: &dyn Fn()) -> Result<(), String> {
    update_trusted(
        &ctx.trusted,
        &ctx.home,
        ctx.lock_wait,
        after_read,
        |trusted| {
            if !trusted.contains(&entry) {
                trusted.push(entry);
            }
            Ok(())
        },
    )
}

pub fn untrust(ctx: &Ctx, host: &str, fingerprint: &str) -> Result<Vec<String>, String> {
    let host = crate::fleet_cmd::host_arg(host)?;
    let shown = printable(fingerprint);
    let gone = update_trusted(&ctx.trusted, &ctx.home, ctx.lock_wait, &|| {}, |trusted| {
        let (gone, kept): (Vec<Trusted>, Vec<Trusted>) = std::mem::take(trusted)
            .into_iter()
            .partition(|t| t.host == host && t.fingerprint == fingerprint);
        *trusted = kept;
        if gone.is_empty() {
            return Err(format!("{host} {shown} is not trusted here"));
        }
        Ok(gone)
    })?;
    let mut out = vec![
        format!("untrusted: {host} {shown}; later syncs leave it out"),
        format!(
            "nothing is removed from {}: if sync added the key, delete this line by hand:",
            ctx.authorized().display()
        ),
    ];
    out.extend(gone.iter().map(|t| authorized_line(&t.host, &t.body)));
    Ok(out)
}

pub fn sync<H: Http>(store: &Store<'_, H>, ctx: &Ctx, dry_run: bool) -> Result<SyncReport, String> {
    if load_trusted(&ctx.trusted, &ctx.home)?.is_empty() {
        // nothing can be added: Turso is not asked
        return Ok(SyncReport {
            added: Vec::new(),
            notes: Vec::new(),
        });
    }
    let rows = store.list_keys()?;
    apply_sync(ctx, &rows, dry_run, &|| {})
}

/// `sync` once the table was read: the trusted keys read, and what is to be added appended.
/// `after_read` is a seam of the tests: it runs once the trusted keys were read.
pub fn apply_sync(
    ctx: &Ctx,
    rows: &[KeyRow],
    dry_run: bool,
    after_read: &dyn Fn(),
) -> Result<SyncReport, String> {
    apply_sync_with(ctx, rows, dry_run, &|| {}, after_read)
}

/// `apply_sync`, with `after_check` (a seam of the tests) run once the trust file's directory
/// was resolved and checked: the lock and the reading go by that resolved path.
pub fn apply_sync_with(
    ctx: &Ctx,
    rows: &[KeyRow],
    dry_run: bool,
    after_check: &dyn Fn(),
    after_read: &dyn Fn(),
) -> Result<SyncReport, String> {
    let trust = resolve_trust(&ctx.trusted, &ctx.home, !dry_run)?;
    after_check();
    // a real sync holds the lock from reading the trust to the end of its writing: an untrust
    // that has returned is seen by every sync that writes after it
    let _lock = match (&trust, dry_run) {
        (Some(path), false) => Some(lock_trusted(path, &ctx.home, ctx.lock_wait)?),
        _ => None,
    };
    let trusted = match &trust {
        Some(path) => load_trusted(path, &ctx.home)?,
        None => Vec::new(),
    };
    after_read();
    // the file planned by is the file written to: opened and checked once, its text read from
    // that descriptor, whether or not anything is to be added
    let mut authorized = open_authorized(&ctx.ssh_dir, !dry_run)?;
    let installed = installed_bodies(&authorized.text);
    let plan = plan_sync(rows, ctx.me.as_deref(), &trusted, &installed);
    let notes = replaced(rows, &trusted)
        .into_iter()
        .map(|(t, now)| {
            format!(
                "{host}: the key trusted here ({}) is not on the table any more; {host} has {} now. The trust does not carry over: compare with `ssh-keygen -lf` on {host}, then `claudecat fleet keys trust {host} <fingerprint>`",
                t.fingerprint,
                now.join(", "),
                host = t.host
            )
        })
        .collect();
    if dry_run {
        return Ok(SyncReport { added: plan, notes });
    }
    let lines: Vec<String> = plan.iter().map(|a| a.line.clone()).collect();
    let appended = authorized.append(&lines)?;
    Ok(SyncReport {
        added: plan
            .into_iter()
            .filter(|a| appended.contains(&a.line))
            .collect(),
        notes,
    })
}

/// `fleet ensure`'s last step: `publish`, then `sync`. What sync added is said; a failure of
/// either is one warning line on stderr, and the exit code of ensure is not touched.
pub fn after_ensure() {
    let mut failed = Vec::new();
    // ensure waits for the trust file's lock a little only: a sync held up elsewhere is a warning
    let here = Ctx::here().map(|ctx| Ctx {
        lock_wait: LOCK_WAIT_ENSURE,
        ..ctx
    });
    match here.and_then(|ctx| Ok((crate::fleet_cmd::open_store()?, ctx))) {
        Err(e) => failed.push(e),
        Ok((store, ctx)) => {
            if let Err(e) = publish(&store, &ctx, None) {
                failed.push(format!("publish: {e}"));
            }
            match sync(&store, &ctx, false) {
                Ok(report) => {
                    for a in &report.added {
                        println!(
                            "fleet keys: added {} {} to {}",
                            a.host,
                            a.fingerprint,
                            ctx.authorized().display()
                        );
                    }
                    for note in &report.notes {
                        println!("fleet keys: {note}");
                    }
                }
                Err(e) => failed.push(format!("sync: {e}")),
            }
        }
    }
    if !failed.is_empty() {
        let line = failed.join("; ").replace(['\n', '\r'], " ");
        eprintln!("fleet ensure: warning: fleet keys: {line}");
    }
}

fn with_keys<T>(
    what: &str,
    f: impl FnOnce(&Store<'static, crate::fleet_store::UreqHttp>, &Ctx) -> Result<T, String>,
) -> Result<T, String> {
    let ctx = Ctx::here().map_err(|e| format!("fleet {what}: {e}"))?;
    let store = crate::fleet_cmd::open_store()?;
    f(&store, &ctx).map_err(|e| format!("fleet {what}: {e}"))
}

/// The listing as a table: HOST, FINGERPRINT, COMMENT, STATE (and why a row is invalid).
pub fn render_keys_table(rows: &[ListedKey]) -> String {
    let cells: Vec<[String; 4]> = rows
        .iter()
        .map(|r| {
            [
                printable(&r.host),
                printable(&r.fingerprint),
                r.comment.as_deref().map_or("-".into(), printable),
                match &r.reason {
                    Some(why) => format!("{} ({why})", r.state),
                    None => r.state.to_owned(),
                },
            ]
        })
        .collect();
    let header = ["HOST", "FINGERPRINT", "COMMENT", "STATE"];
    let mut width = header.map(str::len);
    for row in &cells {
        for (w, c) in width.iter_mut().zip(row) {
            *w = (*w).max(c.chars().count());
        }
    }
    let line = |cols: [&str; 4]| {
        let mut s = String::new();
        for (i, c) in cols.iter().enumerate() {
            if i == 3 {
                s.push_str(c);
            } else {
                s.push_str(&format!("{c:<w$}  ", w = width[i]));
            }
        }
        s.push('\n');
        s
    };
    let mut out = line(header);
    for row in &cells {
        out.push_str(&line([&row[0], &row[1], &row[2], &row[3]]));
    }
    out
}

/// The listing as `--json` prints it: an invalid row has its host, fingerprint, state and
/// why, and nothing of its key.
pub fn listed_json(rows: &[ListedKey]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                if r.state == "invalid" {
                    json!({
                        "host": r.host,
                        "fingerprint": r.fingerprint,
                        "state": r.state,
                        "reason": r.reason,
                    })
                } else {
                    serde_json::to_value(r).unwrap_or(Value::Null)
                }
            })
            .collect(),
    )
}

pub fn cmd_list(json: bool) -> i32 {
    let rows = match with_keys("keys", |store, ctx| list(store, ctx)) {
        Ok((rows, note)) => {
            if let Some(note) = note {
                eprintln!("fleet keys: warning: {note}");
            }
            rows
        }
        Err(e) => return crate::fleet_cmd::fail(&e),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&listed_json(&rows)).unwrap_or_else(|_| "[]".into())
        );
    } else if rows.is_empty() {
        eprintln!("fleet keys: none published yet; each machine puts its own there with `claudecat fleet keys publish`");
    } else {
        print!("{}", render_keys_table(&rows));
    }
    0
}

pub fn cmd_publish(key: Option<PathBuf>) -> i32 {
    match with_keys("keys publish", |store, ctx| {
        publish(store, ctx, key.as_deref())
    }) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(e) => crate::fleet_cmd::fail(&e),
    }
}

pub fn cmd_trust(host: &str, fingerprint: &str) -> i32 {
    match with_keys("keys trust", |store, ctx| {
        trust(store, ctx, host, fingerprint)
    }) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(e) => crate::fleet_cmd::fail(&e),
    }
}

/// `untrust` asks no Turso: the trust file is all it changes.
pub fn cmd_untrust(host: &str, fingerprint: &str) -> i32 {
    match Ctx::here().and_then(|ctx| untrust(&ctx, host, fingerprint)) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            0
        }
        Err(e) => crate::fleet_cmd::fail(&format!("fleet keys untrust: {e}")),
    }
}

pub fn cmd_sync(dry_run: bool) -> i32 {
    // with nothing trusted, sync needs no Turso, and no config either
    let ctx = match Ctx::here() {
        Ok(ctx) => ctx,
        Err(e) => return crate::fleet_cmd::fail(&format!("fleet keys sync: {e}")),
    };
    let report = match load_trusted(&ctx.trusted, &ctx.home) {
        Ok(t) if t.is_empty() => Ok(SyncReport {
            added: Vec::new(),
            notes: Vec::new(),
        }),
        Ok(_) => with_keys("keys sync", |store, ctx| sync(store, ctx, dry_run)),
        Err(e) => Err(format!("fleet keys sync: {e}")),
    };
    let report = match report {
        Ok(r) => r,
        Err(e) => return crate::fleet_cmd::fail(&e),
    };
    for note in &report.notes {
        eprintln!("fleet keys sync: {note}");
    }
    let verb = if dry_run { "would add" } else { "added" };
    for a in &report.added {
        println!(
            "{verb}: {} {} to {}",
            a.host,
            a.fingerprint,
            ctx.authorized().display()
        );
    }
    if report.added.is_empty() {
        println!("fleet keys sync: nothing to add");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    // Keys made with ssh-keygen for these tests only (their private halves were thrown away),
    // and the fingerprints `ssh-keygen -lf` printed for them.
    const ED_A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsNPMKYFaMYd/sPGKXNZL3pYyEErkiDrBPFQg403SAa vec-ed25519";
    const ED_A_FP: &str = "SHA256:J98BBD6j2J5csoVIg7atNWdmSrJIHbyhLxKcgnZ3XDA";
    const ED_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEpK/reKCiKQRed2V21kZXbRzCZImVqoIDXJXeaIBotK vec-b";
    const ED_B_FP: &str = "SHA256:ENb+AHPgDImQmIBlD+zO5z31ubk+rG8quWzLvZC4Ha4";
    const ED_C: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK1NdY+Pj/m2OWJ7UYk6K/wAKvdz5SF2zqB8iXzfGFa2 vec-c";
    const ED_C_FP: &str = "SHA256:fvo1rhDKWM69lWGLlTDxUtD6i4XaZl9wJT6mb1IEDjI";
    const EC256: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBJbcsO0zx5EoYPr+OP4UXw70TDWuhFC0KS7nSJEjppQbecGqVkl/l/yJeHhN6kcSEIqV0W8Gfdg0BNtD4Wlmpm4= vec-ec256";
    const EC256_FP: &str = "SHA256:0v5sz7qAJiBNtallwwuPO423Dr6rB7x+3N3Tr25XZyI";
    const EC384: &str = "ecdsa-sha2-nistp384 AAAAE2VjZHNhLXNoYTItbmlzdHAzODQAAAAIbmlzdHAzODQAAABhBLRVNZsMJy4il6G2nsKyU7eG+ZV949HOP2m06KQYyYIl3jLMk2hgeXijeLimaoxqIEBLPSIpIsmj6yNo6SXx8OQ6Zl2wQaRSLZIqSk4HPLtD7k9gR9E7p27Vj88psTimcA== vec-ec384";
    const EC384_FP: &str = "SHA256:Ms8Yj1QBKGtOt3e41fkII/AxYrI/3JRQQnqZBdhEa9Y";
    const EC521: &str = "ecdsa-sha2-nistp521 AAAAE2VjZHNhLXNoYTItbmlzdHA1MjEAAAAIbmlzdHA1MjEAAACFBAAgxZjrDkCgNXGViP6KObAmsna1M9PvOvDTrpCTPXSjQqxjEVMPBrV9qgBKsnFZEXtF53AChK/kAwKhIZpxz1IH4QA2xcJgmD5ZgF19b2k3T6YcJ7Sw3i2T8UfBUdUJ8nnT0lCfp16JPt4s9onfgJm3ZwAYDNKcBBMY8TzdgvbUPrraSQ== vec-ec521";
    const EC521_FP: &str = "SHA256:3hlUWzg4BjCz7oD1Bt03drHCfPLK72JbFNxFjRBSuF0";
    const RSA3072: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABgQDiS6iYsYVhfk5U1rQrCJN63vDwoJVqjPL11qX/F08SRYFIAvq+t6kLa2IxcdsXFLVjy2OIZwGmZbVnQKq+aZA8i0VH06i77xgvAT6/T/q0u5LoDSQZLXFDYTW64EuB97IqfMLJuN9SGtU2fTb1wAnrgQYq8jQ5Y2VvxQWDQ9/BgTy+r4bXjDiKwPrV8+TKzlESopMPqtvp6CCRjsdu9+LltswjRTdkf7x4kb/8JG0pUOn23n4GDC0HAb/lzVc8dXVy3e3IBXbPL2onMbvkWgMvVXD/vx4pctV9/xHGtJzyJlijR/BMs9rcA/giSByghj6wdYSkvoAeiBXFdaF37XSY7A1Oo4IA/XO/4O8vG1ITrZSOJJunVmeo/7ZyxoS/wW2drMXhIATY1L2jTIK5rygGNtWXPXv46VgWYsTUoPEifcBT+0Vbxb6bHx+R77gDak4IngUYCKRzeRElpmBBXrU6U/7F2ShvGA9VUw4LN9CxE9W6ohG4aB88IqqIZQNy2ys= vec-rsa3072";
    const RSA3072_FP: &str = "SHA256:gWdXTb1WN0dUysdwCC6J9ToTx7hMTBJYF6qSEujkODg";
    const RSA2048: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQCfxqvTzYSzpQM2LCvbG+WdDtVvE5ITt0xPowYIv6E8C1VNQkLeRL8ix46HHk10fsz4bY0npg+ZQ8N6DbX6HhGIdLYsBO2IbP/LcuEJknkopFkHceTXw0C+Mnjm/MCtEUwjZeUGddWuXam19WaLKGjp+TexrLFpdb4pBDuakBWLma7Y7hXN5AtrZw80pgXmN1eAPfQpldKfIG0TgLdkvOSufEVPhXlto4m5rc/pJ2Hdub4plEh1LanGn/BCfEx71GX9brStalUcKAKRCAk+jxfEc4FhCjLg08TLCFnzhVTehetNtYhHXwhj5hue8pHjiFVDnvDyZWL1Ns0DUD/PWcEf vec-rsa2048";

    fn body(line: &str) -> String {
        line.split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn tmp(tag: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("claudecat-keys-{tag}-"))
            .tempdir()
            .unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn row(host: &str, line: &str) -> KeyRow {
        let key = parse_public_key(line).unwrap();
        key_row(
            host,
            &key.fingerprint(),
            Some(&key.body()),
            key.comment.as_deref(),
            Some("2026-12-05T00:00:00Z"),
        )
    }

    fn trusted(host: &str, line: &str) -> Trusted {
        let key = parse_public_key(line).unwrap();
        Trusted {
            host: host.to_owned(),
            fingerprint: key.fingerprint(),
            body: key.body(),
        }
    }

    #[test]
    fn a_fingerprint_is_the_one_ssh_keygen_prints() {
        for (line, fp, kind, bits) in [
            (ED_A, ED_A_FP, "ssh-ed25519", 256),
            (ED_B, ED_B_FP, "ssh-ed25519", 256),
            (ED_C, ED_C_FP, "ssh-ed25519", 256),
            (EC256, EC256_FP, "ecdsa-sha2-nistp256", 256),
            (EC384, EC384_FP, "ecdsa-sha2-nistp384", 384),
            (EC521, EC521_FP, "ecdsa-sha2-nistp521", 521),
            (RSA3072, RSA3072_FP, "ssh-rsa", 3072),
        ] {
            let key = parse_public_key(line).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(key.fingerprint(), fp, "{line}");
            assert_eq!((key.kind.as_str(), key.bits), (kind, bits), "{line}");
            assert_eq!(key.body(), body(line));
            assert_eq!(key.comment.as_deref(), line.split_whitespace().nth(2));
        }
        // no comment, and spaces and a newline around the line
        let key = parse_public_key(&format!("  {}\n", body(ED_A))).unwrap();
        assert_eq!((key.fingerprint().as_str(), key.comment), (ED_A_FP, None));
    }

    #[test]
    fn only_a_plain_public_key_of_an_accepted_type_is_taken() {
        let ed = body(ED_A);
        let refused = |line: &str, why: &str| {
            let err = parse_public_key(line).expect_err(line);
            assert!(err.contains(why), "{line}: {err}");
        };
        refused(RSA2048, "3072");
        // options before the key, of any kind
        for opts in [
            "command=\"/bin/sh\"",
            "from=\"*\"",
            "no-pty",
            "restrict,command=\"x y\"",
        ] {
            refused(&format!("{opts} {ed}"), "options");
        }
        // a type that is not accepted
        refused(
            "ssh-dss AAAAB3NzaC1kc3MAAACBAP== x",
            "not an accepted key type",
        );
        refused(
            &format!("sk-ssh-ed25519@openssh.com {}", &ed[12..]),
            "not an accepted key type",
        );
        refused(
            &format!("ssh-ed25519-cert-v01@openssh.com {}", &ed[12..]),
            "not an accepted key type",
        );
        // the blob's own type is not the line's
        refused(
            &format!("ssh-rsa {}", ed.split_whitespace().nth(1).unwrap()),
            "type",
        );
        refused(
            &format!(
                "ecdsa-sha2-nistp384 {}",
                body(EC256).split(' ').nth(1).unwrap()
            ),
            "type",
        );
        // not base64, cut short, or with bytes after the key
        refused("ssh-ed25519 AAAA!!!!", "base64");
        refused(&ed[..ed.len() - 8], "");
        refused(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsNPMKYFaMYd/sPGKXNZL3pYyEErkiDrBPFQg403SAaAAAA",
            "",
        );
        // a private key, two lines, a control character, nothing
        refused("-----BEGIN OPENSSH PRIVATE KEY-----", "private");
        refused(&format!("{ED_A}\n{ED_B}"), "one line");
        refused(&format!("{ed} bad\u{7}comment"), "control");
        refused("", "");
        refused("ssh-ed25519", "");
    }

    #[test]
    fn a_key_in_authorized_keys_is_known_by_its_body_whatever_its_options_and_comment() {
        let text = format!(
            "# a comment line\n\n{ED_A}\ncommand=\"echo a b\",no-pty {} someone else\nfrom=\"10.0.0.1\" {}\nnot a key at all\n{}",
            body(ED_B),
            body(EC256),
            body(RSA3072)
        );
        let installed = installed_bodies(&text);
        assert_eq!(
            installed,
            [body(ED_A), body(ED_B), body(EC256), body(RSA3072)]
                .into_iter()
                .collect::<HashSet<_>>()
        );
        assert!(!installed.contains(&body(ED_C)));
    }

    #[test]
    fn a_row_is_valid_only_when_its_fingerprint_is_its_keys_own() {
        let ok = row("nuc", ED_A);
        assert_eq!(
            (ok.invalid.clone(), ok.fingerprint.as_str()),
            (None, ED_A_FP)
        );
        assert_eq!(ok.parsed.as_ref().unwrap().body(), body(ED_A));
        // the fingerprint of another key: someone changed the key and kept the fingerprint
        let swapped = key_row("nuc", ED_A_FP, Some(&body(ED_B)), None, Some("t"));
        assert!(
            swapped.invalid.as_deref().unwrap().contains(ED_B_FP),
            "{swapped:?}"
        );
        assert!(swapped.parsed.is_none());
        for (host, key) in [
            ("bad host", body(ED_A)),
            ("nuc", format!("command=\"x\" {}", body(ED_A))),
            ("nuc", body(RSA2048)),
            ("nuc", "".to_owned()),
        ] {
            let r = key_row(host, ED_A_FP, Some(&key), None, Some("t"));
            assert!(r.invalid.is_some() && r.parsed.is_none(), "{r:?}");
        }
        let r = key_row("nuc", ED_A_FP, None, None, Some("t"));
        assert!(r.invalid.is_some());
        let r = key_row("nuc", ED_A_FP, Some(&body(ED_A)), Some("x\ny"), Some("t"));
        assert!(r.invalid.is_some(), "a comment with a newline: {r:?}");
    }

    #[test]
    fn each_row_has_one_state_here() {
        let me = Some("me");
        let trust = vec![trusted("a", ED_A), trusted("c", ED_C)];
        let installed: HashSet<String> = [body(ED_C), body(ED_B)].into_iter().collect();
        assert_eq!(status(&row("me", ED_B), me, &trust, &installed), "self");
        assert_eq!(status(&row("a", ED_A), me, &trust, &installed), "trusted");
        assert_eq!(status(&row("c", ED_C), me, &trust, &installed), "installed");
        assert_eq!(status(&row("b", ED_B), me, &trust, &installed), "installed");
        assert_eq!(
            status(&row("d", EC256), me, &trust, &installed),
            "untrusted"
        );
        // trusted for another host is not trusted for this one
        assert_eq!(status(&row("x", ED_A), me, &trust, &installed), "untrusted");
        let bad = key_row("a", ED_B_FP, Some(&body(ED_A)), None, Some("t"));
        assert_eq!(status(&bad, me, &trust, &installed), "invalid");
    }

    #[test]
    fn sync_adds_a_trusted_key_not_yet_there_and_nothing_else() {
        let me = Some("me");
        let rows = vec![
            row("a", ED_A),    // trusted, not there: added
            row("b", ED_B),    // not trusted
            row("c", ED_C),    // trusted, there already
            row("me", EC256),  // this machine's own, even trusted
            row("r", RSA3072), // trusted under another fingerprint's name: not this key
            key_row("z", ED_B_FP, Some(&body(EC384)), None, Some("t")), // invalid
        ];
        let trust = vec![
            trusted("a", ED_A),
            trusted("c", ED_C),
            trusted("me", EC256),
            Trusted {
                host: "r".into(),
                fingerprint: RSA3072_FP.into(),
                body: body(ED_B),
            },
            Trusted {
                host: "z".into(),
                fingerprint: ED_B_FP.into(),
                body: body(EC384),
            },
        ];
        let installed: HashSet<String> = [body(ED_C)].into_iter().collect();
        let plan = plan_sync(&rows, me, &trust, &installed);
        assert_eq!(
            plan,
            vec![Addition {
                host: "a".into(),
                fingerprint: ED_A_FP.into(),
                line: format!("{} claudecat-fleet:a", body(ED_A)),
            }]
        );
        assert_eq!(authorized_line("a", &body(ED_A)), plan[0].line);
        // one body on two hosts, both trusted: appended once
        let rows = vec![row("a", ED_A), row("a2", ED_A)];
        let trust = vec![trusted("a", ED_A), trusted("a2", ED_A)];
        assert_eq!(plan_sync(&rows, me, &trust, &HashSet::new()).len(), 1);
    }

    #[test]
    fn a_replaced_key_does_not_inherit_the_trust_of_the_old_one() {
        let me = Some("me");
        // `a` published a new key: the table has ED_B for it now, the trust is ED_A's
        let rows = vec![row("a", ED_B)];
        let trust = vec![trusted("a", ED_A)];
        assert!(plan_sync(&rows, me, &trust, &HashSet::new()).is_empty());
        assert_eq!(status(&rows[0], me, &trust, &HashSet::new()), "untrusted");
        let gone = replaced(&rows, &trust);
        assert_eq!(gone, vec![(trusted("a", ED_A), vec![ED_B_FP.to_owned()])]);
        // a host with its trusted key still there has nothing replaced
        assert!(replaced(&[row("a", ED_A), row("a", ED_B)], &trust).is_empty());
        // and a host not on the table at all is not "replaced" either
        assert!(replaced(&[], &trust).is_empty());
    }

    #[test]
    fn the_trusted_keys_are_kept_0600_and_one_that_others_could_write_is_refused() {
        let dir = tmp("trusted-file");
        let path = dir.path().join("data/fleet-trusted-keys");
        assert_eq!(load_trusted(&path, dir.path()).unwrap(), vec![]);
        let list = vec![trusted("a", ED_A), trusted("b", RSA3072)];
        save_trusted(&path, &list).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(load_trusted(&path, dir.path()).unwrap(), list);
        save_trusted(&path, &list[..1]).unwrap();
        assert_eq!(load_trusted(&path, dir.path()).unwrap(), list[..1].to_vec());
        assert_eq!(mode(&path), 0o600);
        // nothing left of the writing
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("fleet-trusted-keys")]);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o620)).unwrap();
        let err = load_trusted(&path, dir.path()).unwrap_err();
        assert!(err.contains("others"), "{err}");
        // a line that is not `host fingerprint type base64`
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, "a SHA256:x\n").unwrap();
        assert!(load_trusted(&path, dir.path()).is_err());
    }

    #[test]
    fn appending_makes_ssh_0700_and_the_file_0600_when_they_are_not_there() {
        let dir = tmp("append-new");
        let ssh = dir.path().join(".ssh");
        let line = authorized_line("a", &body(ED_A));
        let added = append_authorized(&ssh, std::slice::from_ref(&line)).unwrap();
        assert_eq!(added, vec![line.clone()]);
        assert_eq!(mode(&ssh), 0o700);
        let file = ssh.join("authorized_keys");
        assert_eq!(mode(&file), 0o600);
        assert_eq!(fs::read_to_string(&file).unwrap(), format!("{line}\n"));
        // again: already there, nothing appended
        assert!(append_authorized(&ssh, std::slice::from_ref(&line))
            .unwrap()
            .is_empty());
        assert_eq!(fs::read_to_string(&file).unwrap(), format!("{line}\n"));
    }

    #[test]
    fn appending_keeps_every_line_there_and_the_files_mode() {
        let dir = tmp("append-keep");
        let ssh = dir.path().join(".ssh");
        fs::create_dir(&ssh).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o750)).unwrap();
        let file = ssh.join("authorized_keys");
        // a line of someone else's, a restricted copy of B, and no newline at the end
        let before = format!(
            "# mine\n{ED_C}\ncommand=\"/bin/true\" {} restricted",
            body(ED_B)
        );
        fs::write(&file, &before).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let a = authorized_line("a", &body(ED_A));
        let b = authorized_line("b", &body(ED_B));
        let c = authorized_line("c", &body(ED_C));
        let added = append_authorized(&ssh, &[a.clone(), b, c, a.clone()]).unwrap();
        assert_eq!(added, vec![a.clone()]);
        let after = fs::read_to_string(&file).unwrap();
        assert_eq!(after, format!("{before}\n{a}\n"));
        assert_eq!((mode(&file), mode(&ssh)), (0o640, 0o750));
    }

    #[test]
    fn appending_refuses_an_authorized_keys_that_is_not_a_plain_file() {
        let dir = tmp("append-link");
        let ssh = dir.path().join(".ssh");
        fs::create_dir(&ssh).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, "").unwrap();
        std::os::unix::fs::symlink(&elsewhere, ssh.join("authorized_keys")).unwrap();
        let line = authorized_line("a", &body(ED_A));
        assert!(append_authorized(&ssh, &[line]).is_err());
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "");
    }

    #[test]
    fn the_key_published_is_a_pub_file_ed25519_first() {
        let dir = tmp("find-key");
        let ssh = dir.path().join(".ssh");
        fs::create_dir(&ssh).unwrap();
        assert!(find_public_key(&ssh, None).is_err());
        fs::write(ssh.join("id_rsa.pub"), format!("{RSA3072}\n")).unwrap();
        assert_eq!(
            find_public_key(&ssh, None).unwrap().1.fingerprint(),
            RSA3072_FP
        );
        fs::write(ssh.join("id_ecdsa.pub"), format!("{EC256}\n")).unwrap();
        assert_eq!(
            find_public_key(&ssh, None).unwrap().1.fingerprint(),
            EC256_FP
        );
        fs::write(ssh.join("id_ed25519.pub"), format!("{ED_A}\n")).unwrap();
        let (path, key) = find_public_key(&ssh, None).unwrap();
        assert_eq!(
            (path, key.fingerprint()),
            (ssh.join("id_ed25519.pub"), ED_A_FP.to_owned())
        );
        // given: only a .pub, never another name, whatever it holds
        let other = dir.path().join("other.pub");
        fs::write(&other, ED_B).unwrap();
        assert_eq!(
            find_public_key(&ssh, Some(&other)).unwrap().1.fingerprint(),
            ED_B_FP
        );
        let private = ssh.join("id_ed25519");
        fs::write(
            &private,
            "-----BEGIN OPENSSH PRIVATE KEY-----\nSECRET-SENTINEL\n",
        )
        .unwrap();
        let err = find_public_key(&ssh, Some(&private)).unwrap_err();
        assert!(err.contains(".pub") && !err.contains("SECRET"), "{err}");
        // a .pub that holds a private key: refused, and nothing of it said
        let disguised = dir.path().join("disguised.pub");
        fs::write(
            &disguised,
            "-----BEGIN OPENSSH PRIVATE KEY-----\nSECRET-SENTINEL\n",
        )
        .unwrap();
        let err = find_public_key(&ssh, Some(&disguised)).unwrap_err();
        assert!(!err.contains("SECRET"), "{err}");
        // a broken default is an error, not a skip to the next file
        fs::write(ssh.join("id_ed25519.pub"), "garbage\n").unwrap();
        assert!(find_public_key(&ssh, None).is_err());
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn ctx_in(home: &Path) -> Ctx {
        Ctx {
            ssh_dir: home.join(".ssh"),
            trusted: home.join("data").join(TRUSTED_FILE),
            me: Some("me".into()),
            now: "2026-12-05T00:00:00Z".into(),
            home: home.to_owned(),
            lock_wait: LOCK_WAIT_MANUAL,
        }
    }

    #[test]
    fn a_trust_file_that_is_a_link_or_that_others_could_read_is_refused() {
        let dir = tmp("trusted-link");
        let home = dir.path();
        let data = home.join("data");
        fs::create_dir(&data).unwrap();
        set_mode(&data, 0o700);
        let path = data.join(TRUSTED_FILE);
        // a link to a file that would pass every check
        let elsewhere = home.join("elsewhere");
        save_trusted(&elsewhere, &[trusted("a", ED_A)]).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let err = load_trusted(&path, home).unwrap_err();
        assert!(err.contains("link"), "{err}");
        fs::remove_file(&path).unwrap();
        // 0600 only: a file others could read is refused as well
        save_trusted(&path, &[trusted("a", ED_A)]).unwrap();
        set_mode(&path, 0o640);
        let err = load_trusted(&path, home).unwrap_err();
        assert!(err.contains("0600"), "{err}");
        set_mode(&path, 0o600);
        assert_eq!(load_trusted(&path, home).unwrap(), vec![trusted("a", ED_A)]);
    }

    #[test]
    fn a_trust_file_in_a_directory_others_could_write_is_refused_up_to_the_home() {
        let dir = tmp("trusted-dirs");
        let home = dir.path();
        let data = home.join("share/data");
        fs::create_dir_all(&data).unwrap();
        set_mode(&home.join("share"), 0o755);
        set_mode(&data, 0o700);
        let path = data.join(TRUSTED_FILE);
        save_trusted(&path, &[trusted("a", ED_A)]).unwrap();
        assert_eq!(load_trusted(&path, home).unwrap().len(), 1);
        // its own directory
        set_mode(&data, 0o770);
        let err = load_trusted(&path, home).unwrap_err();
        assert!(err.contains("data"), "{err}");
        set_mode(&data, 0o700);
        // a directory between it and the home
        set_mode(&home.join("share"), 0o757);
        let err = load_trusted(&path, home).unwrap_err();
        assert!(err.contains("share"), "{err}");
        set_mode(&home.join("share"), 0o755);
        // the home itself
        set_mode(home, 0o777);
        let err = load_trusted(&path, home).unwrap_err();
        set_mode(home, 0o700);
        assert!(err.contains("others could write"), "{err}");
        assert_eq!(load_trusted(&path, home).unwrap().len(), 1);
        // and what trust and untrust would write is refused the same way, nothing written
        set_mode(&data, 0o777);
        let ctx = Ctx {
            trusted: path.clone(),
            ..ctx_in(home)
        };
        assert!(trust_entry(&ctx, trusted("c", ED_C), &|| {}).is_err());
        set_mode(&data, 0o700);
        assert_eq!(load_trusted(&path, home).unwrap(), vec![trusted("a", ED_A)]);
    }

    #[test]
    fn an_untrust_while_a_trust_is_between_its_read_and_its_write_is_not_undone() {
        let dir = tmp("trust-race");
        let ctx = ctx_in(dir.path());
        save_trusted(&ctx.trusted, &[trusted("a", ED_A)]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            // `tx` is moved into the thread: a trust that fails before the hook drops it, so
            // the wait below ends with that error instead of hanging (board #8566).
            let ctx = &ctx;
            let trusting = s.spawn(move || {
                trust_entry(ctx, trusted("c", ED_C), &|| {
                    tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(600));
                })
            });
            match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(()) => {}
                Err(e) => match trusting.join() {
                    Ok(Err(err)) => {
                        panic!("trusting thread failed before reaching the hook: {err}")
                    }
                    Ok(Ok(())) => panic!("trusting thread returned without reaching the hook: {e}"),
                    Err(_) => panic!("trusting thread panicked before reaching the hook: {e}"),
                },
            }
            untrust(ctx, "a", ED_A_FP).unwrap();
            trusting.join().unwrap().unwrap();
        });
        assert_eq!(
            load_trusted(&ctx.trusted, &ctx.home).unwrap(),
            vec![trusted("c", ED_C)]
        );
    }

    #[test]
    fn an_untrust_that_returns_while_a_sync_is_under_way_comes_after_its_write() {
        let dir = tmp("sync-race");
        let ctx = ctx_in(dir.path());
        save_trusted(&ctx.trusted, &[trusted("a", ED_A)]).unwrap();
        let rows = vec![row("a", ED_A)];
        let (tx, rx) = std::sync::mpsc::channel();
        let file = ctx.ssh_dir.join("authorized_keys");
        let seen = std::thread::scope(|s| {
            // `tx` is moved into the thread: a sync that fails before the hook drops it, so
            // the wait below ends with that error instead of hanging (board #8566).
            let ctx = &ctx;
            let rows = rows.as_slice();
            let syncing = s.spawn(move || {
                apply_sync(ctx, rows, false, &|| {
                    tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(600));
                })
            });
            match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(()) => {}
                Err(e) => match syncing.join() {
                    Ok(Err(err)) => panic!("syncing thread failed before reaching the hook: {err}"),
                    Ok(Ok(_)) => panic!("syncing thread returned without reaching the hook: {e}"),
                    Err(_) => panic!("syncing thread panicked before reaching the hook: {e}"),
                },
            }
            untrust(ctx, "a", ED_A_FP).unwrap();
            // what authorized_keys holds once untrust has returned: nothing is added after it
            let seen = fs::read_to_string(&file).unwrap_or_default();
            syncing.join().unwrap().unwrap();
            seen
        });
        assert_eq!(fs::read_to_string(&file).unwrap_or_default(), seen);
        // and a sync begun after the untrust has nothing to add
        assert!(apply_sync(&ctx, &rows, false, &|| {})
            .unwrap()
            .added
            .is_empty());
    }

    #[test]
    fn appending_refuses_an_ssh_directory_that_is_a_link_or_that_others_could_write() {
        let dir = tmp("append-ssh-link");
        let real = dir.path().join("real-ssh");
        fs::create_dir(&real).unwrap();
        set_mode(&real, 0o700);
        fs::write(real.join("authorized_keys"), "").unwrap();
        set_mode(&real.join("authorized_keys"), 0o600);
        let ssh = dir.path().join(".ssh");
        std::os::unix::fs::symlink(&real, &ssh).unwrap();
        let line = authorized_line("a", &body(ED_A));
        let err = append_authorized(&ssh, std::slice::from_ref(&line)).unwrap_err();
        assert!(err.contains("link"), "{err}");
        assert_eq!(
            fs::read_to_string(real.join("authorized_keys")).unwrap(),
            ""
        );
        // a directory others could write
        let open = dir.path().join("open-ssh");
        fs::create_dir(&open).unwrap();
        set_mode(&open, 0o777);
        let err = append_authorized(&open, std::slice::from_ref(&line)).unwrap_err();
        assert!(err.contains("others could write"), "{err}");
        assert!(!open.join("authorized_keys").exists());
    }

    #[test]
    fn appending_reads_and_writes_the_file_it_opened_even_when_it_is_swapped_after_the_open_or_the_read(
    ) {
        for stage in ["opened", "read"] {
            let dir = tmp(&format!("append-swap-{stage}"));
            let ssh = dir.path().join(".ssh");
            fs::create_dir(&ssh).unwrap();
            set_mode(&ssh, 0o700);
            let file = ssh.join("authorized_keys");
            let moved = ssh.join("authorized_keys.moved");
            // the file opened: C, and no newline at its end
            fs::write(&file, ED_C).unwrap();
            set_mode(&file, 0o600);
            let a = authorized_line("a", &body(ED_A));
            let c = authorized_line("c", &body(ED_C));
            // what is put in its place: A already, with its newline
            let swapped = format!("{ED_A}\n");
            let added = append_authorized_with(&ssh, &[a.clone(), c], &|at| {
                if at == stage {
                    fs::rename(&file, &moved).unwrap();
                    fs::write(&file, &swapped).unwrap();
                }
            })
            .unwrap();
            // judged by what the opened file held (A not there, C there, no newline), and
            // written to it; the file put in its place is not touched
            assert_eq!(added, vec![a.clone()], "{stage}");
            assert_eq!(
                fs::read_to_string(&moved).unwrap(),
                format!("{ED_C}\n{a}\n"),
                "{stage}"
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), swapped, "{stage}");
        }
    }

    #[test]
    fn a_public_key_file_that_is_a_link_is_refused() {
        let dir = tmp("pub-link");
        let ssh = dir.path().join(".ssh");
        fs::create_dir(&ssh).unwrap();
        let real = dir.path().join("real.pub");
        fs::write(&real, format!("{ED_A}\n")).unwrap();
        std::os::unix::fs::symlink(&real, ssh.join("id_ed25519.pub")).unwrap();
        let err = find_public_key(&ssh, None).unwrap_err();
        assert!(err.contains("link"), "{err}");
        let err = find_public_key(&ssh, Some(&ssh.join("id_ed25519.pub"))).unwrap_err();
        assert!(err.contains("link"), "{err}");
        // the file itself is read
        assert_eq!(
            find_public_key(&ssh, Some(&real)).unwrap().1.fingerprint(),
            ED_A_FP
        );
    }

    /// A reader that counts the bytes taken from it.
    struct Counting<'a> {
        inner: &'a [u8],
        taken: usize,
    }

    impl Read for Counting<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.taken += n;
            Ok(n)
        }
    }

    #[test]
    fn only_the_first_line_of_a_public_key_file_is_read() {
        let private = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA-SECRET\n-----END OPENSSH PRIVATE KEY-----\n";
        let first = private.find('\n').unwrap() + 1;
        let mut r = Counting {
            inner: private.as_bytes(),
            taken: 0,
        };
        let err = pub_from(&mut r).unwrap_err();
        assert!(err.contains("private") && !err.contains("SECRET"), "{err}");
        assert!(
            r.taken <= first,
            "{} bytes read, the first line is {first}",
            r.taken
        );
        // a public key and more lines after it: the key, and nothing after its line read
        let text = format!("{ED_A}\nsomething else\n");
        let mut r = Counting {
            inner: text.as_bytes(),
            taken: 0,
        };
        assert_eq!(pub_from(&mut r).unwrap().fingerprint(), ED_A_FP);
        assert_eq!(r.taken, ED_A.len() + 1);
        // a first line longer than 16 KiB: refused, and no more than that read
        let long = "x".repeat(40 * 1024);
        let mut r = Counting {
            inner: long.as_bytes(),
            taken: 0,
        };
        assert!(pub_from(&mut r).is_err());
        assert!(r.taken <= MAX_PUB_BYTES as usize + 1, "{}", r.taken);
    }

    // ---- the third review of the fleet keys (bfc3a07) ----

    #[test]
    fn a_trust_file_outside_the_home_is_held_to_every_directory_up_to_the_root() {
        let dir = tmp("trusted-outside");
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        set_mode(&home, 0o700);
        // the data directory is not under the home: its parents are checked up to /
        let open = dir.path().join("open");
        let data = open.join("data");
        fs::create_dir_all(&data).unwrap();
        set_mode(&data, 0o700);
        set_mode(&open, 0o700);
        let path = data.join(TRUSTED_FILE);
        save_trusted(&path, &[trusted("a", ED_A)]).unwrap();
        // the temporary directory's own parents (/tmp: root's, sticky) are taken
        assert_eq!(load_trusted(&path, &home).unwrap().len(), 1);
        // a parent others could write
        set_mode(&open, 0o777);
        let err = load_trusted(&path, &home).unwrap_err();
        assert!(
            err.contains("open") && err.contains("others could write"),
            "{err}"
        );
        // sticky, but this user's and not root's: no exception
        set_mode(&open, 0o1777);
        let err = load_trusted(&path, &home).unwrap_err();
        assert!(
            err.contains("open") && err.contains("others could write"),
            "{err}"
        );
        set_mode(&open, 0o700);
        // the parent of the temporary directory too, and so on up
        set_mode(dir.path(), 0o777);
        let err = load_trusted(&path, &home).unwrap_err();
        set_mode(dir.path(), 0o700);
        assert!(err.contains("others could write"), "{err}");
        // and what trust would write is refused the same way, nothing written
        set_mode(&open, 0o757);
        let ctx = Ctx {
            trusted: path.clone(),
            ..ctx_in(&home)
        };
        assert!(trust_entry(&ctx, trusted("c", ED_C), &|| {}).is_err());
        set_mode(&open, 0o700);
        assert_eq!(
            load_trusted(&path, &home).unwrap(),
            vec![trusted("a", ED_A)]
        );
    }

    /// Run `f` on a thread of its own, and fail when it has not returned within `secs`: a
    /// read that blocks must fail the test, not hang it. `unblock` runs before the failing.
    fn within<T: Send>(secs: u64, unblock: impl FnOnce(), f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            s.spawn(move || {
                let _ = tx.send(f());
            });
            match rx.recv_timeout(std::time::Duration::from_secs(secs)) {
                Ok(out) => out,
                Err(_) => {
                    unblock();
                    panic!("did not return within {secs} s");
                }
            }
        })
    }

    /// A home with `a`'s key trusted, and the rows that have it.
    fn trusting_a(tag: &str) -> (tempfile::TempDir, Ctx, Vec<KeyRow>) {
        let dir = tmp(tag);
        let ctx = ctx_in(dir.path());
        save_trusted(&ctx.trusted, &[trusted("a", ED_A)]).unwrap();
        fs::create_dir(&ctx.ssh_dir).unwrap();
        set_mode(&ctx.ssh_dir, 0o700);
        (dir, ctx, vec![row("a", ED_A)])
    }

    #[test]
    fn sync_refuses_an_authorized_keys_that_is_a_link_even_with_nothing_to_add() {
        let (dir, ctx, rows) = trusting_a("sync-link");
        // the link's target has the key already: the plan would be empty
        let target = dir.path().join("elsewhere");
        fs::write(&target, format!("{ED_A}\n")).unwrap();
        set_mode(&target, 0o600);
        std::os::unix::fs::symlink(&target, ctx.ssh_dir.join("authorized_keys")).unwrap();
        for dry_run in [false, true] {
            let err = match apply_sync(&ctx, &rows, dry_run, &|| {}) {
                Err(e) => e,
                Ok(r) => panic!("dry run {dry_run}: taken, {} added", r.added.len()),
            };
            assert!(err.contains("link"), "{err}");
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), format!("{ED_A}\n"));
    }

    #[test]
    fn sync_refuses_an_authorized_keys_that_is_a_fifo_at_once() {
        let (_dir, ctx, rows) = trusting_a("sync-fifo");
        let fifo = ctx.ssh_dir.join("authorized_keys");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid C string
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // a reader stuck on the fifo is let go by opening it to write
        let unblock = || {
            let _ = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo);
        };
        for dry_run in [false, true] {
            let got = within(5, unblock, || {
                apply_sync(&ctx, &rows, dry_run, &|| {}).map(|r| r.added.len())
            });
            let err = got.expect_err("a fifo is taken");
            assert!(err.contains("not a plain file"), "{err}");
        }
    }

    #[test]
    fn a_private_key_in_any_column_makes_the_row_invalid() {
        let fp = ED_A_FP;
        let key = body(ED_A);
        let secret = "-----BEGIN OPENSSH PRIVATE KEY----- SECRET";
        for column in 0..5 {
            let col = |i: usize, v: &'static str| if i == column { secret } else { v };
            let host = col(0, "nuc");
            let fingerprint = if column == 1 { secret } else { fp };
            let k = if column == 2 {
                secret.to_owned()
            } else {
                key.clone()
            };
            let comment = col(3, "c");
            let updated_at = col(4, "2026-12-05T00:00:00Z");
            let r = key_row(host, fingerprint, Some(&k), Some(comment), Some(updated_at));
            assert_eq!(
                r.invalid.as_deref(),
                Some(PRIVATE_HIDDEN),
                "column {column}"
            );
            assert!(r.parsed.is_none(), "column {column}");
        }
    }

    /// The trust file's lock, held by another descriptor until it is dropped.
    fn hold_lock(ctx: &Ctx) -> fs::File {
        fs::create_dir_all(ctx.trusted.parent().unwrap()).unwrap();
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(ctx.trusted.with_file_name(format!("{TRUSTED_FILE}.lock")))
            .unwrap();
        // SAFETY: the descriptor is open
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }, 0);
        f
    }

    #[test]
    fn the_trust_files_lock_is_waited_for_a_while_only() {
        let (_dir, ctx, rows) = trusting_a("lock-wait");
        let ctx = Ctx {
            lock_wait: std::time::Duration::from_millis(400),
            ..ctx
        };
        let held = std::sync::Mutex::new(Some(hold_lock(&ctx)));
        let release = || drop(held.lock().unwrap().take());
        let started = std::time::Instant::now();
        let (t, u, s) = within(10, release, || {
            (
                trust_entry(&ctx, trusted("c", ED_C), &|| {}),
                untrust(&ctx, "a", ED_A_FP),
                apply_sync(&ctx, &rows, false, &|| {}).map(|r| r.added.len()),
            )
        });
        let took = started.elapsed();
        for err in [t.unwrap_err(), u.unwrap_err(), s.unwrap_err()] {
            assert!(err.contains("lock"), "{err}");
        }
        assert!(
            took >= std::time::Duration::from_millis(1200)
                && took < std::time::Duration::from_secs(5),
            "{took:?}"
        );
        // nothing was changed
        assert_eq!(
            load_trusted(&ctx.trusted, &ctx.home).unwrap(),
            vec![trusted("a", ED_A)]
        );
        assert!(!ctx.ssh_dir.join("authorized_keys").exists());
        // the commands' own waits
        assert_eq!(
            Ctx::here().unwrap().lock_wait,
            std::time::Duration::from_secs(30)
        );
        assert_eq!(LOCK_WAIT_ENSURE, std::time::Duration::from_secs(5));
    }

    #[test]
    fn what_is_written_goes_to_the_directory_that_was_checked_even_when_a_link_to_it_is_swapped() {
        for case in ["trust", "untrust", "sync"] {
            let dir = tmp(&format!("swap-{case}"));
            let home = dir.path();
            let (checked, other) = (home.join("checked"), home.join("other"));
            for d in [&checked, &other] {
                fs::create_dir(d).unwrap();
                set_mode(d, 0o700);
            }
            // the data directory is a link to a safe directory
            std::os::unix::fs::symlink(&checked, home.join("data")).unwrap();
            let ctx = ctx_in(home);
            save_trusted(&checked.join(TRUSTED_FILE), &[trusted("a", ED_A)]).unwrap();
            fs::create_dir(&ctx.ssh_dir).unwrap();
            set_mode(&ctx.ssh_dir, 0o700);
            // once the check is done, the link is made to point elsewhere
            let swap = || {
                fs::remove_file(home.join("data")).unwrap();
                std::os::unix::fs::symlink(&other, home.join("data")).unwrap();
            };
            match case {
                "trust" => {
                    update_trusted_with(&ctx.trusted, home, ctx.lock_wait, &swap, &|| {}, |t| {
                        t.push(trusted("c", ED_C));
                        Ok(())
                    })
                    .unwrap()
                }
                "untrust" => {
                    update_trusted_with(&ctx.trusted, home, ctx.lock_wait, &swap, &|| {}, |t| {
                        t.clear();
                        Ok(())
                    })
                    .unwrap()
                }
                _ => {
                    let r = apply_sync_with(&ctx, &[row("a", ED_A)], false, &swap, &|| {}).unwrap();
                    // it was read from the checked directory: a's key was trusted there
                    assert_eq!(r.added.len(), 1, "{case}");
                }
            }
            let names = |d: &Path| -> Vec<String> {
                fs::read_dir(d)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            };
            assert!(names(&other).is_empty(), "{case}: {:?}", names(&other));
            let kept = load_trusted(&checked.join(TRUSTED_FILE), home).unwrap();
            match case {
                "trust" => assert_eq!(kept.len(), 2, "{case}"),
                "untrust" => assert!(kept.is_empty(), "{case}"),
                _ => assert_eq!(kept.len(), 1, "{case}"),
            }
        }
    }

    fn sync_err(ctx: &Ctx, rows: &[KeyRow], dry_run: bool) -> String {
        match apply_sync(ctx, rows, dry_run, &|| {}) {
            Err(e) => e,
            Ok(r) => panic!("dry run {dry_run}: taken, {} added", r.added.len()),
        }
    }

    #[test]
    fn an_authorized_keys_with_another_name_or_a_private_key_in_it_is_refused_and_never_shown() {
        const SECRET: &str = "SECRETMATERIAL0123456789";
        let (dir, ctx, rows) = trusting_a("authorized-unsafe");
        let file = ctx.ssh_dir.join("authorized_keys");
        let is_clean = |what: &str, err: &str| {
            assert!(!err.contains(SECRET), "{what}: {err}");
            assert!(err.contains("by hand"), "{what}: {err}");
        };
        // 1) a second name: the file is a hard link to something else (a private key)
        let private = dir.path().join("id_ed25519");
        fs::write(
            &private,
            format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{SECRET}\n-----END OPENSSH PRIVATE KEY-----\n"),
        )
        .unwrap();
        set_mode(&private, 0o600);
        fs::hard_link(&private, &file).unwrap();
        for dry_run in [false, true] {
            let err = sync_err(&ctx, &rows, dry_run);
            assert!(err.contains("hard links"), "{err}");
            is_clean("hard link", &err);
        }
        let err = installed_here(&ctx).1.expect("a note");
        assert!(err.contains("hard links"), "{err}");
        is_clean("hard link, listing", &err);
        // a hard link of a file of public keys is refused as well
        fs::remove_file(&file).unwrap();
        fs::remove_file(&private).unwrap();
        fs::write(&private, format!("{ED_C}\n")).unwrap();
        set_mode(&private, 0o600);
        fs::hard_link(&private, &file).unwrap();
        assert!(sync_err(&ctx, &rows, false).contains("hard links"));
        assert_eq!(fs::read_to_string(&private).unwrap(), format!("{ED_C}\n"));
        fs::remove_file(&file).unwrap();
        // 2) one name, but a private key inside
        fs::write(
            &file,
            format!("{ED_C}\n-----BEGIN OPENSSH PRIVATE KEY-----\n{SECRET}\n"),
        )
        .unwrap();
        set_mode(&file, 0o600);
        let before = fs::read_to_string(&file).unwrap();
        for dry_run in [false, true] {
            let err = sync_err(&ctx, &rows, dry_run);
            assert!(err.contains("private key"), "{err}");
            is_clean("private key", &err);
        }
        let err = installed_here(&ctx).1.expect("a note");
        assert!(err.contains("private key"), "{err}");
        is_clean("private key, listing", &err);
        // not planned, not appended
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
        let err =
            append_authorized(&ctx.ssh_dir, &[authorized_line("a", &body(ED_A))]).unwrap_err();
        is_clean("private key, append", &err);
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }

    #[test]
    fn a_lock_try_that_is_interrupted_again_and_again_still_gives_up_at_the_deadline() {
        let tries = std::sync::atomic::AtomicU32::new(0);
        let started = std::time::Instant::now();
        let got = within(
            5,
            || {},
            || {
                try_until(
                    || {
                        // interrupted every time; stopped after 1000 tries, so a loop that
                        // never looks at the deadline fails this test instead of hanging it
                        let n = tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let errno = if n < 1000 { libc::EINTR } else { libc::EBADF };
                        Err(std::io::Error::from_raw_os_error(errno))
                    },
                    std::time::Duration::from_millis(300),
                    &"the-lock",
                )
            },
        );
        let err = got.expect_err("interrupted for good");
        assert!(err.contains("not let go within"), "{err}");
        assert!(started.elapsed() >= std::time::Duration::from_millis(300));
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert!(tries.load(std::sync::atomic::Ordering::SeqCst) > 1);
        // another error ends it at once
        let err = try_until(
            || Err(std::io::Error::from_raw_os_error(libc::EBADF)),
            std::time::Duration::from_secs(60),
            &"the-lock",
        )
        .unwrap_err();
        assert!(err.contains("cannot be locked"), "{err}");
    }

    #[test]
    fn a_refusal_says_why_and_what_to_do() {
        // ~/.ssh a link
        let dir = tmp("refusal-words");
        let real = dir.path().join("real-ssh");
        fs::create_dir(&real).unwrap();
        set_mode(&real, 0o700);
        let ssh = dir.path().join(".ssh");
        std::os::unix::fs::symlink(&real, &ssh).unwrap();
        let line = authorized_line("a", &body(ED_A));
        let err = append_authorized(&ssh, std::slice::from_ref(&line)).unwrap_err();
        for words in ["is a symlink", "only to a real", "by hand"] {
            assert!(err.contains(words), "{words}: {err}");
        }
        // authorized_keys a link
        let ssh2 = dir.path().join("ssh2");
        fs::create_dir(&ssh2).unwrap();
        set_mode(&ssh2, 0o700);
        std::os::unix::fs::symlink(dir.path().join("x"), ssh2.join("authorized_keys")).unwrap();
        let err = append_authorized(&ssh2, std::slice::from_ref(&line)).unwrap_err();
        for words in ["is a symlink", "only to a real", "by hand"] {
            assert!(err.contains(words), "{words}: {err}");
        }
        // a read-only authorized_keys: refused when a key is to be added, its mode untouched
        let ssh3 = dir.path().join("ssh3");
        fs::create_dir(&ssh3).unwrap();
        set_mode(&ssh3, 0o700);
        let file = ssh3.join("authorized_keys");
        fs::write(&file, format!("{ED_C}\n")).unwrap();
        set_mode(&file, 0o400);
        let err = append_authorized(&ssh3, std::slice::from_ref(&line)).unwrap_err();
        for words in ["read-only", "chmod u+w", "by hand"] {
            assert!(err.contains(words), "{words}: {err}");
        }
        assert_eq!(mode(&file), 0o400);
        assert_eq!(fs::read_to_string(&file).unwrap(), format!("{ED_C}\n"));
        // and nothing to add to it is no error
        let c = authorized_line("c", &body(ED_C));
        assert!(append_authorized(&ssh3, &[c]).unwrap().is_empty());
    }
}
