//! Only the npm global installation that fleet tools resolved is eligible.
//! The dispatcher never sends a path or an npm command over ssh.
use crate::fleet_cmd::{self, fail, with_store};
use crate::fleet_sessions::printable;
use crate::fleet_tmux::{run_bounded, run_bounded_with_path, BoundedOutcome};
use crate::fleet_tools::{self, Tools};
use crate::fleet_view::{parse_rfc3339_utc, State};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

const KEY: &str = "wrangler_version";
const PREVIEW: &str = "4.173.1";

#[derive(clap::ValueEnum, Clone)]
pub enum Tool {
    Wrangler,
}

#[derive(clap::Subcommand)]
pub enum Action {
    /// Pin the fleet's Wrangler version (exact X.Y.Z), without installing it
    Pin {
        tool: Tool,
        #[arg(value_parser=version)]
        version: String,
    },
    /// Upgrade existing npm global Wrangler installations, one host at a time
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
        Err("expected an exact Wrangler version X.Y.Z".into())
    }
}

impl Action {
    pub fn run(self) -> i32 {
        let result = match self {
            Self::Pin { version, .. } => with_store("pin wrangler", |s| {
                s.set_setting(KEY, &version, &fleet_cmd::now())
            })
            .map(|_| println!("wrangler pinned={version}")),
            Self::Upgrade {
                host, to, dry_run, ..
            } => upgrade(host, to, dry_run),
            Self::ApplyWrangler { target, expected } => {
                let receipt = apply(&target, &expected);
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

pub(crate) fn expiry(tools: Option<&Tools>, now: u64) -> Option<String> {
    let raw = tools?.wrangler.as_ref()?.login_expires_at.as_deref()?;
    let utc = raw.strip_suffix('Z')?;
    let whole = match utc.split_once('.') {
        Some((whole, digits))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            whole
        }
        _ => utc,
    };
    let expires = parse_rfc3339_utc(&format!("{whole}Z"))?;
    let tag = if expires <= now {
        "EXPIRED"
    } else if expires - now <= 30 * 86400 {
        "EXPIRING"
    } else {
        return None;
    };
    Some(format!(
        "Wrangler {tag} {} UTC — owner: check login, run wrangler login if needed",
        &whole[..10]
    ))
}

fn identity(host: &str, path: &str) -> String {
    Sha256::digest(format!("{host}\0{path}"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// Project node_modules/.bin and npx caches are never targets.
fn global_prefix(path: &Path) -> Option<&Path> {
    if path == Path::new("/opt/homebrew/bin/wrangler") {
        return Some(Path::new("/opt/homebrew"));
    }
    nvm_prefix(path)
}

fn nvm_prefix(path: &Path) -> Option<&Path> {
    let prefix = path.parent()?.parent()?;
    let node = prefix.file_name()?.to_str()?.strip_prefix('v')?;
    version(node).ok()?;
    (path.is_absolute()
        && path == prefix.join("bin/wrangler")
        && prefix.parent()?.ends_with(".nvm/versions/node"))
    .then_some(prefix)
}

fn resolved() -> Result<(String, PathBuf), &'static str> {
    let home = fleet_cmd::home().map_err(|_| "missing-home")?;
    let path = fleet_tools::tool_program(
        "wrangler",
        std::env::var_os("PATH").as_deref(),
        Some(Path::new(&home)),
    );
    let prefix = global_prefix(Path::new(&path)).ok_or("unsupported-source")?;
    let real = prefix.canonicalize().map_err(|_| "missing-prefix")?;
    let trusted_prefix = if prefix == Path::new("/opt/homebrew") {
        cfg!(target_os = "macos") && real == prefix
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
        || !Path::new(&path)
            .canonicalize()
            .is_ok_and(|p| p == real.join("lib/node_modules/wrangler/bin/wrangler.js"))
    {
        return Err("unsupported-source");
    }
    Ok((path, real))
}

fn probe(path: &str, env: &std::ffi::OsStr) -> Option<String> {
    match run_bounded_with_path(path, &["--version"], Duration::from_secs(10), env) {
        BoundedOutcome::Ran(s, out) if s.success() => version(out.lines().next()?.trim()).ok(),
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

fn apply(target: &str, expected: &str) -> Receipt {
    let mut receipt = Receipt::failed("probe-failed");
    let install = |r: &mut Receipt| -> Result<&'static str, &'static str> {
        let host = crate::host::resolve_host().ok_or("unknown-host")?;
        let (path, prefix) = resolved()?;
        if identity(&host, &path) != expected {
            return Err("host-or-path-changed");
        }
        let _lock = crate::fleet_ensure::take_lock(&prefix.join(".claudecat-wrangler.lock"))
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
            &format!("wrangler@{target}"),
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
        if r.after.as_deref() != Some(target) || resolved()?.0 != path {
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

fn remote(ssh: &str, target: &str, expected: &str) -> Receipt {
    // Both interpolated values are generated locally: validated decimal triplet and hex.
    let command = format!("~/.cargo/bin/claudecat fleet tools apply-wrangler {target} {expected}");
    let Ok(argv) = crate::fleet_patrol::ssh_argv(ssh, &command) else {
        return Receipt::failed("invalid-ssh");
    };
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    match run_bounded(&fleet_tools::ssh_program(), &args, Duration::from_secs(360)) {
        BoundedOutcome::Ran(status, out) if status.code() != Some(255) => {
            let Some(mut r) = out
                .lines()
                .filter_map(|s| s.strip_prefix("WRANGLER "))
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

fn upgrade(host: Option<String>, to: Option<String>, dry: bool) -> Result<(), String> {
    let me = crate::host::resolve_host().ok_or("cannot identify local host")?;
    let host = host.map(|h| if h == "." { me.clone() } else { h });
    let target =
        match to {
            Some(v) => version(&v)?,
            None => match with_store("wrangler pin", |s| s.setting(KEY))? {
                Some(v) => version(&v)?,
                None if dry => {
                    println!("No pin set. Preview only, example target {PREVIEW}");
                    PREVIEW.into()
                }
                None => return Err(
                    "set a pin with claudecat fleet tools pin wrangler X.Y.Z or specify --to X.Y.Z"
                        .into(),
                ),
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
        let info = row.tools.as_ref().and_then(|t| t.wrangler.as_ref());
        let before = info
            .and_then(|i| i.version.as_deref())
            .map(printable)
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
        if global_prefix(Path::new(path)).is_none() {
            println!(
                "{prefix} unsupported-or-unknown-source path={}",
                printable(path)
            );
            failed += 1;
            continue;
        }
        let method = format!(
            "npm install --global wrangler@{target} path={}",
            printable(path)
        );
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
            apply(&target, &expected)
        } else if let Some(address) = addresses
            .iter()
            .find(|a| a.host == row.host)
            .and_then(|a| a.row())
        {
            remote(&address.ssh, &target, &expected)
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
    println!("wrangler dry-run={dry} ok={ok} skipped={skipped} failed={failed}");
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
    fn expiry_boundaries_and_sources() {
        let tools: Tools = serde_json::from_value(
            serde_json::json!({"wrangler":{"login_expires_at":"2027-01-02T03:04:05.000Z"}}),
        )
        .unwrap();
        let end = parse_rfc3339_utc("2027-01-02T03:04:05Z").unwrap();
        assert!(expiry(Some(&tools), end - 30 * 86400 - 1).is_none());
        assert!(expiry(Some(&tools), end - 30 * 86400)
            .unwrap()
            .contains("EXPIRING"));
        assert!(expiry(Some(&tools), end).unwrap().contains("EXPIRED"));
        assert!(expiry(None, end).is_none());
        assert_eq!(
            global_prefix(Path::new("/opt/homebrew/bin/wrangler")),
            Some(Path::new("/opt/homebrew"))
        );
        for path in [
            "/tmp/opt/homebrew/bin/wrangler",
            "/project/node_modules/.bin/wrangler",
            "/home/me/.npm/_npx/hash/node_modules/.bin/wrangler",
            "/usr/bin/wrangler",
        ] {
            assert!(global_prefix(Path::new(path)).is_none());
        }
    }
}
