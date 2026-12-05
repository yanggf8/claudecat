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
use std::path::{Path, PathBuf};

pub const CREATE_KEYS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_keys (host TEXT NOT NULL, fingerprint TEXT NOT NULL, key TEXT NOT NULL, comment TEXT, updated_at TEXT NOT NULL, PRIMARY KEY(host, fingerprint))";
pub const UPSERT_KEY_SQL: &str = "INSERT INTO claudecat_fleet_keys (host, fingerprint, key, comment, updated_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT(host, fingerprint) DO UPDATE SET key = excluded.key, comment = excluded.comment, updated_at = excluded.updated_at";
pub const DELETE_OTHER_KEYS_SQL: &str =
    "DELETE FROM claudecat_fleet_keys WHERE host = ? AND fingerprint <> ?";
pub const SELECT_KEYS_SQL: &str = "SELECT host, fingerprint, key, comment, updated_at FROM claudecat_fleet_keys ORDER BY host, fingerprint";

/// The file of this machine's trusted keys, in its data directory (never in Turso).
pub const TRUSTED_FILE: &str = "fleet-trusted-keys";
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
    let checked = (|| -> Result<PublicKey, String> {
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
    let (parsed, invalid) = match checked {
        Ok(parsed) => (Some(parsed), None),
        Err(e) => (None, Some(e)),
    };
    KeyRow {
        host: host.to_owned(),
        fingerprint: fingerprint.to_owned(),
        key: key.map(str::to_owned),
        comment: comment.map(str::to_owned),
        updated_at: updated_at.map(str::to_owned),
        invalid,
        parsed,
    }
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

/// The trusted keys in `path`: none when there is no file. A file that others could write, or
/// that is not this user's, is an error.
pub fn load_trusted(path: &Path) -> Result<Vec<Trusted>, String> {
    let shown = path.display();
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{shown} cannot be read: {e}")),
    };
    if !meta.file_type().is_file() {
        return Err(format!("{shown} is not a plain file"));
    }
    // SAFETY: `geteuid` has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(format!("{shown} is not this user's"));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "others could write {shown} (mode {:04o}); make it 0600",
            meta.mode() & 0o7777
        ));
    }
    let text = fs::read_to_string(path).map_err(|e| format!("{shown} cannot be read: {e}"))?;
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

/// Write the trusted keys to `path` whole: 0600 from its making, by a rename.
pub fn save_trusted(path: &Path, trusted: &[Trusted]) -> Result<(), String> {
    let shown = path.display();
    let fail = |e: std::io::Error| format!("{shown} cannot be written: {e}");
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(fail)?;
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

/// `path`'s text, or none when there is no such file.
fn read_or_empty(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("{} cannot be read: {e}", path.display())),
    }
}

/// Append `lines` to `<ssh_dir>/authorized_keys`: the directory made 0700 when it is not there,
/// the file made 0600 when it is not there and opened to append when it is. A line whose key is
/// there already is skipped. Nothing that is there is changed. Returns the lines appended.
pub fn append_authorized(ssh_dir: &Path, lines: &[String]) -> Result<Vec<String>, String> {
    match fs::metadata(ssh_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a directory", ssh_dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(ssh_dir)
                .map_err(|e| format!("{} cannot be made: {e}", ssh_dir.display()))?;
        }
        Err(e) => return Err(format!("{}: {e}", ssh_dir.display())),
    }
    let file = ssh_dir.join("authorized_keys");
    let shown = file.display();
    let exists = match fs::symlink_metadata(&file) {
        Ok(meta) if meta.file_type().is_file() => true,
        Ok(_) => {
            return Err(format!(
                "{shown} is not a plain file (a link or something else): nothing is written"
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("{shown}: {e}")),
    };
    let before = if exists {
        read_or_empty(&file)?
    } else {
        String::new()
    };
    let mut have = installed_bodies(&before);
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
    let mut text = String::new();
    if !before.is_empty() && !before.ends_with('\n') {
        text.push('\n');
    }
    for line in &added {
        text.push_str(line);
        text.push('\n');
    }
    let mut open = fs::OpenOptions::new();
    open.custom_flags(libc::O_NOFOLLOW);
    if exists {
        open.append(true);
    } else {
        open.write(true).create_new(true).mode(0o600);
    }
    let mut f = open
        .open(&file)
        .map_err(|e| format!("{shown} cannot be opened: {e}"))?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{shown} cannot be written: {e}"))?;
    Ok(added)
}

/// A public key file: opened only when its name ends in `.pub`, and read up to 16 KiB.
fn read_pub(path: &Path) -> Result<PublicKey, String> {
    let shown = path.display();
    if path.extension().is_none_or(|e| e != "pub") {
        return Err(format!(
            "{shown}: only a public key file, whose name ends in .pub, is read"
        ));
    }
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|f| f.take(MAX_PUB_BYTES).read_to_string(&mut text))
        .map_err(|e| format!("{shown} cannot be read: {e}"))?;
    parse_public_key(&text).map_err(|e| format!("{shown}: {e}"))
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
}

impl Ctx {
    /// This machine's: `$HOME/.ssh`, the data directory's trust file, its host name.
    pub fn here() -> Result<Ctx, String> {
        let home = crate::fleet_cmd::home()?;
        Ok(Ctx {
            ssh_dir: PathBuf::from(home).join(".ssh"),
            trusted: crate::data_dir::data_dir().join(TRUSTED_FILE),
            me: crate::host::resolve_host(),
            now: crate::fleet::rfc3339_utc(crate::gate::unix_now()),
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

pub fn list<H: Http>(store: &Store<'_, H>, ctx: &Ctx) -> Result<Vec<ListedKey>, String> {
    let trusted = load_trusted(&ctx.trusted)?;
    let installed = installed_bodies(&read_or_empty(&ctx.authorized())?);
    let rows = store.list_keys()?;
    Ok(rows
        .into_iter()
        .map(|row| ListedKey {
            state: status(&row, ctx.me.as_deref(), &trusted, &installed),
            host: row.host,
            fingerprint: row.fingerprint,
            key: row.key,
            comment: row.comment,
            updated_at: row.updated_at,
            reason: row.invalid,
        })
        .collect())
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
                Some(why) => format!("{} (invalid: {why})", printable(&r.fingerprint)),
            })
            .collect();
        return Err(format!(
            "no key of {host} on the table has the fingerprint {shown} (its own, computed from the key); the table has {}. Compare with `ssh-keygen -lf` on {host}",
            there.join(", ")
        ));
    };
    let mut trusted = load_trusted(&ctx.trusted)?;
    let entry = Trusted {
        host: host.clone(),
        fingerprint: key.fingerprint(),
        body: key.body(),
    };
    if !trusted.contains(&entry) {
        trusted.push(entry);
        save_trusted(&ctx.trusted, &trusted)?;
    }
    Ok(format!(
        "trusted: {host} {shown} ({}); `claudecat fleet keys sync` appends it to {}",
        key.kind,
        ctx.authorized().display()
    ))
}

pub fn untrust(ctx: &Ctx, host: &str, fingerprint: &str) -> Result<Vec<String>, String> {
    let host = crate::fleet_cmd::host_arg(host)?;
    let shown = printable(fingerprint);
    let (gone, kept): (Vec<Trusted>, Vec<Trusted>) = load_trusted(&ctx.trusted)?
        .into_iter()
        .partition(|t| t.host == host && t.fingerprint == fingerprint);
    if gone.is_empty() {
        return Err(format!("{host} {shown} is not trusted here"));
    }
    save_trusted(&ctx.trusted, &kept)?;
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
    let trusted = load_trusted(&ctx.trusted)?;
    if trusted.is_empty() {
        // nothing can be added: Turso is not asked
        return Ok(SyncReport {
            added: Vec::new(),
            notes: Vec::new(),
        });
    }
    let rows = store.list_keys()?;
    let installed = installed_bodies(&read_or_empty(&ctx.authorized())?);
    let plan = plan_sync(&rows, ctx.me.as_deref(), &trusted, &installed);
    let notes = replaced(&rows, &trusted)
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
    let appended = append_authorized(&ctx.ssh_dir, &lines)?;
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
    match Ctx::here().and_then(|ctx| Ok((crate::fleet_cmd::open_store()?, ctx))) {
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

pub fn cmd_list(json: bool) -> i32 {
    let rows = match with_keys("keys", |store, ctx| list(store, ctx)) {
        Ok(rows) => rows,
        Err(e) => return crate::fleet_cmd::fail(&e),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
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
    let report = match load_trusted(&ctx.trusted) {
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
        assert_eq!(load_trusted(&path).unwrap(), vec![]);
        let list = vec![trusted("a", ED_A), trusted("b", RSA3072)];
        save_trusted(&path, &list).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(load_trusted(&path).unwrap(), list);
        save_trusted(&path, &list[..1]).unwrap();
        assert_eq!(load_trusted(&path).unwrap(), list[..1].to_vec());
        assert_eq!(mode(&path), 0o600);
        // nothing left of the writing
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("fleet-trusted-keys")]);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o620)).unwrap();
        let err = load_trusted(&path).unwrap_err();
        assert!(err.contains("others"), "{err}");
        // a line that is not `host fingerprint type base64`
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, "a SHA256:x\n").unwrap();
        assert!(load_trusted(&path).is_err());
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
}
