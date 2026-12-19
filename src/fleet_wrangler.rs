//! Only recognized installations matching the reported host and path are eligible.
//! The dispatcher never sends a path or an npm command over ssh.
use crate::fleet_cmd::{self, fail, with_store};
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded, run_bounded_with_path, BoundedOutcome};
use crate::fleet_tools::{self, ProbeResult, Tools};
use crate::fleet_view::{parse_rfc3339_utc, State};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

const KEY: &str = "wrangler_version";
const PREVIEW: &str = "4.173.1";

#[derive(clap::ValueEnum, Clone, Copy, PartialEq)]
pub enum Tool {
    Wrangler,
    Codex,
}
impl Tool {
    fn name(self) -> &'static str {
        match self {
            Self::Wrangler => "wrangler",
            Self::Codex => "codex",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Wrangler => KEY,
            Self::Codex => "codex_version",
        }
    }
    fn package(self) -> &'static str {
        match self {
            Self::Wrangler => "wrangler",
            Self::Codex => "@openai/codex",
        }
    }
}

#[derive(clap::Subcommand)]
pub enum Action {
    /// Pin the tool version (exact X.Y.Z), without installing it
    Pin {
        tool: Tool,
        #[arg(value_parser=version)]
        version: String,
    },
    /// Upgrade existing npm global or Codex standalone installations, one host at a time
    Upgrade {
        tool: Tool,
        /// Only this host (. means local)
        #[arg(long)]
        host: Option<String>,
        /// Override the pin for this run only
        #[arg(long,value_parser=version)]
        to: Option<String>,
        /// Show snapshot-based plans without ssh or installation
        #[arg(long)]
        dry_run: bool,
    },
    /// Fixed ssh endpoint, verifying the hostname and executable path against inventory.
    #[command(hide = true)]
    ApplyCodex {
        #[arg(value_parser=version)]
        target: String,
        expected: String,
    },
    #[command(hide = true)]
    ApplyWrangler {
        #[arg(value_parser=version)]
        target: String,
        expected: String,
    },
}

fn version(s: &str) -> Result<String, String> {
    if s.split('.').count() == 3
        && s.split('.')
            .all(|n| n.parse::<u32>().is_ok_and(|v| v.to_string() == n))
    {
        Ok(s.to_owned())
    } else {
        Err("expected an exact version X.Y.Z".into())
    }
}

impl Action {
    pub fn run(self) -> i32 {
        let result = match self {
            Self::Pin { tool, version } => with_store("pin tool", |s| {
                s.set_setting(tool.key(), &version, &fleet_cmd::now())
            })
            .map(|_| println!("{} pinned={version}", tool.name())),
            Self::Upgrade {
                host,
                to,
                dry_run,
                tool,
            } => upgrade(tool, host, to, dry_run),
            Self::ApplyCodex { target, expected } => {
                let receipt = apply(Tool::Codex, &target, &expected);
                println!("CODEX {}", serde_json::to_string(&receipt).unwrap());
                return i32::from(!receipt.success());
            }
            Self::ApplyWrangler { target, expected } => {
                let receipt = apply(Tool::Wrangler, &target, &expected);
                println!("WRANGLER {}", serde_json::to_string(&receipt).unwrap());
                return i32::from(!receipt.success());
            }
        };
        match result {
            Ok(()) => 0,
            Err(e) => fail(&format!("fleet tools: {e}")),
        }
    }
}

/// What is said of a wrangler login: `Attention` is the owner's to act on; `Unverified` is a
/// thing not known, said in the tools table and never a patrol's `attention`.
#[derive(Debug, PartialEq)]
pub(crate) enum LoginNote {
    Attention(String),
    Unverified(String),
}

/// wrangler's `expiration_time` as unix seconds, fractions dropped; `None` where it is not an
/// RFC 3339 UTC time.
pub(crate) fn expires_at(raw: &str) -> Option<u64> {
    let utc = raw.strip_suffix('Z')?;
    let whole = match utc.split_once('.') {
        Some((whole, digits))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            whole
        }
        _ => utc,
    };
    parse_rfc3339_utc(&format!("{whole}Z"))
}

/// A login with a refresh token renews its access token itself, so its date alone warns of
/// nothing: only `whoami` having refused it does, and a past date nothing has vouched for is
/// `Unverified`. Without a refresh token (`logged_in` false) the date is all there is. Where
/// `logged_in` cannot be told, nothing is said.
pub(crate) fn expiry(tools: Option<&Tools>, now: u64) -> Option<LoginNote> {
    let info = tools?.wrangler.as_ref()?;
    let renews = info.logged_in?;
    let probe = info.login_probe.as_ref().filter(|_| renews);
    if let Some(probe) = probe {
        match probe.result {
            ProbeResult::Invalid => {
                return Some(LoginNote::Attention(format!(
                    "Wrangler login INVALID, whoami failed {} UTC — owner: run wrangler login on this host",
                    printable(probe.at.get(..10).unwrap_or(&probe.at))
                )))
            }
            ProbeResult::Valid => return None,
            ProbeResult::Unknown => {}
        }
    }
    let raw = info.login_expires_at.as_deref()?;
    let expires = expires_at(raw)?;
    // parsed above, so the first ten characters are the date
    let date = raw.get(..10)?;
    if renews {
        return (expires <= now).then(|| {
            LoginNote::Unverified(format!(
                "Wrangler login unverified, access token expired {date} UTC (renews itself on use)"
            ))
        });
    }
    let tag = if expires <= now {
        "EXPIRED"
    } else if expires - now <= 30 * 86400 {
        "EXPIRING"
    } else {
        return None;
    };
    Some(LoginNote::Attention(format!(
        "Wrangler {tag} {date} UTC — owner: check login, run wrangler login if needed"
    )))
}

fn identity(host: &str, path: &str) -> String {
    Sha256::digest(format!("{host}\0{path}"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// Project node_modules/.bin and npx caches are never targets.
fn global_prefix(path: &Path, tool: Tool) -> Option<&Path> {
    let bin = path.parent()?;
    let prefix = bin.parent()?;
    if !path.is_absolute() || path != prefix.join("bin").join(tool.name()) {
        return None;
    }
    if prefix == Path::new("/opt/homebrew")
        || (tool == Tool::Codex && prefix == Path::new("/usr/local"))
    {
        return Some(prefix);
    }
    version(prefix.file_name()?.to_str()?.strip_prefix('v')?).ok()?;
    prefix
        .parent()?
        .ends_with(".nvm/versions/node")
        .then_some(prefix)
}

fn resolved(tool: Tool) -> Result<(String, PathBuf), &'static str> {
    let home = fleet_cmd::home().map_err(|_| "missing-home")?;
    let path = fleet_tools::tool_program(
        tool.name(),
        std::env::var_os("PATH").as_deref(),
        Some(Path::new(&home)),
    );
    let bin = Path::new(&path);
    if tool == Tool::Codex && standalone(bin) {
        let root = Path::new(&home).join(".codex/packages/standalone");
        let entry = root.join("current/bin/codex");
        let real = entry.canonicalize().map_err(|_| "missing-standalone")?;
        if (bin != Path::new(&home).join(".local/bin/codex") && bin != entry)
            || !bin.canonicalize().is_ok_and(|p| p == real)
            || !real.starts_with(root.join("releases"))
        {
            return Err("unsupported-source");
        }
        return Ok((path, root));
    }
    let prefix = global_prefix(bin, tool).ok_or("unsupported-source")?;
    let real = prefix.canonicalize().map_err(|_| "missing-prefix")?;
    let trusted_prefix = if prefix == Path::new("/opt/homebrew") {
        cfg!(target_os = "macos") && real == prefix
    } else if prefix == Path::new("/usr/local") {
        real == prefix
    } else {
        let base = Path::new(&home)
            .join(".nvm/versions/node")
            .canonicalize()
            .map_err(|_| "missing-nvm")?;
        real.parent() == Some(base.as_path())
    };
    // A Homebrew formula links into Cellar and fails the npm entrypoint check.
    if !trusted_prefix
        || !prefix.join("bin/node").is_file()
        || !prefix.join("bin/npm").is_file()
        || !Path::new(&path).canonicalize().is_ok_and(|p| {
            p == real.join(format!(
                "lib/node_modules/{}/bin/{}.js",
                tool.package(),
                tool.name()
            ))
        })
    {
        return Err("unsupported-source");
    }
    Ok((path, real))
}

fn probe(path: &str, env: &std::ffi::OsStr) -> Option<String> {
    match run_bounded_with_path(path, &["--version"], Duration::from_secs(10), env) {
        BoundedOutcome::Ran(s, out) if s.success() => {
            version(out.lines().next()?.trim().trim_start_matches("codex-cli ")).ok()
        }
        _ => None,
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
struct Receipt {
    before: Option<String>,
    after: Option<String>,
    status: String,
}
impl Receipt {
    fn success(&self) -> bool {
        matches!(self.status.as_str(), "verified" | "already-current")
    }
    fn failed(status: &str) -> Self {
        Self {
            before: None,
            after: None,
            status: status.to_owned(),
        }
    }
}

fn standalone(bin: &Path) -> bool {
    bin.is_absolute()
        && (bin.ends_with(".local/bin/codex")
            || bin.ends_with(".codex/packages/standalone/current/bin/codex"))
}

// Pin both the installer and its requested release. Only a matching digest
// from the tagged GitHub release permits executing the downloaded installer.
fn installer_digest(data: &[u8], target: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(data).ok()?;
    if v["tag_name"] != format!("rust-v{target}") {
        return None;
    }
    let digest = v["assets"]
        .as_array()?
        .iter()
        .find(|a| a["name"] == "install.sh")?["digest"]
        .as_str()?
        .strip_prefix("sha256:")?;
    (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())).then(|| digest.into())
}
fn install_standalone(exe: &Path, target: &str) -> Result<(), &'static str> {
    let tmp = crate::fleet_ops::Scratch::new().map_err(|_| "staging-failed")?;
    let get = |url: &str, path: &Path| match run_bounded(
        "/usr/bin/curl",
        &[
            "-q",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "-fsSL",
            "--max-time",
            "45",
            "--max-filesize",
            "4194304",
            "-o",
            path.to_str().ok_or("invalid-path")?,
            url,
        ],
        Duration::from_secs(50),
    ) {
        BoundedOutcome::Ran(s, _) if s.success() => Ok(()),
        _ => Err("download-failed"),
    };
    let meta = tmp.0.join("release.json");
    get(
        &format!("https://api.github.com/repos/openai/codex/releases/tags/rust-v{target}"),
        &meta,
    )?;
    let digest = installer_digest(
        &std::fs::read(meta).map_err(|_| "metadata-unavailable")?,
        target,
    )
    .ok_or("missing-installer-digest")?;
    let file = tmp.0.join("install.sh");
    get(
        &format!("https://github.com/openai/codex/releases/download/rust-v{target}/install.sh"),
        &file,
    )?;
    if crate::fleet_ops::file_digest(&file).map_err(|_| "hash-failed")? != digest {
        return Err("installer-digest-mismatch");
    }
    let home = fleet_cmd::home().map_err(|_| "missing-home")?;
    let args = [
        "gate",
        "run",
        "--kind",
        "build",
        "--",
        "/usr/bin/env",
        "-i",
        &format!("HOME={home}"),
        "PATH=/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin",
        "/bin/sh",
        file.to_str().ok_or("invalid-path")?,
        "--release",
        target,
    ];
    match run_bounded(&exe.to_string_lossy(), &args, Duration::from_secs(300)) {
        BoundedOutcome::Ran(s, _) if s.success() => Ok(()),
        BoundedOutcome::Ran(s, _) if s.code() == Some(75) => Err("gate-denied"),
        BoundedOutcome::Ran(_, _) => Err("installer-failed"),
        _ => Err("install-outcome-unknown"),
    }
}

fn apply(tool: Tool, target: &str, expected: &str) -> Receipt {
    let mut receipt = Receipt::failed("probe-failed");
    let install = |r: &mut Receipt| -> Result<&'static str, &'static str> {
        let host = crate::host::resolve_host().ok_or("unknown-host")?;
        let (path, prefix) = resolved(tool)?;
        if identity(&host, &path) != expected {
            return Err("host-or-path-changed");
        }
        let _lock = crate::fleet_ensure::take_lock(
            &prefix.join(format!(".claudecat-{}.lock", tool.name())),
        )
        .map_err(|_| "lock-failed")?
        .ok_or("busy")?;
        let env = fleet_tools::path_for_program(&path, std::env::var_os("PATH").as_deref());
        r.before = probe(&path, &env);
        let before = r.before.as_deref().ok_or("probe-failed")?;
        if before == target {
            r.after = r.before.clone();
            return Ok("already-current");
        }
        let exe = std::env::current_exe().map_err(|_| "missing-claudecat")?;
        if tool == Tool::Codex && standalone(Path::new(&path)) {
            install_standalone(&exe, target)?;
            r.after = probe(&path, &env);
            if r.after.as_deref() != Some(target) || resolved(tool)?.0 != path {
                return Err("verification-failed");
            }
            return Ok("verified");
        }
        let npm = prefix.join("bin/npm");
        let args = [
            "gate",
            "run",
            "--kind",
            "build",
            "--",
            npm.to_str().ok_or("invalid-path")?,
            "install",
            "--global",
            "--prefix",
            prefix.to_str().ok_or("invalid-path")?,
            "--no-audit",
            "--no-fund",
            "--engine-strict",
            &format!("{}@{target}", tool.package()),
        ];
        let verdict = match run_bounded_with_path(
            &exe.to_string_lossy(),
            &args,
            Duration::from_secs(300),
            &env,
        ) {
            BoundedOutcome::Ran(s, _) if s.success() => Ok(()),
            BoundedOutcome::Ran(s, _) if s.code() == Some(75) => Err("gate-denied"),
            BoundedOutcome::Ran(_, _) => Err("npm-failed"),
            _ => Err("install-outcome-unknown"),
        };
        r.after = probe(&path, &env);
        verdict?;
        if r.after.as_deref() != Some(target) || resolved(tool)?.0 != path {
            return Err("verification-failed");
        }
        Ok("verified")
    };
    receipt.status = install(&mut receipt).unwrap_or_else(|s| s).into();
    if receipt.success() && fleet_cmd::push(fleet_cmd::DEFAULT_TIMEOUT_SECS) != 0 {
        receipt.status = "snapshot-push-failed".into();
    }
    receipt
}

fn remote(tool: Tool, ssh: &str, target: &str, expected: &str) -> Receipt {
    // Both interpolated values are generated locally: validated decimal triplet and hex.
    let command = format!(
        "~/.cargo/bin/claudecat fleet tools apply-{} {target} {expected}",
        tool.name()
    );
    let marker = format!("{} ", tool.name().to_uppercase());
    let Ok(argv) = crate::fleet_patrol::ssh_argv(ssh, &command) else {
        return Receipt::failed("invalid-ssh");
    };
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    match run_bounded(&fleet_tools::ssh_program(), &args, Duration::from_secs(420)) {
        BoundedOutcome::Ran(status, out) if status.code() != Some(255) => {
            let Some(mut r) = out
                .lines()
                .filter_map(|s| s.strip_prefix(&marker))
                .next_back()
                .and_then(|s| serde_json::from_str::<Receipt>(s).ok())
            else {
                return Receipt::failed("missing-receipt");
            };
            if r.status.len() > 48
                || !r
                    .status
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'-')
                || r.before.iter().chain(&r.after).any(|v| version(v).is_err())
            {
                return Receipt::failed("invalid-receipt");
            }
            if r.success() && (!status.success() || r.after.as_deref() != Some(target)) {
                r.status = "verification-failed".into();
            }
            r
        }
        BoundedOutcome::Failed => Receipt::failed("ssh-outcome-unknown"),
        _ => Receipt::failed("ssh-failed"),
    }
}

fn upgrade(tool: Tool, host: Option<String>, to: Option<String>, dry: bool) -> Result<(), String> {
    let me = crate::host::resolve_host().ok_or("cannot identify local host")?;
    let host = host.map(|h| if h == "." { me.clone() } else { h });
    let target = match to {
        Some(v) => version(&v)?,
        None => match with_store("tool pin", |s| s.setting(tool.key()))? {
            Some(v) => version(&v)?,
            None if dry && tool == Tool::Wrangler => {
                println!("No pin set. Preview only, example target {PREVIEW}");
                PREVIEW.into()
            }
            None => {
                return Err(format!(
                    "set a pin with claudecat fleet tools pin {} X.Y.Z or specify --to X.Y.Z",
                    tool.name()
                ))
            }
        },
    };
    let mut rows = fleet_cmd::summaries(fleet_cmd::report_stale_limit_secs)?;
    let (asleep, _) = with_store("asleep", |s| s.list_asleep())?;
    for row in &mut rows {
        row.asleep_expected = asleep.contains_key(&row.host);
    }
    rows.retain(|r| host.as_ref().is_none_or(|h| *h == r.host));
    if rows.is_empty() {
        return Err("no matching fleet snapshot".into());
    }
    let addresses = if dry || rows.iter().all(|r| r.host == me) {
        Vec::new()
    } else {
        with_store("hosts", |s| s.list_hosts())?
    };
    let (mut ok, mut skipped, mut failed) = (0, 0, 0);
    for row in rows {
        let name = printable(&row.host);
        let info = row.tools.as_ref().and_then(|t| match tool {
            Tool::Codex => t.codex.as_ref(),
            Tool::Wrangler => t.wrangler.as_ref(),
        });
        let before = info
            .and_then(|i| i.version.as_deref())
            .map(|s| printable(s.trim_start_matches("codex-cli ")))
            .unwrap_or_else(|| {
                if row.tools.is_some() && info.is_none() {
                    "absent".into()
                } else {
                    "unknown".into()
                }
            });
        let path = info.and_then(|i| i.path.as_deref()).unwrap_or("");
        let prefix = format!("{name} before={before} target={target}");
        if matches!(row.state, State::Stale | State::Unknown) {
            let status = if row.asleep_expected {
                "pending-asleep"
            } else if row.state == State::Unknown {
                "unknown-host-status"
            } else {
                "stale"
            };
            println!("{prefix} {status}");
            if row.asleep_expected {
                skipped += 1;
            } else {
                failed += 1;
            }
            continue;
        }
        if info.is_none() && row.tools.is_some() {
            println!("{prefix} skipped-absent");
            skipped += 1;
            continue;
        }
        let bin = Path::new(path);
        let standalone = tool == Tool::Codex && standalone(bin);
        if !standalone
            && (bin.file_name().and_then(|v| v.to_str()) != Some(tool.name())
                || global_prefix(bin, tool).is_none())
        {
            println!(
                "{prefix} unsupported-or-unknown-source path={}",
                printable(path)
            );
            failed += 1;
            continue;
        }
        let method = if standalone {
            format!("standalone --release {target} path={}", printable(path))
        } else {
            format!(
                "npm install --global {}@{target} path={}",
                tool.package(),
                printable(path)
            )
        };
        if dry {
            let plan = if before == target {
                "already-current"
            } else {
                "would-install"
            };
            println!("{prefix} {plan} {method}");
            ok += 1;
            continue;
        }
        let expected = identity(&row.host, path);
        let receipt = if row.host == me {
            apply(tool, &target, &expected)
        } else if let Some(address) = addresses
            .iter()
            .find(|a| a.host == row.host)
            .and_then(|a| a.row())
        {
            remote(tool, &address.ssh, &target, &expected)
        } else {
            Receipt::failed("missing-ssh-address")
        };
        println!(
            "{name} before={} target={target} after={} {} {method}",
            receipt.before.as_deref().unwrap_or(&before),
            receipt.after.as_deref().unwrap_or("unknown"),
            receipt.status
        );
        if receipt.success() {
            ok += 1;
        } else {
            failed += 1;
        }
    }
    println!(
        "{} dry-run={dry} ok={ok} skipped={skipped} failed={failed}",
        tool.name()
    );
    if failed > 0 {
        Err("one or more hosts failed".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_selection_and_digest_require_exact_matches() {
        assert!(standalone(Path::new("/home/user/.local/bin/codex")));
        assert!(global_prefix(Path::new("/usr/local/bin/codex"), Tool::Codex).is_some());
        assert!(global_prefix(
            Path::new("/home/u/.nvm/versions/node/v22.1.0/bin/codex"),
            Tool::Codex
        )
        .is_some());
        assert!(global_prefix(
            Path::new("/home/u/project/node_modules/.bin/codex"),
            Tool::Codex
        )
        .is_none());
        let sha = "a".repeat(64);
        let meta=serde_json::json!({"tag_name":"rust-v1.2.3","assets":[{"name":"install.sh","digest":format!("sha256:{sha}")}]}).to_string();
        assert_eq!(installer_digest(meta.as_bytes(), "1.2.3"), Some(sha));
        assert!(installer_digest(meta.as_bytes(), "1.2.4").is_none());
        assert!(installer_digest(meta.replace("sha256", "md5").as_bytes(), "1.2.3").is_none());
    }
    #[test]
    fn expiry_boundaries_and_sources() {
        let tools: Tools = serde_json::from_value(
            serde_json::json!({"wrangler":{"logged_in":false,"login_expires_at":"2027-01-02T03:04:05.000Z"}}),
        )
        .unwrap();
        let end = parse_rfc3339_utc("2027-01-02T03:04:05Z").unwrap();
        assert!(expiry(Some(&tools), end - 30 * 86400 - 1).is_none());
        assert!(attention(expiry(Some(&tools), end - 30 * 86400)).contains("EXPIRING"));
        assert!(attention(expiry(Some(&tools), end)).contains("EXPIRED"));
        assert!(expiry(None, end).is_none());
        assert_eq!(
            global_prefix(Path::new("/opt/homebrew/bin/wrangler"), Tool::Wrangler),
            Some(Path::new("/opt/homebrew"))
        );
        for path in [
            "/tmp/opt/homebrew/bin/wrangler",
            "/project/node_modules/.bin/wrangler",
            "/home/me/.npm/_npx/hash/node_modules/.bin/wrangler",
            "/usr/bin/wrangler",
        ] {
            assert!(global_prefix(Path::new(path), Tool::Wrangler).is_none());
        }
    }

    fn attention(note: Option<LoginNote>) -> String {
        match note {
            Some(LoginNote::Attention(note)) => note,
            other => panic!("not an attention: {other:?}"),
        }
    }

    #[test]
    fn a_login_that_renews_itself_is_judged_by_what_whoami_said_not_by_the_date() {
        let end = parse_rfc3339_utc("2027-01-02T03:04:05Z").unwrap();
        let note = |logged_in: Option<bool>, result: Option<&str>, now: u64| {
            let mut wrangler = serde_json::json!({"login_expires_at":"2027-01-02T03:04:05Z"});
            if let Some(v) = logged_in {
                wrangler["logged_in"] = v.into();
            }
            if let Some(result) = result {
                wrangler["login_probe"] =
                    serde_json::json!({"at":"2027-01-03T00:00:00Z","result":result});
            }
            let tools: Tools =
                serde_json::from_value(serde_json::json!({ "wrangler": wrangler })).unwrap();
            expiry(Some(&tools), now)
        };
        // not expired, or whoami said it is good: nothing, and never EXPIRING
        assert_eq!(note(Some(true), None, end - 60), None);
        assert_eq!(note(Some(true), Some("unknown"), end - 60), None);
        assert_eq!(note(Some(true), Some("valid"), end + 60), None);
        // expired and nothing says it is good: unverified, not an attention
        for result in [None, Some("unknown")] {
            match note(Some(true), result, end) {
                Some(LoginNote::Unverified(text)) => {
                    assert!(
                        text.contains("unverified") && text.contains("2027-01-02"),
                        "{text}"
                    );
                }
                other => panic!("{other:?}"),
            }
        }
        let text = attention(note(Some(true), Some("invalid"), end + 60));
        assert!(
            text.contains("2027-01-03")
                && text.contains("wrangler login")
                && text.contains("owner:"),
            "{text}"
        );
        // cannot tell whether logged in: the date warns of nothing
        assert_eq!(note(None, None, end + 60), None);
    }
}
