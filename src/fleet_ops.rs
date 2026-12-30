//! Fleet operator commands share inventory and bounded SSH transport.
use crate::{
    fleet_cmd as cmd,
    fleet_sessions::HostRow,
    fleet_tmux::{run_bounded, BoundedOutcome},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

pub(crate) fn finish(r: Result<(), String>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => cmd::fail(&e),
    }
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|c| c.is_ascii_hexdigit())
}
fn address(host: &str) -> Result<HostRow, String> {
    cmd::with_store("hosts", |s| s.list_hosts())?
        .iter()
        .find(|r| r.host == host)
        .and_then(|r| r.row())
        .ok_or_else(|| format!("no usable fleet hosts entry for {host}"))
}

pub(crate) fn command(row: &HostRow, local: bool, script: &str) -> Result<Vec<String>, String> {
    let checked = format!(
        "test \"$(hostname)\" = {} || exit 78\n{}",
        quote(&row.host),
        script
    );
    if local {
        return Ok(vec!["/bin/sh".into(), "-c".into(), checked]);
    }
    let mut argv = vec![crate::fleet_tools::ssh_program()];
    argv.extend(crate::fleet_patrol::ssh_argv(
        &row.ssh,
        &format!("/bin/sh -c {}", quote(&checked)),
    )?);
    Ok(argv)
}
fn execute(argv: &[String], input: Option<&Path>, secs: u64) -> Result<String, String> {
    let mut args = vec![
        "-c",
        "src=$1; shift; exec \"$@\" < \"$src\"",
        "fleet",
        input
            .unwrap_or(Path::new("/dev/null"))
            .to_str()
            .ok_or("invalid path")?,
    ];
    args.extend(argv.iter().map(String::as_str));
    match run_bounded("/bin/sh", &args, Duration::from_secs(secs)) {
        BoundedOutcome::Ran(s, out) if s.success() => Ok(out),
        BoundedOutcome::Ran(s, out) => {
            let last = |mark: &str| {
                out.lines()
                    .filter_map(|s| s.strip_prefix(mark))
                    .map(crate::fleet_sessions::printable)
                    .collect::<Vec<_>>()
            };
            let step = last("STEP ").pop().unwrap_or("connect".into());
            // The step stays the first word: the diagnosis reads it there.
            let said = last("SAID ").join(" | ");
            let colon = if said.is_empty() { "" } else { ": " };
            Err(format!("{step} ({s}){colon}{said}"))
        }
        _ => Err("timeout or unavailable command; outcome unknown".into()),
    }
}
pub(crate) fn query(host: &str, script: &str) -> Result<String, String> {
    execute(&command(&address(host)?, false, script)?, None, 25)
}

#[derive(clap::Subcommand)]
pub enum Ssh {
    /// Probe one host over its registered SSH route (even for .)
    Status {
        #[arg(long, default_value = ".")]
        host: String,
        #[arg(long)]
        json: bool,
    },
    /// Make this machine's SSH client config from fleet hosts and fleet nick (a preview without --apply)
    Config {
        /// Write ~/.ssh/claudecat.conf and the Include line in ~/.ssh/config
        #[arg(long)]
        apply: bool,
        /// Take both away again instead
        #[arg(long)]
        remove: bool,
        #[arg(long)]
        json: bool,
    },
    /// Connect stdin and stdout to a host, by its LAN first (ssh runs it, as a ProxyCommand)
    #[command(hide = true)]
    Dial {
        lan_name: String,
        host: String,
        port: u16,
    },
}
impl Ssh {
    pub fn run(self) -> i32 {
        finish(match self {
            Self::Status { host, json } => ssh_status(&host, json),
            Self::Config {
                apply,
                remove,
                json,
            } => crate::fleet_ssh_config::run(apply, remove, json),
            Self::Dial {
                lan_name,
                host,
                port,
            } => crate::fleet_ssh_lan::dial(&lan_name, &host, port),
        })
    }
}
fn ssh_status(host: &str, as_json: bool) -> Result<(), String> {
    let host = cmd::host_arg(host)?;
    let row = address(&host)?;
    let port = crate::fleet_ssh_health::port(&row.ssh)?;
    let script = format!(
        r#"
echo connected
if command -v ss >/dev/null 2>&1; then
 if sockets=$(ss -H -ltn 'sport = :{port}'); then
    if test -n "$sockets"; then echo listening; else echo stopped; fi
 fi
elif command -v lsof >/dev/null 2>&1; then
 if lsof -nP -iTCP:{port} -sTCP:LISTEN >/dev/null 2>&1; then echo listening; fi
fi
if test -e /etc/claudecat-ssh-guard.disabled; then echo disabled
elif test ! -x /usr/local/sbin/claudecat-ssh-guard; then echo absent
elif command -v pgrep >/dev/null 2>&1; then
 if pgrep -u 0 -f '^/bin/sh /usr/local/sbin/claudecat-ssh-guard --watch$' >/dev/null; then echo running; else echo inactive; fi
fi
if test -f "$HOME/.config/systemd/user/claudecat-fleet-patrol-notify.service"; then echo unit; fi
exit 0"#
    );
    let result = execute(&command(&row, false, &script)?, None, 25);
    let text = result.as_deref().unwrap_or("");
    let has = |s: &str| text.lines().any(|v| v == s);
    let connected = has("connected");
    let state = |choices: &[&'static str]| {
        choices
            .iter()
            .copied()
            .find(|s| has(s))
            .unwrap_or("unknown")
    };
    let listener = state(&["listening", "stopped"]);
    let guard = state(&["running", "inactive", "absent", "disabled"]);
    let unit = if !connected {
        "unknown"
    } else if has("unit") {
        "installed"
    } else {
        "absent"
    };
    let alert = |kind: &str| match cmd::with_store("ssh status", |s| {
        s.setting(&format!("ssh_alert:{kind}:{host}"))
    }) {
        Ok(Some(_)) => "open",
        Ok(None) => "clear",
        Err(_) => "unknown",
    };
    let (local, remote) = (alert("listen"), alert("patrol"));
    // of the machine this runs on, whichever host was probed; it never changes the exit code
    let (config, reason) = crate::fleet_ssh_config::state();
    // a conflict is for a person to settle first
    let fix = (!matches!(config, "ok" | "conflict")).then_some(crate::fleet_ssh_config::FIX);
    if as_json {
        println!(
            "{}",
            json!({"host":host,"port":port,"connected":connected,"listener":listener,"guard":guard,"notify_unit":unit,"listener_alert":local,"patrol_alert":remote,"ssh_config":config,"ssh_config_fix":fix,"ssh_config_reason":reason,"error":result.as_ref().err()})
        );
    } else {
        println!("{host}:{port} connected={connected} listener={listener} guard={guard} notify_unit={unit} listener_alert={local} patrol_alert={remote}");
        println!(
            "this machine: ssh_config={config}{}{}",
            fix.map_or(String::new(), |f| format!(", run `{f}`")),
            reason.map_or(String::new(), |r| format!(": {}", r.replace('\n', "; ")))
        );
    }
    result?;
    if !connected || listener == "stopped" {
        return Err("SSH check failed".into());
    }
    Ok(())
}

pub(crate) fn file_digest(p: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = fs::File::open(p)?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 32768];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
pub(crate) struct Scratch(pub PathBuf);
impl Scratch {
    pub(crate) fn new() -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = crate::data_dir::data_dir().join(format!(
            "ops-{}-{}",
            std::process::id(),
            crate::gate::unix_now()
        ));
        fs::create_dir_all(dir.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(clap::Args)]
pub struct Sudo {
    /// Registered host, or . for this machine
    #[arg(long)]
    host: String,
    /// Absolute path of a reviewed shell script already on the target
    #[arg(long)]
    script: String,
    /// Explicit local tmux pane (e.g. %6)
    #[arg(long)]
    pane: Option<String>,
    /// Verify the file without opening a pane or invoking sudo
    #[arg(long)]
    dry_run: bool,
}
fn right_pane(pane: Option<String>) -> Result<String, String> {
    if let Some(id) = pane {
        if id
            .strip_prefix('%')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return Ok(id);
        }
        return Err("expected --pane %NUMBER".into());
    }
    let session = crate::fleet_inbox::current_session()?;
    let (rows, _) = cmd::with_store("sudo", |s| s.squad_rows())?;
    crate::fleet_inbox::check_context(&session, &cmd::host_arg(".")?, &rows)
        .map_err(|_| "tmux and checkout disagree; choose --pane %NUMBER explicitly")?;
    std::env::var("TMUX_PANE").map_err(|_| "specify --pane %NUMBER".into())
}
impl Sudo {
    pub fn run(self) -> i32 {
        finish(self.start())
    }
    fn start(self) -> Result<(), String> {
        let host = cmd::host_arg(&self.host)?;
        let row = address(&host)?;
        let local = host == cmd::host_arg(".")?;
        if !self.script.starts_with('/') || self.script.chars().any(char::is_control) {
            return Err("specify an absolute target script path".into());
        }
        let file = quote(&self.script);
        let digest = execute(
            &command(
                &row,
                local,
                &format!(
                    r#"set -e
test -f {file} && test ! -L {file} || exit 1
/bin/sh -n {file}
if command -v sha256sum >/dev/null; then sha256sum < {file}; else shasum -a 256 < {file}; fi"#
                ),
            )?,
            None,
            20,
        )?;
        let sha = digest
            .split_whitespace()
            .next()
            .filter(|v| hex(v, 64))
            .ok_or("cannot fingerprint script")?;
        println!("host={host} script={} sha256={sha}", self.script);
        if self.dry_run {
            return Ok(());
        }
        let pane = right_pane(self.pane)?;
        let script = format!(
            r#"set -eu
umask 077
tmp=$(mktemp -d)
trap 'rm -f "$tmp/script"; rmdir "$tmp"' EXIT
cat < {file} > "$tmp/script"
if command -v sha256sum >/dev/null; then hash=$(sha256sum < "$tmp/script"); else hash=$(shasum -a 256 < "$tmp/script"); fi
test "${{hash%% *}}" = {sha} || exit 78
printf 'Host %s   Script %s\nSHA256 %s\n' "$(hostname)" {file} {sha}
sudo -k -- /bin/sh "$tmp/script""#
        );
        let mut argv = command(&row, local, &script)?;
        if !local {
            argv.insert(1, "-tt".into());
        }
        let scratch = Scratch::new()?;
        let receipt = scratch.0.join("result");
        let invocation = argv.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ");
        let wrapper=format!("{invocation}; rc=$?; echo \"sudo script exit=$rc\"; echo \"$rc\" > {}; sleep 3; exit \"$rc\"",quote(receipt.to_str().ok_or("invalid data path")?));
        let status = Command::new("tmux")
            .args(["split-window", "-h", "-t", &pane, "/bin/sh", "-c", &wrapper])
            .status()
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("cannot open right pane".into());
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(900) {
            if let Some(rc) = fs::read_to_string(&receipt)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
            {
                println!("host={host} exit={rc}");
                return if rc == 0 {
                    Ok(())
                } else {
                    Err(format!("sudo pane exited {rc}"))
                };
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err("no receipt in 15 minutes; check pane before retrying".into())
    }
}

#[derive(clap::Args)]
pub struct Rollout {
    /// One registered host, . for local, or explicitly --all
    #[arg(long, required_unless_present = "all", conflicts_with = "all")]
    host: Option<String>,
    #[arg(long)]
    all: bool,
    /// Full commit of origin/main. Required to install.
    #[arg(long, required_if_eq("apply", "true"))]
    sha: Option<String>,
    /// Show memory and paging from fleet snapshots (preview only, no SSH)
    #[arg(long, conflicts_with = "apply")]
    resources: bool,
    /// Execute the plan
    #[arg(long)]
    apply: bool,
    /// Send local main as a Git bundle instead of fetching on each host
    #[arg(long)]
    bundle: bool,
    /// Use this prebuilt executable for one compatible host
    #[arg(long, requires = "host", conflicts_with = "bundle")]
    binary: Option<PathBuf>,
    #[arg(long)]
    json: bool,
}

fn git(args: &[&str]) -> Result<String, String> {
    match run_bounded("git", args, Duration::from_secs(60)) {
        BoundedOutcome::Ran(s, out) if s.success() => Ok(out.trim().into()),
        _ => Err(format!("git {} failed", args[0])),
    }
}

const DEPLOY: &str = r#"
set -eu
umask 022
export GIT_TERMINAL_PROMPT=0
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:/opt/homebrew/bin:$PATH"
echo STEP preflight
cd "$HOME/a/claudecat"
dst="$HOME/.cargo/bin/claudecat"
test -f "$dst" && test ! -L "$dst" || exit 2
test "$(command -v claudecat)" = "$dst"
test "$(git branch --show-current)" = main
clean=$(git status --porcelain)
test -z "$clean"
lock=$(git rev-parse --git-path claudecat-rollout.lock)
mkdir "$lock"
tmp=
trap 'if test -n "$tmp"; then rm -f "$tmp"; fi; rm -f "$lock/main.bundle" "$lock/build.log"; rmdir "$lock"' EXIT
if test "$method" = bundle; then
    echo STEP bundle
    cat > "$lock/main.bundle"
    git bundle verify "$lock/main.bundle" >/dev/null
    git fetch -q "$lock/main.bundle" refs/heads/main
    test "$(git rev-parse FETCH_HEAD)" = "$sha"
elif test "$(git rev-parse HEAD)" != "$sha"; then
    echo STEP fetch
    git fetch -q origin main
    test "$(git rev-parse FETCH_HEAD)" = "$sha"
fi
echo STEP fast-forward
git merge --ff-only "$sha" >/dev/null
test "$(git rev-parse HEAD)" = "$sha"
clean=$(git status --porcelain)
test -z "$clean"
verify() { version=$("$1" --version) || return 1; case "$version" in "claudecat "*"($sha)") return 0;; *) return 1;; esac; }
if ! verify "$dst"; then
    tmp=$(mktemp "$dst.XXXXXXXX")
    if test "$method" = binary; then
        echo STEP transfer
        cat > "$tmp"
        if command -v sha256sum >/dev/null; then sum=$(sha256sum < "$tmp"); else sum=$(shasum -a 256 < "$tmp"); fi
        test "${sum%% *}" = "$digest"
        chmod 755 "$tmp"
    else
        echo STEP gated-build
        # The installed build may be from before --wait.
        wait=
        case $("$dst" gate run --help 2>/dev/null) in *--wait*) wait="--wait 10m";; esac
        "$dst" gate run --kind build $wait -- cargo build --release --locked -j 2 >"$lock/build.log" 2>&1 || {
            rc=$?
            tail -n 5 "$lock/build.log" | cut -c 1-300 | sed 's/^/SAID /'
            exit "$rc"
        }
        install -m755 target/release/claudecat "$tmp"
        cmp target/release/claudecat "$tmp"
    fi
    echo STEP verify
    verify "$tmp"
    test "$(git rev-parse HEAD)" = "$sha"
    clean=$(git status --porcelain)
    test -z "$clean"
    mv -f "$tmp" "$dst"
    tmp=
fi
echo STEP installed
verify "$dst"
echo STEP installed-push
"$dst" fleet push
echo "VERIFIED $sha"
"#;

/// The most one host may take, up to 10 minutes of it waiting for room to build.
const DEPLOY_SECS: u64 = 1800;

fn shown(result: &Result<String, String>) -> String {
    match result {
        Ok(status) => status.clone(),
        Err(e) => format!("failed: {e}"),
    }
}

impl Rollout {
    pub fn run(self) -> i32 {
        finish(self.start())
    }
    fn start(self) -> Result<(), String> {
        let sha = self
            .sha
            .clone()
            .map_or_else(|| git(&["rev-parse", "origin/main"]), Ok)?;
        if !hex(&sha, 40) {
            return Err("expected full commit SHA".into());
        }
        let me = cmd::host_arg(".")?;
        let target = self.host.as_deref().map(cmd::host_arg).transpose()?;
        let rows = cmd::with_store("rollout", |s| {
            if self.resources {
                s.list_hosts_read_only()
            } else {
                s.list_hosts()
            }
        })?
        .into_iter()
        .filter(|r| target.as_ref().is_none_or(|h| *h == r.host))
        .map(|r| {
            r.row()
                .ok_or_else(|| format!("invalid inventory entry {}", r.host))
        })
        .collect::<Result<Vec<_>, _>>()?;
        if rows.is_empty() {
            return Err("empty inventory".into());
        }
        let method = if self.binary.is_some() {
            "binary"
        } else if self.bundle {
            "bundle"
        } else {
            "native"
        };
        let mut source = self.binary.clone();
        let mut digest = String::new();
        let mut scratch = None;
        if self.apply {
            if git(&["rev-parse", "origin/main"])? != sha
                || git(&["rev-parse", "HEAD"])? != sha
                || !git(&["status", "--porcelain"])?.is_empty()
            {
                return Err("expected clean HEAD at requested origin/main".into());
            }
            if self.bundle {
                let tmp = Scratch::new()?;
                let p = tmp.0.join("main.bundle");
                if git(&["rev-parse", "refs/heads/main"])? != sha {
                    return Err("local main differs".into());
                }
                git(&[
                    "bundle",
                    "create",
                    p.to_str().ok_or("invalid bundle path")?,
                    "refs/heads/main",
                ])?;
                source = Some(p);
                scratch = Some(tmp);
            } else if let Some(p) = &source {
                digest = file_digest(p).map_err(|e| e.to_string())?;
            }
        }
        let resources = self.resources.then(|| {
            crate::fleet_resources::reports().unwrap_or_else(|_| {
                eprintln!("rollout: resource snapshots unavailable");
                Default::default()
            })
        });
        let deploy = |row: &HostRow| -> Result<String, String> {
            if !self.apply {
                return Ok("preview".into());
            }
            let script = format!("sha={sha}\nmethod={method}\ndigest={digest}\n{DEPLOY}");
            let out = execute(
                &command(row, row.host == me, &script)?,
                source.as_deref(),
                DEPLOY_SECS,
            )?;
            if !out.lines().any(|l| l == format!("VERIFIED {sha}")) {
                return Err("no receipt".into());
            }
            let summaries = cmd::summaries(cmd::report_stale_limit_secs)?;
            if !summaries
                .iter()
                .any(|s| s.host == row.host && s.build.as_deref() == Some(&sha))
            {
                return Err("installed, snapshot not verified".into());
            }
            Ok("verified".into())
        };
        if self.apply && !self.json {
            eprintln!(
                "rollout: {} at once, each is told when it is done",
                rows.len()
            );
        }
        // Every host builds for itself, so they go side by side. Each is told as it ends, the
        // JSON and the findings are in the order of the inventory.
        let results: Vec<Result<String, String>> = std::thread::scope(|scope| {
            let running: Vec<_> = rows
                .iter()
                .map(|row| {
                    let (deploy, sha) = (&deploy, &sha);
                    scope.spawn(move || {
                        let result = deploy(row);
                        if self.apply && !self.json {
                            println!("{} {method} {sha} {}", row.host, shown(&result));
                        }
                        result
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|t| {
                    t.join()
                        .unwrap_or_else(|_| Err("stopped unexpectedly".into()))
                })
                .collect()
        });
        let mut reports = Vec::new();
        let mut findings = crate::fleet_ilogpipe::Findings::default();
        let mut failed = false;
        for (row, result) in rows.iter().zip(results) {
            if self.apply {
                findings.rollout(&row.host, result.as_ref().err().map(String::as_str));
            }
            failed |= result.is_err();
            let status = shown(&result);
            if !self.apply && !self.json {
                println!("{} {method} {sha} {status}", row.host);
            }
            let mut report = json!({"host":row.host,"method":method,"sha":sha,"status":status});
            if let Some(all) = &resources {
                let missing = crate::fleet_resources::Report::unknown();
                let resource = all.get(&row.host).unwrap_or(&missing);
                if !self.json {
                    println!("  {}", resource.text());
                }
                report["resources"] = json!(resource);
            }
            reports.push(report);
        }
        drop(scratch);
        if self.apply {
            findings.automatic("rollout");
        }
        if self.json {
            println!("{}", json!(reports));
        }
        if failed {
            return Err("one or more rollout targets failed".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn repo(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap().trim().into()
    }
    #[test]
    fn deploy_checks_exact_artifact_and_skips_matching_build() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("a/claudecat");
        let dst = home.path().join(".cargo/bin/claudecat");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::create_dir_all(&dir).unwrap();
        repo(&dir, &["init", "-q", "-b", "main"]);
        repo(
            &dir,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "initial",
                "--allow-empty",
            ],
        );
        let sha = repo(&dir, &["rev-parse", "HEAD"]);
        let bin = home.path().join("release");
        fs::write(&dst, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&bin,format!("#!/bin/sh\ncase \"$*\" in --version) echo 'claudecat 2.1.0 ({sha})';; 'fleet push') exit 0;; *) exit 99;; esac\n")).unwrap();
        let run = |method: &str, digest: &str| {
            Command::new("/bin/sh")
                .env("HOME", home.path())
                .env("method", method)
                .env("digest", digest)
                .env("sha", &sha)
                .args(["-c", DEPLOY])
                .stdin(fs::File::open(&bin).unwrap())
                .output()
                .unwrap()
        };
        assert!(!run("binary", "invalid").status.success());
        assert!(fs::read_to_string(&dst).unwrap().contains("old"));
        let digest = file_digest(&bin).unwrap();
        fs::write(dir.join("dirty"), "dirty").unwrap();
        assert!(!run("binary", &digest).status.success());
        fs::remove_file(dir.join("dirty")).unwrap();
        let o = run("binary", &digest);
        assert!(o.status.success(), "{o:?}");
        assert_eq!(fs::read(&dst).unwrap(), fs::read(&bin).unwrap());
        let o = run("native", "");
        assert!(o.status.success(), "{o:?}");
        assert!(!String::from_utf8_lossy(&o.stdout).contains("gated-build"));
        assert!(!dir.join(".git/claudecat-rollout.lock").exists());
    }
    #[test]
    fn bundle_fast_forwards_and_installs_only_after_gate_success() {
        let home = tempfile::tempdir().unwrap();
        let src = home.path().join("source");
        let dir = home.path().join("a/claudecat");
        let dst = home.path().join(".cargo/bin/claudecat");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::create_dir_all(&src).unwrap();
        repo(&src, &["init", "-q", "-b", "main"]);
        let commit = || {
            repo(
                &src,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "test",
                    "--allow-empty",
                ],
            )
        };
        commit();
        repo(&src, &["clone", "-q", ".", dir.to_str().unwrap()]);
        commit();
        let sha = repo(&src, &["rev-parse", "HEAD"]);
        let bundle = home.path().join("update.bundle");
        repo(
            &src,
            &[
                "bundle",
                "create",
                bundle.to_str().unwrap(),
                "refs/heads/main",
            ],
        );
        fs::write(
            &dst,
            r#"#!/bin/sh
case "$*" in
 --version) echo old;;
 'gate run --help') cat "$HOME/help";;
 "gate run --kind build$(cat "$HOME/given") -- cargo build --release --locked -j 2")
    test -e "$HOME/allow" || { printf 'one\ntwo\nthree\nfour\nfive\ngate denied (load)\n' >&2; exit 75; }
    mkdir -p target/release
    cp "$HOME/new" target/release/claudecat;;
 *) exit 99;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            home.path().join("new"),
            format!("#!/bin/sh\necho 'claudecat 2.1.0 ({sha})'\n"),
        )
        .unwrap();
        let run = || {
            Command::new("/bin/sh")
                .env("HOME", home.path())
                .env("method", "bundle")
                .env("sha", &sha)
                .args(["-c", DEPLOY])
                .stdin(fs::File::open(&bundle).unwrap())
                .output()
                .unwrap()
        };
        // an installed build that does not know --wait yet is asked without it
        fs::write(home.path().join("help"), "--kind").unwrap();
        fs::write(home.path().join("given"), "").unwrap();
        assert_eq!(run().status.code(), Some(75));
        fs::write(home.path().join("help"), "--kind --wait").unwrap();
        assert_eq!(run().status.code(), Some(99));
        fs::write(home.path().join("given"), " --wait 10m").unwrap();
        let first = run();
        assert_eq!(first.status.code(), Some(75), "{first:?}");
        let said = String::from_utf8_lossy(&first.stdout);
        assert!(
            said.ends_with("SAID two\nSAID three\nSAID four\nSAID five\nSAID gate denied (load)\n"),
            "{said}"
        );
        assert_eq!(repo(&dir, &["rev-parse", "HEAD"]), sha);
        assert!(fs::read_to_string(&dst).unwrap().contains("echo old"));
        fs::write(home.path().join("allow"), "").unwrap();
        fs::write(dir.join(".git/info/exclude"), "target/\n").unwrap();
        let second = run();
        assert!(second.status.success(), "{second:?}");
        assert_eq!(
            fs::read(&dst).unwrap(),
            fs::read(home.path().join("new")).unwrap()
        );
    }

    #[test]
    fn a_failure_names_its_step_first_and_then_what_was_said() {
        let of = |script: &str| {
            execute(&["/bin/sh".into(), "-c".into(), script.into()], None, 3).unwrap_err()
        };
        assert_eq!(
            of("echo STEP a; echo STEP b; echo other; echo SAID x; echo SAID y; exit 9"),
            "b (exit status: 9): x | y"
        );
        assert_eq!(of("exit 255"), "connect (exit status: 255)");
    }

    #[test]
    fn quote_roundtrips_and_does_not_expand() {
        let s = "a'b $(false); \"c\"";
        let out = execute(
            &[
                "/bin/sh".into(),
                "-c".into(),
                format!("printf %s {}", quote(s)),
            ],
            None,
            3,
        )
        .unwrap();
        assert_eq!(out, s);
        assert!(right_pane(Some("%12".into())).is_ok());
        assert!(right_pane(Some("%1;".into())).is_err());
    }
}
