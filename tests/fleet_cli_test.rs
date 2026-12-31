//! `claudecat fleet ...` end to end against a local stub of Turso's HTTP pipeline endpoint.
// The tests of `fleet ensure` at work are compiled on Linux only (`#[cfg(target_os = "linux")]`):
// it does nothing on a Mac by design (#5983), and reads /proc, which a Mac has not. On another
// system part of what they use is never called.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use claudecat::fleet::assemble;
use claudecat::fleet_store::NO_CONFIG;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

struct Stub {
    url: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>, // (authorization header, body)
    /// The server behind it, stopped with the stub; `None` for a URL nothing of ours serves.
    _server: Option<StubServer>,
}

/// Ends a stub's server when the stub goes: its thread waits on `accept` for good otherwise,
/// and every test's listener stayed open until the binary ended -- past 256 of them a Mac
/// failed tests with "Too many open files" (2026-12-20/21; red's 1024 once too).
struct StubServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // the thread is in `accept`: one connection wakes it to see `stop`
        let _ = TcpStream::connect_timeout(&self.addr, std::time::Duration::from_secs(1));
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The status document of a build older than `capacity` and `holders`: its slot pools, and the
/// limits such a build reported.
fn status(mem: u64, load: f64, used: usize) -> Value {
    let slots: Vec<Value> = (0..3)
        .map(|i| json!({"index": i, "holder": null, "occupied": i < used}))
        .collect();
    json!({"load_1m": load, "mem_available_mb": mem, "swap_used_mb": 0, "slots": slots,
           "other_slots": [], "compiling": [],
           "limits": {"slots": 3, "other_slots": 0, "cpus": 6, "mem_total_mb": 8000, "max_load": 6.0}})
}

/// The status document of a machine that reports `capacity` and no slots (every build with the
/// load-only gate): 6 CPUs, 8000 MB, `max_load`, nothing reserved, and `blocked` as given.
fn new_status(host_load: f64, mem: u64, max_load: f64, blocked: &[&str]) -> Value {
    json!({
        "load_1m": host_load, "mem_available_mb": mem, "swap_used_mb": 0, "mem_pressure_some_avg10": 0.1,
        "holders": [], "compiling": [],
        "limits": {"cpus": 6, "mem_total_mb": 8000, "max_load": max_load, "max_load_basis": "cpus 6x1"},
        "capacity": {
            "cpus": 6, "mem_total_mb": 8000, "max_load": max_load, "load_1m": host_load,
            "reserved_load": 0.0, "load_headroom": max_load - host_load, "mem_available_mb": mem,
            "reserved_mb": 0, "mem_headroom_mb": mem, "mem_pressure": 0.1,
            "blocked": blocked, "warming": 0,
        }
    })
}

/// The same with `reserved_mb` held for `warming` runs still warming up, as the machine reports it
/// while they are.
fn reserved(mut status: Value, reserved_mb: u64, warming: usize) -> Value {
    let mem = status["capacity"]["mem_available_mb"].as_u64().unwrap();
    status["capacity"]["reserved_mb"] = reserved_mb.into();
    status["capacity"]["mem_headroom_mb"] = mem.saturating_sub(reserved_mb).into();
    status["capacity"]["warming"] = warming.into();
    status
}

fn db_row(host: &str, age: u64, st: Result<Value, String>) -> Vec<Value> {
    let snap = assemble(host, "linux", now() - age, st, Some(vec![]));
    vec![
        json!({"type":"text","value":host}),
        json!({"type":"text","value":snap.collected_at}),
        json!({"type":"text","value":serde_json::to_string(&snap).unwrap()}),
    ]
}

/// A fleet row as a machine that told its tools pushed it.
fn db_row_tools(
    host: &str,
    age: u64,
    st: Result<Value, String>,
    tools: Option<claudecat::fleet_tools::Tools>,
) -> Vec<Value> {
    let mut snap = assemble(host, "linux", now() - age, st, Some(vec![]));
    snap.tools = tools;
    vec![
        json!({"type":"text","value":host}),
        json!({"type":"text","value":snap.collected_at}),
        json!({"type":"text","value":serde_json::to_string(&snap).unwrap()}),
    ]
}

fn tool_info(
    version: Option<&str>,
    logged_in: Option<bool>,
    login_expires_at: Option<&str>,
) -> claudecat::fleet_tools::ToolInfo {
    claudecat::fleet_tools::ToolInfo {
        version: version.map(str::to_owned),
        path: None,
        logged_in,
        login_expires_at: login_expires_at.map(str::to_owned),
        login_probe: None,
    }
}

/// Serve the pipeline endpoint on 127.0.0.1, answering each request body with `reply` (as the
/// status line `status_code`); every (authorization header, body) is recorded.
fn serve(status_code: u16, reply: impl Fn(&Value) -> Value + Send + 'static) -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    // a 3xx answer carries a `Location` back at this stub, so a client that follows it
    // is seen asking twice (and again, until it gives up)
    let target = url.clone();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head_end, len) = loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    break (i + 4, len);
                }
                if n == 0 {
                    return;
                }
            };
            while buf.len() < head_end + len {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let auth = head
                .lines()
                .find_map(|l| {
                    l.strip_prefix("authorization: ")
                        .or_else(|| l.strip_prefix("Authorization: "))
                })
                .unwrap_or("")
                .to_owned();
            let body: Value =
                serde_json::from_slice(&buf[head_end..head_end + len]).unwrap_or(Value::Null);
            seen.lock().unwrap().push((auth, body.clone()));
            let reply = reply(&body).to_string();
            let location = if (300..400).contains(&status_code) {
                format!("Location: {target}/v2/pipeline\r\n")
            } else {
                String::new()
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status_code} X\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    Stub {
        url,
        requests,
        _server: Some(StubServer { addr, stop }),
    }
}

/// The fleet table's SELECT gets `rows`, every other statement an empty table (no host is
/// recorded), unless `status_code` says to fail every call. One result per statement of the
/// pipeline, as Turso answers, so a call with more statements than the old two is answered
/// whole.
fn stub(rows: Vec<Vec<Value>>, status_code: u16) -> Stub {
    serve(status_code, move |body| {
        let mut results: Vec<Value> = body["requests"]
            .as_array()
            .map(|requests| {
                requests
                    .iter()
                    .filter(|r| r["type"] == "execute")
                    .map(|r| {
                        let yes = r["stmt"]["sql"].as_str() == Some(claudecat::fleet_store::SELECT_SQL);
                        json!({"type":"ok","response":{"type":"execute","result":
                            {"cols":[],"rows": if yes { rows.clone() } else { Vec::<Vec<Value>>::new() }}} })
                    })
                    .collect()
            })
            .unwrap_or_default();
        results.push(json!({"type":"ok","response":{"type":"close"}}));
        json!({"results": results})
    })
}

/// A stub with a memory: every statement of a pipeline runs on one in-memory SQLite, and the
/// reply is shaped as Turso shapes it. The SQL the binary sends is really executed, and nothing
/// is asserted by comparing a constant with itself.
struct Sqlited {
    stub: Stub,
    conn: Arc<Mutex<rusqlite::Connection>>,
    /// Every statement the database ran, in order: a batch's steps only when their condition
    /// held, so a test can tell a migration that ran from one that was skipped.
    ran: Arc<Mutex<Vec<String>>>,
}

fn sqlited() -> Sqlited {
    store_with(|_, _| {})
}

/// `sqlited()`, with `hook` run on the same database after each pipeline was served, told the
/// body it was asked: what another machine wrote between two calls of this one.
fn store_with(hook: impl Fn(&rusqlite::Connection, &Value) + Send + 'static) -> Sqlited {
    store_full(hook, |_, _| None)
}

/// `sqlited()` where `fault` may answer a statement in the database's place: given the
/// database and the SQL, `Some(message)` is the error Turso sends for it (after whatever
/// `fault` itself did to the database), `None` runs the statement as usual. What Turso refuses
/// for reasons of its own, or what another machine did a moment before.
fn faulty(
    fault: impl Fn(&rusqlite::Connection, &str) -> Option<String> + Send + 'static,
) -> Sqlited {
    store_full(|_, _| {}, fault)
}

fn store_full(
    hook: impl Fn(&rusqlite::Connection, &Value) + Send + 'static,
    fault: impl Fn(&rusqlite::Connection, &str) -> Option<String> + Send + 'static,
) -> Sqlited {
    let conn = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
    let ran = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&conn);
    let log = Arc::clone(&ran);
    let stub = serve(200, move |body| {
        let db = seen.lock().unwrap();
        let run_one = |stmt: &Value| {
            let sql = stmt["sql"].as_str().unwrap_or_default();
            if let Some(message) = fault(&db, sql) {
                return Err(message);
            }
            log.lock().unwrap().push(sql.to_owned());
            sql_result(&db, sql, stmt["args"].as_array())
        };
        let results: Vec<Value> = body["requests"]
            .as_array()
            .map(|requests| {
                requests
                    .iter()
                    .map(|r| match r["type"].as_str() {
                        // what this database refuses is answered as Turso answers it: an
                        // error of its own, in the place of the statement's result
                        Some("execute") => match run_one(&r["stmt"]) {
                            Ok(result) => json!({"type":"ok","response":{"type":"execute",
                                "result": result}}),
                            Err(message) => json!({"type":"error","error": {"message": message}}),
                        },
                        // Hrana's batch: each step runs when its condition holds on the steps
                        // before it; a step that fails is an error of that step, not of the batch
                        Some("batch") => {
                            let mut outcome: Vec<Option<bool>> = Vec::new();
                            let mut step_results = Vec::new();
                            let mut step_errors = Vec::new();
                            for step in r["batch"]["steps"].as_array().unwrap() {
                                let go = step
                                    .get("condition")
                                    .is_none_or(|c| condition_holds(c, &outcome));
                                if !go {
                                    outcome.push(None);
                                    step_results.push(Value::Null);
                                    step_errors.push(Value::Null);
                                    continue;
                                }
                                match run_one(&step["stmt"]) {
                                    Ok(result) => {
                                        outcome.push(Some(true));
                                        step_results.push(result);
                                        step_errors.push(Value::Null);
                                    }
                                    Err(message) => {
                                        outcome.push(Some(false));
                                        step_results.push(Value::Null);
                                        step_errors.push(json!({"message": message}));
                                    }
                                }
                            }
                            json!({"type":"ok","response":{"type":"batch","result":{
                                "step_results": step_results, "step_errors": step_errors}}})
                        }
                        _ => json!({"type":"ok","response":{"type":"close"}}),
                    })
                    .collect()
            })
            .unwrap_or_default();
        hook(&db, body);
        json!({"results": results})
    });
    Sqlited { stub, conn, ran }
}

/// A Hrana batch condition, on what the steps before it came to (`Some(true)` ran and succeeded,
/// `Some(false)` failed, `None` was skipped).
fn condition_holds(c: &Value, outcome: &[Option<bool>]) -> bool {
    let step = |c: &Value| outcome[c["step"].as_u64().unwrap() as usize];
    match c["type"].as_str().unwrap() {
        "ok" => step(c) == Some(true),
        "error" => step(c) == Some(false),
        "not" => !condition_holds(&c["cond"], outcome),
        "and" => c["conds"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| condition_holds(c, outcome)),
        "or" => c["conds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| condition_holds(c, outcome)),
        other => panic!("a batch condition the stub does not know: {other}"),
    }
}

/// One statement on SQLite, answered as Turso answers: the rows of a SELECT, else how many rows
/// changed. Integers travel as decimal strings, as in a Turso reply. `Err` is what the database
/// refuses (a trigger's `RAISE(ABORT, ...)`), by its message.
fn sql_result(
    db: &rusqlite::Connection,
    sql: &str,
    args: Option<&Vec<Value>>,
) -> Result<Value, String> {
    use rusqlite::types::{Value as Sql, ValueRef};
    let sql_value = |v: &Value| match v["type"].as_str() {
        Some("null") => Sql::Null,
        Some("integer") => Sql::Integer(
            v["value"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
        ),
        _ => Sql::Text(v["value"].as_str().unwrap_or("").to_owned()),
    };
    let values: Vec<Sql> = args
        .map(|a| a.iter().map(sql_value).collect())
        .unwrap_or_default();
    // a statement that cannot be prepared (a column that is not there) is the database's
    // refusal, as Turso answers it
    let mut stmt = db.prepare(sql).map_err(|e| e.to_string())?;
    if sql.starts_with("SELECT") {
        let columns = stmt.column_count();
        let mut rows = stmt.query(rusqlite::params_from_iter(values)).unwrap();
        let mut out = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            let mut cells = Vec::new();
            for i in 0..columns {
                cells.push(match row.get_ref(i).unwrap() {
                    ValueRef::Null => json!({"type":"null"}),
                    ValueRef::Integer(n) => json!({"type":"integer","value": n.to_string()}),
                    ValueRef::Text(s) => json!({"type":"text","value": String::from_utf8_lossy(s)}),
                    other => json!({"type":"blob","value": format!("{other:?}")}),
                });
            }
            out.push(Value::Array(cells));
        }
        Ok(json!({"cols": [], "rows": out}))
    } else {
        stmt.execute(rusqlite::params_from_iter(values))
            .map(|n| json!({"cols": [], "rows": [], "affected_row_count": n}))
            .map_err(|e| e.to_string())
    }
}

/// Run SQL straight on a stub's database: rows put there as they are, rules or no rules.
fn exec(db: &Sqlited, sql: &str) {
    db.conn.lock().unwrap().execute_batch(sql).unwrap();
}

/// A table line with its column padding reduced to one space, so cells compare as words.
fn squeeze(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The statements of the `call`-th request a stub served.
fn statements(s: &Stub, call: usize) -> Vec<Value> {
    s.requests.lock().unwrap()[call].1["requests"]
        .as_array()
        .unwrap()
        .clone()
}

fn this_host() -> String {
    claudecat::host::resolve_host().unwrap()
}

/// Run `claudecat <args>` against `stub`, with a home of its own: the binary looks for its
/// allowlist there, so no file of the user running the tests is read.
fn run(stub: &Stub, args: &[&str]) -> Output {
    run_home(tempfile::tempdir().unwrap().path(), stub, args)
}

/// A fake `cort` in `home` answering `cort afk status --format json` with `body`: the supervisor
/// state a run is tested under, written per run so no test reads the machine's real cort
/// (which may not know `afk` at all). The program a test wants is named by `CORT_BIN`
/// (see `fake_cort` below for a run that says otherwise).
fn write_fake_cort(home: &std::path::Path, body: &str) -> std::path::PathBuf {
    let program = home.join("fake-cort");
    // only the one command claudecat is to run: any other arguments are an error, as the real
    // cort's are, so a run that asks cort the wrong way is never answered (`--json` once was)
    let script = format!(
        "#!/bin/sh\n[ \"$*\" = 'afk status --format json' ] || {{ echo \"unexpected: $*\" >&2; exit 2; }}\nprintf '%s' '{body}'\n"
    );
    // Called before every run, while a process of the run before may still be starting the file:
    // it is left alone when it says the same already, and replaced whole when it does not. The
    // shell writes it, so that this process never holds it open for writing: a parallel test's
    // fork would keep it so, and starting it would be `Text file busy`.
    if std::fs::read(&program).is_ok_and(|old| old == script.as_bytes()) {
        return program;
    }
    let _ = std::fs::create_dir_all(home);
    let wrote = Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '%s' "$2" > "$1.$$" && chmod 755 "$1.$$" && mv -f "$1.$$" "$1""#,
            "sh",
        ])
        .arg(&program)
        .arg(&script)
        .status()
        .unwrap();
    assert!(wrote.success(), "{} was not written", program.display());
    program
}

/// The fake cort that says the supervisor is present: the state the older tests were written
/// under, where claudecat read no state at all.
fn present_cort(home: &std::path::Path) -> std::path::PathBuf {
    write_fake_cort(home, r#"{"afk":false}"#)
}

/// Every run of a test writes its fake cort anew, while a process the run before left behind may
/// be starting it: the writer must not get `Text file busy`, nor the reader half a script.
#[test]
fn a_fake_cort_can_be_written_while_it_is_started() {
    let t = tempfile::tempdir().unwrap();
    let program = present_cort(t.path());
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let runners: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        let o = Command::new("/bin/sh")
                            .args(["-c", "exec \"$0\" afk status --format json"])
                            .arg(&program)
                            .output()
                            .unwrap();
                        let said = text(&o.stdout);
                        assert!(
                            said == r#"{"afk":false}"# || said == r#"{"afk":true}"#,
                            "{said:?} {}",
                            text(&o.stderr)
                        );
                    }
                })
            })
            .collect();
        let wrote = std::panic::catch_unwind(|| {
            for turn in 0..600 {
                present_cort(t.path());
                if turn % 20 == 0 {
                    write_fake_cort(t.path(), r#"{"afk":true}"#);
                }
            }
        });
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        for runner in runners {
            runner.join().expect("the fake cort answered every time");
        }
        assert!(wrote.is_ok(), "the fake cort could not be written");
    });
}

/// The one way this file starts the claudecat binary: the background fleet push is off (a test
/// run must never push this host's row to the shared database or leave a detached `fleet push`
/// behind; the tests of that push itself turn it on again, in `autopush_command` only), and
/// `CORT_BIN` is set by default to a fake
/// cort in `home` that says the supervisor is present, so no run reads the cort of the machine
/// running the tests (which may not know `afk`, or may say the supervisor is away and change
/// wake text, table headers and install refusals). A run that is tested under another state
/// overrides `CORT_BIN` afterwards (see `run_vars` and `cort_answering`). `home` must outlive
/// the run: the fake is a file in it.
// The scan test `every_binary_launch_goes_through_claudecat_command` fails any naming of the
// binary outside the helpers it lists.
fn claudecat_command(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_claudecat"));
    cmd.env("CORT_BIN", present_cort(home));
    cmd.env("CLAUDECAT_FLEET_AUTOPUSH", "0");
    // the developer's own wrangler login is never where a test looks
    cmd.env_remove("XDG_CONFIG_HOME");
    cmd
}

fn run_home(home: &std::path::Path, stub: &Stub, args: &[&str]) -> Output {
    claudecat_command(home)
        .args(args)
        .env("CLAUDECAT_FLEET_URL", &stub.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", home.join("data"))
        .env("CLAUDECAT_GATE_DIR", home.join("gate"))
        .env("HOME", home)
        .output()
        .unwrap()
}

/// `run` with more of the environment set (or unset, by a value of `None`).
fn run_vars(stub: &Stub, vars: &[(&str, Option<&str>)], args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = claudecat_command(home.path());
    cmd.args(args)
        .env("CLAUDECAT_FLEET_URL", &stub.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", home.path().join("data"))
        .env("CLAUDECAT_GATE_DIR", home.path().join("gate"))
        .env("HOME", home.path());
    for (key, value) in vars {
        match value {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    cmd.output().unwrap()
}

/// A home whose allowlist file holds `text`, with mode `mode`.
fn home_with_allow(text: &str, mode: u32) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".config/claudecat");
    std::fs::create_dir_all(&dir).unwrap();
    // this machine's, and not writable by anyone else, whatever the umask of the test run
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.join("fleet-allow.toml");
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    home
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn no_config_prints_the_one_step_fix_and_exits_1() {
    let t = tempfile::tempdir().unwrap();
    let o = claudecat_command(t.path())
        .args(["fleet"])
        .env_remove("CLAUDECAT_FLEET_URL")
        .env_remove("CLAUDECAT_FLEET_TOKEN")
        .env("CORT_MEMORY_DIR", t.path())
        .env("HOME", t.path())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet: no Turso config; run `cort memory configure --url URL --token-stdin` or set CLAUDECAT_FLEET_URL and CLAUDECAT_FLEET_TOKEN"
    );
}

#[test]
fn push_upserts_this_host_with_a_bearer_token_and_prints_no_secret() {
    let s = stub(vec![], 200);
    // behind the tests' seams no Windows reading is taken, so the push under test is
    // the snapshot write alone, on a WSL test host as anywhere else
    let o = run_vars(
        &s,
        &[("CLAUDECAT_TEST_SEAMS", Some("1"))],
        &["fleet", "push"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let reqs = s.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "Bearer TOPSECRET-TOKEN");
    let upsert = &reqs[0].1["requests"][1]["stmt"];
    assert!(upsert["sql"]
        .as_str()
        .unwrap()
        .starts_with("INSERT INTO claudecat_fleet"));
    let payload: Value =
        serde_json::from_str(upsert["args"][2]["value"].as_str().unwrap()).unwrap();
    assert_eq!(payload["host"], upsert["args"][0]["value"]);
    assert_eq!(payload["claudecat_version"], env!("CARGO_PKG_VERSION"));
    // and the commit it was built from, so the fleet table can tell which build each machine runs
    assert_eq!(payload["build"], claudecat::BUILD_COMMIT);
    // A machine with a process tree to read tells its Claude sessions, and does not say it cannot.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert!(payload.get("sessions_unsupported").is_none(), "{payload}");
    assert!(!text(&o.stdout).contains("TOPSECRET"));
    assert!(!text(&o.stderr).contains("TOPSECRET"));
}

#[test]
fn the_gate_background_push_never_reads_the_windows_sleep_timeouts_but_a_plain_one_may() {
    // `fleet ensure`'s closing push and an explicit `fleet push` (the patrol asking a
    // host it did not reach to report, or a person asking) retake the sleep reading
    // when due; the gate's automatic push, which spawns exactly this command
    // (`maybe_push_background`, marked in its environment), never starts PowerShell
    // for one: no sleep write in the requests, and no hourly stamp left behind.
    let home = tempfile::tempdir().unwrap();
    let s = stub(vec![], 200);
    let o = claudecat_command(home.path())
        .args(["fleet", "push"])
        .env("CLAUDECAT_FLEET_URL", &s.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", home.path().join("data"))
        .env("CLAUDECAT_GATE_DIR", home.path().join("gate"))
        .env("HOME", home.path())
        .env("CLAUDECAT_PUSH_IS_AUTOMATIC", "1")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        s.requests.lock().unwrap().len(),
        1,
        "only the snapshot push, no sleep-reading write"
    );
    assert!(
        !home.path().join("data/fleet-sleep-read").exists(),
        "a background push leaves no sleep-refresh stamp"
    );
    // the unmarked plain push pushes the snapshot the same way (whether it also
    // retakes the reading depends on this host being a WSL with a PowerShell to ask,
    // so only the snapshot write, which every host makes, is counted here; the
    // decision itself is tested in `fleet_cmd`)
    let s = stub(vec![], 200);
    let o = run_home(tempfile::tempdir().unwrap().path(), &s, &["fleet", "push"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let reqs = s.requests.lock().unwrap();
    assert!(!reqs.is_empty(), "the snapshot push happened");
    assert!(reqs[0].1["requests"][1]["stmt"]["sql"]
        .as_str()
        .unwrap()
        .starts_with("INSERT INTO claudecat_fleet"));
}

#[test]
fn push_failure_is_one_error_line_and_nonzero() {
    let s = stub(vec![], 500);
    let o = run(&s, &["fleet", "push"]);
    assert_eq!(o.status.code(), Some(1));
    let err = text(&o.stderr);
    assert_eq!(err.trim().lines().count(), 1, "{err}");
    assert!(err.starts_with("fleet push: "), "{err}");
    assert!(!err.contains("TOPSECRET"));
}

/// The real `collect` runs in the two tests below (`run` sets no `CLAUDECAT_PROC_ROOT` and
/// the temporary HOME tells the desired report nothing), so their timing could depend on
/// this host's speed — except that collecting now caps every subprocess at `min(its own
/// bound, what is left)`: a slow host's probes are killed at the allowance and told as
/// unknown, the request phase still gets the rest of the deadline and names itself, and
/// these bounds keep seconds of slack over the 2 s deadline for startup and scheduling.
#[test]
fn push_to_a_listener_that_never_answers_ends_at_its_deadline_saying_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            // Accept and never answer: the push's request hangs until its deadline.
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    });
    let dead = Stub {
        url,
        requests: Default::default(),
        _server: None,
    };
    let began = std::time::Instant::now();
    let o = run(&dead, &["fleet", "push", "--timeout-secs", "2"]);
    let elapsed = began.elapsed();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert!(
        elapsed < std::time::Duration::from_secs(6),
        "2 s deadline plus a small margin: {elapsed:?}"
    );
    let err = text(&o.stderr);
    assert_eq!(err.trim().lines().count(), 1, "{err}");
    assert!(err.contains("request"), "{err}");
}

#[test]
fn push_to_an_unreachable_host_ends_at_its_deadline_saying_request() {
    // Nothing listens on port 9: refused at once on some hosts, a dropped SYN on others
    // (red waited out the OS connect timeout, ~30 s). Either way the 2 s deadline ends it.
    let dead = Stub {
        url: "http://127.0.0.1:9".into(),
        requests: Default::default(),
        _server: None,
    };
    let began = std::time::Instant::now();
    let o = run(&dead, &["fleet", "push", "--timeout-secs", "2"]);
    let elapsed = began.elapsed();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert!(
        elapsed < std::time::Duration::from_secs(6),
        "2 s deadline plus a small margin: {elapsed:?}"
    );
    let err = text(&o.stderr);
    assert_eq!(err.trim().lines().count(), 1, "{err}");
    assert!(err.contains("request"), "{err}");
}

/// Kills a hung fake program by the pid it wrote to its file, on every exit path, panic
/// included. The fake `exec`s its sleep, so that pid is the sleeper itself.
#[cfg(target_os = "linux")]
struct HungPidGuard(std::path::PathBuf);

#[cfg(target_os = "linux")]
impl Drop for HungPidGuard {
    fn drop(&mut self) {
        if let Ok(pid) = read_pid(&self.0) {
            let _ = Command::new("kill")
                .args(["-9", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[cfg(target_os = "linux")]
fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "linux")]
fn read_pid(pid_file: &std::path::Path) -> Result<u32, String> {
    std::fs::read_to_string(pid_file)
        .map_err(|e| e.to_string())?
        .trim()
        .parse()
        .map_err(|_| "pid file holds no pid".to_owned())
}

/// A fake program on a test's PATH: writes its pid to `pid_file`, then sleeps for 30 s.
/// `exec` keeps the one pid throughout, so the pid in the file is the process to watch.
#[cfg(target_os = "linux")]
fn write_hung_program(dir: &std::path::Path, name: &str, pid_file: &std::path::Path) {
    // Written by a child process, never by this one: see `write_program` below
    // (`Text file busy` when a parallel test forks a writer).
    let program = dir.join(name);
    write_program(
        &program,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            pid_file.display()
        ),
    );
}

#[cfg(target_os = "linux")]
fn hung_pid(pid_file: &std::path::Path) -> u32 {
    for _ in 0..40 {
        if let Ok(pid) = read_pid(pid_file) {
            return pid;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!(
        "the hung fake never wrote {}: it was never started",
        pid_file.display()
    );
}

#[cfg(target_os = "linux")]
fn assert_pid_gone(pid: u32) {
    for _ in 0..40 {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the hung fake ({pid}) is still running");
}

/// `run_live` with more of the environment set: a test's fake programs on PATH and a HOME
/// with nothing in it, so the desired report tells nothing and asks no tmux.
#[cfg(target_os = "linux")]
fn run_live_env(s: &Stub, data: &std::path::Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
    let mut cmd = claudecat_command(data);
    cmd.args(args)
        .env("CLAUDECAT_FLEET_URL", &s.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", data)
        .env("CLAUDECAT_GATE_DIR", data.join("gate"))
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .env_remove("CLAUDECAT_PROC_ROOT");
    for (key, value) in vars {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

#[cfg(target_os = "linux")]
fn fake_path(data: &std::path::Path) -> (std::path::PathBuf, String, String) {
    let fakebin = data.join("fakebin");
    std::fs::create_dir_all(&fakebin).unwrap();
    let home = data.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let path = format!(
        "{}:{}",
        fakebin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (fakebin, home.to_string_lossy().into_owned(), path)
}

/// A tool probe that hangs inside a push: the push ends at its deadline allowance with the
/// probe killed and reaped (not abandoned with the collect thread), tells the tool as
/// unknown rather than absent, and still makes its request in the margin that is left.
#[cfg(target_os = "linux")]
#[test]
fn a_hung_tool_probe_is_killed_inside_a_push_that_ends_at_its_deadline() {
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let (fakebin, home, path) = fake_path(data.path());
    let pid_file = data.path().join("codex.pid");
    let _guard = HungPidGuard(pid_file.clone());
    write_hung_program(&fakebin, "codex", &pid_file);
    let began = std::time::Instant::now();
    let o = run_live_env(
        &s,
        data.path(),
        &["fleet", "push", "--timeout-secs", "3"],
        &[("HOME", &home), ("PATH", &path)],
    );
    let elapsed = began.elapsed();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(
        elapsed < std::time::Duration::from_secs(6),
        "3 s deadline plus a small margin: {elapsed:?}"
    );
    assert_eq!(
        s.requests.lock().unwrap().len(),
        1,
        "the request still went out in the margin after collecting ended itself"
    );
    // And the timed-out probe is told as unknown (its resolved path, no version), never as
    // absent (null).
    let payload: Value = serde_json::from_str(
        s.requests.lock().unwrap()[0].1["requests"][1]["stmt"]["args"][2]["value"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        payload["tools"]["codex"],
        json!({"path": fakebin.join("codex").to_string_lossy().into_owned()}),
        "a probe that ran out of time is cannot-be-told, not not-installed: {payload}"
    );
    let pid = hung_pid(&pid_file);
    assert_pid_gone(pid);
}

/// The tmux pane list that hangs inside a push (reached because a fake `claude` is
/// running, so the session scan is non-empty): same ending, and the fake tmux is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_hung_tmux_panes_is_killed_inside_a_push_that_ends_at_its_deadline() {
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let (fakebin, home, path) = fake_path(data.path());
    let pid_file = data.path().join("tmux.pid");
    let _guard = HungPidGuard(pid_file.clone());
    write_hung_program(&fakebin, "tmux", &pid_file);
    // A `claude` for the session scan to find: a script's comm is its own file name. It waits
    // on its stdin in the shell itself, so it starts no process of its own, and needs no copy
    // of a system program: where coreutils is one binary for all of its programs (Ubuntu
    // 26.04), a copy of `sleep` called `claude` ends at once. Killed and reaped by the guard
    // when the test leaves.
    let fake_claude = fakebin.join("claude");
    write_program(&fake_claude, "#!/bin/sh\nread -r _\n");
    let child = Command::new(&fake_claude)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let _claude_guard = ChildGuard(child);
    // Wait until it has exec'd and its comm reads `claude`, or no scan will find it.
    let claude_pid = _claude_guard.0.id();
    for _ in 0..40 {
        let comm = std::fs::read_to_string(format!("/proc/{claude_pid}/comm")).unwrap_or_default();
        if comm.trim() == "claude" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let began = std::time::Instant::now();
    let o = run_live_env(
        &s,
        data.path(),
        &["fleet", "push", "--timeout-secs", "3"],
        &[("HOME", &home), ("PATH", &path)],
    );
    let elapsed = began.elapsed();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(
        elapsed < std::time::Duration::from_secs(6),
        "3 s deadline plus a small margin: {elapsed:?}"
    );
    assert_eq!(
        s.requests.lock().unwrap().len(),
        1,
        "the request still went out in the margin after collecting ended itself"
    );
    // The fake claude is in the pushed snapshot, its tmux session untold (absent field),
    // because the pane list that would name it ran out of time.
    let payload: Value = serde_json::from_str(
        s.requests.lock().unwrap()[0].1["requests"][1]["stmt"]["args"][2]["value"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let session = payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["pid"].as_u64() == Some(u64::from(claude_pid)))
        .unwrap_or_else(|| panic!("the fake claude is not in the snapshot: {payload}"));
    assert!(
        session.get("tmux").is_none(),
        "a timed-out pane list tells no tmux session, never a guessed one: {session}"
    );
    let pid = hung_pid(&pid_file);
    assert_pid_gone(pid);
}

#[test]
fn fleet_tools_shows_versions_and_logins_in_text_and_json() {
    let told = db_row_tools(
        "aaa-tools",
        5,
        Ok(new_status(0.5, 9000, 6.0, &[])),
        Some(claudecat::fleet_tools::Tools {
            codex: Some(tool_info(Some("codex-cli 0.174.0"), Some(true), None)),
            turso: Some(tool_info(
                Some("turso version v1.0.32"),
                Some(false),
                Some("2026-01-02T03:04:05Z"),
            )),
            wrangler: None,
            cort: None,
            agy: Some(Some(tool_info(Some("1.5.28"), None, None))),
            claude: Some(Some(tool_info(Some("2.1.358"), None, None))),
        }),
    );
    // a row of a build before agy was told: tools present, no `agy` key in them
    let notold = db_row_tools(
        "ccc-tools",
        5,
        Ok(new_status(0.5, 9000, 6.0, &[])),
        Some(claudecat::fleet_tools::Tools {
            codex: None,
            turso: None,
            wrangler: None,
            cort: None,
            agy: None,
            claude: None,
        }),
    );
    let silent = db_row("bbb-tools", 5, Ok(new_status(0.5, 9000, 6.0, &[])));
    let s = stub(vec![told, silent, notold], 200);

    let o = run(&s, &["fleet", "tools"]);
    // bbb-tools told no tools and ccc-tools told no version: shown, and red, so exit 1
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains("HOST"), "{out}");
    assert!(out.contains("CODEX"), "{out}");
    assert!(out.contains("AGY"), "{out}");
    assert!(out.contains("aaa-tools"), "{out}");
    assert!(out.contains("0.174.0 in"), "{out}");
    assert!(out.contains("v1.0.32 out exp 2026-01-02"), "{out}");
    assert!(out.contains("1.5.28"), "agy's version alone: {out}");
    assert!(!out.contains("1.5.28 ?"), "no login suffix for agy: {out}");
    assert!(out.contains("CLAUDE"), "{out}");
    assert!(out.contains("  2.1.358  "), "its version alone: {out}");
    assert!(out.contains("bbb-tools"), "{out}");
    // a build before agy was told: a dash in its AGY column, as in every column of a silent row
    let ccc_line = out
        .lines()
        .find(|l| l.starts_with("ccc-tools"))
        .unwrap_or_else(|| panic!("ccc-tools row: {out}"));
    assert!(ccc_line.trim_end().ends_with('-'), "{ccc_line}");
    assert!(
        !out.contains('*'),
        "one report per tool drifts from nothing: {out}"
    );

    let o = run(&s, &["fleet", "tools", "--json"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 3, "{v:?}");
    let aaa = v.iter().find(|r| r["host"] == "aaa-tools").unwrap();
    assert_eq!(aaa["tools"]["codex"]["version"], "codex-cli 0.174.0");
    assert_eq!(aaa["tools"]["codex"]["logged_in"], true);
    assert_eq!(aaa["tools"]["turso"]["logged_in"], false);
    assert_eq!(
        aaa["tools"]["turso"]["login_expires_at"],
        "2026-01-02T03:04:05Z"
    );
    assert!(aaa["tools"]["wrangler"].is_null(), "{aaa}");
    assert_eq!(aaa["tools"]["agy"]["version"], "1.5.28");
    assert!(
        aaa["tools"]["agy"].get("logged_in").is_none(),
        "agy's login is left out: {aaa}"
    );
    let bbb = v.iter().find(|r| r["host"] == "bbb-tools").unwrap();
    assert!(bbb.get("tools").is_none(), "a row that told nothing: {bbb}");
    let ccc = v.iter().find(|r| r["host"] == "ccc-tools").unwrap();
    assert!(ccc["tools"].get("claude").is_none(), "nor claude: {ccc}");
    assert!(
        ccc["tools"].get("agy").is_none(),
        "a row before agy was told has no agy key, written back the same: {ccc}"
    );
}

#[test]
fn fleet_tools_host_filter_hits_and_an_unknown_host_exits_1() {
    let told = db_row_tools(
        "aaa-tools",
        5,
        Ok(new_status(0.5, 9000, 6.0, &[])),
        Some(claudecat::fleet_tools::Tools {
            codex: Some(tool_info(Some("codex-cli 0.174.0"), Some(true), None)),
            turso: None,
            wrangler: None,
            cort: None,
            agy: Some(None),
            claude: None,
        }),
    );
    let other = db_row("bbb-tools", 5, Ok(new_status(0.5, 9000, 6.0, &[])));
    let s = stub(vec![told, other], 200);

    let o = run(&s, &["fleet", "tools", "--host", "aaa-tools"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains("aaa-tools"), "{out}");
    assert!(!out.contains("bbb-tools"), "{out}");

    let o = run(&s, &["fleet", "tools", "--host", "no-such-host"]);
    assert_eq!(o.status.code(), Some(1));
    let err = text(&o.stderr);
    assert!(err.contains("no such host: no-such-host"), "{err}");
    assert!(err.contains("claudecat fleet"), "{err}");

    // and no machine at all: the remedy is to push, in text and in JSON alike
    let s = stub(vec![], 200);
    for args in [&["fleet", "tools"][..], &["fleet", "tools", "--json"][..]] {
        let o = run(&s, args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(
            text(&o.stderr).contains("no machine has pushed yet"),
            "{}",
            text(&o.stderr)
        );
    }
}

/// Record how `host` is reached over ssh, as `fleet hosts set` would leave it.
fn put_ssh_host(db: &Sqlited, host: &str, ssh: &str) {
    exec(db, claudecat::fleet_sessions::CREATE_HOSTS_SQL);
    exec(
        db,
        &format!(
            "INSERT INTO claudecat_fleet_hosts (host, ssh, updated_at) VALUES ({}, {}, '2026-01-01T00:00:00Z')",
            sql_text(host),
            sql_text(ssh)
        ),
    );
}

/// A fake `ssh` for `fleet tools --check-ssh`: it logs its argv, then runs the remote command
/// the way the far side would -- a non-interactive `sh` whose PATH is a tools directory the
/// test fills (`FAKE_TOOLS_BIN`), so which tools are "there" over ssh is the test's to say.
/// `FAKE_SSH_TOOLS_MODE=unreachable` exits 255, `sleep` lingers past any bound.
fn fake_ssh_for_tools(
    root: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let bin = root.join("tools-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("ssh-calls");
    let script = root.join("ssh");
    write_program(
        &script,
        &format!(
            "#!/bin/sh\n{{ for a; do printf '%s\\n' \"$a\"; done; printf -- '---\\n'; }} >> '{}'\n\
             last=; for a; do last=$a; done\n\
             [ \"$FAKE_SSH_TOOLS_MODE\" = sleep ] && sleep 30\n\
             [ \"$FAKE_SSH_TOOLS_MODE\" = unreachable ] && {{ echo 'ssh: connect failed' >&2; exit 255; }}\n\
             HOME=\"$FAKE_TOOLS_BIN\"; export HOME; PATH=\"$FAKE_TOOLS_BIN:/usr/bin:/bin\"; export PATH\n\
             exec sh -c \"$last\"\n",
            log.display()
        ),
    );
    (script, log, bin)
}

fn tools_ssh_vars<'a>(
    script: &'a str,
    bin: &'a str,
    mode: &'a str,
) -> Vec<(&'a str, Option<&'a str>)> {
    vec![
        ("CLAUDECAT_TEST_SEAMS", Some("1")),
        ("CLAUDECAT_SSH_PROGRAM", Some(script)),
        ("FAKE_TOOLS_BIN", Some(bin)),
        ("FAKE_SSH_TOOLS_MODE", Some(mode)),
    ]
}

#[test]
fn fleet_tools_check_ssh_tells_missing_failed_and_ok_beside_the_login() {
    let root = tempfile::tempdir().unwrap();
    let (script, log, bin) = fake_ssh_for_tools(root.path());
    // over ssh: codex is nowhere (the nvm PATH trap of #14), turso and agy run, wrangler fails
    write_program(
        &bin.join("turso"),
        "#!/bin/sh\necho 'turso version v9.9.9'\n",
    );
    write_program(&bin.join("wrangler"), "#!/bin/sh\nexit 3\n");
    write_program(&bin.join("agy"), "#!/bin/sh\necho 'agy 1.2.3'\n");
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "aaa-tools", 5, Some(known_tools())); // codex told logged in
    put_ssh_host(&db, "aaa-tools", "u@aaa-tools.example:2222");
    let vars = tools_ssh_vars(script.to_str().unwrap(), bin.to_str().unwrap(), "ok");

    let o = run_vars(
        &db.stub,
        &vars,
        &["fleet", "tools", "--host", "aaa-tools", "--check-ssh"],
    );
    let out = text(&o.stdout);
    // exit 1: a tool is missing and one failed over ssh, though the row itself is fresh
    assert_eq!(o.status.code(), Some(1), "{out} {}", text(&o.stderr));
    // the pushed row's login and the ssh finding stand side by side, neither covered
    assert!(out.contains("0.174.0 in"), "{out}");
    assert!(out.contains("codex: ssh=missing"), "{out}");
    assert!(out.contains("logged_in=true"), "{out}");
    assert!(out.contains("turso: ssh=ok turso version v9.9.9"), "{out}");
    assert!(out.contains("wrangler: ssh=failed"), "{out}");
    assert!(out.contains("agy: ssh=ok agy 1.2.3"), "{out}");

    let o = run_vars(
        &db.stub,
        &vars,
        &[
            "fleet",
            "tools",
            "--host",
            "aaa-tools",
            "--check-ssh",
            "--json",
        ],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    let v: Value = serde_json::from_str(&text(&o.stdout)).unwrap();
    assert_eq!(
        v[0]["ssh_check"],
        json!({
            "host": "aaa-tools",
            "status": "ok",
            "tools": {
                "codex": {"status": "missing"},
                "turso": {"status": "ok", "version": "turso version v9.9.9"},
                "wrangler": {"status": "failed"},
                "agy": {"status": "ok", "version": "agy 1.2.3"},
            },
        }),
        "{v}"
    );

    // the destination and port came from the hosts table, through the patrol's ssh argv
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("u@aaa-tools.example"), "{calls}");
    assert!(calls.contains("2222"), "{calls}");
    assert!(calls.contains("SSH_TOOLS"), "{calls}");
}

#[test]
fn fleet_tools_check_ssh_all_ok_exits_0() {
    let root = tempfile::tempdir().unwrap();
    let (script, _log, bin) = fake_ssh_for_tools(root.path());
    for (name, version) in [
        ("codex", "codex-cli 0.177.4"),
        ("turso", "turso version v9.9.9"),
        ("wrangler", "wrangler 4.0.0"),
        ("agy", "agy 1.2.3"),
    ] {
        write_program(&bin.join(name), &format!("#!/bin/sh\necho '{version}'\n"));
    }
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "aaa-tools", 5, Some(known_tools()));
    put_ssh_host(&db, "aaa-tools", "u@aaa-tools.example");
    let vars = tools_ssh_vars(script.to_str().unwrap(), bin.to_str().unwrap(), "ok");
    let o = run_vars(
        &db.stub,
        &vars,
        &[
            "fleet",
            "tools",
            "--host",
            "aaa-tools",
            "--check-ssh",
            "--json",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_str(&text(&o.stdout)).unwrap();
    assert_eq!(v[0]["ssh_check"]["status"], "ok", "{v}");
    for (name, version) in [
        ("codex", "codex-cli 0.177.4"),
        ("turso", "turso version v9.9.9"),
        ("wrangler", "wrangler 4.0.0"),
        ("agy", "agy 1.2.3"),
    ] {
        assert_eq!(v[0]["ssh_check"]["tools"][name]["status"], "ok", "{v}");
        assert_eq!(v[0]["ssh_check"]["tools"][name]["version"], version, "{v}");
    }
}

#[test]
fn fleet_tools_check_ssh_unreachable_timeout_and_no_flag_no_ssh() {
    let root = tempfile::tempdir().unwrap();
    let (script, log, bin) = fake_ssh_for_tools(root.path());
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "aaa-tools", 5, Some(known_tools()));
    put_ssh_host(&db, "aaa-tools", "u@aaa-tools.example");

    // unreachable: ssh exits 255
    let vars = tools_ssh_vars(
        script.to_str().unwrap(),
        bin.to_str().unwrap(),
        "unreachable",
    );
    let o = run_vars(
        &db.stub,
        &vars,
        &[
            "fleet",
            "tools",
            "--host",
            "aaa-tools",
            "--check-ssh",
            "--json",
        ],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    let v: Value = serde_json::from_str(&text(&o.stdout)).unwrap();
    assert_eq!(v[0]["ssh_check"]["status"], "unreachable", "{v}");
    assert_eq!(v[0]["ssh_check"]["tools"], json!({}), "{v}");

    // timeout: the fake ssh lingers past the test's small bound (a test seam, 300 ms)
    let mut vars = tools_ssh_vars(script.to_str().unwrap(), bin.to_str().unwrap(), "sleep");
    vars.push(("CLAUDECAT_TOOLS_SSH_CHECK_TIMEOUT_MS", Some("300")));
    let began = std::time::Instant::now();
    let o = run_vars(
        &db.stub,
        &vars,
        &[
            "fleet",
            "tools",
            "--host",
            "aaa-tools",
            "--check-ssh",
            "--json",
        ],
    );
    assert!(
        began.elapsed() < std::time::Duration::from_secs(15),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    let v: Value = serde_json::from_str(&text(&o.stdout)).unwrap();
    assert_eq!(v[0]["ssh_check"]["status"], "timeout", "{v}");
    assert_eq!(v[0]["ssh_check"]["tools"], json!({}), "{v}");

    // without --check-ssh -- and with it but no --host -- ssh is never run
    let calls_before = std::fs::read_to_string(&log).unwrap_or_default();
    let vars = tools_ssh_vars(script.to_str().unwrap(), bin.to_str().unwrap(), "ok");
    let o = run_vars(&db.stub, &vars, &["fleet", "tools", "--host", "aaa-tools"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("aaa-tools"), "{}", text(&o.stdout));
    assert!(
        !text(&o.stdout).contains("ssh_check"),
        "{}",
        text(&o.stdout)
    );
    let o = run_vars(&db.stub, &vars, &["fleet", "tools", "--check-ssh"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(
        text(&o.stderr).contains("--check-ssh needs --host"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        calls_before,
        "no ssh call without --host, and none without --check-ssh"
    );
}

#[test]
fn fleet_tools_check_ssh_of_this_host_uses_its_hosts_table_address() {
    let Some(me) = claudecat::host::resolve_host() else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let (script, _log, bin) = fake_ssh_for_tools(root.path());
    for (name, version) in [
        ("codex", "codex-cli 0.177.4"),
        ("turso", "turso version v9.9.9"),
        ("wrangler", "wrangler 4.0.0"),
        ("agy", "agy 1.2.3"),
    ] {
        write_program(&bin.join(name), &format!("#!/bin/sh\necho '{version}'\n"));
    }
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_sessions::CREATE_HOSTS_SQL);
    let vars = tools_ssh_vars(script.to_str().unwrap(), bin.to_str().unwrap(), "ok");

    // no address recorded for this host: an error naming it, never a guessed address
    let o = run_vars(
        &db.stub,
        &vars,
        &["fleet", "tools", "--host", ".", "--check-ssh"],
    );
    assert_eq!(o.status.code(), Some(1), "{:?}", text(&o.stdout));
    assert!(
        text(&o.stderr).contains(&format!(
            "no ssh address recorded for host {me} in the hosts table"
        )),
        "{}",
        text(&o.stderr)
    );

    // recorded: --host . resolves to this host's name and probes it over ssh like any other
    put_ssh_host(&db, &me, "u@self.example");
    let o = run_vars(
        &db.stub,
        &vars,
        &["fleet", "tools", "--host", ".", "--check-ssh", "--json"],
    );
    let v: Value = serde_json::from_str(&text(&o.stdout))
        .unwrap_or_else(|e| panic!("{}: {e}", text(&o.stderr)));
    assert_eq!(v[0]["host"], me, "{v}");
    assert_eq!(v[0]["ssh_check"]["host"], me, "{v}");
    assert_eq!(v[0]["ssh_check"]["status"], "ok", "{v}");
    assert_eq!(v[0]["ssh_check"]["tools"]["codex"]["status"], "ok", "{v}");
}

/// A `claudecat_fleet` row for `host`, `age` seconds old, as a machine that told its tools pushed it.
fn put_row_tools(db: &Sqlited, host: &str, age: u64, tools: Option<claudecat::fleet_tools::Tools>) {
    let row = db_row_tools(host, age, Ok(new_status(0.5, 9000, 6.0, &[])), tools);
    let v = |i: usize| row[i]["value"].as_str().unwrap().to_owned();
    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO claudecat_fleet (host, updated_at, payload) VALUES (?, ?, ?)",
            rusqlite::params![v(0), v(1), v(2)],
        )
        .unwrap();
}

/// Tools with a version told for codex: not all-unknown.
fn known_tools() -> claudecat::fleet_tools::Tools {
    claudecat::fleet_tools::Tools {
        codex: Some(tool_info(Some("codex-cli 0.174.0"), Some(true), None)),
        turso: None,
        wrangler: None,
        cort: None,
        agy: Some(None),
        claude: None,
    }
}

/// Mark `host` expected asleep in the stub's host-meta table, as `fleet asleep set` would leave it.
fn mark_asleep(db: &Sqlited, host: &str) {
    exec(db, claudecat::fleet_host_meta::CREATE_HOST_META_SQL);
    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO claudecat_fleet_host_meta (host, note, updated_at) VALUES (?, '', '2026-01-01T00:00:00Z')",
            rusqlite::params![host],
        )
        .unwrap();
}

#[test]
fn fleet_tools_exits_nonzero_when_the_shown_host_is_stale_or_all_unknown() {
    // fresh and known: exit 0
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "aaa-tools", 5, Some(known_tools()));
    let o = run(&db.stub, &["fleet", "tools", "--host", "aaa-tools"]);
    assert_eq!(o.status.code(), Some(0), "fresh+known: {}", text(&o.stderr));

    // stale (past the 30-minute default report limit) and not expected asleep: exit 1
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "aaa-tools", 7200, Some(known_tools()));
    let o = run(&db.stub, &["fleet", "tools", "--host", "aaa-tools"]);
    assert_eq!(o.status.code(), Some(1), "stale: {}", text(&o.stderr));
    assert!(
        text(&o.stdout).contains("aaa-tools"),
        "the table is still shown: {}",
        text(&o.stdout)
    );

    // the same stale row, expected asleep, but named with --host: asked for by name, it is
    // answered for as asked -- still exit 1 (the asleep exemption is the unfiltered showing's)
    mark_asleep(&db, "aaa-tools");
    let o = run(&db.stub, &["fleet", "tools", "--host", "aaa-tools"]);
    assert_eq!(
        o.status.code(),
        Some(1),
        "--host names the expected-asleep stale host: {}",
        text(&o.stderr)
    );

    // all unknown: a row that told no tools at all is exit 1, table still shown
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "aaa-tools", 5, None);
    let o = run(&db.stub, &["fleet", "tools", "--host", "aaa-tools"]);
    assert_eq!(
        o.status.code(),
        Some(1),
        "untold tools: {}",
        text(&o.stderr)
    );

    // all unknown the other way: every tool present-to-none / version none
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(
        &db,
        "aaa-tools",
        5,
        Some(claudecat::fleet_tools::Tools {
            codex: Some(tool_info(None, None, None)),
            turso: Some(tool_info(None, None, None)),
            wrangler: Some(tool_info(None, None, None)),
            cort: None,
            agy: Some(Some(tool_info(None, None, None))),
            claude: None,
        }),
    );
    let o = run(&db.stub, &["fleet", "tools", "--host", "aaa-tools"]);
    assert_eq!(
        o.status.code(),
        Some(1),
        "every version unknown: {}",
        text(&o.stderr)
    );
}

#[test]
fn fleet_tools_unfiltered_exits_nonzero_when_any_shown_host_is_red_and_expected_asleep_does_not_count(
) {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "fresh-tools", 5, Some(known_tools()));
    put_row_tools(&db, "sleepy-tools", 7200, Some(known_tools()));
    mark_asleep(&db, "sleepy-tools");
    // one fresh+known and one expected-asleep stale: nothing red, exit 0
    let o = run(&db.stub, &["fleet", "tools"]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "expected-asleep stale is not red: {}",
        text(&o.stderr)
    );
    // an unexpected stale host joins the shown rows: exit 1
    put_row_tools(&db, "stale-tools", 7200, Some(known_tools()));
    let o = run(&db.stub, &["fleet", "tools"]);
    assert_eq!(
        o.status.code(),
        Some(1),
        "one unexpected stale among those shown: {}",
        text(&o.stderr)
    );
    assert!(
        text(&o.stdout).contains("fresh-tools"),
        "{}",
        text(&o.stdout)
    );

    // an expected-asleep host whose old row is also all-unknown: unfiltered it counts neither
    // way (asleep is why there is no fresh row, and its AGE is starred), so still exit 0 --
    // otherwise a normally-sleeping host would keep the unfiltered showing red forever. Named
    // with --host it is red on both counts: exit 1.
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row_tools(&db, "fresh-tools", 5, Some(known_tools()));
    put_row_tools(&db, "sleepy-tools", 7200, None);
    mark_asleep(&db, "sleepy-tools");
    let o = run(&db.stub, &["fleet", "tools"]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "expected-asleep stale all-unknown, unfiltered: {}",
        text(&o.stderr)
    );
    let o = run(&db.stub, &["fleet", "tools", "--host", "sleepy-tools"]);
    assert_eq!(
        o.status.code(),
        Some(1),
        "the same host named: {}",
        text(&o.stderr)
    );
}

#[test]
fn fleet_tools_host_dot_collects_this_machine_live_when_it_has_never_pushed() {
    // no row of this machine (or any machine) in the store at all
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    let o = run(&db.stub, &["fleet", "tools", "--host", "."]);
    let out = text(&o.stdout);
    assert!(
        out.contains(&this_host()),
        "this machine's live row is shown though it never pushed: {out} (stderr: {})",
        text(&o.stderr)
    );
    assert!(out.contains("CODEX"), "{out}");
    assert!(
        !text(&o.stderr).contains("no such host"),
        "not the no-pushed-row answer: {}",
        text(&o.stderr)
    );
}

#[test]
fn a_push_under_a_fixture_proc_root_tells_no_tools() {
    // The fixture guard (as for desired sessions): a snapshot taken from a fixture's /proc
    // describes no machine, so the developer's own tools are not told either.
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let proc_dir = data.path().join("proc");
    std::fs::create_dir(&proc_dir).unwrap();
    std::fs::write(proc_dir.join("loadavg"), "0.1 0 0 1/1 1\n").unwrap();
    std::fs::write(
        proc_dir.join("meminfo"),
        "MemAvailable: 4096000 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
    )
    .unwrap();
    std::fs::write(proc_dir.join("vmstat"), "pswpin 1200\npswpout 3\n").unwrap();
    let home = tempfile::tempdir().unwrap();
    let o = claudecat_command(home.path())
        .args(["fleet", "push"])
        .env("CLAUDECAT_FLEET_URL", &s.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", home.path().join("data"))
        .env("CLAUDECAT_GATE_DIR", home.path().join("gate"))
        .env("CLAUDECAT_PROC_ROOT", &proc_dir)
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let reqs = s.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let upsert = &reqs[0].1["requests"][1]["stmt"];
    let payload: Value =
        serde_json::from_str(upsert["args"][2]["value"].as_str().unwrap()).unwrap();
    #[cfg(target_os = "linux")]
    {
        let meta = &payload["status"]["rollout"];
        assert_eq!(meta["swap_total_mb"], 0);
        assert_eq!(meta["paging"]["swap_in_kib_s"], 0.0);
        assert_eq!(meta["paging"]["sustained"], false);
    }
    assert!(payload.get("tools").is_none(), "{payload}");
}

/// Run `fleet` or `fleet pick` and parse its JSON; it must have exited 0 and said nothing.
fn json_of(s: &Stub, args: &[&str]) -> Value {
    let o = run(s, args);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "", "nothing to say without --kind");
    serde_json::from_slice(&o.stdout).unwrap()
}

fn hosts(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| r["host"].as_str().unwrap())
        .collect()
}

fn sorted_keys(v: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

#[test]
fn fleet_json_lists_every_host_with_its_state() {
    let s = stub(
        vec![
            db_row("nuc", 10, Ok(status(5000, 0.5, 1))),
            db_row("old", 600, Ok(status(9000, 0.25, 0))),
            db_row("mac", 10, Err("cannot read".into())),
        ],
        200,
    );
    let v = json_of(&s, &["fleet", "--json"]);
    let states: Vec<(&str, &str)> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["host"].as_str().unwrap(), r["state"].as_str().unwrap()))
        .collect();
    assert_eq!(states, [("nuc", "ok"), ("old", "idle"), ("mac", "unknown")]);
    assert_eq!(v[0]["mem_available_mb"], 5000);
    assert_eq!(v[0]["load_headroom"], 5.5);
}

#[test]
fn fleet_names_the_always_on_hosts_that_will_sleep_or_cannot_be_told() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(&db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    for host in ["nuc", "red", "mac"] {
        put_row(&db, host, 10, Ok(status(5000, 0.5, 0)));
    }
    // nuc will sleep in 15 minutes; red has no reading (讀不到, never taken as 0); mac never;
    // ghost is on the list with no row and no reading at all: still named, as 讀不到
    exec(
        &db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\",\"red\",\"mac\",\"ghost\"]', '2026-12-10T00:00:00Z')",
    );
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 900, 0, '2026-12-10T01:02:03Z', 0), ('mac', 0, 0, '2026-12-10T01:02:03Z', 0)",
    );
    let before = db.stub.requests.lock().unwrap().len();
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr),
        "",
        "the sleep line reads fine: nothing to say"
    );
    let stdout = text(&o.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == "常開主機睡眠：nuc 閒置 15 分鐘會睡（sleep）、red 讀不到、ghost 讀不到")
        .unwrap_or_else(|| panic!("no sleep line above the table:\n{}", text(&o.stdout)));
    assert!(
        lines[at + 1].starts_with("HOST"),
        "the sleep line is the line above the table: {:?}",
        &lines[at..at + 2]
    );
    // both queries rode in one added Turso request, and only one such request was made
    let fresh = db.stub.requests.lock().unwrap();
    let sleep_calls: Vec<_> = fresh[before..]
        .iter()
        .filter(|(_, body)| {
            body.to_string()
                .contains(claudecat::fleet_store::SELECT_SLEEP_SQL)
        })
        .collect();
    assert_eq!(sleep_calls.len(), 1, "one added request for the sleep line");
    let body = sleep_calls[0].1.to_string();
    assert!(
        body.contains("claudecat_fleet_settings") && body.contains("always_on"),
        "the always-on query rode in the same call: {body}"
    );
    // and no column check rode before it: on tables that have the columns no request
    // of this run looks at their columns or alters them
    assert!(
        fresh[before..].iter().all(|(_, body)| {
            let body = body.to_string();
            !body.contains("pragma_table_info('claudecat_fleet_sleep')")
                && !body.contains("pragma_table_info('claudecat_fleet_wake')")
                && !body.contains("ALTER TABLE claudecat_fleet_sleep")
                && !body.contains("ALTER TABLE claudecat_fleet_wake")
        }),
        "no column check before the one request: {:?}",
        fresh[before..]
            .iter()
            .map(|(_, body)| body.to_string())
            .collect::<Vec<_>>()
    );
    drop(fresh);
    // --json: a `sleep` field on each always-on host's own row, in the documented shape
    let v = json_of(&db.stub, &["fleet", "--json"]);
    let row = |host: &str| {
        v.as_array()
            .unwrap()
            .iter()
            .find(|r| r["host"] == host)
            .unwrap()
            .clone()
    };
    assert_eq!(
        row("nuc")["sleep"],
        json!({"state": "will_sleep", "idle_secs": 900, "which": "sleep", "unattended_secs": 0})
    );
    assert_eq!(
        row("red")["sleep"],
        json!({"state": "unknown", "unattended_secs": null})
    );
    assert_eq!(
        row("mac")["sleep"],
        json!({"state": "never", "unattended_secs": 0})
    );
    // the list taken away: no line, no field, nothing claimed
    exec(
        &db,
        "DELETE FROM claudecat_fleet_settings WHERE key = 'always_on'",
    );
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(
        !text(&o.stdout).contains("常開主機睡眠"),
        "{}",
        text(&o.stdout)
    );
    let v = json_of(&db.stub, &["fleet", "--json"]);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("sleep").is_none()),
        "{v}"
    );
}

/// Tables made by the OLD create statements (no `unattended_sleep_secs` on sleep, no
/// `interactive_logged_on`/`own_task_wake_seen` on wake): `fleet`'s one added request
/// is refused for the missing columns, each table's columns are made sure of and its
/// select resent once, so the sleep line and the `sleep` field stand instead of
/// being refused whole.
#[test]
fn fleet_adds_the_missing_columns_of_old_sleep_and_wake_tables_before_reading_them() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &db,
        "CREATE TABLE claudecat_fleet_sleep (host TEXT PRIMARY KEY, sleep_secs INTEGER, hibernate_secs INTEGER, read_at TEXT NOT NULL)",
    );
    exec(
        &db,
        "CREATE TABLE claudecat_fleet_wake (host TEXT PRIMARY KEY, woke_at TEXT, slept_at TEXT, source TEXT, from_state TEXT, next_at TEXT, recorded_at TEXT NOT NULL)",
    );
    put_row(&db, "nuc", 10, Ok(status(5000, 0.5, 0)));
    exec(
        &db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')",
    );
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 900, 0, '2026-12-10T01:02:03Z')",
    );
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "", "nothing to say: {}", text(&o.stderr));
    assert!(
        text(&o.stdout).contains("常開主機睡眠：nuc 閒置 15 分鐘會睡（sleep）"),
        "{}",
        text(&o.stdout)
    );
    let columns = |table: &str| -> Vec<String> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let mut out = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            out.push(row.get::<_, String>(0).unwrap());
        }
        out
    };
    assert!(
        columns("claudecat_fleet_sleep")
            .iter()
            .any(|c| c == "unattended_sleep_secs"),
        "the sleep column was added: {:?}",
        columns("claudecat_fleet_sleep")
    );
    for column in ["interactive_logged_on", "own_task_wake_seen"] {
        assert!(
            columns("claudecat_fleet_wake").iter().any(|c| c == column),
            "the wake column {column} was added: {:?}",
            columns("claudecat_fleet_wake")
        );
    }
    // the row the old table held reads with the unattended value not known: `null`
    let v = json_of(&db.stub, &["fleet", "--json"]);
    let row = v
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["host"] == "nuc")
        .unwrap();
    assert_eq!(
        row["sleep"],
        json!({"state": "will_sleep", "idle_secs": 900, "which": "sleep", "unattended_secs": null})
    );
}

#[test]
fn fleet_still_lists_every_host_when_the_sleep_tables_cannot_be_read() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    // a sleep table another writer left wrong: the reading select fails on it
    exec(&db, "CREATE TABLE claudecat_fleet_sleep (host TEXT)");
    // `nuc` is on the always-on list, so with nothing readable it would be named 讀不到
    // if the unreadable readings were taken as an empty table
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')",
    );
    put_row(&db, "nuc", 10, Ok(status(5000, 0.5, 0)));
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("nuc"), "{}", text(&o.stdout));
    assert!(
        !text(&o.stdout).contains("常開主機睡眠"),
        "nothing claimed: {}",
        text(&o.stdout)
    );
    let stderr = text(&o.stderr);
    let err: Vec<&str> = stderr.lines().collect();
    assert_eq!(err.len(), 1, "one line on stderr at most: {err:?}");
    assert!(err[0].contains("sleep settings cannot be read"), "{err:?}");
    let v = json_of_loose(&db.stub, &["fleet", "--json"]);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("sleep").is_none()),
        "{v}"
    );
}

#[test]
fn an_always_on_value_that_does_not_parse_leaves_fleet_whole_with_one_stderr_line() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(&db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    exec(
        &db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', 'not a list', '2026-12-10T00:00:00Z')",
    );
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 900, 0, '2026-12-10T01:02:03Z', 0)",
    );
    put_row(&db, "nuc", 10, Ok(status(5000, 0.5, 0)));
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("nuc"), "{}", text(&o.stdout));
    assert!(
        !text(&o.stdout).contains("常開主機睡眠"),
        "nothing claimed: {}",
        text(&o.stdout)
    );
    let stderr = text(&o.stderr);
    let err: Vec<&str> = stderr.lines().collect();
    assert_eq!(err.len(), 1, "one line on stderr: {err:?}");
    assert!(err[0].contains("sleep settings cannot be read"), "{err:?}");
    let v = json_of_loose(&db.stub, &["fleet", "--json"]);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("sleep").is_none()),
        "{v}"
    );
}

#[test]
fn wake_timer_setting_is_set_shown_and_removed_in_a_table_made_when_it_is_missing() {
    let db = sqlited();
    let wake = |args: &[&str]| {
        let mut all = vec!["fleet", "wake-timer"];
        all.extend(args);
        let o = run(&db.stub, &all);
        (
            o.status.code().unwrap_or(-1),
            text(&o.stdout).trim_end().to_owned(),
            text(&o.stderr),
        )
    };
    let set = |host: &str, days: &str, from: &str, to: &str, every: &str| {
        wake(&[
            "set", host, "--days", days, "--from", from, "--to", to, "--every", every,
        ])
    };
    // no table yet: made, and nothing set
    assert_eq!(wake(&["show"]).0, 0);
    assert_eq!(wake(&["show"]).1, "-");
    assert_eq!(
        json_of(&db.stub, &["fleet", "wake-timer", "show", "--json"]),
        json!({})
    );
    // each bad form is refused and nothing is written; a missing option is clap's exit 2
    for (days, from, to, every) in [
        ("monday", "09:00", "18:00", "30"),
        ("fri-mon", "09:00", "18:00", "30"),
        ("mon,,tue", "09:00", "18:00", "30"),
        ("mon", "9:00", "18:00", "30"),
        ("mon", "24:00", "18:00", "30"),
        ("mon", "18:00", "09:00", "30"),
        ("mon", "09:00", "09:00", "5"),
        ("mon", "09:00", "18:00", "4"),
        ("mon", "09:00", "10:00", "61"),
        ("mon", "09:00", "18:00", "abc"),
    ] {
        let (code, out, _err) = set("alpha", days, from, to, every);
        assert_eq!(code, 1, "{days} {from} {to} {every}");
        assert_eq!(out, "", "{days} {from} {to} {every}");
    }
    let (code, _, _) = wake(&[
        "set", "alpha", "--days", "mon", "--from", "09:00", "--to", "18:00",
    ]);
    assert_eq!(code, 2, "every is required: no default anywhere");
    assert_eq!(
        wake(&["show"]).1,
        "-",
        "nothing of a refused value is written"
    );
    // a good setting, stored as one key per host
    let (code, out, err) = set("alpha", "mon-fri", "09:00", "18:00", "30");
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("saved: alpha"), "{out}");
    let (key, value): (String, String) = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT key, value FROM claudecat_fleet_settings WHERE key = 'wake_timer:alpha'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(key, "wake_timer:alpha");
    let stored: Value = serde_json::from_str(&value).unwrap();
    assert_eq!(stored["days"], json!(["mon", "tue", "wed", "thu", "fri"]));
    assert_eq!(stored["from"], "09:00");
    assert_eq!(stored["to"], "18:00");
    assert_eq!(stored["every"], 30);
    // shown one host's and every host's, in text and JSON
    assert_eq!(
        wake(&["show", "alpha"]).1,
        "alpha days=mon-fri from=09:00 to=18:00 every=30"
    );
    assert_eq!(
        wake(&["show"]).1,
        "alpha days=mon-fri from=09:00 to=18:00 every=30"
    );
    assert_eq!(
        json_of(
            &db.stub,
            &["fleet", "wake-timer", "show", "alpha", "--json"]
        ),
        json!({"alpha": {"days": ["mon","tue","wed","thu","fri"], "from": "09:00", "to": "18:00", "every": 30}})
    );
    assert_eq!(set("beta", "mon,wed", "10:00", "12:00", "15").0, 0);
    let shown = wake(&["show"]).1;
    assert!(
        shown.contains("beta days=mon,wed from=10:00 to=12:00 every=15"),
        "{shown}"
    );
    // a stored value that does not parse: named on stderr, counts as not set
    exec(
        &db,
        "UPDATE claudecat_fleet_settings SET value = 'garbage' WHERE key = 'wake_timer:beta'",
    );
    let (code, _out, err) = wake(&["show", "beta"]);
    assert_eq!(code, 1, "{err}");
    assert!(
        err.contains("beta") && err.contains("cannot be read"),
        "{err}"
    );
    let (code, out, err) = wake(&["show"]);
    assert_eq!(code, 0, "{err}");
    assert!(!out.contains("beta"), "{out}");
    assert!(err.contains("beta"), "{err}");
    // rm takes the key away (naming the unreadable value); a second rm is exit 1
    let (code, _out, err) = wake(&["rm", "beta"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("beta") && err.contains("cannot be read"),
        "{err}"
    );
    let (code, _, err) = wake(&["rm", "beta"]);
    assert_eq!(code, 1);
    assert!(err.contains("has no wake-timer setting"), "{err}");
    assert_eq!(wake(&["rm", "alpha"]).0, 0);
    let (code, _, err) = wake(&["show", "alpha"]);
    assert_eq!(code, 1);
    assert!(err.contains("has no wake-timer setting"), "{err}");
    assert_eq!(wake(&["rm", "alpha"]).0, 1);
}

#[test]
fn fleet_shows_the_scheduled_wake_line_and_field_only_for_hosts_with_a_setting() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(&db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    exec(&db, claudecat::fleet_store::CREATE_WAKE_SQL);
    for host in ["alpha", "beta", "gamma"] {
        put_row(&db, host, 10, Ok(status(5000, 0.5, 0)));
    }
    let t = now();
    let at = |secs: u64| claudecat::fleet::rfc3339_utc(secs);
    let hm = claudecat::fleet_wake_timer::taipei_md_hm;
    exec(
        &db,
        "INSERT INTO claudecat_fleet_settings VALUES \
         ('wake_timer:alpha', '{\"days\":[\"mon\",\"tue\",\"wed\",\"thu\",\"fri\"],\"from\":\"09:00\",\"to\":\"18:00\",\"every\":30}', '2026-12-10T00:00:00Z'), \
         ('wake_timer:beta', '{\"days\":[\"mon\",\"wed\"],\"from\":\"10:00\",\"to\":\"12:00\",\"every\":15}', '2026-12-10T00:00:00Z')",
    );
    exec(
        &db,
        &format!(
            "INSERT INTO claudecat_fleet_wake VALUES \
             ('alpha', '{}', '{}', '計時器', '睡眠', '{}', '{}', NULL, 0), \
             ('beta', '{}', '{}', '其他（代碼 7）', '睡眠', '{}', '{}', NULL, 0)",
            at(t - 3600),
            at(t - 7200),
            at(t + 3600),
            at(t - 3500),
            at(t - 7200),
            at(t - 9000),
            at(t - 60),
            at(t - 7100)
        ),
    );
    let before = db.stub.requests.lock().unwrap().len();
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr),
        "",
        "the wake line reads fine: nothing to say"
    );
    let stdout = text(&o.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    let want = format!(
        "定時喚醒：alpha 上次 {}（計時器）、下次 {}、尚未實測睡眠喚醒、beta 上次 {}（其他（代碼 7））、下次時間已到，等待回報、尚未實測睡眠喚醒",
        hm(t - 3600),
        hm(t + 3600),
        hm(t - 7200)
    );
    let at_line = lines
        .iter()
        .position(|l| *l == want)
        .unwrap_or_else(|| panic!("no wake line above the table:\n{stdout}"));
    assert!(
        lines[at_line + 1].starts_with("HOST"),
        "the wake line is the line above the table: {:?}",
        &lines[at_line..at_line + 2]
    );
    // the wake queries rode in the same added request as the sleep line's: one request
    let fresh = db.stub.requests.lock().unwrap();
    let wake_calls: Vec<_> = fresh[before..]
        .iter()
        .filter(|(_, body)| {
            body.to_string()
                .contains(claudecat::fleet_store::SELECT_WAKE_SQL)
        })
        .collect();
    assert_eq!(wake_calls.len(), 1, "one added request for the wake line");
    assert!(
        wake_calls[0]
            .1
            .to_string()
            .contains(claudecat::fleet_store::SELECT_SLEEP_SQL),
        "the sleep and wake queries rode in the same call: {}",
        wake_calls[0].1
    );
    drop(fresh);
    // --json: a `wake_timer` field on each such host's own row, and no other
    let v = json_of(&db.stub, &["fleet", "--json"]);
    let row = |host: &str| {
        v.as_array()
            .unwrap()
            .iter()
            .find(|r| r["host"] == host)
            .unwrap()
            .clone()
    };
    assert_eq!(row("alpha")["wake_timer"]["last_wake_at"], at(t - 3600));
    assert_eq!(row("alpha")["wake_timer"]["last_source"], "計時器");
    assert_eq!(row("alpha")["wake_timer"]["next_at"], at(t + 3600));
    assert_eq!(row("alpha")["wake_timer"]["from"], "09:00");
    assert_eq!(row("beta")["wake_timer"]["last_source"], "其他（代碼 7）");
    assert!(row("gamma").get("wake_timer").is_none());
    // no setting: no line, no field, nothing changes
    exec(
        &db,
        "DELETE FROM claudecat_fleet_settings WHERE key LIKE 'wake_timer:%'",
    );
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(!text(&o.stdout).contains("定時喚醒"), "{}", text(&o.stdout));
    let v = json_of(&db.stub, &["fleet", "--json"]);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("wake_timer").is_none()),
        "{v}"
    );
    // one unreadable setting among readable ones: named in one stderr line, the rest stands
    exec(
        &db,
        "INSERT INTO claudecat_fleet_settings VALUES \
         ('wake_timer:alpha', 'garbage', '2026-12-10T00:00:00Z'), \
         ('wake_timer:beta', '{\"days\":[\"mon\",\"wed\"],\"from\":\"10:00\",\"to\":\"12:00\",\"every\":15}', '2026-12-10T00:00:00Z')",
    );
    exec(&db, "DELETE FROM claudecat_fleet_wake WHERE host = 'beta'");
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let stdout = text(&o.stdout);
    assert!(
        stdout.contains("定時喚醒：beta 尚無紀錄"),
        "the readable host without a record still gets its line:\n{stdout}"
    );
    let stderr = text(&o.stderr);
    let err: Vec<&str> = stderr.lines().collect();
    assert_eq!(err.len(), 1, "one line on stderr at most: {err:?}");
    assert!(
        err[0].contains("alpha") && err[0].contains("wake-timer"),
        "{err:?}"
    );
}

#[test]
fn fleet_still_lists_every_host_when_the_wake_table_cannot_be_read() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    // a wake table another writer left wrong: the wake select fails on it
    exec(&db, "CREATE TABLE claudecat_fleet_wake (host TEXT)");
    put_row(&db, "alpha", 10, Ok(status(5000, 0.5, 0)));
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("alpha"), "{}", text(&o.stdout));
    assert!(
        !text(&o.stdout).contains("定時喚醒"),
        "nothing claimed: {}",
        text(&o.stdout)
    );
    let stderr = text(&o.stderr);
    let err: Vec<&str> = stderr.lines().collect();
    assert_eq!(err.len(), 1, "one line on stderr at most: {err:?}");
}

#[test]
fn a_table_that_cannot_be_read_takes_only_its_own_line() {
    // each table of the one added request is judged on its own result: the wake table
    // unreadable (another writer's shape) costs the wake line only, the sleep line
    // stands; and the other way round
    let seed_settings_and_sleep = |db: &Sqlited| {
        put_row(db, "alpha", 10, Ok(status(5000, 0.5, 0)));
        let at = claudecat::fleet::rfc3339_utc(now() - 60);
        exec(
            db,
            "INSERT INTO claudecat_fleet_settings VALUES \
             ('always_on', '[\"alpha\"]', '2026-12-10T00:00:00Z'), \
             ('wake_timer:alpha', '{\"days\":[\"mon\",\"tue\",\"wed\",\"thu\",\"fri\"],\"from\":\"09:00\",\"to\":\"18:00\",\"every\":30}', '2026-12-10T00:00:00Z')",
        );
        exec(
            db,
            &format!("INSERT INTO claudecat_fleet_sleep VALUES ('alpha', 900, 0, '{at}', 0)"),
        );
    };
    // wake table unreadable: the sleep line stands, no wake line, one stderr line
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(&db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    exec(&db, "CREATE TABLE claudecat_fleet_wake (host TEXT)");
    seed_settings_and_sleep(&db);
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let stdout = text(&o.stdout);
    assert!(
        stdout.contains("常開主機睡眠：alpha 閒置 15 分鐘會睡（sleep）"),
        "the sleep line stands without the wake table:\n{stdout}"
    );
    assert!(
        !stdout.contains("定時喚醒"),
        "no wake line is claimed: {stdout}"
    );
    let stderr = text(&o.stderr);
    let err: Vec<&str> = stderr.lines().collect();
    assert_eq!(err.len(), 1, "one line on stderr: {err:?}");
    assert!(err[0].contains("wake"), "{err:?}");
    // no `wake_timer` field either, while the row's `sleep` field stands
    let v = json_of_loose(&db.stub, &["fleet", "--json"]);
    let row = &v.as_array().unwrap()[0];
    assert!(row.get("wake_timer").is_none(), "{v}");
    assert!(row["sleep"].is_object(), "{v}");

    // sleep table unreadable: the wake line stands, no sleep line, one stderr line
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(&db, "CREATE TABLE claudecat_fleet_sleep (host TEXT)");
    exec(&db, claudecat::fleet_store::CREATE_WAKE_SQL);
    put_row(&db, "alpha", 10, Ok(status(5000, 0.5, 0)));
    let t = now();
    let at = |secs: u64| claudecat::fleet::rfc3339_utc(secs);
    exec(
        &db,
        "INSERT INTO claudecat_fleet_settings VALUES \
         ('always_on', '[\"alpha\"]', '2026-12-10T00:00:00Z'), \
         ('wake_timer:alpha', '{\"days\":[\"mon\",\"tue\",\"wed\",\"thu\",\"fri\"],\"from\":\"09:00\",\"to\":\"18:00\",\"every\":30}', '2026-12-10T00:00:00Z')",
    );
    exec(
        &db,
        &format!(
            "INSERT INTO claudecat_fleet_wake VALUES ('alpha', '{}', '{}', '計時器', '睡眠', '{}', '{}', NULL, 0)",
            at(t - 3600),
            at(t - 7200),
            at(t + 3600),
            at(t - 3500)
        ),
    );
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let stdout = text(&o.stdout);
    assert!(
        stdout.contains("定時喚醒：alpha 上次"),
        "the wake line stands without the sleep table:\n{stdout}"
    );
    assert!(
        !stdout.contains("常開主機睡眠"),
        "no sleep line is claimed: {stdout}"
    );
    let stderr = text(&o.stderr);
    let err: Vec<&str> = stderr.lines().collect();
    assert_eq!(err.len(), 1, "one line on stderr: {err:?}");
    assert!(err[0].contains("sleep"), "{err:?}");
}

/// One token of a Rust source: a string literal's content, or a word or punctuation mark of
/// the code. Comments and layout are gone, so no rule below depends on how a line is broken.
struct Token {
    text: String,
    string: bool,
    line: usize,
}

fn tokens(source: &str) -> Vec<Token> {
    let c: Vec<char> = source.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let (mut i, mut line, mut out) = (0, 1, Vec::new());
    while i < c.len() {
        let (from, start_line) = (i, line);
        let mut push = |text: String, string| {
            out.push(Token {
                text,
                string,
                line: start_line,
            })
        };
        // how many `#` open a raw string here (`r"`, `r#"`, `br"`), if one does
        let raw = (at(i) == 'r' || (at(i) == 'b' && at(i + 1) == 'r'))
            .then(|| {
                let open = i + if at(i) == 'b' { 2 } else { 1 };
                let hashes = (open..c.len()).take_while(|&j| c[j] == '#').count();
                (at(open + hashes) == '"').then_some((open + hashes + 1, hashes))
            })
            .flatten();
        if at(i) == '/' && at(i + 1) == '/' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if at(i) == '/' && at(i + 1) == '*' {
            let mut depth = 0;
            while i < c.len() {
                if at(i) == '/' && at(i + 1) == '*' {
                    (depth, i) = (depth + 1, i + 2);
                } else if at(i) == '*' && at(i + 1) == '/' {
                    (depth, i) = (depth - 1, i + 2);
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if let Some((body, hashes)) = raw {
            let mut j = body;
            while j < c.len() && !(c[j] == '"' && (1..=hashes).all(|k| at(j + k) == '#')) {
                j += 1;
            }
            push(c[body..j.min(c.len())].iter().collect(), true);
            i = j + 1 + hashes;
        } else if at(i) == '"' {
            let mut j = i + 1;
            while j < c.len() && c[j] != '"' {
                j += if c[j] == '\\' { 2 } else { 1 };
            }
            push(c[i + 1..j.min(c.len())].iter().collect(), true);
            i = j + 1;
        } else if at(i) == '\'' && (at(i + 1) == '\\' || at(i + 2) == '\'') {
            // a char literal (a lifetime has no closing quote): `'"'` opens no string
            i += if at(i + 1) == '\\' { 3 } else { 2 };
            while i < c.len() && c[i] != '\'' {
                i += 1;
            }
            i += 1;
        } else if word(at(i)) {
            while word(at(i)) {
                i += 1;
            }
            push(c[from..i].iter().collect(), false);
        } else {
            if !at(i).is_whitespace() {
                push(at(i).to_string(), false);
            }
            i += 1;
        }
        line += c[from..i.min(c.len())]
            .iter()
            .filter(|&&ch| ch == '\n')
            .count();
    }
    // a trailing comma is layout too: rustfmt writes one where it breaks a call
    let mut i = 1;
    while i < out.len() {
        let closes = !out[i].string && [")", "]", "}"].contains(&out[i].text.as_str());
        if closes && !out[i - 1].string && out[i - 1].text == "," {
            out.remove(i - 1);
        } else {
            i += 1;
        }
    }
    out
}

/// Every function with a body in `t`: its name and the tokens from `fn` to its closing brace.
fn functions(t: &[Token]) -> Vec<(&str, std::ops::Range<usize>)> {
    let is = |i: usize, s: &str| !t[i].string && t[i].text == s;
    let mut out = Vec::new();
    for i in 0..t.len().saturating_sub(1) {
        if !is(i, "fn")
            || !t[i + 1]
                .text
                .starts_with(|c: char| c.is_alphabetic() || c == '_')
        {
            continue;
        }
        let (mut nested, mut braces) = (0i32, 0i32);
        for j in i + 2..t.len() {
            if is(j, "(") || is(j, "[") {
                nested += 1;
            } else if is(j, ")") || is(j, "]") {
                nested -= 1;
            } else if is(j, "{") {
                braces += 1;
            } else if is(j, "}") {
                braces -= 1;
                if braces == 0 {
                    out.push((t[i + 1].text.as_str(), i..j + 1));
                    break;
                }
            } else if is(j, ";") && braces == 0 && nested == 0 {
                break;
            }
        }
    }
    out
}

/// Whether the code `needle` is in `hay`, however either of them is laid out.
fn has(hay: &[Token], needle: &str) -> bool {
    let needle = tokens(needle);
    hay.windows(needle.len()).any(|w| {
        w.iter()
            .zip(&needle)
            .all(|(a, b)| a.text == b.text && a.string == b.string)
    })
}

/// The functions that may name the binary, by file: one in each file that starts it.
const LAUNCH_HELPERS: [(&str, &str); 4] = [
    ("tests/fleet_cli_test.rs", "claudecat_command"),
    ("tests/gate_test.rs", "claudecat_command"),
    ("tests/gate_usage_test.rs", "cmd"),
    ("tests/v3_cli_test.rs", "claudecat"),
];

/// What in `source` (the file `path`) could start the binary with the machine's real cort or
/// with the background fleet push on, one `file:line: why` each. `CORT_BIN` may be pointed at
/// a fake cort file, but removing it outside a launch helper, or setting it to the bare name
/// `cort` (which looks the machine's real cort up on the PATH), is a violation. A key reached
/// through a variable is not chased: `cmd.env(key, v)` / `cmd.env_remove(key)` carrying such a
/// key (as `run_vars` does with its caller's pairs) is a deliberate act, not a slip of the kind
/// this scan exists to catch, so the scan says so here and leaves it.
fn launch_violations(path: &str, source: &str) -> Vec<String> {
    // built in pieces so that this file's scan does not find itself
    let binary = ["CARGO", "BIN"].join("_");
    let autopush = ["CLAUDECAT_FLEET", "AUTOPUSH"].join("_");
    let cort_bin = ["CORT", "BIN"].join("_");
    let off = format!(r#".env("{autopush}", "0")"#);
    let on = format!(r#".env("{autopush}", "1")"#);
    let cort_removed = format!(r#".env_remove("{cort_bin}")"#);
    let cort_bare = format!(r#".env("{cort_bin}", "cort")"#);
    let t = tokens(source);
    let all = functions(&t);
    let starts = tokens("Command::new(");
    // the innermost function around a token
    let around = |i: usize| {
        all.iter()
            .filter(|(_, r)| r.contains(&i))
            .min_by_key(|(_, r)| r.len())
    };
    let mut out = Vec::new();
    for (i, token) in t.iter().enumerate() {
        let (name, body) = match around(i) {
            Some((name, range)) => (*name, &t[range.clone()]),
            None => ("", &t[0..0]),
        };
        let helper = LAUNCH_HELPERS.contains(&(path, name));
        let mut bad = |why: &str| out.push(format!("{path}:{}: {why}", token.line));
        if token.string && token.text.contains(&binary) {
            if !helper {
                bad("names the binary outside its file's launch helper");
            } else if !has(body, r#".env("CORT_BIN","#) || !has(body, &off) {
                bad("a launch helper that does not set both CORT_BIN and the push off");
            } else if body
                .windows(starts.len())
                .filter(|w| {
                    w.iter()
                        .zip(&starts)
                        .all(|(a, b)| a.text == b.text && a.string == b.string)
                })
                .count()
                != 1
            {
                // the settings above are on the one command the helper builds; a second
                // start in it (named, or through its variable) would run without them
                bad("a launch helper that starts more than one command");
            }
        }
        if token.string && token.text.contains(&autopush) {
            // `.env(` before it and `, "0")` after it
            let call = &t[i.saturating_sub(3)..(i + 4).min(t.len())];
            let allowed = (helper && has(call, &off))
                || (path == "tests/fleet_cli_test.rs"
                    && name == "autopush_command"
                    && has(call, &on))
                || (path == "src/fleet_cmd.rs" && name == "maybe_push_background");
            if !allowed {
                bad("changes the background push setting outside the helpers");
            }
        }
        if token.string && token.text == cort_bin {
            // `.env_remove(` before it, or `.env(` before it and `, "cort")` after it
            let call = &t[i.saturating_sub(3)..(i + 4).min(t.len())];
            if !helper && has(call, &cort_removed) {
                bad("removes CORT_BIN outside a launch helper");
            }
            if has(call, &cort_bare) {
                bad("points CORT_BIN at the bare name \"cort\", back at the PATH");
            }
        }
        if !token.string && token.text == "env_clear" {
            bad("clears the environment, the push setting with it");
        }
        // the two readers of the path: an expected line of `gate install`, no launch, and the
        // launch of a copy, which has every setting of the helper's own command
        if !token.string
            && token.text == "get_program"
            && ![
                (
                    "tests/gate_test.rs",
                    "install_and_uninstall_forward_to_cort",
                ),
                ("tests/fleet_cli_test.rs", "command_of_a_copy"),
            ]
            .contains(&(path, name))
        {
            bad("takes the binary's path from a command, to start it without the helper");
        }
    }
    // the push may be on only against a stub, from a home of the test's own, and waited for
    for (name, range) in &all {
        let body = &t[range.clone()];
        let line = t[range.start].line;
        if *name == "autopush_command" {
            for value in [
                r#".env("CLAUDECAT_FLEET_URL", &s.url)"#,
                r#".env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")"#,
                r#".env("HOME", data)"#,
            ] {
                if !has(body, value) {
                    out.push(format!("{path}:{line}: autopush_command lacks `{value}`"));
                }
            }
        } else if has(body, "autopush_command(")
            && (!has(body, "run_to_the_end(")
                || has(body, r#""HOME""#)
                || has(body, r#""CLAUDECAT_FLEET_URL""#))
        {
            out.push(format!(
                "{path}:{line}: {name} must run autopush_command through run_to_the_end, on its stub and home"
            ));
        }
    }
    out
}

/// Every launch of the claudecat binary anywhere in `tests/` and `src/` goes through the one
/// helper of its file, which sets `CORT_BIN` to a fake cort (or to nothing there) and turns the
/// background fleet push off: a launch that bypasses it would read the real cort of the machine
/// running the tests, or push that machine's row to the shared database and leave a detached
/// `fleet push` behind. So only those helpers may name the binary at all -- a variable, a
/// constant or a split expression is a naming too. The push is turned on again in
/// `autopush_command` alone. `src/` has no helper: the only processes a `mod tests` re-executes
/// are test binaries (`current_exe`), never the claudecat CLI.
#[test]
fn every_binary_launch_goes_through_claudecat_command() {
    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect(&root.join("tests"), &mut files);
    collect(&root.join("src"), &mut files);
    files.sort();
    let mut bad = Vec::new();
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap();
        let shown = path.strip_prefix(root).unwrap().display().to_string();
        bad.extend(launch_violations(&shown, &source));
    }
    // a scan that sees nothing passes anything: each listed helper must be there to be seen
    for (file, name) in LAUNCH_HELPERS {
        let source = std::fs::read_to_string(root.join(file)).unwrap();
        let t = tokens(&source);
        let binary = ["CARGO", "BIN"].join("_");
        assert!(
            functions(&t).iter().any(|(n, r)| *n == name
                && t[r.clone()]
                    .iter()
                    .any(|k| k.string && k.text.contains(&binary))),
            "the scan finds no launch in {file} fn {name}"
        );
    }
    assert!(
        bad.is_empty(),
        "launches that can reach the real cort or start the real fleet push:\n{}",
        bad.join("\n")
    );
}

/// The scan names a launch however it is written, and is not satisfied by words near it.
#[test]
fn the_launch_scan_is_not_got_around_by_the_way_a_launch_is_written() {
    // `@BIN@` and `@PUSH@` stand for the two names, which this file may not spell
    let found = |path: &str, source: &str| {
        let source = source
            .replace("@BIN@", &["CARGO", "BIN", "EXE_claudecat"].join("_"))
            .replace("@PUSH@", &["CLAUDECAT_FLEET", "AUTOPUSH"].join("_"));
        launch_violations(path, &source)
            .iter()
            .map(|v| v.split(':').nth(1).unwrap().parse::<usize>().unwrap())
            .collect::<Vec<_>>()
    };
    let file = "tests/gate_test.rs";
    let good = "fn claudecat_command() -> Command {\n\
        let mut c = Command::new(env!(\"@BIN@\"));\n\
        c.env(\"CORT_BIN\", x).env(\n\"@PUSH@\",\n\"0\",\n);\n c\n}\n";
    assert_eq!(found(file, good), [0usize; 0]);
    // through a variable
    let by_variable = "fn t() {\nlet bin = env!(\"@BIN@\");\nCommand::new(bin);\n}\n";
    assert_eq!(found(file, by_variable), [2]);
    // a second start inside the helper itself, named or through its variable
    let two = "fn claudecat_command() {\nlet a = Command::new(env!(\"@BIN@\"));\nlet b = Command::new(env!(\"@BIN@\"));\na.env(\"CORT_BIN\", x).env(\"@PUSH@\", \"0\");\n}\n";
    assert_eq!(found(file, two), [2, 3], "{two}");
    let two_var = "fn claudecat_command() {\nlet bin = env!(\"@BIN@\");\nCommand::new(bin);\nCommand::new(bin).env(\"CORT_BIN\", x).env(\"@PUSH@\", \"0\");\n}\n";
    assert_eq!(found(file, two_var), [2], "{two_var}");
    // split over lines, and outside any function
    let split = "fn t() {\nCommand::new(\nenv!(\n\"@BIN@\"\n),\n);\n}\n";
    assert_eq!(found(file, split), [4]);
    assert_eq!(found(file, "const B: &str = env!(\"@BIN@\");\n"), [1]);
    // the name of a helper counts only in its own file, and src/ has none
    assert_eq!(found("src/x.rs", good), [2, 4]);
    // words near it are no setting: not a comment, not a string
    for near in [
        "// c.env(\"@PUSH@\", \"0\");",
        "let s = \"AUTOPUSH 0\";",
        "/* .env(\"@PUSH@\", \"0\") */ let q = '\"';",
    ] {
        let unset = format!(
            "fn claudecat_command() {{\n{near}\nCommand::new(env!(\"@BIN@\")).env(\"CORT_BIN\", x);\n}}\n"
        );
        assert_eq!(found(file, &unset), [3], "{near}");
    }
    // turned on again, removed, or cleared after the helper
    for after in [
        "c.env(\"@PUSH@\", \"1\");",
        "c.env_remove(\"@PUSH@\");",
        "c.env_clear();",
        "Command::new(c.get_program());",
    ] {
        let source = format!("fn t() {{\n{after}\n}}\n");
        assert_eq!(found(file, &source), [2], "{after}");
    }
    // `CORT_BIN` removed outside a helper, or pointed back at the PATH by its bare name --
    // the second even inside a helper: a helper that set it so would defeat itself
    let removed = "fn t() {\nc.env_remove(\"CORT_BIN\");\n}\n";
    assert_eq!(found(file, removed), [2], "{removed}");
    for bare in [
        "fn t() {\nc.env(\"CORT_BIN\", \"cort\");\n}\n",
        "fn claudecat_command() {\nc.env(\"CORT_BIN\", \"cort\");\n}\n",
    ] {
        assert_eq!(found(file, bare), [2], "{bare}");
    }
    // inside a helper, removing it is the helper's own business; a fake cort under any name
    // that is not the bare one is fine anywhere (a path, or a file called `no-cort`)
    let helper_removed = "fn claudecat_command() {\nc.env_remove(\"CORT_BIN\");\n}\n";
    assert_eq!(found(file, helper_removed), [0usize; 0]);
    let fake = "fn t() {\nc.env(\"CORT_BIN\", \"no-cort\");\n}\n";
    assert_eq!(found(file, fake), [0usize; 0]);
    // the push's own helper: the values count, not the words
    let own = "fn autopush_command(s: &Stub, data: &Path) {\n\
        c.env(\"@PUSH@\", \"1\")\n\
        .env(\"CLAUDECAT_FLEET_URL\", &s.url)\n\
        .env(\"CLAUDECAT_FLEET_TOKEN\", \"TOPSECRET-TOKEN\")\n\
        .env(\"HOME\", data);\n}\n";
    let here = "tests/fleet_cli_test.rs";
    assert_eq!(found(here, own), [0usize; 0]);
    let real_home = own.replace("\"HOME\", data", "\"HOME\", std::env::var(\"HOME\")");
    assert_eq!(found(here, &real_home), [1]);
    assert_eq!(
        found(here, "fn t() {\nautopush_command(&s, d).output();\n}\n"),
        [1]
    );
}

/// `CORT_BIN` naming a fake cort that answers `body`: the supervisor state a display run is
/// made under.
fn cort_answering(body: &str) -> (tempfile::TempDir, String) {
    let t = tempfile::tempdir().unwrap();
    let program = write_fake_cort(t.path(), body);
    let program = program.to_string_lossy().into_owned();
    (t, program)
}

#[test]
fn fleet_shows_the_supervisor_line_and_the_json_keeps_the_array_with_it_in_each_row() {
    use claudecat::fleet::rfc3339_utc;
    let s = stub(vec![db_row("nuc", 10, Ok(status(5000, 0.5, 1)))], 200);
    // AFK with a planned return: the line above the table, and the object in the JSON row
    let (since, until) = (rfc3339_utc(now() - 3600), rfc3339_utc(now() + 3600));
    let (_t, cort) = cort_answering(&format!(
        r#"{{"afk":true,"since":"{since}","until":"{until}","note":"away"}}"#
    ));
    let o = run_vars(&s, &[("CORT_BIN", Some(cort.as_str()))], &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let line = text(&o.stdout).lines().next().unwrap().to_owned();
    assert!(line.starts_with("監督：AFK，自 "), "{line}");
    assert!(line.contains("（預定 "), "{line}");
    assert!(line.ends_with("回）"), "{line}");
    let o = run_vars(
        &s,
        &[("CORT_BIN", Some(cort.as_str()))],
        &["fleet", "--json"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    // still the array of hosts every reader parses; the supervisor rides in the row
    let rows = v.as_array().expect("fleet --json is an array");
    assert_eq!(rows[0]["host"], "nuc");
    assert_eq!(
        rows[0]["supervisor"],
        json!({"state": "afk", "since": since, "until": until, "overdue": false})
    );
    // maybe_back_at: a hint on the line and in the JSON, but still afk
    let maybe = rfc3339_utc(now() - 60);
    let (_t, cort) = cort_answering(&format!(
        r#"{{"afk":true,"since":"{since}","until":"{until}","note":"away","maybe_back_at":"{maybe}","overdue":false}}"#
    ));
    let o = run_vars(&s, &[("CORT_BIN", Some(cort.as_str()))], &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let line = text(&o.stdout).lines().next().unwrap().to_owned();
    assert!(line.contains("回），"), "{line}");
    assert!(
        line.ends_with(" 有訊息，可能回來了（以 cort afk off 為準）"),
        "{line}"
    );
    let o = run_vars(
        &s,
        &[("CORT_BIN", Some(cort.as_str()))],
        &["fleet", "--json"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        v[0]["supervisor"],
        json!({"state": "afk", "since": since, "until": until, "overdue": false, "maybe_back_at": maybe})
    );
    // overdue: until already past while cort still says afk -- still afk, marked
    let (_t, cort) = cort_answering(&format!(
        r#"{{"afk":true,"since":"{}","until":"{}"}}"#,
        rfc3339_utc(now() - 7200),
        rfc3339_utc(now() - 60)
    ));
    let o = run_vars(&s, &[("CORT_BIN", Some(cort.as_str()))], &["fleet"]);
    let line = text(&o.stdout).lines().next().unwrap().to_owned();
    assert!(line.ends_with("回，已過）"), "{line}");
    let o = run_vars(
        &s,
        &[("CORT_BIN", Some(cort.as_str()))],
        &["fleet", "--json"],
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v[0]["supervisor"]["state"], "afk");
    assert_eq!(v[0]["supervisor"]["overdue"], true);
    // present: the plain line, and only the state in the JSON
    let o = run(&s, &["fleet"]);
    assert_eq!(text(&o.stdout).lines().next().unwrap(), "監督：在");
    let v = json_of(&s, &["fleet", "--json"]);
    assert_eq!(v[0]["supervisor"], json!({"state": "present"}));
    // unknown (a cort that is not there): said as unknown, never as present or absent
    let missing = cort_answering(r#"{}"#)
        .1
        .replace("fake-cort", "no-cort-here");
    let o = run_vars(&s, &[("CORT_BIN", Some(missing.as_str()))], &["fleet"]);
    let line = text(&o.stdout).lines().next().unwrap().to_owned();
    assert_eq!(line, "監督：不知道（cort not found）");
    let o = run_vars(
        &s,
        &[("CORT_BIN", Some(missing.as_str()))],
        &["fleet", "--json"],
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        v[0]["supervisor"],
        json!({"state": "unknown", "reason": "cort not found"})
    );
}

#[test]
fn fleet_sessions_shows_the_supervisor_line_and_the_json_keeps_the_array_with_it_in_each_row() {
    let db = sqlited();
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "nuc", "a", "--dir", "/srv/a", "--name", "n",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let (_t, cort) = cort_answering(r#"{"afk":false}"#);
    let o = run_vars(
        &db.stub,
        &[("CORT_BIN", Some(cort.as_str()))],
        &["fleet", "sessions"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout).lines().next().unwrap(), "監督：在");
    let o = run_vars(
        &db.stub,
        &[("CORT_BIN", Some(cort.as_str()))],
        &["fleet", "sessions", "--json"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let rows = v.as_array().expect("sessions --json is an array");
    assert_eq!(rows.len(), 1, "{v}");
    assert_eq!(rows[0]["supervisor"], json!({"state": "present"}));

    // AFK with a valid `maybe_back_at`: the hint on the supervisor line of the table,
    // and `maybe_back_at` in each row of the JSON, still `"state":"afk"`
    use claudecat::fleet::rfc3339_utc;
    let (since, until) = (rfc3339_utc(now() - 3600), rfc3339_utc(now() + 3600));
    let maybe = rfc3339_utc(now() - 60);
    let (_t, cort) = cort_answering(&format!(
        r#"{{"afk":true,"since":"{since}","until":"{until}","note":"away","maybe_back_at":"{maybe}","overdue":false}}"#
    ));
    let o = run_vars(
        &db.stub,
        &[("CORT_BIN", Some(cort.as_str()))],
        &["fleet", "sessions"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let line = text(&o.stdout).lines().next().unwrap().to_owned();
    assert!(line.starts_with("監督：AFK，自 "), "{line}");
    assert!(line.contains("回），"), "{line}");
    assert!(
        line.ends_with(" 有訊息，可能回來了（以 cort afk off 為準）"),
        "{line}"
    );
    let o = run_vars(
        &db.stub,
        &[("CORT_BIN", Some(cort.as_str()))],
        &["fleet", "sessions", "--json"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let rows = v.as_array().expect("sessions --json is an array");
    assert_eq!(rows.len(), 1, "{v}");
    assert_eq!(
        rows[0]["supervisor"],
        json!({"state": "afk", "since": since, "until": until, "overdue": false, "maybe_back_at": maybe})
    );
    for row in rows {
        assert_eq!(row["supervisor"]["state"], "afk");
        assert_eq!(row["supervisor"]["maybe_back_at"], maybe);
    }
}

/// Off WSL, `fleet wsl-keepalive` starts cort only for `install` without `--print`
/// (which reads the state before the WSL check): `rm`, `install --print` and
/// `status` never start cort here, because `status` exits 2 before it can tell
/// whether its report would need a person (a recording fake cort proves it, and
/// the plain `install` at the end proves the recording works). On WSL a `status`
/// that needs a person does read the state once, for its AFK line; the lib
/// counting test (`only_install_and_a_status_needing_a_person_read_the_supervisor_state`
/// in `fleet_wsl`) pins that rule on every machine, and the AFK-tail test there
/// pins the line itself. Run only off WSL: on WSL these commands go on to talk
/// to Windows through PowerShell, which a test must not do.
#[test]
fn wsl_keepalive_off_wsl_starts_cort_only_for_install_without_print() {
    if std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let marker = t.path().join("cort-ran");
    let cort = t.path().join("recording-cort");
    std::fs::write(
        &cort,
        format!(
            "#!/bin/sh\nprintf ran >> '{}'\nprintf '%s' '{{\"afk\":false}}'\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cort, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run_wsl = |args: &[&str]| {
        claudecat_command(t.path())
            .env("CORT_BIN", &cort)
            .env_remove("WSL_DISTRO_NAME")
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["fleet", "wsl-keepalive", "status"][..],
        &["fleet", "wsl-keepalive", "rm"],
        &["fleet", "wsl-keepalive", "rm", "--print"],
        &["fleet", "wsl-keepalive", "install", "--print"],
    ] {
        let o = run_wsl(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", text(&o.stderr));
        assert!(
            !marker.exists(),
            "{args:?} started cort: {:?}",
            std::fs::read_to_string(&marker)
        );
    }
    // install without --print uses the state even here (it reads before the WSL
    // check, then exits 2)
    let o = run_wsl(&["fleet", "wsl-keepalive", "install"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o.stderr));
    assert!(marker.exists(), "install without --print did not read cort");
}

/// `fleet --json` is what a coordinator reads by program: the capacity of each host in figures
/// every build reports the same way, and no slot count from any build. Who runs is two figures,
/// `holders` (the `gate run` registrations: one job each, whatever the number of compilers it has
/// running) and `compiling` (the compiler processes).
#[test]
fn fleet_json_reports_the_capacity_of_each_host_and_no_slot_count() {
    let mut gpu = new_status(0.5, 9000, 16.0, &["memory"]);
    gpu["holders"] = json!([
        {"pid": 1, "kind": "build", "command": ["cargo", "test"], "started_at": 1},
        {"pid": 2, "kind": "other", "command": ["sleep", "1"], "started_at": 1},
    ]);
    gpu["compiling"] = json!([
        {"pid": 3, "name": "rustc", "cwd": "/x"},
        {"pid": 4, "name": "rustc", "cwd": "/x"},
        {"pid": 5, "name": "rustc", "cwd": "/x"},
    ]);
    let s = stub(
        vec![
            db_row("gpu", 10, Ok(gpu)),
            db_row("nuc", 10, Ok(status(5000, 0.5, 1))),
        ],
        200,
    );
    let v = json_of(&s, &["fleet", "--json"]);
    let gpu = &v[0];
    assert_eq!(
        sorted_keys(gpu),
        [
            "age_secs",
            "blocked",
            "build",
            "compiling",
            "cpus",
            "holders",
            "host",
            "load_1m",
            "load_headroom",
            "max_load",
            "mem_available_mb",
            "mem_headroom_mb",
            "mem_total_mb",
            "os",
            "sessions_busy",
            "sessions_total",
            "sessions_unsupported",
            "state",
            "supervisor",
            "updated_at",
            "warming",
        ],
        "{gpu}"
    );
    for (key, value) in [
        ("cpus", json!(6)),
        ("mem_total_mb", json!(8000)),
        ("load_1m", json!(0.5)),
        ("max_load", json!(16.0)),
        ("load_headroom", json!(15.5)),
        ("mem_available_mb", json!(9000)),
        ("mem_headroom_mb", json!(9000)),
        ("blocked", json!(["memory"])),
        ("warming", json!(0)),
        ("holders", json!(2)),
        ("compiling", json!(3)),
    ] {
        assert_eq!(gpu[key], value, "{key}");
    }
    assert!(gpu.get("running").is_none(), "one figure is gone: {gpu}");
    // An old row is judged on its top-level figures; it tells nothing of what it never reported
    // (capacity, holders), and what compilers it had running.
    let nuc = &v[1];
    for (key, value) in [
        ("cpus", json!(6)),
        ("mem_total_mb", json!(8000)),
        ("load_headroom", json!(5.5)),
        ("mem_headroom_mb", json!(5000)),
        ("blocked", json!([])),
        ("warming", Value::Null),
        ("holders", Value::Null),
        ("compiling", json!(0)),
    ] {
        assert_eq!(nuc[key], value, "{key}");
    }
    assert!(!v.to_string().contains("slot"), "{v}");
}

/// A machine past the IDLE threshold has stopped reporting: whether anything runs on it now is
/// not to be known, though two holders and a compiler were running when it last said. The JSON
/// says null and the table a dash; neither claims 0.
#[test]
fn an_idle_machine_does_not_report_that_nothing_runs() {
    let mut quiet = new_status(0.5, 9000, 6.0, &[]);
    quiet["holders"] = json!([
        {"pid": 1, "kind": "build", "command": ["cargo", "test"], "started_at": 1},
        {"pid": 2, "kind": "other", "command": ["sleep", "1"], "started_at": 1},
    ]);
    quiet["compiling"] = json!([{"pid": 3, "name": "rustc", "cwd": "/x"}]);
    let s = stub(vec![db_row("quiet", 600, Ok(quiet))], 200);
    let v = json_of(&s, &["fleet", "--json"]);
    assert_eq!(v[0]["state"], "idle");
    assert_eq!(
        (v[0]["holders"].clone(), v[0]["compiling"].clone()),
        (Value::Null, Value::Null),
        "{}",
        v[0]
    );
    assert!(v[0].get("running").is_none(), "{}", v[0]);
    let o = run(&s, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let cells: Vec<&str> = out.lines().nth(2).unwrap().split_whitespace().collect();
    assert_eq!(cells[..3], ["quiet", "-", "IDLE"], "{out}");
    assert_eq!(cells[11..13], ["-", "-"], "{out}");
}

/// The reservations of a row are kept until the reporting machine's own warm-up window has
/// passed -- `capacity.warmup_secs` -- and not the default: a machine set to 600 s is still read
/// with them at 100 s, where a row that names 60 s, or says nothing of the window, is not.
#[test]
fn a_row_keeps_its_reservations_for_the_reporting_machines_warm_up_window() {
    let booked = |warmup: Option<u64>| {
        let mut st = reserved(new_status(0.5, 4000, 6.0, &[]), 4096, 1);
        if let Some(warmup) = warmup {
            st["capacity"]["warmup_secs"] = warmup.into();
        }
        st
    };
    let s = stub(
        vec![
            db_row("long", 100, Ok(booked(Some(600)))),
            db_row("short", 100, Ok(booked(Some(60)))),
            db_row("unsaid", 100, Ok(booked(None))),
        ],
        200,
    );
    let v = json_of(&s, &["fleet", "--json"]);
    let row = |host: &str| {
        v.as_array()
            .unwrap()
            .iter()
            .find(|r| r["host"] == host)
            .unwrap()
    };
    // 4000 MB available, 4096 of them reserved: nothing is left, and a run is warming up.
    let long = row("long");
    assert_eq!(
        (long["mem_headroom_mb"].clone(), long["warming"].clone()),
        (json!(0), json!(1)),
        "{long}"
    );
    for host in ["short", "unsaid"] {
        let r = row(host);
        assert_eq!(
            (r["mem_headroom_mb"].clone(), r["warming"].clone()),
            (json!(4000), json!(0)),
            "{host}: {r}"
        );
    }
    // Picked on what is left: a job needing all 4000 MB fits the two whose window has passed.
    assert_eq!(
        hosts(&json_of(
            &s,
            &["fleet", "pick", "--need-mb", "4000", "--json"]
        )),
        ["short", "unsaid"]
    );
}

#[test]
fn fleet_table_marks_idle_and_unknown() {
    let s = stub(
        vec![
            db_row("old", 600, Ok(status(9000, 0.25, 0))),
            db_row("mac", 10, Err("x".into())),
        ],
        200,
    );
    let o = run(&s, &["fleet"]);
    let out = text(&o.stdout);
    assert!(out.lines().nth(1).unwrap().starts_with("HOST"), "{out}");
    assert!(
        out.lines()
            .any(|l| l.starts_with("old") && l.contains("IDLE") && l.contains("8.8*")),
        "{out}"
    );
    assert!(
        out.lines()
            .any(|l| l.starts_with("mac") && l.contains("UNKNOWN")),
        "{out}"
    );
}

/// One row per host with what the machine has and what is left of it. A row of an old build is
/// read on its top-level figures and shows a dash for what that build never reported.
#[test]
fn fleet_table_lists_the_capacity_of_every_kind_of_row() {
    let mut gpu = new_status(0.5, 9000, 16.0, &["memory"]);
    gpu["holders"] = json!([
        {"pid": 1, "kind": "build", "command": ["cargo", "test"], "started_at": 1},
        {"pid": 2, "kind": "other", "command": ["sleep", "1"], "started_at": 1},
    ]);
    gpu["compiling"] = json!([{"pid": 3, "name": "rustc", "cwd": "/x"}]);
    gpu["capacity"]["warming"] = 3.into();
    let s = stub(
        vec![
            db_row("gpu", 10, Ok(gpu)),
            db_row("nuc", 10, Ok(status(5000, 0.5, 1))),
            db_row("old", 600, Ok(status(9000, 0.25, 0))),
            db_row("mac", 10, Err("x".into())),
        ],
        200,
    );
    let o = run(&s, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<Vec<&str>> = out
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(lines[0], ["\u{76e3}\u{7763}\u{ff1a}\u{5728}"], "{out}");
    assert_eq!(
        lines[1],
        [
            "HOST", "NICK", "STATE", "AGE", "CPUS", "MEM_GB", "LOAD", "HEADROOM", "FREE_GB",
            "BLOCKED", "WARM", "RUN", "COMP", "SESS", "MISS", "NORC", "BUILD",
        ],
        "{out}"
    );
    // Every row here was made by this binary, so tells the commit it was built from.
    let b = claudecat::fleet_view::short_build(Some(claudecat::BUILD_COMMIT));
    let b = b.as_str();
    // The age is 10s or 11s, by when the clock last turned over: not what this is about.
    let row = |i: usize| {
        let mut cells = lines[i + 1].clone();
        cells.remove(3);
        cells
    };
    // A build with capacity: headroom after the reservations (none here), who is warming up, the
    // two `gate run` holders and the one compiler, each to its own column.
    assert_eq!(
        row(1),
        [
            "gpu",
            "-",
            "ok",
            "6",
            "7.8",
            "0.50/16.00",
            "15.50",
            "8.8",
            "memory",
            "3",
            "2",
            "1",
            "0",
            "-",
            "-",
            b
        ],
        "{out}"
    );
    // A build that still counted slots: CPU, memory, load and what is left of them from its
    // top-level figures; a dash for what it never reported (capacity, holders), and its compilers,
    // none here.
    assert_eq!(
        row(2),
        [
            "nuc",
            "-",
            "ok",
            "6",
            "7.8",
            "0.50/6.00",
            "5.50",
            "4.9",
            "-",
            "-",
            "-",
            "0",
            "0",
            "-",
            "-",
            b
        ],
        "{out}"
    );
    // The same row when old: the last reported figures, marked as such.
    assert_eq!(
        row(3),
        [
            "old",
            "-",
            "IDLE",
            "6",
            "7.8",
            "0.25/6.00*",
            "5.75*",
            "8.8*",
            "-",
            "-",
            "-",
            "-",
            "0*",
            "-",
            "-",
            b,
        ],
        "{out}"
    );
    assert_eq!(
        row(4),
        ["mac", "-", "UNKNOWN", "-", "-", "-", "-", "-", "-", "-", "-", "-", "0", "-", "-", b],
        "{out}"
    );
    assert!(lines[6][0].starts_with('*'), "{out}");
}

/// Most load headroom first, then most memory. A row of any build counts, an IDLE one too with its
/// figures flagged old, and an unreadable one never. No host is recorded in the hosts table and
/// none is this machine, so each is `no-route`: kept and marked, and with none reachable the
/// order is the one the headrooms give.
#[test]
fn pick_json_orders_by_load_headroom_includes_idle_and_skips_unknown() {
    let s = stub(
        vec![
            db_row("small", 60, Ok(status(2000, 0.25, 0))),
            db_row("big", 60, Ok(status(9000, 0.25, 2))),
            db_row("full", 60, Ok(status(30000, 0.0, 3))),
            db_row("old", 600, Ok(status(40000, 0.0, 0))),
            db_row("mac", 600, Err("x".into())),
        ],
        200,
    );
    let v = json_of(&s, &["fleet", "pick", "--json"]);
    assert_eq!(hosts(&v), ["old", "full", "big", "small"]);
    assert_eq!(v[0]["idle"], true);
    assert_eq!(v[1]["idle"], false);
    // Per host: what is left of its load and memory, the totals they are a share of, why it
    // would be blocked (never, or it would not be listed), how old its report is, and whether
    // it can be reached. The ages are 60 s and 600 s give or take the second the run takes;
    // nothing here is stale under the default 120 minutes.
    assert_eq!(v[0]["stale"], false);
    assert_eq!(v[0]["route"], false);
    let age = v[0]["age_secs"].as_u64().unwrap();
    assert!((600..=660).contains(&age), "{age}");
    let age = v[1]["age_secs"].as_u64().unwrap();
    assert!((60..=90).contains(&age), "{age}");
    assert_eq!(
        sorted_keys(&v[1]),
        [
            "age_secs",
            "blocked",
            "caps",
            "checkouts_known",
            "cpus",
            "host",
            "idle",
            "load_1m",
            "load_headroom",
            "max_load",
            "mem_headroom_mb",
            "mem_total_mb",
            "route",
            "stale",
        ],
        "{}",
        v[1]
    );
    let full = &v[1];
    for (key, value) in [
        ("load_headroom", json!(6.0)),
        ("mem_headroom_mb", json!(30000)),
        ("cpus", json!(6)),
        ("mem_total_mb", json!(8000)),
        ("load_1m", json!(0.0)),
        ("max_load", json!(6.0)),
        ("blocked", json!([])),
        ("route", json!(false)),
        ("stale", json!(false)),
    ] {
        assert_eq!(full[key], value, "{key}");
    }
    assert!(!v.to_string().contains("slot"), "{v}");
    // The same in text, one line per host, best first: the age after the figures it is the age
    // of, then the `no-route` mark.
    let o = run(&s, &["fleet", "pick"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        [
            "old load_headroom=6.00 mem_headroom_mb=40000 load=0.00/6.00 age=10m no-route",
            "full load_headroom=6.00 mem_headroom_mb=30000 load=0.00/6.00 age=1m no-route",
            "big load_headroom=5.75 mem_headroom_mb=9000 load=0.25/6.00 age=1m no-route",
            "small load_headroom=5.75 mem_headroom_mb=2000 load=0.25/6.00 age=1m no-route",
        ]
    );
}

#[test]
fn pick_with_no_room_exits_1_with_a_reason() {
    let s = stub(
        vec![
            db_row("over", 10, Ok(status(30000, 6.5, 0))),
            db_row("blocked", 10, Ok(new_status(0.5, 30000, 6.0, &["memory"]))),
        ],
        200,
    );
    let o = run(&s, &["fleet", "pick"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet pick: no eligible host (every host is unknown, blocked, or has less memory or load headroom than asked for)"
    );
    // The same when the only host has room, only not as much as asked.
    let s = stub(
        vec![db_row("small", 10, Ok(new_status(0.5, 2000, 6.0, &[])))],
        200,
    );
    let o = run(
        &s,
        &["fleet", "pick", "--need-mb", "4000", "--need-load", "8"],
    );
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet pick: no eligible host (every host is unknown, blocked, or has less memory or load headroom than asked for)"
    );
}

/// Slots are nobody's criterion: a row of a build that still counts them is picked like any other,
/// whatever it says about them.
#[test]
fn pick_lists_an_old_row_whose_slots_are_all_used() {
    let s = stub(vec![db_row("full", 10, Ok(status(30000, 0.0, 3)))], 200);
    let v = json_of(&s, &["fleet", "pick", "--json"]);
    assert_eq!(hosts(&v), ["full"]);
    assert_eq!(v[0]["load_headroom"], 6.0);
    assert_eq!(v[0]["mem_headroom_mb"], 30000);
}

/// `--need-mb` and `--need-load` keep only the hosts with that much memory headroom and that much
/// load headroom, each on its own and together.
#[test]
fn pick_need_mb_and_need_load_keep_only_hosts_with_room() {
    let s = stub(
        vec![
            // 5.0 cores, 9000 MB
            db_row("roomy", 10, Ok(new_status(1.0, 9000, 6.0, &[]))),
            // 1.5 cores, 20000 MB
            db_row("tight-load", 10, Ok(new_status(4.5, 20000, 6.0, &[]))),
            // 5.5 cores, 2000 MB
            db_row("tight-mem", 10, Ok(new_status(0.5, 2000, 6.0, &[]))),
            // 2.0 cores, 4000 MB
            db_row("exact", 10, Ok(new_status(4.0, 4000, 6.0, &[]))),
            db_row("blocked", 10, Ok(new_status(0.5, 30000, 6.0, &["memory"]))),
        ],
        200,
    );
    assert_eq!(
        hosts(&json_of(&s, &["fleet", "pick", "--json"])),
        ["tight-mem", "roomy", "exact", "tight-load"]
    );
    assert_eq!(
        hosts(&json_of(
            &s,
            &["fleet", "pick", "--need-mb", "4000", "--json"]
        )),
        ["roomy", "exact", "tight-load"]
    );
    assert_eq!(
        hosts(&json_of(
            &s,
            &["fleet", "pick", "--need-load", "2", "--json"]
        )),
        ["tight-mem", "roomy", "exact"]
    );
    assert_eq!(
        hosts(&json_of(
            &s,
            &[
                "fleet",
                "pick",
                "--need-mb",
                "4000",
                "--need-load",
                "2",
                "--json"
            ]
        )),
        ["roomy", "exact"]
    );
}

/// `--kind` stays for one version. It sets the needs of its runs (gradle: 3072 MB and 1 core;
/// other: 1024 MB and no load), `--need-mb` and `--need-load` override them one by one, and it
/// says on stderr, in one line, which flags replace it -- naming the needs in effect (see the
/// next test for what that means where a flag overrides).
#[test]
fn pick_kind_sets_the_needs_says_it_is_deprecated_and_yields_to_the_new_flags() {
    let s = stub(
        vec![
            // 1.0 cores, 4000 MB
            db_row("gradle-sized", 10, Ok(new_status(5.0, 4000, 6.0, &[]))),
            // 0.5 cores, 2000 MB
            db_row("other-sized", 10, Ok(new_status(5.5, 2000, 6.0, &[]))),
            // 0.5 cores, 4000 MB
            db_row("wide-but-loaded", 10, Ok(new_status(5.5, 4000, 6.0, &[]))),
            // 0.5 cores, 500 MB
            db_row("tiny", 10, Ok(new_status(5.5, 500, 6.0, &[]))),
        ],
        200,
    );
    let pick = |args: &[&str]| {
        let o = run(&s, args);
        let stderr: Vec<String> = text(&o.stderr).lines().map(str::to_owned).collect();
        // With no eligible host there is no stdout: the list is empty then.
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| json!([]));
        (o.status.code(), stderr, hosts(&v).join(","))
    };
    let notice = |mb: &str, load: &str| {
        format!("fleet pick: --kind is deprecated and will be removed in the next version; use --need-mb {mb} --need-load {load} instead")
    };
    assert_eq!(
        pick(&["fleet", "pick", "--kind", "gradle", "--json"]),
        (
            Some(0),
            vec![notice("3072", "1")],
            "gradle-sized".to_owned()
        )
    );
    assert_eq!(
        pick(&["fleet", "pick", "--kind", "other", "--json"]),
        (
            Some(0),
            vec![notice("1024", "0")],
            "gradle-sized,wide-but-loaded,other-sized".to_owned()
        )
    );
    // An explicit need wins over the kind's; the other need stays the kind's. The notice names
    // the needs in effect, so following it changes nothing.
    assert_eq!(
        pick(&[
            "fleet",
            "pick",
            "--kind",
            "gradle",
            "--need-load",
            "0.5",
            "--json"
        ]),
        (
            Some(0),
            vec![notice("3072", "0.5")],
            "gradle-sized,wide-but-loaded".to_owned()
        )
    );
    assert_eq!(
        pick(&[
            "fleet",
            "pick",
            "--kind",
            "other",
            "--need-mb",
            "2500",
            "--json"
        ]),
        (
            Some(0),
            vec![notice("2500", "0")],
            "gradle-sized,wide-but-loaded".to_owned()
        )
    );
    // With no host left, the deprecation is still the only other line.
    assert_eq!(
        pick(&["fleet", "pick", "--kind", "other", "--need-mb", "2500", "--need-load", "2", "--json"]),
        (
            Some(1),
            vec![
                notice("2500", "2"),
                "fleet pick: no eligible host (every host is unknown, blocked, or has less memory or load headroom than asked for)".to_owned(),
            ],
            String::new()
        )
    );
    // The same needs spelled out say nothing.
    assert_eq!(
        pick(&[
            "fleet",
            "pick",
            "--need-mb",
            "3072",
            "--need-load",
            "1",
            "--json"
        ]),
        (Some(0), vec![], "gradle-sized".to_owned())
    );
}

/// The `--kind` notice names the needs in effect, not the kind's defaults: where `--need-mb` or
/// `--need-load` is given, its value is the one in the notice. One that named the defaults would
/// send the reader to a command that asks for something else.
#[test]
fn pick_kind_notice_names_the_needs_in_effect_not_the_kinds_defaults() {
    // 5.5 cores, 16384 MB: every need below fits.
    let s = stub(
        vec![db_row("huge", 10, Ok(new_status(0.5, 16384, 6.0, &[])))],
        200,
    );
    let noticed = |args: &[&str]| {
        let o = run(&s, args);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        assert_eq!(
            hosts(&serde_json::from_slice::<Value>(&o.stdout).unwrap()),
            ["huge"]
        );
        text(&o.stderr)
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        noticed(&[
            "fleet",
            "pick",
            "--kind",
            "gradle",
            "--need-mb",
            "8192",
            "--json"
        ]),
        ["fleet pick: --kind is deprecated and will be removed in the next version; use --need-mb 8192 --need-load 1 instead"]
    );
    assert_eq!(
        noticed(&[
            "fleet",
            "pick",
            "--kind",
            "gradle",
            "--need-mb",
            "8192",
            "--need-load",
            "2",
            "--json"
        ]),
        ["fleet pick: --kind is deprecated and will be removed in the next version; use --need-mb 8192 --need-load 2 instead"]
    );
    assert_eq!(
        noticed(&[
            "fleet",
            "pick",
            "--kind",
            "other",
            "--need-load",
            "3",
            "--json"
        ]),
        ["fleet pick: --kind is deprecated and will be removed in the next version; use --need-mb 1024 --need-load 3 instead"]
    );
    // The notice asks for exactly what the command did: a host one MB short of it is not listed.
    let t = stub(
        vec![db_row("short", 10, Ok(new_status(0.5, 8191, 6.0, &[])))],
        200,
    );
    let o = run(
        &t,
        &[
            "fleet",
            "pick",
            "--kind",
            "gradle",
            "--need-mb",
            "8192",
            "--json",
        ],
    );
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stdout).is_empty(), "{}", text(&o.stdout));
}

/// A blocked machine is not picked, whatever its memory. One whose memory the reservations have
/// used up is not either while its report is fresh -- `blocked` does not say so, the machine
/// figures it for a run that needs nothing -- and is once the report is older than the warm-up
/// window: the reservations are over by then.
#[test]
fn pick_skips_blocked_machines_and_reserved_memory_only_while_the_report_is_fresh() {
    let s = stub(
        vec![
            db_row("small", 10, Ok(new_status(0.5, 9000, 6.0, &[]))),
            db_row(
                "blocked-load",
                10,
                Ok(new_status(0.5, 50000, 6.0, &["load"])),
            ),
            db_row("big", 10, Ok(new_status(0.5, 20000, 6.0, &[]))),
            db_row(
                "blocked-memory",
                10,
                Ok(new_status(0.5, 30000, 6.0, &["memory"])),
            ),
            db_row(
                "used-up",
                10,
                Ok(reserved(new_status(0.5, 4000, 6.0, &[]), 4096, 1)),
            ),
            db_row(
                "room",
                10,
                Ok(reserved(new_status(0.5, 4000, 6.0, &[]), 0, 0)),
            ),
        ],
        200,
    );
    for kind in ["gradle", "other"] {
        let o = run(&s, &["fleet", "pick", "--kind", kind, "--json"]);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(hosts(&v), ["big", "small", "room"], "{kind}");
        assert_eq!(v[2]["mem_headroom_mb"], 4000);
    }
    let v = json_of(&s, &["fleet", "--json"]);
    let used_up = v
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["host"] == "used-up")
        .unwrap();
    assert_eq!(used_up["blocked"], json!([]));
    assert_eq!(used_up["mem_available_mb"], 4000);
    assert_eq!(used_up["mem_headroom_mb"], 0);

    // The same machine, reported 100 s ago: nothing is reserved any more, so all 4000 MB are
    // the run's, and nothing is warming up.
    let s = stub(
        vec![db_row(
            "used-up",
            100,
            Ok(reserved(new_status(0.5, 4000, 6.0, &[]), 4096, 1)),
        )],
        200,
    );
    let o = run(&s, &["fleet", "pick", "--kind", "gradle", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(hosts(&v), ["used-up"]);
    assert_eq!(v[0]["mem_headroom_mb"], 4000);
    let v = json_of(&s, &["fleet", "--json"]);
    assert_eq!(v[0]["mem_headroom_mb"], 4000);
    assert_eq!(v[0]["load_headroom"], 5.5);
    assert_eq!(v[0]["warming"], 0);
}

/// A machine that reports neither capacity nor slots is judged on its top-level figures: all the
/// memory it has available is the run's, and 2000 MB is less than a Gradle run needs and more
/// than one of the other kind.
#[test]
fn pick_needs_a_pools_worth_of_memory_from_a_machine_that_reports_no_capacity() {
    let mut old = new_status(0.5, 2000, 6.0, &[]);
    old.as_object_mut().unwrap().remove("capacity");
    let s = stub(vec![db_row("old", 10, Ok(old))], 200);
    let o = run(&s, &["fleet", "pick", "--kind", "gradle", "--json"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert_eq!(
        text(&o.stderr).lines().last(),
        Some("fleet pick: no eligible host (every host is unknown, blocked, or has less memory or load headroom than asked for)")
    );
    let o = run(&s, &["fleet", "pick", "--kind", "other", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(hosts(&v), ["old"]);
    assert_eq!(v[0]["mem_headroom_mb"], 2000);
    assert_eq!(v[0]["load_headroom"], 5.5);
}

/// A `claudecat_fleet` row for `host`, `age` seconds old with `st`, as a machine pushed it.
fn put_row(db: &Sqlited, host: &str, age: u64, st: Result<Value, String>) {
    let row = db_row(host, age, st);
    let v = |i: usize| row[i]["value"].as_str().unwrap().to_owned();
    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO claudecat_fleet (host, updated_at, payload) VALUES (?, ?, ?)",
            rusqlite::params![v(0), v(1), v(2)],
        )
        .unwrap();
}

/// A host with no usable row in `claudecat_fleet_hosts` that is not this machine is `no-route`:
/// kept by default but listed last and marked, in the JSON and in the text; `--routable` leaves
/// it out. This machine needs no row of its own.
#[test]
fn pick_marks_a_host_with_no_route_and_lists_it_last() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    // 5.5 cores; 5.75 cores; 6.0 cores, so the no-route host would lead by headroom.
    put_row(&db, "rowed", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    put_row(&db, "lost", 60, Ok(new_status(0.25, 2000, 6.0, &[])));
    put_row(&db, &this_host(), 60, Ok(new_status(0.0, 500, 6.0, &[])));
    let o = run(
        &db.stub,
        &["fleet", "hosts", "set", "rowed", "u@100.69.52.22:2222"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v = json_of(&db.stub, &["fleet", "pick", "--json"]);
    // Reachable and fresh first -- this machine with no row of its own among them -- then the
    // no-route host, whatever its headroom.
    assert_eq!(hosts(&v), [this_host().as_str(), "rowed", "lost"]);
    assert_eq!(v[0]["route"], true);
    assert_eq!(v[1]["route"], true);
    assert_eq!(v[2]["route"], false);
    let o = run(&db.stub, &["fleet", "pick"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        !lines[0].contains("no-route") && !lines[1].contains("no-route"),
        "{lines:?}"
    );
    assert!(
        lines[2].starts_with("lost load_headroom=5.75 mem_headroom_mb=2000 load=0.25/6.00 age="),
        "{lines:?}"
    );
    assert!(lines[2].ends_with(" no-route"), "{lines:?}");
    let v = json_of(&db.stub, &["fleet", "pick", "--routable", "--json"]);
    assert_eq!(hosts(&v), [this_host().as_str(), "rowed"]);
}

/// A denied `gate check` or `gate run` names the machines that have room and can be reached, from
/// what they last reported, and says it where that cannot be read. One that may start asks nothing.
#[test]
fn a_gate_denial_names_the_machines_with_room() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    let room = |load: f64| Ok(new_status(load, 9000, 6.0, &[]));
    put_row(&db, "roomy", 60, room(0.5));
    put_row(&db, "no-route", 60, room(0.0));
    put_row(&db, "silent", 7200, room(0.0));
    put_row(&db, "busy", 60, Ok(new_status(6.5, 9000, 6.0, &["load"])));
    put_row(&db, &this_host(), 60, room(0.0));
    for host in ["roomy", "silent", "busy"] {
        let o = run(&db.stub, &["fleet", "hosts", "set", host, "u@100.69.52.22"]);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    }
    let gate = |db: &Sqlited, max_load: &str, args: &[&str]| {
        run_vars(&db.stub, &[("CLAUDECAT_MAX_LOAD", Some(max_load))], args)
    };
    let check = ["gate", "check", "--kind", "test"];
    for args in [&check[..], &["gate", "run", "--kind", "test", "--", "true"]] {
        let o = gate(&db, "0.000001", args);
        assert_eq!(o.status.code(), Some(75), "{}", text(&o.stderr));
        let err = text(&o.stderr);
        assert!(err.starts_with("gate denied (load"), "{err}");
        let line = err.lines().last().unwrap();
        assert!(
            line.starts_with("gate: room elsewhere, as last reported: roomy (5.5 cores, 9000 MB, ")
                && line.ends_with(" ago)"),
            "{err}"
        );
    }

    let o = gate(&db, "100000", &check);
    assert_eq!((o.status.code(), text(&o.stderr).as_str()), (Some(0), ""));

    let db = faulty(|_, sql| {
        sql.contains("claudecat_fleet_hosts")
            .then(|| "the table is locked".to_owned())
    });
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    let o = gate(&db, "0.000001", &check);
    assert_eq!(o.status.code(), Some(75));
    assert_eq!(
        text(&o.stderr).lines().last(),
        Some("gate: whether another machine has room cannot be read")
    );
}

/// Where the hosts table cannot be read, no host's route is told: a plain pick keeps them all
/// (JSON `route: null`), says one warning line, and still orders them by headroom;
/// `--routable`, which could not be honoured then, is an error of one line.
#[test]
fn pick_with_an_unreadable_hosts_table_keeps_every_host_or_refuses_routable() {
    let db = faulty(|_, sql| {
        sql.contains("claudecat_fleet_hosts")
            .then(|| "the table is locked".to_owned())
    });
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    // 5.5 cores; 6.0 cores.
    put_row(&db, "first", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    put_row(&db, "second", 600, Ok(new_status(0.0, 40000, 6.0, &[])));
    let o = run(&db.stub, &["fleet", "pick", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr).lines().collect::<Vec<_>>(),
        ["fleet pick: warning: which hosts can be reached cannot be told: Turso statement failed: the table is locked"]
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(hosts(&v), ["second", "first"]);
    assert!(
        v.as_array().unwrap().iter().all(|r| r["route"].is_null()),
        "{v}"
    );
    let o = run(&db.stub, &["fleet", "pick", "--routable"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr).lines().collect::<Vec<_>>(),
        ["fleet pick: --routable cannot be honoured: which hosts can be reached cannot be told: Turso statement failed: the table is locked"]
    );
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
    let o = run(&db.stub, &["fleet", "pick", "--cap", "heavy"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("--cap cannot be honoured"));
    assert_eq!(text(&o.stderr).lines().count(), 1);
}

/// A report older than `CLAUDECAT_FLEET_STALE_MIN` minutes (120 by default) makes its pick
/// `stale`: marked in the JSON and the text, ordered after the fresh ones whatever its headroom,
/// and left out by `--fresh`. A value that is not a positive integer is an error naming the
/// variable and the value, exit 2.
#[test]
fn pick_marks_stale_reports_orders_them_last_and_reads_the_stale_min_env() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    // 5.5 cores; 6.0 cores and IDLE.
    put_row(&db, "fresh", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    put_row(&db, "old", 600, Ok(new_status(0.0, 40000, 6.0, &[])));
    for host in ["fresh", "old"] {
        let o = run(
            &db.stub,
            &["fleet", "hosts", "set", host, "u@100.69.52.22:2222"],
        );
        assert_eq!(o.status.code(), Some(0), "{host}: {}", text(&o.stderr));
    }
    // The default limit is 120 minutes: a 600 s report is fresh, and the IDLE host leads.
    let v = json_of(&db.stub, &["fleet", "pick", "--json"]);
    assert_eq!(hosts(&v), ["old", "fresh"]);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .all(|r| r["stale"] == json!(false)),
        "{v}"
    );
    // Five minutes: the 600 s report is stale and goes last.
    let stale =
        |args: &[&str]| run_vars(&db.stub, &[("CLAUDECAT_FLEET_STALE_MIN", Some("5"))], args);
    let o = stale(&["fleet", "pick", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(hosts(&v), ["fresh", "old"]);
    assert_eq!(v[0]["stale"], json!(false));
    assert_eq!(v[1]["stale"], json!(true));
    let o = stale(&["fleet", "pick"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].starts_with("fresh load_headroom=5.50 mem_headroom_mb=9000 load=0.50/6.00 age=")
            && !lines[0].contains("stale"),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("old load_headroom=6.00 mem_headroom_mb=40000 load=0.00/6.00 age=")
            && lines[1].ends_with(" stale"),
        "{lines:?}"
    );
    let o = stale(&["fleet", "pick", "--fresh", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(hosts(&v), ["fresh"]);
    // A value that is not a positive integer: one line naming the variable and the value.
    for bad in ["0", "-3", "1.5", "soon"] {
        let o = run_vars(
            &db.stub,
            &[("CLAUDECAT_FLEET_STALE_MIN", Some(bad))],
            &["fleet", "pick"],
        );
        assert_eq!(o.status.code(), Some(2), "{bad}");
        assert_eq!(
            text(&o.stderr),
            format!(
                "fleet pick: CLAUDECAT_FLEET_STALE_MIN must be a positive integer of minutes, got {bad}\n"
            ),
            "{bad}"
        );
        assert!(o.stdout.is_empty(), "{bad}: {}", text(&o.stdout));
    }
}

/// What `args` (a `fleet sessions --json` run) listed: one object per row. `updated_at` is
/// left out of each after a check that it is a UTC stamp.
fn listed(stub: &Stub, args: &[&str]) -> Vec<Value> {
    let o = run(stub, args);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let rows: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    rows.into_iter()
        .map(|mut r| {
            let updated_at = r["updated_at"].as_str().unwrap().to_owned();
            assert_eq!(updated_at.len(), 20, "{updated_at}");
            assert!(updated_at.ends_with('Z'), "{updated_at}");
            r.as_object_mut().unwrap().remove("updated_at");
            // the supervisor state is this run's, like the stamp: said and checked where it
            // is the subject, left out of the rows these tests compare whole
            r.as_object_mut().unwrap().remove("supervisor");
            r
        })
        .collect()
}

#[test]
fn sessions_list_is_empty_with_exit_0_in_text_and_json_and_host_narrows_it() {
    let db = sqlited();
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // no table, but the supervisor line is still said above where it would stand
    assert_eq!(text(&o.stdout), "監督：在\n");
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet sessions: none recorded; add one with `claudecat fleet sessions set <host> <session> --dir D --name N`"
    );
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&o.stdout).unwrap(),
        json!([])
    );

    // `--host` reads that host's rows only; `.` is this machine, stored under its name. This
    // machine may be called anything -- a runner `fv-az…` or `Mac-…`, one of the fleet's own
    // machines even -- so where its row comes is not written as a constant: the store lists
    // `ORDER BY host, session`, byte by byte, and the listing is asked for in that order.
    let me = this_host();
    let mut rows = [("nuc", "a"), ("gpu", "b"), (me.as_str(), "c")]
        .map(|(host, session)| (host.to_owned(), session.to_owned()));
    rows.sort();
    for (host, session) in &rows {
        let o = run(
            &db.stub,
            &[
                "fleet",
                "sessions",
                "set",
                host,
                session,
                "--dir",
                &format!("/srv/{session}"),
                "--name",
                "n",
            ],
        );
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    }
    // What a `fleet sessions --json` run listed, in its order: one `host session` per row
    let in_order = |args: &[&str]| -> Vec<String> {
        listed(&db.stub, args)
            .iter()
            .map(|r| {
                format!(
                    "{} {}",
                    r["host"].as_str().unwrap(),
                    r["session"].as_str().unwrap()
                )
            })
            .collect()
    };
    // The rows of `hosts`, in the store's order
    let of = |hosts: &[&str]| -> Vec<String> {
        rows.iter()
            .filter(|(host, _)| hosts.contains(&host.as_str()))
            .map(|(host, session)| format!("{host} {session}"))
            .collect()
    };
    assert_eq!(
        in_order(&["fleet", "sessions", "--json"]),
        of(&["nuc", "gpu", &me])
    );
    assert_eq!(
        in_order(&["fleet", "sessions", "--json", "--host", "nuc"]),
        of(&["nuc"])
    );
    assert_eq!(
        in_order(&["fleet", "sessions", "--json", "--host", "."]),
        of(&[&me])
    );
    assert_eq!(
        in_order(&["fleet", "sessions", "--json", "--host", "nowhere"]),
        Vec::<String>::new()
    );
}

#[test]
fn sessions_set_writes_the_whole_row_and_sessions_reads_it_back() {
    let db = sqlited();
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "gpu",
            "bsrgpu",
            "--dir",
            "~/b/finance-engineering",
            "--name",
            "Bsr gpu",
            "--window",
            "claude",
            "--start",
            "new",
            "--launcher",
            "zcode",
            "--arg",
            "--remote-control",
            "finance-engineering",
            "--arg",
            "--model",
            "opus",
            "--disable",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "saved: gpu bsrgpu window=claude start=new dir='~/b/finance-engineering' name='Bsr gpu' launcher=zcode args=[\"--remote-control\",\"finance-engineering\",\"--model\",\"opus\"] env={} enabled=0"
    );
    // every field comes back as it went in: a NULL window, a JSON array of flags, a 0
    assert_eq!(
        Value::Array(listed(&db.stub, &["fleet", "sessions", "--json"])),
        json!([{
            "host": "gpu", "session": "bsrgpu", "window": "claude",
            "dir": "~/b/finance-engineering", "name": "Bsr gpu", "start": "new",
            "launcher": "zcode",
            "args": ["--remote-control", "finance-engineering", "--model", "opus"],
            "env": {},
            "nudge": null,
            "notify": null,
            "wake_on": null, "group": null, "aib_aliases": [], "on_demand": false, "aib_name": null, "restart_to_apply": null,
            "variant": null, "model": null,
            "enabled": false, "squad": null, "flagship": false, "state": "invalid",
            "reason": "launcher `zcode` is not in this machine's allowlist",
            "actual": null, "run_state": "not_told", "run_reason": "no snapshot for this host", "snapshot_at": null, "last_seen": null,
        }])
    );

    // the defaults: continue, claude, no flag, enabled
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "nuc",
            "bsrnuc",
            "--dir",
            "~/c/agent-portal-tpm",
            "--name",
            "Bsr nuc",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "saved: nuc bsrnuc start=continue dir='~/c/agent-portal-tpm' name='Bsr nuc' launcher=claude args=[] env={} enabled=1"
    );
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[1],
        json!({
            "host": "nuc", "session": "bsrnuc", "dir": "~/c/agent-portal-tpm",
            "name": "Bsr nuc", "start": "continue", "launcher": "claude", "args": [],
            "env": {},
            "nudge": null,
            "notify": null,
            "wake_on": null, "group": null, "aib_aliases": [], "on_demand": false, "aib_name": "bsrnuc", "restart_to_apply": null, "variant": null, "model": null,
            "enabled": true, "squad": null, "flagship": false, "state": "ok",
            "actual": null, "run_state": "not_told", "run_reason": "no snapshot for this host", "snapshot_at": null, "last_seen": null,
        })
    );
    // set replaces the row whole: enabled again, and no flag or window left over
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "gpu",
            "bsrgpu",
            "--dir",
            "~/b/finance-engineering",
            "--name",
            "Bsr gpu",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[0]["window"],
        Value::Null
    );
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[0]["enabled"],
        json!(true)
    );
    // every start is written and read
    for start in ["continue", "new", "resume"] {
        let o = run(
            &db.stub,
            &[
                "fleet",
                "sessions",
                "set",
                "gpu",
                "bsrgpu",
                "--dir",
                "~/b/finance-engineering",
                "--name",
                "Bsr gpu",
                "--start",
                start,
            ],
        );
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        assert_eq!(
            listed(&db.stub, &["fleet", "sessions", "--json"])[0]["start"],
            json!(start)
        );
    }

    // one row per host and directory: the same directory under another session is refused,
    // and nothing was written for it
    let seen = db.stub.requests.lock().unwrap().len();
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "nuc",
            "second",
            "--dir",
            "~/c/agent-portal-tpm/",
            "--name",
            "Second",
        ],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet sessions set: dir `~/c/agent-portal-tpm/` on host nuc is already session `bsrnuc`'s directory (one row per host and directory)"
    );
    let sent = statements(&db.stub, seen);
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|s| !s["stmt"]["sql"]
        .as_str()
        .unwrap_or("")
        .starts_with("INSERT")));
    assert_eq!(listed(&db.stub, &["fleet", "sessions", "--json"]).len(), 2);
    // the same directory on another host is another row
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "gpu",
            "second",
            "--dir",
            "~/c/agent-portal-tpm",
            "--name",
            "Second",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));

    // rm goes by (host, session)
    let o = run(&db.stub, &["fleet", "sessions", "rm", "gpu", "second"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "removed: gpu second (no future automatic start; a running session is not stopped)"
    );
    let o = run(&db.stub, &["fleet", "sessions", "rm", "gpu", "second"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet sessions rm: no session second on host gpu"
    );
    assert_eq!(listed(&db.stub, &["fleet", "sessions", "--json"]).len(), 2);
    // a row that breaks a rule is still a row that can be removed
    exec(&db, "INSERT INTO claudecat_fleet_sessions_v2 (host, session, window, dir, name, start, launcher, args, enabled, updated_at) VALUES ('gpu', 'a:b', NULL, '/x', 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')");
    let o = run(&db.stub, &["fleet", "sessions", "rm", "gpu", "a:b"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "removed: gpu a:b (no future automatic start; a running session is not stopped)"
    );
    assert_eq!(listed(&db.stub, &["fleet", "sessions", "--json"]).len(), 2);
}

#[test]
fn sessions_set_nudge_and_notify_round_trip_show_and_are_checked() {
    let db = sqlited();
    // none given: the default nudge, the log only, and the saved line as it always was
    let (code, out, err) = set_in(&db, "nuc", "plain", &[]);
    assert_eq!(code, 0, "{err}");
    assert!(!out.contains("nudge") && !out.contains("notify"), "{out}");
    // given: both are saved with the row, told in the saved line, and read back as written
    let (code, out, err) = set_in(
        &db,
        "nuc",
        "waker",
        &[
            "--nudge",
            "carry on; $HOME",
            "--notify",
            "aib:claude-code:NUC,mgpu",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.trim()
            .ends_with("enabled=1 nudge='carry on; $HOME' notify=aib:claude-code:NUC,mgpu"),
        "{out}"
    );
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap().clone();
    assert_eq!(
        (&of("plain")["nudge"], &of("plain")["notify"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(of("waker")["nudge"], "carry on; $HOME");
    assert_eq!(of("waker")["notify"], "aib:claude-code:NUC,mgpu");
    // the table: NUDGE is `default` for none, the text otherwise; NOTIFY and WAKE_ON `-` for none
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout)
        .lines()
        .skip(1) // the supervisor line above the table
        .map(squeeze)
        .collect();
    assert!(
        lines[0].contains(" ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW "),
        "{}",
        lines[0]
    );
    assert!(
        lines[0].ends_with(" HEALTH WAKE FLAG VARIANT SNAP"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains(" plain ") && lines[1].contains(" {} default - - - - plain 1 "),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].contains(" waker ")
            && lines[2].contains(" {} carry on; $HOME aib:claude-code:NUC,mgpu - - - waker 1 "),
        "{}",
        lines[2]
    );
    // the row is replaced whole: a `set` without them leaves the default and the log only
    let (code, _, err) = set_in(&db, "nuc", "waker", &[]);
    assert_eq!(code, 0, "{err}");
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    let waker = v.iter().find(|r| r["session"] == "waker").unwrap();
    assert_eq!(
        (&waker["nudge"], &waker["notify"]),
        (&Value::Null, &Value::Null)
    );
    // refused before anything is written
    let before = listed(&db.stub, &["fleet", "sessions", "--json"]);
    for (flag, value, said) in [
        (
            "--nudge",
            "two\nlines",
            "nudge must not contain control characters",
        ),
        ("--nudge", "", "nudge must be 1-500 characters"),
        (
            "--nudge",
            &"x".repeat(501),
            "nudge must be 1-500 characters",
        ),
        (
            "--notify",
            "aib:claude-code",
            "notify must be aib:<board>:<to>",
        ),
        ("--notify", "slack:a:b", "notify must be aib:<board>:<to>"),
        (
            "--notify",
            "aib:bo ard:to",
            "notify must be aib:<board>:<to>",
        ),
        (
            "--notify",
            "aib:board:to:x",
            "notify must be aib:<board>:<to>",
        ),
    ] {
        let (code, out, err) = set_in(&db, "nuc", "waker", &[flag, value]);
        assert_eq!(code, 1, "{flag} {value:?}: {out}");
        assert!(err.contains(said), "{flag} {value:?}: {err}");
        assert!(out.is_empty(), "{flag} {value:?}: {out}");
    }
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"]),
        before,
        "nothing was written"
    );
}

#[test]
fn sessions_set_wake_on_round_trips_shows_and_is_checked_as_a_notify_is() {
    let db = sqlited();
    // none given: the board is never read for the row, and the saved line as it always was
    let (code, out, err) = set_in(&db, "nuc", "plain", &[]);
    assert_eq!(code, 0, "{err}");
    assert!(!out.contains("wake_on"), "{out}");
    // given: saved with the row, told in the saved line, and read back as written
    let (code, out, err) = set_in(
        &db,
        "nuc",
        "reader",
        &["--wake-on", "aib:claude-code:catgpu,NUC"],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.trim()
            .ends_with("enabled=1 wake_on=aib:claude-code:catgpu,NUC"),
        "{out}"
    );
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap().clone();
    assert_eq!(of("plain")["wake_on"], Value::Null);
    assert_eq!(of("reader")["wake_on"], "aib:claude-code:catgpu,NUC");
    // the table: WAKE_ON `-` for none, the text otherwise
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout)
        .lines()
        .skip(1) // the supervisor line above the table
        .map(squeeze)
        .collect();
    assert!(
        lines[0].contains("NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains(" plain ") && lines[1].contains(" {} default - - - - plain 1 "),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].contains(" reader ")
            && lines[2].contains(" aib:claude-code:catgpu,NUC - - reader 1 "),
        "{}",
        lines[2]
    );
    // the row is replaced whole: a `set` without it leaves the board unread again
    let (code, _, err) = set_in(&db, "nuc", "reader", &[]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[0]["wake_on"],
        Value::Null
    );
    // refused as a notify is refused, in the wake-on's own words, before anything is written
    let before = listed(&db.stub, &["fleet", "sessions", "--json"]);
    for value in ["aib:claude-code", "slack:a:b", "aib:board:to:x", "aib:-b:t"] {
        let (code, out, err) = set_in(&db, "nuc", "reader", &["--wake-on", value]);
        assert_eq!(code, 1, "{value:?}: {out}");
        assert!(
            err.contains("wake-on must be aib:<board>:<to>"),
            "{value:?}: {err}"
        );
        assert!(out.is_empty(), "{value:?}: {out}");
    }
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"]),
        before,
        "nothing was written"
    );
    // an old table without the column gets it, and an old binary's row reads as none
    let old = sqlited();
    exec(&old, OLD_CREATE_SESSIONS_SQL);
    exec(
        &old,
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES \
         ('nuc', 'oldrow', '/srv/old', 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')",
    );
    let (code, _, err) = set_in(&old, "nuc", "newrow", &["--wake-on", "aib:b:t"]);
    assert_eq!(code, 0, "{err}");
    assert!(session_columns(&old).contains(&"wake_on".to_owned()));
    let v = listed(&old.stub, &["fleet", "sessions", "--json"]);
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap().clone();
    assert_eq!(
        of("oldrow")["wake_on"],
        Value::Null,
        "the old row keeps none"
    );
    assert_eq!(of("newrow")["wake_on"], "aib:b:t");
}

#[test]
fn sessions_set_env_round_trips_and_a_repeated_key_is_refused() {
    let db = sqlited();
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "gpu",
            "bsrgpu",
            "--dir",
            "~/b/x",
            "--name",
            "Bsr gpu",
            "--env",
            "NO_COLOR=1",
            "--env",
            "CLAUDE_CONFIG_DIR=~/.claude-work",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "saved: gpu bsrgpu start=continue dir='~/b/x' name='Bsr gpu' launcher=claude args=[] env={\"CLAUDE_CONFIG_DIR\":\"~/.claude-work\",\"NO_COLOR\":\"1\"} enabled=1"
    );
    // read back: the env as written (no `~` expanded by the listing), and the machine reading
    // -- whose allowlist names no env key -- refuses the row by its first key
    assert_eq!(
        Value::Array(listed(&db.stub, &["fleet", "sessions", "--json"])),
        json!([{
            "actual": null, "run_state": "not_told", "run_reason": "no snapshot for this host", "snapshot_at": null, "last_seen": null,
            "host": "gpu", "session": "bsrgpu", "dir": "~/b/x", "name": "Bsr gpu",
            "start": "continue", "launcher": "claude", "args": [],
            "env": {"CLAUDE_CONFIG_DIR": "~/.claude-work", "NO_COLOR": "1"},
            "nudge": null, "notify": null, "wake_on": null, "group": null, "aib_aliases": [], "on_demand": false, "aib_name": null, "restart_to_apply": null,
            "variant": null, "model": null,
            "enabled": true, "squad": null, "flagship": false, "state": "invalid",
            "reason": "env key `CLAUDE_CONFIG_DIR` is not in this machine's allowlist",
        }])
    );
    // a machine whose allowlist allows the key and the value reads the row as ok: the pattern
    // is matched against the value as written
    let home = home_with_allow(
        "launchers = [\"claude\"]\n[env]\nCLAUDE_CONFIG_DIR = \"~/\\\\.claude-[a-z]+\"\nNO_COLOR = \"[01]\"\n",
        0o600,
    );
    let o = run_home(home.path(), &db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&o.stdout).unwrap()[0]["state"],
        json!("ok")
    );
    // set replaces the row whole: a set without --env leaves none
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "gpu", "bsrgpu", "--dir", "~/b/x", "--name", "Bsr gpu",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains(" env={} "), "{}", text(&o.stdout));
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[0]["env"],
        json!({})
    );
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[0]["state"],
        json!("ok")
    );
    // a key given twice is refused before anything is sent
    let seen = db.stub.requests.lock().unwrap().len();
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "gpu", "bsrgpu", "--dir", "~/b/x", "--name", "n", "--env",
            "A=1", "--env", "A=2",
        ],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet sessions set: env key `A` is given twice"
    );
    assert!(o.stdout.is_empty());
    assert_eq!(db.stub.requests.lock().unwrap().len(), seen);
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[0]["env"],
        json!({})
    );
}

#[test]
fn sessions_set_rejects_a_row_that_breaks_a_rule_before_touching_turso() {
    let db = sqlited();
    let too_long = format!("A={}", "x".repeat(1025));
    let too_long_case: [&str; 8] = ["nuc", "s", "--dir", "/x", "--name", "n", "--env", &too_long];
    let cases: Vec<(&[&str], &str)> = vec![
        (
            &["a b", "s", "--dir", "/x", "--name", "n"],
            "host must be non-empty and contain no whitespace or control characters",
        ),
        (
            &["nuc", "bsrgpu:claude", "--dir", "/x", "--name", "n"],
            "session must be 1-64 of A-Z a-z 0-9 _ -",
        ),
        (
            &["nuc", "", "--dir", "/x", "--name", "n"],
            "session must be 1-64 of A-Z a-z 0-9 _ -",
        ),
        (
            &["nuc", "s", "--dir", "relative", "--name", "n"],
            "dir must be an absolute path or start with ~/",
        ),
        (
            &["nuc", "s", "--dir=-rf", "--name", "n"],
            "dir must be an absolute path or start with ~/",
        ),
        (
            &["nuc", "s", "--dir", "/x\u{7f}", "--name", "n"],
            "dir must not contain control characters",
        ),
        (
            &["nuc", "s", "--dir", "/x", "--name", ""],
            "name must be 1-128 characters",
        ),
        (
            &["nuc", "s", "--dir", "/x", "--name=-x"],
            "name must not start with - (it would be read as a flag)",
        ),
        (
            &["nuc", "s", "--dir", "/x", "--name", "a\u{3}b"],
            "name must not contain control characters",
        ),
        (
            &["nuc", "s", "--dir", "/x", "--name", "n", "--window", "a:b"],
            "window must be 1-64 of A-Z a-z 0-9 _ -",
        ),
        (
            &[
                "nuc",
                "s",
                "--dir",
                "/x",
                "--name",
                "n",
                "--launcher",
                "/bin/sh",
            ],
            "launcher must be a bare name of A-Z a-z 0-9 _ -",
        ),
        (
            &[
                "nuc",
                "s",
                "--dir",
                "/x",
                "--name",
                "n",
                "--launcher",
                "claude --x",
            ],
            "launcher must be a bare name of A-Z a-z 0-9 _ -",
        ),
        (
            &[
                "nuc", "s", "--dir", "/x", "--name", "n", "--arg", "value", "--flag",
            ],
            "args: every flag must start with --",
        ),
        (
            &["nuc", "s", "--dir", "/x", "--name", "n", "--arg", "-p", "x"],
            "args: every flag must start with --",
        ),
        (
            &["nuc", "s", "--dir", "/x", "--name", "n", "--env", "WHAT"],
            "env `WHAT` must be KEY=VALUE (the first `=` splits)",
        ),
        (
            &["nuc", "s", "--dir", "/x", "--name", "n", "--env", "lower=1"],
            "env key `lower` must be 1-64 of A-Z 0-9 _ and start with A-Z or _",
        ),
        (
            &too_long_case,
            "env value of `A` must be at most 1024 bytes",
        ),
        (
            &[
                "nuc",
                "s",
                "--dir",
                "/x",
                "--name",
                "n",
                "--env",
                "A=x\u{3}b",
            ],
            "env value of `A` must not contain control characters",
        ),
    ];
    for (tail, want) in cases {
        let mut all = vec!["fleet", "sessions", "set"];
        all.extend_from_slice(tail);
        let o = run(&db.stub, &all);
        assert_eq!(o.status.code(), Some(1), "{all:?}: {}", text(&o.stderr));
        let err = text(&o.stderr);
        assert!(
            err.trim().starts_with("fleet sessions set: ") && err.contains(want),
            "{all:?}: {err}"
        );
        assert!(o.stdout.is_empty(), "{all:?}");
    }
    assert!(db.stub.requests.lock().unwrap().is_empty());
}

#[test]
fn host_with_set_is_an_error_and_nothing_is_written() {
    let db = sqlited();
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "--host", "nuc", "set", "gpu", "s", "--dir", "/x", "--name", "n",
        ],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet sessions set: --host only narrows the list; it cannot be given with `set` (the host is `set`'s first argument)"
    );
    assert!(o.stdout.is_empty());
    assert!(db.stub.requests.lock().unwrap().is_empty());
}

#[test]
fn set_warns_when_no_machine_has_pushed_under_the_host() {
    let db = sqlited();
    let set = [
        "fleet", "sessions", "set", "nuc", "s", "--dir", "/x", "--name", "n",
    ];
    let o = run(&db.stub, &set);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr).lines().collect::<Vec<_>>(),
        [
            "fleet sessions set: warning: no machine has pushed under host `nuc`; it must be that machine's own name",
            "fleet sessions set: nuc/s has no group; give one with `claudecat fleet sessions set … --group <name>` (`set` replaces the whole row)",
        ]
    );
    // once a machine pushes under the name there is nothing to say; `.` is this machine's name
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    for host in ["nuc", this_host().as_str()] {
        let snap = assemble(host, "linux", now(), Ok(json!({})), Some(vec![]));
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO claudecat_fleet (host, updated_at, payload) VALUES (?, ?, ?)",
                rusqlite::params![
                    host,
                    snap.collected_at,
                    serde_json::to_string(&snap).unwrap()
                ],
            )
            .unwrap();
    }
    let o = run(&db.stub, &set);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // the host warning is gone; the no-group hint of this `set` (no --group) is still said
    assert_eq!(
        text(&o.stderr),
        "fleet sessions set: nuc/s has no group; give one with `claudecat fleet sessions set … --group <name>` (`set` replaces the whole row)\n",
        "{}",
        text(&o.stdout)
    );
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", ".", "s2", "--dir", "/y", "--name", "n",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr),
        format!(
            "fleet sessions set: {}/s2 has no group; give one with `claudecat fleet sessions set … --group <name>` (`set` replaces the whole row)\n",
            this_host()
        )
    );
}

#[test]
fn sessions_reports_every_row_and_says_why_one_is_invalid() {
    let db = sqlited();
    run(&db.stub, &["fleet", "sessions", "--wide"]);
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES \
         ('nuc', 'bsrnuc', '~/c/agent-portal-tpm', 'Bsr nuc', 'continue', 'claude', '[\"--remote-control\", \"finance-engineering\"]', 1, '2026-11-28T00:00:00Z'), \
         ('nuc', 'a:b', '~/c/x', 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z'), \
         ('nuc', 'dash', '~/c/y', '-x', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z'), \
         ('gpu', 'path', '~/c/z', 'n', 'continue', './sh', '[]', 0, '2026-11-28T00:00:00Z'), \
         ('gpu', 'evil', '~/c/v', 'n', 'continue', 'claude', '[\"--dangerously-skip-permissions\", \"x\"]', 1, '2026-11-28T00:00:00Z'), \
         ('gpu', 'attach', '~/c/u', 'n', 'attach', 'claude', '[]', 1, '2026-11-28T00:00:00Z'), \
         ('gpu', 'off', '~/c/t', 'n', 'resume', 'claude', '[]', 0, '2026-11-28T00:00:00Z')",
    );
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout).lines().map(squeeze).collect();
    assert_eq!(
        lines,
        [
            "監督：在",
            "SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON RUN ACTUAL PID ACTIVE HEALTH WAKE FLAG VARIANT SNAP",
            "- gpu attach - - n ~/c/u claude [] {} - - - - - - 1 invalid cannot be read: start `attach` is unknown - - - - - - - - -",
            "- gpu evil - continue n ~/c/v claude [\"--dangerously-skip-permissions\",\"x\"] {} - - - - - - 1 invalid flag `--dangerously-skip-permissions` is not in this machine's allowlist - - - - - - - - -",
            "- gpu off - resume n ~/c/t claude [] {} default - - - - off 0 ok - - - - - - - - -",
            "- gpu path - continue n ~/c/z ./sh [] {} - - - - - - 0 invalid launcher must be a bare name of A-Z a-z 0-9 _ - - - - - - - - - -",
            "- nuc a:b - continue n ~/c/x claude [] {} - - - - - - 1 invalid session must be 1-64 of A-Z a-z 0-9 _ -; no AIB_NAME or AIB_AUTHOR is generated: session `a:b` is not an aib name (1-64 of A-Z a-z 0-9 - _ . @) - - - - - - - - -",
            "- nuc bsrnuc - continue Bsr nuc ~/c/agent-portal-tpm claude [\"--remote-control\",\"finance-engineering\"] {} default - - - - bsrnuc 1 ok - - - - - - - - -",
            "- nuc dash - continue -x ~/c/y claude [] {} - - - - - - 1 invalid name must not start with - (it would be read as a flag) - - - - - - - - -",
        ]
    );
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(v.len(), 7, "no row is dropped");
    let said: Vec<(&str, &str, &str)> = v
        .iter()
        .map(|r| {
            (
                r["session"].as_str().unwrap(),
                r["state"].as_str().unwrap(),
                r["reason"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            (
                "attach",
                "invalid",
                "cannot be read: start `attach` is unknown"
            ),
            (
                "evil",
                "invalid",
                "flag `--dangerously-skip-permissions` is not in this machine's allowlist"
            ),
            ("off", "ok", ""),
            (
                "path",
                "invalid",
                "launcher must be a bare name of A-Z a-z 0-9 _ -"
            ),
            (
                "a:b",
                "invalid",
                "session must be 1-64 of A-Z a-z 0-9 _ -; no AIB_NAME or AIB_AUTHOR is generated: session `a:b` is not an aib name (1-64 of A-Z a-z 0-9 - _ . @)"
            ),
            ("bsrnuc", "ok", ""),
            (
                "dash",
                "invalid",
                "name must not start with - (it would be read as a flag)"
            ),
        ]
    );
    assert_eq!(
        v[0],
        json!({
            "host": "gpu", "session": "attach", "dir": "~/c/u", "name": "n", "launcher": "claude",
            "args": [], "env": {}, "nudge": null, "notify": null, "wake_on": null, "group": null, "aib_aliases": [], "on_demand": false, "aib_name": null, "restart_to_apply": null, "variant": null, "model": null, "enabled": true, "squad": null, "flagship": false, "state": "invalid",
            "reason": "cannot be read: start `attach` is unknown",
            "actual": null, "run_state": "not_told", "run_reason": "no snapshot for this host", "snapshot_at": null, "last_seen": null,
        })
    );
    // the listing is read, never written: no INSERT, UPDATE or DELETE was sent
    let writes = db
        .stub
        .requests
        .lock()
        .unwrap()
        .iter()
        .flat_map(|(_, body)| body["requests"].as_array().unwrap().clone())
        .filter(|r| {
            matches!(
                r["stmt"]["sql"]
                    .as_str()
                    .unwrap_or("")
                    .split_whitespace()
                    .next(),
                Some("INSERT") | Some("UPDATE") | Some("DELETE") | Some("DROP")
            )
        })
        .count();
    assert_eq!(writes, 0);
}

/// A host's snapshot row in `claudecat_fleet`, as that host would have pushed it at `at` minus
/// `age` seconds: `desired` of its sessions, `undesired` of its claudes beyond the list.
fn pushed_snapshot(
    at: u64,
    host: &str,
    age: u64,
    desired: Vec<claudecat::fleet_ensure::DesiredSession>,
    undesired: Vec<claudecat::fleet_ensure::UndesiredSession>,
) -> claudecat::fleet::FleetSnapshot {
    let mut snap = assemble(
        host,
        "linux",
        at - age,
        Ok(new_status(0.5, 9000, 6.0, &[])),
        Some(vec![]),
    );
    snap.desired_sessions = Some(desired);
    snap.undesired_sessions = Some(undesired);
    snap
}

#[test]
fn sessions_listing_joins_the_hosts_snapshots_and_appends_what_runs_beyond_the_list() {
    use claudecat::fleet::rfc3339_utc;
    use claudecat::fleet_ensure::{DesiredSession, UndesiredSession};
    let db = sqlited();
    // one clock for the fixture and the assertions, so a second ticking between them cannot
    // move a stamp
    let at = now();
    let set = |host: &str, session: &str, dir: &str, squad: &[&str]| {
        let mut args = vec![
            "fleet", "sessions", "set", host, session, "--dir", dir, "--name", "Bsr",
        ];
        args.extend_from_slice(squad);
        let o = run(&db.stub, &args);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    };
    set("gpu", "bsrgpu", "~/b/x", &[]);
    set("nuc", "bsrnuc", "~/c/y", &["--squad", "bsr"]);
    // gpu's claude runs, and a claude beyond the list runs there too; nuc's row has no claude
    push_snapshot(
        &db,
        &pushed_snapshot(
            at,
            "gpu",
            120,
            vec![DesiredSession {
                question: None,
                session: "bsrgpu".to_owned(),
                window: None,
                enabled: true,
                state: "ok".to_owned(),
                running: Some(true),
                pid: Some(4242),
                pid_start: None,
                activity_at: Some(rfc3339_utc(at - 300)),
                session_id: None,
                health: Some("busy".to_owned()),
                health_unknown: None,
                wake: None,
                flag: None,
                variant: None,
                model: None,
                program: None,
            }],
            vec![UndesiredSession {
                question: None,
                tmux: "stray".to_owned(),
                pid: 9,
                cwd: Some("/srv/stray".to_owned()),
                running: true,
                activity_at: Some(rfc3339_utc(at - 660)),
                session_id: None,
                health: Some("compact-stuck".to_owned()),
                health_unknown: None,
                flag: "running-not-desired".to_owned(),
                variant: None,
                model: None,
            }],
        ),
    );
    push_snapshot(
        &db,
        &pushed_snapshot(
            at,
            "nuc",
            120,
            vec![DesiredSession {
                question: None,
                session: "bsrnuc".to_owned(),
                window: None,
                enabled: true,
                state: "ok".to_owned(),
                running: Some(false),
                pid: None,
                pid_start: None,
                activity_at: None,
                session_id: None,
                health: None,
                health_unknown: None,
                wake: None,
                flag: Some("desired-not-running".to_owned()),
                variant: None,
                model: None,
                program: None,
            }],
            vec![],
        ),
    );
    // the table: the row's validity under ROW, the actual state after it, and the claude beyond
    // the list as an extra line of its host
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).lines().map(squeeze).collect::<Vec<_>>(),
        [
            "監督：在",
            "SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON RUN ACTUAL PID ACTIVE HEALTH WAKE FLAG VARIANT SNAP",
            "bsr nuc bsrnuc - continue Bsr ~/c/y claude [] {} default - - - - bsrnuc 1 ok no - - - - - desired-not-running - 2m",
            "- gpu bsrgpu - continue Bsr ~/b/x claude [] {} default - - - - bsrgpu 1 ok yes - 4242 5m busy - - - 2m",
            "- gpu stray - - - /srv/stray - - - - - - - - - - - yes - 9 11m compact-stuck - running-not-desired - 2m",
        ]
    );
    // the JSON: each row gains `actual`, and the claude beyond the list has no row and no state
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 3);
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap();
    assert_eq!(
        of("bsrnuc")["actual"],
        json!({
            "running": false, "flag": "desired-not-running",
            "snapshot_at": rfc3339_utc(at - 120),
        })
    );
    assert_eq!(
        of("bsrgpu")["actual"],
        json!({
            "running": true, "pid": 4242, "activity_at": rfc3339_utc(at - 300),
            "health": "busy", "snapshot_at": rfc3339_utc(at - 120),
        })
    );
    let stray = of("stray");
    assert_eq!(stray["state"], Value::Null);
    assert_eq!(stray["host"], "gpu");
    assert_eq!(stray["dir"], "/srv/stray");
    assert_eq!(
        stray["actual"],
        json!({
            "running": true, "pid": 9, "activity_at": rfc3339_utc(at - 660),
            "health": "compact-stuck", "flag": "running-not-desired",
            "snapshot_at": rfc3339_utc(at - 120),
        })
    );
    // `--host` narrows the rows and the claudes beyond the list alike
    let o = run(&db.stub, &["fleet", "sessions", "--host", "gpu", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 2, "{v:?}");
    assert!(v.iter().all(|r| r["host"] == "gpu"));
    // a squad is a thing of rows: under `--squad` nothing beyond the list is listed
    let o = run(&db.stub, &["fleet", "sessions", "--squad", "bsr", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0]["session"], "bsrnuc");
}

/// A Mac host's rows in `fleet sessions`: a claude below the row's tmux session is `yes` with
/// its pid (HEALTH, ACTIVE, WAKE and FLAG `-`), none below it where the pane list was read is
/// `no`, none where it was not is `-`/`not_told`, and a snapshot of a build that told no
/// `panes_told` is `n/a` with the legend under the table. No `running-not-desired` line is
/// ever a Mac's.
#[test]
fn sessions_listing_says_whether_a_mac_claude_runs_below_the_session() {
    use claudecat::fleet::{rfc3339_utc, Session};
    let db = sqlited();
    let at = now();
    for host in ["mac-in", "mac-out", "mac-mute", "mac-old"] {
        let o = run(
            &db.stub,
            &[
                "fleet", "sessions", "set", host, "bsr", "--dir", "~/work", "--name", "Bsr",
            ],
        );
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    }
    let mac = |host: &str, told: Option<bool>, sessions: Vec<Session>| {
        let mut snap = assemble(
            host,
            "macos",
            at - 60,
            Err("no /proc".to_owned()),
            Some(sessions),
        );
        snap.panes_told = told;
        snap.desired_sessions_error = Some("no process tree to read on this OS".to_owned());
        snap
    };
    let session = |pid: u32, tmux: &str| Session {
        pid,
        cwd: "/Users/u/work".to_owned(),
        cpu_percent: 0.0,
        elapsed_secs: 0,
        tmux: Some(tmux.to_owned()),
        ..Session::default()
    };
    push_snapshot(&db, &mac("mac-in", Some(true), vec![session(777, "bsr")]));
    push_snapshot(&db, &mac("mac-out", Some(true), vec![]));
    push_snapshot(&db, &mac("mac-mute", Some(false), vec![]));
    push_snapshot(&db, &mac("mac-old", None, vec![session(777, "bsr")]));

    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let shown = |host: &str| {
        squeeze(
            out.lines()
                .find(|l| l.contains(host))
                .unwrap_or_else(|| panic!("{out}")),
        )
    };
    assert!(shown("mac-in").contains(" yes - 777 "), "{out}");
    assert!(
        shown("mac-out").split_whitespace().any(|w| w == "no"),
        "{out}"
    );
    assert!(
        shown("mac-mute").split_whitespace().any(|w| w == "-"),
        "{out}"
    );
    assert!(
        shown("mac-old").split_whitespace().any(|w| w == "n/a"),
        "{out}"
    );
    assert_eq!(
        out.matches("n/a: the reporting build does not report sessions yet")
            .count(),
        1,
        "{out}"
    );
    assert!(!out.contains("running-not-desired"), "{out}");

    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 4, "{v:?}: no line beyond the Mac rows");
    let of = |host: &str| v.iter().find(|r| r["host"] == host).unwrap().clone();
    assert_eq!(
        of("mac-in")["actual"],
        json!({"running": true, "pid": 777, "snapshot_at": rfc3339_utc(at - 60)})
    );
    assert_eq!(of("mac-in")["run_state"], "running");
    assert_eq!(
        of("mac-out")["actual"],
        json!({"running": false, "snapshot_at": rfc3339_utc(at - 60)})
    );
    assert_eq!(of("mac-out")["run_state"], "not_running");
    assert_eq!(of("mac-mute")["run_state"], "not_told");
    assert_eq!(
        of("mac-mute")["run_reason"],
        "the snapshot does not say whether it runs"
    );
    assert_eq!(of("mac-old")["run_state"], "platform_not_reported");
    assert_eq!(of("mac-old")["actual"], Value::Null);
}

/// Put a snapshot row into the stub's `claudecat_fleet`, as that host pushed it.
fn push_snapshot(db: &Sqlited, snap: &claudecat::fleet::FleetSnapshot) {
    let payload = serde_json::to_string(snap).unwrap();
    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO claudecat_fleet (host, updated_at, payload) VALUES (?1, ?2, ?3)",
            rusqlite::params![snap.host, snap.collected_at, payload],
        )
        .unwrap();
}

/// A snapshot table that cannot be read costs the actual columns and one line on stderr, never
/// the listing or its exit code.
#[test]
fn sessions_listing_without_readable_snapshots_warns_once_and_shows_dashes() {
    let db = faulty(|_, sql| {
        (sql.starts_with("SELECT host, updated_at, payload FROM claudecat_fleet"))
            .then(|| "cannot reach Turso".to_owned())
    });
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "nuc", "bsrnuc", "--dir", "~/c/y", "--name", "Bsr",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr).lines().collect::<Vec<_>>(),
        ["fleet sessions: the snapshots cannot be read (fleet sessions: Turso statement failed: cannot reach Turso); what actually runs is not shown"]
    );
    assert_eq!(
        text(&o.stdout).lines().map(squeeze).collect::<Vec<_>>(),
        [
            "監督：在",
            "SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON RUN ACTUAL PID ACTIVE HEALTH WAKE FLAG VARIANT SNAP",
            "- nuc bsrnuc - continue Bsr ~/c/y claude [] {} default - - - - bsrnuc 1 ok - - - - - - - - -",
        ]
    );
    // the JSON rows are there, each told nothing of what runs
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0]["actual"], Value::Null);
    assert_eq!(v[0]["state"], "ok");
}

#[test]
fn a_row_outside_the_allowlist_is_invalid_on_a_machine_whose_allowlist_lacks_it() {
    let db = sqlited();
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "gpu",
            "bsrgpu",
            "--dir",
            "~/b/x",
            "--name",
            "Bsr gpu",
            "--launcher",
            "zcode",
            "--arg",
            "--model",
            "opus",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let against = |home: &tempfile::TempDir| {
        let o = run_home(home.path(), &db.stub, &["fleet", "sessions", "--json"]);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
        (
            v[0]["state"].as_str().unwrap().to_owned(),
            v[0]["reason"].as_str().unwrap_or("").to_owned(),
        )
    };
    // no file: claude, and --remote-control only
    assert_eq!(
        against(&tempfile::tempdir().unwrap()),
        (
            "invalid".to_owned(),
            "launcher `zcode` is not in this machine's allowlist".to_owned()
        )
    );
    // the launcher allowed, the flag not
    assert_eq!(
        against(&home_with_allow(
            "launchers = [\"claude\", \"zcode\"]\n",
            0o600
        )),
        (
            "invalid".to_owned(),
            "flag `--model` is not in this machine's allowlist".to_owned()
        )
    );
    // both allowed
    assert_eq!(
        against(&home_with_allow(
            "launchers = [\"claude\", \"zcode\"]\n[flags]\n\"--model\" = \"[a-z0-9-]+\"\n",
            0o600
        )),
        ("ok".to_owned(), String::new())
    );
    // the value's shape comes from the machine: the same flag, a narrower machine
    assert_eq!(
        against(&home_with_allow(
            "launchers = [\"claude\", \"zcode\"]\n[flags]\n\"--model\" = \"[a-z]{2}\"\n",
            0o600
        )),
        (
            "invalid".to_owned(),
            "the value of `--model` does not match this machine's allowlist".to_owned()
        )
    );
    // a directory allowlist
    assert_eq!(
        against(&home_with_allow(
            "launchers = [\"claude\", \"zcode\"]\ndirs = [\"/srv\"]\n[flags]\n\"--model\" = \".+\"\n",
            0o600
        )),
        (
            "invalid".to_owned(),
            "dir is under none of this machine's allowed directories".to_owned()
        )
    );
}

#[test]
fn an_allowlist_that_is_malformed_or_that_others_could_write_fails_the_listing() {
    let db = sqlited();
    run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "nuc", "s", "--dir", "/x", "--name", "n",
        ],
    );
    for (file, mode, how) in [
        ("launchers = [\n", 0o600, "malformed"),
        ("launchers = [\"./x\"]\n", 0o600, "malformed"),
        (
            "launchers = [\"claude\"]\n",
            0o666,
            "writable by group or others",
        ),
        (
            "launchers = [\"claude\"]\n",
            0o660,
            "writable by group or others",
        ),
    ] {
        let home = home_with_allow(file, mode);
        for args in [
            &["fleet", "sessions"][..],
            &["fleet", "sessions", "--json"][..],
            &["fleet", "sessions", "--host", "nuc"][..],
        ] {
            let o = run_home(home.path(), &db.stub, args);
            assert_eq!(o.status.code(), Some(1), "{args:?}: {how}");
            assert!(o.stdout.is_empty(), "{args:?}: {}", text(&o.stdout));
            let err = text(&o.stderr);
            assert_eq!(err.lines().count(), 1, "{err}");
            assert!(
                err.contains(&format!(
                    "fleet sessions: {}/.config/claudecat/fleet-allow.toml: ",
                    home.path().display()
                )) && err.contains(how)
                    && err.contains("no session will be started"),
                "{err}"
            );
        }
    }
}

#[test]
fn the_old_table_is_neither_read_nor_written_and_is_reported_once() {
    let db = sqlited();
    exec(
        &db,
        "CREATE TABLE claudecat_fleet_sessions (host TEXT NOT NULL, session TEXT NOT NULL, dir TEXT NOT NULL, name TEXT NOT NULL, start TEXT NOT NULL, extra TEXT NOT NULL DEFAULT '', enabled INTEGER NOT NULL DEFAULT 1, updated_at TEXT NOT NULL, PRIMARY KEY(host, session)); \
         INSERT INTO claudecat_fleet_sessions VALUES ('nuc', 'old', '~/x', 'Old', 'continue', '', 1, '2026-11-01T00:00:00Z');",
    );
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "nuc", "new", "--dir", "~/y", "--name", "New",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // the old row is as it was
    let guard = db.conn.lock().unwrap();
    let mut stmt = guard
        .prepare("SELECT host, session, dir, name, start, extra, CAST(enabled AS TEXT), updated_at FROM claudecat_fleet_sessions")
        .unwrap();
    let old: Vec<Vec<String>> = stmt
        .query_map([], |r| {
            Ok((0..8).map(|i| r.get::<_, String>(i).unwrap()).collect())
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        old,
        [vec![
            "nuc",
            "old",
            "~/x",
            "Old",
            "continue",
            "",
            "1",
            "2026-11-01T00:00:00Z"
        ]]
    );
    drop(stmt);
    drop(guard);
    // it is not read: only the new row is listed, in JSON and in text
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        (
            v.len(),
            v[0]["host"].as_str().unwrap(),
            v[0]["session"].as_str().unwrap(),
        ),
        (1, "nuc", "new")
    );
    let hint = "fleet sessions: the old table `claudecat_fleet_sessions` is still there; it is neither read nor written -- drop it once you have checked its rows";
    assert_eq!(text(&o.stderr).lines().collect::<Vec<_>>(), [hint]);
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr).lines().collect::<Vec<_>>(), [hint]);
    assert_eq!(
        text(&o.stdout).lines().map(squeeze).collect::<Vec<_>>(),
        [
            "監督：在",
            "SQUAD HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS ENV NUDGE NOTIFY WAKE_ON GROUP ALIASES AIB_NAME EN ROW REASON RUN ACTUAL PID ACTIVE HEALTH WAKE FLAG VARIANT SNAP",
            "- nuc new - continue New ~/y claude [] {} default - - - - new 1 ok - - - - - - - - -",
        ]
    );
    // without the old table nothing is said of it
    let clean = sqlited();
    let o = run(&clean.stub, &["fleet", "sessions", "--wide"]);
    assert!(
        !text(&o.stderr).contains("old table"),
        "{}",
        text(&o.stderr)
    );
    let o = run(
        &clean.stub,
        &[
            "fleet", "sessions", "set", "nuc", "s", "--dir", "/x", "--name", "n",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stderr),
        "fleet sessions set: warning: no machine has pushed under host `nuc`; it must be that machine's own name\nfleet sessions set: nuc/s has no group; give one with `claudecat fleet sessions set … --group <name>` (`set` replaces the whole row)\n"
    );
    // and not again on the listing
    let o = run(&clean.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(text(&o.stderr), "");
}

/// A nickname is shown beside its host in the `fleet` table and JSON, the table lined up by
/// terminal width (a CJK character takes two columns); a host without one shows a dash.
#[test]
fn nick_is_set_listed_shown_in_the_table_and_removed() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row(&db, "gpu", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    put_row(&db, "nuc", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    let o = run(&db.stub, &["fleet", "nick", "set", "gpu", "珠機"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    for bad in ["", "珠 機", "一二三四五六七八九十一二三四五六七"] {
        let o = run(&db.stub, &["fleet", "nick", "set", "gpu", bad]);
        assert_eq!(o.status.code(), Some(1), "{bad:?}");
    }
    let listed = json_of(&db.stub, &["fleet", "nick", "--json"]);
    assert_eq!(listed, json!([{"host": "gpu", "nick": "珠機"}]));
    let o = run(&db.stub, &["fleet"]);
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("監督："), "{out}");
    assert!(lines[1].starts_with("HOST  NICK  STATE"), "{out}");
    assert!(lines[2].starts_with("gpu   珠機  ok"), "{out}");
    assert!(lines[3].starts_with("nuc   -     ok"), "{out}");
    let v = json_of(&db.stub, &["fleet", "--json"]);
    assert_eq!(v[0]["nick"], "珠機");
    assert!(v[1].get("nick").is_none(), "{}", v[1]);
    assert_eq!(
        run(&db.stub, &["fleet", "nick", "rm", "gpu"]).status.code(),
        Some(0)
    );
    assert_eq!(
        run(&db.stub, &["fleet", "nick", "rm", "gpu"]).status.code(),
        Some(1)
    );
    assert_eq!(run(&db.stub, &["fleet", "nick"]).status.code(), Some(1));
}

#[test]
fn patrol_notify_is_set_shown_and_removed_in_a_table_made_when_it_is_missing() {
    let db = sqlited();
    let notify = |args: &[&str]| {
        let mut all = vec!["fleet", "patrol", "notify"];
        all.extend(args);
        let o = run(&db.stub, &all);
        (
            o.status.code().unwrap_or(-1),
            text(&o.stdout).trim_end().to_owned(),
            text(&o.stderr),
        )
    };
    // no table yet: made, and nothing set
    assert_eq!(notify(&[]), (0, "-".to_owned(), String::new()));
    assert_eq!(
        json_of(&db.stub, &["fleet", "patrol", "notify", "--json"]),
        json!({"patrol_notify": null})
    );
    for bad in ["nonsense", "aib:board", "aib:board:-x", "aib:bo ard:to"] {
        let (code, out, err) = notify(&["set", bad]);
        assert_eq!((code, out.as_str()), (1, ""), "{bad}");
        assert!(err.contains("notify must be aib:<board>:<to>"), "{err}");
    }
    assert_eq!(notify(&[]).1, "-", "nothing of a refused value is written");
    assert_eq!(notify(&["set", "aib:claude-code:first"]).0, 0);
    assert_eq!(notify(&["set", "aib:claude-code:NUC"]).0, 0);
    assert_eq!(notify(&[]).1, "aib:claude-code:NUC");
    assert_eq!(
        json_of(&db.stub, &["fleet", "patrol", "notify", "--json"]),
        json!({"patrol_notify": "aib:claude-code:NUC"})
    );
    let stored: (String, String) = db
        .conn
        .lock()
        .unwrap()
        .query_row("SELECT key, value FROM claudecat_fleet_settings", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        stored,
        ("patrol_notify".to_owned(), "aib:claude-code:NUC".to_owned())
    );
    // another writer's value: shown escaped, and said to be unused
    exec(
        &db,
        "UPDATE claudecat_fleet_settings SET value = 'x\u{1b}[2J'",
    );
    let (code, out, err) = notify(&[]);
    assert_eq!(code, 0);
    assert!(!has_raw_hidden(out.as_bytes()) && !has_raw_hidden(err.as_bytes()));
    assert!(err.contains("the value set is not used"), "{err}");
    assert_eq!(notify(&["rm"]).0, 0);
    assert_eq!(notify(&[]).1, "-");
    let (code, _, err) = notify(&["rm"]);
    assert_eq!(code, 1);
    assert!(err.contains("it is not set"), "{err}");
}

#[test]
fn patrol_always_on_is_set_shown_and_removed_in_a_table_made_when_it_is_missing() {
    let db = sqlited();
    let always_on = |args: &[&str]| {
        let mut all = vec!["fleet", "patrol", "always-on"];
        all.extend(args);
        let o = run(&db.stub, &all);
        (
            o.status.code().unwrap_or(-1),
            text(&o.stdout).trim_end().to_owned(),
            text(&o.stderr),
        )
    };
    // nothing set: `-`, and `null` in JSON -- nothing claimed
    assert_eq!(always_on(&[]), (0, "-".to_owned(), String::new()));
    assert_eq!(
        json_of(&db.stub, &["fleet", "patrol", "always-on", "--json"]),
        json!({"always_on": null})
    );
    // a value that is no host list is refused and nothing is written
    let (code, out, err) = always_on(&["set", ""]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.contains("must be non-empty"), "{err}");
    assert_eq!(always_on(&[]).1, "-");
    // set replaces the whole list; a host named twice is kept once
    assert_eq!(
        always_on(&["set", "nuc", "mgpu", "nuc"]).0,
        0,
        "{}",
        always_on(&[]).2
    );
    assert_eq!(always_on(&[]).1, "nuc\nmgpu");
    assert_eq!(
        json_of(&db.stub, &["fleet", "patrol", "always-on", "--json"]),
        json!({"always_on": ["nuc", "mgpu"]})
    );
    let stored: String = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT value FROM claudecat_fleet_settings WHERE key = 'always_on'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, r#"["nuc","mgpu"]"#);
    assert_eq!(always_on(&["set", "red"]).0, 0);
    assert_eq!(always_on(&[]).1, "red", "set replaces, never appends");
    // another writer's value: not shown at all -- `-` (an empty list in JSON) -- and
    // said to be unused; nothing of the value reaches either stream
    exec(
        &db,
        "UPDATE claudecat_fleet_settings SET value = 'x\u{1b}[2J'",
    );
    let (code, out, err) = always_on(&[]);
    assert_eq!(code, 0);
    assert_eq!(out, "-", "the unreadable value itself is never shown");
    assert!(!out.contains('x') && !err.contains('x'), "{out} / {err}");
    assert!(!has_raw_hidden(out.as_bytes()) && !has_raw_hidden(err.as_bytes()));
    assert!(err.contains("the value set is not used"), "{err}");
    let (code, out, _err) = always_on(&["--json"]);
    assert_eq!(code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({"always_on": []}),
        "JSON shows the empty list, never the unreadable value"
    );
    assert_eq!(always_on(&["rm"]).0, 0);
    assert_eq!(always_on(&[]).1, "-");
    let (code, _, err) = always_on(&["rm"]);
    assert_eq!(code, 1);
    assert!(err.contains("it is not set"), "{err}");
}

#[test]
fn report_stale_min_is_set_shown_and_removed_and_bad_values_refused() {
    let db = sqlited();
    let stale = |args: &[&str]| {
        let mut all = vec!["fleet", "report-stale-min"];
        all.extend(args);
        let o = run(&db.stub, &all);
        (
            o.status.code().unwrap_or(-1),
            text(&o.stdout).trim_end().to_owned(),
            text(&o.stderr),
        )
    };
    // not set: the default stands, shown as what is in effect
    assert_eq!(stale(&[]), (0, "30".to_owned(), String::new()));
    assert_eq!(
        json_of(&db.stub, &["fleet", "report-stale-min", "--json"]),
        json!({"report_stale_min": 30})
    );
    // (`-1` never reaches the setter: clap reads it as a flag; the parser test covers it)
    for bad in ["0", "1.5", "abc", ""] {
        let (code, out, err) = stale(&["set", bad]);
        assert_eq!((code, out.as_str()), (1, ""), "{bad:?}");
        assert!(err.contains("must be a positive integer"), "{err}");
    }
    assert_eq!(stale(&[]).1, "30", "nothing of a refused value is written");
    let (code, out, _) = stale(&["set", "45"]);
    assert_eq!((code, out.as_str()), (0, "saved: report_stale_min=45"));
    assert_eq!(stale(&[]).1, "45");
    assert_eq!(
        json_of(&db.stub, &["fleet", "report-stale-min", "--json"]),
        json!({"report_stale_min": 45})
    );
    let stored: (String, String) = db
        .conn
        .lock()
        .unwrap()
        .query_row("SELECT key, value FROM claudecat_fleet_settings", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(stored, ("report_stale_min".to_owned(), "45".to_owned()));
    // another writer's bad value: 30 is used, and one line says why
    exec(&db, "UPDATE claudecat_fleet_settings SET value = 'abc'");
    let (code, out, err) = stale(&[]);
    assert_eq!((code, out.as_str()), (0, "30"));
    assert!(
        err.contains("is not a positive integer of minutes"),
        "{err}"
    );
    assert_eq!(stale(&["rm"]).0, 0);
    assert_eq!(stale(&[]).1, "30");
    let (code, _, err) = stale(&["rm"]);
    assert_eq!(code, 1);
    assert!(err.contains("it is not set"), "{err}");
}

/// A host silent for hours: `fleet` says STALE, `fleet sessions` says ? (yes 3h ago) with its
/// old word in `last_seen` and `actual` null — until the fleet's limit is raised past its age,
/// and again where the stored limit is bad (30 then stands, with one stderr line).
#[test]
fn a_silent_hosts_old_report_is_stale_until_the_limit_is_raised() {
    use claudecat::fleet::rfc3339_utc;
    use claudecat::fleet_ensure::{DesiredSession, UndesiredSession};
    let db = sqlited();
    let at = now();
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "nuc", "bsrnuc", "--dir", "~/c/y", "--name", "Bsr",
            "--group", "bsr",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    push_snapshot(
        &db,
        &pushed_snapshot(
            at,
            "nuc",
            10_800,
            vec![DesiredSession {
                question: None,
                session: "bsrnuc".to_owned(),
                window: None,
                enabled: true,
                state: "ok".to_owned(),
                running: Some(true),
                pid: Some(4242),
                pid_start: None,
                activity_at: Some(rfc3339_utc(at - 10_900)),
                session_id: None,
                health: Some("busy".to_owned()),
                health_unknown: None,
                wake: None,
                flag: None,
                variant: None,
                model: None,
                program: None,
            }],
            vec![UndesiredSession {
                question: None,
                tmux: "stray".to_owned(),
                pid: 9,
                cwd: Some("/srv/stray".to_owned()),
                running: true,
                activity_at: None,
                session_id: None,
                health: Some("idle".to_owned()),
                health_unknown: None,
                flag: "running-not-desired".to_owned(),
                variant: None,
                model: None,
            }],
        ),
    );
    // the fleet table: STALE, with its footnote
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(
        out.lines()
            .any(|l| l.split_whitespace().any(|w| w == "STALE")),
        "{out}"
    );
    assert!(
        out.contains("STALE = no report for longer than the limit"),
        "{out}"
    );
    // the sessions table and JSON: then, not now
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains("? (yes 3h ago)"), "{out}");
    assert!(out.contains("? = stale report"), "{out}");
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let of = |session: &str| v.iter().find(|l| l["session"] == session).unwrap().clone();
    for session in ["bsrnuc", "stray"] {
        let line = of(session);
        assert_eq!(line["run_state"], "stale", "{line:?}");
        assert_eq!(line["actual"], Value::Null, "{line:?}");
        assert_eq!(line["last_seen"]["running"], json!(true), "{line:?}");
        assert_eq!(line["snapshot_at"], rfc3339_utc(at - 10_800), "{line:?}");
    }
    // raise the fleet limit past three hours: the same report is fresh again
    let o = run(&db.stub, &["fleet", "report-stale-min", "set", "720"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let line = v.iter().find(|l| l["session"] == "bsrnuc").unwrap();
    assert_eq!(line["run_state"], "running");
    assert_eq!(line["actual"]["running"], json!(true));
    assert_eq!(line["last_seen"], Value::Null);
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(!out.contains("STALE ="), "{out}");
    // pick takes a STALE row as an IDLE one, so it has no use for the limit and does not ask
    let before = db.stub.requests.lock().unwrap().len();
    run(&db.stub, &["fleet", "pick"]);
    let asked = format!("{:?}", &db.stub.requests.lock().unwrap()[before..]);
    assert!(asked.contains("FROM claudecat_fleet "), "{asked}");
    assert!(!asked.contains("claudecat_fleet_settings"), "{asked}");
    // a bad stored value: one stderr line, and 30 stands again
    exec(&db, "UPDATE claudecat_fleet_settings SET value = 'abc'");
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let err = text(&o.stderr);
    assert_eq!(
        err.lines()
            .filter(|l| l.contains("report_stale_min"))
            .count(),
        1,
        "{err}"
    );
    assert!(
        err.contains("is not a positive integer of minutes"),
        "{err}"
    );
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v[0]["run_state"], "stale");
}

/// The settings table unreadable: one stderr line (the Turso error in it escaped, so it stays
/// one line whatever it carries), the default limit, and the listing goes on.
#[test]
fn an_unreadable_stale_limit_falls_back_to_the_default_with_one_line() {
    use claudecat::fleet_ensure::DesiredSession;
    let db = faulty(|_, sql| {
        sql.starts_with("SELECT value FROM claudecat_fleet_settings")
            .then(|| "cannot reach Turso\n\u{1b}[31mred".to_owned())
    });
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", "nuc", "bsrnuc", "--dir", "~/c/y", "--name", "Bsr",
            "--group", "bsr",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    push_snapshot(
        &db,
        &pushed_snapshot(
            now(),
            "nuc",
            3_600,
            vec![DesiredSession {
                question: None,
                session: "bsrnuc".to_owned(),
                window: None,
                enabled: true,
                state: "ok".to_owned(),
                running: Some(true),
                pid: Some(4242),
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
            }],
            vec![],
        ),
    );
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let err = text(&o.stderr);
    assert_eq!(
        err.lines()
            .filter(|l| l.contains("report_stale_min"))
            .count(),
        1,
        "{err}"
    );
    assert!(err.contains("cannot be read"), "{err}");
    assert!(
        err.contains("\\u{a}") && err.contains("\\u{1b}"),
        "the Turso error is escaped onto the one line: {err:?}"
    );
    assert!(!err.contains('\u{1b}'), "{err:?}");
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v[0]["run_state"], "stale", "{v:?}");
    assert_eq!(v[0]["actual"], Value::Null);
}

/// No raw control, C1 or bidi/zero-width character may reach the terminal.
fn has_raw_hidden(bytes: &[u8]) -> bool {
    text(bytes)
        .chars()
        .any(|c| (c.is_control() && c != '\n') || claudecat::fleet_sessions::is_invisible_format(c))
}

/// Another writer can put anything in the shared nick table: what is shown comes out escaped or
/// as a dash with a line on stderr naming the host, and the hosts are listed all the same.
#[test]
fn hostile_nick_rows_are_never_shown_raw() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, claudecat::fleet_nicks::CREATE_NICKS_SQL);
    let long = "x".repeat(40);
    let hostile = [
        ("esc", "\u{1b}[2J\u{1b}]0;x\u{7}"),
        ("c1", "a\u{9b}31m"),
        ("bidi", "ab\u{202e}cd"),
        ("empty", ""),
        ("long", long.as_str()),
    ];
    for (host, nick) in hostile {
        put_row(&db, host, 60, Ok(new_status(0.5, 9000, 6.0, &[])));
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO claudecat_fleet_nicks (host, nick, updated_at) VALUES (?, ?, 'x')",
                rusqlite::params![host, nick],
            )
            .unwrap();
    }
    for args in [
        &["fleet"][..],
        &["fleet", "--json"],
        &["fleet", "nick"],
        &["fleet", "nick", "--json"],
    ] {
        let o = run(&db.stub, args);
        let err = text(&o.stderr);
        assert!(
            !has_raw_hidden(&o.stdout),
            "{args:?}: {:?}",
            text(&o.stdout)
        );
        assert!(!has_raw_hidden(&o.stderr), "{args:?}: {err:?}");
        for (host, _) in hostile {
            assert!(
                err.contains(&format!("fleet: the nickname of {host} is not shown: ")),
                "{args:?}: {err}"
            );
        }
        if args == ["fleet"] || args == ["fleet", "--json"] {
            assert_eq!(o.status.code(), Some(0), "{err}");
        }
    }
    let out = text(&run(&db.stub, &["fleet"]).stdout);
    for (host, _) in hostile {
        let line = out.lines().find(|l| l.starts_with(host)).unwrap();
        assert_eq!(line.split_whitespace().nth(1), Some("-"), "{out}");
    }
    let v = json_of_loose(&db.stub, &["fleet", "--json"]);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("nick").is_none()),
        "{v}"
    );
}

/// `fleet --json` shows DEL and C1 characters of a host name escaped, as the other commands do.
#[test]
fn fleet_json_shows_c1_and_del_escaped() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row(
        &db,
        "h\u{9b}x\u{7f}",
        60,
        Ok(new_status(0.5, 9000, 6.0, &[])),
    );
    let o = run(&db.stub, &["fleet", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(!has_raw_hidden(&o.stdout), "{:?}", text(&o.stdout));
    assert!(
        text(&o.stdout).contains(r"h\\u{9b}x\\u{7f}"),
        "{}",
        text(&o.stdout)
    );
}

/// `json_of` without the demand of a silent stderr.
fn json_of_loose(s: &Stub, args: &[&str]) -> Value {
    let o = run(s, args);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

/// A nick table that cannot be read is one stderr line and no reason to hide the hosts.
#[test]
fn an_unreadable_nick_table_leaves_the_hosts_shown_with_dashes() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    exec(&db, "CREATE TABLE claudecat_fleet_nicks (host TEXT)");
    put_row(&db, "gpu", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    put_row(&db, "nuc", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    for host in ["gpu", "nuc"] {
        let line = out.lines().find(|l| l.starts_with(host)).unwrap();
        assert_eq!(line.split_whitespace().nth(1), Some("-"), "{out}");
    }
    let err = text(&o.stderr);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(
        err.starts_with("fleet: the nicknames cannot be read: "),
        "{err}"
    );
    assert!(!err.contains("fleet nick:"), "the prefix once: {err}");
}

/// A nick table that does not exist yet is made by the read: no host has a nickname, no complaint.
#[test]
fn a_missing_nick_table_is_made_and_shows_dashes() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_row(&db, "gpu", 60, Ok(new_status(0.5, 9000, 6.0, &[])));
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "");
    let out = text(&o.stdout);
    assert_eq!(
        out.lines().nth(2).unwrap().split_whitespace().nth(1),
        Some("-"),
        "{out}"
    );
}

/// `fleet nick` lines its table up by width, a second `set` replaces, and `.` is this machine.
#[test]
fn nick_table_with_cjk_set_twice_and_dot_for_this_machine() {
    let db = sqlited();
    assert_eq!(
        run(&db.stub, &["fleet", "nick", "set", "gpu", "珠機"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run(&db.stub, &["fleet", "nick", "set", "nuc", "ab"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        run(&db.stub, &["fleet", "nick", "set", "gpu", "新名"])
            .status
            .code(),
        Some(0)
    );
    let out = text(&run(&db.stub, &["fleet", "nick"]).stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert_eq!(squeeze(lines[0]), "HOST NICK", "{out}");
    assert_eq!(squeeze(lines[1]), "gpu 新名", "{out}");
    assert_eq!(squeeze(lines[2]), "nuc ab", "{out}");
    assert!(!out.contains("珠機"), "{out}");
    let o = run(&db.stub, &["fleet", "nick", "set", ".", "本機"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let listed = json_of(&db.stub, &["fleet", "nick", "--json"]);
    assert!(
        listed
            .as_array()
            .unwrap()
            .contains(&json!({"host": this_host(), "nick": "本機"})),
        "{listed}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn caps_migrate_and_filter_with_checkouts() {
    let db = sqlited();
    exec(&db, "CREATE TABLE claudecat_fleet_hosts (host TEXT PRIMARY KEY, ssh TEXT NOT NULL, updated_at TEXT NOT NULL)");
    exec(
        &db,
        "INSERT INTO claudecat_fleet_hosts VALUES ('old', 'u@old', '2026-01-01T00:00:00Z')",
    );
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    let mut status = new_status(0.5, 9000, 6.0, &[]);
    // put_row accepts a status document; add checkout data to the snapshot payload afterwards.
    put_row(&db, "gpu", 60, Ok(status.take()));
    {
        let conn = db.conn.lock().unwrap();
        let payload: String = conn
            .query_row(
                "SELECT payload FROM claudecat_fleet WHERE host='gpu'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let mut value: Value = serde_json::from_str(&payload).unwrap();
        value["checkouts"] = json!(["~/c/repo"]);
        conn.execute(
            "UPDATE claudecat_fleet SET payload=? WHERE host='gpu'",
            [&value.to_string()],
        )
        .unwrap();
    }
    let o = run(
        &db.stub,
        &[
            "fleet", "hosts", "set", "gpu", "u@gpu", "--cap", "heavy", "--cap", "gpu",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let table = run(&db.stub, &["fleet", "hosts"]);
    assert!(text(&table.stdout).contains("heavy,gpu"));
    let listed = json_of(&db.stub, &["fleet", "hosts", "--json"]);
    assert_eq!(listed[0]["caps"], json!(["heavy", "gpu"]));
    assert_eq!(listed[1]["caps"], json!([]));
    let picked = json_of(
        &db.stub,
        &[
            "fleet",
            "pick",
            "--checkout",
            "~/c/repo",
            "--cap",
            "heavy",
            "--json",
        ],
    );
    assert_eq!(hosts(&picked), ["gpu"]);
    assert_eq!(picked[0]["caps"], json!(["heavy", "gpu"]));
    assert_eq!(picked[0]["checkouts_known"], true);
    for args in [
        &["fleet", "pick", "--cap", "other"][..],
        &["fleet", "pick", "--checkout", "~/c/missing"][..],
    ] {
        assert_eq!(run(&db.stub, args).status.code(), Some(1));
    }
    let bad = run(&db.stub, &["fleet", "pick", "--checkout", "relative"]);
    assert_eq!(bad.status.code(), Some(2));
    assert_eq!(text(&bad.stderr).lines().count(), 1);
}

#[test]
fn hosts_table_and_json_list_how_each_host_is_reached() {
    let db = sqlited();
    for (host, ssh) in [("zzz", "yanggf@100.69.52.22:2222"), ("aaa", "u@h")] {
        let o = run(&db.stub, &["fleet", "hosts", "set", host, ssh]);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    }
    let o = run(&db.stub, &["fleet", "hosts"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // written out by hand: two spaces between columns, SSH 24 wide (the longest value), and
    // nothing follows `ok`
    let ssh = format!("{:<24}", "yanggf@100.69.52.22:2222");
    assert_eq!(
        text(&o.stdout),
        format!(
            "HOST  {:<24}  CAPS  STATE  REASON\naaa   {:<24}  -     ok\nzzz   {ssh}  -     ok\n",
            "SSH", "u@h"
        )
    );
    let o = run(&db.stub, &["fleet", "hosts", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let stamps: Vec<&str> = v
        .iter()
        .map(|r| r["updated_at"].as_str().unwrap())
        .collect();
    assert!(
        stamps.iter().all(|s| s.len() == 20 && s.ends_with('Z')),
        "{stamps:?}"
    );
    assert_eq!(
        v.iter()
            .map(|r| (
                r["host"].as_str().unwrap(),
                r["ssh"].as_str().unwrap(),
                r.as_object().unwrap().len(),
                r["state"].as_str().unwrap(),
            ))
            .collect::<Vec<_>>(),
        [
            ("aaa", "u@h", 5, "ok"),
            ("zzz", "yanggf@100.69.52.22:2222", 5, "ok")
        ]
    );
    assert!(!text(&o.stdout).contains("TOPSECRET"));
    // an empty table is still exit 1 here, with the way to fill it
    let empty = sqlited();
    let o = run(&empty.stub, &["fleet", "hosts"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet hosts: none recorded; add one with `claudecat fleet hosts set <host> user@addr[:port]`"
    );
}

#[test]
fn hosts_set_refuses_local_and_anything_but_user_at_host_port() {
    let db = sqlited();
    for bad in [
        "local",
        "Local",
        "-oProxyCommand=touch /tmp/pwned@x",
        "@",
        "a@b:xyz",
        "a@b@c",
        "a@b:0",
        "a@b:65536",
        "100.93.98.4",
        "yanggf @100.93.98.4",
        "yanggf@100.93.98.4 2222",
    ] {
        // `--` first, so that the parser passes a value which starts with `-` on to the rule
        let o = run(&db.stub, &["fleet", "hosts", "set", "gpu", "--", bad]);
        assert_eq!(o.status.code(), Some(1), "{bad:?}");
        let err = text(&o.stderr);
        assert!(
            err.trim()
                .starts_with("fleet hosts set: ssh must be `user@host[:port]`"),
            "{bad:?}: {err}"
        );
        assert!(!err.contains("TOPSECRET"), "{bad:?}: {err}");
    }
    assert!(db.stub.requests.lock().unwrap().is_empty());
    let o = run(
        &db.stub,
        &["fleet", "hosts", "set", "gpu", "yanggf@100.69.52.22:2222"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "saved: gpu ssh=yanggf@100.69.52.22:2222"
    );
    // `.` is stored as this machine's name
    let o = run(&db.stub, &["fleet", "hosts", "set", ".", "u@h:22"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        format!("saved: {} ssh=u@h:22", this_host())
    );
    // the port is optional
    run(&db.stub, &["fleet", "hosts", "set", "nuc", "u@100.93.98.4"]);
    let o = run(&db.stub, &["fleet", "hosts", "--json"]);
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let mut reached: Vec<(&str, &str)> = v
        .iter()
        .map(|r| (r["host"].as_str().unwrap(), r["ssh"].as_str().unwrap()))
        .collect();
    let me = this_host();
    let mut expected = vec![
        ("gpu", "yanggf@100.69.52.22:2222"),
        ("nuc", "u@100.93.98.4"),
        (me.as_str(), "u@h:22"),
    ];
    reached.sort_unstable();
    expected.sort_unstable();
    assert_eq!(reached, expected);
    // set replaces: one row per host
    run(&db.stub, &["fleet", "hosts", "set", "gpu", "v@gpu:2223"]);
    let o = run(&db.stub, &["fleet", "hosts"]);
    assert!(
        text(&o.stdout)
            .lines()
            .any(|l| squeeze(l) == "gpu v@gpu:2223 - ok"),
        "{}",
        text(&o.stdout)
    );
    for host in ["gpu", "nuc", "."] {
        let o = run(&db.stub, &["fleet", "hosts", "rm", host]);
        assert_eq!(o.status.code(), Some(0), "{host}: {}", text(&o.stderr));
        assert_eq!(
            text(&o.stdout).trim(),
            format!(
                "removed: {}",
                if host == "." {
                    this_host()
                } else {
                    host.to_owned()
                }
            )
        );
    }
    let o = run(&db.stub, &["fleet", "hosts", "rm", "gpu"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(text(&o.stderr).trim(), "fleet hosts rm: no such host: gpu");
}

#[test]
fn sessions_and_hosts_without_config_print_the_one_step_fix_and_exit_1() {
    let t = tempfile::tempdir().unwrap();
    let commands = [
        &["fleet", "sessions"][..],
        &["fleet", "sessions", "--json"][..],
        &["fleet", "hosts"][..],
        &[
            "fleet", "sessions", "set", "nuc", "s", "--dir", "/x", "--name", "n",
        ][..],
        &["fleet", "sessions", "rm", "nuc", "s"][..],
        &["fleet", "hosts", "set", "nuc", "u@h"][..],
        &["fleet", "hosts", "rm", "nuc"][..],
    ];
    for args in commands {
        let o = claudecat_command(t.path())
            .args(args)
            .env_remove("CLAUDECAT_FLEET_URL")
            .env_remove("CLAUDECAT_FLEET_TOKEN")
            .env("CORT_MEMORY_DIR", t.path())
            .env("HOME", t.path())
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert_eq!(text(&o.stderr).trim(), NO_CONFIG, "{args:?}");
        assert!(o.stdout.is_empty(), "{args:?}");
    }
}

// ---- the fixes of the review ------------------------------------------------------

#[test]
fn hosts_reports_a_row_that_cannot_be_used_as_invalid_and_drops_none() {
    let db = sqlited();
    let why = "ssh must be `user@host[:port]`: a user of A-Z a-z _ 0-9 . - (32 at most), a host of A-Z a-z 0-9 . - (253 at most) and a port 1-65535; `local` is not accepted, got -oProxyCommand=evil@x";
    // a table another hand made: `ssh` may be NULL in it, and `CREATE TABLE IF NOT EXISTS`
    // leaves it as it is
    exec(
        &db,
        "CREATE TABLE claudecat_fleet_hosts (host TEXT PRIMARY KEY, ssh TEXT, updated_at TEXT);
         INSERT INTO claudecat_fleet_hosts VALUES
           ('evil', '-oProxyCommand=evil@x', '2026-11-28T00:00:00Z'),
           ('none', NULL, '2026-11-28T00:00:00Z'),
           ('good', 'u@h', '2026-11-28T00:00:00Z')",
    );
    let o = run(&db.stub, &["fleet", "hosts"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout).lines().map(squeeze).collect();
    assert_eq!(lines.len(), 4, "no row is dropped: {lines:?}");
    assert_eq!(lines[0], "HOST SSH CAPS STATE REASON");
    assert_eq!(
        lines[1],
        format!("evil -oProxyCommand=evil@x - invalid {why}")
    );
    assert_eq!(lines[2], "good u@h - ok");
    assert_eq!(lines[3], "none - - invalid cannot be read: ssh is NULL");
    let o = run(&db.stub, &["fleet", "hosts", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let stamps: Vec<&str> = v
        .iter()
        .map(|r| r["updated_at"].as_str().unwrap())
        .collect();
    assert!(
        stamps.iter().all(|s| *s == "2026-11-28T00:00:00Z"),
        "{stamps:?}"
    );
    assert_eq!(
        v.iter()
            .map(|r| (
                r["host"].as_str().unwrap(),
                r["state"].as_str().unwrap(),
                r["reason"].as_str().unwrap_or(""),
            ))
            .collect::<Vec<_>>(),
        [
            ("evil", "invalid", why),
            ("good", "ok", ""),
            ("none", "invalid", "cannot be read: ssh is NULL"),
        ]
    );
    // the refused value is still shown, as text; a row that cannot be read has none to show
    assert_eq!(v[0]["ssh"], json!("-oProxyCommand=evil@x"));
    assert_eq!(v[0].as_object().unwrap().len(), 6);
    assert_eq!(v[1].as_object().unwrap().len(), 5);
    assert_eq!(v[2]["ssh"], Value::Null);
    assert_eq!(v[2].as_object().unwrap().len(), 5);
    // the listing wrote nothing
    let wrote = db
        .stub
        .requests
        .lock()
        .unwrap()
        .iter()
        .flat_map(|(_, body)| body["requests"].as_array().unwrap().clone())
        .filter(|r| {
            matches!(
                r["stmt"]["sql"]
                    .as_str()
                    .unwrap_or("")
                    .split_whitespace()
                    .next(),
                Some("INSERT") | Some("UPDATE") | Some("DELETE") | Some("DROP")
            )
        })
        .count();
    assert_eq!(wrote, 0);
}

#[test]
fn a_row_that_cannot_be_read_still_claims_its_directory() {
    let db = sqlited();
    exec(&db, claudecat::fleet_sessions::CREATE_SESSIONS_SQL);
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES \
         ('nuc', 'broken', '/claudecat-test/work', 'n', 'continue', 'claude', 'not json', 1, '2026-99-99T99:99:99Z')",
    );
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "nuc",
            "other",
            "--dir",
            "/claudecat-test/work/",
            "--name",
            "Other",
        ],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
    assert_eq!(
        text(&o.stderr).trim(),
        "fleet sessions set: dir `/claudecat-test/work/` on host nuc is already session `broken`'s directory (one row per host and directory)"
    );
    // nothing was written for it
    let n: i64 = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM claudecat_fleet_sessions_v2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
    // the same directory on another host is not claimed by it
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "gpu",
            "other",
            "--dir",
            "/claudecat-test/work",
            "--name",
            "Other",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // the listing holds the broken row to the rules too
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(v.len(), 2);
    let broken = v
        .iter()
        .find(|r| r["session"] == json!("broken"))
        .expect("the broken row is listed");
    assert_eq!(broken["state"], json!("invalid"));
    assert_eq!(
        broken["reason"],
        json!("cannot be read: args is not a JSON array of strings")
    );
}

#[test]
fn on_its_own_host_two_rows_in_one_directory_are_both_invalid() {
    let db = sqlited();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("real")).unwrap();
    std::os::unix::fs::symlink("real", home.path().join("link")).unwrap();
    exec(&db, claudecat::fleet_sessions::CREATE_SESSIONS_SQL);
    let me = this_host();
    // written from another machine, where the link does not lead where it does here
    exec(
        &db,
        &format!(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES \
             ('{me}', 'first', '~/real', 'First', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z'), \
             ('{me}', 'link', '~/link/', 'Link', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z'), \
             ('{me}', 'own', '~/own', 'Own', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')"
        ),
    );
    let one = "(one row per host and directory)";
    let o = run_home(home.path(), &db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 3);
    let said: Vec<(&str, &str, String)> = v
        .iter()
        .map(|r| {
            (
                r["session"].as_str().unwrap(),
                r["state"].as_str().unwrap(),
                r["reason"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            (
                "first",
                "invalid",
                format!("dir `~/real` is already session `link`'s directory on this host {one}")
            ),
            (
                "link",
                "invalid",
                format!("dir `~/link/` is already session `first`'s directory on this host {one}")
            ),
            ("own", "ok", String::new()),
        ]
    );
    let o = run_home(home.path(), &db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout).lines().map(squeeze).collect();
    assert_eq!(lines.len(), 5);
    for (line, session, mine, other) in [
        (2, "first", "~/real", "link"),
        (3, "link", "~/link/", "first"),
    ] {
        assert!(
            lines[line].contains(&format!(" {session} - continue "))
                && lines[line].ends_with(&format!(
                " invalid dir `{mine}` is already session `{other}`'s directory on this host {one} - - - - - - - - -"
            )),
            "{}",
            lines[line]
        );
    }
    assert!(
        lines[4].ends_with(
            " own - continue Own ~/own claude [] {} default - - - - own 1 ok - - - - - - - - -"
        ),
        "{}",
        lines[4]
    );
    // another host's rows are not guessed at from here: same text, no link followed
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES \
         ('nuc', 'first', '/claudecat-test/real', 'First', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z'), \
         ('nuc', 'link', '/claudecat-test/link', 'Link', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')",
    );
    let o = run_home(
        home.path(),
        &db.stub,
        &["fleet", "sessions", "--host", "nuc", "--json"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let states: Vec<&str> = v.iter().map(|r| r["state"].as_str().unwrap()).collect();
    assert_eq!(states, ["ok", "ok"]);
}

#[test]
fn no_control_character_of_a_row_reaches_the_terminal_in_the_table_or_the_json() {
    let db = sqlited();
    exec(&db, claudecat::fleet_sessions::CREATE_SESSIONS_SQL);
    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, window, dir, name, start, launcher, args, enabled, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params![
                "gpu",
                "ctl",
                "w\u{9b}1",
                "/x",
                "a\u{9b}b",
                "continue",
                "claude",
                r#"["--remote-control","a\u0003b\u007fc\u009bd"]"#,
                1,
                "2026-11-28T00:00:00Z"
            ],
        )
        .unwrap();
    for args in [
        &["fleet", "sessions", "--wide"][..],
        &["fleet", "sessions", "--json"][..],
    ] {
        let o = run(&db.stub, args);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", text(&o.stderr));
        let out = text(&o.stdout);
        // C0 (JSON's own escape in the table, text in the JSON), DEL and C1: as text
        let written = if args.contains(&"--json") {
            r"a\\u{3}b\\u{7f}c\\u{9b}d"
        } else {
            r"a\u0003b\u{7f}c\u{9b}d"
        };
        assert!(out.contains(written), "{args:?}: {out}");
        let raw: String = out
            .chars()
            .filter(|c| c.is_control() && *c != '\n')
            .collect();
        assert!(raw.is_empty(), "{args:?}: {raw:?}");
        let window = if args.contains(&"--json") {
            r"w\\u{9b}1"
        } else {
            r"w\u{9b}1"
        };
        assert!(out.contains(window), "{args:?}: {out}");
        // the row is there, and it says why it cannot run
        assert!(out.contains("invalid"), "{args:?}: {out}");
        assert!(
            out.contains("window must be 1-64 of A-Z a-z 0-9 _ -"),
            "{args:?}: {out}"
        );
    }
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0]["session"], json!("ctl"));
    assert_eq!(v[0]["state"], json!("invalid"));
    // the JSON shows the same text as the table
    assert_eq!(
        v[0]["args"],
        json!(["--remote-control", r"a\u{3}b\u{7f}c\u{9b}d"])
    );
    assert_eq!(v[0]["window"], json!(r"w\u{9b}1"));
    assert_eq!(v[0]["name"], json!(r"a\u{9b}b"));
}

#[test]
fn an_allowlist_behind_a_link_or_in_a_directory_others_can_write_is_refused_not_replaced_by_the_defaults(
) {
    use std::os::unix::fs::PermissionsExt;
    let db = sqlited();
    let o = run(
        &db.stub,
        &[
            "fleet",
            "sessions",
            "set",
            "gpu",
            "bsrgpu",
            "--dir",
            "~/b/x",
            "--name",
            "Bsr gpu",
            "--launcher",
            "zcode",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // a file that would allow the launcher
    let home = home_with_allow("launchers = [\"claude\", \"zcode\"]\n", 0o600);
    let dir = home.path().join(".config/claudecat");
    let path = dir.join("fleet-allow.toml");
    let good = dir.join("good.toml");
    std::fs::rename(&path, &good).unwrap();
    let refused = |how: &str| {
        for args in [
            &["fleet", "sessions"][..],
            &["fleet", "sessions", "--json"][..],
            &["fleet", "sessions", "--host", "gpu"][..],
        ] {
            let o = run_home(home.path(), &db.stub, args);
            assert_eq!(o.status.code(), Some(1), "{args:?}: {how}");
            assert!(o.stdout.is_empty(), "{args:?}: {how}: {}", text(&o.stdout));
            let err = text(&o.stderr);
            assert_eq!(err.lines().count(), 1, "{args:?}: {how}: {err}");
            assert!(
                err.contains(&format!("fleet sessions: {}: ", path.display()))
                    && err.contains(how)
                    && err.contains("no session will be started"),
                "{args:?}: {how}: {err}"
            );
        }
    };
    // a link to the good file
    std::os::unix::fs::symlink(&good, &path).unwrap();
    refused("symbolic link");
    // a link to nothing
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("nowhere.toml", &path).unwrap();
    refused("symbolic link");
    // the good file, in a directory others can write to: they could swap the file for theirs
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&good, &path).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    refused("directory that holds the allowlist");
    // and where it belongs
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let o = run_home(home.path(), &db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((v.len(), v[0]["state"].as_str().unwrap()), (1, "ok"));
}

fn wait_for(s: &Stub, n: usize) -> usize {
    for _ in 0..50 {
        if s.requests.lock().unwrap().len() >= n {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    s.requests.lock().unwrap().len()
}

/// The one command of this file with the background push on, whatever the host running the
/// tests has set: it is for the tests of that push. The fleet is `s` and HOME is `data`, so the
/// push can reach nothing but the stub. Run it with `run_to_the_end` only.
fn autopush_command(s: &Stub, data: &std::path::Path) -> Command {
    let mut cmd = claudecat_command(data);
    cmd.env("CLAUDECAT_FLEET_AUTOPUSH", "1")
        .env("CLAUDECAT_FLEET_URL", &s.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("HOME", data)
        .env("CLAUDECAT_DATA_DIR", data)
        .env("CLAUDECAT_GATE_DIR", data.join("gate"));
    cmd
}

/// `cmd` (from `autopush_command`) with no fleet env config at all and cort's config
/// directory at `cort`: what the broken-config and no-config autopush tests run. Named
/// here, apart from them, because the launch scan forbids a test that starts an
/// autopush from also naming the fleet URL env var (see
/// `every_binary_launch_goes_through_claudecat_command`).
fn without_fleet_config(cmd: &mut Command, cort: &std::path::Path) {
    cmd.env_remove("CLAUDECAT_FLEET_URL")
        .env_remove("CLAUDECAT_FLEET_TOKEN")
        .env("CORT_MEMORY_DIR", cort)
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .env_remove("CLAUDECAT_PROC_ROOT");
}

/// `cmd` (from `autopush_command`) with its token env var removed, the URL left standing:
/// only one of the two env vars set.
fn without_fleet_token(cmd: &mut Command) {
    cmd.env_remove("CLAUDECAT_FLEET_TOKEN")
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .env_remove("CLAUDECAT_PROC_ROOT");
}

/// How long a run's leftovers may take to end: the automatic push's own deadline over its whole
/// run (10 s, `fleet_cmd::AUTOPUSH_TIMEOUT_SECS`), and slack for a loaded machine to start and
/// schedule it. A push that outlives its deadline fails the test.
const PUSH_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Run `cmd` and then wait until every process it started has ended too, the detached
/// `fleet push` included, all under the one `limit`. Returns the output and how long `cmd`
/// itself took.
///
/// `cmd` starts in a process group of its own (`process_group(0)`), and the detached push
/// `maybe_push_background` spawns sets no group of its own (`src/fleet_cmd.rs`), so it stays
/// in that group. The programs such a push itself starts through `fleet_tmux::run_bounded`
/// have groups of their own and are not the group's to kill.
///
/// stdout and stderr go to temp files, where nothing can block on a full pipe or an unread
/// end, and the wait polls the socket read and the leader against the deadline, so a command
/// that hangs, or a child of its that keeps its stdout open, is bound by the same limit as a
/// leftover -- and how long the command itself took is when the leader ended, not when what
/// it left behind did. All of the processes and their holders inherit one end of a socket, so
/// the other end reads end-of-file when the last holder is gone: no race with a child not yet
/// started.
///
/// Past the limit the group is killed. Its id is surely this run's: the leader is only looked at
/// (`has_ended`) and not reaped until the group was signalled, and an unreaped leader keeps its
/// pid, and so the group's id, from being given to another. A program in a group of its own
/// can outlive the kill, the parent that would have ended it being gone: a few seconds are
/// given, the failure says whether the socket was closed by then, and such a program is left.
fn run_to_the_end(mut cmd: Command, limit: std::time::Duration) -> (Output, std::time::Duration) {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    // set while the other end is open: macOS refuses it (EINVAL) once the last one is closed.
    // The value is the slice the wait below polls in, not the limit itself.
    ours.set_read_timeout(Some(std::time::Duration::from_millis(10)))
        .unwrap();
    let held = theirs.as_raw_fd();
    // SAFETY: `fcntl` is async-signal-safe, and `held` is open until after the spawn. The
    // close-on-exec flag is cleared in this child alone, so no other test's child keeps it.
    unsafe {
        cmd.pre_exec(move || match libc::fcntl(held, libc::F_SETFD, 0) {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let stdout_file = tempfile::NamedTempFile::new().unwrap();
    let stderr_file = tempfile::NamedTempFile::new().unwrap();
    cmd.process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(
            std::fs::File::create(stdout_file.path()).unwrap(),
        ))
        .stderr(std::process::Stdio::from(
            std::fs::File::create(stderr_file.path()).unwrap(),
        ));
    let started = std::time::Instant::now();
    let mut child = cmd.spawn().unwrap();
    let pgid = libc::pid_t::try_from(child.id()).unwrap();
    drop(theirs);
    // The one limit, over the command and over what it leaves: poll the leader and the
    // socket end (its end-of-file: the last holder gone, the leader among them) in slices
    // until both are done or the deadline passes. Where a holder closed its end and ran on,
    // the leader's own wait is still bounded by the same deadline. How long the command
    // itself took is taken when the leader ends, here, not when this wait as a whole does.
    let mut eof = false;
    let mut took = None;
    while !(eof && took.is_some()) && started.elapsed() < limit {
        if took.is_none() && has_ended(&child) {
            took = Some(started.elapsed());
        }
        if eof {
            std::thread::sleep(std::time::Duration::from_millis(5));
        } else {
            // a slice of the wait: the read times out and the loop looks at the leader again
            eof = matches!(ours.read(&mut [0u8; 1]), Ok(0));
        }
    }
    let Some(took) = took.filter(|_| eof) else {
        let state = if took.is_some() || has_ended(&child) {
            "had ended"
        } else {
            "was still running"
        };
        // SAFETY: `kill` has no memory preconditions; the leader is not reaped yet, so the
        // group id is this run's.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let _ = child.wait();
        // bounded: what the kill did not end must fail the test, not hang it
        // (refused where the other end is closed by now: the read then ends at once)
        let _ = ours.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let gone = ours.read(&mut [0u8; 1]);
        panic!(
            "still running after {limit:?}: the command {state}; killed its group, then {gone:?}"
        );
    };
    let output = Output {
        status: child.wait().unwrap(),
        stdout: std::fs::read(stdout_file.path()).unwrap(),
        stderr: std::fs::read(stderr_file.path()).unwrap(),
    };
    (output, took)
}

/// Whether `child` has ended, without reaping it: its pid stays its own until `wait`.
fn has_ended(child: &std::process::Child) -> bool {
    // SAFETY: an all-zero `siginfo_t` is valid, and `waitid` writes only to it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    let asked = unsafe { libc::waitid(libc::P_PID, child.id() as libc::id_t, &mut info, flags) };
    // nothing ended leaves the zeroes
    asked == 0 && info.si_signo == libc::SIGCHLD
}

/// Run `claudecat <args>` on the real /proc (no fixture marker), as an agent would, and wait
/// for the push it started; also how long the command itself took.
fn run_live_timed(
    s: &Stub,
    data: &std::path::Path,
    args: &[&str],
) -> (Output, std::time::Duration) {
    let mut cmd = autopush_command(s, data);
    cmd.args(args)
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .env_remove("CLAUDECAT_PROC_ROOT");
    run_to_the_end(cmd, PUSH_LIMIT)
}

fn run_live(s: &Stub, data: &std::path::Path, args: &[&str]) -> Output {
    run_live_timed(s, data, args).0
}

#[test]
fn a_run_is_over_only_when_what_it_left_behind_has_ended() {
    let home = tempfile::tempdir().unwrap();
    let mark = home.path().join("ended");
    let mut cmd = Command::new("sh");
    // the child keeps the command's stdout (a temp file now, not a pipe): what it writes
    // there after the command itself ended is part of the output, and the run waits for it
    cmd.args([
        "-c",
        r#"(sleep 1; echo done; : > "$HOME/ended") & echo start"#,
    ])
    .env("HOME", home.path());
    let (output, _) = run_to_the_end(cmd, PUSH_LIMIT);
    assert!(mark.exists(), "returned while the child was still running");
    assert_eq!(text(&output.stdout), "start\ndone\n");
}

/// Run `cmd` under a 1 s limit, expecting the past-the-limit failure: its message, and how
/// long the run took to fail.
fn past_the_limit(cmd: Command) -> (String, std::time::Duration) {
    let began = std::time::Instant::now();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_to_the_end(cmd, std::time::Duration::from_secs(1))
    }));
    let said = *ran
        .expect_err("still running past the limit must fail the test")
        .downcast::<String>()
        .unwrap();
    (said, began.elapsed())
}

#[test]
fn what_a_run_left_behind_past_the_limit_is_killed_with_its_group() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "sleep 20 >/dev/null 2>&1 &"]);
    let (said, took) = past_the_limit(cmd);
    assert!(said.contains("the command had ended"), "{said}");
    // end-of-file after the kill: the left-behind child was gone, not merely signalled --
    // the portable proof, with no /proc to scan
    assert!(said.ends_with("then Ok(0)"), "{said}");
    assert!(
        took < std::time::Duration::from_secs(10),
        "the run took {took:?}: the limit did not bound it"
    );
}

#[test]
fn a_command_still_running_past_the_limit_is_killed_with_its_group() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "sleep 20"]);
    let (said, took) = past_the_limit(cmd);
    assert!(said.contains("the command was still running"), "{said}");
    assert!(said.ends_with("then Ok(0)"), "{said}");
    assert!(
        took < std::time::Duration::from_secs(10),
        "the run took {took:?}: the limit did not bound the command itself"
    );
}

#[test]
fn a_child_keeping_stdout_open_past_the_limit_is_killed_with_its_group() {
    let mut cmd = Command::new("sh");
    // no redirect: the child holds the stdout it inherited. A piped stdout, waited on to its
    // end, would hold the run until the child ends on its own (20 s here); the limit must
    // bound the wait instead, and kill the child with its group
    cmd.args(["-c", "sleep 20 &"]);
    let (said, took) = past_the_limit(cmd);
    assert!(said.contains("the command had ended"), "{said}");
    assert!(said.ends_with("then Ok(0)"), "{said}");
    assert!(
        took < std::time::Duration::from_secs(10),
        "the run took {took:?}: the limit did not bound a wait on the child's stdout"
    );
}

#[test]
fn status_pushes_in_the_background_at_most_once_a_minute() {
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let first = run_live(&s, data.path(), &["status"]);
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert_eq!(wait_for(&s, 1), 1, "first status must push");
    // The stamp the first call wrote says "now" of the clock of its moment. A wall clock that was
    // stepped back since puts it into the future, which counts as due (never to block pushing for
    // good), and this machine's is stepped back now and then; so the second call is given a
    // stamp of a push 5 s ago, which no step makes due.
    std::fs::write(
        data.path().join("fleet-last-push"),
        format!("{}\n", now() - 5),
    )
    .unwrap();
    run_live(&s, data.path(), &["status"]);
    assert_eq!(
        s.requests.lock().unwrap().len(),
        1,
        "second call inside 60 s must not push"
    );
    // age the stamp past the interval: the next call pushes again
    std::fs::write(data.path().join("fleet-last-push"), "1\n").unwrap();
    run_live(&s, data.path(), &["status"]);
    assert_eq!(wait_for(&s, 2), 2);
}

#[test]
fn gate_run_and_check_also_trigger_the_push() {
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let o = run_live(
        &s,
        data.path(),
        &["gate", "run", "--kind", "other", "--", "true"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(wait_for(&s, 1), 1);
    std::fs::write(data.path().join("fleet-last-push"), "1\n").unwrap();
    let o = run_live(&s, data.path(), &["gate", "check", "--kind", "other"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(wait_for(&s, 2), 2);
    // `run_live` returned, so both pushes have ended. The gate's push is a plain `fleet push`: it
    // never refreshes the Windows sleep reading -- no third (sleep) request, and no hourly sleep
    // stamp in the data dir.
    assert_eq!(s.requests.lock().unwrap().len(), 2);
    assert!(
        !data.path().join("fleet-sleep-read").exists(),
        "the gate's push leaves no sleep-refresh stamp"
    );
}

#[test]
fn an_unreachable_fleet_never_fails_or_delays_the_gate() {
    let dead = Stub {
        url: "http://127.0.0.1:9".into(),
        requests: Default::default(),
        _server: None,
    };
    let data = tempfile::tempdir().unwrap();
    let (o, took) = run_live_timed(
        &dead,
        data.path(),
        &["gate", "run", "--kind", "other", "--", "true"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    assert!(!text(&o.stderr).contains("fleet"), "{}", text(&o.stderr));
    // A push was started, shown by the stamp the gate wrote for it before spawning: there was
    // none in this directory. No stub request count can show it here: nothing listens on port
    // 9 to count one. `run_live_timed` has waited for that push to end.
    let stamp = std::fs::read_to_string(data.path().join("fleet-last-push")).unwrap();
    assert!(
        stamp.trim().parse::<u64>().is_ok_and(|t| t > 1),
        "the gate's autopush stamp was not refreshed: {stamp:?}"
    );
}

/// The note of a failing automatic push (`fleet-push-failed`, beside the stamp): when, how
/// many in a row, the kind of the failure (and its HTTP status number), and no token, no
/// URL and no error text in it. The second failure in a row counts 2, and a succeeding
/// automatic push removes the note whole.
#[test]
fn a_failing_autopush_leaves_the_note_counts_two_and_a_success_removes_it() {
    let failing = stub(vec![], 500);
    let data = tempfile::tempdir().unwrap();
    let note_path = data.path().join("fleet-push-failed");
    let read_note = |label: &str| -> Vec<String> {
        let text = std::fs::read_to_string(&note_path)
            .unwrap_or_else(|e| panic!("{label}: no note was left behind: {e}"));
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 4, "{label}: {text:?}");
        assert!(
            lines[0].parse::<u64>().is_ok_and(|t| t > 1),
            "{label}: not a when: {text:?}"
        );
        // no token and no URL in it: only time, streak, kind and the status number
        assert!(
            !text.contains("TOPSECRET") && !text.contains(&failing.url) && !text.contains("://"),
            "{label}: the note holds a token or a URL: {text:?}"
        );
        lines
    };
    let o = run_live(&failing, data.path(), &["status"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let first = read_note("first failure");
    assert_eq!(first[1], "1", "{first:?}");
    assert_eq!(
        (first[2].as_str(), first[3].as_str()),
        ("http", "500"),
        "{first:?}"
    );
    // due again, and fails again: the streak counts up, the newest kind stands
    std::fs::write(data.path().join("fleet-last-push"), "1\n").unwrap();
    run_live(&failing, data.path(), &["status"]);
    let second = read_note("second failure");
    assert_eq!(second[1], "2", "{second:?}");
    assert_eq!(
        (second[2].as_str(), second[3].as_str()),
        ("http", "500"),
        "{second:?}"
    );
    // a succeeding automatic push removes it
    let ok = stub(vec![], 200);
    std::fs::write(data.path().join("fleet-last-push"), "1\n").unwrap();
    run_live(&ok, data.path(), &["status"]);
    assert!(!note_path.exists(), "a success must remove the note");
}

/// A broken config still leaves a note: the parent does not fork only where there is no
/// config at all; with a config that will not resolve -- invalid JSON in cort's file, a
/// file lacking its token, or only one of the two env vars set -- it forks as usual, the
/// child fails on the config and writes the note with kind `config_broken`. The note
/// holds no config text and no error text: no invented marker from the broken config, no
/// URL, no token, no file name.
#[test]
fn a_broken_config_still_leaves_a_config_broken_note() {
    let s = stub(vec![], 200);
    let check_note = |data: &std::path::Path, label: &str| {
        let note_path = data.join("fleet-push-failed");
        let text_note = std::fs::read_to_string(&note_path)
            .unwrap_or_else(|e| panic!("{label}: no note was left behind: {e}"));
        let lines: Vec<&str> = text_note.lines().collect();
        assert_eq!(lines.len(), 3, "{label}: {text_note:?}");
        assert_eq!(lines[1], "1", "{label}: {text_note:?}");
        assert_eq!(lines[2], "config_broken", "{label}: {text_note:?}");
        assert!(
            !text_note.contains("MARKER")
                && !text_note.contains("TOPSECRET")
                && !text_note.contains("://")
                && !text_note.contains("turso-memory")
                && !text_note.contains(&s.url),
            "{label}: the note holds config or error text: {text_note:?}"
        );
        assert!(
            data.join("fleet-last-push").exists(),
            "{label}: a broken config still stamps the attempted push"
        );
    };
    // invalid JSON in cort's file
    {
        let data = tempfile::tempdir().unwrap();
        let cort = tempfile::tempdir().unwrap();
        std::fs::write(
            cort.path().join("turso-memory.json"),
            "not json MARKER-CONFIG-TEXT",
        )
        .unwrap();
        let mut cmd = autopush_command(&s, data.path());
        cmd.args(["status"]);
        without_fleet_config(&mut cmd, cort.path());
        let (o, _) = run_to_the_end(cmd, PUSH_LIMIT);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        check_note(data.path(), "invalid JSON");
    }
    // cort's file lacks its token
    {
        let data = tempfile::tempdir().unwrap();
        let cort = tempfile::tempdir().unwrap();
        std::fs::write(
            cort.path().join("turso-memory.json"),
            r#"{"url":"https://MARKER-CONFIG-HOST.example.io"}"#,
        )
        .unwrap();
        let mut cmd = autopush_command(&s, data.path());
        cmd.args(["status"]);
        without_fleet_config(&mut cmd, cort.path());
        let (o, _) = run_to_the_end(cmd, PUSH_LIMIT);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        check_note(data.path(), "missing token");
    }
    // only one env var set
    {
        let data = tempfile::tempdir().unwrap();
        let mut cmd = autopush_command(&s, data.path());
        cmd.args(["status"]);
        without_fleet_token(&mut cmd);
        let (o, _) = run_to_the_end(cmd, PUSH_LIMIT);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        check_note(data.path(), "one env var only");
    }
}

/// No config at all -- neither env var, and no cort file -- means this machine is not
/// part of the fleet: the parent does not fork, so there is no stamp, no note and no
/// request, exactly as a machine outside the fleet must be left alone.
#[test]
fn no_config_at_all_leaves_no_stamp_no_note_and_no_child() {
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let cort = tempfile::tempdir().unwrap();
    let mut cmd = autopush_command(&s, data.path());
    cmd.args(["status"]);
    without_fleet_config(&mut cmd, cort.path());
    let (o, _) = run_to_the_end(cmd, PUSH_LIMIT);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(
        !data.path().join("fleet-last-push").exists(),
        "no config at all must not stamp a push that never started"
    );
    assert!(
        !data.path().join("fleet-push-failed").exists(),
        "no config at all must not leave a note"
    );
    assert!(
        s.requests.lock().unwrap().is_empty(),
        "no config at all must not start a child that pushes"
    );
}

/// A 401 from the database is `token_refused` in the note of the automatic push that hit
/// it -- never `other`, and with no HTTP status line beside it.
#[test]
fn an_autopush_answered_401_leaves_a_token_refused_note() {
    let s = stub(vec![], 401);
    let data = tempfile::tempdir().unwrap();
    run_live(&s, data.path(), &["status"]);
    assert_eq!(wait_for(&s, 1), 1, "the automatic push was attempted");
    let text_note = std::fs::read_to_string(data.path().join("fleet-push-failed")).unwrap();
    let lines: Vec<&str> = text_note.lines().collect();
    assert_eq!(lines.len(), 3, "{text_note:?}");
    assert_eq!(lines[1], "1", "{text_note:?}");
    assert_eq!(lines[2], "token_refused", "{text_note:?}");
    assert!(
        !text_note.contains("TOPSECRET") && !text_note.contains("://"),
        "the note holds a token or a URL: {text_note:?}"
    );
}

/// A statement the database refuses is `statement_refused` in the note of the automatic
/// push that hit it -- never `other` -- and the database's message is not in the note.
#[test]
fn an_autopush_with_a_refused_statement_leaves_a_statement_refused_note() {
    let reply = json!({"results":[
        {"type":"error","error":{"message":"forced refusal MARKER-STATEMENT"}},
        {"type":"ok","response":{"type":"close"}}
    ]});
    let s = serve(200, move |_| reply.clone());
    let data = tempfile::tempdir().unwrap();
    run_live(&s, data.path(), &["status"]);
    assert_eq!(wait_for(&s, 1), 1, "the automatic push was attempted");
    let text_note = std::fs::read_to_string(data.path().join("fleet-push-failed")).unwrap();
    let lines: Vec<&str> = text_note.lines().collect();
    assert_eq!(lines.len(), 3, "{text_note:?}");
    assert_eq!(lines[1], "1", "{text_note:?}");
    assert_eq!(lines[2], "statement_refused", "{text_note:?}");
    assert!(
        !text_note.contains("MARKER") && !text_note.contains("TOPSECRET"),
        "the note holds the database's message: {text_note:?}"
    );
}

/// An explicit `fleet push` is not the automatic one: its failure is the one line on stderr
/// the person ran it for, so it neither writes nor grows the note -- but its success clears
/// the note, the newest snapshot having been sent either way.
#[test]
fn an_explicit_push_failure_writes_no_note_but_a_success_clears_it() {
    let home = tempfile::tempdir().unwrap();
    let data_dir = home.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let note_path = data_dir.join("fleet-push-failed");
    let standing = "100\n2\nhttp\n500\n";
    std::fs::write(&note_path, standing).unwrap();
    let failing = stub(vec![], 500);
    let o = run_home(home.path(), &failing, &["fleet", "push"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(
        text(&o.stderr).starts_with("fleet push: "),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&note_path).unwrap(),
        standing,
        "an explicit failure must not touch the note"
    );
    let ok = stub(vec![], 200);
    let o = run_home(home.path(), &ok, &["fleet", "push"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(!note_path.exists(), "an explicit success clears the note");
}

/// While the note stands, `fleet` on this machine says it on the one line above its table and
/// carries it as `push_failed` in this row's JSON; other rows carry nothing, and with no note
/// there is no line and no field.
#[test]
fn fleet_shows_the_failed_autopush_note_above_its_table_and_in_its_json() {
    let home = tempfile::tempdir().unwrap();
    let data_dir = home.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let note_path = data_dir.join("fleet-push-failed");
    let me = this_host();
    let s = stub(
        vec![
            db_row(&me, 10, Ok(status(5000, 0.5, 1))),
            db_row("some-other-host", 10, Ok(status(5000, 0.5, 1))),
        ],
        200,
    );
    let line = "last automatic fleet push failed at 2026-11-20T10:11:12Z (3 in a row): \
                Turso answered HTTP 500; run `claudecat fleet push` to see the whole error";
    std::fs::write(&note_path, "1795169472\n3\nhttp\n500\n").unwrap();
    let o = run_home(home.path(), &s, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    let at: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| **l == line)
        .map(|(i, _)| i)
        .collect();
    let header = lines
        .iter()
        .position(|l| l.starts_with("HOST"))
        .expect("the table header");
    assert_eq!(at.len(), 1, "exactly one such line: {out}");
    assert!(at[0] < header, "the line stands above the table: {out}");
    let o = run_home(home.path(), &s, &["fleet", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let rows = v.as_array().unwrap();
    let mine = rows.iter().find(|r| r["host"] == me).unwrap();
    let other = rows
        .iter()
        .find(|r| r["host"] == "some-other-host")
        .unwrap();
    assert_eq!(mine["push_failed"]["at_secs"], 1_795_169_472);
    assert_eq!(mine["push_failed"]["consecutive"], 3);
    assert_eq!(mine["push_failed"]["kind"], "http");
    assert_eq!(mine["push_failed"]["http_status"], 500);
    assert!(mine["push_failed"].get("error").is_none(), "{mine}");
    assert!(other.get("push_failed").is_none(), "{other}");
    // without the note: no line, no field, the tables unchanged
    std::fs::remove_file(&note_path).unwrap();
    let o = run_home(home.path(), &s, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(!text(&o.stdout).contains("automatic fleet push failed"));
    let o = run_home(home.path(), &s, &["fleet", "--json"]);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let mine = v
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["host"] == me)
        .unwrap();
    assert!(mine.get("push_failed").is_none(), "{mine}");
}

/// A failing automatic push against a host that cannot be resolved: ureq's transport error
/// names the host outside any URL (`…resolve dns name 'db.example.invalid:443': …`), and
/// the note -- the line `fleet` shows and the JSON carries -- holds none of it, because it
/// holds no error text at all: only the time, the streak and the kind, `unreachable` here
/// (decided where the transport failed), so no host, `host:port`, token or URL stands in it.
#[test]
fn an_autopush_to_an_unresolvable_host_leaves_no_host_in_the_note() {
    let mut nowhere = stub(vec![], 200);
    nowhere.url = "https://db.example.invalid".to_owned();
    let data = tempfile::tempdir().unwrap();
    let mut cmd = autopush_command(&nowhere, data.path());
    cmd.args(["status"])
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .env_remove("CLAUDECAT_PROC_ROOT");
    let (o, _) = run_to_the_end(cmd, PUSH_LIMIT);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let note_path = data.path().join("fleet-push-failed");
    let text_note = std::fs::read_to_string(&note_path)
        .unwrap_or_else(|e| panic!("no note was left behind: {e}"));
    let lines: Vec<&str> = text_note.lines().collect();
    assert_eq!(lines.len(), 3, "{text_note:?}");
    assert_eq!(lines[1], "1", "{text_note:?}");
    assert_eq!(lines[2], "unreachable", "{text_note:?}");
    assert!(
        !text_note.to_lowercase().contains("db.example.invalid"),
        "the host stands in the note: {text_note:?}"
    );
    assert!(
        !text_note.contains("TOPSECRET") && !text_note.contains("://"),
        "a token or a URL stands in the note: {text_note:?}"
    );
}

/// The list itself cannot be read -- the stub answers 500, the usual companion of a failed
/// push -- and `fleet` still says the standing note, on stderr in both shapes: returning
/// before the note was read would hide exactly the failure the note exists to report, and
/// `--json` keeps stdout clean (here: empty, the command having failed).
#[test]
fn fleet_says_the_note_on_stderr_when_the_list_cannot_be_read() {
    let home = tempfile::tempdir().unwrap();
    let data_dir = home.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        data_dir.join("fleet-push-failed"),
        "1795169472\n3\nhttp\n500\n",
    )
    .unwrap();
    let line = "last automatic fleet push failed at 2026-11-20T10:11:12Z (3 in a row): \
                Turso answered HTTP 500; run `claudecat fleet push` to see the whole error";
    let failing = stub(vec![], 500);
    for args in [&["fleet"][..], &["fleet", "--json"][..]] {
        let o = run_home(home.path(), &failing, args);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", text(&o.stdout));
        assert!(
            text(&o.stderr).contains(line),
            "{args:?}: the note line is not on stderr: {}",
            text(&o.stderr)
        );
        assert!(
            !text(&o.stdout).contains(line),
            "{args:?}: the note line leaked onto stdout: {}",
            text(&o.stdout)
        );
    }
}

/// The text list is empty -- no machine has pushed yet, the case where every push has
/// failed since install, which is what the note is for -- and `fleet` still says the
/// standing note, on stderr beside the one line it fails with.
#[test]
fn fleet_text_with_no_rows_says_the_note_on_stderr() {
    let home = tempfile::tempdir().unwrap();
    let data_dir = home.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        data_dir.join("fleet-push-failed"),
        "1795169472\n3\nhttp\n500\n",
    )
    .unwrap();
    let line = "last automatic fleet push failed at 2026-11-20T10:11:12Z (3 in a row): \
                Turso answered HTTP 500; run `claudecat fleet push` to see the whole error";
    let s = stub(vec![], 200);
    let o = run_home(home.path(), &s, &["fleet"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(
        text(&o.stderr).contains(line),
        "the note line is not on stderr: {}",
        text(&o.stderr)
    );
    assert!(
        text(&o.stderr).contains("no machine has pushed yet"),
        "the empty-list line is not on stderr: {}",
        text(&o.stderr)
    );
    assert!(
        !text(&o.stdout).contains(line),
        "the note line leaked onto stdout: {}",
        text(&o.stdout)
    );
}

/// A 3xx is no redirect to follow: Turso's pipeline never answers one, so the token and
/// the host stay where they were configured -- the stub (which answers a 3xx with a
/// `Location` back at itself) sees exactly one request, and the answer is the one line
/// `Turso answered HTTP <code>`.
#[test]
fn a_redirect_is_not_followed_and_is_the_http_error() {
    let s = serve(302, |_| json!({"results": []}));
    let o = run(&s, &["fleet", "push"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    let err = text(&o.stderr);
    assert!(err.contains("Turso answered HTTP 302"), "{err}");
    assert!(!err.contains("TOPSECRET"), "{err}");
    assert_eq!(
        s.requests.lock().unwrap().len(),
        1,
        "a redirect was followed: the stub saw more than the one configured request"
    );
}

/// A statement the database refuses, and a failed batch step, each with a message that
/// echoes the token back: the whole error text is replaced by our fixed sentence
/// (`Turso statement failed`, the kind kept), so stderr shows no token and no part of
/// the database's message.
#[test]
fn a_statement_or_batch_error_echoing_the_token_shows_no_token_on_stderr() {
    for reply in [
        json!({"results":[
            {"type":"error","error":{"message":"refused for TOPSECRET-TOKEN here"}},
            {"type":"ok","response":{"type":"close"}}
        ]}),
        json!({"results":[
            {"type":"ok","response":{"type":"batch","result":{
                "step_results":[null],
                "step_errors":[{"message":"step refused for TOPSECRET-TOKEN"}]}}},
            {"type":"ok","response":{"type":"close"}}
        ]}),
    ] {
        let s = serve(200, move |_| reply.clone());
        let o = run(&s, &["fleet"]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
        let err = text(&o.stderr);
        assert!(!err.contains("TOPSECRET"), "{err}");
        assert_eq!(err.trim(), "fleet: Turso statement failed", "{err}");
    }
}

/// A token holding a newline is refused before any request, naming only where it came
/// from: the one stderr line holds no part of the token (and no raw newline of its own).
#[test]
fn a_token_with_a_newline_is_refused_without_showing_it() {
    let s = stub(vec![], 200);
    let o = run_vars(
        &s,
        &[("CLAUDECAT_FLEET_TOKEN", Some("BAD\nMARKER-TOKEN"))],
        &["fleet"],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    let err = text(&o.stderr);
    assert_eq!(err.trim().lines().count(), 1, "{err:?}");
    assert!(err.contains("CLAUDECAT_FLEET_TOKEN"), "{err}");
    assert!(!err.contains("BAD"), "{err}");
    assert!(!err.contains("MARKER"), "{err}");
    assert!(s.requests.lock().unwrap().is_empty(), "no request was sent");
}

/// `--json` on a machine with no row of its own in the list: the JSON has nowhere to put
/// `push_failed`, so no row carries it -- and the note is still said, on stderr, keeping
/// stdout the clean document it was.
#[test]
fn fleet_json_without_this_hosts_row_says_the_note_on_stderr() {
    let home = tempfile::tempdir().unwrap();
    let data_dir = home.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        data_dir.join("fleet-push-failed"),
        "1795169472\n3\nhttp\n500\n",
    )
    .unwrap();
    let line = "last automatic fleet push failed at 2026-11-20T10:11:12Z (3 in a row): \
                Turso answered HTTP 500; run `claudecat fleet push` to see the whole error";
    let me = this_host();
    let other = if me == "some-other-host" {
        "another-host"
    } else {
        "some-other-host"
    };
    let s = stub(vec![db_row(other, 10, Ok(status(5000, 0.5, 1)))], 200);
    let o = run_home(home.path(), &s, &["fleet", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    for row in v.as_array().unwrap() {
        assert!(row.get("push_failed").is_none(), "{row}");
    }
    assert!(
        text(&o.stderr).contains(line),
        "the note line is not on stderr: {}",
        text(&o.stderr)
    );
    assert!(!text(&o.stdout).contains(line), "{}", text(&o.stdout));
}

/// `fleet ensure` pushes from inside its own process, which is not the automatic push: when
/// that push fails, ensure says so and goes on (its keys step still runs), and no note is
/// written -- the automatic mark is on the detached child only, never on ensure. The stub
/// serves ensure's reads whole but answers the push's own upsert with an error, and the
/// request log proves the push really was attempted before the note's absence is asserted.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_push_of_fleet_ensure_writes_no_note() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let Some(shell) = ["/bin/sh", "/bin/bash"]
        .into_iter()
        .find(|s| std::fs::metadata(s).is_ok())
    else {
        eprintln!("SKIP: no shell for the rig's server");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, shell);
    let failing_push = serve(200, move |body| {
        let empty =
            || json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}});
        let results: Vec<Value> = body["requests"]
            .as_array()
            .map(|requests| {
                requests
                    .iter()
                    .map(|r| {
                        if r["type"] == "close" {
                            json!({"type":"ok","response":{"type":"close"}})
                        } else if r["stmt"]["sql"]
                            .as_str()
                            .is_some_and(|sql| sql.starts_with("INSERT INTO claudecat_fleet ("))
                        {
                            json!({"type":"error","error":{"message":"forced push failure"}})
                        } else {
                            empty()
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        json!({"results": results})
    });
    let mut c = claudecat_command(rig.home.path());
    c.args(["fleet", "ensure"]);
    rig.env(&mut c);
    c.env("CLAUDECAT_FLEET_URL", &failing_push.url)
        .env_remove("CLAUDECAT_PUSH_IS_AUTOMATIC");
    let out = c.output().unwrap();
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(
        said.contains("the push after ensure did not succeed"),
        "ensure's push did not fail as arranged: {said}"
    );
    let attempted = failing_push
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|(_, body)| body.to_string().contains("INSERT INTO claudecat_fleet ("));
    assert!(attempted, "no push upsert reached the stub");
    assert!(
        !rig.path_of("data/fleet-push-failed").exists(),
        "ensure's failed push wrote a note"
    );
}

/// An unwritable data directory changes nothing: the gate still runs at its own speed, says
/// nothing about the fleet, and exits as it would -- the failing push's note simply is not
/// written (its parent here is a plain file, so no note path can be created at all).
#[test]
fn an_unwritable_data_dir_leaves_the_gate_unchanged_when_the_autopush_fails() {
    let failing = stub(vec![], 500);
    let data = tempfile::tempdir().unwrap();
    let blocker = data.path().join("not-a-dir");
    std::fs::write(&blocker, "x").unwrap();
    let mut cmd = autopush_command(&failing, data.path());
    cmd.args(["gate", "run", "--kind", "other", "--", "true"])
        .env("CLAUDECAT_DATA_DIR", &blocker)
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .env_remove("CLAUDECAT_PROC_ROOT");
    let (o, took) = run_to_the_end(cmd, PUSH_LIMIT);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    assert!(!text(&o.stderr).contains("fleet"), "{}", text(&o.stderr));
    // the push really was attempted -- the stub took its one failing request (and
    // `run_to_the_end` waited for the detached child to end) -- so the unwritable note path
    // was really tried, not merely never reached because no push ran
    assert_eq!(wait_for(&failing, 1), 1, "the stub saw no push attempt");
    assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "x");
}

#[test]
fn fixture_proc_root_never_pushes() {
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let proc_dir = data.path().join("proc");
    std::fs::create_dir(&proc_dir).unwrap();
    std::fs::write(proc_dir.join("loadavg"), "0.1 0 0 1/1 1\n").unwrap();
    std::fs::write(
        proc_dir.join("meminfo"),
        "MemAvailable: 4096000 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
    )
    .unwrap();
    let mut cmd = autopush_command(&s, data.path());
    cmd.args(["status"]).env("CLAUDECAT_PROC_ROOT", &proc_dir);
    run_to_the_end(cmd, PUSH_LIMIT);
    assert!(s.requests.lock().unwrap().is_empty());
}

// ---- `fleet ensure`, end to end on a private tmux server ------------------------------------------
//
// The binary runs with a PATH whose first directory holds: `tmux`, a shim that puts every call
// on the private socket (`-L <name>`) and reads no configuration (`-f /dev/null`, so no plugin
// restores anything into that server); `systemctl` and `systemd-run`, fakes -- the real ones are
// never run; a fake `claude`, which says where and with what it was started and then becomes a
// process whose comm is `claude` (a shell script named so, with `sleep` below it); and `zcode`,
// a wrapper around it. HOME (allowlist, `~/.claude.json`, data), the runtime directory and the
// store are the test's own.

const FAKE_CLAUDE: &str = r#"#!/bin/sh
# Claude Code as the tests need it: says its directory and its argv, then becomes a process
# called `claude`. `--continue` finds no conversation (and exits 1, as the real one does) while
# CLAUDECAT_FAKE_NO_HISTORY is there; nothing starts at all while CLAUDECAT_FAKE_FAIL is.
{
    printf 'cwd=%s\n' "$PWD"
    for a in "$@"; do printf 'arg=%s\n' "$a"; done
    if { [ "$1" = --continue ] && [ -e "$CLAUDECAT_FAKE_NO_HISTORY" ]; } || [ -e "$CLAUDECAT_FAKE_FAIL" ]; then
        printf 'exit=1\n---\n'
        exit 1
    fi
    printf 'start\n---\n'
} >> "$CLAUDECAT_FAKE_LOG"
exec "$CLAUDECAT_FAKE_REAL" 100000
"#;

/// A program of the tests that is a shell script, mode 755. It is written by a child process,
/// never by this one: a child that a parallel test forks in the meantime would inherit the file
/// open for writing until it execs, and exec'ing a file that is open for writing fails with
/// `Text file busy`.
fn write_program(path: &std::path::Path, script: &str) {
    let mut child = Command::new("sh")
        .args(["-c", r#"umask 022; cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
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

/// Where a program is on the PATH of this test; empty when it is not.
fn on_path(program: &str) -> String {
    text(
        &Command::new("sh")
            .args(["-c", &format!("command -v {program}")])
            .stderr(std::process::Stdio::null())
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_owned()
}

/// `path` as the program a claude of the tests ends as: a process called `claude` with `sleep`
/// below it, which stays for as long as it is left alone. A shell script, since on Linux `comm`
/// names the shell that runs a script after the script's file. `sleep` itself is not copied under
/// that name: on Ubuntu 26.04 it is the Rust coreutils, one program of many names that goes by
/// its `argv[0]`, and a copy called `claude` answers `function/utility not found` and exits at
/// once. The script calls `sleep` by its path, so it asks nothing of the PATH it runs with; and
/// it does not end with that call (`:` follows), or a shell that puts its last command in its own
/// place would turn `claude` into `sleep`.
fn write_claude_that_sleeps(path: &std::path::Path) {
    let sleep = on_path("sleep");
    assert!(!sleep.is_empty(), "sleep is not on the PATH");
    write_program(
        path,
        &format!(
            "#!/bin/sh\n{} \"$@\"\n:\n",
            claudecat::fleet_sessions::quote(&sleep)
        ),
    );
}

/// The rig's claude as one that has what a real one has at its prompt, and `false` where there is
/// no python3 to stand in for it: a program actually named `claude` (a copy of python3, as
/// `fleet_tmux`'s private-socket tests use), whose pid file says `idle`, with an input box on
/// the screen (the cursor in it, so what is typed shows there). A shell script would not do:
/// `/proc` calls it `claude` but tmux names the foreground program by its `argv[0]`, which is
/// the interpreter, so the wake's guard would refuse every press. It takes one line (the boot
/// wake's text, discarded), says `busy`, empties the box, answers with one line in its transcript
/// (what the boot wake takes as movement at once; `busy` alone is watched for two real minutes)
/// and stays there. The wrapper at
/// `bin/claude` keeps `FAKE_CLAUDE`'s log and `--continue` behaviour and ends as that program,
/// so the rig's `invocations` still says how the claude was started.
fn write_claude_at_a_prompt(real: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let python = on_path("python3");
    if python.is_empty() {
        return false;
    }
    let python = std::fs::canonicalize(&python).unwrap();
    std::fs::copy(&python, real).unwrap();
    std::fs::set_permissions(real, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = real.parent().unwrap();
    let behavior = dir.join("claude-at-a-prompt.py");
    write_program(
        &behavior,
        r#"import json
import os
import sys
import time


def says(status):
    where = os.path.join(os.path.expanduser("~"), ".claude", "sessions")
    os.makedirs(where, exist_ok=True)
    data = {"pid": os.getpid(), "sessionId": "s1", "cwd": os.getcwd(), "status": status}
    tmp = os.path.join(where, "%d.new" % os.getpid())
    with open(tmp, "w") as f:
        f.write(json.dumps(data) + "\n")
    os.replace(tmp, os.path.join(where, "%d.json" % os.getpid()))


def box():
    rule = "─" * 40
    screen = "\033[2J\033[H" + rule + "\n❯ \n\n\n\n\n\n\n\n" + rule + "\n\033[2;3H"
    sys.stdout.buffer.write(screen.encode())
    sys.stdout.buffer.flush()


def answers():
    slug = "".join(c if c.isascii() and c.isalnum() else "-" for c in os.getcwd())
    where = os.path.join(os.path.expanduser("~"), ".claude", "projects", slug)
    os.makedirs(where, exist_ok=True)
    line = {"type": "assistant", "message": {"model": "claude-test", "content": []}}
    with open(os.path.join(where, "s1.jsonl"), "a") as f:
        f.write(json.dumps(line) + "\n")


box()
says("idle")
sys.stdin.readline()
says("busy")
box()
answers()
# a `sleep` below it, as the rig's other claude has: whole means the process and what it runs
if os.fork() == 0:
    time.sleep(3600)
    os._exit(0)
while True:
    time.sleep(3600)
"#,
    );
    let shown = |p: &std::path::Path| claudecat::fleet_sessions::quote(&p.to_string_lossy());
    write_program(
        &dir.parent().unwrap().join("bin/claude"),
        &format!(
            r#"#!/bin/sh
# `FAKE_CLAUDE`'s log and `--continue` exit, ending as the program above instead of `sleep`.
{{
    printf 'cwd=%s\n' "$PWD"
    for a in "$@"; do printf 'arg=%s\n' "$a"; done
    if {{ [ "$1" = --continue ] && [ -e "$CLAUDECAT_FAKE_NO_HISTORY" ]; }} || [ -e "$CLAUDECAT_FAKE_FAIL" ]; then
        printf 'exit=1\n---\n'
        exit 1
    fi
    printf 'start\n---\n'
}} >> "$CLAUDECAT_FAKE_LOG"
exec {} -u {}
"#,
            shown(real),
            shown(&behavior)
        ),
    );
    true
}

fn my_uid() -> String {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }.to_string()
}

fn real_tmux() -> Option<std::path::PathBuf> {
    let found = on_path("tmux");
    (found.starts_with('/')).then(|| std::path::PathBuf::from(found))
}

/// Whether `ok` came true within 15 s. The answer that ends the wait is the one returned:
/// asked once more after it, a condition true for a moment only was said never to have been.
fn wait_until(mut ok: impl FnMut() -> bool) -> bool {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(15);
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

/// The real `/proc`, as `fleet ensure` reads it.
fn procs() -> claudecat::fleet_proc::ProcSnapshot {
    use claudecat::fleet_proc::{ProcFs, ProcTree};
    ProcFs {
        root: std::path::PathBuf::from("/proc"),
        // SAFETY: `geteuid` has no preconditions.
        uid: unsafe { libc::geteuid() },
    }
    .snapshot()
}

/// The first `claude` below `pid` once it is whole: the `sleep` it runs is below it too. `None`
/// while there is none or it is not that far yet -- its name is there from the `exec` on, its
/// `sleep` from a fork after it, and a tree read in between has one process less.
fn whole_claude_below(s: &claudecat::fleet_proc::ProcSnapshot, pid: u32) -> Option<u32> {
    s.below(pid)
        .into_iter()
        .find(|&p| s.comm(p) == Some("claude") && s.below(p).len() > 1)
}

fn sql_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The line ensure said of `who` (a session, or `session/window`).
fn line_of(said: &[String], who: &str) -> String {
    let starts = format!("{who}: ");
    said.iter()
        .find(|l| l.starts_with(&starts))
        .cloned()
        .unwrap_or_else(|| panic!("{who} was not reported: {said:?}"))
}

fn state_of(line: &str) -> &str {
    line.split_once(": ")
        .map_or("", |(_, rest)| rest.split(" — ").next().unwrap_or(""))
}

struct Rig {
    home: tempfile::TempDir,
    tmux: std::path::PathBuf,
    socket: String,
    path: std::ffi::OsString,
    real_claude: std::path::PathBuf,
    fake_log: std::path::PathBuf,
    db: Sqlited,
}

impl Rig {
    fn new(tmux: &std::path::Path) -> Rig {
        Rig::named(tmux, "rig")
    }

    /// A rig whose home's name carries `tag`, the test's own mark.
    fn named(tmux: &std::path::Path, tag: &str) -> Rig {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::path::Path;
        let home = tempfile::Builder::new()
            .prefix(&format!("claudecat-{tag}-"))
            .tempdir()
            .unwrap();
        for dir in [
            "bin",
            "real",
            "run/claudecat",
            "data",
            "gate",
            ".config/claudecat",
        ] {
            std::fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        // whatever the umask of the test run, as the allowlist wants its directory
        std::fs::set_permissions(
            home.path().join(".config/claudecat"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        // no shell of this home asks anything on start (zsh's new-user prompt wants no .zshrc)
        std::fs::write(home.path().join(".zshrc"), "").unwrap();
        // the message of the day already shown in this home today, as in any home that has
        // logged in: Ubuntu's login shell runs update-motd in front of the pane the first time
        // (once a day), and twelve homes logging in at once wait a quarter of a minute for it
        std::fs::write(home.path().join(".motd_shown"), "").unwrap();
        // the runtime directory as systemd's tmpfiles makes it: `<root>/<uid>`, 0700, with
        // `claudecat/` 0700 inside; not booted just now, so an ensure that is not `--boot` goes
        let runtime = home.path().join("run").join(my_uid());
        for dir in ["", "claudecat"] {
            let _ = std::fs::DirBuilder::new()
                .mode(0o700)
                .create(runtime.join(dir));
        }
        std::fs::write(runtime.join("claudecat/boot-done"), "done\n").unwrap();
        // every directory under the home is trusted, unless a test says otherwise
        let me = serde_json::to_string(&home.path().to_string_lossy()).unwrap();
        std::fs::write(
            home.path().join(".claude.json"),
            format!("{{\"projects\": {{{me}: {{\"hasTrustDialogAccepted\": true}}}}}}"),
        )
        .unwrap();
        std::fs::write(home.path().join("no-history"), "").unwrap();
        // zsh with no startup file runs zsh-newuser-install, a menu that eats the typed line
        // (Ubuntu 26.04's zsh does; fleet_tmux's private server writes the same empty file).
        // Ubuntu's /etc/zsh/zshrc also runs compinit, which on a machine with a group-writable
        // fpath directory (GitHub's runners) asks "Ignore insecure directories [y/n]?" and takes
        // the first letter of the line; skip_global_compinit is that file's own switch.
        std::fs::write(home.path().join(".zshrc"), "").unwrap();
        std::fs::write(home.path().join(".zshenv"), "skip_global_compinit=1\n").unwrap();
        // what the fake claude becomes: a process called `claude`, with `sleep` below it
        let real_claude = home.path().join("real/claude");
        write_claude_that_sleeps(&real_claude);
        let shown = |p: &Path| claudecat::fleet_sessions::quote(&p.to_string_lossy());
        let bin = home.path().join("bin");
        // The private socket or nothing: were the binary ever to leave the socket out, the call
        // is refused here, so no call of it can reach the server of the machine running the tests.
        write_program(
            &bin.join("tmux"),
            &format!(
                concat!(
                    "#!/bin/sh\n",
                    "for a; do case $a in -L|-S|-L?*|-S?*|--socket-name|--socket-name=*|--socket-path|--socket-path=*) p=1;; esac; done\n",
                    "[ \"$p\" = 1 ] || {{ echo \"the tmux of the tests: no private socket was named\" >&2; exit 97; }}\n",
                    "for a; do [ \"$a\" = default ] && {{ echo \"the tmux of the tests: the default socket is nobody's to test on\" >&2; exit 98; }}; done\n",
                    "{{ for a; do printf '%s\\n' \"$a\"; done; printf -- '---\\n'; }} >> {}\n",
                    "exec {} -f /dev/null \"$@\"\n"
                ),
                shown(&home.path().join("tmux.calls")),
                shown(tmux),
            ),
        );
        // the user's systemd manager answers (0) or not (1); `is-active` answers the same
        std::fs::write(home.path().join("systemctl.exit"), "0\n").unwrap();
        write_program(
            &bin.join("systemctl"),
            &format!(
                "#!/bin/sh\nexit \"$(cat {} 2>/dev/null)\"\n",
                shown(&home.path().join("systemctl.exit"))
            ),
        );
        // says what it was asked to run in a scope, then runs it without one
        write_program(
            &bin.join("systemd-run"),
            &format!(
                "#!/bin/sh\n{{ printf '%s\\n' \"$@\"; printf -- '---\\n'; }} >> {}\nshift 2\nexec \"$@\"\n",
                shown(&home.path().join("systemd-run.args"))
            ),
        );
        write_program(&bin.join("claude"), FAKE_CLAUDE);
        // a launcher that is not claude: claude ends up below it
        write_program(&bin.join("zcode"), "#!/bin/sh\nclaude \"$@\"\n");
        let mut path = std::ffi::OsString::from(&bin);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()));
        let db = sqlited();
        exec(&db, claudecat::fleet_sessions::CREATE_SESSIONS_SQL);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let fake_log = home.path().join("fake-claude.log");
        Rig {
            home,
            tmux: tmux.to_path_buf(),
            socket: format!("claudecat-test-{}-{nanos}", std::process::id()),
            path,
            real_claude,
            fake_log,
            db,
        }
    }

    fn path_of(&self, rest: &str) -> std::path::PathBuf {
        self.home.path().join(rest)
    }

    fn marker(&self) -> std::path::PathBuf {
        self.path_of(&format!("run/{}/claudecat/boot-done", my_uid()))
    }

    /// The runtime directory of the rig: `<root>/<uid>`.
    fn runtime(&self) -> std::path::PathBuf {
        self.path_of(&format!("run/{}", my_uid()))
    }

    /// What the binary asked of tmux, each call as its argv.
    fn tmux_calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.path_of("tmux.calls"))
            .unwrap_or_default()
            .split("---\n")
            .filter(|call| !call.trim().is_empty())
            .map(|call| call.lines().map(str::to_owned).collect())
            .collect()
    }

    /// Everything the binary may read is the test's: no config, no runtime directory, no tmux
    /// server, no systemd and no store of the machine running the tests.
    fn env(&self, c: &mut Command) {
        c.env("HOME", self.home.path())
            .env("PATH", &self.path)
            .env("XDG_RUNTIME_DIR", self.runtime())
            // the seams of the tests, behind their gate: where the runtime root is, and the socket
            .env("CLAUDECAT_TEST_SEAMS", "1")
            .env("CLAUDECAT_RUNTIME_ROOT", self.path_of("run"))
            .env("CLAUDECAT_DATA_DIR", self.path_of("data"))
            .env("XDG_STATE_HOME", self.path_of("state"))
            .env("CLAUDECAT_GATE_DIR", self.path_of("gate"))
            .env("CLAUDECAT_FLEET_URL", &self.db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_TMUX_SOCKET_NAME", &self.socket)
            .env("CLAUDECAT_FAKE_LOG", &self.fake_log)
            .env("CLAUDECAT_FAKE_REAL", &self.real_claude)
            .env("CLAUDECAT_FAKE_NO_HISTORY", self.path_of("no-history"))
            .env("CLAUDECAT_FAKE_FAIL", self.path_of("fails"))
            .env_remove("CLAUDECAT_PROC_ROOT")
            .env_remove("CLAUDE_CONFIG_DIR");
    }

    /// The binary with `args`, on this rig's environment as it is.
    fn binary(&self, args: &[&str]) -> Output {
        let mut c = claudecat_command(self.home.path());
        c.args(args);
        self.env(&mut c);
        c.output().unwrap()
    }

    /// This test's own tmux: the private socket, and no configuration.
    fn tmux(&self, args: &[&str]) -> Output {
        let mut c = Command::new(&self.tmux);
        c.args(["-f", "/dev/null", "-L", &self.socket]).args(args);
        self.env(&mut c);
        c.output().unwrap()
    }

    fn tmux_ok(&self, args: &[&str]) -> String {
        let out = self.tmux(args);
        assert!(
            out.status.success(),
            "tmux {args:?} failed: {}",
            text(&out.stderr)
        );
        text(&out.stdout)
    }

    /// The id and pid of the one pane of `target`.
    fn pane_ids(&self, target: &str) -> (String, u32) {
        let listed = self.tmux_ok(&["list-panes", "-t", target, "-F", "#{pane_id} #{pane_pid}"]);
        let mut fields = listed.split_whitespace();
        let id = fields.next().unwrap().to_owned();
        let pid: u32 = fields.next().unwrap().parse().unwrap();
        (id, pid)
    }

    /// Whether a session is there (asked in a way that starts no server).
    fn has_session(&self, session: &str) -> bool {
        let target = format!("={session}");
        self.tmux(&["list-panes", "-t", &target, "-F", "#{pane_id}"])
            .status
            .success()
    }

    fn row(&self, session: &str, dir: &str, launcher: &str) {
        exec(
            &self.db,
            &format!(
                "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES ({}, {}, {}, 'Bsr nuc', 'continue', {}, '[]', 1, '2026-11-29T00:00:00Z')",
                sql_text(&this_host()),
                sql_text(session),
                sql_text(dir),
                sql_text(launcher)
            ),
        );
    }

    /// `fleet ensure <args>`: its exit code, what it said, what it complained of.
    fn ensure(&self, args: &[&str]) -> (i32, Vec<String>, String) {
        let mut c = claudecat_command(self.home.path());
        c.args(["fleet", "ensure"]).args(args);
        self.env(&mut c);
        let out = c.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            text(&out.stdout).lines().map(str::to_owned).collect(),
            text(&out.stderr),
        )
    }

    /// Each start of the fake claude: its directory, its argv, and how it ended.
    fn invocations(&self) -> Vec<(String, Vec<String>, String)> {
        let mut out = Vec::new();
        let mut current: Option<(String, Vec<String>, String)> = None;
        for line in std::fs::read_to_string(&self.fake_log)
            .unwrap_or_default()
            .lines()
        {
            let Some(at) = current.as_mut() else {
                assert!(line.starts_with("cwd="), "{line:?} before any start");
                current = Some((line[4..].to_owned(), Vec::new(), String::new()));
                continue;
            };
            match line.strip_prefix("arg=") {
                Some(arg) => at.1.push(arg.to_owned()),
                None if line == "---" => out.push(current.take().unwrap()),
                None if line == "start" || line.starts_with("exit=") => at.2 = line.to_owned(),
                None => panic!("a line of the fake's log that is not known: {line:?}"),
            }
        }
        out
    }

    /// What the last `fleet push` told the fleet of this host's desired sessions.
    fn pushed_desired(&self) -> Vec<(String, String)> {
        let requests = self.db.stub.requests.lock().unwrap();
        let found = requests.iter().rev().find_map(|(_, body)| {
            let stmt = body["requests"].as_array()?.iter().find(|r| {
                r["stmt"]["sql"]
                    .as_str()
                    .is_some_and(|sql| sql.starts_with("INSERT INTO claudecat_fleet ("))
            })?;
            let payload: Value =
                serde_json::from_str(stmt["stmt"]["args"][2]["value"].as_str()?).ok()?;
            Some(payload)
        });
        found
            .and_then(|p| {
                p["desired_sessions"].as_array().map(|a| {
                    a.iter()
                        .map(|d| {
                            (
                                d["session"].as_str().unwrap_or("").to_owned(),
                                d["state"].as_str().unwrap_or("").to_owned(),
                            )
                        })
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    fn pushes(&self) -> usize {
        self.db
            .stub
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, body)| body.to_string().contains("INSERT INTO claudecat_fleet ("))
            .count()
    }

    /// What `systemd-run` was asked to run: each call as its argv.
    fn scoped_runs(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.path_of("systemd-run.args"))
            .unwrap_or_default()
            .split("---\n")
            .filter(|call| !call.trim().is_empty())
            .map(|call| call.lines().map(str::to_owned).collect())
            .collect()
    }

    /// A file under the home that was written, and its mode.
    fn file_mode(&self, rest: &str) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(self.path_of(rest))
            .unwrap_or_else(|e| panic!("{rest} was not written: {e}"))
            .permissions()
            .mode()
            & 0o777
    }

    /// A session whose one pane is an idle shell in `dir`: its pane's id and pid.
    fn idle_session(&self, session: &str, dir: &std::path::Path) -> (String, u32) {
        let dir = dir.to_string_lossy().into_owned();
        self.tmux_ok(&[
            "new-session",
            "-d",
            "-s",
            session,
            "-c",
            dir.as_str(),
            "-x",
            "80",
            "-y",
            "24",
        ]);
        self.pane_of(&format!("={session}"))
    }

    /// The id and pid of the one pane of `target`, once it is a shell with nothing in front.
    fn pane_of(&self, target: &str) -> (String, u32) {
        let (id, pid) = self.pane_ids(target);
        let idle = || {
            let s = procs();
            s.comm(pid)
                .is_some_and(|c| claudecat::fleet_sessions::Shell::from_comm(c).is_supported())
                && s.is_foreground(pid)
        };
        assert!(
            wait_until(idle),
            "pane {id} is not a shell in the foreground: comm {:?}, in front {:?}",
            procs().comm(pid).unwrap_or("gone"),
            procs().foreground_program(pid)
        );
        // that has read whatever it reads on start
        std::thread::sleep(std::time::Duration::from_millis(200));
        (id, pid)
    }

    fn run_in(&self, target: &str, line: &str) {
        self.tmux_ok(&["send-keys", "-t", target, "-l", "--", line]);
        self.tmux_ok(&["send-keys", "-t", target, "Enter"]);
    }

    /// Waits for the fake claude under `pane`, whole (with its `sleep` below it); its pid.
    fn wait_claude(&self, pane: u32) -> u32 {
        assert!(
            wait_until(|| whole_claude_below(&procs(), pane).is_some()),
            "no claude below pane {pane}"
        );
        whole_claude_below(&procs(), pane).unwrap()
    }

    /// A session that runs `launcher` from an idle shell in `dir`, as the sessions this is for
    /// do; the pid of the claude it became.
    fn claude_in(&self, session: &str, dir: &std::path::Path, launcher: &str) -> u32 {
        // typed into the pane by its id: tmux 3.4 takes `=session` for `list-panes`, but not as
        // the target of `send-keys`, `show-options` or `attach-session`
        let (id, pane) = self.idle_session(session, dir);
        self.run_in(
            &id,
            &format!(
                "cd -- {} && {launcher} 100000",
                claudecat::fleet_sessions::quote(&dir.to_string_lossy())
            ),
        );
        self.wait_claude(pane)
    }
}

/// The test's private server, killed when the guard is dropped, panic or not.
struct Server {
    tmux: std::path::PathBuf,
    socket: String,
    home: std::path::PathBuf,
}

impl Server {
    fn guard(rig: &Rig) -> Server {
        Server {
            tmux: rig.tmux.clone(),
            socket: rig.socket.clone(),
            home: rig.home.path().to_path_buf(),
        }
    }

    /// The server is up, with a session of its own to keep it so; `shell` is the shell of the
    /// panes made from here on.
    fn start(rig: &Rig, shell: &str) -> Server {
        let server = Self::guard(rig);
        let home = rig.home.path().to_string_lossy().into_owned();
        rig.tmux_ok(&[
            "new-session",
            "-d",
            "-s",
            "setup",
            "-c",
            home.as_str(),
            "-x",
            "80",
            "-y",
            "24",
        ]);
        rig.tmux_ok(&["set-option", "-g", "default-shell", shell]);
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new(&self.tmux)
            .args(["-f", "/dev/null", "-L", &self.socket, "kill-server"])
            .env("HOME", &self.home)
            .stderr(std::process::Stdio::null())
            .output();
        // the socket file outlives the server that made it: the tests leave none behind
        let base = std::env::var_os("TMUX_TMPDIR").map_or_else(
            || std::path::PathBuf::from("/tmp"),
            std::path::PathBuf::from,
        );
        let _ = std::fs::remove_file(base.join(format!("tmux-{}/{}", my_uid(), self.socket)));
    }
}

/// A child of the test, killed when the guard is dropped, panic or not.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A process group of the test, killed when the guard is dropped, panic or not.
struct Group(u32);

impl Drop for Group {
    fn drop(&mut self) {
        // `--`: to procps' `kill`, a negative number on its own is an option, not a group
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.0)])
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Whether `pid` is gone, as `kill(pid, 0)` tells it: ESRCH says no such process. Signal
/// 0 asks without signalling, on macOS as on Linux -- unlike a `/proc/{pid}` look, which
/// on a Mac finds nothing whether the process is there or not, and so proved nothing. A
/// successful kill or EPERM says it is still there; a pid `kill` cannot be asked about,
/// or any other error, is not proven gone. A zombie still answers until it is reaped, so
/// callers poll: the leader is reaped by whoever started it, and an orphan by init.
fn pid_gone(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill(2)` with signal 0 sends nothing; it only asks, and has no other
    // precondition.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Whether every pid is gone, waited for up to a generous bound (`secs`): a slow machine
/// and init reaping an orphan take their seconds. True only when `pid_gone` said so of
/// every pid there was.
fn wait_gone(pids: &[u32], secs: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if pids.iter().all(|&p| pid_gone(p)) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_creates_a_missing_session_types_the_line_and_sees_the_fake_claude() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    for shell in ["/bin/sh", "/bin/bash", "/usr/bin/zsh"] {
        if std::fs::metadata(shell).is_err() {
            eprintln!("SKIP: {shell} is not installed");
            continue;
        }
        let rig = Rig::new(&tmux);
        let _server = Server::start(&rig, shell);
        // a directory the line has to quote its way into: a quote, spaces, a dollar, brackets
        let dir = rig.path_of("work/it's $x (y)");
        std::fs::create_dir_all(&dir).unwrap();
        rig.row("bsr", "~/work/it's $x (y)", "claude");
        let (code, said, err) = rig.ensure(&[]);
        // what the pane shows, for a failure to tell what the shell did with the line
        let screen = || {
            let panes = text(
                &rig.tmux(&[
                    "list-panes",
                    "-a",
                    "-F",
                    "#{session_name} #{pane_id} dead=#{pane_dead} status=#{pane_dead_status} cmd=#{pane_current_command}",
                ])
                .stdout,
            );
            let mut shown = panes.clone();
            for id in panes.lines().filter_map(|l| l.split_whitespace().nth(1)) {
                let seen = text(
                    &rig.tmux(&["capture-pane", "-p", "-S", "-", "-t", id])
                        .stdout,
                );
                shown.push_str(&format!("--- {id}\n{}\n", seen.trim_end()));
            }
            shown
        };
        assert_eq!(code, 0, "{shell}: {said:?} {err}\n{}", screen());
        let line = line_of(&said, "bsr");
        assert!(line.contains(": started — typed into %"), "{shell}: {line}");
        // through a real tty, the line as the official function writes it: nothing to continue,
        // so the first claude exits 1 and the second, in the same directory, is the one that stays
        let shown = dir.to_string_lossy().into_owned();
        assert_eq!(
            rig.invocations(),
            vec![
                (
                    shown.clone(),
                    ["--continue", "-n", "Bsr nuc"].map(str::to_owned).to_vec(),
                    "exit=1".to_owned()
                ),
                (
                    shown.clone(),
                    ["-n", "Bsr nuc"].map(str::to_owned).to_vec(),
                    "start".to_owned()
                ),
            ],
            "{shell}"
        );
        // claude is below the pane's shell -- named by its comm, whatever argv[0] says -- in the
        // row's directory
        let (_, pane) = rig.pane_ids("=bsr");
        rig.wait_claude(pane);
        let procs = procs();
        assert!(
            claudecat::fleet_sessions::Shell::from_comm(procs.comm(pane).unwrap()).is_supported(),
            "{shell}: {:?}",
            procs.comm(pane)
        );
        assert_eq!(
            procs
                .claudes()
                .into_iter()
                .filter(|(_, cwd)| *cwd == shown)
                .count(),
            1,
            "{shell}: one claude in the row's directory"
        );
        // the window keeps its name while claude is what runs in it
        let window = rig.tmux_ok(&["list-panes", "-t", "=bsr", "-F", "#{window_id}"]);
        assert_eq!(
            rig.tmux_ok(&[
                "show-window-options",
                "-t",
                window.trim(),
                "automatic-rename"
            ])
            .trim(),
            "automatic-rename off",
            "{shell}"
        );
        assert_ne!(
            rig.tmux_ok(&["list-windows", "-t", "=bsr", "-F", "#{window_name}"])
                .trim(),
            "claude",
            "{shell}"
        );
        // the copy, the state and the log: written, and for this user only
        for name in [
            "data/fleet-sessions.json",
            "data/fleet-ensure-state.json",
            "data/fleet-ensure.log",
        ] {
            assert_eq!(rig.file_mode(name), 0o600, "{shell}: {name}");
        }
        let log = std::fs::read_to_string(rig.path_of("data/fleet-ensure.log")).unwrap();
        assert_eq!(log.lines().count(), 1, "{shell}: {log}");
        assert!(
            log.contains("\"state\":\"started\"") && log.contains("\"session\":\"bsr\""),
            "{log}"
        );
        // what the fleet is told: there, and running
        assert_eq!(
            rig.pushed_desired(),
            [("bsr".to_owned(), "ok".to_owned())],
            "{shell}"
        );
        // the next ensure finds it and leaves it alone
        let (code, said, err) = rig.ensure(&[]);
        assert_eq!(
            (code, state_of(&line_of(&said, "bsr"))),
            (0, "ok"),
            "{shell}: {said:?} {err}"
        );
        assert_eq!(
            rig.invocations().len(),
            2,
            "{shell}: typed into a session that runs claude: {said:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_starts_a_row_with_its_env_before_the_launcher() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    // this machine allows the env key, by the value as written, and a launcher that says what
    // it was given
    let allow = rig.path_of(".config/claudecat/fleet-allow.toml");
    std::fs::write(
        &allow,
        "launchers = [\"envsay\"]\n[env]\nCLAUDE_CONFIG_DIR = \"~/\\\\.claude-[a-z]+\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&allow, std::fs::Permissions::from_mode(0o600)).unwrap();
    write_program(
        &rig.path_of("bin/envsay"),
        &format!(
            "#!/bin/sh\nprintf 'cfg=%s\\n' \"$CLAUDE_CONFIG_DIR\" >> {}\nexec {} 100000\n",
            claudecat::fleet_sessions::quote(&rig.fake_log.to_string_lossy()),
            claudecat::fleet_sessions::quote(&rig.real_claude.to_string_lossy())
        ),
    );
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    // the row with its env, as the coordinator's `set` writes it
    exec(
        &rig.db,
        &format!(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, window, dir, name, start, launcher, args, enabled, updated_at, squad, flagship, env) VALUES ({}, 'bsr', NULL, '~/w', 'Bsr nuc', 'new', 'envsay', '[]', 1, '2026-11-29T00:00:00Z', NULL, 0, {})",
            sql_text(&this_host()),
            sql_text("{\"CLAUDE_CONFIG_DIR\":\"~/.claude-work\"}")
        ),
    );
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 0, "{said:?} {err}");
    assert_eq!(state_of(&line_of(&said, "bsr")), "started");
    // the line typed into the pane: `env` with the home of this machine in the value's place,
    // before the launcher (the line travels tmux-quoted, so its own quotes are escaped)
    let home = rig.home.path().to_string_lossy().into_owned();
    let typed = rig
        .tmux_calls()
        .iter()
        .map(|c| c.join(" "))
        .find(|c| c.contains("send-keys -t"))
        .expect("no send-keys was made");
    let line = format!(
        "cd -- {} && env {} {} {} 'envsay' '-n' 'Bsr nuc'",
        claudecat::fleet_sessions::quote(&format!("{home}/w")),
        claudecat::fleet_sessions::quote("AIB_AUTHOR=bsr"),
        claudecat::fleet_sessions::quote("AIB_NAME=bsr"),
        claudecat::fleet_sessions::quote(&format!("CLAUDE_CONFIG_DIR={home}/.claude-work"))
    );
    let word = claudecat::fleet_tmux::tmux_quote(&line);
    assert!(typed.contains(&word), "{typed} vs {word}");
    // and the launcher ran with it: it says what it saw of the variable
    assert_eq!(
        std::fs::read_to_string(&rig.fake_log)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [format!("cfg={home}/.claude-work").as_str()],
        "what the launcher saw of the variable the line set"
    );
    // the next ensure leaves the running session alone: the env is not typed again
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (code, state_of(&line_of(&said, "bsr"))),
        (0, "ok"),
        "{said:?} {err}"
    );
    assert_eq!(
        std::fs::read_to_string(&rig.fake_log)
            .unwrap()
            .lines()
            .count(),
        1,
        "typed into a session that runs the launcher"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_dry_run_says_the_line_with_the_values_of_secret_env_names_masked() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let allow = rig.path_of(".config/claudecat/fleet-allow.toml");
    std::fs::write(
        &allow,
        "launchers = [\"claude\"]\n[env]\nGH_TOKEN = \"[a-z0-9-]+\"\nCLAUDE_CONFIG_DIR = \"~/\\\\.claude-[a-z]+\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&allow, std::fs::Permissions::from_mode(0o600)).unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    exec(
        &rig.db,
        &format!(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, window, dir, name, start, launcher, args, enabled, updated_at, squad, flagship, env, group_name, aib_aliases) VALUES ({}, 'bsr', NULL, '~/w', 'Bsr nuc', 'new', 'claude', '[]', 1, '2026-11-29T00:00:00Z', NULL, 0, {}, 'bsrgrp', {})",
            sql_text(&this_host()),
            sql_text("{\"CLAUDE_CONFIG_DIR\":\"~/.claude-work\",\"GH_TOKEN\":\"ghp-very-secret\"}"),
            sql_text("[\"mgpu\",\"NUC\"]")
        ),
    );
    let (code, said, err) = rig.ensure(&["--dry-run"]);
    assert_eq!(code, 0, "{said:?} {err}");
    let all = format!("{said:?}{err}");
    assert!(!all.contains("ghp-very-secret"), "{all}");
    let line = line_of(&said, "bsr");
    assert!(line.contains("GH_TOKEN=***"), "{line}");
    assert!(line.contains(".claude-work"), "{line}");
    // the row's aib exports are in the line a dry run says, quoted as every other word is
    for word in ["AIB_NAME=bsr,bsrgrp,mgpu,NUC", "AIB_AUTHOR=bsr"] {
        assert!(
            line.contains(&claudecat::fleet_sessions::quote(word)),
            "{word} quoted: {line}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_waits_for_a_login_shell_that_still_runs_what_it_runs_on_start() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    // the message of the day not shown in this home yet, as after a boot: Ubuntu's login shell
    // runs update-motd in front of the pane then, and the first ensure of the day used to answer
    // `busy` to the pane it had made itself (on a machine whose shell runs nothing, this is the
    // plain case)
    std::fs::remove_file(rig.path_of(".motd_shown")).unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (code, state_of(&line_of(&said, "bsr"))),
        (0, "started"),
        "{said:?} {err}"
    );
    assert_eq!(rig.invocations().len(), 2, "{said:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_leaves_a_session_that_already_runs_claude_alone() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    let claude = rig.claude_in("bsr", &dir, "claude");
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (code, state_of(&line_of(&said, "bsr"))),
        (0, "ok"),
        "{said:?} {err}"
    );
    assert_eq!(
        rig.invocations().len(),
        1,
        "typed into a session that runs claude: {said:?}"
    );
    let (_, pane) = rig.pane_ids("=bsr");
    // the pane, the claude it ran before, and the `sleep` that claude of the tests runs below
    // itself: the same processes, nothing restarted
    let below = procs().below(pane);
    assert_eq!(
        below.first_chunk::<2>(),
        Some(&[pane, claude]),
        "the same processes: nothing was restarted: {below:?}"
    );
    assert_eq!(below.len(), 3, "{below:?}");
    assert_eq!(rig.pushed_desired(), [("bsr".to_owned(), "ok".to_owned())]);
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_sees_a_claude_that_is_a_grandchild_through_a_wrapper() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    // the wrapper is one of this machine's launchers
    let allow = rig.path_of(".config/claudecat/fleet-allow.toml");
    std::fs::write(&allow, "launchers = [\"claude\", \"zcode\"]\n").unwrap();
    std::fs::set_permissions(&allow, std::fs::Permissions::from_mode(0o600)).unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    let (id, pane) = rig.idle_session("bsr", &dir);
    rig.run_in(
        &id,
        &format!(
            "cd -- {} && zcode -n 'Bsr nuc'",
            claudecat::fleet_sessions::quote(&dir.to_string_lossy())
        ),
    );
    let claude = rig.wait_claude(pane);
    // shell, wrapper, claude, and the `sleep` the claude of the tests runs below itself: the
    // pane's shell is not claude's parent, and the wrapper is named after its own file, not after
    // the shell that runs it
    let procs = procs();
    let mut chain = procs.below(pane);
    chain.retain(|&p| p != pane);
    assert_eq!(chain.len(), 3, "{chain:?}");
    assert_eq!((procs.comm(chain[0]), chain[1]), (Some("zcode"), claude));
    assert_eq!(
        (procs.ppids.get(&claude), procs.ppids.get(&chain[2])),
        (Some(&chain[0]), Some(&claude))
    );
    rig.row("bsr", &dir.to_string_lossy(), "zcode");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (code, state_of(&line_of(&said, "bsr"))),
        (0, "ok"),
        "{said:?} {err}"
    );
    assert_eq!(
        rig.invocations(),
        vec![(
            dir.to_string_lossy().into_owned(),
            vec!["-n".to_owned(), "Bsr nuc".to_owned()],
            "start".to_owned(),
        )],
        "typed into a session that runs claude: {said:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_reports_a_claude_in_the_same_directory_in_another_session_as_running_elsewhere() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let dir = |name: &str| {
        let dir = rig.path_of(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    // a row that names its directory through a link, one with a trailing slash, and one whose
    // session was started through a link: one physical directory each, as the rules ask
    let (real, real2, real3) = (dir("real"), dir("real2"), dir("real3"));
    let (link, link2) = (rig.path_of("link"), rig.path_of("link2"));
    std::os::unix::fs::symlink(&real, &link).unwrap();
    std::os::unix::fs::symlink(&real2, &link2).unwrap();
    let claude = rig.claude_in("other", &real, "claude");
    rig.claude_in("other2", &real3, "claude");
    rig.claude_in("mine", &link2, "claude");
    rig.row("link", &link.to_string_lossy(), "claude");
    rig.row("slash", &format!("{}/", real3.display()), "claude");
    rig.row("mine", &link2.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 3, "{said:?} {err}");
    let elsewhere = line_of(&said, "link");
    assert_eq!(state_of(&elsewhere), "running-elsewhere", "{elsewhere}");
    assert!(
        elsewhere.contains(&format!("pid {claude} ")) && elsewhere.contains("`other`"),
        "{elsewhere}"
    );
    let slash = line_of(&said, "slash");
    assert_eq!(state_of(&slash), "running-elsewhere", "{slash}");
    assert!(slash.contains("`other2`"), "{slash}");
    assert_eq!(state_of(&line_of(&said, "mine")), "ok", "{said:?}");
    // a second conversation was not started, not even an empty session for it
    assert!(
        !rig.has_session("link") && !rig.has_session("slash"),
        "{said:?}"
    );
    assert_eq!(rig.invocations().len(), 3, "{said:?}");
    let mut told = rig.pushed_desired();
    told.sort();
    assert_eq!(
        told,
        [
            ("link", "running-elsewhere"),
            ("mine", "ok"),
            ("slash", "running-elsewhere")
        ]
        .map(|(session, state)| (session.to_owned(), state.to_owned()))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_calls_a_pane_in_copy_mode_busy_and_types_nothing() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    let (id, pane) = rig.idle_session("bsr", &dir);
    rig.tmux_ok(&["copy-mode", "-t", &id]);
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    let line = line_of(&said, "bsr");
    assert_eq!((code, state_of(&line)), (3, "busy"), "{said:?} {err}");
    assert!(line.contains("copy-mode"), "{line}");
    assert!(rig.invocations().is_empty(), "{line}");
    assert_eq!(procs().below(pane), vec![pane], "{line}");
    assert!(
        !rig.tmux_ok(&["capture-pane", "-p", "-J", "-t", &id])
            .contains("cd --"),
        "the line is in the pane"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_reports_a_held_session_as_held_and_starts_it_once_released() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.idle_session("bsr", &dir);
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&["--hold", "bsr"]);
    assert_eq!(code, 0, "{said:?} {err}");
    // `@claudecat-hold` on the row's session, as the panes of the server tell it
    let hold = |rig: &Rig| -> String {
        rig.tmux_ok(&[
            "list-panes",
            "-a",
            "-F",
            "#{session_name} #{@claudecat-hold}",
        ])
        .lines()
        .filter_map(|l| l.strip_prefix("bsr "))
        .next()
        .unwrap_or_default()
        .to_owned()
    };
    assert_eq!(hold(&rig), "on");
    let (code, said, err) = rig.ensure(&[]);
    let line = line_of(&said, "bsr");
    assert_eq!((code, state_of(&line)), (0, "held"), "{said:?} {err}");
    assert!(line.contains("--release bsr"), "{line}");
    assert!(rig.invocations().is_empty(), "typed into a held session");
    let (code, said, err) = rig.ensure(&["--release", "bsr"]);
    assert_eq!(code, 0, "{said:?} {err}");
    assert_eq!(hold(&rig), "", "still held");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (
            code,
            state_of(&line_of(&said, "bsr")),
            rig.invocations().len()
        ),
        (0, "started", 2),
        "{said:?} {err}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_dry_run_creates_no_session_types_nothing_and_writes_nothing() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    // systemd or not, nothing is to be started
    std::fs::write(rig.path_of("systemctl.exit"), "0\n").unwrap();
    std::fs::remove_file(rig.marker()).unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&["--dry-run", "--boot"]);
    assert_eq!(code, 0, "{said:?} {err}");
    let line = line_of(&said, "bsr");
    assert_eq!(state_of(&line), "would-start", "{line}");
    assert!(
        line.contains(&format!(
            "would type into a session or window that would be created: cd -- {} && ",
            claudecat::fleet_sessions::quote(&dir.to_string_lossy())
        )),
        "{line}"
    );
    // no server, no keys, no scope
    assert!(
        !rig.tmux(&["list-sessions"]).status.success(),
        "a tmux server was started"
    );
    assert!(rig.invocations().is_empty());
    assert!(
        rig.scoped_runs().is_empty(),
        "systemd-run was asked to run something"
    );
    // nothing written: not the copy, not the state, not the log, not the boot marker
    for name in [
        "data/fleet-sessions.json",
        "data/fleet-ensure-state.json",
        "data/fleet-ensure.log",
    ] {
        assert!(
            std::fs::metadata(rig.path_of(name)).is_err(),
            "{name} was written"
        );
    }
    assert!(!rig.marker().exists(), "the boot was marked done");
    assert!(
        !rig.runtime().join("claudecat/fleet-ensure.lock").exists(),
        "the lock file was made"
    );
    assert!(
        said.iter()
            .any(|l| l.contains("a dry run makes nothing, so it takes no lock")),
        "{said:?}"
    );
    // and nothing pushed: the two requests are the read (the table's columns, then its rows)
    assert_eq!(rig.pushes(), 0);
    assert_eq!(rig.db.stub.requests.lock().unwrap().len(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_stops_sending_after_two_failures_in_this_boot_until_retry() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    // nothing the keys bring up stays up
    std::fs::write(rig.path_of("fails"), "").unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    // The fake exits at once, but the script itself is called `claude` while it runs. On a
    // busy machine ensure may see it alive both when it confirms the start and at the check
    // after ensure: then the run is `started`, exit 0, and nothing is counted. A start is
    // either never confirmed (`failed`, exit 1), confirmed for a moment and found dead at
    // the check (`started`, exit 6, with the died line), or seen alive to the end
    // (`started`, exit 0). All three are kept, without loosening what the test is for: two
    // COUNTED failures in this boot stop the sending, the next run sends nothing and names
    // `--retry`, and `--retry` sends once more and no more.
    //
    // What the product stores after a seen-alive run decides the counting: `record` writes
    // a `started` that stayed up with the failures cleared, so such a run does not merely
    // fail to add one -- it clears an earlier counted failure too (and counts as a start
    // for flapping). The loop below therefore goes by the state file, not by how many runs
    // it has made.
    let mut counted = 0usize;
    let mut sending = 0usize;
    let mut seen_alive = 0usize;
    // The bound on re-running a seen-alive start: the most sending runs two counted
    // failures can take with at most two seen-alive starts clearing them is six (fail,
    // seen-alive, fail, seen-alive, fail, fail); a third seen-alive start brings flapping
    // instead, which the loop names below rather than waits out.
    const MAX_SENDING_RUNS: usize = 6;
    // A run seen alive may return while the first half of its line still runs: wait until
    // the fake is gone and both halves have run (`want` invocations) before counting them,
    // in the loop and on `--retry` alike.
    let settled = |pane_pid: u32, want: usize| {
        wait_until(|| {
            let s = procs();
            !s.below(pane_pid)
                .iter()
                .any(|p| s.comm(*p) == Some("claude"))
                && rig.invocations().len() == want
        })
    };
    while counted < 2 {
        assert!(
            sending < MAX_SENDING_RUNS,
            "after {sending} sending runs ({seen_alive} seen alive at the checks) only \
             {counted} counted failure(s) stand: the two counted failures were never reached"
        );
        let (code, said, err) = rig.ensure(&["--confirm-timeout-secs", "1"]);
        sending += 1;
        let line = line_of(&said, "bsr");
        if said.iter().any(|l| l.contains("died after it was started")) {
            assert_eq!((code, state_of(&line)), (6, "started"), "{said:?} {err}");
            counted += 1;
        } else if (code, state_of(&line)) == (0, "started") {
            // Seen alive to the end: the line was sent, but nothing was counted, and an
            // earlier count is cleared in the state file (asserted below).
            seen_alive += 1;
            counted = 0;
            // The fake is still alive as this test goes on, and the next run would judge
            // a claude already here rather than a start: wait for both halves of the line
            // to have run and the fake to be gone.
            let (_, pane_pid) = rig.pane_ids("=bsr");
            assert!(
                settled(pane_pid, 2 * sending),
                "the fake claude seen alive did not go away: {said:?} {err}"
            );
        } else if state_of(&line) == "flapping" {
            panic!(
                "flapping stopped the sending after {sending} sending runs ({seen_alive} \
                 seen alive) with only {counted} counted failure(s): {line}"
            );
        } else {
            assert_eq!((code, state_of(&line)), (1, "failed"), "{said:?} {err}");
            assert!(
                line.contains(&format!("(failure {})", counted + 1)),
                "{line}"
            );
            counted += 1;
        }
        let state = std::fs::read_to_string(rig.path_of("data/fleet-ensure-state.json")).unwrap();
        assert!(
            state.contains(&format!("\"failures\":{counted}")),
            "counted failures {counted} are not what the state file says: {state}"
        );
        // both halves of the line ran in every run that sent, however it was counted
        assert_eq!(rig.invocations().len(), 2 * sending, "{said:?} {err}");
    }
    let (code, said, err) = rig.ensure(&["--confirm-timeout-secs", "1"]);
    let line = line_of(&said, "bsr");
    assert_eq!((code, state_of(&line)), (1, "failed"), "{said:?} {err}");
    assert!(
        line.contains("twice") && line.contains("--retry bsr"),
        "{line}"
    );
    assert_eq!(
        rig.invocations().len(),
        2 * sending,
        "sent a third time: {line}"
    );
    let state = std::fs::read_to_string(rig.path_of("data/fleet-ensure-state.json")).unwrap();
    assert!(state.contains("\"failures\":2"), "{state}");
    // a person says try again: once more, and no more. The retry run may come out any of
    // the three ways; counted or seen alive, it sends both halves once and stops there.
    let (code, said, err) = rig.ensure(&["--retry", "bsr", "--confirm-timeout-secs", "1"]);
    sending += 1;
    let line = line_of(&said, "bsr");
    let retry_counted = if said.iter().any(|l| l.contains("died after it was started")) {
        assert_eq!((code, state_of(&line)), (6, "started"), "{said:?} {err}");
        1
    } else if (code, state_of(&line)) == (0, "started") {
        // Seen alive on `--retry` too: the first half may still be running, so wait as
        // the loop does before the count below is read -- after the wait it is exactly
        // `2 * sending`, which is what stops a second sending.
        let (_, pane_pid) = rig.pane_ids("=bsr");
        assert!(
            settled(pane_pid, 2 * sending),
            "the fake claude seen alive on --retry did not go away: {said:?} {err}"
        );
        0
    } else {
        assert_eq!((code, state_of(&line)), (1, "failed"), "{said:?} {err}");
        assert!(line.contains("(failure 1)"), "{line}");
        1
    };
    let state = std::fs::read_to_string(rig.path_of("data/fleet-ensure-state.json")).unwrap();
    assert!(
        state.contains(&format!("\"failures\":{retry_counted}")),
        "the retry run's counted failures {retry_counted} are not what the state file says: {state}"
    );
    assert_eq!(rig.invocations().len(), 2 * sending, "{said:?} {err}");
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_calls_a_row_whose_session_runs_claude_in_another_window_ok() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let (dir, start) = (rig.path_of("w"), rig.path_of("x"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&start).unwrap();
    // claude runs in the row's directory, in another window of the row's session; the window a
    // row without one is typed into is idle
    let (_, first) = rig.idle_session("bsr", &start);
    let start = start.to_string_lossy().into_owned();
    rig.tmux_ok(&[
        "new-window",
        "-d",
        "-t",
        "=bsr",
        "-n",
        "other",
        "-c",
        start.as_str(),
    ]);
    let (id, pane) = rig.pane_of("=bsr:other");
    rig.run_in(
        &id,
        &format!(
            "cd -- {} && claude 100000",
            claudecat::fleet_sessions::quote(&dir.to_string_lossy())
        ),
    );
    rig.wait_claude(pane);
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (code, state_of(&line_of(&said, "bsr"))),
        (0, "ok"),
        "{said:?} {err}"
    );
    assert_eq!(
        rig.invocations().len(),
        1,
        "typed into the idle window: {said:?}"
    );
    assert_eq!(procs().below(first), vec![first], "{said:?}");
    assert_eq!(rig.pushed_desired(), [("bsr".to_owned(), "ok".to_owned())]);
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_leaves_a_session_someone_typed_in_alone_and_fills_one_whose_client_is_idle() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    if on_path("script").is_empty() {
        eprintln!("SKIP: script is not installed");
        return;
    }
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    let (_, pane) = rig.idle_session("bsr", &dir);
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    // a client attached to the session, on a terminal of its own
    let attach = format!(
        "stty rows 24 cols 80 2>/dev/null; exec {} -f /dev/null -L {} attach-session -t bsr",
        tmux.display(),
        rig.socket
    );
    let mut client = Command::new("script")
        .args(["-q", "-c", &attach, "/dev/null"])
        .env("HOME", rig.home.path())
        .env("TERM", "xterm-256color")
        // the terminal's input stays open, and nothing ends it: closed, the client is hung up
        // on at once
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _input = client.stdin.take();
    let _client = ChildGuard(client);
    assert!(
        wait_until(|| {
            rig.tmux_ok(&["list-clients", "-F", "#{client_session}"])
                .lines()
                .any(|l| l == "bsr")
        }),
        "the client did not attach"
    );
    // someone on it a moment ago: left alone
    let (code, said, err) = rig.ensure(&[]);
    let line = line_of(&said, "bsr");
    assert_eq!((code, state_of(&line)), (3, "attended"), "{said:?} {err}");
    assert!(rig.invocations().is_empty(), "{line}");
    // still attached, but an hour since the last keys (the clock is turned): filled
    let (code, said, err) = rig.ensure(&["--now", &(now() + 3600).to_string()]);
    assert_eq!(
        (
            code,
            state_of(&line_of(&said, "bsr")),
            rig.invocations().len()
        ),
        (0, "started", 2),
        "{said:?} {err}"
    );
    rig.wait_claude(pane);
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_types_nothing_into_an_untrusted_directory_and_says_when_it_cannot_tell() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::start(&rig, "/bin/sh");
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    // the trust dialog was answered, and not with yes
    std::fs::write(rig.path_of(".claude.json"), r#"{"projects":{}}"#).unwrap();
    let (code, said, err) = rig.ensure(&[]);
    let line = line_of(&said, "bsr");
    assert_eq!((code, state_of(&line)), (3, "untrusted"), "{said:?} {err}");
    assert!(line.contains("trust"), "{line}");
    assert!(!rig.has_session("bsr"), "not even an empty session: {line}");
    assert!(rig.invocations().is_empty());
    // whether it was cannot be told: typed all the same, and said so
    std::fs::remove_file(rig.path_of(".claude.json")).unwrap();
    std::fs::create_dir(rig.path_of(".claude.json")).unwrap();
    let (code, said, err) = rig.ensure(&[]);
    let line = line_of(&said, "bsr");
    assert_eq!((code, state_of(&line)), (0, "started"), "{said:?} {err}");
    assert!(line.contains("trust-unknown"), "{line}");
    assert_eq!(rig.invocations().len(), 2, "{line}");
    assert_eq!(
        std::fs::read_dir(rig.path_of(".claude.json"))
            .unwrap()
            .count(),
        0,
        "something was written there"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn boot_ensure_starts_the_server_through_systemd_run_and_closes_the_temporary_session() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    std::fs::write(rig.path_of("systemctl.exit"), "0\n").unwrap();
    std::fs::remove_file(rig.marker()).unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    exec(&rig.db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify', 'aib:fleet:watch', 'x')",
    );
    // the boot wake types into this claude and looks whether it moved
    if !write_claude_at_a_prompt(&rig.real_claude) {
        eprintln!("SKIP: python3 is not installed");
        return;
    }
    let (board, posted) = (rig.path_of("llm4cc"), rig.path_of("posted"));
    std::fs::write(
        &board,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n",
            posted.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&board, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // no server will come by itself here: the wait for one is cut short
    let out = {
        let mut c = claudecat_command(rig.home.path());
        c.args(["fleet", "ensure", "--boot", "--tmux-wait-secs", "1"]);
        rig.env(&mut c);
        c.env("CLAUDECAT_LLM4CC", &board).output().unwrap()
    };
    let (code, err) = (out.status.code().unwrap_or(-1), text(&out.stderr));
    let said: Vec<String> = text(&out.stdout).lines().map(str::to_owned).collect();
    assert_eq!(code, 0, "{said:?} {err}");
    assert_eq!(state_of(&line_of(&said, "bsr")), "started", "{said:?}");
    let posted = std::fs::read_to_string(&posted).unwrap();
    assert!(
        posted.contains(&format!("[boot-recover] {} ", this_host())),
        "{posted}"
    );
    assert!(posted.contains("叫醒後有動：bsr\n"), "{posted}");
    // behind the gate of the seams no program of Windows is run, on a WSL machine too
    assert!(!posted.contains("Windows"), "{posted}");
    assert!(
        posted.contains("fleet\n") && posted.contains("watch"),
        "{posted}"
    );
    // the server (kept by a session of its own for now), then the row's session: each in a scope
    let home = rig.home.path().to_string_lossy().into_owned();
    let shown = dir.to_string_lossy().into_owned();
    let mut expected = vec![
        [
            "--user",
            "--scope",
            "tmux",
            "-L",
            rig.socket.as_str(),
            "new-session",
            "-d",
            "-s",
            "claudecat-boot",
            "-c",
            home.as_str(),
        ]
        .map(str::to_owned)
        .to_vec(),
        [
            "--user",
            "--scope",
            "tmux",
            "-L",
            rig.socket.as_str(),
            "new-session",
            "-d",
            "-s",
            "bsr",
            "-c",
            shown.as_str(),
        ]
        .map(str::to_owned)
        .to_vec(),
    ];
    // a host without systemd (a WSL distro that does not boot it) starts tmux directly
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        expected.clear();
    }
    assert_eq!(rig.scoped_runs(), expected, "{said:?}");
    // the temporary session is closed, the boot is done, and claude is up in the row's session
    assert!(
        !rig.has_session("claudecat-boot") && rig.has_session("bsr"),
        "the temporary session closed, and only it: {said:?}"
    );
    assert!(rig.marker().exists(), "the boot was not marked done");
    assert_eq!(rig.invocations().len(), 2, "{said:?}");
    let (_, pane) = rig.pane_ids("=bsr");
    rig.wait_claude(pane);
}

/// A server that is up and has no session yet, as at a boot before the restore (tmux says `no
/// current target` to `list-panes`): nothing runs in it, which is every row missing, and no error.
#[cfg(target_os = "linux")]
#[test]
fn a_tmux_server_with_no_session_is_no_panes_and_the_rows_are_started() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    rig.tmux_ok(&["start-server", ";", "set-option", "-g", "exit-empty", "off"]);
    let listed = rig.tmux(&["list-panes", "-a"]);
    assert!(
        !listed.status.success() || listed.stdout.is_empty(),
        "the server has a pane already"
    );
    // and it says its pid, so it is not taken for a lost socket
    rig.tmux_ok(&["display-message", "-p", "#{pid}"]);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (code, state_of(&line_of(&said, "bsr"))),
        (0, "started"),
        "{said:?} {err}"
    );
    assert!(said.iter().any(|l| l == "  bsr ok"), "{said:?}");
    // the list of claude panes is in the state directory
    assert_eq!(
        rig.file_mode("state/claudecat/fleet-claude-panes.json"),
        0o600
    );
}

/// A session made for a row that names its window has that window alone, and shows it (#49).
#[cfg(target_os = "linux")]
#[test]
fn a_session_made_for_a_named_window_has_no_empty_one_beside_it() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    rig.tmux_ok(&["start-server", ";", "set-option", "-g", "exit-empty", "off"]);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_sessions_v2 SET window = 'claude'",
    );
    for state in ["started", "ok"] {
        let (code, said, err) = rig.ensure(&[]);
        assert_eq!(
            (code, state_of(&line_of(&said, "bsr/claude"))),
            (0, state),
            "{said:?} {err}"
        );
        let windows = rig.tmux_ok(&[
            "list-windows",
            "-t",
            "=bsr",
            "-F",
            "#{window_name} #{window_active}",
        ]);
        assert_eq!(windows.trim(), "claude 1", "{said:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_ensure_that_is_not_boot_does_nothing_until_the_boot_is_done() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    std::fs::remove_file(rig.marker()).unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 0, "{said:?} {err}");
    assert!(
        said.iter()
            .any(|l| l.contains("fleet ensure --boot` has not finished")),
        "{said:?}"
    );
    assert!(
        !rig.tmux(&["list-sessions"]).status.success(),
        "a tmux server was started"
    );
    assert!(rig.invocations().is_empty());
    for name in ["data/fleet-ensure-state.json", "data/fleet-ensure.log"] {
        assert!(
            std::fs::metadata(rig.path_of(name)).is_err(),
            "{name} was written"
        );
    }
    assert_eq!(rig.pushes(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn proc_fs_finds_a_child_called_claude_under_a_real_process() {
    if on_path("setsid").is_empty() {
        eprintln!("SKIP: setsid is not installed");
        return;
    }
    // by its path: the PATH given below is the child's, and holds `claude` and nothing else
    let setsid = on_path("setsid");
    let t = tempfile::tempdir().unwrap();
    let claude = t.path().join("claude");
    write_claude_that_sleeps(&claude);
    let work = t.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    // a shell of this test, in a process group of its own, with claude under it
    let mut sh = Command::new(&setsid)
        .args(["/bin/sh", "-c", "claude 100000"])
        .current_dir(&work)
        .env("PATH", t.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let shell = sh.id();
    let group = Group(shell);
    assert!(
        wait_until(|| whole_claude_below(&procs(), shell).is_some()),
        "no claude below {shell}"
    );
    let s = procs();
    let work = work.canonicalize().unwrap().to_string_lossy().into_owned();
    assert_eq!(s.comm(shell), Some("sh"));
    // the shell, the claude, and the `sleep` the claude of the tests runs below itself
    let below = s.below(shell);
    assert_eq!(below.len(), 3, "{below:?}");
    let (found, sleep) = (below[1], below[2]);
    assert_eq!(
        (s.comm(found), s.ppids.get(&found)),
        (Some("claude"), Some(&shell))
    );
    assert_eq!(s.ppids.get(&sleep), Some(&found));
    assert_eq!(s.procs[&found].cwd.as_deref(), Some(work.as_str()));
    assert!(
        s.claudes().contains(&(found, work)),
        "not among this user's claudes"
    );
    // gone for good, the `sleep` with it: all three were of the group
    drop(group);
    let _ = sh.wait();
    assert!(
        wait_until(|| below.iter().all(|p| !procs().procs.contains_key(p))),
        "{below:?} was left running"
    );
}

// ---- what the review of batch 2 found, at the binary ----

#[cfg(target_os = "linux")]
#[test]
fn a_non_boot_ensure_with_no_server_at_all_creates_the_session_through_the_scope_runner() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(
        (code, state_of(&line_of(&said, "bsr"))),
        (0, "started"),
        "{said:?} {err}"
    );
    assert!(rig.has_session("bsr"), "{said:?}");
    // where systemd is booted the first server went through systemd-run, in a scope
    if std::path::Path::new("/run/systemd/system").is_dir() {
        let (home, dir) = (
            rig.home.path().to_string_lossy().into_owned(),
            dir.to_string_lossy().into_owned(),
        );
        assert_eq!(
            rig.scoped_runs(),
            vec![[
                "--user",
                "--scope",
                "tmux",
                "-L",
                rig.socket.as_str(),
                "new-session",
                "-d",
                "-s",
                "bsr",
                "-c",
                dir.as_str()
            ]
            .map(str::to_owned)
            .to_vec()],
            "{said:?} {home}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_takes_no_runtime_directory_but_the_users_own_under_the_root() {
    use std::os::unix::fs::PermissionsExt;
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    // the root itself: refused before anything is read
    let mut c = claudecat_command(rig.home.path());
    c.args(["fleet", "ensure"]);
    rig.env(&mut c);
    c.env("XDG_RUNTIME_DIR", rig.path_of("run"));
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(
        said.contains("XDG_RUNTIME_DIR") && said.contains("nothing is done")
            || said.contains("Nothing is done"),
        "{said}"
    );
    assert!(
        rig.db.stub.requests.lock().unwrap().is_empty() && rig.tmux_calls().is_empty(),
        "something was read or asked: {said}"
    );
    // 0755 instead of 0700: refused, and not closed by ensure
    let mut c = claudecat_command(rig.home.path());
    c.args(["fleet", "ensure"]);
    rig.env(&mut c);
    std::fs::set_permissions(rig.runtime(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("not 0700"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(
        std::fs::metadata(rig.runtime())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert!(rig.tmux_calls().is_empty(), "tmux was asked something");
}

#[test]
fn a_socket_by_any_other_name_is_refused_and_the_seams_say_so() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    // the machine's own socket is no test's
    let mut c = claudecat_command(rig.home.path());
    c.args(["fleet", "ensure"]);
    rig.env(&mut c);
    c.env("CLAUDECAT_TMUX_SOCKET_NAME", "default");
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    let err = text(&out.stderr);
    assert!(
        err.contains("CLAUDECAT_TMUX_SOCKET_NAME") && err.contains("claudecat-test-"),
        "{err}"
    );
    assert!(
        rig.db.stub.requests.lock().unwrap().is_empty() && rig.tmux_calls().is_empty(),
        "something was read or asked: {err}"
    );
    // seams in use are said, once, on stderr
    let out = rig.binary(&["fleet", "ensure", "--now", "1"]);
    let err = text(&out.stderr);
    assert_eq!(
        err.lines()
            .filter(|l| l.contains("seams of the tests are in use"))
            .count(),
        1,
        "{err}"
    );
    assert!(err.contains("--now"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn seams_are_ignored_without_their_gate() {
    // Without systemd the binary does not use XDG_RUNTIME_DIR: on WSL it takes the machine's own
    // runtime directory and ensure lock, which no test may touch.
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        eprintln!("SKIP: systemd is not booted on this machine");
        return;
    }
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    // no gate: the runtime root is no seam either, so the temporary runtime directory is refused
    // as any other would be, and no tmux is asked anything
    let mut c = claudecat_command(rig.home.path());
    c.args(["fleet", "ensure", "--now", "1"]);
    rig.env(&mut c);
    c.env_remove("CLAUDECAT_TEST_SEAMS");
    let out = c.output().unwrap();
    let (said, err) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(1), "{said} {err}");
    assert!(said.contains("XDG_RUNTIME_DIR"), "{said}");
    assert!(!err.contains("seams of the tests"), "{err}");
    assert!(rig.tmux_calls().is_empty(), "tmux was asked something");
}

#[cfg(target_os = "linux")]
#[test]
fn where_systemd_is_booted_but_its_user_manager_does_not_answer_nothing_is_started() {
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        eprintln!("SKIP: systemd is not booted on this machine");
        return;
    }
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    std::fs::write(rig.path_of("systemctl.exit"), "1\n").unwrap();
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 1, "{said:?} {err}");
    assert!(
        said.iter()
            .any(|l| l.contains("systemd-run --user") && l.contains("nothing is done")),
        "{said:?}"
    );
    // never without a scope: no tmux was asked anything, and no server is there
    assert!(rig.scoped_runs().is_empty(), "{said:?}");
    assert!(rig.tmux_calls().is_empty(), "{said:?}");
    assert!(
        !rig.tmux(&["list-sessions"]).status.success(),
        "a server was started"
    );
}

#[test]
fn a_dry_run_refuses_hold_release_and_retry_as_a_usage_error() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    for flag in ["--hold", "--release", "--retry"] {
        let out = rig.binary(&["fleet", "ensure", "--dry-run", flag, "bsr"]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{flag}: {}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        assert!(
            text(&out.stderr).contains("cannot be used with"),
            "{flag}: {}",
            text(&out.stderr)
        );
    }
    // a usage error comes before anything is read or asked
    assert!(rig.db.stub.requests.lock().unwrap().is_empty());
    assert!(rig.tmux_calls().is_empty());
}

/// The other side of the tests above, which run on Linux only: a Mac does no boot recovery, as
/// macOS restores its sessions itself (#5983). So there `fleet ensure` says so and does nothing
/// at all, asked plainly, `--dry-run` or `--boot`: no row is read, nothing is pushed, tmux and
/// systemd-run are asked nothing, claude is not started, nothing is made or written. The exit is 0.
#[cfg(target_os = "macos")]
#[test]
fn on_a_mac_ensure_says_the_system_restores_the_sessions_and_does_nothing() {
    // tmux is never reached: were it asked anything, the shim of the rig would say so
    let tmux = real_tmux().unwrap_or_else(|| std::path::PathBuf::from("/nonexistent/tmux"));
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    let dir = rig.path_of("w");
    std::fs::create_dir_all(&dir).unwrap();
    rig.row("bsr", &dir.to_string_lossy(), "claude");
    let said = ["fleet ensure: a Mac is restored by the system itself; nothing is done."]
        .map(str::to_owned)
        .to_vec();
    for args in [
        &[][..],
        &["--dry-run"][..],
        &["--boot"][..],
        &["--dry-run", "--boot"][..],
    ] {
        let (code, lines, err) = rig.ensure(args);
        assert_eq!((code, lines.clone()), (0, said.clone()), "{args:?}: {err}");
        // the seams of the rig are announced, and nothing else is said
        assert!(
            err.lines()
                .all(|l| l.contains("seams of the tests are in use")),
            "{args:?}: {err}"
        );
    }
    // nothing was read or pushed, nothing asked, nothing started
    assert!(
        rig.db.stub.requests.lock().unwrap().is_empty(),
        "the store was read or pushed to"
    );
    assert!(
        rig.tmux_calls().is_empty() && rig.scoped_runs().is_empty(),
        "tmux or systemd-run was asked something"
    );
    assert!(rig.invocations().is_empty(), "claude was started");
    // nothing made or written: no copy, state, log or lock, and the boot marker as it was
    assert_eq!(std::fs::read_dir(rig.path_of("data")).unwrap().count(), 0);
    assert!(!rig.runtime().join("claudecat/fleet-ensure.lock").exists());
    assert_eq!(std::fs::read_to_string(rig.marker()).unwrap(), "done\n");
}

// ---- `fleet patrol`, end to end with an ssh of the tests ------------------------------------------
//
// The binary runs with a PATH whose first directory holds: `ssh`, a fake that says its argv and
// answers as the test told it for the host it is sent to -- the real one is never run, and the
// binary is told its path; `systemctl` and `systemd-run`, which say systemd is not booted and
// refuse; and a `tmux` that refuses everything, so that no run of these tests can start a
// server, on any socket. HOME (secrets, units, data), the runtime directory and the store are
// the test's own.

const FAKE_SSH: &str = r#"#!/bin/sh
# ssh of the tests: says its argv; for the destination it is sent to, it lingers in a process of
# its own while `group/<dest>` is there (which then gets both pids), sleeps as long as
# `sleep/<dest>` says, and exits with what `exit/<dest>` says. Asked for the readiness check, it
# answers as the remote home `home/<dest>` would: the command's own body runs there. While
# `meet/<dest>` is there (holding the other destinations), it leaves its mark in `mark/<dest>`
# and waits -- bounded, generously -- until every other's mark is there, then leaves
# `met/<dest>`: one after another they can never meet.
{ for a; do printf '%s\n' "$a"; done; printf -- '---\n'; } > "$CLAUDECAT_FAKE_SSH_DIR/.call.$$"
cat "$CLAUDECAT_FAKE_SSH_DIR/.call.$$" >> "$CLAUDECAT_FAKE_SSH_LOG"
rm -f "$CLAUDECAT_FAKE_SSH_DIR/.call.$$"
# as OpenSSH would: a first word that is no option is the destination, and the call is wrong
[ "${1:-}" = "-o" ] || { echo "ssh of the tests: the first argument is '${1:-}', not -o" >&2; exit 99; }
dest= prev= last=
for a; do [ "$prev" = "--" ] && dest=$a; prev=$a; last=$a; done
d="$CLAUDECAT_FAKE_SSH_DIR"
if [ -e "$d/meet/$dest" ]; then
  mkdir -p "$d/mark" "$d/met"
  : > "$d/mark/$dest"
  n=0; ok=0
  while [ $n -lt 20 ]; do
    ok=1
    for peer in $(cat "$d/meet/$dest"); do [ -e "$d/mark/$peer" ] || ok=0; done
    [ $ok = 1 ] && break
    n=$((n+1)); sleep 1
  done
  [ $ok = 1 ] || exit 7
  : > "$d/met/$dest"
fi
if [ -e "$d/group/$dest" ]; then sleep 40 & echo "$$ $!" > "$d/group/$dest"; fi
if [ -e "$d/sleep/$dest" ]; then sleep "$(cat "$d/sleep/$dest")"; fi
code=0
[ -e "$d/exit/$dest" ] && code=$(cat "$d/exit/$dest")
[ "$code" = 0 ] || exit "$code"
case $last in
"sh -c '"*)
  # what the far side prints is noise: the status is all the patrol may read
  echo "$CLAUDECAT_FAKE_SSH_NOISE"
  echo "$CLAUDECAT_FAKE_SSH_NOISE" >&2
  HOME="$d/home/$dest" exec sh -c "$last"
  ;;
esac
exit "$code"
"#;

/// What the patrol runs on every other host, as the design writes it.
const ENSURE_THERE: &str = "sh -c \"exec \\\"$HOME/.cargo/bin/claudecat\\\" fleet ensure\"";
/// What the patrol asks a host it did not reach this round to do at the round's end.
const PUSH_THERE: &str = "sh -c \"exec \\\"$HOME/.cargo/bin/claudecat\\\" fleet push\"";
/// Everything the ssh program is given before `--`: its own name is not among it (OpenSSH would
/// read that as the destination).
const SSH_OPTIONS: [&str; 12] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ForwardAgent=no",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=4",
];

struct PatrolRig {
    home: tempfile::TempDir,
    path: std::ffi::OsString,
    db: Sqlited,
    ssh: std::path::PathBuf,
}

impl PatrolRig {
    fn new() -> PatrolRig {
        PatrolRig::on(claudecat::fleet_patrol::CREATE_PATROL_SQL)
    }

    /// The rig on a database whose role table is the one `table` makes.
    fn on(table: &str) -> PatrolRig {
        PatrolRig::on_store(table, sqlited())
    }

    /// The rig on a database whose role table is the one `table` makes, served by `db`.
    fn on_store(table: &str, db: Sqlited) -> PatrolRig {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let home = tempfile::tempdir().unwrap();
        for dir in [
            "bin",
            "data",
            "gate",
            "run",
            "work",
            ".config/claudecat",
            ".config/systemd/user",
        ] {
            std::fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        std::fs::set_permissions(
            home.path().join(".config/claudecat"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        // what the patrol needs on a machine of its own: the unit's file, and the key
        std::fs::write(
            home.path().join(".secrets"),
            "AI_BOARD_KEY=S3CR3T-integration-value\n",
        )
        .unwrap();
        std::fs::write(
            home.path()
                .join(".config/systemd/user")
                .join(claudecat::fleet_patrol::NOTIFY_UNIT),
            "[Service]\n",
        )
        .unwrap();
        // the runtime directory as systemd's tmpfiles makes it, and the boot done
        let runtime = home.path().join("run").join(my_uid());
        for dir in ["", "claudecat"] {
            let _ = std::fs::DirBuilder::new()
                .mode(0o700)
                .create(runtime.join(dir));
        }
        std::fs::write(runtime.join("claudecat/boot-done"), "done\n").unwrap();
        let bin = home.path().join("bin");
        write_program(&bin.join("ssh"), FAKE_SSH);
        write_program(&bin.join("systemctl"), "#!/bin/sh\nexit 1\n");
        write_program(
            &bin.join("systemd-run"),
            "#!/bin/sh\necho 'systemd-run of the tests: refused' >&2\nexit 1\n",
        );
        write_program(
            &bin.join("tmux"),
            "#!/bin/sh\necho 'tmux of the tests: the patrol tests start no server' >&2\nexit 97\n",
        );
        assert!(
            std::fs::metadata(bin.join("ssh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111
                != 0,
            "the ssh of the tests is not there to be run"
        );
        let ssh = home.path().join("ssh");
        for dir in ["exit", "sleep", "group", "meet"] {
            std::fs::create_dir_all(ssh.join(dir)).unwrap();
        }
        let mut path = std::ffi::OsString::from(&bin);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()));
        for sql in [
            claudecat::fleet_sessions::CREATE_SESSIONS_SQL,
            claudecat::fleet_sessions::CREATE_HOSTS_SQL,
            claudecat::fleet_store::CREATE_SQL,
            table,
        ] {
            exec(&db, sql);
        }
        PatrolRig {
            home,
            path,
            db,
            ssh,
        }
    }

    fn path_of(&self, rest: &str) -> std::path::PathBuf {
        self.home.path().join(rest)
    }

    /// The binary on `url`, with everything of this rig and no tmux socket of any test.
    /// One host may take 20 s: generous, so a host that merely starts slowly (a new program
    /// scanned at its first start, as macOS does) is not past its bound, and an ordinary test
    /// fails for what it tests, not for a slow start. A test of the bound itself sets its own
    /// small one.
    fn command(&self, url: &str, args: &[&str]) -> Command {
        let mut c = claudecat_command(self.home.path());
        c.args(args)
            .env("HOME", self.home.path())
            .env("PATH", &self.path)
            .env(
                "XDG_RUNTIME_DIR",
                self.path_of(&format!("run/{}", my_uid())),
            )
            .env("CLAUDECAT_TEST_SEAMS", "1")
            .env("CLAUDECAT_RUNTIME_ROOT", self.path_of("run"))
            .env("CLAUDECAT_SSH_PROGRAM", self.path_of("bin/ssh"))
            .env("CLAUDECAT_PATROL_HOST_TIMEOUT_MS", "20000")
            .env("CLAUDECAT_PATROL_PUSH_TIMEOUT_MS", "20000")
            .env(
                "CLAUDECAT_SYSTEMD_UNIT_DIR",
                self.path_of(".config/systemd/user"),
            )
            .env("CLAUDECAT_SECRETS_PATH", self.path_of(".secrets"))
            .env("CLAUDECAT_DATA_DIR", self.path_of("data"))
            .env("CLAUDECAT_GATE_DIR", self.path_of("gate"))
            .env("CLAUDECAT_FLEET_URL", url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_FAKE_SSH_LOG", self.ssh.join("calls"))
            .env("CLAUDECAT_FAKE_SSH_DIR", &self.ssh)
            // printed by the ssh of the tests when it is asked for the readiness check: it must
            // never be in what the patrol says
            .env("CLAUDECAT_FAKE_SSH_NOISE", "S3CR3T-noise-of-the-far-side")
            .env_remove("CLAUDECAT_PROC_ROOT")
            .env_remove("CLAUDECAT_TMUX_SOCKET_NAME");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(&self.db.stub.url, args).output().unwrap()
    }

    /// `fleet patrol assign` of both roles, the check left out.
    fn assign(&self, primary: &str, backup: &str) -> Output {
        self.run(&[
            "fleet",
            "patrol",
            "assign",
            "--primary",
            primary,
            "--backup",
            backup,
            "--skip-check",
        ])
    }

    /// Each call of the ssh of the tests, as its argv.
    fn ssh_calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.ssh.join("calls"))
            .unwrap_or_default()
            .split("---\n")
            .filter(|call| !call.trim().is_empty())
            .map(|call| call.lines().map(str::to_owned).collect())
            .collect()
    }

    /// Every call of the ssh of the tests that ran `command` there, as its argv.
    fn calls_with(&self, command: &str) -> Vec<Vec<String>> {
        self.ssh_calls()
            .into_iter()
            .filter(|c| c.last().map(String::as_str) == Some(command))
            .collect()
    }

    /// The calls that ran `fleet ensure` there.
    fn ensure_calls(&self) -> Vec<Vec<String>> {
        self.calls_with(ENSURE_THERE)
    }

    /// The calls that asked the host to `fleet push` at a round's end.
    fn push_calls(&self) -> Vec<Vec<String>> {
        self.calls_with(PUSH_THERE)
    }

    fn host(&self, host: &str, ssh: &str) {
        exec(
            &self.db,
            &format!(
                "INSERT INTO claudecat_fleet_hosts (host, ssh, updated_at) VALUES ({}, {}, '2026-11-29T00:00:00Z')",
                sql_text(host),
                sql_text(ssh)
            ),
        );
    }

    fn session(&self, host: &str, session: &str, enabled: i64) {
        exec(
            &self.db,
            &format!(
                "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES ({}, {}, {}, 'Bsr', 'continue', 'claude', '[]', {enabled}, '2026-11-29T00:00:00Z')",
                sql_text(host),
                sql_text(session),
                sql_text(&format!("/tmp/{session}"))
            ),
        );
        // a host with a session row here is one that reports, as its own `fleet push` would
        // leave it: give it a fresh snapshot, unless a test gave it one of its own (an older
        // one, a macOS one), which is the latest word on the host
        let snap = assemble(
            host,
            "linux",
            now() - 10,
            Ok(status(5000, 0.5, 0)),
            Some(vec![]),
        );
        exec(
            &self.db,
            &format!(
                "INSERT OR IGNORE INTO claudecat_fleet (host, updated_at, payload) VALUES ({}, {}, {})",
                sql_text(host),
                sql_text(&snap.collected_at),
                sql_text(&serde_json::to_string(&snap).unwrap())
            ),
        );
    }

    /// The latest snapshot of `host` saying its os is `os`, replacing any snapshot `session`
    /// gave it.
    fn pushed(&self, host: &str, os: &str) {
        let st = if os == "linux" {
            Ok(status(5000, 0.5, 0))
        } else {
            Err("no /proc".to_owned())
        };
        let snap = assemble(host, os, now() - 10, st, Some(vec![]));
        exec(
            &self.db,
            &format!(
                "INSERT OR REPLACE INTO claudecat_fleet (host, updated_at, payload) VALUES ({}, {}, {})",
                sql_text(host),
                sql_text(&snap.collected_at),
                sql_text(&serde_json::to_string(&snap).unwrap())
            ),
        );
    }

    /// (host, heartbeat_at, effective_at) of a role.
    fn role(&self, role: &str) -> Option<(String, String, String)> {
        self.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT host, heartbeat_at, effective_at FROM claudecat_fleet_patrol WHERE role = ?1",
                [role],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
    }

    /// How old a time of a role is, by the clock of the store.
    fn age(&self, role: &str, column: &str) -> i64 {
        self.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                &format!("SELECT CAST(strftime('%s','now') - strftime('%s', {column}) AS INTEGER) FROM claudecat_fleet_patrol WHERE role = ?1"),
                [role],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// A time of a role, in seconds of the epoch.
    fn epoch(&self, role: &str, column: &str) -> i64 {
        self.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                &format!("SELECT CAST(strftime('%s', {column}) AS INTEGER) FROM claudecat_fleet_patrol WHERE role = ?1"),
                [role],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// The clock of the store, in seconds of the epoch.
    fn store_now(&self) -> i64 {
        self.db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT CAST(strftime('%s','now') AS INTEGER)", [], |r| {
                r.get(0)
            })
            .unwrap()
    }

    /// The result file of the last round that ran.
    fn result(&self) -> Value {
        serde_json::from_slice(
            &std::fs::read(
                self.path_of("data")
                    .join(claudecat::fleet_patrol::RESULT_FILE),
            )
            .expect("no result file was written"),
        )
        .unwrap()
    }

    fn result_file(&self) -> std::path::PathBuf {
        self.path_of("data")
            .join(claudecat::fleet_patrol::RESULT_FILE)
    }

    /// The home of a remote machine as the ssh of the tests answers for it: the whole of it,
    /// each time (what an earlier call put there is gone), with the notification unit's file and
    /// the key as told.
    fn remote(&self, dest: &str, unit: bool, key: bool) {
        let home = self.ssh.join("home").join(dest);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".config/systemd/user")).unwrap();
        if unit {
            std::fs::write(
                home.join(".config/systemd/user")
                    .join(claudecat::fleet_patrol::NOTIFY_UNIT),
                "[Service]\n",
            )
            .unwrap();
        }
        if key {
            std::fs::write(
                home.join(".secrets"),
                "export AI_BOARD_KEY=S3CR3T-remote-value\n",
            )
            .unwrap();
        }
    }

    /// A time column of a role, as the store wrote it.
    fn stamp(&self, role: &str, column: &str) -> String {
        self.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                &format!("SELECT {column} FROM claudecat_fleet_patrol WHERE role = ?1"),
                [role],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// The binary with `env` on top of its own, its data dir at `data`, started under `umask`
    /// where one is given: whatever is made is then the program's own doing, not the umask's.
    fn command_in(
        &self,
        data: &std::path::Path,
        umask: Option<libc::mode_t>,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Command {
        use std::os::unix::process::CommandExt;
        let mut c = self.command(&self.db.stub.url, args);
        c.env("CLAUDECAT_DATA_DIR", data);
        for (k, v) in env {
            c.env(k, v);
        }
        if let Some(umask) = umask {
            // SAFETY: between fork and exec it calls `umask` alone, which is async-signal-safe.
            unsafe {
                c.pre_exec(move || {
                    libc::umask(umask);
                    Ok(())
                });
            }
        }
        c
    }

    /// A command of the binary started and not waited for, in a process group of its own, with
    /// `ms` as the most one host may take; its output is kept for when it ended.
    fn spawn(&self, args: &[&str], ms: u32) -> KillChild {
        use std::os::unix::process::CommandExt;
        KillChild(Some(
            self.command(&self.db.stub.url, args)
                .env("CLAUDECAT_PATROL_HOST_TIMEOUT_MS", ms.to_string())
                .process_group(0)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn out_lines(o: &Output) -> Vec<String> {
    text(&o.stdout).lines().map(squeeze).collect()
}

fn said_of(v: &Value, host: &str) -> Option<(Value, String)> {
    v["hosts"]
        .as_array()?
        .iter()
        .find(|h| h["host"] == host)
        .map(|h| {
            (
                h["result"].clone(),
                h["reason"].as_str().unwrap_or_default().to_owned(),
            )
        })
}

/// What the patrol is told of this machine when it runs `fleet ensure` here under a rig whose
/// tmux refuses everything, and the patrol's exit for it. Where ensure acts the tmux of the rig
/// makes it end with 1: an error. A Mac does nothing by design, macOS restoring its sessions
/// itself (#5983): there ensure answers 0, which is `ok`.
#[cfg(not(target_os = "macos"))]
const ENSURE_HERE: (&str, &str, i32) = ("error", "exit 1", 1);
#[cfg(target_os = "macos")]
const ENSURE_HERE: (&str, &str, i32) = ("ok", "exit 0", 0);

#[test]
fn patrol_assign_writes_both_roles_and_show_and_the_fleet_table_list_them() {
    let rig = PatrolRig::new();
    rig.pushed("nuc", "linux");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    let o = rig.assign("nuc", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(
        (
            rig.role("primary").map(|r| r.0),
            rig.role("backup").map(|r| r.0)
        ),
        (Some("nuc".to_owned()), Some("gpu".to_owned()))
    );
    assert_eq!(
        rig.role("primary").unwrap().1,
        rig.role("primary").unwrap().2
    );
    assert!(
        rig.age("primary", "heartbeat_at") <= 5,
        "a new assignment starts now"
    );
    // show: a table, and JSON
    let o = rig.run(&["fleet", "patrol", "show"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let lines = out_lines(&o);
    assert_eq!(
        lines[0],
        "ROLE HOST HEARTBEAT EFFECTIVE STATE ASSIGNED_BY ASSIGNED_AT"
    );
    let me = this_host();
    // by role: the backup is listed first
    assert!(lines[1].starts_with("backup gpu "), "{}", lines[1]);
    assert!(
        lines[2].starts_with("primary nuc ") && lines[2].contains(" ok ") && lines[2].contains(&me),
        "{}",
        lines[2]
    );
    let o = rig.run(&["fleet", "patrol", "show", "--json"]);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        (
            v[1]["role"].clone(),
            v[1]["host"].clone(),
            v[1]["state"].clone()
        ),
        (json!("primary"), json!("nuc"), json!("ok"))
    );
    assert_eq!(
        (v[0]["role"].clone(), v[0]["assigned_by"].clone()),
        (json!("backup"), json!(me))
    );
    // the fleet table: a line per role above it, and a warning past 30 minutes
    let o = rig.run(&["fleet"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(
        out.lines().any(|l| l.contains("patrol primary nuc:")),
        "{out}"
    );
    assert!(
        out.lines().any(|l| l.contains("patrol backup gpu:")),
        "{out}"
    );
    assert!(!out.contains("WARNING"), "{out}");
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','-47 minutes') WHERE role = 'backup'");
    let o = rig.run(&["fleet"]);
    let out = text(&o.stdout);
    let line = out
        .lines()
        .find(|l| l.starts_with("patrol backup gpu:"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        line.contains("heartbeat 47m ago (WARNING: over 30 min)")
            && line.matches("WARNING").count() == 1,
        "{line}"
    );
    assert!(out_lines(&rig.run(&["fleet", "patrol", "show"]))[1].contains("WARNING: over 30 min"));
    // no role assigned: no patrol line above the table (the supervisor line stands there)
    exec(&rig.db, "DELETE FROM claudecat_fleet_patrol");
    assert!(text(&rig.run(&["fleet"]).stdout)
        .lines()
        .nth(1)
        .unwrap()
        .starts_with("HOST"));
}

#[test]
fn patrol_assign_refuses_what_the_design_rules_out_and_writes_nothing() {
    let rig = PatrolRig::new();
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.host("mac", "u@mac");
    rig.pushed("mac", "macos");
    rig.pushed("nuc", "linux");
    let roles = |rig: &PatrolRig| -> i64 {
        rig.db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM claudecat_fleet_patrol", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    let refused = |rig: &PatrolRig, args: &[&str], said: &str| {
        let o = rig.run(args);
        assert_eq!(code(&o), 1, "{args:?}: {}", text(&o.stderr));
        let err = text(&o.stderr);
        assert!(err.contains(said), "{args:?}: {err}");
        assert_eq!(roles(rig), 0, "{args:?}: a refused assign writes nothing");
    };
    refused(
        &rig,
        &[
            "fleet",
            "patrol",
            "assign",
            "--primary",
            "nuc",
            "--backup",
            "nuc",
            "--skip-check",
        ],
        "two different machines",
    );
    refused(
        &rig,
        &[
            "fleet",
            "patrol",
            "assign",
            "--primary",
            "nowhere",
            "--backup",
            "gpu",
            "--skip-check",
        ],
        "claudecat_fleet_hosts",
    );
    refused(
        &rig,
        &[
            "fleet",
            "patrol",
            "assign",
            "--primary",
            "nuc",
            "--backup",
            "mac",
            "--skip-check",
        ],
        "macOS",
    );
    // a host no machine has pushed under is allowed, and said
    let o = rig.assign("nuc", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("no machine has pushed under host `gpu`"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(roles(&rig), 2);
    // the check: both hosts are asked over ssh; one that cannot be reached refuses the assign
    let rig = PatrolRig::new();
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.remote("u@nuc", true, true);
    rig.remote("u@gpu", true, true);
    std::fs::write(rig.ssh.join("exit/u@gpu"), "255\n").unwrap();
    refused(
        &rig,
        &[
            "fleet",
            "patrol",
            "assign",
            "--primary",
            "nuc",
            "--backup",
            "gpu",
        ],
        "gpu: unreachable",
    );
    assert_eq!(rig.ssh_calls().len(), 2, "both hosts were asked");
    assert!(rig.ssh_calls().iter().all(|c| c.last().unwrap()
        == claudecat::fleet_patrol::READY_COMMAND
        && c.contains(&"--".to_owned())));
    std::fs::remove_file(rig.ssh.join("exit/u@gpu")).unwrap();
    let o = rig.run(&[
        "fleet",
        "patrol",
        "assign",
        "--primary",
        "nuc",
        "--backup",
        "gpu",
    ]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(roles(&rig), 2);
}

#[test]
fn the_primary_patrols_over_ssh_and_only_a_reached_round_is_effective() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    rig.session("nuc", "off", 0);
    rig.session("quiet", "never", 0);
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // a round that reaches nuc: its row is the only one with an enabled session
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let calls = rig.ensure_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let mut expected = SSH_OPTIONS.map(String::from).to_vec();
    expected.extend(["--".to_owned(), "u@nuc".to_owned(), ENSURE_THERE.to_owned()]);
    assert_eq!(calls[0], expected);
    // at the round's end gpu, which this round did not reach, was asked to push
    assert_eq!(dests_of(&rig.push_calls()), ["u@gpu"]);
    assert!(
        out_lines(&o).iter().any(|l| l.starts_with("nuc: ok")),
        "{}",
        text(&o.stdout)
    );
    assert!(rig.age("primary", "heartbeat_at") <= 5 && rig.age("primary", "effective_at") <= 5);
    // the result file: this machine only may read it; one host, first round
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(rig.result_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let v = rig.result();
    assert_eq!(
        (
            v["host"].clone(),
            v["role"].clone(),
            v.get("reason").is_none()
        ),
        (json!(me), json!("primary"), true)
    );
    assert_eq!(
        said_of(&v, "nuc"),
        Some((json!("ok"), "ensure answered exit 0".to_owned()))
    );
    // nuc goes away: the patrol is alive but reaches nothing, so nothing is effective; and it
    // is no error for two rounds
    std::fs::write(rig.ssh.join("exit/u@nuc"), "255\n").unwrap();
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z', effective_at = '2000-01-01T00:00:00Z'");
    for round in [1, 2] {
        let o = rig.run(&["fleet", "patrol"]);
        assert_eq!(code(&o), 0, "round {round}: {}", text(&o.stderr));
        let said = said_of(&rig.result(), "nuc").unwrap();
        assert_eq!(
            (said.0.clone(), said.1.as_str()),
            (json!("unreachable"), "ssh could not reach it (exit 255)")
        );
        assert_eq!(
            rig.result()["hosts"][0]["consecutive"],
            round,
            "round {round}"
        );
    }
    assert!(
        rig.age("primary", "heartbeat_at") <= 5,
        "the heartbeat went on"
    );
    assert!(
        rig.age("primary", "effective_at") > 800_000_000,
        "nothing was reached"
    );
    // the third round in a row is an error
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1);
    assert_eq!(rig.result()["hosts"][0]["consecutive"], 3);
}

#[test]
fn the_patrol_says_when_an_always_on_host_will_sleep_and_maybe_has() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.host("red", "u@red");
    rig.session("nuc", "bsrnuc", 1);
    rig.session("red", "bsrred", 1);
    // nuc is expected to stay up; both hosts' last readings say idle 15 minutes sleeps them
    exec(&rig.db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')",
    );
    exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    for host in ["nuc", "red"] {
        exec(
            &rig.db,
            &format!(
                "INSERT INTO claudecat_fleet_sleep VALUES ({host}, 900, 0, '2026-12-10T01:02:03Z', 0)",
                host = sql_text(host)
            ),
        );
    }
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // both reached: only the always-on one is told it will sleep; neither is an error
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let v = rig.result();
    let nuc = said_of(&v, "nuc").unwrap();
    assert_eq!(nuc.0, json!("ok"));
    assert!(nuc.1.contains("這台閒置 15 分鐘會睡（sleep）"), "{}", nuc.1);
    let red = said_of(&v, "red").unwrap();
    assert_eq!(
        red.1, "ensure answered exit 0",
        "off the list: no sleep warning"
    );
    assert!(
        out_lines(&o)
            .iter()
            .any(|l| l.contains("這台閒置 15 分鐘會睡")),
        "{}",
        text(&o.stdout)
    );
    // both go away: unreachable beside 可能睡著了 with the reading's date, counts and exit
    // codes as without the readings (first unreachable round: still 0)
    std::fs::write(rig.ssh.join("exit/u@nuc"), "255\n").unwrap();
    std::fs::write(rig.ssh.join("exit/u@red"), "255\n").unwrap();
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let v = rig.result();
    let nuc = said_of(&v, "nuc").unwrap();
    let nuc_row = v["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["host"] == "nuc")
        .unwrap();
    assert_eq!(nuc_row["consecutive"], json!(1));
    assert!(nuc.1.contains("這台閒置 15 分鐘會睡（sleep）"), "{}", nuc.1);
    assert!(
        nuc.1.contains("可能睡著了（上次讀數日期 2026-12-10）"),
        "{}",
        nuc.1
    );
    let red = said_of(&v, "red").unwrap();
    assert!(
        red.1.contains("可能睡著了（上次讀數日期 2026-12-10）"),
        "{}",
        red.1
    );
    assert!(!red.1.contains("這台閒置"), "{}", red.1);
}

#[test]
fn the_patrol_posts_a_sleep_state_change_to_the_watcher_once() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    exec(&rig.db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')",
    );
    exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_TOLD_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 900, 0, '2026-12-10T01:02:03Z', 0)",
    );
    // the llm4cc of the tests: each post is a POST marker plus its argv in `posted`
    let (board, posted) = (rig.path_of("llm4cc"), rig.path_of("posted"));
    write_program(
        &board,
        &format!(
            "#!/bin/sh\nprintf 'POST\\n' >> '{}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'\n",
            posted.display(),
            posted.display()
        ),
    );
    let run_patrol = |rig: &PatrolRig| {
        rig.command(&rig.db.stub.url, &["fleet", "patrol"])
            .env("CLAUDECAT_LLM4CC", &board)
            .output()
            .unwrap()
    };
    let posts = |rig: &PatrolRig| -> String {
        std::fs::read_to_string(rig.path_of("posted")).unwrap_or_default()
    };
    let told = |rig: &PatrolRig| -> Option<String> {
        rig.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM claudecat_fleet_sleep_told WHERE host = 'nuc'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
    };
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // watcher not set: no post, and nothing written
    let o = run_patrol(&rig);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(posts(&rig), "", "no post while the watcher is not set");
    assert_eq!(
        told(&rig),
        None,
        "nothing written while the watcher is not set"
    );
    // watcher set: the first sleeping reading posts once, as a boot ensure posts to it
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')",
    );
    let o = run_patrol(&rig);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let said = posts(&rig);
    assert_eq!(said.matches("POST\n").count(), 1, "{said}");
    assert!(
        said.contains("board\npost\nfleet\n--to\nwatch\n")
            && said.contains(&format!("claudecat@{me}"))
            && said.contains("nuc")
            && said.contains("閒置 15 分鐘會睡（sleep）"),
        "{said}"
    );
    assert_eq!(told(&rig).as_deref(), Some("sleep"));
    // the same state again, and changed minutes that still sleep: no post, exit unchanged
    for reading in ["(900, 0)", "(1800, 600)"] {
        exec(
            &rig.db,
            &format!("UPDATE claudecat_fleet_sleep SET (sleep_secs, hibernate_secs) = {reading}"),
        );
        let o = run_patrol(&rig);
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        assert_eq!(
            posts(&rig).matches("POST\n").count(),
            1,
            "reading {reading}: {}",
            posts(&rig)
        );
    }
    // back to never: one more post, and the round's own verdicts are as without it
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_sleep SET sleep_secs = 0, hibernate_secs = 0",
    );
    let o = run_patrol(&rig);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let said = posts(&rig);
    assert_eq!(said.matches("POST\n").count(), 2, "{said}");
    assert!(said.contains("現在不會睡"), "{said}");
    assert_eq!(told(&rig).as_deref(), Some("never"));
    let v = rig.result();
    assert_eq!(
        said_of(&v, "nuc"),
        Some((json!("ok"), "ensure answered exit 0".to_owned())),
        "no suffix once it never sleeps, and no other change: {v}"
    );
}

#[test]
fn a_sleep_post_that_fails_or_whose_told_table_is_broken_loses_nothing_of_the_round() {
    use claudecat::fleet_patrol::HISTORY_FILE;
    for broken_told in [false, true] {
        let rig = PatrolRig::new();
        let me = this_host();
        rig.host(&me, "u@me");
        rig.host("gpu", "u@gpu");
        rig.host("nuc", "u@nuc");
        rig.session("nuc", "bsrnuc", 1);
        exec(&rig.db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
        exec(
            &rig.db,
            "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z'), ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')",
        );
        exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_SQL);
        exec(
            &rig.db,
            "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 900, 0, '2026-12-10T01:02:03Z', 0)",
        );
        if broken_told {
            // a told table another writer left wrong: reading it fails
            exec(
                &rig.db,
                "CREATE TABLE claudecat_fleet_sleep_told (host TEXT)",
            );
        } else {
            exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_TOLD_SQL);
        }
        let (board, posted) = (rig.path_of("llm4cc"), rig.path_of("posted"));
        if broken_told {
            write_program(
                &board,
                &format!(
                    "#!/bin/sh\nprintf 'POST\\n' >> '{}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'\n",
                    posted.display(),
                    posted.display()
                ),
            );
        } else {
            // the watcher post fails
            write_program(&board, "#!/bin/sh\nexit 4\n");
        }
        let o = rig.assign(".", "gpu");
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        exec(
            &rig.db,
            "UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z' WHERE role = 'primary'",
        );
        let o = rig
            .command(&rig.db.stub.url, &["fleet", "patrol"])
            .env("CLAUDECAT_LLM4CC", &board)
            .output()
            .unwrap();
        assert_eq!(
            code(&o),
            0,
            "broken_told={broken_told}: {}",
            text(&o.stderr)
        );
        assert!(
            text(&o.stderr).contains("could not be told"),
            "broken_told={broken_told}: {}",
            text(&o.stderr)
        );
        // the exit code, the result file and the history are as a round without the
        // posting (the sleep suffix on `nuc` is the round's own, from before the round)
        let v = rig.result();
        assert_eq!(
            said_of(&v, "nuc"),
            Some((
                json!("ok"),
                "ensure answered exit 0; 這台閒置 15 分鐘會睡（sleep）".to_owned()
            )),
            "broken_told={broken_told}: {v}"
        );
        let history: Value = serde_json::from_slice(
            &std::fs::read(rig.path_of("data").join(HISTORY_FILE))
                .expect("the history was written"),
        )
        .unwrap();
        assert_eq!(
            history["hosts"],
            json!([{"host": "nuc", "result": "ok", "consecutive": 1}]),
            "broken_told={broken_told}: {history}"
        );
        // and the heartbeat was written before the posting was even tried
        assert!(
            rig.age("primary", "heartbeat_at") <= 5,
            "broken_told={broken_told}: heartbeat {} s old",
            rig.age("primary", "heartbeat_at")
        );
        assert_eq!(
            std::fs::read_to_string(rig.path_of("posted")).unwrap_or_default(),
            "",
            "broken_told={broken_told}: nothing was posted successfully"
        );
        let told_at_all: i64 = rig
            .db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM claudecat_fleet_sleep_told", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);
        assert_eq!(
            told_at_all, 0,
            "broken_told={broken_told}: nothing recorded"
        );
    }
}

#[test]
fn a_reading_and_list_changed_during_the_round_are_what_the_last_step_posts() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // the change lands after the round read the readings for its suffixes (the pipeline
    // that reads the sleep table alone, before `run_round`), so the report says nothing
    // of it and the last step, reading both again, posts the new state
    let fired = Arc::new(AtomicBool::new(false));
    let once = Arc::clone(&fired);
    let db = store_with(move |conn, body| {
        let said = body.to_string();
        if said.contains(claudecat::fleet_store::SELECT_SLEEP_SQL)
            && !said.contains("SELECT value FROM claudecat_fleet_settings")
            && !once.swap(true, Ordering::SeqCst)
        {
            conn.execute_batch(
                "UPDATE claudecat_fleet_settings SET value = '[\"nuc\"]' WHERE key = 'always_on'; \
                 UPDATE claudecat_fleet_sleep SET sleep_secs = 900, hibernate_secs = 0",
            )
            .unwrap();
        }
    });
    let rig = PatrolRig::on_store(claudecat::fleet_patrol::CREATE_PATROL_SQL, db);
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    exec(&rig.db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[]', '2026-12-10T00:00:00Z'), ('patrol_notify', 'aib:fleet:watch', '2026-12-10T00:00:00Z')",
    );
    exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_TOLD_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 0, 0, '2026-12-10T01:02:03Z', 0)",
    );
    let (board, posted) = (rig.path_of("llm4cc"), rig.path_of("posted"));
    write_program(
        &board,
        &format!(
            "#!/bin/sh\nprintf 'POST\\n' >> '{}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'\n",
            posted.display(),
            posted.display()
        ),
    );
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let o = rig
        .command(&rig.db.stub.url, &["fleet", "patrol"])
        .env("CLAUDECAT_LLM4CC", &board)
        .output()
        .unwrap();
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert!(
        fired.load(Ordering::SeqCst),
        "the change landed during the round"
    );
    // the report's suffixes used what the round read before the change: nothing said
    let v = rig.result();
    assert_eq!(
        said_of(&v, "nuc"),
        Some((json!("ok"), "ensure answered exit 0".to_owned())),
        "{v}"
    );
    // the last step posted the changed reading and list, and recorded it
    let said = std::fs::read_to_string(rig.path_of("posted")).unwrap_or_default();
    assert_eq!(said.matches("POST\n").count(), 1, "{said}");
    assert!(
        said.contains("nuc") && said.contains("閒置 15 分鐘會睡（sleep）"),
        "{said}"
    );
    let told: String = rig
        .db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT state FROM claudecat_fleet_sleep_told WHERE host = 'nuc'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(told, "sleep");
}

#[test]
fn a_silent_host_whose_last_reading_will_sleep_is_said_maybe_asleep() {
    use claudecat::fleet::rfc3339_utc;
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("old", "u@old");
    rig.session("old", "s", 1);
    exec(
        &rig.db,
        &format!(
            "UPDATE claudecat_fleet SET updated_at = {} WHERE host = 'old'",
            sql_text(&rfc3339_utc(now() - 5 * 86_400))
        ),
    );
    exec(&rig.db, claudecat::fleet_store::CREATE_SLEEP_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_sleep VALUES ('old', 900, 0, '2026-12-10T01:02:03Z', 0)",
    );
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let v = rig.result();
    let (result, reason) = said_of(&v, "old").unwrap();
    assert_eq!(result, json!("silent"));
    assert!(
        reason.contains("可能睡著了（上次讀數日期 2026-12-10）"),
        "{reason}"
    );
}

#[test]
fn a_sleep_reading_turso_cannot_read_changes_nothing_else_of_the_round() {
    // The sleep table another writer left with the wrong shape: the patrol's sleep read
    // fails, says so on one stderr line, and the round is exactly as without any
    // readings -- same hosts, same reasons, same exit code.
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    exec(&rig.db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')",
    );
    exec(
        &rig.db,
        "CREATE TABLE claudecat_fleet_sleep (host TEXT PRIMARY KEY)",
    );
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("the sleep readings cannot be read and say nothing"),
        "{}",
        text(&o.stderr)
    );
    let v = rig.result();
    let nuc = said_of(&v, "nuc").unwrap();
    assert_eq!(nuc.0, json!("ok"));
    assert_eq!(
        nuc.1, "ensure answered exit 0",
        "no sleep note, and nothing else of the round changed"
    );
}

#[test]
fn a_round_on_an_old_sleep_table_reads_it_once_before_its_result_and_says_nothing_of_it() {
    // The sleep table is the old one, without `unattended_sleep_secs`, and looking its
    // columns up or adding the column stalls (the fault sleeps on either): the read before
    // the round must not wait on that. It sends its one request and fails as any failed
    // best-effort read does -- one stderr line, the round goes on with no sleep note, its
    // result is saved and right, and the next round (the lock free again) reads the
    // readings the end step, which has a deadline, added the column for. Every request
    // naming the sleep table is recorded with whether the result file was there when it
    // was served, which is what `before the result` means here.
    struct SleepRequest {
        result_was_there: bool,
        sqls: Vec<String>,
    }
    let seen: Arc<Mutex<Vec<SleepRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let result_path: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let (seen_hook, path_hook) = (Arc::clone(&seen), Arc::clone(&result_path));
    let db = store_full(
        move |_, body| {
            let sqls: Vec<String> = body["requests"]
                .as_array()
                .map(|requests| {
                    requests
                        .iter()
                        .filter_map(|r| r["stmt"]["sql"].as_str())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if sqls.iter().any(|s| s.contains("claudecat_fleet_sleep")) {
                let existed = path_hook
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|p| p.exists());
                seen_hook.lock().unwrap().push(SleepRequest {
                    result_was_there: existed,
                    sqls,
                });
            }
        },
        |_, sql| {
            // the column look and the ALTER stall; nothing is refused for them
            if sql.contains("pragma_table_info('claudecat_fleet_sleep')")
                || sql.starts_with("ALTER TABLE claudecat_fleet_sleep")
            {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            None
        },
    );
    let rig = PatrolRig::on_store(claudecat::fleet_patrol::CREATE_PATROL_SQL, db);
    *result_path.lock().unwrap() = Some(rig.result_file());
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    exec(&rig.db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_settings VALUES ('always_on', '[\"nuc\"]', '2026-12-10T00:00:00Z')",
    );
    exec(
        &rig.db,
        "CREATE TABLE claudecat_fleet_sleep (host TEXT PRIMARY KEY, sleep_secs INTEGER, hibernate_secs INTEGER, read_at TEXT NOT NULL)",
    );
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_sleep VALUES ('nuc', 900, 0, '2026-12-10T01:02:03Z')",
    );
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    seen.lock().unwrap().clear();
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("the sleep readings cannot be read and say nothing"),
        "{}",
        text(&o.stderr)
    );
    let v = rig.result();
    let nuc = said_of(&v, "nuc").unwrap();
    assert_eq!(nuc.0, json!("ok"));
    assert_eq!(
        nuc.1, "ensure answered exit 0",
        "the round's result is right and carries no sleep note: {v}"
    );
    let seen = seen.lock().unwrap();
    let before_result: Vec<&Vec<String>> = seen
        .iter()
        .filter(|r| !r.result_was_there)
        .map(|r| &r.sqls)
        .collect();
    assert_eq!(
        before_result
            .iter()
            .filter(|sqls| sqls
                .iter()
                .any(|s| s == claudecat::fleet_store::SELECT_SLEEP_SQL))
            .count(),
        1,
        "exactly one request for the sleep table before the result"
    );
    assert!(
        !before_result.iter().any(|sqls| sqls.iter().any(|s| {
            s.contains("pragma_table_info('claudecat_fleet_sleep')")
                || s.starts_with("ALTER TABLE claudecat_fleet_sleep")
        })),
        "no column look and no ALTER before the result"
    );
    assert!(
        seen.iter().filter(|r| r.result_was_there).any(|r| r
            .sqls
            .iter()
            .any(|s| s.starts_with("ALTER TABLE claudecat_fleet_sleep"))),
        "the end step added the column after the result"
    );
    drop(seen);
    // the lock is free: a second round runs, and now reads what the first round's end
    // step made room for -- the sleep note is there.
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let v = rig.result();
    let nuc = said_of(&v, "nuc").unwrap();
    assert_eq!(nuc.0, json!("ok"));
    assert!(
        nuc.1.contains("這台閒置 15 分鐘會睡（sleep）"),
        "the next round reads the readings: {}",
        nuc.1
    );
}

/// A host whose last snapshot is five days old is not ssh'd to: the round says `silent` for it,
/// with the reason, counts its silent rounds, and still exits 0. Linux only, like the other
/// tests that drive a patrol round against the stub (`#[cfg(target_os = "linux")]` neighbours);
/// the pure decision is tested in `fleet_patrol` on every system.
#[cfg(target_os = "linux")]
#[test]
fn a_host_silent_for_days_is_not_patrolled_and_the_round_exits_0() {
    use claudecat::fleet::rfc3339_utc;
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("fresh", "u@fresh");
    rig.host("old", "u@old");
    rig.session("fresh", "s", 1);
    rig.session("old", "s", 1);
    // `old` last reported five days ago (`session` gave it a fresh report to begin with)
    exec(
        &rig.db,
        &format!(
            "UPDATE claudecat_fleet SET updated_at = {} WHERE host = 'old'",
            sql_text(&rfc3339_utc(now() - 5 * 86_400))
        ),
    );
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let calls = rig.ensure_calls();
    assert_eq!(
        calls.len(),
        1,
        "only the fresh host was ensured over ssh: {calls:?}"
    );
    // but at the round's end both unreached hosts were asked to push: the silent one
    // (so it reports again) and gpu, which has no enabled row
    assert_eq!(dests_of(&rig.push_calls()), ["u@gpu", "u@old"]);
    assert!(
        calls[0].contains(&"u@fresh".to_owned()),
        "the fresh host: {:?}",
        calls[0]
    );
    let v = rig.result();
    assert_eq!(
        said_of(&v, "old"),
        Some((
            json!("silent"),
            "no report for 5 d: not patrolled until it reports again \
             (CLAUDECAT_PATROL_SILENT_DAYS=2)"
                .to_owned()
        ))
    );
    assert_eq!(
        said_of(&v, "fresh"),
        Some((json!("ok"), "ensure answered exit 0".to_owned()))
    );
    // and again: still silent, still no ensure to it, still no error; the count goes on
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(
        rig.ensure_calls().len(),
        2,
        "fresh again, old never ensured"
    );
    assert_eq!(
        dests_of(&rig.push_calls()),
        ["u@gpu", "u@gpu", "u@old", "u@old"],
        "old is asked to push every round, as gpu is"
    );
    let v = rig.result();
    let said = |host: &str| {
        v["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["host"] == host)
            .unwrap()
            .clone()
    };
    assert_eq!(said("fresh")["consecutive"], 2, "{v}");
    let old = v["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["host"] == "old")
        .unwrap();
    assert_eq!(old["consecutive"], 2, "{v}");
}

/// The destinations of `calls`, after `--`, sorted.
fn dests_of(calls: &[Vec<String>]) -> Vec<String> {
    let mut dests: Vec<String> = calls
        .iter()
        .map(|c| {
            let at = c
                .iter()
                .position(|a| a == "--")
                .expect("no `--` in the call");
            c[at + 1].clone()
        })
        .collect();
    dests.sort();
    dests
}

/// At a round's end the hosts it did not reach are asked to push once over ssh: a macOS
/// host, a silent one and one with disabled rows only. This machine, a host ensure
/// reached, one whose ssh just failed and a row that cannot be used are not asked. A
/// failed push changes no result file, history or exit code: the same round with the
/// push answering writes both files byte for byte the same.
#[test]
fn the_hosts_not_reached_are_asked_to_push_and_a_failed_push_changes_nothing() {
    use claudecat::fleet::rfc3339_utc;
    use claudecat::fleet_patrol::HISTORY_FILE;
    let build = |push_fails: bool| {
        let rig = PatrolRig::new();
        let me = this_host();
        rig.host(&me, "u@me");
        rig.host("gpu", "u@gpu");
        for host in ["nuc", "down", "mac", "old", "dead"] {
            rig.host(host, &format!("u@{host}"));
        }
        rig.session("nuc", "s", 1);
        rig.session("down", "s", 1);
        rig.session("mac", "s", 1);
        rig.pushed("mac", "macos");
        rig.session("old", "s", 1);
        rig.session("dead", "s", 0);
        exec(
            &rig.db,
            "INSERT INTO claudecat_fleet_hosts (host, ssh, updated_at) VALUES ('bad', '-oProxyCommand=touch x@y', '2026-11-29T00:00:00Z')",
        );
        rig.session("bad", "s", 1);
        // `old` last reported five days ago; `down`'s ssh fails this round (255)
        exec(
            &rig.db,
            &format!(
                "UPDATE claudecat_fleet SET updated_at = {} WHERE host = 'old'",
                sql_text(&rfc3339_utc(now() - 5 * 86_400))
            ),
        );
        std::fs::write(rig.ssh.join("exit/u@down"), "255\n").unwrap();
        if push_fails {
            std::fs::write(rig.ssh.join("exit/u@dead"), "255\n").unwrap();
        }
        assert_eq!(code(&rig.assign(".", "gpu")), 0);
        rig
    };
    let failing = build(true);
    let o = failing.run(&["fleet", "patrol"]);
    // `bad` is invalid: an error either way. The push failure adds nothing.
    assert_eq!(code(&o), 1, "{}{}", text(&o.stdout), text(&o.stderr));
    // ensure ran only where it always did: nuc reached, down failed
    assert_eq!(dests_of(&failing.ensure_calls()), ["u@down", "u@nuc"]);
    // push asked of gpu (no enabled row), mac, old (silent) and dead (disabled only):
    // not me, not nuc (reached), not down (just failed), not bad (unusable)
    let pushes = failing.push_calls();
    assert_eq!(
        dests_of(&pushes),
        ["u@dead", "u@gpu", "u@mac", "u@old"],
        "{pushes:?}"
    );
    let mut expected = SSH_OPTIONS.map(String::from).to_vec();
    expected.extend(["--".to_owned(), "u@mac".to_owned(), PUSH_THERE.to_owned()]);
    assert!(
        pushes.contains(&expected),
        "mac's push is ssh_argv with the fixed command: {pushes:?}"
    );
    assert!(
        failing
            .ssh_calls()
            .iter()
            .all(|c| !c.contains(&"u@me".to_owned()) && !c.contains(&"u@bad".to_owned())),
        "this machine and the unusable row were never ssh'd to: {:?}",
        failing.ssh_calls()
    );
    let err = text(&o.stderr);
    let dead_lines: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("dead") && l.contains("asking it to push failed"))
        .collect();
    assert_eq!(dead_lines.len(), 1, "one line for the failed push: {err}");
    assert!(dead_lines[0].contains("ssh exited 255"), "{err}");
    assert_eq!(
        err.lines()
            .filter(|l| l.contains("asking it to push failed"))
            .count(),
        1,
        "only the failed push is told: {err}"
    );
    assert!(
        err.lines()
            .any(|l| l.contains("bad") && l.contains("not asked to push")),
        "the unusable row is logged: {err}"
    );
    let v = failing.result();
    assert!(
        said_of(&v, "mac").is_none(),
        "macOS is still not a result: {v}"
    );
    assert!(said_of(&v, "dead").is_none(), "a push is no result: {v}");
    assert_eq!(said_of(&v, "old").unwrap().0, json!("silent"));
    assert_eq!(said_of(&v, "nuc").unwrap().0, json!("ok"));
    assert_eq!(said_of(&v, "down").unwrap().0, json!("unreachable"));
    assert!(
        failing.age("primary", "heartbeat_at") <= 5 && failing.age("primary", "effective_at") <= 5,
        "the heartbeat is what the reached ensure made it"
    );
    // the same round with the push answering: result, history and exit byte for byte
    // the same (the heartbeat stamps are the wall clock's own, so their freshness is
    // what is compared, above and here)
    let answering = build(false);
    let o2 = answering.run(&["fleet", "patrol"]);
    assert_eq!(code(&o2), code(&o), "the push changed the exit code");
    assert_eq!(
        std::fs::read(answering.result_file()).unwrap(),
        std::fs::read(failing.result_file()).unwrap(),
        "the push changed the result file"
    );
    assert_eq!(
        std::fs::read(answering.path_of("data").join(HISTORY_FILE)).unwrap(),
        std::fs::read(failing.path_of("data").join(HISTORY_FILE)).unwrap(),
        "the push changed the history"
    );
    assert!(
        answering.age("primary", "heartbeat_at") <= 5
            && answering.age("primary", "effective_at") <= 5
    );
}

/// The hosts asked to push are asked at the same time, proved by a meeting and not by
/// comparing durations: each hanging one's ssh of the tests leaves its mark and waits
/// until it sees the others' (bounded, generously in the fake), then hangs as before;
/// one after another the first could never meet. All of them then end at the one push
/// limit, each killed with its process group and left with nothing running.
#[test]
fn hosts_asked_to_push_run_at_the_same_time_and_are_killed_at_the_limit() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    for host in ["p1", "p2", "p3"] {
        rig.host(host, &format!("u@{host}"));
        std::fs::write(rig.ssh.join(format!("sleep/u@{host}")), "30\n").unwrap();
        std::fs::write(rig.ssh.join(format!("group/u@{host}")), "").unwrap();
        let peers: Vec<String> = ["p1", "p2", "p3"]
            .iter()
            .filter(|p| **p != host)
            .map(|p| format!("u@{p}"))
            .collect();
        std::fs::write(
            rig.ssh.join(format!("meet/u@{host}")),
            format!("{}\n", peers.join(" ")),
        )
        .unwrap();
    }
    assert_eq!(code(&rig.assign(".", "gpu")), 0);
    // a generous push limit: the three have to start and meet within it, and macOS is
    // slow to start a new program. What proves they ran together is the meeting below,
    // not how long the round took.
    let began = std::time::Instant::now();
    let o = rig
        .command_in(
            &rig.path_of("data"),
            None,
            &[("CLAUDECAT_PATROL_PUSH_TIMEOUT_MS", "10000")],
            &["fleet", "patrol"],
        )
        .output()
        .unwrap();
    let elapsed = began.elapsed();
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    for host in ["p1", "p2", "p3"] {
        assert!(
            rig.ssh.join(format!("met/u@{host}")).exists(),
            "{host} never met the others: the pushes did not run at the same time \
             (elapsed {elapsed:?})"
        );
    }
    // a wide sanity bound on the whole round only, for slow starts: the meeting above
    // is the proof, this only says the round came back at all in good time
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "the whole round took {elapsed:?}"
    );
    assert_eq!(
        dests_of(&rig.push_calls()),
        ["u@gpu", "u@p1", "u@p2", "u@p3"],
        "the three hanging hosts, and gpu which has no enabled row"
    );
    assert_eq!(dests_of(&rig.ensure_calls()), ["u@nuc"]);
    let err = text(&o.stderr);
    assert_eq!(
        err.lines()
            .filter(|l| l.contains("asking it to push failed") && l.contains("10 s"))
            .count(),
        3,
        "one line per timed-out push: {err}"
    );
    // the ssh of the tests and the process each started are gone, killed by group
    let mut all: Vec<u32> = Vec::new();
    let mut guards: Vec<Group> = Vec::new();
    for host in ["p1", "p2", "p3"] {
        let pids: Vec<u32> = std::fs::read_to_string(rig.ssh.join(format!("group/u@{host}")))
            .unwrap_or_else(|e| panic!("{host}'s group file could not be read: {e}"))
            .split(' ')
            .map(|p| p.trim().parse().expect("a pid the ssh of the tests wrote"))
            .collect();
        guards.push(Group(pids[0]));
        all.extend(pids);
    }
    // gone means `kill(pid, 0)` says ESRCH (`pid_gone`), waited for generously: a
    // `/proc/{pid}` look would say "gone" on macOS whether they were or not
    assert!(
        wait_gone(&all, 20),
        "left running after the limit: {all:?} still there by kill(pid, 0)"
    );
    // gone: these ids may be another group's from here on, and are not to be killed
    guards.into_iter().for_each(std::mem::forget);
}

#[test]
fn the_backup_stays_still_while_the_primary_patrols_and_takes_over_when_it_stalls() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host("nuc", "u@nuc");
    rig.host(&me, "u@me");
    rig.session("nuc", "bsrnuc", 1);
    let o = rig.assign("nuc", ".");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // the primary's heartbeat is old but it still gets rounds done: the backup does nothing
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','-40 minutes') WHERE role = 'primary'");
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert!(rig.ssh_calls().is_empty(), "{:?}", rig.ssh_calls());
    assert!(
        !rig.result_file().exists(),
        "an idle round writes no result"
    );
    // the primary's last effective round is 31 minutes old: the backup takes over, sshto to
    // nuc for nuc's rows, and the round is told of
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','-31 minutes') WHERE role = 'primary'");
    // 31 minutes before the store's clock as it was set
    let set = rig.epoch("primary", "effective_at");
    assert!((31 * 60..=31 * 60 + 1).contains(&(rig.store_now() - set)));
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1);
    let v = rig.result();
    assert_eq!(
        (v["host"].clone(), v["role"].clone(), v["reason"].clone()),
        (json!(me), json!("backup"), json!("primary 停擺"))
    );
    assert_eq!(said_of(&v, "nuc").unwrap().0, json!("ok"));
    let calls = rig.ssh_calls();
    assert_eq!(calls.len(), 1, "NUC's rows are ensured on NUC: {calls:?}");
    assert!(calls[0].contains(&"u@nuc".to_owned()));
    assert!(
        rig.age("backup", "heartbeat_at") <= 5,
        "the backup's own heartbeat is refreshed"
    );
    // this machine did not touch it: still the instant that was set. (Not "how old by now": that
    // asks the wall clock to have stood still since, and a machine's is stepped now and then --
    // on the WSL2 this was found on, back by more than a second every half minute.)
    assert_eq!(rig.epoch("primary", "effective_at"), set);
    // the primary at work again: the backup stands down
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE role = 'primary'");
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(rig.ssh_calls().len(), 1);
}

#[test]
fn a_backup_standing_by_refreshes_its_heartbeat_and_writes_nothing_else() {
    use claudecat::fleet_patrol::HISTORY_FILE;
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host("nuc", "u@nuc");
    rig.host(&me, "u@me");
    rig.session("nuc", "bsrnuc", 1);
    let o = rig.assign("nuc", ".");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // the primary patrolled effectively just now; the backup's own clocks are two hours old, as
    // they are on a backup that has stood by since it was assigned. Half a minute past the hour,
    // so that a wall clock stepped back (this machine's is, every half minute) still reads 2h
    let old = "'-2 hours','-30 seconds'";
    exec(&rig.db, &format!("UPDATE claudecat_fleet_patrol SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%SZ','now',{old}), effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now',{old}) WHERE role = 'backup'"));
    let primary = (
        rig.stamp("primary", "heartbeat_at"),
        rig.stamp("primary", "effective_at"),
    );
    let effective = rig.stamp("backup", "effective_at");
    let two_hours = 2 * 3600 + 25..=2 * 3600 + 40;
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(
        out_lines(&o),
        ["fleet patrol: backup: the primary patrolled effectively within 30 minutes: nothing to do"],
        "{}",
        text(&o.stderr)
    );
    // its heartbeat is the store's now ...
    assert!(
        rig.age("backup", "heartbeat_at") <= 5,
        "the heartbeat of a backup that stands by was not refreshed: {} s old",
        rig.age("backup", "heartbeat_at")
    );
    // ... and it reached no host, so the instant of its last effective round is the one that was
    // set, not "how old by now"
    assert_eq!(rig.stamp("backup", "effective_at"), effective);
    assert!(two_hours.contains(&rig.age("backup", "effective_at")));
    // the primary's row is not this machine's to touch
    assert_eq!(
        (
            rig.stamp("primary", "heartbeat_at"),
            rig.stamp("primary", "effective_at"),
        ),
        primary
    );
    assert!(rig.ssh_calls().is_empty(), "{:?}", rig.ssh_calls());
    // no round patrolled: the result file and the history belong to rounds that did
    assert!(
        !rig.result_file().exists(),
        "a round that stood by wrote a result file"
    );
    assert!(
        !rig.path_of("data").join(HISTORY_FILE).exists(),
        "a round that stood by wrote a history"
    );
    // and from then on the backup is not warned of for an effective round that is two hours old
    let lines = out_lines(&rig.run(&["fleet", "patrol", "show"]));
    assert!(
        lines[1].starts_with(&format!("backup {me} ")) && lines[1].contains(" 2h ago ok "),
        "{}",
        lines[1]
    );
    let o = rig.run(&["fleet", "patrol", "show", "--json"]);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        (v[0]["role"].clone(), v[0]["state"].clone()),
        (json!("backup"), json!("ok"))
    );
    let age = |role: usize, what: &str| v[role][what].as_i64().unwrap();
    assert!(age(0, "heartbeat_age_secs") <= 5, "{v}");
    assert!(two_hours.contains(&age(0, "effective_age_secs")), "{v}");
}

/// What the store does to the heartbeat of the backup from then on: refuses it.
const REFUSE_BACKUP_HEARTBEAT: &str = "CREATE TRIGGER refuse_heartbeat BEFORE UPDATE OF heartbeat_at ON claudecat_fleet_patrol WHEN NEW.role = 'backup' BEGIN SELECT RAISE(ABORT, 'refused by the test'); END";

#[test]
fn a_backup_whose_heartbeat_cannot_be_written_tells_of_it_in_a_result_file() {
    use claudecat::fleet_patrol::HISTORY_FILE;
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host("nuc", "u@nuc");
    rig.host(&me, "u@me");
    rig.session("nuc", "bsrnuc", 1);
    assert_eq!(code(&rig.assign("nuc", ".")), 0);
    assert!(
        !rig.result_file().exists(),
        "nothing patrolled on this machine yet"
    );
    // the store refuses the backup's heartbeat
    exec(&rig.db, REFUSE_BACKUP_HEARTBEAT);
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(
        out_lines(&o),
        ["fleet patrol: backup: the primary patrolled effectively within 30 minutes: nothing to do"]
    );
    assert!(
        text(&o.stderr).contains(
            "fleet patrol: the heartbeat cannot be written: Turso statement failed: refused by the test"
        ),
        "{}",
        text(&o.stderr)
    );
    // the notifier is told of this failure, not of nothing: a result file with the reason and no
    // hosts, where there was none. (Its unit runs on the exit 1 and reads this file.)
    let v = rig.result();
    assert_eq!(
        (
            v["host"].clone(),
            v["role"].clone(),
            v["hosts"].as_array().map(Vec::len),
        ),
        (json!(me), json!("backup"), Some(0)),
        "{v}"
    );
    let reason = v["reason"].as_str().unwrap_or_default();
    assert!(
        reason.starts_with("the heartbeat cannot be written: ") && reason.contains("refused"),
        "{v}"
    );
    // no round ran: the history is not one of this failure's, and nothing was reached
    assert!(!rig.path_of("data").join(HISTORY_FILE).exists());
    assert!(rig.ssh_calls().is_empty(), "{:?}", rig.ssh_calls());
    // the heartbeat is as `assign` left it
    assert_eq!(
        rig.stamp("backup", "heartbeat_at"),
        rig.stamp("backup", "assigned_at")
    );
}

#[test]
fn a_failed_standby_heartbeat_replaces_the_result_of_an_older_round_and_leaves_the_history() {
    use claudecat::fleet_patrol::HISTORY_FILE;
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host("nuc", "u@nuc");
    rig.host(&me, "u@me");
    rig.session("nuc", "bsrnuc", 1);
    std::fs::write(rig.ssh.join("exit/u@nuc"), "1\n").unwrap();
    assert_eq!(code(&rig.assign("nuc", ".")), 0);
    // an older round of this backup: a takeover in which nuc's ensure failed
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','-45 minutes') WHERE role = 'primary'");
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1);
    let older = rig.result();
    assert_eq!(
        (
            older["reason"].clone(),
            older["hosts"].as_array().map(Vec::len),
        ),
        (json!("primary 停擺"), Some(1)),
        "{older}"
    );
    let history = rig.path_of("data").join(HISTORY_FILE);
    let history_before = std::fs::read(&history).ok();
    assert!(history_before.is_some(), "the takeover wrote a history");
    // the primary is well again, so the next round stands by -- and its heartbeat is refused
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE role = 'primary'");
    exec(&rig.db, REFUSE_BACKUP_HEARTBEAT);
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(
        rig.ssh_calls().len(),
        1,
        "the round that stood by ran a host"
    );
    // the result file is this failure's now: the host of the older round is gone from it, so the
    // notifier does not post that round again as if it were this one
    let v = rig.result();
    assert_eq!(
        (
            v["host"].clone(),
            v["role"].clone(),
            v["hosts"].as_array().map(Vec::len),
        ),
        (json!(me), json!("backup"), Some(0)),
        "{v}"
    );
    let reason = v["reason"].as_str().unwrap_or_default();
    assert!(
        reason.starts_with("the heartbeat cannot be written: "),
        "the result is still the older round's: {v}"
    );
    // the history is the older round's still: what each host came to is not un-done by a round
    // that did not run
    assert_eq!(std::fs::read(&history).ok(), history_before);
}

#[test]
fn a_backup_replaced_in_its_role_while_it_stood_by_refreshes_nothing_of_the_new_assignment() {
    use claudecat::fleet_patrol::{ASSIGN_SQL, SELECT_PATROL_SQL};
    use std::sync::atomic::{AtomicBool, Ordering};
    let me = this_host();
    let armed = Arc::new(AtomicBool::new(false));
    let set = Arc::clone(&armed);
    let who = me.clone();
    // between the round's reading the roles and writing its heartbeat: the commander reassigns
    // twice, so that this machine holds the backup again, as a new assignment -- whose heartbeat
    // is then set old, so that a write that touched it could be told
    let db = store_with(move |db, body| {
        let read = body["requests"].as_array().is_some_and(|rs| {
            rs.iter()
                .any(|r| r["stmt"]["sql"] == json!(SELECT_PATROL_SQL))
        });
        if !(set.load(Ordering::SeqCst) && read) {
            return;
        }
        for backup in ["gpu", who.as_str()] {
            db.execute(ASSIGN_SQL, rusqlite::params!["nuc", "i5", backup, "i5"])
                .unwrap();
        }
        db.execute_batch(
            "UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z' WHERE role = 'backup'",
        )
        .unwrap();
    });
    let rig = PatrolRig::on_store(claudecat::fleet_patrol::CREATE_PATROL_SQL, db);
    rig.host("nuc", "u@nuc");
    rig.host(&me, "u@me");
    rig.session("nuc", "bsrnuc", 1);
    assert_eq!(code(&rig.assign("nuc", ".")), 0);
    let generation = |rig: &PatrolRig| -> i64 {
        rig.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT generation FROM claudecat_fleet_patrol WHERE role = 'backup'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(generation(&rig), 0);
    armed.store(true, Ordering::SeqCst);
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(
        generation(&rig),
        2,
        "the round did not come between the two assigns"
    );
    assert!(
        text(&o.stderr).contains("fleet patrol: this machine is no longer the backup"),
        "the round said nothing of the assignment that was replaced: {}{}",
        text(&o.stdout),
        text(&o.stderr)
    );
    assert!(
        out_lines(&o).iter().any(|l| l.ends_with(": nothing to do")),
        "{}",
        text(&o.stdout)
    );
    // the row is as the commander left it: the heartbeat of the old assignment refreshed nothing
    assert_eq!(rig.stamp("backup", "heartbeat_at"), "2000-01-01T00:00:00Z");
    assert!(rig.ssh_calls().is_empty(), "{:?}", rig.ssh_calls());
    assert!(!rig.result_file().exists());
    // the next round is one of the new assignment: under its generation, the heartbeat moves
    armed.store(false, Ordering::SeqCst);
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(rig.age("backup", "heartbeat_at") <= 5);
    assert!(rig.ssh_calls().is_empty());
}

#[test]
fn show_does_not_judge_the_effective_round_of_a_backup_behind_a_well_primary() {
    let rig = PatrolRig::new();
    rig.pushed("nuc", "linux");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    assert_eq!(code(&rig.assign("nuc", "gpu")), 0);
    // (the backup's heartbeat is the one `assign` wrote, a moment ago)
    // how the three outputs tell of `role`: its line of the table, its state and effective age
    // as JSON says them, and its line above the fleet table
    let said = |rig: &PatrolRig, role: &str| {
        let table = out_lines(&rig.run(&["fleet", "patrol", "show"]))
            .into_iter()
            .find(|l| l.starts_with(&format!("{role} ")))
            .unwrap();
        let o = rig.run(&["fleet", "patrol", "show", "--json"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        let r = v
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["role"] == role)
            .unwrap();
        let header = text(&rig.run(&["fleet"]).stdout)
            .lines()
            .find(|l| l.starts_with(&format!("patrol {role} ")))
            .unwrap()
            .to_owned();
        (
            table,
            r["state"].clone(),
            r["effective_age_secs"].as_i64().unwrap(),
            header,
        )
    };
    // Ages are set half a minute past the round figure: a wall clock that is stepped back (this
    // machine's is, by more than a second every half minute) then still reads `2h` or `47m`, and
    // never the minute below.
    let set = |role: &str, column: &str, age: &str| {
        exec(
            &rig.db,
            &format!(
                "UPDATE claudecat_fleet_patrol SET {column} = strftime('%Y-%m-%dT%H:%M:%SZ','now',{age}) WHERE role = '{role}'"
            ),
        );
    };
    // a backup that stands by: its heartbeat is fresh and its last effective round is two hours
    // old. Told, and not held against it
    set("backup", "effective_at", "'-2 hours','-30 seconds'");
    let (table, state, effective_age, header) = said(&rig, "backup");
    assert!(table.contains(" ok "), "{table}");
    assert_eq!(state, json!("ok"), "{table}");
    assert!(
        (2 * 3600 + 25..=2 * 3600 + 40).contains(&effective_age),
        "{table}"
    );
    // The heartbeat is the one `assign` wrote a moment ago: seconds, well short of the limit.
    // How many is for the wall clock to say -- it is stepped back on some machines, and a run may
    // be slow -- so the age is read, and anything up to half a minute is fresh
    let heartbeat_secs = header
        .split("heartbeat ")
        .nth(1)
        .and_then(|rest| rest.split('s').next())
        .and_then(|secs| secs.parse::<i64>().ok())
        .unwrap_or_else(|| panic!("no heartbeat age in `{header}`"));
    assert!(
        (0..=30).contains(&heartbeat_secs) && header.ends_with(", effective 2h ago"),
        "{header}"
    );
    // its heartbeat past the limit: warned, though its effective round (of a takeover a while
    // ago) is newer
    set("backup", "heartbeat_at", "'-47 minutes','-30 seconds'");
    set("backup", "effective_at", "'-1 minute','-30 seconds'");
    let (table, state, _, header) = said(&rig, "backup");
    assert!(
        table.contains("WARNING: over 30 min") && state == json!("warning"),
        "{table} {state}"
    );
    assert!(
        header.contains("heartbeat 47m ago (WARNING: over 30 min)")
            && header.ends_with(", effective 1m ago")
            && header.matches("WARNING").count() == 1,
        "{header}"
    );
    // the primary: past the limit on its effective round alone is a warning
    set("backup", "heartbeat_at", "'-0 seconds'");
    set("backup", "effective_at", "'-0 seconds'");
    set("primary", "effective_at", "'-47 minutes','-30 seconds'");
    let (table, state, _, header) = said(&rig, "primary");
    assert!(
        table.contains("WARNING: over 30 min") && state == json!("warning"),
        "{table} {state}"
    );
    assert!(
        header.contains("effective 47m ago (WARNING: over 30 min)")
            && header.matches("WARNING").count() == 1,
        "{header}"
    );
}

#[test]
fn show_judges_the_effective_round_of_a_backup_whose_primary_is_stalled() {
    let rig = PatrolRig::new();
    rig.pushed("nuc", "linux");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    assert_eq!(code(&rig.assign("nuc", "gpu")), 0);
    // the primary's last effective round is past the limit, so the backup is the one to patrol
    // now; its heartbeat is fresh, but it has not reached a host for two hours
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','-47 minutes','-30 seconds') WHERE role = 'primary'");
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET effective_at = strftime('%Y-%m-%dT%H:%M:%SZ','now','-2 hours','-30 seconds') WHERE role = 'backup'");
    let lines = out_lines(&rig.run(&["fleet", "patrol", "show"]));
    assert!(
        lines[1].starts_with("backup gpu ") && lines[1].contains(" 2h ago WARNING: over 30 min "),
        "{}",
        lines[1]
    );
    let o = rig.run(&["fleet", "patrol", "show", "--json"]);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        (
            v[0]["role"].clone(),
            v[0]["state"].clone(),
            v[1]["state"].clone(),
        ),
        (json!("backup"), json!("warning"), json!("warning")),
        "{v}"
    );
    let header = text(&rig.run(&["fleet"]).stdout)
        .lines()
        .find(|l| l.starts_with("patrol backup "))
        .unwrap()
        .to_owned();
    // on that clock alone: the warning is on the effective round, not on the heartbeat
    assert!(
        header.ends_with("s ago, effective 2h ago (WARNING: over 30 min)")
            && header.matches("WARNING").count() == 1,
        "{header}"
    );
}

#[test]
fn a_role_table_that_cannot_be_read_is_not_patrolled() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    rig.assign(".", "gpu");
    // a row nobody can read
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_patrol SET heartbeat_at = 'not a time' WHERE role = 'primary'",
    );
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1);
    assert!(
        text(&o.stderr).contains("cannot be read"),
        "{}",
        text(&o.stderr)
    );
    assert!(
        rig.ssh_calls().is_empty(),
        "nothing is run on a table that cannot be read"
    );
    let v = rig.result();
    assert!(
        v["reason"].as_str().unwrap().contains("cannot be read"),
        "{v}"
    );
    assert!(v["hosts"].as_array().unwrap().is_empty(), "{v}");
    // Turso not answering at all
    let down = serve(500, |_| json!({}));
    let o = rig
        .command(&down.url, &["fleet", "patrol"])
        .output()
        .unwrap();
    assert_eq!(code(&o), 1);
    assert!(rig.ssh_calls().is_empty());
    // neither role: nothing to do, exit 0
    exec(&rig.db, "DELETE FROM claudecat_fleet_patrol");
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert!(rig.ssh_calls().is_empty());
}

#[test]
fn this_machine_s_own_rows_are_ensured_here_and_never_over_ssh() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.session(&me, "bsr", 1);
    rig.session("nuc", "bsrnuc", 1);
    rig.assign(".", "gpu");
    let o = rig.run(&["fleet", "patrol"]);
    // the tmux of the rig refuses everything, so where ensure acts it ends with 1: an error, and
    // reported (`ENSURE_HERE` for what a Mac answers)
    let calls = rig.ensure_calls();
    assert_eq!(calls.len(), 1, "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(calls[0].contains(&"u@nuc".to_owned()) && !calls[0].contains(&"u@me".to_owned()));
    assert_eq!(dests_of(&rig.push_calls()), ["u@gpu"]);
    let v = rig.result();
    assert_eq!(said_of(&v, "nuc").unwrap().0, json!("ok"));
    let mine = said_of(&v, &me).unwrap();
    assert_eq!(mine.0, json!(ENSURE_HERE.0), "{v}");
    assert!(mine.1.contains(ENSURE_HERE.1), "{v}");
    assert_eq!(code(&o), ENSURE_HERE.2);
    // ensure really ran here, as a child of the patrol: what it said is in what the patrol
    // said (its report goes on as it is). On a machine where systemd is booted the fake
    // `systemctl` of the rig makes it refuse before it reads a row, which is fine here.
    assert!(
        text(&o.stdout)
            .lines()
            .chain(text(&o.stderr).lines())
            .any(|l| l.starts_with("fleet ensure:")),
        "{}|{}",
        text(&o.stdout),
        text(&o.stderr)
    );
}

#[test]
fn each_exit_code_means_what_the_design_says_and_an_invalid_row_is_never_run() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    for (host, exit) in [
        ("a-ok", 0),
        ("b-err", 1),
        ("c-old", 2),
        ("d-busy", 3),
        ("e-missing", 127),
    ] {
        rig.host(host, &format!("u@{host}"));
        rig.session(host, "s", 1);
        std::fs::write(rig.ssh.join(format!("exit/u@{host}")), format!("{exit}\n")).unwrap();
    }
    // a row that cannot be used, put there as it is, rules or no rules
    exec(&rig.db, "INSERT INTO claudecat_fleet_hosts (host, ssh, updated_at) VALUES ('bad', '-oProxyCommand=touch x@y', '2026-11-29T00:00:00Z')");
    rig.session("bad", "s", 1);
    rig.session("mac", "s", 1);
    rig.pushed("mac", "macos");
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(
        code(&o),
        1,
        "error, too-old, not-installed and invalid are errors"
    );
    let v = rig.result();
    let result = |host: &str| said_of(&v, host).map(|s| s.0);
    assert_eq!(
        (
            result("a-ok"),
            result("b-err"),
            result("c-old"),
            result("d-busy"),
            result("e-missing"),
            result("bad")
        ),
        (
            Some(json!("ok")),
            Some(json!("error")),
            Some(json!("too-old")),
            Some(json!("attention")),
            Some(json!("not-installed")),
            Some(json!("invalid"))
        )
    );
    assert!(
        said_of(&v, "mac").is_none(),
        "macOS is left to the system: {v}"
    );
    assert_eq!(
        said_of(&v, "e-missing").unwrap().1,
        "claudecat is not installed there (exit 127)"
    );
    assert!(said_of(&v, "c-old").unwrap().1.contains("too old"));
    assert!(said_of(&v, "bad").unwrap().1.contains("invalid ssh row"));
    // five hosts over ssh, each with `--` before its destination and the fixed command; the row
    // that cannot be used and the Mac are not run
    let calls = rig.ensure_calls();
    assert_eq!(calls.len(), 5, "{calls:?}");
    for call in &calls {
        let dashdash = call.iter().position(|a| a == "--").unwrap();
        assert_eq!(&call[..dashdash], &SSH_OPTIONS);
        assert!(call[dashdash + 1].starts_with("u@") && !call[dashdash + 1].contains("bad"));
        assert_eq!(call[dashdash + 2], ENSURE_THERE);
    }
    // at the round's end only gpu was asked to push (no enabled row of its own): the
    // five ensured were reached, the unusable row is logged and never run, and the Mac
    // has no row here to be asked by
    assert_eq!(dests_of(&rig.push_calls()), ["u@gpu"]);
    assert!(
        text(&o.stderr)
            .lines()
            .any(|l| l.contains("bad") && l.contains("not asked to push")),
        "{}",
        text(&o.stderr)
    );
    assert!(
        out_lines(&o)
            .iter()
            .any(|l| l.starts_with("d-busy: attention")),
        "{}",
        text(&o.stdout)
    );
}

#[test]
fn a_host_past_its_timeout_is_killed_with_its_process_group_and_reported() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    std::fs::write(rig.ssh.join("sleep/u@nuc"), "30\n").unwrap();
    std::fs::write(rig.ssh.join("group/u@nuc"), "").unwrap();
    rig.assign(".", "gpu");
    // old before the round, so that a round that moved it could be told
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_patrol SET effective_at = '2000-01-01T00:00:00Z'",
    );
    // this test is of the bound itself, so it sets its own small one (4 s) instead of the
    // rig's generous one; the host sleeps far longer than that (30 s, and its group 40 s)
    let began = std::time::Instant::now();
    let mut round = rig.spawn(&["fleet", "patrol"], 4000);
    let o = ended(&mut round, 30);
    assert_eq!(code(&o), 1);
    assert!(
        began.elapsed() < std::time::Duration::from_secs(20),
        "the timeout was not kept"
    );
    let v = rig.result();
    assert_eq!(v["hosts"][0]["result"].clone(), json!("timeout"));
    assert_eq!(
        dests_of(&rig.ssh_calls()),
        ["u@gpu", "u@nuc"],
        "nuc, whose ssh timed out this round, was not asked to push again; gpu was"
    );
    assert!(
        rig.age("primary", "effective_at") > 800_000_000,
        "a host past its timeout was not reached: effective_at was old before the round and must stay so"
    );
    assert!(
        v["reason"].as_str().is_none(),
        "a hung host is not a takeover: {v}"
    );
    // the ssh of the tests and the process it started are gone: killed by pid and by group
    let pids: Vec<u32> = std::fs::read_to_string(rig.ssh.join("group/u@nuc"))
        .unwrap()
        .split(' ')
        .map(|p| p.trim().parse().unwrap())
        .collect();
    let _guard = Group(pids[0]);
    // gone by `kill(pid, 0)` (ESRCH), waited for generously, as in the push test above:
    // a `/proc/{pid}` look proves nothing on macOS
    assert!(
        wait_gone(&pids, 20),
        "left running after the limit: {pids:?} still there by kill(pid, 0)"
    );
}

#[test]
fn a_round_reaches_a_host_that_takes_3_s_to_answer() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.session("nuc", "bsrnuc", 1);
    // the ssh of the tests takes 3 s to answer for nuc: past a small bound, well within
    // the rig's generous one, so an ordinary round reaches it as `ok`
    std::fs::write(rig.ssh.join("sleep/u@nuc"), "3\n").unwrap();
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let began = std::time::Instant::now();
    let o = rig.run(&["fleet", "patrol"]);
    assert!(
        began.elapsed() >= std::time::Duration::from_secs(3),
        "the host was not slowed: {:?}",
        began.elapsed()
    );
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(dests_of(&rig.ensure_calls()), ["u@nuc"]);
    assert_eq!(dests_of(&rig.push_calls()), ["u@gpu"]);
    assert_eq!(
        said_of(&rig.result(), "nuc"),
        Some((json!("ok"), "ensure answered exit 0".to_owned()))
    );
}

#[test]
fn patrol_check_says_which_hosts_answer_and_never_says_the_key() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.remote("u@nuc", true, true);
    rig.remote("u@gpu", true, true);
    std::fs::write(rig.ssh.join("exit/u@gpu"), "255\n").unwrap();
    let o = rig.run(&["fleet", "patrol", "check"]);
    assert_eq!(code(&o), 1);
    let lines = out_lines(&o);
    assert!(
        lines.contains(&"nuc: ok".to_owned()) && lines.contains(&format!("{me}: ok")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("gpu: unreachable")),
        "{lines:?}"
    );
    assert!(!format!("{}{}", text(&o.stdout), text(&o.stderr)).contains("S3CR3T"));
    // every other host once, asked whether it can notify; this machine never
    let calls = rig.ssh_calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls.iter().all(
        |c| c.last().unwrap() == claudecat::fleet_patrol::READY_COMMAND
            && !c.contains(&"u@me".to_owned())
    ));
    // the key gone: said, and only that
    std::fs::remove_file(rig.path_of(".secrets")).unwrap();
    let o = rig.run(&["fleet", "patrol", "check"]);
    assert_eq!(code(&o), 1);
    let lines = out_lines(&o);
    assert!(
        lines.contains(&format!(
            "{me}: AI_BOARD_KEY is not in {}",
            rig.path_of(".secrets").display()
        )),
        "{lines:?}"
    );
    // the unit's file gone
    std::fs::write(
        rig.path_of(".secrets"),
        "AI_BOARD_KEY=S3CR3T-integration-value\n",
    )
    .unwrap();
    let unit = rig
        .path_of(".config/systemd/user")
        .join(claudecat::fleet_patrol::NOTIFY_UNIT);
    std::fs::remove_file(&unit).unwrap();
    let o = rig.run(&["fleet", "patrol", "check"]);
    assert_eq!(code(&o), 1);
    assert!(out_lines(&o)
        .iter()
        .any(|l| l.starts_with(&me) && l.contains(claudecat::fleet_patrol::NOTIFY_UNIT)));
    // one host only
    std::fs::write(&unit, "[Service]\n").unwrap();
    let o = rig.run(&["fleet", "patrol", "check", "--host", "nuc"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(out_lines(&o), ["nuc: ok"]);
    let o = rig.run(&["fleet", "patrol", "check", "--host", "nowhere"]);
    assert_eq!(code(&o), 1);
    assert!(
        text(&o.stdout).contains("claudecat_fleet_hosts"),
        "{}",
        text(&o.stdout)
    );
}

/// A child the test started, in a process group of its own: killed by its pid and by that group
/// -- nothing else is in it -- when the guard is dropped, panic or not.
struct KillChild(Option<std::process::Child>);

impl Drop for KillChild {
    fn drop(&mut self) {
        let Some(child) = self.0.as_mut() else {
            return;
        };
        let pid = i32::try_from(child.id()).unwrap_or(-1);
        // SAFETY: `kill(2)` takes a process group and a signal and has no other precondition. The
        // child was started in a process group of its own, whose id is its pid while it lives.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// What a child of the test said, once it ended by itself; past `secs` it is killed by its pid,
/// and that is the failure it says.
fn ended(child: &mut KillChild, secs: u64) -> Output {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let c = child.0.as_mut().unwrap();
    loop {
        match c.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => panic!("cannot wait for the child: {e}"),
        }
        if std::time::Instant::now() > deadline {
            let pid = c.id();
            let _ = c.kill();
            let _ = c.wait();
            panic!("the child {pid} did not end within {secs} s: killed");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let done = child.0.take().unwrap().wait_with_output().unwrap();
    Output {
        status: done.status,
        stdout: done.stdout,
        stderr: done.stderr,
    }
}

#[test]
fn the_ssh_program_is_given_an_option_first_and_the_destination_once() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc:2222");
    rig.host("gpu", "u@gpu");
    rig.session("nuc", "bsrnuc", 1);
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let o = rig.run(&["fleet", "patrol"]);
    let calls = rig.ensure_calls();
    assert_eq!(calls.len(), 1, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(dests_of(&rig.push_calls()), ["u@gpu"]);
    // OpenSSH reads the first word that is no option as the destination: the program's own
    // name, or anything else, must not come before the options
    assert_eq!(calls[0][0], "-o", "the first argument: {calls:?}");
    assert!(
        !calls[0].iter().any(|a| a == "ssh"),
        "the program was given its own name: {calls:?}"
    );
    for call in &calls {
        let at = call
            .iter()
            .position(|a| a == "--")
            .expect("no `--` in the call");
        let dest = &call[at + 1];
        assert!(dest.starts_with("u@"), "{call:?}");
        // once in the whole vector, right after `--`; then the fixed command
        assert_eq!(
            call.iter().filter(|a| *a == dest).count(),
            1,
            "the destination is not once, after `--`: {call:?}"
        );
        assert_eq!(call[at + 2], ENSURE_THERE);
    }
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    let mut expected = SSH_OPTIONS.map(String::from).to_vec();
    expected.extend(["-p", "2222", "--", "u@nuc", ENSURE_THERE].map(String::from));
    assert_eq!(calls[0], expected);
}

#[test]
fn ensure_run_on_this_machine_does_not_make_a_round_effective() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.session(&me, "bsr", 1);
    rig.session("nuc", "bsrnuc", 1);
    std::fs::write(rig.ssh.join("exit/u@nuc"), "255\n").unwrap();
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET heartbeat_at = '2000-01-01T00:00:00Z', effective_at = '2000-01-01T00:00:00Z'");
    let o = rig.run(&["fleet", "patrol"]);
    let v = rig.result();
    // ensure ran here (under the tmux of the rig, which refuses: `ENSURE_HERE`); no remote answered
    let mine = said_of(&v, &me).expect("this machine's row is not reported");
    assert!(
        mine.0 == json!(ENSURE_HERE.0) && mine.1.contains(ENSURE_HERE.1),
        "ensure did not run here: {mine:?}\n{}",
        text(&o.stdout)
    );
    assert_eq!(said_of(&v, "nuc").unwrap().0, json!("unreachable"));
    assert!(
        rig.age("primary", "heartbeat_at") <= 5,
        "the patrol is alive"
    );
    assert!(
        rig.age("primary", "effective_at") > 800_000_000,
        "a run on this machine is no remote that answered: effective_at must not move"
    );
    assert_eq!(
        dests_of(&rig.push_calls()),
        ["u@gpu"],
        "gpu answered a push and nuc, just failed, was not asked: neither moves effective_at"
    );
}

#[test]
fn assign_refuses_a_host_that_cannot_notify_and_shows_nothing_the_far_side_said() {
    use claudecat::fleet_patrol::{NOTIFY_UNIT, READY_COMMAND, SECRET_KEY};
    let rig = PatrolRig::new();
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.remote("u@nuc", true, true);
    let roles = || -> i64 {
        rig.db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM claudecat_fleet_patrol", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    // `check` and `assign`, each refused for `gpu` saying `has` and not `lacks`
    let refused = |has: &str, lacks: &str| {
        for args in [
            vec!["fleet", "patrol", "check", "--host", "gpu"],
            vec![
                "fleet",
                "patrol",
                "assign",
                "--primary",
                "nuc",
                "--backup",
                "gpu",
            ],
        ] {
            let o = rig.run(&args);
            let err = text(&o.stderr);
            assert_eq!(
                code(&o),
                1,
                "{args:?}: a host that cannot notify passed the check: {}{}",
                text(&o.stdout),
                err
            );
            assert_eq!(roles(), 0, "{args:?}: a refused assign writes nothing");
            let said = out_lines(&o)
                .into_iter()
                .chain(err.lines().map(str::to_owned))
                .find(|l| l.contains("gpu: "))
                .unwrap_or_else(|| panic!("{args:?}: nothing said of gpu: {err}"));
            assert!(
                said.contains(has) && !said.contains(lacks),
                "{args:?}: {said}"
            );
            let all = format!("{}{}", text(&o.stdout), err);
            assert!(
                !all.contains("S3CR3T"),
                "{args:?}: a value of a secrets file, or what the far side printed, is in what was said: {all}"
            );
        }
    };
    // 10: no notification unit there
    rig.remote("u@gpu", false, true);
    refused(NOTIFY_UNIT, SECRET_KEY);
    // 11: no key there
    rig.remote("u@gpu", true, false);
    refused(SECRET_KEY, NOTIFY_UNIT);
    // 255: ssh cannot reach it at all
    std::fs::write(rig.ssh.join("exit/u@gpu"), "255\n").unwrap();
    refused("unreachable", NOTIFY_UNIT);
    std::fs::remove_file(rig.ssh.join("exit/u@gpu")).unwrap();
    // 0: both there
    rig.remote("u@gpu", true, true);
    let o = rig.run(&["fleet", "patrol", "check", "--host", "gpu"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(out_lines(&o), ["gpu: ok"]);
    let o = rig.run(&[
        "fleet",
        "patrol",
        "assign",
        "--primary",
        "nuc",
        "--backup",
        "gpu",
    ]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(roles(), 2);
    // every call asked for the readiness check alone, by the patrol's own road
    let calls = rig.ssh_calls();
    // three states asked of check (one host) and assign (both), then check and assign once more
    assert_eq!(calls.len(), 12, "{calls:?}");
    for call in &calls {
        assert_eq!(call[0], "-o", "{call:?}");
        assert_eq!(call.last().unwrap(), READY_COMMAND, "{call:?}");
        let at = call.iter().position(|a| a == "--").unwrap();
        assert!(matches!(call[at + 1].as_str(), "u@nuc" | "u@gpu"));
    }
}

#[test]
fn a_round_that_cannot_begin_leaves_the_unreachable_history_as_it_was() {
    use claudecat::fleet_patrol::{HISTORY_FILE, LOCK_FILE};
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.session("nuc", "bsrnuc", 1);
    std::fs::write(rig.ssh.join("exit/u@nuc"), "255\n").unwrap();
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    for round in [1, 2] {
        let o = rig.run(&["fleet", "patrol"]);
        assert_eq!(code(&o), 0, "round {round}: {}", text(&o.stderr));
        assert_eq!(
            rig.result()["hosts"][0]["consecutive"],
            round,
            "round {round}"
        );
    }
    let history = rig.path_of("data").join(HISTORY_FILE);
    let before = std::fs::read(&history).ok();
    // a round that cannot begin (the role table cannot be read): told of, with no hosts
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_patrol SET heartbeat_at = 'not a time' WHERE role = 'primary'",
    );
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1);
    assert!(
        rig.result()["hosts"].as_array().unwrap().is_empty(),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(
        std::fs::read(&history).ok(),
        before,
        "a round that cannot begin touched the history"
    );
    exec(&rig.db, "UPDATE claudecat_fleet_patrol SET heartbeat_at = strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE role = 'primary'");
    // the next round is nuc's third unreachable one in a row
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(
        rig.result()["hosts"][0]["consecutive"],
        3,
        "the two rounds before the one that could not begin are no longer counted: {}",
        text(&o.stdout)
    );
    assert_eq!(code(&o), 1, "unreachable three rounds in a row is an error");
    // the history is this machine's alone, written whole; and nothing else is left behind
    use std::os::unix::fs::PermissionsExt;
    let mode = |name: &str| {
        std::fs::metadata(rig.path_of("data").join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!((mode(HISTORY_FILE), mode(LOCK_FILE)), (0o600, 0o600));
    let mut left: Vec<String> = std::fs::read_dir(rig.path_of("data"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    let mut shown = [
        claudecat::fleet_patrol::RESULT_FILE.to_owned(),
        HISTORY_FILE.to_owned(),
        LOCK_FILE.to_owned(),
    ];
    shown.sort();
    assert_eq!(
        left, shown,
        "the three files of a round, and no temporary one"
    );
}

#[test]
fn a_round_runs_alone_on_this_machine_and_a_second_does_nothing() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.session("nuc", "bsrnuc", 1);
    std::fs::write(rig.ssh.join("sleep/u@nuc"), "40\n").unwrap();
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // one round, busy with a host that does not answer
    let mut first = rig.spawn(&["fleet", "patrol"], 4000);
    assert!(
        wait_until(|| rig.ssh_calls().len() == 1),
        "the first round never reached its host"
    );
    // a second one meanwhile: it runs nothing, writes nothing, and says so
    let second = rig.run(&["fleet", "patrol"]);
    assert_eq!(
        rig.ssh_calls().len(),
        1,
        "a second round ran a host while the first was still running: {}{}",
        text(&second.stdout),
        text(&second.stderr)
    );
    assert_eq!(code(&second), 0, "{}", text(&second.stderr));
    let said = format!("{}{}", text(&second.stdout), text(&second.stderr));
    assert!(
        said.contains("another round"),
        "the second round said nothing of the first: {said}"
    );
    assert!(
        !rig.result_file().exists(),
        "the second round wrote a result"
    );
    // the first ends by its own timeout, and what it came to is what is written
    let first = ended(&mut first, 30);
    assert_eq!(code(&first), 1, "{}", text(&first.stderr));
    assert_eq!(rig.result()["hosts"][0]["result"], json!("timeout"));
    // the lock went with it: the next round is a round like any other
    std::fs::remove_file(rig.ssh.join("sleep/u@nuc")).unwrap();
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(rig.ensure_calls().len(), 2);
}

#[test]
fn a_round_of_an_assignment_that_was_replaced_refreshes_nothing_of_the_new_one() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    rig.host("gpu", "u@gpu");
    rig.session("nuc", "bsrnuc", 1);
    std::fs::write(rig.ssh.join("sleep/u@nuc"), "40\n").unwrap();
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // the round begins under one assignment ...
    let mut round = rig.spawn(&["fleet", "patrol"], 4000);
    assert!(
        wait_until(|| rig.ssh_calls().len() == 1),
        "the round never reached its host"
    );
    // ... and ends under another: reassigned twice meanwhile, so that this machine holds the
    // primary again, as a new assignment
    assert_eq!(code(&rig.assign("gpu", "nuc")), 0);
    assert_eq!(code(&rig.assign(".", "gpu")), 0);
    let done = ended(&mut round, 30);
    assert_eq!(code(&done), 1, "{}", text(&done.stderr));
    assert!(
        text(&done.stderr).contains("no longer"),
        "the round said nothing of the assignment that was replaced: {}",
        text(&done.stderr)
    );
    // `assign` wrote the heartbeat of the new assignment; the old round did not touch it
    assert_eq!(
        rig.stamp("primary", "heartbeat_at"),
        rig.stamp("primary", "assigned_at"),
        "the round of the replaced assignment refreshed the heartbeat of the new one"
    );
}

/// The role table as `2517dd8` made it: no `generation`.
const PATROL_TABLE_OF_2517DD8: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_patrol (role TEXT PRIMARY KEY CHECK (role IN ('primary','backup')), host TEXT NOT NULL, heartbeat_at TEXT NOT NULL, effective_at TEXT NOT NULL, assigned_by TEXT NOT NULL, assigned_at TEXT NOT NULL)";

#[test]
fn a_role_table_made_by_an_earlier_build_is_migrated_by_show_assign_and_a_round() {
    let rig = PatrolRig::on(PATROL_TABLE_OF_2517DD8);
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    let column = |rig: &PatrolRig| -> i64 {
        rig.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('claudecat_fleet_patrol') WHERE name = 'generation'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let alters = |rig: &PatrolRig| -> usize {
        rig.db
            .stub
            .requests
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, body)| body["requests"].as_array().cloned().unwrap_or_default())
            .filter(|r| {
                r["stmt"]["sql"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("ALTER TABLE claudecat_fleet_patrol"))
            })
            .count()
    };
    let generations = |rig: &PatrolRig| -> Vec<(String, Option<i64>)> {
        let conn = rig.db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT role, generation FROM claudecat_fleet_patrol ORDER BY role")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    // rows as the earlier build's assign wrote them
    exec(
        &rig.db,
        &format!(
            "INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at) VALUES ('primary', {}, '2026-11-29T00:00:00Z', '2026-11-29T00:00:00Z', 'i5', '2026-11-29T00:00:00Z'), ('backup', 'gpu', '2026-11-29T00:00:00Z', '2026-11-29T00:00:00Z', 'i5', '2026-11-29T00:00:00Z')",
            sql_text(&me)
        ),
    );
    assert_eq!(column(&rig), 0, "the table of 2517dd8 has no generation");
    // show
    let o = rig.run(&["fleet", "patrol", "show", "--json"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    // read both: their stamps are a day old, which is a warning, not a table that cannot be read
    assert_eq!(
        (
            v[0]["state"].clone(),
            v[0]["host"].clone(),
            v[1]["state"].clone(),
            v[1]["host"].clone()
        ),
        (json!("warning"), json!("gpu"), json!("warning"), json!(me)),
        "{v}"
    );
    assert_eq!(
        (column(&rig), alters(&rig)),
        (1, 1),
        "the column was added, once"
    );
    assert_eq!(
        generations(&rig),
        [
            ("backup".to_owned(), Some(0)),
            ("primary".to_owned(), Some(0))
        ],
        "the rows that were there count from 0"
    );
    // a round: this machine is the primary of the old rows, so nuc's row runs, and the heartbeat
    // is refreshed under the generation the round read
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(rig.ensure_calls().len(), 1, "nuc's row ran over ssh");
    assert!(
        rig.age("primary", "heartbeat_at") <= 5 && rig.age("primary", "effective_at") <= 5,
        "the round's heartbeat was written"
    );
    // assign on top: a role that was already there counts from the 0 the column gave it
    let o = rig.assign("nuc", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(
        generations(&rig),
        [
            ("backup".to_owned(), Some(1)),
            ("primary".to_owned(), Some(1))
        ]
    );
    assert_eq!(
        alters(&rig),
        1,
        "added by the first command that came, and by none since"
    );
}

#[test]
fn the_first_round_on_a_machine_without_a_data_dir_runs() {
    use claudecat::fleet_patrol::{HISTORY_FILE, LOCK_FILE, RESULT_FILE};
    use std::os::unix::fs::PermissionsExt;
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    rig.session("nuc", "bsrnuc", 1);
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    // a machine that never had a data dir, under a umask that lets anything be made
    // world-writable: its first round runs, and what the round makes is its own alone
    let data = rig.path_of("fresh/machine/data");
    assert!(!data.exists());
    let o = rig
        .command_in(&data, Some(0), &[], &["fleet", "patrol"])
        .output()
        .unwrap();
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(rig.ensure_calls().len(), 1, "the round ran nuc's row");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    for dir in ["fresh", "fresh/machine", "fresh/machine/data"] {
        assert_eq!(mode(&rig.path_of(dir)), 0o700, "{dir}");
    }
    for file in [RESULT_FILE, HISTORY_FILE, LOCK_FILE] {
        assert_eq!(mode(&data.join(file)), 0o600, "{file}");
    }
    let v: Value = serde_json::from_slice(&std::fs::read(data.join(RESULT_FILE)).unwrap()).unwrap();
    assert_eq!(v["hosts"][0]["result"], json!("ok"), "{v}");
    // the next round is a round like any other
    let o = rig
        .command_in(&data, Some(0), &[], &["fleet", "patrol"])
        .output()
        .unwrap();
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(rig.ensure_calls().len(), 2);
}

#[test]
fn a_round_stops_starting_hosts_once_its_budget_is_spent_and_the_rest_are_skipped() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    for host in ["a", "b", "c", "d"] {
        rig.host(host, &format!("u@{host}"));
        rig.session(host, "s", 1);
    }
    // a takes 1 s and b 3 s of a round with 2.5 s to spend: b is started at about 1 s, and c
    // would be at 4 s at the earliest (b's sleep alone brings the round there)
    std::fs::write(rig.ssh.join("sleep/u@a"), "1\n").unwrap();
    std::fs::write(rig.ssh.join("sleep/u@b"), "3\n").unwrap();
    let o = rig.assign(".", "gpu");
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let data = rig.path_of("data");
    let round = |budget: &str| {
        rig.command_in(
            &data,
            None,
            &[("CLAUDECAT_PATROL_ROUND_BUDGET_MS", budget)],
            &["fleet", "patrol"],
        )
        .output()
        .unwrap()
    };
    let o = round("2500");
    assert_eq!(code(&o), 1, "{}{}", text(&o.stdout), text(&o.stderr));
    let v = rig.result();
    let fine = Some((json!("ok"), "ensure answered exit 0".to_owned()));
    assert_eq!(
        (said_of(&v, "a"), said_of(&v, "b")),
        (fine.clone(), fine),
        "{v}"
    );
    let skipped = Some((json!("skipped"), "round budget".to_owned()));
    assert_eq!(
        (said_of(&v, "c"), said_of(&v, "d")),
        (skipped.clone(), skipped),
        "{v}"
    );
    assert_eq!(rig.ssh_calls().len(), 2, "nothing was started for c or d");
    assert!(
        rig.push_calls().is_empty(),
        "a round that ran out of budget asks no host to push: {:?}",
        rig.push_calls()
    );
    assert!(
        text(&o.stderr).contains("the round budget is spent: no host is asked to push"),
        "{}",
        text(&o.stderr)
    );
    assert!(
        out_lines(&o)
            .iter()
            .any(|l| l == "c: skipped — round budget"),
        "{}",
        text(&o.stdout)
    );
    assert!(
        rig.age("primary", "heartbeat_at") <= 5,
        "the round is written up"
    );
    // the next round has the time: everything runs, and the count of rounds skipped starts again
    std::fs::remove_file(rig.ssh.join("sleep/u@a")).unwrap();
    std::fs::remove_file(rig.ssh.join("sleep/u@b")).unwrap();
    let o = round("60000");
    assert_eq!(code(&o), 0, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(rig.ensure_calls().len(), 6);
    assert_eq!(
        dests_of(&rig.push_calls()),
        ["u@gpu"],
        "with the budget back, the unreached gpu is asked to push (the first round asked nobody)"
    );
    let v = rig.result();
    assert_eq!(
        (
            v["hosts"][2]["result"].clone(),
            v["hosts"][2]["consecutive"].clone(),
        ),
        (json!("ok"), json!(1)),
        "{v}"
    );
}

#[test]
fn check_refuses_a_remote_key_that_is_empty_whatever_its_quotes_and_reads_the_line_as_a_shell_would(
) {
    use claudecat::fleet_patrol::SECRET_KEY;
    let rig = PatrolRig::new();
    rig.host("nuc", "u@nuc");
    let secrets = rig.ssh.join("home/u@nuc/.secrets");
    for (line, there) in [
        ("AI_BOARD_KEY=\n", false),
        ("AI_BOARD_KEY=\"\"\n", false),
        ("AI_BOARD_KEY=''\n", false),
        ("export AI_BOARD_KEY=\"\"\n", false),
        ("  # export AI_BOARD_KEY=x\n", false),
        ("\texport\tAI_BOARD_KEY=x\n", true),
        ("   AI_BOARD_KEY=x\n", true),
        ("export  AI_BOARD_KEY='x'\n", true),
    ] {
        rig.remote("u@nuc", true, false);
        std::fs::write(&secrets, line).unwrap();
        let o = rig.run(&["fleet", "patrol", "check", "--host", "nuc"]);
        let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
        assert_eq!(code(&o), i32::from(!there), "{line:?}: {said}");
        if there {
            assert_eq!(out_lines(&o), ["nuc: ok".to_owned()], "{line:?}");
        } else {
            assert!(
                said.contains(SECRET_KEY) && said.contains("~/.secrets"),
                "{line:?}: {said}"
            );
        }
    }
}

/// The notify script of the docs, run by `sh` on a result file of the tests: the PATH holds a
/// `llm4cc` that only says what it was asked (the real one is never reached); HOME and the data
/// directory are the test's own.
struct NotifyRig {
    home: tempfile::TempDir,
    path: std::ffi::OsString,
}

impl NotifyRig {
    fn new() -> NotifyRig {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_program(
            &bin.join("llm4cc"),
            r#"#!/bin/sh
{ for a; do printf '%s\n' "$a"; done; printf -- '---\n'; } >> "$NOTIFY_TEST_LOG"
# while the script that called this waits for it: how private the files NOTIFY_TEST_MODES names are
# (GNU stat's %a; BSD stat's %Lp where there is no GNU one, as on a Mac)
for f in ${NOTIFY_TEST_MODES:-}; do { stat -c '%a' "$f" 2>/dev/null || stat -f '%Lp' "$f"; } >> "$NOTIFY_TEST_MODE_LOG" 2>/dev/null || echo missing >> "$NOTIFY_TEST_MODE_LOG"; done
"#,
        );
        let mut path = std::ffi::OsString::from(&bin);
        path.push(":/usr/bin:/bin");
        NotifyRig { home, path }
    }

    /// What the script asked of `llm4cc` for `result`, where the patrol leaves it on a machine
    /// that overrides nothing but `XDG_DATA_HOME`.
    fn run(&self, script: &std::path::Path, result: &Value) -> Vec<Vec<String>> {
        let data = self.home.path().join("data");
        let file = data
            .join("claudecat")
            .join(claudecat::fleet_patrol::RESULT_FILE);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, serde_json::to_vec(result).unwrap()).unwrap();
        let o = self.run_in(script, &[("XDG_DATA_HOME", Some(data.as_os_str()))], 0o022);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{}{}",
            text(&o.stdout),
            text(&o.stderr)
        );
        self.asked()
    }

    /// The script, started by `sh` under `umask`, with `env` over its environment (a value `None`
    /// unsets). Nothing that says where the result is comes from the environment the tests run in.
    fn run_in(
        &self,
        script: &std::path::Path,
        env: &[(&str, Option<&std::ffi::OsStr>)],
        umask: u32,
    ) -> Output {
        let _ = std::fs::remove_file(self.home.path().join("asked"));
        let _ = std::fs::remove_file(self.home.path().join("modes"));
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(format!("umask {umask:03o}; exec sh \"$1\""))
            .arg("sh")
            .arg(script)
            .env("HOME", self.home.path())
            .env("PATH", &self.path)
            .env("NOTIFY_TEST_LOG", self.home.path().join("asked"))
            .env("NOTIFY_TEST_MODE_LOG", self.home.path().join("modes"))
            .env_remove("CLAUDECAT_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("NOTIFY_TEST_MODES");
        for (k, v) in env {
            match v {
                Some(v) => {
                    c.env(k, v);
                }
                None => {
                    c.env_remove(k);
                }
            }
        }
        c.output().unwrap()
    }

    /// Each call the `llm4cc` of the tests got, as its argv.
    fn asked(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.home.path().join("asked"))
            .unwrap_or_default()
            .split("---\n")
            .filter(|call| !call.trim().is_empty())
            .map(|call| call.lines().map(str::to_owned).collect())
            .collect()
    }

    /// The modes the `llm4cc` of the tests saw: one line per file of `NOTIFY_TEST_MODES`, per call.
    fn modes(&self) -> Vec<String> {
        std::fs::read_to_string(self.home.path().join("modes"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn state(&self) -> std::path::PathBuf {
        self.home
            .path()
            .join(".local/state/claudecat/patrol-notified")
    }
}

/// The `sh` block of `doc` that has `marker` in it, as the document shows it.
fn sh_block_having(doc: &str, marker: &str) -> Option<String> {
    doc.split("```sh\n").skip(1).find_map(|rest| {
        let block = rest.split("```").next()?;
        block.contains(marker).then(|| block.to_owned())
    })
}

/// The notify script as the README shows it, written to a file of the test. It is the script of
/// the docs too: `the_readme_shows_the_notify_script_that_is_in_the_docs` says so.
fn notify_script(dir: &std::path::Path) -> std::path::PathBuf {
    let readme =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).unwrap();
    let shown = sh_block_having(&readme, "claudecat-fleet-patrol-notify.sh")
        .expect("the README shows no notify script");
    let path = dir.join("notify.sh");
    std::fs::write(&path, shown).unwrap();
    path
}

fn asked_of(asked: &[Vec<String>]) -> Vec<String> {
    asked
        .iter()
        .map(|call| {
            assert_eq!(
                &call[..3],
                ["board", "post", "claude-code"].map(str::to_owned),
                "each call posts to the board: {call:?}"
            );
            assert_eq!(call.len(), 4, "the message is one argument: {call:?}");
            call[3].clone()
        })
        .collect()
}

#[test]
fn the_readme_shows_the_notify_script_that_is_in_the_docs() {
    let doc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/docs/fleet-patrol-notify.sh"
    ));
    assert!(
        doc.as_ref().is_ok_and(|d| !d.trim().is_empty()),
        "docs/fleet-patrol-notify.sh is not there: the script is in the README only"
    );
    let readme =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).unwrap();
    let shown = sh_block_having(&readme, "claudecat-fleet-patrol-notify.sh").unwrap();
    assert_eq!(
        doc.unwrap().trim_end(),
        shown.trim_end(),
        "the README and docs/fleet-patrol-notify.sh are not the same script"
    );
}

#[test]
fn the_notify_script_tells_a_takeover_whole() {
    let dir = tempfile::tempdir().unwrap();
    let rig = NotifyRig::new();
    // the round in which the backup takes over: a reason of the round and no host
    let asked = rig.run(
        &notify_script(dir.path()),
        &json!({"host": "gpu", "role": "backup", "reason": "primary 停擺", "hosts": []}),
    );
    assert_eq!(
        asked_of(&asked),
        ["fleet patrol on gpu: primary 停擺".to_owned()],
        "the takeover is told of, as one message"
    );
}

#[test]
fn the_notify_script_posts_to_the_patrol_notify_and_to_nobody_where_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let script = notify_script(dir.path());
    let failed = json!({"host": "nuc", "role": "primary", "hosts": [
        {"host": "red", "result": "error", "reason": "ensure answered exit 1", "consecutive": 1},
    ]});
    let said = "nuc patrol red: error x1 — ensure answered exit 1";
    let watched = |body: &str| {
        let rig = NotifyRig::new();
        write_program(&rig.home.path().join("bin/claudecat"), body);
        rig
    };
    // set: its board, and its names as they are written, on every message
    let rig = watched(
        "#!/bin/sh\n[ \"$*\" = 'fleet patrol notify' ] || exit 2\necho 'aib:ops:NUC,ccatgpu'\n",
    );
    assert_eq!(
        rig.run(&script, &failed),
        [["board", "post", "ops", said, "--to", "NUC,ccatgpu"].map(str::to_owned)]
    );
    // unset (`-`), unreadable, or no recipient: still told, on the default board
    for body in [
        "#!/bin/sh\necho -\n",
        "#!/bin/sh\necho 'aib:ops:x'\nexit 1\n",
        "#!/bin/sh\necho aib:ops:\n",
        "#!/bin/sh\necho aib:ops:x:y\n",
        "#!/bin/sh\necho 'aib:ops:x y'\n",
        "#!/bin/sh\necho aib:ops:-x\n",
        "#!/bin/sh\necho ' aib:ops:x '\n",
    ] {
        assert_eq!(
            asked_of(&watched(body).run(&script, &failed)),
            [said],
            "{body}"
        );
    }
    // told to nobody, once; then to the recipient as soon as he can be read, once
    let rig = watched("#!/bin/sh\nexit 1\n");
    assert_eq!(asked_of(&rig.run(&script, &failed)), [said]);
    assert!(rig.run(&script, &failed).is_empty());
    write_program(
        &rig.home.path().join("bin/claudecat"),
        "#!/bin/sh\necho aib:ops:x\n",
    );
    assert_eq!(
        rig.run(&script, &failed),
        [["board", "post", "ops", said, "--to", "x"].map(str::to_owned)]
    );
    assert!(rig.run(&script, &failed).is_empty());
    write_program(
        &rig.home.path().join("bin/claudecat"),
        "#!/bin/sh\nexit 1\n",
    );
    assert!(
        rig.run(&script, &failed).is_empty(),
        "the recipient was told"
    );
    // a recipient the board client refuses: told to nobody instead, once, and the rest is told
    let rig = watched("#!/bin/sh\necho aib:Ops:,x\n");
    write_program(
        &rig.home.path().join("bin/llm4cc"),
        r#"#!/bin/sh
case "$*" in *--to*) exit 2 ;; esac
{ for a; do printf '%s\n' "$a"; done; printf -- '---\n'; } >> "$NOTIFY_TEST_LOG"
"#,
    );
    let two = json!({"host": "nuc", "role": "primary", "hosts": [
        {"host": "red", "result": "error", "reason": "ensure answered exit 1", "consecutive": 1},
        {"host": "gpu", "result": "error", "reason": "ensure answered exit 1", "consecutive": 1},
    ]});
    let other = "nuc patrol gpu: error x1 — ensure answered exit 1";
    assert_eq!(asked_of(&rig.run(&script, &two)), [said, other]);
    assert!(rig.run(&script, &two).is_empty());
    // nothing to tell: who is told is not asked for
    let rig = watched("#!/bin/sh\ntouch \"$HOME/looked\"\necho 'aib:ops:x'\n");
    let fine = json!({"host": "nuc", "role": "primary", "hosts": [
        {"host": "red", "result": "ok", "reason": "ensure answered exit 0", "consecutive": 1},
    ]});
    assert!(rig.run(&script, &fine).is_empty());
    assert!(!rig.home.path().join("looked").exists());
}

#[test]
fn the_notify_script_tells_an_unreachable_host_only_from_its_third_round_on() {
    let dir = tempfile::tempdir().unwrap();
    let rig = NotifyRig::new();
    let result = json!({"host": "nuc", "role": "primary", "hosts": [
        {"host": "a", "result": "unreachable", "reason": "ssh could not reach it (exit 255)", "consecutive": 1},
        {"host": "b", "result": "unreachable", "reason": "ssh could not reach it (exit 255)", "consecutive": 2},
        {"host": "c", "result": "unreachable", "reason": "ssh could not reach it (exit 255)", "consecutive": 3},
        {"host": "d", "result": "error", "reason": "ensure answered exit 1", "consecutive": 1},
        {"host": "e", "result": "attention", "reason": "ensure answered exit 3: a session is busy or attended", "consecutive": 5},
        {"host": "f", "result": "ok", "reason": "ensure answered exit 0", "consecutive": 5},
        {"host": "g", "result": "silent", "reason": "no report for 3 d: not patrolled until it reports again (CLAUDECAT_PATROL_SILENT_DAYS=2)", "consecutive": 4},
    ]});
    let asked = rig.run(&notify_script(dir.path()), &result);
    assert_eq!(
        asked_of(&asked),
        [
            "nuc patrol c: unreachable x3 — ssh could not reach it (exit 255)".to_owned(),
            "nuc patrol d: error x1 — ensure answered exit 1".to_owned(),
        ],
        "an unreachable host under its third round, a busy one, a fine one and a silent one are not told of"
    );
}

#[test]
fn the_notify_script_tells_each_thing_once_a_day() {
    let dir = tempfile::tempdir().unwrap();
    let rig = NotifyRig::new();
    let script = notify_script(dir.path());
    let result = json!({"host": "gpu", "role": "backup", "reason": "primary 停擺", "hosts": [
        {"host": "c", "result": "unreachable", "reason": "ssh could not reach it (exit 255)", "consecutive": 3},
    ]});
    assert_eq!(rig.run(&script, &result).len(), 2, "told of once");
    // the same round again inside 24 h: nothing
    assert!(
        rig.run(&script, &result).is_empty(),
        "told of again inside 24 h: {:?}",
        std::fs::read_to_string(rig.state())
    );
    // told 24 h ago or more: told of again
    let old = now() - 86_410;
    let aged: String = std::fs::read_to_string(rig.state())
        .unwrap()
        .lines()
        .map(|l| format!("{old} {}", l.split_once(' ').unwrap().1))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(rig.state(), aged).unwrap();
    assert_eq!(
        rig.run(&script, &result).len(),
        2,
        "told of again after 24 h"
    );
}

#[test]
fn the_notify_script_tells_a_reason_that_is_only_the_prefix_of_one_it_told_and_the_other_way_round()
{
    let dir = tempfile::tempdir().unwrap();
    let script = notify_script(dir.path());
    let round = |reason: &str| {
        json!({"host": "a", "role": "primary", "hosts": [
            {"host": "nuc", "result": "error", "reason": reason, "consecutive": 1},
        ]})
    };
    let told = |reason: &str| [format!("a patrol nuc: error x1 — {reason}")];
    // told of `exit 10`; then the same host with a reason that the line it was told begins with
    let rig = NotifyRig::new();
    assert_eq!(
        asked_of(&rig.run(&script, &round("ensure answered exit 10"))),
        told("ensure answered exit 10")
    );
    assert_eq!(
        asked_of(&rig.run(&script, &round("ensure answered exit 1"))),
        told("ensure answered exit 1"),
        "a key is matched as a whole: `… exit 1` is not the `… exit 10` that was told"
    );
    // and that one, told now, is not told again
    assert!(
        rig.run(&script, &round("ensure answered exit 1"))
            .is_empty(),
        "{:?}",
        std::fs::read_to_string(rig.state())
    );
    // the other way round: the shorter reason told first, then the longer one
    let rig = NotifyRig::new();
    assert_eq!(
        asked_of(&rig.run(&script, &round("ensure answered exit 1"))),
        told("ensure answered exit 1")
    );
    assert_eq!(
        asked_of(&rig.run(&script, &round("ensure answered exit 10"))),
        told("ensure answered exit 10")
    );
    // a host whose name is the beginning of another's is another host
    let rig = NotifyRig::new();
    assert_eq!(
        asked_of(&rig.run(
            &script,
            &json!({"host": "a", "role": "primary", "hosts": [
                {"host": "nu", "result": "error", "reason": "down", "consecutive": 1},
                {"host": "nuc", "result": "error", "reason": "down", "consecutive": 1},
            ]})
        )),
        [
            "a patrol nu: error x1 — down".to_owned(),
            "a patrol nuc: error x1 — down".to_owned(),
        ]
    );
}

#[test]
fn the_notify_script_matches_a_key_that_has_a_backslash_as_it_is() {
    // a row with a control character in it is reported with that character written `\u{3}`: the
    // key has a backslash, which must reach the comparison as it is
    let dir = tempfile::tempdir().unwrap();
    let rig = NotifyRig::new();
    let script = notify_script(dir.path());
    let said = r#"invalid ssh row: ssh must be `user@host[:port]`, got "a\u{3}b""#;
    let result = json!({"host": "a", "role": "primary", "hosts": [
        {"host": "nuc", "result": "invalid", "reason": said, "consecutive": 1},
    ]});
    assert_eq!(
        asked_of(&rig.run(&script, &result)),
        [format!("a patrol nuc: invalid x1 — {said}")]
    );
    assert!(
        rig.run(&script, &result).is_empty(),
        "told of again: the key was not compared as it is: {:?}",
        std::fs::read_to_string(rig.state())
    );
}

#[test]
fn the_notify_script_finds_the_result_where_the_patrol_wrote_it() {
    // Three result files, each saying where it lies. Where the patrol leaves it is the rule of
    // claudecat's own data dir: CLAUDECAT_DATA_DIR, then XDG_DATA_HOME, then ~/.local/share.
    let dir = tempfile::tempdir().unwrap();
    let rig = NotifyRig::new();
    let script = notify_script(dir.path());
    let over = rig.home.path().join("over");
    let xdg = rig.home.path().join("xdg");
    let files = [
        ("over", over.join(claudecat::fleet_patrol::RESULT_FILE)),
        (
            "xdg",
            xdg.join("claudecat")
                .join(claudecat::fleet_patrol::RESULT_FILE),
        ),
        (
            "home",
            rig.home
                .path()
                .join(".local/share/claudecat")
                .join(claudecat::fleet_patrol::RESULT_FILE),
        ),
    ];
    for (said, file) in &files {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            file,
            serde_json::to_vec(&json!({
                "host": said, "role": "backup", "reason": "primary 停擺", "hosts": []}))
            .unwrap(),
        )
        .unwrap();
    }
    // The reason of the round is keyed `fleet` and told once a day: every case gets a reason of
    // its own, or the second would be silence.
    let write = |n: usize| {
        for (said, file) in &files {
            std::fs::write(
                file,
                serde_json::to_vec(&json!({
                    "host": said, "role": "backup", "reason": format!("primary 停擺 ({n})"), "hosts": []}))
                .unwrap(),
            )
            .unwrap();
        }
    };
    let told = |env: &[(&str, Option<&std::ffi::OsStr>)]| {
        let o = rig.run_in(&script, env, 0o022);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{}{}",
            text(&o.stdout),
            text(&o.stderr)
        );
        asked_of(&rig.asked())
    };
    let there = |said: &str, n: usize| [format!("fleet patrol on {said}: primary 停擺 ({n})")];
    // CLAUDECAT_DATA_DIR, though XDG_DATA_HOME is set as well
    write(1);
    assert_eq!(
        told(&[
            ("CLAUDECAT_DATA_DIR", Some(over.as_os_str())),
            ("XDG_DATA_HOME", Some(xdg.as_os_str())),
        ]),
        there("over", 1)
    );
    // set but empty is as unset
    write(2);
    assert_eq!(
        told(&[
            ("CLAUDECAT_DATA_DIR", Some(std::ffi::OsStr::new(""))),
            ("XDG_DATA_HOME", Some(xdg.as_os_str())),
        ]),
        there("xdg", 2)
    );
    // XDG_DATA_HOME
    write(3);
    assert_eq!(
        told(&[("XDG_DATA_HOME", Some(xdg.as_os_str()))]),
        there("xdg", 3)
    );
    // neither: ~/.local/share/claudecat
    write(4);
    assert_eq!(told(&[]), there("home", 4));
}

#[test]
fn the_notify_script_keeps_its_own_files_private_whatever_the_umask() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let rig = NotifyRig::new();
    let script = notify_script(dir.path());
    let state = rig.state();
    let list = state.with_extension("lines");
    let file = rig
        .home
        .path()
        .join("data/claudecat")
        .join(claudecat::fleet_patrol::RESULT_FILE);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    // The script under a umask that lets anything be made. The `llm4cc` of the tests looks at
    // the list while the script waits for it.
    let post = |host: &str| {
        std::fs::write(
            &file,
            serde_json::to_vec(&json!({"host": "a", "role": "primary", "hosts": [
                {"host": host, "result": "error", "reason": "ensure answered exit 1", "consecutive": 1},
            ]}))
            .unwrap(),
        )
        .unwrap();
        let o = rig.run_in(
            &script,
            &[
                (
                    "XDG_DATA_HOME",
                    Some(rig.home.path().join("data").as_os_str()),
                ),
                ("NOTIFY_TEST_MODES", Some(list.as_os_str())),
            ],
            0o000,
        );
        assert_eq!(
            o.status.code(),
            Some(0),
            "{}{}",
            text(&o.stdout),
            text(&o.stderr)
        );
        rig.asked().len()
    };
    assert_eq!(post("nuc"), 1, "told of once");
    assert_eq!(mode(state.parent().unwrap()), 0o700, "the state directory");
    assert_eq!(mode(&state), 0o600, "the state file");
    assert_eq!(
        rig.modes(),
        ["600".to_owned()],
        "the list the script reads while it posts"
    );
    assert!(!list.exists(), "the list is gone when the script ends");
    // a state file the earlier script left readable by everyone is closed as it is rewritten
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(post("gpu"), 1);
    assert_eq!(mode(&state), 0o600);
    assert_eq!(std::fs::read_to_string(&state).unwrap().lines().count(), 2);
    assert!(!state.with_extension("new").exists());
}

// ---- squads: `--squad`, `--flagship`, the SQUAD column and the lines above `fleet` -------------

/// `fleet sessions set <host> <session> --dir /srv/<session> --name n` and `extra` (exit code,
/// stdout, stderr).
fn set_in(db: &Sqlited, host: &str, session: &str, extra: &[&str]) -> (i32, String, String) {
    let dir = format!("/srv/{session}");
    let mut args = vec![
        "fleet", "sessions", "set", host, session, "--dir", &dir, "--name", "n",
    ];
    args.extend_from_slice(extra);
    let o = run(&db.stub, &args);
    (
        o.status.code().unwrap_or(-1),
        text(&o.stdout),
        text(&o.stderr),
    )
}

/// (host, session, squad, flagship) of every row `fleet sessions --json <extra>` lists, in its
/// order.
fn squads_listed(db: &Sqlited, extra: &[&str]) -> Vec<(String, String, Value, Value)> {
    let mut args = vec!["fleet", "sessions", "--json"];
    args.extend_from_slice(extra);
    listed(&db.stub, &args)
        .iter()
        .map(|r| {
            (
                r["host"].as_str().unwrap().to_owned(),
                r["session"].as_str().unwrap().to_owned(),
                r["squad"].clone(),
                r["flagship"].clone(),
            )
        })
        .collect()
}

/// What `fleet sessions set` wrote before squads, copied from that version: it lists its own
/// columns and sets only those on a conflict. Not the program's constant: the point is what the
/// binaries already installed send.
const OLD_UPSERT_SESSION_SQL: &str = "INSERT INTO claudecat_fleet_sessions_v2 (host, session, window, dir, name, start, launcher, args, enabled, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(host, session) DO UPDATE SET window = excluded.window, dir = excluded.dir, name = excluded.name, start = excluded.start, launcher = excluded.launcher, args = excluded.args, enabled = excluded.enabled, updated_at = excluded.updated_at";
/// What `fleet sessions` read before squads, copied from that version.
const OLD_SELECT_SESSIONS_SQL: &str = "SELECT host, session, window, dir, name, start, launcher, args, enabled, updated_at FROM claudecat_fleet_sessions_v2 ORDER BY host, session";
/// The table as the version before squads made it.
const OLD_CREATE_SESSIONS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sessions_v2 (host TEXT NOT NULL, session TEXT NOT NULL, window TEXT, dir TEXT NOT NULL, name TEXT NOT NULL, start TEXT NOT NULL DEFAULT 'continue', launcher TEXT NOT NULL DEFAULT 'claude', args TEXT NOT NULL DEFAULT '[]', enabled INTEGER NOT NULL DEFAULT 1, updated_at TEXT NOT NULL, PRIMARY KEY(host, session))";

/// The columns of the sessions table, in order.
fn session_columns(db: &Sqlited) -> Vec<String> {
    let conn = db.conn.lock().unwrap();
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info('claudecat_fleet_sessions_v2') ORDER BY cid")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn set_writes_the_squad_and_the_flagship_and_the_listing_shows_them() {
    let db = sqlited();
    let (code, out, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.trim().ends_with(" squad=bsr flagship=1"), "{out}");
    let (code, out, err) = set_in(&db, "Thinkpade15", "bsrthink", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.trim().ends_with(" squad=bsr flagship=0"), "{out}");
    let (code, out, err) = set_in(&db, "gpu", "lone", &[]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !out.contains("squad"),
        "no squad, nothing said of one: {out}"
    );
    // stored as asked: a NULL squad is no squad, and flagship 0 or 1
    let stored: Vec<(String, Option<String>, i64)> = {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT session, squad, flagship FROM claudecat_fleet_sessions_v2 ORDER BY session",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        stored,
        [
            ("bsrnuc".to_owned(), Some("bsr".to_owned()), 1),
            ("bsrthink".to_owned(), Some("bsr".to_owned()), 0),
            ("lone".to_owned(), None, 0),
        ]
    );
    // JSON: `squad` is null or the name, `flagship` a bool, on every row
    assert_eq!(
        squads_listed(&db, &[]),
        [
            ("NUC11i5".into(), "bsrnuc".into(), json!("bsr"), json!(true)),
            (
                "Thinkpade15".into(),
                "bsrthink".into(),
                json!("bsr"),
                json!(false)
            ),
            ("gpu".into(), "lone".into(), Value::Null, json!(false)),
        ]
    );
    // the table: SQUAD first, the flagship marked with `*`, no squad `-`
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout)
        .lines()
        .skip(1) // the supervisor line above the table
        .map(squeeze)
        .collect();
    assert!(lines[0].starts_with("SQUAD HOST SESSION "), "{}", lines[0]);
    assert!(lines[1].starts_with("bsr* NUC11i5 bsrnuc "), "{}", lines[1]);
    assert!(
        lines[2].starts_with("bsr Thinkpade15 bsrthink "),
        "{}",
        lines[2]
    );
    assert!(lines[3].starts_with("- gpu lone "), "{}", lines[3]);

    // `set` replaces the row whole: without --squad the row is in no squad again, and without
    // --flagship a flagship is a member
    let (code, _, err) = set_in(&db, "Thinkpade15", "bsrthink", &[]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    let of = |session: &str| {
        squads_listed(&db, &[])
            .into_iter()
            .find(|r| r.1 == session)
            .map(|r| (r.2, r.3))
            .unwrap()
    };
    assert_eq!(of("bsrthink"), (Value::Null, json!(false)));
    assert_eq!(of("bsrnuc"), (json!("bsr"), json!(false)));
}

#[test]
fn flagship_without_squad_and_a_squad_that_breaks_the_name_rule_are_argument_errors() {
    let db = sqlited();
    for (extra, says) in [
        (&["--flagship"][..], "--squad"),
        (&["--squad", "BSR"][..], "a-z 0-9 -"),
        (&["--squad", "bsr_1"][..], "a-z 0-9 -"),
        (&["--squad", ""][..], "a-z 0-9 -"),
        (&["--squad", &"a".repeat(33)][..], "1-32"),
    ] {
        let (code, _, err) = set_in(&db, "nuc", "a", extra);
        assert_eq!(code, 2, "{extra:?}: {err}");
        assert!(err.contains(says), "{extra:?}: {err}");
    }
    for name in ["bsr", "saleslead", "a-1", &"z".repeat(32)] {
        let (code, _, err) = set_in(&db, "nuc", "a", &["--squad", name]);
        assert_eq!(code, 0, "{name}: {err}");
    }
    // the filter is held to the same rule
    let o = run(&db.stub, &["fleet", "sessions", "--squad", "Bsr"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o.stderr));
    // and is no option of `set`, as `--host` is not
    let seen = db.stub.requests.lock().unwrap().len();
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "--squad", "bsr", "set", "nuc", "b", "--dir", "/srv/b", "--name",
            "n",
        ],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("--squad only narrows the list"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(
        db.stub.requests.lock().unwrap().len(),
        seen,
        "nothing was sent"
    );
}

/// Each filter of the listing (`--host`, `--squad`) placed before `rm`: refused, as `set`
/// refuses them, leaving the row there and sending nothing.
#[test]
fn the_listing_filters_before_rm_are_refused_and_the_row_stays() {
    let db = sqlited();
    let (code, _, err) = set_in(&db, "nuc", "bsrnuc", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    // the row's own squad and its own host are refused too: no filter narrows which row
    // `rm` takes, not even one the row is in
    for (flag, value) in [
        ("--squad", "saleslead"),
        ("--squad", "bsr"),
        ("--host", "gpu"),
        ("--host", "nuc"),
    ] {
        let seen = db.stub.requests.lock().unwrap().len();
        let o = run(
            &db.stub,
            &["fleet", "sessions", flag, value, "rm", "nuc", "bsrnuc"],
        );
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{flag} {value}: {err}");
        assert!(
            err.trim().starts_with("fleet sessions rm: ")
                && err.contains(&format!("{flag} only narrows the list")),
            "{flag} {value}: {err}"
        );
        assert!(o.stdout.is_empty(), "{flag} {value}: {}", text(&o.stdout));
        assert_eq!(
            db.stub.requests.lock().unwrap().len(),
            seen,
            "{flag} {value}: nothing was sent"
        );
        assert_eq!(
            squads_listed(&db, &[]),
            vec![("nuc".into(), "bsrnuc".into(), json!("bsr"), json!(false))],
            "{flag} {value}: the row is still there"
        );
    }
    // without a filter the row still goes
    let o = run(&db.stub, &["fleet", "sessions", "rm", "nuc", "bsrnuc"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "removed: nuc bsrnuc (no future automatic start; a running session is not stopped)"
    );
    assert!(squads_listed(&db, &[]).is_empty());
}

/// The same filters placed before `restart`: refused the same way. The host is not this
/// machine (never `.`), so even a run that got past the refusal could never type into a real
/// tmux of this one.
#[test]
fn the_listing_filters_before_restart_are_refused_and_nothing_is_sent() {
    let db = sqlited();
    for (flag, value) in [
        ("--squad", "saleslead"),
        ("--squad", "bsr"),
        ("--host", "gpu"),
        ("--host", "nuc"),
    ] {
        let seen = db.stub.requests.lock().unwrap().len();
        let o = run(
            &db.stub,
            &["fleet", "sessions", flag, value, "restart", "nuc", "bsrnuc"],
        );
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{flag} {value}: {err}");
        assert!(
            err.trim().starts_with("fleet sessions restart: ")
                && err.contains(&format!("{flag} only narrows the list")),
            "{flag} {value}: {err}"
        );
        assert!(o.stdout.is_empty(), "{flag} {value}: {}", text(&o.stdout));
        assert_eq!(
            db.stub.requests.lock().unwrap().len(),
            seen,
            "{flag} {value}: nothing was sent"
        );
    }
}

#[test]
fn a_squad_has_one_flagship_and_set_names_the_one_it_has() {
    let db = sqlited();
    let (code, _, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 0, "{err}");
    // another row as the same squad's flagship: refused, naming the flagship there is
    let (code, out, err) = set_in(
        &db,
        "Thinkpade15",
        "bsrthink",
        &["--squad", "bsr", "--flagship"],
    );
    assert_eq!(code, 1, "{out}");
    assert!(
        err.contains("squad bsr already has a flagship: NUC11i5/bsrnuc"),
        "{err}"
    );
    assert!(
        err.contains("set NUC11i5 bsrnuc"),
        "says which row to change first: {err}"
    );
    // and nothing was written for it
    assert_eq!(squads_listed(&db, &[]).len(), 1);
    // the same row set again as flagship is no conflict
    let (code, _, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 0, "{err}");
    // another squad has a flagship of its own
    let (code, _, err) = set_in(
        &db,
        "MacBook-Pro.local",
        "wfmac",
        &["--squad", "saleslead", "--flagship"],
    );
    assert_eq!(code, 0, "{err}");
    // a member of the squad is no conflict either
    let (code, _, err) = set_in(&db, "Thinkpade15", "bsrthink", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    // once the flagship is a member, another row may be the flagship
    let (code, _, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = set_in(
        &db,
        "Thinkpade15",
        "bsrthink",
        &["--squad", "bsr", "--flagship"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        squads_listed(&db, &["--squad", "bsr"]),
        [
            (
                "Thinkpade15".into(),
                "bsrthink".into(),
                json!("bsr"),
                json!(true)
            ),
            (
                "NUC11i5".into(),
                "bsrnuc".into(),
                json!("bsr"),
                json!(false)
            ),
        ]
    );
}

#[test]
fn the_listing_orders_by_squad_flagship_first_then_host_and_session_and_squadless_last() {
    let db = sqlited();
    for (host, session, extra) in [
        ("aaa", "free", &[][..]),
        ("zzz", "s1", &["--squad", "saleslead"][..]),
        ("bbb", "s2", &["--squad", "saleslead", "--flagship"][..]),
        ("mmm", "b2", &["--squad", "bsr"][..]),
        ("mmm", "b1", &["--squad", "bsr"][..]),
        ("zzz", "b0", &["--squad", "bsr", "--flagship"][..]),
        ("aaa", "b3", &["--squad", "bsr"][..]),
    ] {
        let (code, _, err) = set_in(&db, host, session, extra);
        assert_eq!(code, 0, "{err}");
    }
    let order = |extra: &[&str]| -> Vec<String> {
        squads_listed(&db, extra)
            .into_iter()
            .map(|(h, s, _, _)| format!("{h}/{s}"))
            .collect()
    };
    assert_eq!(
        order(&[]),
        ["zzz/b0", "aaa/b3", "mmm/b1", "mmm/b2", "bbb/s2", "zzz/s1", "aaa/free"]
    );
    // `--squad` narrows it to one squad; with `--host`, to that host's rows of it
    assert_eq!(order(&["--squad", "saleslead"]), ["bbb/s2", "zzz/s1"]);
    assert_eq!(order(&["--squad", "bsr", "--host", "zzz"]), ["zzz/b0"]);
    assert_eq!(order(&["--squad", "nosuch"]), Vec::<String>::new());
    // the table in the same order
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    let firsts: Vec<String> = text(&o.stdout)
        .lines()
        .skip(2) // the supervisor line and the header
        .map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            format!("{} {}/{}", w[0], w[1], w[2])
        })
        .collect();
    assert_eq!(
        firsts,
        [
            "bsr* zzz/b0",
            "bsr aaa/b3",
            "bsr mmm/b1",
            "bsr mmm/b2",
            "saleslead* bbb/s2",
            "saleslead zzz/s1",
            "- aaa/free"
        ]
    );
}

#[test]
fn the_columns_are_added_to_a_table_of_the_old_version_once_and_its_rows_kept() {
    let db = sqlited();
    exec(&db, OLD_CREATE_SESSIONS_SQL);
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES \
         ('nuc', 'bsrnuc', '/srv/bsrnuc', 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')",
    );
    assert!(!session_columns(&db).contains(&"squad".to_owned()));
    assert!(!session_columns(&db).contains(&"env".to_owned()));
    // reading the list adds them: the table made and its columns read, then one ALTER per
    // missing column, then the index with the read itself
    let first = db.stub.requests.lock().unwrap().len();
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let columns = session_columns(&db);
    assert_eq!(
        &columns[columns.len() - 9..],
        [
            "squad",
            "flagship",
            "env",
            "nudge",
            "notify",
            "wake_on",
            "group_name",
            "aib_aliases",
            "on_demand"
        ]
    );
    let sqls = |call: usize| -> Vec<String> {
        statements(&db.stub, call)
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str().map(str::to_owned))
            .collect()
    };
    let calls = db.stub.requests.lock().unwrap().len() - first;
    // twelve for the migration and the reads, one more for the report stale limit
    assert_eq!(calls, 14);
    assert_eq!(
        sqls(first),
        [
            claudecat::fleet_sessions::CREATE_SESSIONS_SQL,
            "SELECT name FROM pragma_table_info('claudecat_fleet_sessions_v2')"
        ]
    );
    assert_eq!(
        sqls(first + 1),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN squad TEXT"]
    );
    assert_eq!(
        sqls(first + 2),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN flagship INTEGER NOT NULL DEFAULT 0"]
    );
    assert_eq!(
        sqls(first + 3),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN env TEXT NOT NULL DEFAULT '{}'"]
    );
    assert_eq!(
        sqls(first + 4),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN nudge TEXT"]
    );
    assert_eq!(
        sqls(first + 5),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN notify TEXT"]
    );
    assert_eq!(
        sqls(first + 6),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN wake_on TEXT"]
    );
    // the index alone, before the read
    assert_eq!(
        sqls(first + 7),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN group_name TEXT"]
    );
    assert_eq!(
        sqls(first + 8),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN aib_aliases TEXT NOT NULL DEFAULT '[]'"]
    );
    assert_eq!(
        sqls(first + 9),
        ["ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN on_demand INTEGER NOT NULL DEFAULT 0"]
    );
    // the index alone, before the read
    assert_eq!(
        sqls(first + 10),
        ["CREATE UNIQUE INDEX IF NOT EXISTS claudecat_fleet_sessions_v2_one_flagship ON claudecat_fleet_sessions_v2(squad) WHERE flagship = 1"]
    );
    // the row's own read, then the snapshots -- the same read `fleet` uses -- for the actual
    // columns
    assert_eq!(
        sqls(first + 12),
        [
            claudecat::fleet_store::CREATE_SQL,
            "SELECT host, updated_at, payload FROM claudecat_fleet ORDER BY host"
        ]
    );
    // then the report stale limit, read for the stale/not_told call on each line
    assert_eq!(
        sqls(first + 13),
        [
            claudecat::fleet_settings::CREATE_SETTINGS_SQL,
            "SELECT value FROM claudecat_fleet_settings WHERE key = ?"
        ]
    );
    // the old row: in no squad, not a flagship, and its env the column's default: {}
    assert_eq!(
        squads_listed(&db, &[]),
        [("nuc".into(), "bsrnuc".into(), Value::Null, json!(false))]
    );
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[0]["env"],
        json!({})
    );
    // and again: no ALTER runs once the columns are there, and nothing fails
    db.ran.lock().unwrap().clear();
    let (code, _, err) = set_in(&db, "nuc", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(squads_listed(&db, &[]).len(), 1);
    let ran = db.ran.lock().unwrap().clone();
    assert!(!ran.iter().any(|s| s.starts_with("ALTER")), "{ran:?}");
    assert_eq!(session_columns(&db).len(), columns.len());
    // a table made new has them from the start: no ALTER either
    let fresh = sqlited();
    let o = run(&fresh.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(session_columns(&fresh), columns);
    let ran = fresh.ran.lock().unwrap().clone();
    assert!(!ran.iter().any(|s| s.starts_with("ALTER")), "{ran:?}");
}

#[test]
fn the_old_versions_upsert_and_select_leave_the_squad_alone() {
    let db = sqlited();
    let (code, _, err) = set_in(
        &db,
        "nuc",
        "bsrnuc",
        &["--squad", "bsr", "--flagship", "--env", "NO_COLOR=1"],
    );
    assert_eq!(code, 0, "{err}");
    // another machine's old binary sets the same row, and adds one of its own
    {
        let conn = db.conn.lock().unwrap();
        for (session, enabled) in [("bsrnuc", 0), ("other", 1)] {
            conn.execute(
                OLD_UPSERT_SESSION_SQL,
                rusqlite::params![
                    "nuc",
                    session,
                    None::<String>,
                    format!("/srv/{session}"),
                    "n",
                    "continue",
                    "claude",
                    "[]",
                    enabled,
                    "2026-12-05T00:00:00Z"
                ],
            )
            .unwrap();
        }
        // its listing still reads the table
        let n: usize = conn
            .prepare(OLD_SELECT_SESSIONS_SQL)
            .unwrap()
            .query_map([], |_| Ok(()))
            .unwrap()
            .count();
        assert_eq!(n, 2);
    }
    let rows = listed(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(
        (
            rows[0]["session"].clone(),
            rows[0]["squad"].clone(),
            rows[0]["flagship"].clone(),
            rows[0]["enabled"].clone(),
            rows[0]["env"].clone(),
        ),
        (
            json!("bsrnuc"),
            json!("bsr"),
            json!(true),
            json!(false),
            json!({"NO_COLOR": "1"}),
        ),
        "the old binary's write changed what it names and nothing else"
    );
    assert_eq!(
        (
            rows[1]["session"].clone(),
            rows[1]["squad"].clone(),
            rows[1]["flagship"].clone(),
            rows[1]["env"].clone(),
        ),
        (json!("other"), Value::Null, json!(false), json!({}))
    );
}

/// A row of squad `squad` put straight into the table, as another machine's `set` writes it.
fn put_in_squad(db: &rusqlite::Connection, host: &str, session: &str, squad: &str, flagship: i64) {
    db.execute(
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at, squad, flagship) \
         VALUES (?, ?, ?, 'n', 'continue', 'claude', '[]', 1, '2026-12-05T00:00:00Z', ?, ?)",
        rusqlite::params![host, session, format!("/srv/{session}"), squad, flagship],
    )
    .unwrap();
}

#[test]
fn a_flagship_set_elsewhere_between_the_check_and_the_write_is_refused_by_the_index() {
    // another machine makes Thinkpade15/bsrthink bsr's flagship right after this one looked
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let once = Arc::clone(&fired);
    let db = store_with(move |db, body| {
        if body.to_string().contains("AND flagship = 1 AND NOT")
            && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            put_in_squad(db, "Thinkpade15", "bsrthink", "bsr", 1);
        }
    });
    let (code, out, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(code, 1, "{out}");
    assert!(
        err.contains("squad bsr already has a flagship: Thinkpade15/bsrthink"),
        "{err}"
    );
    assert!(err.contains("set Thinkpade15 bsrthink"), "{err}");
    // the one flagship there is, and nothing written for this row
    assert_eq!(
        squads_listed(&db, &[]),
        [(
            "Thinkpade15".into(),
            "bsrthink".into(),
            json!("bsr"),
            json!(true)
        )]
    );
}

#[test]
fn a_unique_refusal_of_the_write_is_answered_with_the_flagship_there_is() {
    // Turso refuses the write: the flagship another machine set a moment before is there
    let db = faulty(|db, sql| {
        sql.starts_with("INSERT INTO claudecat_fleet_sessions_v2")
            .then(|| {
                put_in_squad(db, "gpu", "bsrgpu", "bsr", 1);
                "SQLite error: UNIQUE constraint failed: claudecat_fleet_sessions_v2.squad"
                    .to_owned()
            })
    });
    let (code, out, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 1, "{out}");
    assert!(
        err.contains("squad bsr already has a flagship: gpu/bsrgpu"),
        "{err}"
    );
    assert!(err.contains("set gpu bsrgpu"), "{err}");
    assert!(!err.contains("UNIQUE"), "said as the check says it: {err}");

    // refused so, with no flagship to be found after: the refusal as Turso gave it
    let db = faulty(|_, sql| {
        sql.starts_with("INSERT INTO claudecat_fleet_sessions_v2")
            .then(|| {
                "SQLite error: UNIQUE constraint failed: claudecat_fleet_sessions_v2.squad"
                    .to_owned()
            })
    });
    let (code, out, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 1, "{out}");
    assert!(
        err.contains("UNIQUE constraint failed: claudecat_fleet_sessions_v2.squad"),
        "{err}"
    );
}

#[test]
fn the_index_holds_one_flagship_per_squad_on_the_database() {
    // a table of the old version, migrated by a listing: the index comes with the columns
    let db = sqlited();
    exec(&db, OLD_CREATE_SESSIONS_SQL);
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let conn = db.conn.lock().unwrap();
    put_in_squad(&conn, "nuc", "a", "bsr", 1);
    put_in_squad(&conn, "nuc", "b", "bsr", 0);
    put_in_squad(&conn, "gpu", "c", "bsr", 0);
    put_in_squad(&conn, "mac", "d", "saleslead", 1);
    let second = conn.execute(
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, updated_at, squad, flagship) VALUES ('gpu', 'e', '/srv/e', 'n', 'x', 'bsr', 1)",
        [],
    );
    assert!(
        second
            .as_ref()
            .is_err_and(|e| e.to_string().contains("UNIQUE constraint failed")),
        "{second:?}"
    );
    let made_one = conn.execute(
        "UPDATE claudecat_fleet_sessions_v2 SET flagship = 1 WHERE session = 'b'",
        [],
    );
    assert!(made_one.is_err(), "{made_one:?}");
}

// ---- two flagships of a squad already in the table: the index cannot be made ------------------

/// A table of this version with two flagships of `bsr` (nuc/a and gpu/b) and a member (mac/m),
/// put there before any index: what a hand edit, or two writes of builds without the index,
/// leave behind.
fn two_flagships(db: &Sqlited) {
    exec(db, claudecat::fleet_sessions::CREATE_SESSIONS_SQL);
    let conn = db.conn.lock().unwrap();
    put_in_squad(&conn, "nuc", "a", "bsr", 1);
    put_in_squad(&conn, "gpu", "b", "bsr", 1);
    put_in_squad(&conn, "mac", "m", "bsr", 0);
}

/// Every row of the sessions table, every column, in key order: to see that nothing was written.
fn table_dump(db: &Sqlited) -> Vec<String> {
    let conn = db.conn.lock().unwrap();
    let mut stmt = conn
        .prepare("SELECT quote(host), quote(session), quote(window), quote(dir), quote(name), quote(start), quote(launcher), quote(args), quote(enabled), quote(updated_at), quote(squad), quote(flagship) FROM claudecat_fleet_sessions_v2 ORDER BY host, session")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((0..12)
            .map(|i| r.get::<_, String>(i).unwrap())
            .collect::<Vec<_>>()
            .join("|"))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn one_flagship_index_made(db: &Sqlited) -> bool {
    db.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'claudecat_fleet_sessions_v2_one_flagship'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
        == 1
}

/// The warning (or the refusal) names the squad, its flagships, and the way out.
fn says_two_flagships(err: &str) {
    assert!(
        err.contains("squad bsr has 2 flagships: gpu/b, nuc/a"),
        "{err}"
    );
    assert!(
        err.contains("claudecat fleet sessions set <host> <session> … --squad bsr"),
        "{err}"
    );
    assert!(err.contains("without --flagship"), "{err}");
}

#[test]
fn two_flagships_of_a_squad_are_listed_with_a_warning_and_the_way_to_mend_them() {
    let db = sqlited();
    two_flagships(&db);
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_snapshot(&db, "nuc");
    let first = db.stub.requests.lock().unwrap().len();
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let err = text(&o.stderr);
    assert!(err.contains("fleet sessions: warning:"), "{err}");
    says_two_flagships(&err);
    let rows: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(rows.len(), 3);
    // the index is a trip of its own, before the read: its failure sends nothing after it
    let calls = db.stub.requests.lock().unwrap().len();
    let alone = (first..calls)
        .map(|call| statements(&db.stub, call))
        .find(|s| {
            s.iter()
                .any(|r| r.to_string().contains("CREATE UNIQUE INDEX"))
        })
        .unwrap();
    let executed = alone.iter().filter(|r| r["type"] == "execute").count();
    assert_eq!(executed, 1, "{alone:?}");
    // the table and its squad lines too
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let err = text(&o.stderr);
    assert!(err.contains("fleet: warning:"), "{err}");
    says_two_flagships(&err);
    assert!(text(&o.stdout).contains("bsr"), "{}", text(&o.stdout));
    assert!(!one_flagship_index_made(&db));
}

#[test]
fn with_two_flagships_there_no_row_is_made_a_flagship_and_nothing_is_written() {
    let db = sqlited();
    two_flagships(&db);
    let before = table_dump(&db);
    for (host, session, squad) in [
        ("mac", "m", "bsr"),
        ("mac", "c", "bsr"),
        ("mac", "d", "other"),
    ] {
        let (code, out, err) = set_in(&db, host, session, &["--squad", squad, "--flagship"]);
        assert_eq!(code, 1, "{host}/{session}: {out}");
        assert!(err.contains("fleet sessions set:"), "{err}");
        says_two_flagships(&err);
        assert_eq!(table_dump(&db), before, "{host}/{session}");
    }
    assert!(!db
        .ran
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.starts_with("INSERT")));
}

#[test]
fn making_one_of_two_flagships_a_member_mends_the_squad_and_the_index_is_made() {
    let db = sqlited();
    two_flagships(&db);
    let (code, out, err) = set_in(&db, "gpu", "b", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("saved: gpu b"), "{out}");
    assert!(!err.contains("flagships"), "{err}");
    assert!(one_flagship_index_made(&db));
    assert_eq!(
        squads_listed(&db, &[]),
        [
            ("nuc".into(), "a".into(), json!("bsr"), json!(true)),
            ("gpu".into(), "b".into(), json!("bsr"), json!(false)),
            ("mac".into(), "m".into(), json!("bsr"), json!(false)),
        ]
    );
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(!text(&o.stderr).contains("warning"), "{}", text(&o.stderr));
    // and the index holds the rule again
    let (code, _, err) = set_in(&db, "mac", "m", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("squad bsr already has a flagship: nuc/a"),
        "{err}"
    );

    // taking a row out of every squad mends it too
    let db = sqlited();
    two_flagships(&db);
    let (code, _, err) = set_in(&db, "nuc", "a", &[]);
    assert_eq!(code, 0, "{err}");
    assert!(one_flagship_index_made(&db));
}

#[test]
fn with_three_flagships_one_mend_saves_the_row_and_still_warns() {
    let db = sqlited();
    two_flagships(&db);
    put_in_squad(&db.conn.lock().unwrap(), "mac", "z", "bsr", 1);
    let (code, out, err) = set_in(&db, "gpu", "b", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("saved: gpu b"), "{out}");
    assert!(
        err.contains("squad bsr has 2 flagships: mac/z, nuc/a"),
        "{err}"
    );
    assert!(!one_flagship_index_made(&db));
}

#[test]
fn two_flagships_made_between_the_check_and_the_write_still_keep_a_flagship_out() {
    // after this machine looked for bsr's flagship, the table gets two flagships of saleslead
    // (the index dropped and rows put there by hand)
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let once = Arc::clone(&fired);
    let db = store_with(move |db, body| {
        if body.to_string().contains("AND flagship = 1 AND NOT")
            && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            db.execute_batch("DROP INDEX claudecat_fleet_sessions_v2_one_flagship")
                .unwrap();
            put_in_squad(db, "nuc", "s1", "saleslead", 1);
            put_in_squad(db, "gpu", "s2", "saleslead", 1);
        }
    });
    let (code, out, err) = set_in(&db, "mac", "c", &["--squad", "bsr", "--flagship"]);
    assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(code, 1, "{out}");
    assert!(
        err.contains("squad saleslead has 2 flagships: gpu/s2, nuc/s1"),
        "{err}"
    );
    assert!(!table_dump(&db).iter().any(|r| r.starts_with("'mac'")));
}

#[test]
fn a_unique_refusal_of_the_index_reads_and_mends_and_nothing_else_is_sent_after_it() {
    // the stand-in refuses the index as Turso would with two flagships there
    let db = faulty(|_, sql| {
        sql.starts_with("CREATE UNIQUE INDEX").then(|| {
            "SQLite error: UNIQUE constraint failed: claudecat_fleet_sessions_v2.squad".to_owned()
        })
    });
    two_flagships(&db);
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    says_two_flagships(&text(&o.stderr));
    let before = table_dump(&db);
    let (code, _, err) = set_in(&db, "mac", "c", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 1);
    says_two_flagships(&err);
    assert_eq!(table_dump(&db), before);
    let (code, _, err) = set_in(&db, "gpu", "b", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(table_dump(&db).len(), 3);
}

#[test]
fn an_index_that_fails_for_another_reason_fails_the_command_and_writes_nothing() {
    let db = faulty(|_, sql| {
        sql.starts_with("CREATE UNIQUE INDEX")
            .then(|| "SQLite error: database is locked".to_owned())
    });
    exec(&db, claudecat::fleet_sessions::CREATE_SESSIONS_SQL);
    put_in_squad(&db.conn.lock().unwrap(), "nuc", "a", "bsr", 1);
    let before = table_dump(&db);
    for extra in [
        &["--squad", "bsr"][..],
        &[][..],
        &["--squad", "x", "--flagship"][..],
    ] {
        let (code, out, err) = set_in(&db, "gpu", "b", extra);
        assert_eq!(code, 1, "{extra:?}: {out}");
        assert!(err.contains("database is locked"), "{err}");
        assert_eq!(table_dump(&db), before, "{extra:?}");
    }
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains("database is locked"));
    let ran = db.ran.lock().unwrap().clone();
    assert!(!ran.iter().any(|s| s.starts_with("INSERT")), "{ran:?}");
    // nothing of the squads is read after the index failed
    assert!(
        !ran.iter().any(|s| s.contains("squad, flagship FROM")),
        "{ran:?}"
    );
}

#[test]
fn a_failing_read_of_the_columns_fails_the_command_and_alters_nothing() {
    let db = faulty(|_, sql| {
        sql.contains("pragma_table_info")
            .then(|| "SQLite error: database is locked".to_owned())
    });
    exec(&db, OLD_CREATE_SESSIONS_SQL);
    for args in [
        &["fleet", "sessions", "--json"][..],
        &[
            "fleet", "sessions", "set", "nuc", "a", "--dir", "/srv/a", "--name", "n", "--squad",
            "bsr",
        ][..],
    ] {
        let o = run(&db.stub, args);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", text(&o.stdout));
        assert!(
            text(&o.stderr).contains("database is locked"),
            "{args:?}: {}",
            text(&o.stderr)
        );
    }
    let ran = db.ran.lock().unwrap().clone();
    assert!(!ran.iter().any(|s| s.starts_with("ALTER")), "{ran:?}");
    assert!(!session_columns(&db).contains(&"squad".to_owned()));
}

#[test]
fn a_column_another_machine_added_meanwhile_is_no_error() {
    // between this machine's look at the columns and its ALTER, another machine added them
    let db = faulty(|db, sql| {
        let column = sql.strip_prefix("ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN ")?;
        db.execute_batch(sql).unwrap();
        let name = column.split(' ').next().unwrap_or_default();
        Some(format!("SQLite error: duplicate column name: {name}"))
    });
    exec(&db, OLD_CREATE_SESSIONS_SQL);
    let (code, _, err) = set_in(&db, "nuc", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 0, "{err}");
    let columns = session_columns(&db);
    assert_eq!(
        &columns[columns.len() - 9..],
        [
            "squad",
            "flagship",
            "env",
            "nudge",
            "notify",
            "wake_on",
            "group_name",
            "aib_aliases",
            "on_demand"
        ]
    );
    assert_eq!(
        squads_listed(&db, &[]),
        [("nuc".into(), "bsrnuc".into(), json!("bsr"), json!(true))]
    );
}

#[test]
fn an_alter_that_fails_otherwise_fails_the_command_and_writes_nothing() {
    let db = faulty(|_, sql| {
        sql.starts_with("ALTER TABLE claudecat_fleet_sessions_v2 ADD COLUMN flagship")
            .then(|| "SQLite error: disk I/O error".to_owned())
    });
    exec(&db, OLD_CREATE_SESSIONS_SQL);
    let (code, out, err) = set_in(&db, "nuc", "bsrnuc", &["--squad", "bsr"]);
    assert_eq!(code, 1, "{out}");
    assert!(err.contains("disk I/O error"), "{err}");
    let n: i64 = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM claudecat_fleet_sessions_v2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 0);
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(
        text(&o.stderr).contains("disk I/O error"),
        "{}",
        text(&o.stderr)
    );
}

/// The sessions `fleet ensure --dry-run` would start on the rig, by name.
#[cfg(target_os = "linux")]
fn would_start(rig: &Rig) -> std::collections::BTreeSet<String> {
    let (code, said, err) = rig.ensure(&["--dry-run"]);
    assert_eq!(code, 0, "{said:?} {err}");
    said.iter()
        .filter(|l| state_of(l) == "would-start")
        .filter_map(|l| l.split_once(": ").map(|(who, _)| who.to_owned()))
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_would_start_the_same_sessions_whatever_their_squad() {
    let Some(tmux) = real_tmux() else {
        eprintln!("SKIP: tmux is not installed");
        return;
    };
    let rig = Rig::new(&tmux);
    let _server = Server::guard(&rig);
    // squads and none, flagships and members, enabled and not
    for (session, enabled, squad, flagship) in [
        ("fa", 1, Some("bsr"), 1),
        ("ma", 1, Some("bsr"), 0),
        ("mb", 0, Some("bsr"), 0),
        ("fb", 0, Some("saleslead"), 1),
        ("mc", 1, Some("saleslead"), 0),
        ("na", 1, None, 0),
        ("nb", 0, None, 0),
    ] {
        let dir = rig.path_of(session);
        std::fs::create_dir_all(&dir).unwrap();
        rig.db
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at, squad, flagship) \
                 VALUES (?, ?, ?, 'n', 'continue', 'claude', '[]', ?, '2026-12-05T00:00:00Z', ?, ?)",
                rusqlite::params![this_host(), session, dir.to_string_lossy(), enabled, squad, flagship],
            )
            .unwrap();
    }
    let with_squads = would_start(&rig);
    // the same rows in no squad: what `enabled` alone decides
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_sessions_v2 SET squad = NULL, flagship = 0",
    );
    let without = would_start(&rig);
    assert_eq!(with_squads, without);
    assert_eq!(
        without.into_iter().collect::<Vec<_>>(),
        ["fa", "ma", "mc", "na"]
    );
}

/// A `claudecat_fleet` row for `host`, fresh: what `fleet` lists.
fn put_snapshot(db: &Sqlited, host: &str) {
    let row = db_row(host, 5, Ok(status(5000, 0.5, 0)));
    let v = |i: usize| row[i]["value"].as_str().unwrap().to_owned();
    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO claudecat_fleet (host, updated_at, payload) VALUES (?, ?, ?)",
            rusqlite::params![v(0), v(1), v(2)],
        )
        .unwrap();
}

#[test]
fn fleet_puts_a_line_per_squad_above_its_table_and_leaves_its_json_alone() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_snapshot(&db, "NUC11i5");
    // no squad: no squad line above the table (the supervisor line stands there), and the JSON unchanged
    let (code, _, err) = set_in(&db, "gpu", "lone", &[]);
    assert_eq!(code, 0, "{err}");
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(
        text(&o.stdout).lines().nth(1).unwrap().starts_with("HOST"),
        "{}",
        text(&o.stdout)
    );
    let before = fleet_json(&db);

    for (host, session, extra) in [
        ("NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"][..]),
        (
            "Thinkpade15",
            "bsrthink",
            &["--squad", "bsr", "--disable"][..],
        ),
        ("gpu", "bsrgpu", &["--squad", "bsr"][..]),
        (
            "MacBook-Pro.local",
            "wfmac",
            &["--squad", "saleslead", "--flagship"][..],
        ),
        ("ccc", "sl", &["--squad", "nolead"][..]),
    ] {
        let (code, _, err) = set_in(&db, host, session, extra);
        assert_eq!(code, 0, "{err}");
    }
    let o = run(&db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("監督："), "{out}");
    assert_eq!(
        lines[1..4],
        [
            "squad bsr: flagship NUC11i5/bsrnuc (enabled); members: Thinkpade15/bsrthink (disabled), gpu/bsrgpu (enabled)",
            "squad nolead: flagship -; members: ccc/sl (enabled)",
            "squad saleslead: flagship MacBook-Pro.local/wfmac (enabled); members: -",
        ],
        "{out}"
    );
    assert!(lines[4].starts_with("HOST"), "{out}");
    // the JSON is what it was before squads: the array of hosts, squads or no squads; a squad
    // is in each row of `fleet sessions --json`, not here
    assert_eq!(fleet_json(&db), before);
}

/// `fleet --json`, its one changing number (how old the host's snapshot is) taken out: it must
/// be the array of hosts, one object each, as it was before squads.
fn fleet_json(db: &Sqlited) -> Value {
    let o = run(&db.stub, &["fleet", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let mut v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let hosts = v.as_array_mut().expect("fleet --json is an array");
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    assert_eq!(hosts[0]["host"], "NUC11i5");
    hosts[0].as_object_mut().unwrap().remove("age_secs");
    v
}

#[test]
fn fleet_json_is_the_array_of_hosts_it_was_before_squads() {
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    put_snapshot(&db, "NUC11i5");
    let (code, _, err) = set_in(&db, "NUC11i5", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 0, "{err}");
    let o = run(&db.stub, &["fleet", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(v.is_array(), "the top level is the array of hosts: {v}");
    assert_eq!(v[0]["host"], "NUC11i5");
    assert!(!text(&o.stdout).contains("squad"), "{}", text(&o.stdout));
}

#[test]
fn fleet_puts_the_squad_lines_after_the_patrol_lines() {
    let rig = PatrolRig::new();
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_patrol (role, host, heartbeat_at, effective_at, assigned_by, assigned_at, generation) VALUES \
         ('primary', 'nuc', strftime('%Y-%m-%dT%H:%M:%SZ','now'), strftime('%Y-%m-%dT%H:%M:%SZ','now'), 'me', strftime('%Y-%m-%dT%H:%M:%SZ','now'), 1)",
    );
    put_snapshot(&rig.db, "nuc");
    let (code, _, err) = set_in(&rig.db, "nuc", "bsrnuc", &["--squad", "bsr", "--flagship"]);
    assert_eq!(code, 0, "{err}");
    let o = run(&rig.db.stub, &["fleet"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("監督："), "{out}");
    assert!(lines[1].starts_with("patrol primary nuc:"), "{out}");
    assert_eq!(
        lines[2], "squad bsr: flagship nuc/bsrnuc (enabled); members: -",
        "{out}"
    );
    assert!(lines[3].starts_with("HOST"), "{out}");
}

// ---- `fleet keys`: publish, list, trust, untrust, sync -------------------------------------------
// Every home is a temporary directory named for its test: nothing here reads or writes the
// ~/.ssh of the user running the tests. The keys were made with ssh-keygen for these tests only,
// their private halves thrown away; the fingerprints are what `ssh-keygen -lf` printed.

const K_A: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAsNPMKYFaMYd/sPGKXNZL3pYyEErkiDrBPFQg403SAa vec-a";
const K_A_FP: &str = "SHA256:J98BBD6j2J5csoVIg7atNWdmSrJIHbyhLxKcgnZ3XDA";
const K_B: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEpK/reKCiKQRed2V21kZXbRzCZImVqoIDXJXeaIBotK vec-b";
const K_B_FP: &str = "SHA256:ENb+AHPgDImQmIBlD+zO5z31ubk+rG8quWzLvZC4Ha4";
const K_C: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK1NdY+Pj/m2OWJ7UYk6K/wAKvdz5SF2zqB8iXzfGFa2 vec-c";
const K_C_FP: &str = "SHA256:fvo1rhDKWM69lWGLlTDxUtD6i4XaZl9wJT6mb1IEDjI";
const K_EC: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBJbcsO0zx5EoYPr+OP4UXw70TDWuhFC0KS7nSJEjppQbecGqVkl/l/yJeHhN6kcSEIqV0W8Gfdg0BNtD4Wlmpm4= vec-ec";
const K_EC_FP: &str = "SHA256:0v5sz7qAJiBNtallwwuPO423Dr6rB7x+3N3Tr25XZyI";
const PRIVATE_SENTINEL: &str = "PRIVATE-SENTINEL-NEVER-READ";

fn keys_home(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("claudecat-fleetkeys-{tag}-"))
        .tempdir()
        .unwrap()
}

fn key_body(line: &str) -> String {
    line.split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

fn file_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

/// A row put straight on the keys table, its fingerprint as given.
fn put_key(db: &Sqlited, host: &str, fingerprint: &str, key: &str) {
    exec(db, claudecat::fleet_keys::CREATE_KEYS_SQL);
    exec(
        db,
        &format!(
            "INSERT INTO claudecat_fleet_keys (host, fingerprint, key, comment, updated_at) VALUES ({}, {}, {}, 'c', '2026-12-05T00:00:00Z')",
            sql_text(host),
            sql_text(fingerprint),
            sql_text(&key_body(key))
        ),
    );
}

/// The keys table: (host, fingerprint, key, comment), in order.
fn key_table(db: &Sqlited) -> Vec<(String, String, String, Option<String>)> {
    let conn = db.conn.lock().unwrap();
    let mut stmt = conn
        .prepare("SELECT host, fingerprint, key, comment FROM claudecat_fleet_keys ORDER BY host, fingerprint")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A home with `.ssh/<name>` holding `content`, and a private key beside it that must never be read.
fn home_with_pub(tag: &str, name: &str, content: &str) -> tempfile::TempDir {
    let home = keys_home(tag);
    let ssh = home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    std::fs::write(ssh.join(name), format!("{content}\n")).unwrap();
    std::fs::write(
        ssh.join("id_ed25519"),
        format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{PRIVATE_SENTINEL}\n-----END OPENSSH PRIVATE KEY-----\n"),
    )
    .unwrap();
    home
}

fn nothing_private(db: &Sqlited, outs: &[&Output]) {
    for (_, body) in db.stub.requests.lock().unwrap().iter() {
        assert!(!body.to_string().contains(PRIVATE_SENTINEL), "{body}");
    }
    for out in outs {
        assert!(!text(&out.stdout).contains(PRIVATE_SENTINEL));
        assert!(!text(&out.stderr).contains(PRIVATE_SENTINEL));
    }
}

#[test]
fn keys_publish_registers_this_machines_public_key_as_its_one_key() {
    let db = sqlited();
    let me = this_host();
    let home = home_with_pub("publish", "id_ed25519.pub", K_A);
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "publish"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains(K_A_FP), "{}", text(&out.stdout));
    assert_eq!(
        key_table(&db),
        vec![(
            me.clone(),
            K_A_FP.into(),
            key_body(K_A),
            Some("vec-a".into())
        )]
    );
    // a new key replaces this host's old one; another host's row is not touched
    put_key(&db, "zz-other", K_C_FP, K_C);
    std::fs::write(home.path().join(".ssh/id_ed25519.pub"), K_B).unwrap();
    let out2 = run_home(home.path(), &db.stub, &["fleet", "keys", "publish"]);
    assert_eq!(out2.status.code(), Some(0), "{}", text(&out2.stderr));
    assert_eq!(
        key_table(&db),
        vec![
            (
                me.clone(),
                K_B_FP.into(),
                key_body(K_B),
                Some("vec-b".into())
            ),
            (
                "zz-other".into(),
                K_C_FP.into(),
                key_body(K_C),
                Some("c".into())
            ),
        ]
    );
    // no ed25519 key: the ecdsa one
    std::fs::remove_file(home.path().join(".ssh/id_ed25519.pub")).unwrap();
    std::fs::write(home.path().join(".ssh/id_ecdsa.pub"), K_EC).unwrap();
    let out3 = run_home(home.path(), &db.stub, &["fleet", "keys", "publish"]);
    assert_eq!(out3.status.code(), Some(0), "{}", text(&out3.stderr));
    assert_eq!(key_table(&db)[0].1, K_EC_FP);
    // a file that is not a .pub is refused before it is read, the private key above all
    let before = key_table(&db);
    let private = home.path().join(".ssh/id_ed25519");
    let out4 = run_home(
        home.path(),
        &db.stub,
        &[
            "fleet",
            "keys",
            "publish",
            "--key",
            private.to_str().unwrap(),
        ],
    );
    assert_eq!(out4.status.code(), Some(1));
    assert!(
        text(&out4.stderr).contains(".pub"),
        "{}",
        text(&out4.stderr)
    );
    // no public key at all
    std::fs::remove_file(home.path().join(".ssh/id_ecdsa.pub")).unwrap();
    let out5 = run_home(home.path(), &db.stub, &["fleet", "keys", "publish"]);
    assert_eq!(out5.status.code(), Some(1));
    assert_eq!(key_table(&db), before);
    nothing_private(&db, &[&out, &out2, &out3, &out4, &out5]);
}

#[test]
fn keys_lists_every_key_with_how_it_stands_on_this_machine() {
    let db = sqlited();
    let me = this_host();
    let home = keys_home("list");
    put_key(&db, &me, K_A_FP, K_A);
    put_key(&db, "inst", K_C_FP, K_C);
    put_key(&db, "stranger", K_EC_FP, K_EC);
    put_key(&db, "trusty", K_B_FP, K_B);
    // a row whose fingerprint is not its key's
    put_key(&db, "forged", K_A_FP, K_EC);
    let out = run_home(
        home.path(),
        &db.stub,
        &["fleet", "keys", "trust", "trusty", K_B_FP],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let ssh = home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    let authorized = format!("from=\"10.0.0.0/8\" {} someone's copy\n", key_body(K_C));
    std::fs::write(ssh.join("authorized_keys"), &authorized).unwrap();
    let out = run_home(home.path(), &db.stub, &["fleet", "keys"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let listing = text(&out.stdout);
    let lines: Vec<String> = listing.lines().map(squeeze).collect();
    assert!(
        lines[0].starts_with("HOST FINGERPRINT COMMENT STATE"),
        "{listing}"
    );
    for (host, fp, state) in [
        (me.as_str(), K_A_FP, "self"),
        ("inst", K_C_FP, "installed"),
        ("stranger", K_EC_FP, "untrusted"),
        ("trusty", K_B_FP, "trusted"),
        ("forged", K_A_FP, "invalid"),
    ] {
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("{host} {fp} ")) && l.contains(state)),
            "{host} {state}: {listing}"
        );
    }
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 5, "{v}");
    let of = |host: &str| rows.iter().find(|r| r["host"] == host).unwrap();
    assert_eq!(of("trusty")["state"], "trusted");
    assert_eq!(of("trusty")["fingerprint"], K_B_FP);
    assert_eq!(of("trusty")["comment"], "c");
    assert_eq!(of("inst")["state"], "installed");
    assert_eq!(of(&me)["state"], "self");
    assert_eq!(of("forged")["state"], "invalid");
    assert!(
        of("forged")["reason"].as_str().unwrap().contains(K_EC_FP),
        "{v}"
    );
    // listing writes nothing
    assert_eq!(
        std::fs::read_to_string(ssh.join("authorized_keys")).unwrap(),
        authorized
    );
}

/// A row put straight on the keys table, every column as given.
fn put_raw_key(db: &Sqlited, host: &str, fingerprint: &str, key: &str, comment: &str) {
    exec(db, claudecat::fleet_keys::CREATE_KEYS_SQL);
    exec(
        db,
        &format!(
            "INSERT INTO claudecat_fleet_keys (host, fingerprint, key, comment, updated_at) VALUES ({}, {}, {}, {}, '2026-12-05T00:00:00Z')",
            sql_text(host),
            sql_text(fingerprint),
            sql_text(key),
            sql_text(comment)
        ),
    );
}

#[test]
fn keys_an_invalid_rows_key_is_never_printed_and_a_private_key_is_only_said_to_be_hidden() {
    let db = sqlited();
    let home = keys_home("list-hide");
    put_key(&db, "good", K_B_FP, K_B);
    // a row whose fingerprint is not its key's: its key text is not printed
    put_key(&db, "forged", K_A_FP, K_EC);
    // a private key put on the table by mistake, and one with its words in the comment
    let private = format!(
        "-----BEGIN OPENSSH PRIVATE KEY-----\n{PRIVATE_SENTINEL}\n-----END OPENSSH PRIVATE KEY-----"
    );
    put_raw_key(&db, "leaky", K_C_FP, &private, "mine");
    put_raw_key(
        &db,
        "leaky2",
        K_C_FP,
        &key_body(K_C),
        &format!("BEGIN PRIVATE KEY {PRIVATE_SENTINEL}"),
    );
    // and one with them in its updated_at, every other column fine
    exec(
        &db,
        &format!(
            "INSERT INTO claudecat_fleet_keys (host, fingerprint, key, comment, updated_at) VALUES ('leaky3', {}, {}, 'c', {})",
            sql_text(K_C_FP),
            sql_text(&key_body(K_C)),
            sql_text(&format!("BEGIN PRIVATE KEY {PRIVATE_SENTINEL}"))
        ),
    );
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = v.as_array().unwrap();
    let of = |host: &str| rows.iter().find(|r| r["host"] == host).unwrap();
    // a valid row: all of it
    assert_eq!(of("good")["key"], key_body(K_B));
    for host in ["forged", "leaky", "leaky2", "leaky3"] {
        let row = of(host);
        assert_eq!(row["state"], "invalid", "{row}");
        assert_eq!(
            sorted_keys(row),
            vec!["fingerprint", "host", "reason", "state"],
            "{row}"
        );
    }
    for host in ["leaky", "leaky2", "leaky3"] {
        assert_eq!(
            of(host)["reason"],
            "looks like a private key; hidden",
            "{v}"
        );
    }
    assert!(!said.contains(&key_body(K_EC)), "{said}");
    assert!(
        !said.contains(PRIVATE_SENTINEL) && !said.contains("BEGIN"),
        "{said}"
    );
    let out = run_home(home.path(), &db.stub, &["fleet", "keys"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let table = text(&out.stdout);
    for host in ["leaky ", "leaky2 ", "leaky3 "] {
        let line = table.lines().find(|l| l.starts_with(host)).unwrap();
        assert!(
            line.ends_with("invalid (looks like a private key; hidden)"),
            "{table}"
        );
    }
    assert!(
        !table.contains(PRIVATE_SENTINEL) && !table.contains("BEGIN"),
        "{table}"
    );
    nothing_private(&db, &[]);
}

#[test]
fn keys_trust_takes_only_the_fingerprint_of_the_tables_key_and_sync_appends_only_what_is_trusted() {
    let db = sqlited();
    let home = keys_home("trust-sync");
    let ssh = home.path().join(".ssh");
    let trusted = home.path().join("data/fleet-trusted-keys");
    put_key(&db, "a", K_A_FP, K_A);
    put_key(&db, "b", K_B_FP, K_B);
    put_key(&db, "forged", K_C_FP, K_EC);
    // nothing trusted: sync asks Turso nothing and writes nothing
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "sync"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(db.stub.requests.lock().unwrap().is_empty());
    assert!(!ssh.exists());
    // refused: another host's fingerprint, a forged row (by its column or by its key's own
    // fingerprint), a host not on the table
    for (host, fp) in [
        ("a", K_B_FP),
        ("forged", K_C_FP),
        ("forged", K_EC_FP),
        ("nosuch", K_A_FP),
        ("a", "SHA256:nonsense"),
    ] {
        let out = run_home(home.path(), &db.stub, &["fleet", "keys", "trust", host, fp]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{host} {fp}: {}",
            text(&out.stdout)
        );
        assert!(!trusted.exists(), "{host} {fp}");
    }
    let out = run_home(
        home.path(),
        &db.stub,
        &["fleet", "keys", "trust", "a", K_A_FP],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(file_mode(&trusted), 0o600);
    // a dry run says what it would add and writes nothing
    let out = run_home(
        home.path(),
        &db.stub,
        &["fleet", "keys", "sync", "--dry-run"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains(K_A_FP) && !said.contains(K_B_FP), "{said}");
    assert!(!ssh.exists());
    // sync: ~/.ssh 0700, authorized_keys 0600, a's key only
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "sync"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains(K_A_FP), "{}", text(&out.stdout));
    let file = ssh.join("authorized_keys");
    assert_eq!((file_mode(&ssh), file_mode(&file)), (0o700, 0o600));
    let line = format!("{} claudecat-fleet:a\n", key_body(K_A));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), line);
    // again: nothing more
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "sync"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), line);
}

#[test]
fn keys_sync_appends_after_every_line_there_and_changes_none_of_them() {
    let db = sqlited();
    let home = keys_home("sync-keep");
    let ssh = home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    let file = ssh.join("authorized_keys");
    // someone's own key, a restricted copy of b's key, and no newline at the end
    let before = format!(
        "# hand-made\n{K_C}\ncommand=\"/usr/bin/rsync --server\" {} backup only",
        key_body(K_B)
    );
    std::fs::write(&file, &before).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    put_key(&db, "a", K_A_FP, K_A);
    put_key(&db, "b", K_B_FP, K_B);
    for (host, fp) in [("a", K_A_FP), ("b", K_B_FP)] {
        let out = run_home(home.path(), &db.stub, &["fleet", "keys", "trust", host, fp]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    }
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "sync"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    // b's key is there already (restricted): an unrestricted copy is not added beside it
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{before}\n{} claudecat-fleet:a\n", key_body(K_A))
    );
    assert_eq!(file_mode(&file), 0o644);
}

#[test]
fn keys_a_replaced_key_is_not_trusted_and_untrust_deletes_no_line() {
    let db = sqlited();
    let home = keys_home("replace-untrust");
    let file = home.path().join(".ssh/authorized_keys");
    let trusted = home.path().join("data/fleet-trusted-keys");
    put_key(&db, "a", K_A_FP, K_A);
    let out = run_home(
        home.path(),
        &db.stub,
        &["fleet", "keys", "trust", "a", K_A_FP],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "sync"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let installed = std::fs::read_to_string(&file).unwrap();
    // a publishes a new key: the trust of the old one does not carry over
    exec(&db, "DELETE FROM claudecat_fleet_keys WHERE host = 'a'");
    put_key(&db, "a", K_B_FP, K_B);
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "sync"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(said.contains(K_B_FP) && said.contains("trust"), "{said}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), installed);
    let out = run_home(home.path(), &db.stub, &["fleet", "keys", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["state"], "untrusted", "{v}");
    // untrust: no Turso, no line removed, the line to remove by hand printed
    let asked = db.stub.requests.lock().unwrap().len();
    let out = run_home(
        home.path(),
        &db.stub,
        &["fleet", "keys", "untrust", "a", K_A_FP],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains(&format!("{} claudecat-fleet:a", key_body(K_A))),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(db.stub.requests.lock().unwrap().len(), asked);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), installed);
    assert!(!std::fs::read_to_string(&trusted).unwrap().contains(K_A_FP));
    assert_eq!(file_mode(&trusted), 0o600);
    let out = run_home(
        home.path(),
        &db.stub,
        &["fleet", "keys", "untrust", "a", K_A_FP],
    );
    assert_eq!(out.status.code(), Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_publishes_this_machines_key_and_syncs_the_trusted_ones_and_a_failure_is_one_warning() {
    let Some(tmux) = real_tmux() else {
        skip("tmux is not installed: ensure_publishes_this_machines_key_and_syncs_the_trusted_ones_and_a_failure_is_one_warning did not run");
        return;
    };
    let rig = Rig::named(&tmux, "ensure-keys");
    let _server = Server::guard(&rig);
    let ssh = rig.home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    std::fs::write(ssh.join("id_ed25519.pub"), format!("{K_A}\n")).unwrap();
    put_key(&rig.db, "peer", K_B_FP, K_B);
    let out = rig.binary(&["fleet", "keys", "trust", "peer", K_B_FP]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 0, "{said:?} {err}");
    assert!(!err.contains("warning"), "{err}");
    assert!(
        key_table(&rig.db)
            .iter()
            .any(|(h, fp, _, _)| *h == this_host() && fp == K_A_FP),
        "{:?}",
        key_table(&rig.db)
    );
    assert_eq!(
        std::fs::read_to_string(ssh.join("authorized_keys")).unwrap(),
        format!("{} claudecat-fleet:peer\n", key_body(K_B))
    );
    assert!(said.iter().any(|l| l.contains(K_B_FP)), "{said:?}");
    // no public key: one line of warning, and the exit code is what it was
    std::fs::remove_file(ssh.join("id_ed25519.pub")).unwrap();
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 0, "{said:?} {err}");
    let warnings: Vec<&str> = err.lines().filter(|l| l.contains("warning")).collect();
    assert_eq!(warnings.len(), 1, "{err}");
    assert!(warnings[0].contains("keys"), "{err}");
}

/// Says a test was skipped, on the real stderr: what the harness catches of a passing test is
/// never shown, and a skip must not pass in silence.
fn skip(why: &str) {
    let _ = writeln!(std::io::stderr(), "SKIP: {why}");
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_keeps_its_exit_code_of_3_whether_the_keys_step_succeeds_or_fails() {
    let Some(tmux) = real_tmux() else {
        skip("tmux is not installed: ensure_keeps_its_exit_code_of_3_whether_the_keys_step_succeeds_or_fails did not run");
        return;
    };
    let rig = Rig::named(&tmux, "ensure-keys-exit3");
    let _server = Server::start(&rig, "/bin/sh");
    let real = rig.path_of("real");
    std::fs::create_dir_all(&real).unwrap();
    // a claude in the row's directory in another session: running-elsewhere, exit 3
    rig.claude_in("other", &real, "claude");
    rig.row("mine", &real.to_string_lossy(), "claude");
    let ssh = rig.home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    std::fs::write(ssh.join("id_ed25519.pub"), format!("{K_A}\n")).unwrap();
    put_key(&rig.db, "peer", K_B_FP, K_B);
    let out = rig.binary(&["fleet", "keys", "trust", "peer", K_B_FP]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    // the keys step succeeds: published, synced, and the exit is still 3
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 3, "{said:?} {err}");
    assert_eq!(state_of(&line_of(&said, "mine")), "running-elsewhere");
    assert!(!err.contains("warning"), "{err}");
    assert!(
        key_table(&rig.db)
            .iter()
            .any(|(h, fp, _, _)| *h == this_host() && fp == K_A_FP),
        "{:?}",
        key_table(&rig.db)
    );
    assert_eq!(
        std::fs::read_to_string(ssh.join("authorized_keys")).unwrap(),
        format!("{} claudecat-fleet:peer\n", key_body(K_B))
    );
    // the keys step fails (no public key): one warning, and the exit is still 3
    std::fs::remove_file(ssh.join("id_ed25519.pub")).unwrap();
    let (code, said, err) = rig.ensure(&[]);
    assert_eq!(code, 3, "{said:?} {err}");
    let warnings: Vec<&str> = err.lines().filter(|l| l.contains("warning")).collect();
    assert_eq!(warnings.len(), 1, "{err}");
    assert!(warnings[0].contains("keys"), "{err}");
}

/// `cmd`, its output, and how long it took; it fails the test (killed, by its own pid) when it
/// has not ended within `secs`: a command that hangs must fail, not hang the run.
fn output_within(mut cmd: Command, secs: u64) -> (Output, std::time::Duration) {
    use std::process::Stdio;
    let started = std::time::Instant::now();
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > std::time::Duration::from_secs(secs) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{cmd:?} did not end within {secs} s");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let took = started.elapsed();
    (child.wait_with_output().unwrap(), took)
}

#[test]
fn keys_listing_reads_authorized_keys_only_as_a_real_file_and_never_waits_on_one() {
    let db = sqlited();
    let home = keys_home("list-unsafe");
    put_key(&db, "a", K_A_FP, K_A);
    let ssh = home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let file = ssh.join("authorized_keys");
    // a link to a file that has a's key: not read through, so a's key is not "installed"
    let elsewhere = home.path().join("elsewhere");
    std::fs::write(&elsewhere, format!("{K_A}\n")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    let list = |args: &[&str]| {
        let mut c = claudecat_command(home.path());
        c.args(args)
            .env("CLAUDECAT_FLEET_URL", &db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_DATA_DIR", home.path().join("data"))
            .env("CLAUDECAT_GATE_DIR", home.path().join("gate"))
            .env("HOME", home.path());
        output_within(c, 20).0
    };
    let out = list(&["fleet", "keys", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["state"], "untrusted", "{v}");
    assert!(
        text(&out.stderr).contains("symlink"),
        "{}",
        text(&out.stderr)
    );
    // a fifo: not waited on
    std::fs::remove_file(&file).unwrap();
    let c = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid C string
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let out = list(&["fleet", "keys"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("not a plain file"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn keys_listing_and_sync_refuse_an_authorized_keys_with_two_names_or_a_private_key_and_never_print_it(
) {
    use std::os::unix::fs::PermissionsExt;
    const SECRET: &str = "SECRETMATERIAL0123456789";
    let db = sqlited();
    let home = keys_home("list-private");
    put_key(&db, "a", K_A_FP, K_A);
    let ssh = home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = ssh.join("authorized_keys");
    let run = |args: &[&str]| {
        let mut c = claudecat_command(home.path());
        c.args(args)
            .env("CLAUDECAT_FLEET_URL", &db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_DATA_DIR", home.path().join("data"))
            .env("CLAUDECAT_GATE_DIR", home.path().join("gate"))
            .env("HOME", home.path());
        output_within(c, 20).0
    };
    // a second name of a private key
    let private = home.path().join("id_ed25519");
    let private_text = format!(
        "-----BEGIN OPENSSH PRIVATE KEY-----\n{SECRET}\n-----END OPENSSH PRIVATE KEY-----\n"
    );
    std::fs::write(&private, &private_text).unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::hard_link(&private, &file).unwrap();
    // a's key is trusted, so a sync has something to add
    let out = run(&["fleet", "keys", "trust", "a", K_A_FP]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let check = |why: &str, word: &str| {
        for (args, lists) in [
            (&["fleet", "keys"][..], true),
            (&["fleet", "keys", "--json"][..], true),
            (&["fleet", "keys", "sync", "--dry-run"][..], false),
            (&["fleet", "keys", "sync"][..], false),
        ] {
            let out = run(args);
            let (o, e) = (text(&out.stdout), text(&out.stderr));
            assert!(
                !o.contains(SECRET) && !e.contains(SECRET),
                "{why} {args:?}: {o}{e}"
            );
            assert!(e.contains(word), "{why} {args:?}: {e}");
            // the listing goes on without it; a sync is refused
            let code = if lists { Some(0) } else { Some(1) };
            assert_eq!(out.status.code(), code, "{why} {args:?}: {e}");
        }
    };
    check("hard link", "hard links");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), private_text);
    // one name, a private key inside
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, &private_text).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    check("private key", "private key");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), private_text);
}

#[cfg(target_os = "linux")]
#[test]
fn ensure_gives_up_on_a_held_trust_lock_within_its_time_with_one_warning_and_its_exit_code() {
    use std::os::unix::io::AsRawFd;
    let Some(tmux) = real_tmux() else {
        skip("tmux is not installed: ensure_gives_up_on_a_held_trust_lock_within_its_time_with_one_warning_and_its_exit_code did not run");
        return;
    };
    let rig = Rig::named(&tmux, "ensure-keys-lock");
    let _server = Server::guard(&rig);
    let ssh = rig.home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    std::fs::write(ssh.join("id_ed25519.pub"), format!("{K_A}\n")).unwrap();
    put_key(&rig.db, "peer", K_B_FP, K_B);
    let out = rig.binary(&["fleet", "keys", "trust", "peer", K_B_FP]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let ensure = || {
        let mut c = claudecat_command(rig.home.path());
        c.args(["fleet", "ensure"]);
        rig.env(&mut c);
        output_within(c, 90)
    };
    // how long an ensure takes here with the lock free
    let (out, free) = ensure();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("warning"),
        "{}",
        text(&out.stderr)
    );
    // the lock held by another process (this one): ensure waits 5 s, then gives up
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(rig.path_of("data/fleet-trusted-keys.lock"))
        .unwrap();
    // SAFETY: the descriptor is open
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let (out, took) = ensure();
    drop(lock);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let warnings: Vec<&str> = err.lines().filter(|l| l.contains("warning")).collect();
    assert_eq!(warnings.len(), 1, "{err}");
    assert!(
        warnings[0].contains("keys") && warnings[0].contains("lock"),
        "{err}"
    );
    assert!(
        took >= std::time::Duration::from_secs(5)
            && took < free + std::time::Duration::from_secs(15),
        "{took:?} (free: {free:?})"
    );
}

// ---- the aib names: `--group`, `--aib-alias`, the reminder and `restart-to-apply` -------------

#[test]
fn sessions_set_group_and_aliases_round_trip_clear_and_are_checked() {
    let db = sqlited();
    let (code, out, err) = set_in(&db, "nuc", "plain", &[]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !out.contains("group=") && !out.contains("aib_aliases="),
        "{out}"
    );
    let given = [
        "--group",
        "bsr",
        "--aib-alias",
        "mgpu",
        "--aib-alias",
        "NUC",
    ];
    let (code, out, err) = set_in(&db, "nuc", "zed", &given);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.trim()
            .ends_with("enabled=1 group=bsr aib_aliases=mgpu,NUC"),
        "{out}"
    );
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap().clone();
    assert_eq!(of("zed")["group"], "bsr");
    assert_eq!(of("zed")["aib_aliases"], json!(["mgpu", "NUC"]));
    assert_eq!(of("zed")["aib_name"], "zed,bsr,mgpu,NUC");
    // none given: no group is guessed from the session's name
    assert_eq!(of("plain")["group"], Value::Null);
    assert_eq!(of("plain")["aib_aliases"], json!([]));
    assert_eq!(of("plain")["aib_name"], "plain");
    let o = run(&db.stub, &["fleet", "sessions", "--wide"]);
    let lines: Vec<String> = text(&o.stdout)
        .lines()
        .skip(1) // the supervisor line above the table
        .map(squeeze)
        .collect();
    assert!(
        lines[0].contains("WAKE_ON GROUP ALIASES AIB_NAME EN"),
        "{}",
        lines[0]
    );
    assert!(lines[1].contains(" - - - plain 1 ok "), "{}", lines[1]);
    assert!(
        lines[2].contains(" - bsr mgpu,NUC zed,bsr,mgpu,NUC 1 ok "),
        "{}",
        lines[2]
    );
    // refused before anything is written
    let before = listed(&db.stub, &["fleet", "sessions", "--json"]);
    for (flag, said) in [
        ("--group=NUC", "group must be 1-32 of a-z 0-9 -"),
        ("--group=-x", "group must be 1-32 of a-z 0-9 -"),
        ("--group=", "group must be 1-32 of a-z 0-9 -"),
        ("--aib-alias=a,b", "aib-alias must be 1-32 of A-Z a-z 0-9 -"),
        ("--aib-alias=-x", "aib-alias must be 1-32 of A-Z a-z 0-9 -"),
    ] {
        let (code, out, err) = set_in(&db, "nuc", "zed", &[flag]);
        assert_eq!(code, 1, "{flag}: {out}");
        assert!(err.contains(said), "{flag}: {err}");
        assert!(out.is_empty(), "{flag}: {out}");
    }
    assert_eq!(listed(&db.stub, &["fleet", "sessions", "--json"]), before);
    // the row is replaced whole: a `set` without them clears both
    let (code, _, err) = set_in(&db, "nuc", "zed", &[]);
    assert_eq!(code, 0, "{err}");
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    let zed = v.iter().find(|r| r["session"] == "zed").unwrap();
    assert_eq!(
        (&zed["group"], &zed["aib_aliases"]),
        (&Value::Null, &json!([]))
    );
}

#[test]
fn sessions_set_reminds_once_of_a_row_saved_without_a_group_and_listings_do_not() {
    let db = sqlited();
    // the hint: once, on the `set` that saves the row without a group; a grouped row gets
    // none, and no listing repeats it
    for (host, session, extra, reminded) in [
        ("nuc", "bare", &[][..], true),
        ("nuc", "grouped", &["--group", "bsr"][..], false),
        ("nuc", "off", &["--disable"][..], true),
        ("gpu", "far", &["--aib-alias", "NUC"][..], true),
    ] {
        let (code, _, err) = set_in(&db, host, session, extra);
        assert_eq!(code, 0, "{err}");
        let hint = format!(
            "fleet sessions set: {host}/{session} has no group; give one with `claudecat fleet sessions set … --group <name>` (`set` replaces the whole row)"
        );
        assert_eq!(err.contains(&hint), reminded, "{host}/{session}: {err}");
        assert_eq!(err.matches("has no group").count(), usize::from(reminded));
    }
    for args in [
        &["fleet", "sessions"][..],
        &["fleet", "sessions", "--json"][..],
        &["fleet", "sessions", "--host", "nuc"][..],
    ] {
        let o = run(&db.stub, args);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        assert!(!text(&o.stdout).contains("has no group"));
        assert!(
            !text(&o.stderr).contains("has no group"),
            "a listing never repeats the hint: {}",
            text(&o.stderr)
        );
    }
}

/// The listing of this machine reads the running claude's environment (a fake /proc here) and
/// marks the row whose `AIB_NAME` is not what it would export. A pid whose start is not the
/// snapshot's recorded start (another process on it now), and one the snapshot recorded no
/// start for, are cannot tell: `null`, and no mark in the table's FLAG either.
#[cfg(target_os = "linux")]
#[test]
fn sessions_listing_marks_a_running_claude_that_needs_a_restart_for_its_aib_name() {
    use claudecat::fleet_ensure::DesiredSession;
    let db = sqlited();
    let me = claudecat::host::resolve_host().unwrap();
    // (session, pid, the start the snapshot recorded for that pid)
    let sessions: [(&str, u32, Option<u64>); 5] = [
        ("current", 101, Some(5000)),
        ("stale", 102, Some(5000)),
        ("hidden", 103, Some(5000)),
        ("reused", 104, Some(4000)),
        ("nostart", 105, None),
    ];
    for (session, _, _) in sessions {
        let (code, _, err) = set_in(&db, ".", session, &["--group", "g"]);
        assert_eq!(code, 0, "{err}");
    }
    let proc_root = tempfile::tempdir().unwrap();
    for (pid, environ) in [
        (101, Some("AIB_NAME=current,g\0")),
        (102, Some("AIB_NAME=the-machine\0")),
        (103, None),
        (104, Some("AIB_NAME=the-machine\0")),
        (105, Some("AIB_NAME=the-machine\0")),
    ] {
        let dir = proc_root.path().join(pid.to_string());
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("comm"), "claude\n").unwrap();
        // a `stat` whose field 22 is 5000, for every pid here
        let tail = format!("S 1 {pid} 0 0 0{}", " 0".repeat(13));
        std::fs::write(dir.join("stat"), format!("{pid} (claude) {tail} 5000 0\n")).unwrap();
        if let Some(environ) = environ {
            std::fs::write(dir.join("environ"), environ).unwrap();
        }
    }
    let desired = sessions
        .iter()
        .map(|(session, pid, pid_start)| DesiredSession {
            question: None,
            session: (*session).to_owned(),
            window: None,
            enabled: true,
            state: "ok".to_owned(),
            running: Some(true),
            pid: Some(*pid),
            pid_start: *pid_start,
            activity_at: None,
            session_id: None,
            health: None,
            health_unknown: None,
            wake: None,
            flag: None,
            variant: None,
            model: None,
            program: None,
        })
        .collect();
    push_snapshot(&db, &pushed_snapshot(now(), &me, 60, desired, vec![]));
    let vars = [(
        "CLAUDECAT_PROC_ROOT",
        Some(proc_root.path().to_str().unwrap()),
    )];
    let o = run_vars(&db.stub, &vars, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap();
    assert_eq!(of("current")["restart_to_apply"], json!(false));
    assert_eq!(of("stale")["restart_to_apply"], json!(true));
    assert_eq!(of("hidden")["restart_to_apply"], Value::Null);
    assert_eq!(
        of("reused")["restart_to_apply"],
        Value::Null,
        "a pid reused since the snapshot is not the claude the snapshot saw"
    );
    assert_eq!(
        of("nostart")["restart_to_apply"],
        Value::Null,
        "a snapshot that recorded no start tells nothing here"
    );
    // and in the table: FLAG carries the mark for `stale` alone
    let o = run_vars(&db.stub, &vars, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let table = text(&o.stdout);
    let flag_of = |session: &str| {
        table
            .lines()
            .map(squeeze)
            .find(|l| l.split_whitespace().nth(2) == Some(session))
            .unwrap_or_else(|| panic!("no line of {session}: {table}"))
    };
    assert!(
        flag_of("stale").contains("restart-to-apply"),
        "{}",
        flag_of("stale")
    );
    for session in ["current", "hidden", "reused", "nostart"] {
        assert!(
            !flag_of(session).contains("restart-to-apply"),
            "{}: {}",
            session,
            flag_of(session)
        );
    }
}

/// The sessions table before the aib columns, as that version made it (16 columns), and what
/// that version's `set` sends: its own columns only, set only those on a conflict. Copied, not
/// the program's constants: the point is what already-installed binaries do.
const CREATE16_SESSIONS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sessions_v2 (host TEXT NOT NULL, session TEXT NOT NULL, window TEXT, dir TEXT NOT NULL, name TEXT NOT NULL, start TEXT NOT NULL DEFAULT 'continue', launcher TEXT NOT NULL DEFAULT 'claude', args TEXT NOT NULL DEFAULT '[]', enabled INTEGER NOT NULL DEFAULT 1, updated_at TEXT NOT NULL, squad TEXT, flagship INTEGER NOT NULL DEFAULT 0, env TEXT NOT NULL DEFAULT '{}', nudge TEXT, notify TEXT, wake_on TEXT, PRIMARY KEY(host, session))";
const OLD16_UPSERT_SESSION_SQL: &str = "INSERT INTO claudecat_fleet_sessions_v2 (host, session, window, dir, name, start, launcher, args, enabled, updated_at, squad, flagship, env, nudge, notify, wake_on) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(host, session) DO UPDATE SET window = excluded.window, dir = excluded.dir, name = excluded.name, start = excluded.start, launcher = excluded.launcher, args = excluded.args, enabled = excluded.enabled, updated_at = excluded.updated_at, squad = excluded.squad, flagship = excluded.flagship, env = excluded.env, nudge = excluded.nudge, notify = excluded.notify, wake_on = excluded.wake_on";

#[test]
fn a_table_of_sixteen_columns_gains_the_aib_columns_and_keeps_its_rows() {
    let db = sqlited();
    exec(&db, CREATE16_SESSIONS_SQL);
    exec(
        &db,
        "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) VALUES \
         ('nuc', 'bsrnuc', '/srv/bsrnuc', 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')",
    );
    let before = session_columns(&db);
    assert_eq!(before.len(), 16, "{before:?}");
    assert!(!before.contains(&"group_name".to_owned()));
    assert!(!before.contains(&"aib_aliases".to_owned()));
    // reading the list adds the three columns, and the old row reads back as no group, no aliases
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    let columns = session_columns(&db);
    assert_eq!(columns.len(), 19, "{columns:?}");
    assert_eq!(
        &columns[16..],
        ["group_name", "aib_aliases", "on_demand"],
        "{columns:?}"
    );
    assert_eq!(v.len(), 1, "{v:?}");
    assert_eq!(v[0]["session"], "bsrnuc");
    assert_eq!(v[0]["group"], Value::Null);
    assert_eq!(v[0]["aib_aliases"], json!([]));
    assert_eq!(v[0]["aib_name"], "bsrnuc");
    assert_eq!(v[0]["state"], "ok");
}

#[test]
fn an_old_sixteen_column_upsert_leaves_the_group_and_aliases_alone() {
    let db = sqlited();
    let (code, _, err) = set_in(
        &db,
        "nuc",
        "bsrnuc",
        &[
            "--group",
            "bsr",
            "--aib-alias",
            "mgpu",
            "--aib-alias",
            "NUC",
        ],
    );
    assert_eq!(code, 0, "{err}");
    // another machine's pre-aib binary sets the same row (changing what it names), and adds one
    {
        let conn = db.conn.lock().unwrap();
        for (session, enabled) in [("bsrnuc", 0), ("other", 1)] {
            conn.execute(
                OLD16_UPSERT_SESSION_SQL,
                rusqlite::params![
                    "nuc",
                    session,
                    None::<String>,
                    format!("/srv/{session}-old"),
                    "n-old",
                    "new",
                    "claude",
                    "[]",
                    enabled,
                    "2026-12-05T00:00:00Z",
                    None::<String>,
                    0,
                    "{}",
                    None::<String>,
                    None::<String>,
                    None::<String>,
                ],
            )
            .unwrap();
        }
    }
    let v = listed(&db.stub, &["fleet", "sessions", "--json"]);
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap().clone();
    assert_eq!(of("bsrnuc")["group"], "bsr", "kept: {}", of("bsrnuc"));
    assert_eq!(of("bsrnuc")["aib_aliases"], json!(["mgpu", "NUC"]));
    assert_eq!(of("bsrnuc")["aib_name"], "bsrnuc,bsr,mgpu,NUC");
    assert_eq!(
        of("bsrnuc")["dir"],
        "/srv/bsrnuc-old",
        "what it names changed"
    );
    assert_eq!(of("bsrnuc")["enabled"], json!(false));
    assert_eq!(of("other")["group"], Value::Null);
    assert_eq!(of("other")["aib_aliases"], json!([]));
}

#[test]
fn fleet_sessions_shows_the_rows_own_env_aib_name_as_its_aib_name() {
    let db = sqlited();
    let (code, _, err) = set_in(
        &db,
        "nuc",
        "own",
        &[
            "--group",
            "bsr",
            "--aib-alias",
            "mgpu",
            "--env",
            "AIB_NAME=chosen,name",
        ],
    );
    assert_eq!(code, 0, "{err}");
    // on this machine the env key must be allowed for the row to be a row at all
    let home = home_with_allow(
        "launchers = [\"claude\"]\n[env]\nAIB_NAME = \"[A-Za-z,]+\"\n",
        0o600,
    );
    let o = run_home(home.path(), &db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let own = v.iter().find(|r| r["session"] == "own").unwrap();
    assert_eq!(own["state"], "ok", "{own}");
    assert_eq!(own["env"]["AIB_NAME"], "chosen,name");
    assert_eq!(
        own["aib_name"], "chosen,name",
        "its own --env AIB_NAME, not the generated one: {own}"
    );
    let o = run_home(home.path(), &db.stub, &["fleet", "sessions", "--wide"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let line = text(&o.stdout)
        .lines()
        .map(squeeze)
        .find(|l| l.split_whitespace().nth(2) == Some("own"))
        .unwrap();
    assert!(
        line.contains(" bsr mgpu chosen,name 1 ok "),
        "GROUP ALIASES AIB_NAME EN ROW: {line}"
    );
}

#[test]
fn an_invalid_row_gets_no_aib_name_and_no_group_reminder() {
    let db = sqlited();
    exec(&db, claudecat::fleet_sessions::CREATE_SESSIONS_SQL);
    // `badrow` breaks the dir rule, so it is invalid whatever its group (none here); `bare`
    // is a valid enabled row without a group, which is still reminded of
    for (session, dir) in [("badrow", "relative/x"), ("bare", "/srv/bare")] {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO claudecat_fleet_sessions_v2 (host, session, dir, name, start, launcher, args, enabled, updated_at) \
             VALUES ('nuc', ?, ?, 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')",
            rusqlite::params![session, dir],
        )
        .unwrap();
    }
    let o = run(&db.stub, &["fleet", "sessions", "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let v: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    let of = |session: &str| v.iter().find(|r| r["session"] == session).unwrap();
    assert_eq!(of("badrow")["state"], "invalid", "{}", of("badrow"));
    assert_eq!(
        of("badrow")["aib_name"],
        Value::Null,
        "an invalid row would export nothing: {}",
        of("badrow")
    );
    assert_eq!(of("bare")["state"], "ok", "{}", of("bare"));
    assert_eq!(of("bare")["aib_name"], "bare");
    let err = text(&o.stderr);
    let reminded: Vec<&str> = err.lines().filter(|l| l.contains("has no group")).collect();
    assert!(
        reminded.is_empty(),
        "a listing gives no group reminder, of a valid row or an invalid one: {err}"
    );
}

// ---- fleet coordinator (issue #13, first version) -------------------------------------------

/// `claudecat fleet coordinator <args>` against the stub: (exit code, stdout, stderr).
fn coord(db: &Sqlited, args: &[&str]) -> (i32, String, String) {
    let mut full = vec!["fleet", "coordinator"];
    full.extend_from_slice(args);
    let o = run(&db.stub, &full);
    (
        o.status.code().unwrap_or(-1),
        text(&o.stdout),
        text(&o.stderr),
    )
}

/// A flagship and a member of squad `bsr`, as `sessions set` writes them.
fn coord_squad(db: &Sqlited) {
    let (code, _, err) = set_in(
        db,
        "gpu",
        "main",
        &["--squad", "bsr", "--flagship", "--notify", "aib:board:gpu"],
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = set_in(db, "nuc", "alt", &["--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn coordinator_set_changes_the_backup_and_rejects_a_bad_one() {
    let db = sqlited();
    coord_squad(&db);
    let (code, _out, err) = coord(&db, &["set", "--squad", "bsr", "--backup", "bogus"]);
    assert_eq!(code, 1);
    assert!(err.contains("backup"), "{err}");
    let (code, _out, err) = coord(&db, &["set", "--squad", "bsr"]);
    assert_eq!(code, 2, "--backup is required: {err}");
    assert!(err.contains("--backup"), "{err}");
    let (code, out, err) = coord(&db, &["set", "--squad", "bsr", "--backup", "aib:board:gpu"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "squad bsr coordinator updated\n");
    let (code, out, err) = coord(&db, &["show", "--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("備援: aib:board:gpu"), "{out}");
    // an empty backup clears the stored one
    let (code, _out, err) = coord(&db, &["set", "--squad", "bsr", "--backup", ""]);
    assert_eq!(code, 0, "{err}");
    let backup: Option<String> = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT backup FROM claudecat_fleet_coordinators WHERE squad = 'bsr'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(backup, None);
}

/// Push a snapshot for `host` whose desired row for session `main` runs
/// `program` in front of its pane, with codex logged in as told.
fn push_program_snapshot(db: &Sqlited, host: &str, program: &str, codex_logged_in: bool) {
    exec(db, claudecat::fleet_store::CREATE_SQL);
    let mut snap = assemble(
        host,
        "linux",
        now(),
        Ok(json!({"load_1m": 0.5})),
        Some(vec![]),
    );
    snap.desired_sessions = Some(vec![claudecat::fleet_ensure::DesiredSession {
        question: None,
        session: "main".to_owned(),
        window: None,
        enabled: true,
        state: "missing".to_owned(),
        running: Some(false),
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
        program: Some(program.to_owned()),
    }]);
    snap.tools = Some(claudecat::fleet_tools::Tools {
        codex: Some(tool_info(Some("codex-cli 1"), Some(codex_logged_in), None)),
        turso: None,
        wrangler: None,
        cort: None,
        agy: None,
        claude: None,
    });
    let payload = serde_json::to_string(&snap).unwrap();
    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO claudecat_fleet (host, updated_at, payload) VALUES (?, ?, ?)",
            rusqlite::params![host, snap.collected_at, payload],
        )
        .unwrap();
}

#[test]
fn coordinator_show_flags_a_launcher_actual_mismatch() {
    let db = sqlited();
    coord_squad(&db);
    push_program_snapshot(&db, "gpu", "codex", true);
    let (code, out, err) = coord(&db, &["show", "--squad", "bsr"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("gpu/main"), "{out}");
    assert!(out.contains("不符"), "the mismatch is named: {out}");
    assert!(out.contains("codex"), "{out}");
    assert!(
        out.contains("可喚醒"),
        "a codex pane is wakeable now: {out}"
    );
    assert!(!out.contains("僅通知"), "{out}");
    let (code, out, err) = coord(&db, &["show", "--squad", "bsr", "--json"]);
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["wake_capability"], "board-wake", "{v}");
    assert_eq!(v["mismatch"], true, "{v}");
    assert_eq!(v["flagship"]["actual_program"], "codex", "{v}");
    assert_eq!(v["flagship"]["launcher"], "claude", "{v}");
    assert_eq!(v["backup"], Value::Null, "{v}");
    assert_eq!(v["flagship"]["backup"], "aib:board:gpu", "{v}");
}

#[test]
fn coordinator_transfer_swaps_the_flagship_alone() {
    let db = sqlited();
    coord_squad(&db);
    let (code, _out, err) = set_in(&db, "gpu", "off", &["--squad", "bsr", "--disable"]);
    assert_eq!(code, 0, "{err}");
    let before: (String, String, Option<String>, String) = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT dir, name, notify, updated_at FROM claudecat_fleet_sessions_v2 \
             WHERE host = 'nuc' AND session = 'alt'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    // a row outside the squad and a disabled row are both refused, changing nothing
    let (code, _out, _err) = coord(&db, &["transfer", "--squad", "bsr", "--to", "gpu/main"]);
    assert_eq!(
        code, 0,
        "transfer to the sitting flagship is a no-op, not an error"
    );
    let (code, _out, err) = coord(&db, &["transfer", "--squad", "bsr", "--to", "gpu/off"]);
    assert_eq!(code, 1, "disabled target refused: {err}");
    let (code, out, err) = coord(
        &db,
        &[
            "transfer",
            "--squad",
            "bsr",
            "--to",
            "nuc/alt",
            "--note",
            "handover note",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("transfer: flagship gpu/main -> nuc/alt\n"),
        "{out}"
    );
    assert!(out.contains("handover note"), "the note is echoed: {out}");
    let flagships: Vec<(String, String)> = {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT host, session FROM claudecat_fleet_sessions_v2 \
                 WHERE squad = 'bsr' AND flagship = 1",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(flagships, [("nuc".to_owned(), "alt".to_owned())]);
    // the surgical switch moved nothing else of the target row
    let after: (String, String, Option<String>, String) = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT dir, name, notify, updated_at FROM claudecat_fleet_sessions_v2 \
             WHERE host = 'nuc' AND session = 'alt'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(after, before, "no other column of the target row moved");
    // rerunning moves nothing
    let (code, out, err) = coord(&db, &["transfer", "--squad", "bsr", "--to", "nuc/alt"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "transfer: nuc/alt is already the flagship\n");
}

#[test]
fn cort_alone_is_known_and_keeps_both_skill_results() {
    use claudecat::fleet_tools::{
        cort::{Cort, Skill},
        Tools,
    };
    let db = sqlited();
    exec(&db, claudecat::fleet_store::CREATE_SQL);
    let skill = Skill {
        sha256: Some("a".repeat(64)),
        stamp_matches: true,
    };
    put_row_tools(
        &db,
        "aaa-tools",
        5,
        Some(Tools {
            codex: None,
            turso: None,
            wrangler: None,
            agy: None,
            claude: None,
            cort: Some(Cort {
                rollout: None,
                path: Some("/bin/cort".into()),
                version: Some("cort 0.1.0 (rust, d0711ad9)".into()),
                claude: skill.clone(),
                codex: Skill {
                    stamp_matches: false,
                    ..skill
                },
            }),
        }),
    );
    let out = run(&db.stub, &["fleet", "tools", "--host", "aaa-tools"]);
    assert!(out.status.success());
    let printed = text(&out.stdout);
    for expected in ["d0711ad9", "path=/bin/cort", "stamp=true", "stamp=false"] {
        assert!(printed.contains(expected), "{printed}");
    }
    let out = run(
        &db.stub,
        &["fleet", "tools", "--json", "--host", "aaa-tools"],
    );
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let cort = &rows[0]["tools"]["cort"];
    assert_eq!(cort["claude"]["stamp_matches"], true);
    assert_eq!(cort["codex"]["stamp_matches"], false);
    assert_eq!(cort["codex"]["sha256"], "a".repeat(64));
}

/// A cort lease is one project's and a flagship one squad's: a live coordinator on another host
/// is no reason to warn, and `cort role` is not even asked.
#[test]
fn flagship_advice_in_fleet_patrol_and_show_asks_no_cort_lease() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("nuc", "u@nuc");
    assert_eq!(code(&rig.assign(".", "nuc")), 0);
    let flagship = |extra: &[&str]| {
        let mut args = vec!["fleet", "sessions", "set", ".", "old", "--dir", "~/work"];
        args.extend_from_slice(&["--name", "old", "--squad", "bsr", "--flagship"]);
        args.extend_from_slice(extra);
        let set = rig.run(&args);
        assert_eq!(code(&set), 0, "{}", text(&set.stderr));
    };
    flagship(&[]);
    assert_eq!(set_in(&rig.db, "nuc", "bsrnuc", &["--squad", "bsr"]).0, 0);
    put_snapshot(&rig.db, &me);
    put_snapshot(&rig.db, "nuc");
    let bin = rig.path_of("bin/cort");
    let asked = rig.path_of("role-asked");
    write_program(
        &bin,
        &format!(
            r#"#!/bin/sh
if [ "$1" = afk ]; then echo '{{"afk":false}}'; exit 0; fi
if [ "$1" = role ]; then echo "$*" >> '{}'; fi
echo '{{"project_id":"p","holders":[{{"role":"coordinator","host":"nuc","session":"id","state":"live"}}]}}'
"#,
            asked.display()
        ),
    );
    let run = |args: &[&str]| {
        let o = rig
            .command(&rig.db.stub.url, args)
            .env("CORT_BIN", &bin)
            .output()
            .unwrap();
        assert_eq!(code(&o), 0, "{} {}", text(&o.stdout), text(&o.stderr));
        text(&o.stdout)
    };
    let show = &["fleet", "coordinator", "show", "--squad", "bsr"];
    let all = [&["fleet"][..], show, &["fleet", "patrol"]];
    // no patrol yet: it would start the session of an enabled row of this host
    for args in &all[..2] {
        let out = run(args);
        assert!(!out.contains("警示：小隊"), "{out}");
        assert!(!out.contains("cort 租約"), "{out}");
    }
    flagship(&["--disable"]);
    for args in all {
        let out = run(args);
        assert!(out.contains("已停用") && !out.contains("不一致"), "{out}");
        assert!(!out.contains("coordinator transfer"), "{out}");
    }
    let shown = run(&[show, &["--json"][..]].concat());
    let shown: Value = serde_json::from_str(&shown).unwrap();
    assert!(shown["flagship_warning"]
        .as_str()
        .unwrap()
        .contains("已停用"));
    assert!(shown.get("cort_lease").is_none());
    run(&[
        "fleet",
        "coordinator",
        "transfer",
        "--squad",
        "bsr",
        "--to",
        "nuc/bsrnuc",
    ]);
    assert!(!run(show).contains("警示：小隊"));
    exec(
        &rig.db,
        "UPDATE claudecat_fleet SET updated_at='2000-01-01T00:00:00Z' WHERE host='nuc'",
    );
    let out = run(show);
    assert!(
        out.contains("主機快照過期") && !out.contains("coordinator transfer"),
        "{out}"
    );
    assert!(!asked.exists(), "cort role was asked");
}

/// The flag of the lease check went with it: said as an unknown one, not taken and ignored.
#[test]
fn coordinator_show_has_no_cort_root() {
    let db = sqlited();
    coord_squad(&db);
    let (code, _, err) = coord(&db, &["show", "--squad", "bsr", "--cort-root", "x"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("--cort-root"), "{err}");
}

fn wrangler_inventory(path: &str) -> claudecat::fleet_tools::Tools {
    let mut tools = known_tools();
    let mut wrangler = tool_info(
        Some("4.85.0"),
        Some(false),
        Some("2020-01-02T03:04:05.123Z"),
    );
    wrangler.path = Some(path.into());
    tools.wrangler = Some(wrangler);
    tools
}

#[test]
fn wrangler_pin_preview_is_read_only_and_one_failed_host_does_not_block_another() {
    let rig = PatrolRig::new();
    for host in ["a", "b", "sleeping"] {
        rig.host(host, &format!("u@{host}"));
        put_row_tools(
            &rig.db,
            host,
            if host == "sleeping" { 999999 } else { 1 },
            Some(wrangler_inventory(
                "/home/u/.nvm/versions/node/v24.3.0/bin/wrangler",
            )),
        );
    }
    mark_asleep(&rig.db, "sleeping");
    put_row_tools(&rig.db, "mac", 1, Some(known_tools()));
    let ssh = rig.path_of("bin/upgrade-ssh");
    write_program(
        &ssh,
        r#"#!/bin/sh
echo "$*" >> "$HOME/upgrade-log"
case "$*" in
  *"u@a "*) echo 'SECRET-SSH-OUTPUT'; exit 255;;
  *"u@b ~/.cargo/bin/claudecat fleet tools apply-wrangler 4.123.4 "*) echo 'WRANGLER {"before":"4.85.0","after":"4.123.4","status":"verified"}';;
  *) exit 1;;
esac
"#,
    );
    let run = |args: &[&str]| {
        rig.command(&rig.db.stub.url, args)
            .env("CLAUDECAT_SSH_PROGRAM", &ssh)
            .output()
            .unwrap()
    };
    let upgrade = &["fleet", "tools", "upgrade", "wrangler"];
    assert_ne!(code(&run(upgrade)), 0);
    for bad in ["latest", "1.1.1;id", "1.1.1-rc", "04.0.0"] {
        assert_ne!(code(&run(&["fleet", "tools", "pin", "wrangler", bad])), 0);
    }
    assert_eq!(
        code(&run(&["fleet", "tools", "pin", "wrangler", "4.123.4"])),
        0
    );
    let o = run(&["fleet", "tools", "upgrade", "wrangler", "--dry-run"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(
        out.contains("target=4.123.4")
            && out.contains("pending-asleep")
            && out.contains("skipped-absent"),
        "{out}"
    );
    assert!(!rig.path_of("upgrade-log").exists());
    let o = run(upgrade);
    assert_eq!(code(&o), 1);
    let out = text(&o.stdout);
    assert!(
        out.contains("ssh-failed")
            && out.contains("after=4.123.4 verified")
            && out.contains("ok=1 skipped=2 failed=1"),
        "{out}"
    );
    assert!(!out.contains("SECRET"));
    assert_eq!(
        std::fs::read_to_string(rig.path_of("upgrade-log"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn wrangler_expiry_surfaces_in_tools_and_patrol_without_hiding_ensure_failures() {
    let rig = PatrolRig::new();
    rig.host(&this_host(), "u@me");
    rig.host("gpu", "u@gpu");
    put_row_tools(&rig.db, "gpu", 1, Some(wrangler_inventory("/x")));
    rig.session("gpu", "work", 1);
    let out = text(&rig.run(&["fleet", "tools"]).stdout);
    assert!(out.contains("gpu: Wrangler EXPIRED 2020-01-02"), "{out}");
    let json: Value =
        serde_json::from_slice(&rig.run(&["fleet", "tools", "--json"]).stdout).unwrap();
    assert!(json[0]["wrangler_attention"]
        .as_str()
        .unwrap()
        .contains("EXPIRED"));
    assert_eq!(code(&rig.assign(".", "gpu")), 0);
    let o = rig.run(&["fleet", "patrol"]);
    let out = text(&o.stdout);
    assert_eq!(code(&o), 0, "{out}");
    assert!(
        out.contains("gpu: attention") && out.contains("owner:") && out.contains("wrangler login"),
        "{out}"
    );
    assert_eq!(said_of(&rig.result(), "gpu").unwrap().0, json!("attention"));
    std::fs::write(rig.ssh.join("exit/u@gpu"), "1\n").unwrap();
    let o = rig.run(&["fleet", "patrol"]);
    assert_eq!(code(&o), 1);
    assert!(text(&o.stdout).contains("EXPIRED"));
    assert_ne!(said_of(&rig.result(), "gpu").unwrap().0, json!("attention"));
}

#[test]
fn an_unverified_wrangler_login_is_only_shown_and_an_invalid_one_is_patrols_attention() {
    use claudecat::fleet_tools::{LoginProbe, ProbeResult};
    let rig = PatrolRig::new();
    rig.host(&this_host(), "u@me");
    let row = |probe: Option<ProbeResult>| {
        let mut tools = wrangler_inventory("/x");
        let wrangler = tools.wrangler.as_mut().unwrap();
        wrangler.logged_in = Some(true);
        wrangler.login_probe = probe.map(|result| LoginProbe {
            at: "2026-02-03T04:05:06Z".into(),
            result,
        });
        tools
    };
    rig.host("gpu", "u@gpu");
    put_row_tools(&rig.db, "gpu", 1, Some(row(None)));
    rig.session("gpu", "work", 1);
    assert_eq!(code(&rig.assign(".", "gpu")), 0);
    let out = text(&rig.run(&["fleet", "tools"]).stdout);
    assert!(out.contains("gpu: Wrangler login unverified"), "{out}");
    let json: Value =
        serde_json::from_slice(&rig.run(&["fleet", "tools", "--json"]).stdout).unwrap();
    assert!(json[0]["wrangler_attention"].is_null(), "{json}");
    assert!(json[0]["wrangler_unverified"]
        .as_str()
        .unwrap()
        .contains("unverified"));
    let out = text(&rig.run(&["fleet", "patrol"]).stdout);
    assert!(!out.contains("Wrangler"), "{out}");
    assert_ne!(said_of(&rig.result(), "gpu").unwrap().0, json!("attention"));

    rig.db
        .conn
        .lock()
        .unwrap()
        .execute("DELETE FROM claudecat_fleet WHERE host = 'gpu'", [])
        .unwrap();
    put_row_tools(&rig.db, "gpu", 1, Some(row(Some(ProbeResult::Invalid))));
    let out = text(&rig.run(&["fleet", "tools"]).stdout);
    assert!(out.contains("gpu: Wrangler login INVALID"), "{out}");
    let json: Value =
        serde_json::from_slice(&rig.run(&["fleet", "tools", "--json"]).stdout).unwrap();
    assert!(json[0]["wrangler_attention"]
        .as_str()
        .unwrap()
        .contains("2026-02-03"));
    assert!(json[0]["wrangler_unverified"].is_null(), "{json}");
    let out = text(&rig.run(&["fleet", "patrol"]).stdout);
    assert!(
        out.contains("gpu: attention") && out.contains("wrangler login"),
        "{out}"
    );
}

#[test]
fn push_asks_an_expired_wrangler_login_once_and_tells_the_answer_without_the_email() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".wrangler/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("default.toml"),
        "refresh_token = \"SECRET-REFRESH\"\nexpiration_time = \"2020-01-02T03:04:05Z\"\n",
    )
    .unwrap();
    let bin = home.path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    write_program(
        &bin.join("wrangler"),
        "#!/bin/sh\n[ \"$1\" = --version ] && { echo 4.173.1; exit 0; }\n\
         echo x >> \"$HOME/whoami-calls\"\necho 'owner@example.com'\n\
         echo 'You are not authenticated. Please run `wrangler login`.'\n",
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let s = stub(vec![], 200);
    let push = || {
        claudecat_command(home.path())
            .args(["fleet", "push"])
            .env("CLAUDECAT_FLEET_URL", &s.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_DATA_DIR", home.path().join("data"))
            .env("CLAUDECAT_GATE_DIR", home.path().join("gate"))
            .env("CLAUDECAT_TEST_SEAMS", "1")
            .env("HOME", home.path())
            .env("PATH", &path)
            .output()
            .unwrap()
    };
    for _ in 0..2 {
        let o = push();
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        assert!(!text(&o.stdout).contains("example.com"));
        assert!(!text(&o.stderr).contains("example.com"));
    }
    let calls = std::fs::read_to_string(home.path().join("whoami-calls")).unwrap();
    assert_eq!(calls.lines().count(), 1);
    let reqs = s.requests.lock().unwrap();
    for req in reqs.iter() {
        let sent = req.1.to_string();
        assert!(!sent.contains("example.com") && !sent.contains("SECRET-REFRESH"));
    }
    let payload: Value = serde_json::from_str(
        reqs.last().unwrap().1["requests"][1]["stmt"]["args"][2]["value"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        payload["tools"]["wrangler"]["login_probe"]["result"],
        "invalid"
    );
}

#[test]
fn wrangler_local_upgrade_uses_matching_nvm_prefix_and_gate_and_is_idempotent() {
    use std::os::unix::fs::symlink;
    let rig = PatrolRig::new();
    let root = rig.path_of(".nvm/versions/node/v24.1.0");
    let bin = root.join("bin");
    let lib = root.join("lib/node_modules/wrangler/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&lib).unwrap();
    let program = bin.join("wrangler");
    let v = rig.path_of("current-version");
    std::fs::write(&v, "4.85.0\n").unwrap();
    write_program(
        &lib.join("wrangler.js"),
        "#!/bin/sh\n[ \"$*\" = --version ] || exit 2\ncat \"$HOME/current-version\"\n",
    );
    symlink("../lib/node_modules/wrangler/bin/wrangler.js", &program).unwrap();
    write_program(&bin.join("node"), "#!/bin/sh\nexit 1\n");
    write_program(
        &bin.join("npm"),
        r#"#!/bin/sh
echo "$*" >> "$HOME/npm-log"
echo 'npm-internal-secret'
# The installer resolves symlinks, including /var -> /private/var on macOS.
prefix=$(cd "$HOME/.nvm/versions/node/v24.1.0" && pwd -P) || exit 2
[ "$*" = "install --global --prefix $prefix --no-audit --no-fund --engine-strict wrangler@4.173.1" ] || exit 2
echo 4.173.1 > "$HOME/current-version"
"#,
    );
    put_row_tools(
        &rig.db,
        &this_host(),
        1,
        Some(wrangler_inventory(program.to_str().unwrap())),
    );
    let run = |minimum: &str| {
        let o = rig
            .command(
                &rig.db.stub.url,
                &[
                    "fleet", "tools", "upgrade", "wrangler", "--host", ".", "--to", "4.173.1",
                ],
            )
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("CLAUDECAT_MIN_AVAILABLE_MB", minimum)
            .env("CLAUDECAT_MAX_LOAD", "100000")
            .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
            .output()
            .unwrap();
        let out = format!("{} {}", text(&o.stdout), text(&o.stderr));
        assert!(!out.contains("npm-internal-secret"));
        (code(&o), out)
    };
    let log = rig.path_of("npm-log");
    let (rc, out) = run("999999999");
    assert!(rc == 1 && out.contains("gate-denied"), "{out}");
    assert!(!log.exists());
    let (rc, out) = run("1");
    assert!(rc == 0 && out.contains("after=4.173.1 verified"), "{out}");
    let (rc, out) = run("1");
    assert!(rc == 0 && out.contains("already-current"), "{out}");
    assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 1);
}

#[test]
fn manual_inbox_scopes_codex_and_keeps_two_disabled_sessions_separate() {
    let rig = PatrolRig::new();
    for session in ["alpha", "beta"] {
        let (rc, _, err) = set_in(
            &rig.db,
            &this_host(),
            session,
            &["--disable", "--group", "bsr", "--aib-alias", "thinkpad"],
        );
        assert_eq!(rc, 0, "{err}");
    }
    write_program(
        &rig.path_of("bin/llm4cc"),
        r#"#!/bin/sh
[ "$1 $2 $3" = "board pending --all-boards" ] || exit 8
[ -z "$AIB_NAME" ] || exit 9
if [ "$4" = --to-me ]; then echo '{"to":["thinkpad","Thinkpade15"]}'; exit; fi
[ "$4 $6 $8" = "--to --reader --json" ] || exit 10
[ "$5" = "$7,bsr,thinkpad,Thinkpade15" ] || exit 11
# One pending call per reader. #1 is broadcast, #2 is To: alpha,thinkpad-team.
echo "$7" >> "$HOME/readers"
case "$7" in
alpha) if [ -f "$HOME/alpha-read" ]; then echo '[]'; else echo '[1,2]'; fi;;
beta) echo '[1]';;
*) exit 12;;
esac
"#,
    );
    write_program(
        &rig.path_of("bin/codex"),
        "#!/bin/sh\necho \"$AIB_NAME $AIB_AUTHOR $*\"\n",
    );
    write_program(
        &rig.path_of("bin/tmux"),
        r#"#!/bin/sh
[ "$*" = "display-message -p -t %23 #{session_name}" ] || exit 3
echo beta
"#,
    );
    let pane = rig
        .command(&rig.db.stub.url, &["fleet", "inbox", "--codex"])
        .env("TMUX_PANE", "%23")
        .env_remove("AIB_NAME")
        .output()
        .unwrap();
    assert_eq!(code(&pane), 0, "{}", text(&pane.stderr));
    assert_eq!(
        text(&pane.stdout).trim(),
        "beta,bsr,thinkpad,Thinkpade15 beta"
    );
    let query = |name: &str, args: &[&str]| {
        let o = rig
            .command(&rig.db.stub.url, &["fleet", "inbox", "--session", name])
            .args(args)
            .env(
                "AIB_NAME",
                if name == "alpha" {
                    "thinkpad,beta"
                } else {
                    "thinkpad,alpha"
                },
            )
            .output()
            .unwrap();
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        assert!(text(&o.stderr).contains(&format!("missing={name},bsr,Thinkpade15")));
        assert!(text(&o.stderr).contains(&format!("--reader {name} --json")));
        text(&o.stdout).trim().to_owned()
    };
    assert_eq!(query("alpha", &["--json"]), "[1,2]");
    std::fs::write(rig.path_of("alpha-read"), "2").unwrap();
    assert_eq!(query("alpha", &["--json"]), "[]");
    assert_eq!(query("beta", &["--json"]), "[1]");
    assert_eq!(
        query("beta", &["--codex", "--", "resume"]),
        "beta,bsr,thinkpad,Thinkpade15 beta resume"
    );
    assert_eq!(
        std::fs::read_to_string(rig.path_of("readers")).unwrap(),
        "alpha\nalpha\nbeta\n"
    );
}

#[test]
fn manual_dispatch_patrol_follows_transfer_and_reserves_a_single_notice() {
    let rig = PatrolRig::new();
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    assert_eq!(code(&rig.assign(".", "gpu")), 0);
    for (host, session, opts) in [
        (
            "nuc",
            "leader",
            &["--squad", "bsr", "--flagship", "--wake-on", "aib:work:NUC"][..],
        ),
        (
            "gpu",
            "next",
            &["--squad", "bsr", "--wake-on", "aib:work:GPU"],
        ),
        (&me, "alpha", &["--squad", "bsr", "--disable"]),
        (&me, "beta", &["--squad", "bsr", "--disable"]),
        (&me, "gamma", &["--group", "project", "--disable"]),
    ] {
        let (rc, _, err) = set_in(&rig.db, host, session, opts);
        assert_eq!(rc, 0, "{err}");
    }
    let bin = rig.path_of("bin/llm4cc");
    write_program(
        &bin,
        r#"#!/bin/sh
case "$2" in
read)
[ "$6 $7 $8" = "--reader claudecat-dispatch --json" ] || exit 1
case "$4 $5" in
"--last 1") echo '{"board":"work","messages":[],"truncated":false}';;
"--since 0") cat "$HOME/page";;
"--since 5") cat "$HOME/replies";;
"--since 10") echo '{"board":"work","messages":[],"truncated":false}';;
*) exit 3;;
esac;;
pending) echo '{"boards":[{"board":"work","receipt":99}]}';;
post) echo "$*" >> "$HOME/posts";;
*) exit 4;;
esac
"#,
    );
    let patrol = |timeout: &str| {
        let o = rig
            .command(&rig.db.stub.url, &["fleet", "patrol"])
            .env("CLAUDECAT_LLM4CC", &bin)
            .env("CLAUDECAT_DISPATCH_TIMEOUT_SECS", timeout)
            .output()
            .unwrap();
        assert_eq!(code(&o), 0, "{} {}", text(&o.stdout), text(&o.stderr));
        assert!(
            !text(&o.stderr).contains("dispatch check"),
            "{}",
            text(&o.stderr)
        );
        text(&o.stderr)
    };
    patrol("1");
    let messages: Vec<_> = [
        ("boss", "To: alpha\nNUC 派工給 alpha（Codex）"),
        ("boss", "To: beta\n[dispatch] do it"),
        ("boss", "To: alpha\n派工：測試"),
        ("boss", "To: all\n[dispatch] everyone"),
        ("boss", "To: alpha\n公告 派工給大家"),
        ("beta", "To: boss\nRe #2\n收到"),
        ("boss", "Re #3\nTo: alpha\n取消"),
        ("beta", "Re #1\n已讀"),
        ("claudecat@patrol", "Re #1\nresponded"),
        ("boss", "To: gamma\n[dispatch] hi"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (author, body))| json!({"id":i+1,"author":author,"body":body,"created_at":1000}))
    .collect();
    std::fs::write(
        rig.path_of("page"),
        json!({"board":"work","messages":&messages[..5],"truncated":true}).to_string(),
    )
    .unwrap();
    patrol("1");
    assert!(!rig.path_of("posts").exists());
    std::fs::write(
        rig.path_of("replies"),
        json!({"board":"work","messages":&messages[5..],"truncated":false}).to_string(),
    )
    .unwrap();
    let err = patrol("9999999999");
    // gamma has no squad: said once, when the message is observed. The
    // announcement (#5) and the all-broadcast (#4) stay silent.
    assert_eq!(
        err.matches("dispatch work #10 session=gamma: no squad, overdue cannot be escalated")
            .count(),
        1,
        "{err}"
    );
    assert!(!err.contains("dispatch work #5"), "{err}");
    assert!(!err.contains("dispatch work #4"), "{err}");
    rig.db.conn.lock().unwrap().execute(
        "INSERT INTO claudecat_fleet_dispatch_delivery VALUES ('work','1',?,'alpha','responded')",
        [&me]).unwrap();
    assert!(!rig.path_of("posts").exists());
    // With no single enabled flagship the overdue job is kept, nobody is
    // notified, and patrol says so once this round.
    let (rc, _, err) = set_in(&rig.db, "nuc", "leader", &["--squad", "bsr", "--disable"]);
    assert_eq!(rc, 0, "{err}");
    let err = patrol("1");
    assert_eq!(
        err.matches(
            "dispatch overdue work #1 session=alpha: squad bsr has no single enabled flagship; kept, nobody notified"
        )
        .count(),
        1,
        "{err}"
    );
    assert!(!rig.path_of("posts").exists());
    let (rc, _, err) = set_in(
        &rig.db,
        "nuc",
        "leader",
        &["--squad", "bsr", "--flagship", "--wake-on", "aib:work:NUC"],
    );
    assert_eq!(rc, 0, "{err}");
    let (rc, _, err) = coord(&rig.db, &["transfer", "--squad", "bsr", "--to", "gpu/next"]);
    assert_eq!(rc, 0, "{err}");
    patrol("1");
    let err = patrol("1");
    assert!(
        !err.contains("no squad, overdue cannot be escalated"),
        "{err}"
    );
    assert!(!err.contains("has no single enabled flagship"), "{err}");
    let posts = std::fs::read_to_string(rig.path_of("posts")).unwrap();
    assert_eq!(posts.lines().count(), 1, "{posts}");
    assert!(
        posts.contains("board post work --to GPU")
            && posts.contains("work #1 收件名=alpha")
            && posts.contains("delivery=responded receipt=read"),
        "{posts}"
    );
}

#[test]
fn codex_access_uses_the_calling_accounts_codex_home_and_checks_identity() {
    let rig = PatrolRig::new();
    let dir = rig.path_of("custom home");
    std::fs::create_dir(&dir).unwrap();
    let config = dir.join("config.toml");
    let profile = dir.join("work.config.toml");
    let rule = "sandbox_mode='read-only'\n";
    std::fs::write(&profile, rule).unwrap();
    write_program(&rig.path_of("bin/codex"), "#!/bin/sh\nexit 5\n");
    let call = |args: &[&str]| {
        rig.command(&rig.db.stub.url, &["fleet", "codex-access"])
            .args(args)
            .env("CODEX_HOME", &dir)
            .output()
            .unwrap()
    };
    let status = call(&[]);
    assert!(
        text(&status.stdout).contains("profiles=review"),
        "{}",
        text(&status.stdout)
    );
    assert_ne!(code(&call(&["apply", "--expect", "other"])), 0);
    assert!(!config.exists());
    let applied = call(&["apply"]);
    assert_eq!(
        code(&applied),
        0,
        "{} {}",
        text(&applied.stdout),
        text(&applied.stderr)
    );
    assert!(text(&applied.stdout).contains("runtime=unverified"));
    assert!(!rig.path_of(".codex/config.toml").exists());
    assert!(text(&call(&["apply"]).stdout).contains("status=configured"));
    assert_eq!(code(&call(&["restore"])), 0);
    assert!(!config.exists());
    assert_eq!(std::fs::read_to_string(profile).unwrap(), rule);
}

#[test]
fn codex_access_fleet_rechecks_registration_and_skips_offline_hosts() {
    let rig = PatrolRig::new();
    rig.host("offline", "u@offline");
    rig.host("new", "u@new");
    put_snapshot(&rig.db, "new");
    let fake = rig.path_of("bin/ssh-access");
    write_program(
        &fake,
        r#"#!/bin/sh
echo "$*" >> "$HOME/contacted"
case "$*" in
*"u@new "*"fleet codex-access status --expect "*) echo 'CODEX_ACCESS {"host":"new","uid":502,"home":"/Users/me/.codex","outcome":"configured","profiles":false}';;
*) exit 255;;
esac
"#,
    );
    let call = || {
        rig.command(&rig.db.stub.url, &["fleet", "codex-access", "--all"])
            .env("CLAUDECAT_SSH_PROGRAM", &fake)
            .output()
            .unwrap()
    };
    let first = call();
    let out = text(&first.stdout);
    assert_eq!(code(&first), 1);
    assert!(
        out.contains("offline pending=offline-or-no-fresh-snapshot") && out.contains("new uid=502"),
        "{out} {}",
        text(&first.stderr)
    );
    assert!(!std::fs::read_to_string(rig.path_of("contacted"))
        .unwrap()
        .contains("u@offline"));
    put_snapshot(&rig.db, "offline");
    let next = call();
    assert!(text(&next.stdout).contains("offline pending=ssh-or-remote-command-failed"));
    assert!(std::fs::read_to_string(rig.path_of("contacted"))
        .unwrap()
        .contains("u@offline"));
}

/// Opt in on WSL without systemd. Read actual Windows wake facts, but use a
/// temporary HOME, an empty in-memory fleet and a private tmux socket.
/// The runtime lock itself is real so interactive and scheduled paths agree.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires systemd-less WSL with Windows interop"]
fn systemdless_wsl_round_records_windows_wake_and_finishes_real_ensure() {
    assert!(!std::path::Path::new("/run/systemd/system").is_dir());
    let db = sqlited();
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let data = dir.join("data");
    // Bind a private ephemeral port, then drop it to model an outage.
    // No changes to sshd, the real board, or the fleet's hosts table.
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    exec(&db, claudecat::fleet_sessions::CREATE_HOSTS_SQL);
    exec(&db,&format!("INSERT INTO claudecat_fleet_hosts (host,ssh,updated_at) VALUES ({},'u@jade:{}','2026-12-16T00:00:00Z')",sql_text(&this_host()),addr.port()));
    exec(&db, claudecat::fleet_settings::CREATE_SETTINGS_SQL);
    exec(&db,"INSERT INTO claudecat_fleet_settings VALUES ('patrol_notify','aib:fixture:watch','2026-12-16T00:00:00Z')");
    let board = dir.join("board-stub");
    write_program(
        &board,
        "#!/bin/sh\nif [ \"$2\" = post ]; then echo \"$*\" >> \"$HOME/posts\"; fi\n",
    );
    let cmd = |args: &[&str], xdg: Option<&str>| {
        let mut command = claudecat_command(dir);
        command
            .args(args)
            .env("HOME", dir)
            .env("CLAUDECAT_FLEET_URL", &db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "test-only")
            .env("CLAUDECAT_DATA_DIR", &data)
            .env("CLAUDECAT_GATE_DIR", dir.join("gate"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("CLAUDECAT_TEST_SEAMS", "1")
            .env_remove("CLAUDECAT_RUNTIME_ROOT")
            .env(
                "CLAUDECAT_TMUX_SOCKET_NAME",
                format!("claudecat-test-wsl-{}", std::process::id()),
            )
            .env("CLAUDECAT_LLM4CC", &board);
        if let Some(xdg) = xdg {
            command.env("XDG_RUNTIME_DIR", xdg);
        } else {
            command.env_remove("XDG_RUNTIME_DIR");
        }
        let result = command.output().unwrap();
        assert_eq!(
            code(&result),
            0,
            "{} {}",
            text(&result.stdout),
            text(&result.stderr)
        );
    };
    cmd(&["fleet", "ensure", "--dry-run"], None);
    cmd(
        &["fleet", "ensure", "--dry-run"],
        Some("/mnt/wslg/runtime-dir"),
    );
    assert!(!data.join(claudecat::fleet_ensure::STATE_FILE).exists());
    cmd(
        &["fleet", "wake-timer", "round"],
        Some("/mnt/wslg/runtime-dir"),
    );
    let posts = dir.join("posts");
    assert!(!posts.exists());
    drop(socket);
    for _ in 0..2 {
        cmd(&["fleet", "wake-timer", "round"], None);
    }
    let _recovered = std::net::TcpListener::bind(addr).unwrap();
    cmd(&["fleet", "wake-timer", "round"], None);
    let messages = std::fs::read_to_string(posts).unwrap();
    assert_eq!(messages.lines().count(), 2, "{messages}");
    assert!(messages
        .lines()
        .next()
        .unwrap()
        .contains("sudo service ssh start"));
    assert!(messages.lines().last().unwrap().contains("恢復監聽"));
    let rows: i64 = db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM claudecat_fleet_wake WHERE host=? AND recorded_at IS NOT NULL",
            [this_host()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    assert!(data.join(claudecat::fleet_ensure::CACHE_FILE).exists());
    let state: Value = serde_json::from_slice(
        &std::fs::read(data.join(claudecat::fleet_ensure::STATE_FILE)).unwrap(),
    )
    .unwrap();
    assert!(state["boot"].as_str().unwrap().starts_with("wsl-"));
    let history: Value =
        serde_json::from_slice(&std::fs::read(data.join("wake-history.json")).unwrap()).unwrap();
    assert_eq!(history[0]["transition"], "recovered");
    assert_eq!(history[0]["ensure"], 0);
    assert_eq!(history[1]["ssh"], "stopped");
    assert_eq!(history[2]["transition"], "lost");
    assert_eq!(history[3]["ssh"], "listening");
}

#[test]
fn ops_ssh_status_uses_registered_port_and_separates_notify_unit() {
    let rig = PatrolRig::new();
    rig.host("jade", "u@jade:2222");
    write_program(
        &rig.path_of("bin/ssh"),
        r#"#!/bin/sh
case "$*" in *"-p 2222 -- u@jade"*"sport = :2222"*) printf 'connected\nlistening\nrunning\n';; *) exit 255;; esac
"#,
    );
    let out = rig.run(&["fleet", "ssh", "status", "--host", "jade", "--json"]);
    assert_eq!(code(&out), 0, "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["listener"], "listening");
    assert_eq!(v["guard"], "running");
    assert_eq!(v["notify_unit"], "absent");
    write_program(&rig.path_of("bin/ssh"), "#!/bin/sh\nexit 255\n");
    let out = rig.run(&["fleet", "ssh", "status", "--host", "jade", "--json"]);
    assert_ne!(code(&out), 0);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["connected"], false);
    assert_eq!(v["listener"], "unknown");
}

#[test]
fn ops_rollout_requires_explicit_scope_and_full_sha_and_preview_makes_no_calls() {
    let rig = PatrolRig::new();
    rig.host("jade", "u@jade");
    let sha = "a".repeat(40);
    for bad in [
        vec!["--all", "--apply"],
        vec!["--all", "--sha", "-bad"],
        vec!["--apply", "--sha", &sha],
        vec!["--host", "jade", "--all"],
    ] {
        let mut args = vec!["fleet", "rollout"];
        args.extend(bad);
        assert_ne!(code(&rig.run(&args)), 0);
    }
    let out = rig.run(&["fleet", "rollout", "--all", "--sha", &sha, "--json"]);
    assert_eq!(code(&out), 0, "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["status"], "preview");
    assert!(rig.ssh_calls().is_empty());
}

/// The hosts are deployed side by side: each fake one ends only once the other has begun. One that
/// fails says its step and the build's last words, and does not stop the other.
#[test]
fn ops_rollout_deploys_the_hosts_side_by_side_and_says_why_one_failed() {
    let rig = PatrolRig::new();
    rig.host("jade", "u@jade");
    rig.host("onyx", "u@onyx");
    let sha = "a".repeat(40);
    write_program(
        &rig.path_of("bin/git"),
        &format!("#!/bin/sh\n[ \"$1\" = status ] || echo {sha}\n"),
    );
    write_program(
        &rig.path_of("bin/ssh"),
        &format!(
            r#"#!/bin/sh
case "$*" in *u@jade*) me=jade other=onyx;; *) me=onyx other=jade;; esac
: > "$HOME/began-$me"
n=0
until [ -e "$HOME/began-$other" ]; do
    n=$((n + 1)); [ $n -lt 200 ] || {{ echo STEP alone; exit 1; }}
    sleep 0.1
done
[ $me = jade ] || {{ echo VERIFIED {sha}; exit 0; }}
echo STEP gated-build
echo "SAID error: no space"
exit 101
"#
        ),
    );
    let out = rig.run(&["fleet", "rollout", "--all", "--sha", &sha, "--apply"]);
    assert_eq!(code(&out), 1, "{out:?}");
    let said = text(&out.stdout);
    let mut lines: Vec<&str> = said.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            format!("jade native {sha} failed: gated-build (exit status: 101): error: no space"),
            format!("onyx native {sha} failed: installed, snapshot not verified"),
        ]
    );
}

#[test]
fn ops_sudo_fixture_receives_exit_without_a_real_password_or_pane() {
    let rig = PatrolRig::new();
    rig.host(&this_host(), "u@local");
    let script = rig.path_of("reviewed 'script'");
    std::fs::write(&script, "exit 0\n").unwrap();
    // Replace both boundaries. Never invoke a system sudo, including in CI.
    write_program(
        &rig.path_of("bin/tmux"),
        r#"#!/bin/sh
[ "$1 $2 $3 $4" = "split-window -h -t %4" ] || exit 3
shift 4
exec "$@"
"#,
    );
    write_program(
        &rig.path_of("bin/sudo"),
        r#"#!/bin/sh
[ "$1 $2 $3" = "-k -- /bin/sh" ] || exit 4
echo called > "$HOME/receipt"
exit 13
"#,
    );
    let mut args = vec![
        "fleet",
        "sudo",
        "--script",
        script.to_str().unwrap(),
        "--pane",
        "%4",
        "--host",
        ".",
        "--dry-run",
    ];
    let o = rig.run(&args);
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(!rig.path_of("receipt").exists());
    args.pop();
    let o = rig.run(&args);
    assert_ne!(code(&o), 0);
    assert!(text(&o.stdout).contains("exit=13"), "{o:?}");
    assert!(rig.path_of("receipt").exists());
}

#[test]
fn ops_codex_upgrade_uses_resolved_nvm_not_the_first_npm_and_reports_verified_version() {
    use std::os::unix::fs::symlink;
    let rig = PatrolRig::new();
    let root = rig.path_of(".nvm/versions/node/v23.11.1");
    let bin = root.join("bin");
    let lib = root.join("lib/node_modules/@openai/codex/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&lib).unwrap();
    write_program(&lib.join("codex.js"),"#!/bin/sh\n[ \"$*\" = --version ] || exit 1\necho codex-cli \"$(cat \"$HOME/version\")\"\n");
    let program = bin.join("codex");
    symlink("../lib/node_modules/@openai/codex/bin/codex.js", &program).unwrap();
    write_program(&bin.join("node"), "#!/bin/sh\nexit 1\n");
    write_program(
        &bin.join("npm"),
        r#"#!/bin/sh
[ "$1 $2 $3" = "install --global --prefix" ] || exit 1
[ "$4" = "$(cd "$HOME/.nvm/versions/node/v23.11.1" && pwd -P)" ] || exit 2
[ "$8" = "@openai/codex@0.178.0" ] || exit 3
echo 0.178.0 > "$HOME/version"
echo installed >> "$HOME/npm-log"
"#,
    );
    std::fs::write(rig.path_of("version"), "0.177.4").unwrap();
    let mut tools = known_tools();
    let mut codex = tool_info(Some("codex-cli 0.177.4"), Some(true), None);
    codex.path = Some(program.to_str().unwrap().into());
    tools.codex = Some(codex);
    put_row_tools(&rig.db, &this_host(), 1, Some(tools));
    let run = || {
        rig.command(
            &rig.db.stub.url,
            &[
                "fleet", "tools", "upgrade", "codex", "--host", ".", "--to", "0.178.0",
            ],
        )
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .output()
        .unwrap()
    };
    let o = run();
    assert_eq!(code(&o), 0, "{o:?}");
    assert!(text(&o.stdout).contains("after=0.178.0 verified"));
    let o = run();
    assert!(text(&o.stdout).contains("already-current"), "{o:?}");
    assert_eq!(
        std::fs::read_to_string(rig.path_of("npm-log")).unwrap(),
        "installed\n"
    );
}

#[test]
fn ops_history_reports_selected_host_without_running_a_round() {
    let rig = PatrolRig::new();
    rig.host("jade", "u@jade");
    write_program(
        &rig.path_of("bin/ssh"),
        r#"#!/bin/sh
case "$*" in *"fleet wake-timer history --json --limit 1"*) echo '[{"started":"a","ended":"b","woke_at":null,"recorded":true,"ensure":0,"ssh":"listening","transition":"recovered"}]';; *) exit 1;; esac
"#,
    );
    let o = rig.run(&[
        "fleet",
        "wake-timer",
        "history",
        "--host",
        "jade",
        "--limit",
        "1",
        "--json",
    ]);
    assert_eq!(code(&o), 0, "{o:?}");
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v[0]["transition"], "recovered");
    assert_ne!(
        code(&rig.run(&["fleet", "wake-timer", "history", "--limit", "101"])),
        0
    );
}

#[test]
fn inbox_doctor_and_poll_are_read_only_on_the_board_and_redact_content() {
    let rig = PatrolRig::new();
    let (rc, _, err) = set_in(
        &rig.db,
        &this_host(),
        "alpha",
        &["--group", "project", "--wake-on", "aib:work:alpha"],
    );
    assert_eq!(rc, 0, "{err}");
    write_program(
        &rig.path_of("bin/tmux"),
        "#!/bin/sh\n[ \"$1\" = list-panes ] || touch \"$HOME/keys\"\nexit 1\n",
    );
    write_program(
        &rig.path_of("bin/llm4cc"),
        r#"#!/bin/sh
[ "$*" = "board pending work --to alpha,project --reader alpha --json" ] || exit 17
if [ -e "$HOME/fail" ]; then echo "permission denied PRIVATE" >&2; exit 3; fi
echo '{"reader":"alpha","to":["alpha","project"],"boards":[{"board":"work","no_receipt":false,"truncated":false,"receipt":20,"pending":[{"id":23,"body":"PRIVATE","created_at":1797476965770},{"id":23,"author":"PRIVATE"}]}]}'
"#,
    );
    let doctor = || {
        let out = rig
            .command(
                &rig.db.stub.url,
                &["fleet", "inbox", "doctor", "--session", "alpha", "--json"],
            )
            .env("AIB_NAME", "unrelated")
            .output()
            .unwrap();
        assert_eq!(code(&out), 0, "{}", text(&out.stderr));
        assert!(!text(&out.stdout).contains("PRIVATE"));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let d = doctor();
    assert_eq!(d["mode"], "ensure");
    assert_eq!(d["scope"]["reader"], "alpha");
    assert_eq!(d["missing_aliases"], json!(["alpha", "project"]));
    assert_eq!(d["boards"][0]["pending"].as_array().unwrap().len(), 1);
    let file = rig.path_of("data/inbox-watch-alpha.json");
    assert!(!file.exists());
    let poll = || rig.run(&["fleet", "inbox", "watch", "--session", "alpha", "--once"]);
    assert_eq!(code(&poll()), 0);
    assert_eq!(doctor()["watch"], "once");
    std::fs::write(rig.path_of("fail"), "").unwrap();
    assert_ne!(code(&poll()), 0);
    let state = std::fs::read_to_string(file).unwrap();
    assert!(!state.contains("PRIVATE"));
    let obs: Value = serde_json::from_str(&state).unwrap();
    assert_eq!(obs["error"], "permission-denied");
    assert_eq!(obs["boards"][0]["pending"][0]["id"], 23);
    assert_eq!(doctor()["watch"], "degraded");
    assert!(!rig.path_of("keys").exists());
    let o = rig.run(&["fleet", "inbox", "status", "--json"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let all: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(all[0]["unread"].is_null());
    assert!(all[0]["in_progress"].is_null());
    assert!(!text(&o.stdout).contains("PRIVATE"));
}

#[test]
fn inbox_fleet_observations_require_a_recent_matching_snapshot_and_no_sleep_mark() {
    let rig = PatrolRig::new();
    exec(&rig.db, claudecat::fleet_store::CREATE_SQL);
    mark_asleep(&rig.db, "sleeping");
    let at = now();
    for host in [
        "recent", "sleeping", "stale", "old", "missing", "changed", "partial",
    ] {
        let (rc, _, err) = set_in(&rig.db, host, "alpha", &["--group", "project"]);
        assert_eq!(rc, 0, "{err}");
        if host == "missing" {
            continue;
        }
        let mut snap = pushed_snapshot(
            at,
            host,
            if host == "stale" { 86400 } else { 0 },
            vec![],
            vec![],
        );
        if host != "old" {
            let registration: String = rig
                .db
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT updated_at FROM claudecat_fleet_sessions_v2 WHERE host=?1",
                    [host],
                    |r| r.get(0),
                )
                .unwrap();
            snap.inbox.insert("alpha".into(),serde_json::from_value(json!({
                "registration":if host=="changed"{"2020-01-01T00:00:00Z"}else{&registration},
                "board":"work","checked":at,"success":at,"deadline":at+180,"once":false,
                "target":"%7/codex","unread":2,"oldest":["work",{"id":7,"created_at":1797476965770_u64}],
                "truncated":host=="partial","no_receipt":false
            })).unwrap());
        }
        push_snapshot(&rig.db, &snap);
    }
    let o = rig.run(&["fleet", "inbox", "status", "--json"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let rows: Vec<Value> = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(rows.len(), 7);
    for r in rows {
        if r["host"] == "recent" {
            assert_eq!(r["unread"], 2, "{r}");
            assert_eq!(r["target"], "%7/codex");
        } else {
            assert!(r["unread"].is_null(), "{r}")
        }
    }
    assert!(!rig.ssh.join("calls").exists());
}

#[test]
fn inbox_service_management_is_scoped_and_manual_sessions_cannot_deliver() {
    let rig = PatrolRig::new();
    let (rc, _, err) = set_in(&rig.db, &this_host(), "alpha", &[]);
    assert_eq!(rc, 0, "{err}");
    for prog in ["systemd-run", "systemctl"] {
        write_program(
            &rig.path_of(&format!("bin/{prog}")),
            r#"#!/bin/sh
echo "$*" >> "$HOME/units"
[ "$2" != "is-active" ] || echo inactive
exit 0
"#,
        );
    }
    let run = |args: &[&str]| {
        rig.command(
            &rig.db.stub.url,
            &["fleet", "inbox", "watch", "--session", "alpha"],
        )
        .args(args)
        .output()
        .unwrap()
    };
    assert_ne!(code(&run(&["--start", "--deliver"])), 0);
    assert_ne!(code(&run(&["--stop", "--start"])), 0);
    assert!(!rig.path_of("units").exists());
    let started = run(&["--start", "--board", "work", "--interval", "15"]);
    assert_eq!(code(&started), 0, "{}", text(&started.stderr));
    let service = run(&["--status"]);
    assert_eq!(code(&service), 0);
    let state: Value = serde_json::from_slice(&service.stdout).unwrap();
    assert_eq!(state["running"], false);
    assert_eq!(state["service"], "inactive");
    assert_eq!(code(&run(&["--stop"])), 0);
    let calls = std::fs::read_to_string(rig.path_of("units")).unwrap();
    assert_eq!(calls.lines().count(), 3);
    let unit = state["unit"].as_str().unwrap();
    assert!(calls.lines().all(|line| line.contains(unit)));
    assert!(calls.contains(
        "fleet inbox watch --session alpha --interval 15 --max-backoff 600 --board work"
    ));
    assert!(!calls.contains("--deliver"));
    std::fs::create_dir_all(rig.path_of("data")).unwrap();
    let _guard = claudecat::fleet_ensure::take_lock(&rig.path_of("data/inbox-watch-alpha.lock"))
        .unwrap()
        .unwrap();
    assert_ne!(code(&run(&["--once"])), 0);
    assert_ne!(code(&run(&["--start"])), 0);
    let active: Value = serde_json::from_slice(&run(&["--status"]).stdout).unwrap();
    assert_eq!(active["running"], true);
}

/// A machine without systemd, as every Mac (#52), says so; it is not a service in doubt.
#[test]
fn inbox_service_says_a_machine_without_systemd_does_not_support_it() {
    let rig = PatrolRig::new();
    assert_eq!(set_in(&rig.db, &this_host(), "alpha", &[]).0, 0);
    std::fs::remove_file(rig.path_of("bin/systemctl")).unwrap();
    // a Mac asks this program for its name, and the PATH below has no other
    write_program(
        &rig.path_of("bin/hostname"),
        &format!("#!/bin/sh\necho '{}'\n", this_host()),
    );
    let run = |arg: &str| {
        rig.command(
            &rig.db.stub.url,
            &["fleet", "inbox", "watch", "--session", "alpha", arg],
        )
        .env("PATH", rig.path_of("bin"))
        .output()
        .unwrap()
    };
    let status = run("--status");
    assert_eq!(code(&status), 0, "{}", text(&status.stderr));
    let state: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(state["service"], "unsupported");
    assert!(text(&status.stderr).contains("not supported on this machine"));
    for arg in ["--start", "--stop"] {
        let refused = run(arg);
        assert_eq!(code(&refused), 1);
        assert!(text(&refused.stderr).contains("not supported on this machine"));
    }
}

/// `fleet project status` (#52): this machine read directly, the others over ssh, and nothing
/// that was not answered passes for the same.
#[test]
fn project_status_reads_every_machine_and_leaves_the_unreachable_unknown() {
    let rig = PatrolRig::new();
    let repo = rig.path_of("a/r");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-C"])
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        text(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["remote", "add", "origin", "https://github.com/o/r.git"]);
    git(&["commit", "-q", "--allow-empty", "-m", "one"]);
    let head = git(&["rev-parse", "HEAD"]);
    write_program(
        &rig.path_of("bin/ssh"),
        r#"#!/bin/sh
for last; do :; done
echo "$*" >> "$HOME/asked"
case "$*" in
*u@there*) echo '{"checkouts":[],"worktrees":0,"unreadable":[]}' ;;
*) exit 255 ;;
esac
"#,
    );
    let run = |args: &[&str]| {
        rig.command(&rig.db.stub.url, args)
            .current_dir(&repo)
            // no test asks GitHub
            .env("GIT_ALLOW_PROTOCOL", "none")
            .output()
            .unwrap()
    };
    for (host, ssh) in [("there", "u@there"), ("gone", "u@gone")] {
        let set = run(&["fleet", "hosts", "set", host, ssh]);
        assert_eq!(code(&set), 0, "{}", text(&set.stderr));
    }
    let out = run(&["fleet", "project", "status", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let told: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(told["project"], "github.com/o/r");
    assert_eq!(told["in_sync"], false);
    assert!(told["github_error"].is_string());
    let of = |host: &str| {
        let hosts = told["hosts"].as_array().unwrap();
        hosts.iter().find(|h| h["host"] == host).unwrap().clone()
    };
    let mine = of(&this_host());
    assert_eq!(mine["checkouts"][0]["commit"], head);
    assert_eq!(mine["checkouts"][0]["github"]["state"], "unknown");
    assert_eq!(of("there")["state"], "absent");
    assert_eq!(of("gone")["state"], "unknown");
    let asked = std::fs::read_to_string(rig.path_of("asked")).unwrap();
    assert_eq!(asked.lines().filter(|l| l.contains("--local")).count(), 2);

    let shown = text(&run(&["fleet", "project", "status"]).stdout).to_string();
    assert!(shown.contains("結論：有不明的，不能說一致"), "{shown}");
    // what the other machine runs is what this one answers
    let local = run(&[
        "fleet",
        "project",
        "status",
        "--local",
        "--project",
        "github.com/o/r",
        "--also",
        "~/a/r",
    ]);
    assert_eq!(code(&local), 0, "{}", text(&local.stderr));
    let local: Value = serde_json::from_slice(&local.stdout).unwrap();
    assert_eq!(local["checkouts"].as_array().unwrap().len(), 1);
    // no remote, nothing to compare
    git(&["remote", "remove", "origin"]);
    assert_eq!(code(&run(&["fleet", "project", "status"])), 1);
}

/// `fleet project account` (#65): a checkout goes by the account registered for it, whichever
/// one `gh` has active, and by git's own way of logging in.
#[test]
fn a_checkout_is_connected_to_its_registered_github_account() {
    let rig = PatrolRig::new();
    let real = on_path("git");
    // GitHub gives `amy/*` to amy alone and `bob/*` to bob alone; `bob` is the active account
    write_program(
        &rig.path_of("bin/git"),
        &format!(
            r#"#!/bin/sh
case "$*" in *ls-remote*) ;; *) exec {real} "$@" ;; esac
owner=$({real} -C "$2" remote get-url origin | cut -d/ -f4)
# a public one answers anybody
[ "$owner" = zoe ] && exit 0
# all that stands before `ls-remote --quiet origin HEAD`
n=$(($# - 4))
while [ $n -gt 0 ]; do a=$1; shift; set -- "$@" "$a"; n=$((n - 1)); done
shift 4
got=$(printf 'protocol=https\nhost=github.com\n\n' | {real} "$@" credential fill 2>/dev/null | sed -n 's/^password=//p')
[ "$got" = "S3CR3T-$owner" ]
"#
        ),
    );
    write_program(
        &rig.path_of("bin/gh"),
        r#"#!/bin/sh
echo "$*" >> "$HOME/gh-calls"
case "$*" in *git-credential*) ;; *) [ -z "${GH_CONFIG_DIR%%*/gh-amy}$GH_TOKEN" ] || exit 1 ;; esac
# the login of its own directory is dead
case "$GH_CONFIG_DIR $*" in
*"/gh-amy auth status --json hosts") echo '{"hosts":{"github.com":[{"state":"error","error":"HTTP 401: Bad credentials","active":true,"login":"Amy"}]}}'; exit ;;
esac
case "$*" in
"auth status --json hosts") echo '{"hosts":{"github.com":[{"state":"success","active":true,"login":"bob"},{"state":"success","active":false,"login":"Amy"},{"state":"error","error":"HTTP 401: Bad credentials","active":false,"login":"eve"}]}}' ;;
"auth token --hostname github.com --user Amy") echo S3CR3T-amy ;;
"auth token --hostname github.com --user bob") echo S3CR3T-bob ;;
"auth git-credential get") printf 'username=bob\npassword=S3CR3T-bob\n' ;;
*) exit 1 ;;
esac
"#,
    );
    let git = |dir: &str, args: &[&str]| {
        let out = Command::new(&real)
            .arg("-C")
            .arg(rig.path_of(dir))
            .args(args)
            .env("HOME", rig.home.path())
            .output()
            .unwrap();
        text(&out.stdout).trim().to_owned()
    };
    let global = "[credential \"https://github.com\"]\n\thelper = !gh auth git-credential\n";
    std::fs::write(rig.path_of(".gitconfig"), global).unwrap();
    for (dir, url) in [
        ("a/one", "https://github.com/amy/one.git"),
        ("a/two", "https://github.com/bob/two.git"),
        ("a/hand", "https://github.com/amy/hand.git"),
        ("a/wrong", "https://github.com/bob/wrong.git"),
        ("a/lost", "https://github.com/eve/lost.git"),
        ("a/ssh", "git@github.com:amy/ssh.git"),
        ("a/free", "https://github.com/zoe/free.git"),
        ("a/lab", "https://gitlab.com/amy/lab.git"),
        (".tool", "https://github.com/bob/tool.git"),
        ("a/plain", "https://github.com/amy/plain.git"),
        (
            "a/inline",
            "https://amy:S3CR3T-amy@github.com/amy/inline.git",
        ),
        ("a/public", "https://github.com/zoe/public.git"),
    ] {
        std::fs::create_dir_all(rig.path_of(dir)).unwrap();
        git(dir, &["init", "-q"]);
        git(dir, &["remote", "add", "origin", url]);
    }
    // outside the workspace directories, known by the session that works there
    let tool = rig.path_of(".tool").to_str().unwrap().to_owned();
    let row = [
        "fleet", "sessions", "set", ".", "tool", "--dir", &tool, "--name", "tool",
    ];
    let set = rig.command(&rig.db.stub.url, &row).output().unwrap();
    assert_eq!(code(&set), 0, "{}", text(&set.stderr));
    let key = "credential.https://github.com.helper";
    git("a/hand", &["config", "--add", key, "store"]);
    git("a/plain", &["config", "credential.helper", "store"]);
    let run = |args: &[&str]| {
        let out = rig
            .command(&rig.db.stub.url, &["fleet", "project", "account"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // neither of them is asked for the account's login
            .env("GH_TOKEN", "S3CR3T-other")
            .env("GH_CONFIG_DIR", rig.path_of("elsewhere"))
            .output()
            .unwrap();
        let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(!said.contains("S3CR3T"), "{said}");
        (code(&out), said)
    };
    for (scope, account) in [
        ("amy", "amy"),
        ("Bob", "bob"),
        ("bob/wrong", "amy"),
        ("eve", "eve"),
        ("zoe/public", "eve"),
    ] {
        assert_eq!(run(&["set", scope, account]).0, 0);
    }
    assert_eq!(run(&["set", "amy", "a;b"]).0, 2);
    let states = || {
        let (code, said) = run(&["status", "--json"]);
        assert_eq!(code, 0, "{said}");
        let told: Value = serde_json::from_str(&said).unwrap();
        let repos = told["hosts"][0]["repos"].as_array().unwrap();
        let of = |r: &Value| {
            let state = r["state"].as_str().unwrap().to_owned();
            (r["dir"].as_str().unwrap().to_owned(), state)
        };
        repos
            .iter()
            .map(of)
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = states();
    assert_eq!(before.len(), 11, "{before:?}");
    assert_eq!(before["~/.tool"], "not-connected");
    for (dir, state) in [
        ("~/a/one", "not-connected"),
        ("~/a/hand", "other"),
        ("~/a/plain", "other"),
        ("~/a/inline", "other"),
        ("~/a/ssh", "unreadable"),
        ("~/a/free", "unregistered"),
    ] {
        assert_eq!(before[dir], state, "{dir}");
    }
    // a preview writes nothing
    let (rc, said) = run(&["connect"]);
    assert_eq!(rc, 1, "{said}");
    assert!(said.contains("會接到 amy"), "{said}");
    assert_eq!(states(), before);
    let (rc, said) = run(&["connect", "--apply"]);
    assert_eq!(rc, 1, "{said}");
    assert!(
        said.contains("~/a/one（github.com/amy/one）：接好了，用 amy"),
        "{said}"
    );
    assert!(said.contains("用 Amy 讀不到這個 repo"), "{said}");
    assert!(said.contains("eve 在這台沒有可用的登入，沒有動"), "{said}");
    assert!(
        said.contains("--web && gh auth switch --hostname github.com --user "),
        "{said}"
    );
    let after = states();
    assert_eq!(after["~/a/one"], "ok");
    assert_eq!(after["~/a/two"], "ok");
    // what cannot be read by its account is put back; what others set is left
    assert_eq!(after["~/a/wrong"], "not-connected");
    assert_eq!(after["~/a/lost"], "no-login");
    assert_eq!(after["~/a/public"], "no-login");
    assert_eq!(after["~/a/plain"], "other");
    // without a login git stops there: the active account does not step in
    let one = rig.path_of("a/one/.git/config");
    let good = std::fs::read_to_string(&one).unwrap();
    let filled = || {
        let ask = r#"printf 'url=https://github.com/amy/one\n\n' | "$1" -C "$2" credential fill"#;
        let out = Command::new("/bin/sh")
            .args(["-c", ask, "sh", &real])
            .arg(rig.path_of("a/one"))
            .env("HOME", rig.home.path())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "false")
            .output()
            .unwrap();
        text(&out.stdout).to_owned()
    };
    assert!(filled().contains("username=Amy"));
    assert!(good.contains("--user Amy"), "{good}");
    std::fs::write(&one, good.replace("--user Amy", "--user eve")).unwrap();
    assert!(!filled().contains("username"));
    std::fs::write(&one, good).unwrap();
    assert_eq!(
        git("a/hand", &["config", "--local", "--get-all", key]),
        "store"
    );
    assert_eq!(
        std::fs::read_to_string(rig.path_of(".gitconfig")).unwrap(),
        global
    );
    // no token is kept, and no account was switched
    let kept = std::fs::read_to_string(rig.path_of("a/one/.git/config")).unwrap();
    assert!(!kept.contains("S3CR3T"), "{kept}");
    // again, by one directory: nothing left to do
    let (rc, said) = run(&[
        "connect",
        "--apply",
        "--dir",
        rig.path_of("a/one").to_str().unwrap(),
    ]);
    assert_eq!(rc, 0, "{said}");
    assert_eq!(said.trim(), "另有 1 個本來就沒有問題");
    // one that goes by a directory of its own is moved to the usual login only when asked
    std::fs::create_dir_all(rig.path_of(".config/gh-amy")).unwrap();
    std::fs::write(rig.path_of(".config/gh-amy/hosts.yml"), "").unwrap();
    let by_dir = format!(
        "!GH_CONFIG_DIR=\"$HOME/.config/gh-amy\" {} auth git-credential",
        rig.path_of("bin/gh").display()
    );
    git("a/hand", &["config", "--unset-all", key]);
    git("a/hand", &["config", "--add", key, ""]);
    git("a/hand", &["config", "--add", key, &by_dir]);
    assert_eq!(states()["~/a/hand"], "movable");
    let hand = rig.path_of("a/hand/.git/config");
    let was = std::fs::read(&hand).unwrap();
    assert!(run(&["connect", "--apply"]).1.contains("可改接"));
    run(&["connect", "--move"]);
    assert_eq!(std::fs::read(&hand).unwrap(), was);
    run(&["connect", "--move", "--apply"]);
    assert_eq!(states()["~/a/hand"], "ok");
    assert!(rig.path_of(".config/gh-amy/hosts.yml").exists());
    // the registration changed: what this connected is moved along
    run(&["clear", "bob/wrong"]);
    assert!(run(&["connect", "--apply"]).1.contains("~/a/wrong"));
    assert_eq!(states()["~/a/wrong"], "ok");
    let calls = std::fs::read_to_string(rig.path_of("gh-calls")).unwrap();
    assert!(!calls.contains("switch") && !calls.contains("login"));
}

/// #67: `gh` asks the keyring first, and without a session bus runs a `dbus-launch` that waits
/// for an X server that does not answer.
#[cfg(target_os = "linux")]
#[test]
fn a_connected_checkout_does_not_wait_for_a_bus_that_is_not_there() {
    let rig = PatrolRig::new();
    let real = on_path("git");
    write_program(
        &rig.path_of("bin/git"),
        &format!("#!/bin/sh\ncase \"$*\" in *ls-remote*) exit 0 ;; esac\nexec {real} \"$@\"\n"),
    );
    // of a user who has no `/run/user/UID`
    write_program(&rig.path_of("bin/id"), "#!/bin/sh\necho 4000000000\n");
    write_program(
        &rig.path_of("bin/dbus-launch"),
        "#!/bin/sh\necho x >> \"$HOME/launched\"\nexec sleep 60\n",
    );
    write_program(
        &rig.path_of("bin/gh"),
        r#"#!/bin/sh
[ -z "$DBUS_SESSION_BUS_ADDRESS" ] && dbus-launch
case "$DBUS_SESSION_BUS_ADDRESS $*" in
*" auth status --json hosts") echo '{"hosts":{"github.com":[{"state":"success","active":true,"login":"amy"}]}}' ;;
"unix:path=/keyring auth token"*) echo of-the-keyring ;;
*" auth token"*) echo of-the-file ;;
esac
"#,
    );
    let git = |args: &[&str]| {
        let mut run = Command::new(&real);
        run.arg("-C").arg(rig.path_of("a/one")).args(args);
        run.env("HOME", rig.home.path());
        assert!(run.output().unwrap().status.success(), "{args:?}");
    };
    std::fs::create_dir_all(rig.path_of("a/one")).unwrap();
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "https://github.com/amy/one.git"]);
    let run = |args: &[&str]| {
        let mut run = rig.command(&rig.db.stub.url, &["fleet", "project", "account"]);
        run.args(args).env("GIT_CONFIG_NOSYSTEM", "1");
        run.env_remove("DBUS_SESSION_BUS_ADDRESS");
        let out = run.output().unwrap();
        let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
        (code(&out), said)
    };
    assert_eq!(run(&["set", "amy", "amy"]).0, 0);
    let (rc, said) = run(&["connect", "--apply"]);
    assert_eq!(rc, 0, "{said}");
    let path = format!(
        "{}:{}",
        rig.path_of("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let ask = |bus: Option<&str>| {
        let words = r#"printf 'url=https://github.com/amy/one\n\n' | "$1" -C "$2" credential fill"#;
        let mut fill = Command::new("/bin/sh");
        fill.args(["-c", words, "sh", &real])
            .arg(rig.path_of("a/one"))
            .env("HOME", rig.home.path())
            .env("PATH", &path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "false")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .envs(bus.map(|b| ("DBUS_SESSION_BUS_ADDRESS", b)));
        let out = fill.output().unwrap();
        (text(&out.stdout).to_owned(), text(&out.stderr).to_owned())
    };
    assert!(ask(None).0.contains("password=of-the-file"));
    assert!(ask(Some("unix:path=/keyring"))
        .0
        .contains("password=of-the-keyring"));
    assert!(!rig.path_of("launched").exists());

    // one connected before is told of, and renewed even though git waits on it in vain
    let config = rig.path_of("a/one/.git/config");
    let gh = rig.path_of("bin/gh");
    let old = format!("!f() {{ test \"$1\" = get || return 0; t=$(env -u GH_CONFIG_DIR -u GH_TOKEN -u GITHUB_TOKEN '{}' auth token --hostname github.com --user amy) && test -n \"$t\" || {{ echo quit=1; return 0; }}; printf 'username=%s\\npassword=%s\\n' amy \"$t\"; }}; f", gh.display());
    let key = "credential.https://github.com.helper";
    git(&["config", "--replace-all", key, ""]);
    git(&["config", "--add", key, &old]);
    let was = std::fs::read(&config).unwrap();
    assert!(run(&["status"]).1.contains("有 1 個 repo 是舊版接的"));
    let (rc, said) = run(&["connect"]);
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains("會更新成新的寫法，照舊用 amy"), "{said}");
    assert_eq!(std::fs::read(&config).unwrap(), was);
    assert!(rig.path_of("launched").exists());
    let (rc, said) = run(&["connect", "--apply"]);
    assert_eq!(rc, 0, "{said}");
    std::fs::remove_file(rig.path_of("launched")).unwrap();
    let (rc, said) = run(&["status"]);
    assert_eq!(rc, 0, "{said}");
    assert!(!said.contains("舊版接的"), "{said}");
    assert!(!rig.path_of("launched").exists());

    // a `gh` that never answers does not hold git, and the reason is told
    write_program(&gh, "#!/bin/sh\nexec sleep 60\n");
    let begun = std::time::Instant::now();
    let (out, err) = ask(None);
    assert!(begun.elapsed().as_secs() < 30);
    assert!(!out.contains("password"), "{out}");
    assert!(err.contains("gh did not answer in 8 seconds"), "{err}");
}

/// A fake `llm4cc board` for the inbox-watch stream tests: a small board kept in
/// files under `$HOME/fakeboard`, implementing `pending` (latest 50 with no
/// receipt, 1000 with one) and `wait --no-receipt --cursor-file` (baseline on a
/// missing cursor file, at most 200 scanned per call, cursor advanced by the
/// caller on hits and by itself without). Every call is logged to
/// `$HOME/calls.log`; failure modes are flag files under `fakeboard/flags`.
const STREAM_FAKE: &str = r##"#!/usr/bin/env python3
import json,os,sys,time
H=os.environ["HOME"];S=os.path.join(H,"fakeboard");F=os.path.join(S,"flags")
def msgs():
 try:
  with open(os.path.join(S,"messages.json")) as f: return json.load(f)
 except Exception: return []
def recs():
 try:
  with open(os.path.join(S,"receipts.json")) as f: return json.load(f)
 except Exception: return {}
def flag(n): return os.path.exists(os.path.join(F,n))
def get(a,n): return a[a.index(n)+1] if n in a and a.index(n)+1<len(a) else ""
def tos(m):
 out=set()
 for line in m.get("body","").splitlines()[:3]:
  s=line.strip()
  if s.lower().startswith("to:"): out|={x.strip().lower() for x in s[3:].split(",") if x.strip()}
 return out
args=sys.argv[1:]
open(os.path.join(H,"calls.log"),"a").write(" ".join(args)+"\n")
if len(args)<2 or args[0]!="board": sys.exit(4)
to=[x.strip().lower() for x in get(args,"--to").split(",") if x.strip()]
def addressed(m,selfok): return bool(tos(m)&set(to)) or (selfok and m.get("author","").lower() in to)
def wcur(path,text):
 fd=os.open(path,os.O_WRONLY|os.O_CREAT|os.O_TRUNC,0o600);os.write(fd,text.encode());os.close(fd)
if args[1]=="pending":
 if flag("fail_pending") or flag("fail_all"): sys.exit(3)
 reader=get(args,"--reader");allr=recs().get(reader,{})
 boards=sorted({m["board"] for m in msgs()}) if "--all-boards" in args else [args[2]]
 out=[]
 for b in boards:
  rec=allr.get(b) if b in allr else None
  if "--all-boards" in args and rec is not None and rec>=max([m["id"] for m in msgs() if m["board"]==b],default=0): continue
  ms=sorted([m for m in msgs() if m["board"]==b and (rec is None or m["id"]>rec) and addressed(m,False)],key=lambda m:m["id"])
  lim=50 if rec is None else 1000;shown=(ms[-lim:] if rec is None else ms[:lim])
  out.append({"board":b,"receipt":rec,"no_receipt":rec is None,"truncated":len(ms)>len(shown),"pending":[{"id":m["id"],"author":m["author"],"body":m["body"],"created_at":m["created_at"]} for m in shown]})
 print(json.dumps({"reader":reader,"to":get(args,"--to").split(","),"boards":out,"failed":[]}));sys.exit(0)
if args[1]!="wait": sys.exit(4)
if flag("fail_wait_exit2"): sys.exit(2)
if flag("fail_wait_exit3") or flag("fail_all"): sys.exit(3)
if flag("bad_wait_json"): print("not-json");sys.exit(0)
if "--no-receipt" not in args:
 rs=recs();rs.setdefault(to[0],{}).update({m["board"]:m["id"] for m in msgs()})
 open(os.path.join(S,"receipts.json"),"w").write(json.dumps(rs))
cfile=get(args,"--cursor-file");timeout=int(get(args,"--timeout") or "1");selfok="--include-self" in args
def scan(b,cur):
 ms=sorted([m for m in msgs() if m["board"]==b and m["id"]>cur],key=lambda m:m["id"])
 sc=ms[:200];hits=[m for m in sc if addressed(m,selfok)]
 adv=sc[-1]["id"] if sc else cur
 return hits,adv,(hits[-1]["id"] if hits else adv),len(ms)>200
deadline=time.time()+timeout
if "--all-boards" not in args:
 b=args[2]
 if os.path.exists(cfile):
  try: cur=int(open(cfile).read().strip() or "0")
  except Exception: sys.exit(3)
 else:
  cur=max([m["id"] for m in msgs() if m["board"]==b],default=0);wcur(cfile,f"{cur}\n")
  open(os.path.join(H,"calls.log"),"a").write(f"wait-baseline {b} {cur}\n")
  if flag("race"):
   os.remove(os.path.join(F,"race"));ms=msgs();ms.append({"board":b,"id":cur+1,"author":"boss","body":f"To: {to[0]}\nrace-after-baseline","created_at":1797476965770+cur});json.dump(ms,open(os.path.join(S,"messages.json"),"w"))
 while True:
  hits,adv,printed,trunc=scan(b,cur)
  if hits or timeout<=1 or time.time()>=deadline: break
  time.sleep(0.05)
 if hits: print(json.dumps({"board":b,"cursor":printed,"messages":hits,"timed_out":False,"truncated":trunc}));sys.exit(0)
 wcur(cfile,f"{adv}\n");print(json.dumps({"board":b,"cursor":adv,"messages":[],"timed_out":True,"truncated":trunc}));sys.exit(124)
curs={}
if os.path.exists(cfile):
 try:
  for line in open(cfile):
   p=line.split()
   if len(p)==2: curs[p[0]]=int(p[1])
 except Exception: sys.exit(3)
else:
 curs={b:max(m["id"] for m in msgs() if m["board"]==b) for b in {m["board"] for m in msgs()}}
 wcur(cfile,"".join(f"{b} {i}\n" for b,i in curs.items()))
boards=sorted({m["board"] for m in msgs()})
while True:
 res={b:scan(b,curs.get(b,0)) for b in boards}
 if any(v[0] for v in res.values()) or timeout<=1 or time.time()>=deadline: break
 time.sleep(0.05)
hits=[m for b in boards for m in res[b][0]]
if hits: print(json.dumps({"boards":boards,"cursors":{b:res[b][2] for b in boards},"hits":hits,"timed_out":False,"truncated_boards":[b for b in boards if res[b][3]]}));sys.exit(0)
wcur(cfile,"".join(f"{b} {res[b][2]}\n" for b in boards))
print(json.dumps({"boards":boards,"cursors":{b:res[b][2] for b in boards},"hits":[],"timed_out":True,"truncated_boards":[b for b in boards if res[b][3]]}));sys.exit(124)
"##;

fn stream_install(rig: &PatrolRig) {
    write_program(&rig.path_of("fake_llm4cc.py"), STREAM_FAKE);
    write_program(
        &rig.path_of("bin/llm4cc"),
        "#!/bin/sh\nexec python3 \"$HOME/fake_llm4cc.py\" \"$@\"\n",
    );
    std::fs::create_dir_all(rig.path_of("fakeboard/flags")).unwrap();
    std::fs::write(rig.path_of("fakeboard/messages.json"), "[]").unwrap();
    std::fs::write(rig.path_of("fakeboard/receipts.json"), "{}").unwrap();
}
fn stream_register(rig: &PatrolRig, wake_on: bool) {
    let opts: &[&str] = if wake_on {
        &["--group", "project", "--wake-on", "aib:work:alpha"]
    } else {
        &["--group", "project"]
    };
    let (rc, _, err) = set_in(&rig.db, &this_host(), "alpha", opts);
    assert_eq!(rc, 0, "{err}");
}
fn stream_msg(rig: &PatrolRig, board: &str, id: u64, author: &str, body: &str) {
    let path = rig.path_of("fakeboard/messages.json");
    let mut all: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    all.as_array_mut().unwrap().push(json!({
        "board":board,"id":id,"author":author,"body":body,
        "created_at":1797476965770_u64 + id
    }));
    std::fs::write(&path, all.to_string()).unwrap();
}
fn stream_receipt(rig: &PatrolRig, reader: &str, board: &str, receipt: Option<u64>) {
    let path = rig.path_of("fakeboard/receipts.json");
    let mut all: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    match receipt {
        Some(r) => all[reader][board] = json!(r),
        None => {
            if let Some(per) = all.get_mut(reader).and_then(Value::as_object_mut) {
                per.remove(board);
            }
        }
    }
    std::fs::write(&path, all.to_string()).unwrap();
}
fn stream_flag(rig: &PatrolRig, name: &str, on: bool) {
    let path = rig.path_of(&format!("fakeboard/flags/{name}"));
    if on {
        std::fs::write(&path, "").unwrap();
    } else {
        let _ = std::fs::remove_file(&path);
    }
}
fn stream_calls(rig: &PatrolRig) -> String {
    std::fs::read_to_string(rig.path_of("calls.log")).unwrap_or_default()
}
fn stream_obs(rig: &PatrolRig, session: &str) -> Value {
    let path = rig.path_of(&format!("data/inbox-watch-{session}.json"));
    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
}
fn stream_ids(rig: &PatrolRig, session: &str, board: &str) -> Vec<u64> {
    let obs = stream_obs(rig, session);
    let boards = obs["boards"].as_array().expect("observation boards");
    let board = boards
        .iter()
        .find(|b| b["board"] == board)
        .unwrap_or_else(|| panic!("no board {board} in {obs}"));
    board["pending"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_u64().unwrap())
        .collect()
}
fn stream_cursors(rig: &PatrolRig, session: &str) -> Vec<std::path::PathBuf> {
    let prefix = format!("inbox-watch-{session}-");
    let mut out: Vec<_> = std::fs::read_dir(rig.path_of("data"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            n.starts_with(&prefix) && n.ends_with(".cursor")
        })
        .collect();
    out.sort();
    out
}
fn stream_cursor_text(rig: &PatrolRig, session: &str) -> String {
    let files = stream_cursors(rig, session);
    assert_eq!(files.len(), 1, "cursor files: {files:?}");
    std::fs::read_to_string(&files[0]).unwrap()
}
fn stream_once(rig: &PatrolRig, session: &str, extra: &[&str]) -> Output {
    let mut args = vec!["fleet", "inbox", "watch", "--session", session, "--once"];
    args.extend(extra);
    rig.run(&args)
}

#[test]
fn inbox_watch_first_start_writes_baseline_before_pending_and_keeps_backlog() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    for id in 1..=3 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nbacklog");
    }
    // Arrives after the baseline is written but before anything is read: the
    // fake appends it inside its first wait, right after writing the baseline.
    stream_flag(&rig, "race", true);
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let calls = stream_calls(&rig);
    let wait_at = calls.find("board wait work").expect(&calls);
    let baseline_at = calls.find("wait-baseline work 3").expect(&calls);
    let pending_at = calls.find("board pending work").expect(&calls);
    assert!(wait_at < baseline_at && baseline_at < pending_at, "{calls}");
    assert_eq!(stream_cursor_text(&rig, "alpha"), "4\n");
    // Unread backlog from pending (and the race hit from the stream) is kept.
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1, 2, 3, 4]);
    assert_eq!(stream_obs(&rig, "alpha")["stream"], "ok");
}

#[test]
fn inbox_watch_restart_after_persist_before_cursor_commit_stores_hit_once() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    // no receipt: the stored ids are kept and merged, pending does not replace them
    for id in 1..=3 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nbacklog");
    }
    // the first round puts its new cursor back before the oldest, the second reads from there
    for at in ["0\n", "3\n"] {
        assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
        assert_eq!(stream_cursor_text(&rig, "alpha"), at);
    }
    stream_msg(&rig, "work", 4, "boss", "To: alpha\nnew");
    // The state a kill between "persisted" and "cursor committed" leaves: the
    // hit is already in the observation, the cursor still points before it.
    let obs_path = rig.path_of("data/inbox-watch-alpha.json");
    let mut obs: Value = serde_json::from_slice(&std::fs::read(&obs_path).unwrap()).unwrap();
    obs["boards"][0]["pending"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":4,"created_at":1797476965774_u64}));
    std::fs::write(&obs_path, obs.to_string()).unwrap();
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let ids = stream_ids(&rig, "alpha", "work");
    assert_eq!(ids, [1, 2, 3, 4]);
    assert_eq!(ids.iter().filter(|&&id| id == 4).count(), 1);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "4\n");
}

#[test]
fn inbox_watch_persist_failure_leaves_cursor_unchanged() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    for id in 1..=3 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nbacklog");
    }
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "3\n");
    stream_msg(&rig, "work", 4, "boss", "To: alpha\nnew");
    // The observation path is a directory: persisting the catch-up page fails,
    // so the cursor must not be committed past the hit.
    let obs_path = rig.path_of("data/inbox-watch-alpha.json");
    std::fs::remove_file(&obs_path).unwrap();
    std::fs::create_dir(&obs_path).unwrap();
    let out = stream_once(&rig, "alpha", &[]);
    assert_ne!(code(&out), 0);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "3\n");
    std::fs::remove_dir(&obs_path).unwrap();
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1, 2, 3, 4]);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "4\n");
}

#[test]
fn inbox_watch_disconnect_keeps_ids_and_recovers_the_gap() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    for id in 1..=2 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nbacklog");
    }
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    for id in 3..=4 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\ngap");
    }
    stream_flag(&rig, "fail_all", true);
    let out = stream_once(&rig, "alpha", &[]);
    assert_ne!(code(&out), 0, "{}", text(&out.stdout));
    let obs = stream_obs(&rig, "alpha");
    assert_eq!(obs["stream"], "unavailable");
    assert_eq!(obs["error"], "pending-unavailable");
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1, 2]);
    stream_flag(&rig, "fail_all", false);
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(stream_obs(&rig, "alpha")["stream"], "ok");
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1, 2, 3, 4]);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "4\n");
}

#[test]
fn inbox_watch_long_sleep_no_receipt_board_loses_nothing_over_pages() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    // No receipt for alpha on work: pending shows only the latest 50.
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "0\n");
    for id in 1..=250 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nflood");
    }
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let obs = serde_json::from_slice::<Value>(&out.stdout).unwrap();
    assert_eq!(obs["stream"], "ok");
    let ids = stream_ids(&rig, "alpha", "work");
    assert_eq!(ids, (1..=250).collect::<Vec<u64>>());
    assert_eq!(stream_cursor_text(&rig, "alpha"), "250\n");
    let waits = stream_calls(&rig)
        .lines()
        .filter(|l| l.starts_with("board wait work"))
        .count();
    // Baseline round (1) plus catch-up pages of at most 200 scanned:
    // 200 + 50 hits, then a quiet poll.
    assert!(waits >= 4, "wait calls: {waits}");
}

#[test]
fn inbox_watch_board_added_under_all_boards_starts_from_its_first_message() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, false);
    stream_receipt(&rig, "alpha", "work", Some(0));
    // no receipt on the new board: pending shows its latest 50 only
    for id in 1..=2 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nbacklog");
    }
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    stream_msg(&rig, "work", 3, "boss", "To: alpha\nnew");
    for id in 1..=60 {
        stream_msg(&rig, "newboard", id, "boss", "To: alpha\nfirst");
    }
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert_eq!(stream_obs(&rig, "alpha")["stream"], "ok");
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1, 2, 3]);
    assert_eq!(
        stream_ids(&rig, "alpha", "newboard"),
        (1..=60).collect::<Vec<u64>>()
    );
    let cursor = stream_cursor_text(&rig, "alpha");
    assert!(cursor.contains("work 3"), "{cursor}");
    assert!(cursor.contains("newboard 60"), "{cursor}");
}

#[test]
fn inbox_watch_old_llm4cc_without_wait_keeps_polling_as_unsupported() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    for id in 1..=2 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nbacklog");
    }
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "2\n");
    stream_msg(&rig, "work", 3, "boss", "To: alpha\nnew");
    stream_flag(&rig, "fail_wait_exit2", true);
    let receipts_before = std::fs::read_to_string(rig.path_of("fakeboard/receipts.json")).unwrap();
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let obs: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(obs["stream"], "unsupported");
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1, 2, 3]);
    assert_eq!(stream_cursor_text(&rig, "alpha"), "2\n");
    assert_eq!(
        std::fs::read_to_string(rig.path_of("fakeboard/receipts.json")).unwrap(),
        receipts_before
    );
    let doctor = rig
        .command(
            &rig.db.stub.url,
            &["fleet", "inbox", "doctor", "--session", "alpha", "--json"],
        )
        .output()
        .unwrap();
    assert_eq!(code(&doctor), 0, "{}", text(&doctor.stderr));
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["stream"], "unsupported");
    let status = rig.run(&["fleet", "inbox", "status", "--json"]);
    assert_eq!(code(&status), 0, "{}", text(&status.stderr));
    let rows: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(rows[0]["stream"], "unsupported");
    stream_flag(&rig, "fail_wait_exit2", false);
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_obs(&rig, "alpha")["stream"], "ok");
    assert_eq!(stream_cursor_text(&rig, "alpha"), "3\n");
}

#[test]
fn inbox_watch_stream_never_carries_a_reader_and_never_stores_bodies() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    stream_msg(&rig, "work", 1, "boss", "To: alpha\nSECRET-BODY-xyzzy");
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    stream_msg(
        &rig,
        "work",
        2,
        "SECRET-AUTHOR-xyzzy",
        "To: alpha\nSECRET-BODY-xyzzy",
    );
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(!text(&out.stdout).contains("SECRET"));
    assert!(!text(&out.stderr).contains("SECRET"));
    for entry in std::fs::read_dir(rig.path_of("data")).unwrap() {
        let entry = entry.unwrap();
        let body = std::fs::read_to_string(entry.path()).unwrap_or_default();
        assert!(
            !body.contains("SECRET"),
            "secret in {}",
            entry.path().display()
        );
    }
    let receipts: Value =
        serde_json::from_slice(&std::fs::read(rig.path_of("fakeboard/receipts.json")).unwrap())
            .unwrap();
    assert_eq!(receipts, json!({"alpha":{"work":0}}), "a receipt moved");
    let calls = stream_calls(&rig);
    assert!(calls.contains("board pending work"), "{calls}");
    for line in calls.lines().filter(|l| l.starts_with("board wait")) {
        assert!(line.contains("--no-receipt"), "{line}");
        assert!(line.contains("--include-self"), "{line}");
        assert!(!line.contains("--reader"), "{line}");
    }
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1, 2]);
}

#[test]
fn inbox_watch_first_start_brings_a_backlog_past_one_pending_page() {
    for (wake_on, case) in [
        (true, "plain"),
        (false, "plain"),
        (true, "race"),
        (true, "fail_wait_exit3"),
        (true, "fail_wait_exit2"),
        (true, "upgrade, then pending fails"),
    ] {
        let rig = PatrolRig::new();
        stream_install(&rig);
        stream_register(&rig, wake_on);
        stream_receipt(&rig, "alpha", "work", Some(0));
        let all: Vec<Value> = (1..=1100_u64)
            .map(|id| json!({"board":"work","id":id,"author":"boss","body":"To: alpha\nold","created_at":id}))
            .collect();
        std::fs::write(
            rig.path_of("fakeboard/messages.json"),
            json!(all).to_string(),
        )
        .unwrap();
        let cut = case.starts_with("upgrade");
        stream_flag(&rig, if cut { "fail_wait_exit3" } else { case }, true);
        assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
        if cut {
            stream_flag(&rig, "fail_wait_exit3", false);
            // what a version without the stream leaves
            let mut obs = stream_obs(&rig, "alpha");
            obs.as_object_mut().unwrap().remove("backfilled").unwrap();
            let path = rig.path_of("data/inbox-watch-alpha.json");
            std::fs::write(path, obs.to_string()).unwrap();
            std::fs::remove_file(&stream_cursors(&rig, "alpha")[0]).unwrap();
            stream_flag(&rig, "fail_pending", true);
            assert_ne!(code(&stream_once(&rig, "alpha", &[])), 0);
            assert_eq!(stream_cursor_text(&rig, "alpha"), "1100\n");
            stream_flag(&rig, "fail_pending", false);
        }
        let last = if case == "race" { 1101 } else { 1100 };
        assert!(stream_ids(&rig, "alpha", "work").len() < last as usize);
        if !cut {
            stream_flag(&rig, case, false);
        }
        // after a failed first wait, one round makes the cursor and one reads from it
        for _ in 0..2 {
            assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
        }
        assert_eq!(
            stream_ids(&rig, "alpha", "work"),
            (1..=last).collect::<Vec<u64>>(),
            "wake_on={wake_on} {case}"
        );
    }
}

#[test]
fn inbox_watch_without_a_receipt_keeps_what_came_while_waits_failed() {
    for (wake_on, first) in [(true, 50), (true, 0), (false, 50), (false, 0)] {
        let rig = PatrolRig::new();
        stream_install(&rig);
        stream_register(&rig, wake_on);
        // for somebody else, so that the board is there
        stream_msg(&rig, "work", 1, "boss", "To: other\nhello");
        for id in 2..2 + first {
            stream_msg(&rig, "work", id, "boss", "To: alpha\nearly");
        }
        stream_flag(&rig, "fail_wait_exit3", true);
        assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
        assert_eq!(stream_ids(&rig, "alpha", "work").len() as u64, first);
        // 70 more before the first wait that works, and pending shows the latest 50 only
        for id in 2 + first..72 + first {
            stream_msg(&rig, "work", id, "boss", "To: alpha\nlater");
        }
        stream_flag(&rig, "fail_wait_exit3", false);
        assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
        assert_eq!(
            stream_ids(&rig, "alpha", "work"),
            (2..72 + first).collect::<Vec<u64>>(),
            "wake_on={wake_on} first={first}"
        );
    }
}

#[test]
fn inbox_watch_with_every_board_read_is_no_failure_and_zero_unread() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, false);
    stream_receipt(&rig, "alpha", "work", Some(0));
    stream_msg(&rig, "work", 1, "boss", "To: alpha\none");
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    stream_receipt(&rig, "alpha", "work", Some(1));
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let obs = stream_obs(&rig, "alpha");
    assert_eq!(obs["boards"], json!([]));
    assert_eq!(obs["error"], Value::Null);
    exec(&rig.db, claudecat::fleet_store::CREATE_SQL);
    mark_asleep(&rig.db, "another");
    push_snapshot(
        &rig.db,
        &pushed_snapshot(now(), &this_host(), 0, vec![], vec![]),
    );
    let status = rig.run(&["fleet", "inbox", "status", "--json"]);
    let rows: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(rows[0]["unread"], 0, "{rows}");
}

#[test]
fn inbox_watch_is_not_held_by_a_cursor_path_that_is_no_file() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_msg(&rig, "work", 1, "boss", "To: alpha\nfirst");
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    let cursor = stream_cursors(&rig, "alpha").remove(0);
    std::fs::remove_file(&cursor).unwrap();
    std::fs::remove_file(rig.path_of("data/inbox-watch-alpha.json")).unwrap();
    let fifo = std::ffi::CString::new(cursor.to_str().unwrap()).unwrap();
    // SAFETY: a valid path that ends in a NUL; `mkfifo` keeps nothing of it.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let mut child = rig
        .command(
            &rig.db.stub.url,
            &["fleet", "inbox", "watch", "--session", "alpha", "--once"],
        )
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ended = wait_until(|| child.try_wait().unwrap().is_some());
    if !ended {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    assert!(ended && status.success(), "{status}");
    assert_eq!(stream_obs(&rig, "alpha")["stream"], "unavailable");
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1]);
}

#[test]
fn inbox_watch_reads_a_page_with_large_bodies() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    // 18 MiB in one page, and more messages than pending shows without a receipt
    let body = format!("To: alpha\n{}", "x".repeat(300 * 1024));
    let all: Vec<Value> = (1..=60_u64)
        .map(|id| json!({"board":"work","id":id,"author":"boss","body":body,"created_at":id}))
        .collect();
    std::fs::write(
        rig.path_of("fakeboard/messages.json"),
        json!(all).to_string(),
    )
    .unwrap();
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_obs(&rig, "alpha")["stream"], "ok");
    assert_eq!(
        stream_ids(&rig, "alpha", "work"),
        (1..=60).collect::<Vec<u64>>()
    );
}

#[test]
fn inbox_watch_sweeps_only_its_own_sessions_old_cursors() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    std::fs::create_dir_all(rig.path_of("data")).unwrap();
    let old = rig.path_of("data/inbox-watch-alpha-0123456789abcdef.cursor");
    let other = rig.path_of("data/inbox-watch-alpha-b-0123456789abcdef.cursor");
    for file in [&old, &other] {
        std::fs::write(file, "7\n").unwrap();
    }
    let out = stream_once(&rig, "alpha", &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(!old.exists(), "the cursor of another scope was kept");
    assert!(other.exists(), "the cursor of session alpha-b was removed");
}

#[test]
fn inbox_watch_keeps_stored_ids_when_the_same_scope_is_registered_again() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    for id in 1..=80 {
        stream_msg(&rig, "work", id, "boss", "To: alpha\nflood");
    }
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_ids(&rig, "alpha", "work").len(), 80);
    // `sessions set` again, the names as they were: the cursor is past all 80 and pending
    // shows only the last 50
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_sessions_v2 SET updated_at = '2026-12-18T00:00:00Z'",
    );
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(
        stream_obs(&rig, "alpha")["registration"],
        "2026-12-18T00:00:00Z"
    );
    assert_eq!(
        stream_ids(&rig, "alpha", "work"),
        (1..=80).collect::<Vec<u64>>()
    );
}

#[test]
fn inbox_watch_drops_the_ids_of_a_board_read_to_its_end() {
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, false);
    stream_receipt(&rig, "alpha", "work", Some(0));
    stream_receipt(&rig, "alpha", "other", Some(0));
    stream_msg(&rig, "work", 1, "boss", "To: alpha\none");
    stream_msg(&rig, "other", 2, "boss", "To: alpha\ntwo");
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    assert_eq!(stream_ids(&rig, "alpha", "work"), [1]);
    // read to the end: `pending --all-boards` does not name the board any more
    stream_receipt(&rig, "alpha", "work", Some(1));
    assert_eq!(code(&stream_once(&rig, "alpha", &[])), 0);
    let obs = stream_obs(&rig, "alpha");
    let boards = obs["boards"].as_array().unwrap();
    assert_eq!(boards.len(), 1, "{obs}");
    assert_eq!(boards[0]["board"], "other");
    assert_eq!(boards[0]["truncated"], false);
}

/// The command of a launch helper, on a copy of the binary at `copy`: for a test that replaces
/// the file. The arguments and every environment setting are those of `base`.
fn command_of_a_copy(base: &Command, copy: &std::path::Path) -> Command {
    // by `cp`: a file this process wrote itself may be busy when it is run
    let made = Command::new("cp")
        .arg(base.get_program())
        .arg(copy)
        .status();
    assert!(made.unwrap().success());
    let mut command = Command::new(copy);
    command.args(base.get_args());
    for (key, value) in base.get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
}

/// Stands in for the claudecat installed next: `~/renewed` gets its pid and arguments. The
/// page also asks it for its data, which it does not have.
const SAYS_IT_RUNS: &str = "#!/bin/sh\ncase $* in *--json*) exit 1;; esac\necho \"$$ $*\" > \"$HOME/renewed.part\"\nmv \"$HOME/renewed.part\" \"$HOME/renewed\"\nexec sleep 60\n";

/// An install replaces the file; the watcher that runs goes on as the new one (#62).
#[test]
fn inbox_watch_goes_on_as_the_claudecat_installed_since() {
    use std::os::unix::process::CommandExt;
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    let wanted = "fleet inbox watch --session alpha --interval 5";
    let args: Vec<&str> = wanted.split(' ').collect();
    let installed = rig.path_of("bin/installed-claudecat");
    let mut command = command_of_a_copy(&rig.command(&rig.db.stub.url, &args), &installed);
    let watcher = KillChild(Some(
        command
            .env("CLAUDECAT_LLM4CC", rig.path_of("bin/llm4cc"))
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    ));
    let pid = watcher.0.as_ref().unwrap().id();
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "never {what}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    let polls = || {
        stream_calls(&rig)
            .lines()
            .filter(|l| l.starts_with("board pending work"))
            .count()
    };
    let renewed = rig.path_of("renewed");
    // a second round with the file as it was: nothing to go on as
    until("polled twice", &|| polls() >= 2);
    let next = rig.path_of("bin/next");
    // one that cannot be run leaves the old one at work
    std::fs::write(&next, "not a program").unwrap();
    std::fs::rename(&next, &installed).unwrap();
    let before = polls();
    until("went on as before", &|| polls() >= before + 2);
    write_program(&next, SAYS_IT_RUNS);
    std::fs::rename(&next, &installed).unwrap();
    until("renewed", &|| renewed.exists());
    assert_eq!(
        std::fs::read_to_string(&renewed).unwrap().trim(),
        format!("{pid} {wanted}")
    );
    // the new one is not kept out by the lock of the old one
    let lock = claudecat::fleet_ensure::take_lock(&rig.path_of("data/inbox-watch-alpha.lock"));
    assert!(lock.unwrap().is_some());
}

#[test]
fn inbox_watch_listen_picks_up_a_message_before_the_interval() {
    use std::os::unix::process::CommandExt;
    let rig = PatrolRig::new();
    stream_install(&rig);
    stream_register(&rig, true);
    stream_receipt(&rig, "alpha", "work", Some(0));
    stream_msg(&rig, "work", 1, "boss", "To: alpha\nfirst");
    let started = std::time::Instant::now();
    let watcher = KillChild(Some(
        rig.command(
            &rig.db.stub.url,
            &[
                "fleet",
                "inbox",
                "watch",
                "--session",
                "alpha",
                "--interval",
                "30",
            ],
        )
        .env("CLAUDECAT_LLM4CC", rig.path_of("bin/llm4cc"))
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap(),
    ));
    let seen = |id: u64| {
        let path = rig.path_of("data/inbox-watch-alpha.json");
        let Ok(bytes) = std::fs::read(&path) else {
            return false;
        };
        let Ok(obs) = serde_json::from_slice::<Value>(&bytes) else {
            return false;
        };
        obs["boards"].as_array().is_some_and(|bs| {
            bs.iter().any(|b| {
                b["board"] == "work"
                    && b["pending"]
                        .as_array()
                        .is_some_and(|ps| ps.iter().any(|p| p["id"] == id))
            })
        })
    };
    let until = |id: u64| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
        while !seen(id) {
            assert!(
                std::time::Instant::now() < deadline,
                "id {id} never reached the observation"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    until(1);
    stream_msg(&rig, "work", 2, "boss", "To: alpha\nsecond");
    until(2);
    // The listening hit is persisted (and its cursor committed) at once: the
    // observation shows id 2 before any second pending round has run, not
    // after a plain sleep of the whole interval.
    let pendings = stream_calls(&rig)
        .lines()
        .filter(|l| l.starts_with("board pending work"))
        .count();
    assert_eq!(pendings, 1, "{}", stream_calls(&rig));
    // the commit comes right after the observation is on disk
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while stream_cursor_text(&rig, "alpha") != "2\n" && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(stream_cursor_text(&rig, "alpha"), "2\n");
    drop(watcher);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn rollout_resources_reads_snapshots_without_ssh_deploy_or_ddl() {
    let rig = PatrolRig::new();
    let sha = "a".repeat(40);
    for h in ["fresh", "old", "stale", "missing"] {
        rig.host(h, &format!("u@{h}"));
        if h == "missing" {
            continue;
        }
        let mut snap = pushed_snapshot(
            now(),
            h,
            if h == "stale" { 86400 } else { 2 },
            vec![],
            vec![],
        );
        if h != "old" {
            let status = snap.status.as_mut().unwrap();
            status["swap_used_mb"] = json!(8191);
            status["rollout"] = json!({"min_mb":1536,"cargo_mb":1536,"psi_limit":10.0,"swap_total_mb":8192,
                "paging":{"sample_ms":502,"swap_in_kib_s":0.0,"swap_out_kib_s":0.0,"sustained":false}});
        }
        push_snapshot(&rig.db, &snap);
    }
    rig.db.stub.requests.lock().unwrap().clear();
    let out = rig.run(&[
        "fleet",
        "rollout",
        "--all",
        "--sha",
        &sha,
        "--resources",
        "--json",
    ]);
    assert_eq!(code(&out), 0, "{out:?}");
    let v: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v.len(), 4);
    for row in v {
        assert_eq!(row["status"], "preview");
        assert_eq!(row["method"], "native");
        let r = &row["resources"];
        if row["host"] == "fresh" {
            assert_eq!(r["advice"], "native-candidate");
            assert_eq!(r["mem_headroom_mb"], 9000);
            assert_eq!(r["paging"]["sample_ms"], 502);
        } else {
            assert_eq!(r["advice"], "unknown");
            assert!(r["paging"].is_null());
            if row["host"] == "stale" {
                assert_eq!(r["reasons"], json!(["stale"]));
            }
        }
    }
    let out = rig.run(&[
        "fleet",
        "rollout",
        "--host",
        "fresh",
        "--sha",
        &sha,
        "--resources",
    ]);
    assert_eq!(code(&out), 0, "{out:?}");
    assert!(text(&out.stdout).contains("swap=8191/8192MiB"));
    assert!(!text(&out.stdout).contains("stale"));
    assert_ne!(
        code(&rig.run(&[
            "fleet",
            "rollout",
            "--all",
            "--sha",
            &sha,
            "--resources",
            "--apply"
        ])),
        0
    );
    assert!(rig.ssh_calls().is_empty());
    for (_, body) in rig.db.stub.requests.lock().unwrap().iter() {
        for req in body["requests"].as_array().unwrap() {
            if let Some(sql) = req["stmt"]["sql"].as_str() {
                assert!(sql.starts_with("SELECT "), "{sql}");
            }
        }
    }
}

// ---- fleet inbox status: marked dispatches, overdue, escalated, step (#35) ----

const WATCH_DDL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_dispatch_watch(board TEXT PRIMARY KEY, state TEXT NOT NULL)";
const ESC_DDL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_dispatch_escalations(board TEXT, id TEXT, host TEXT, session TEXT, squad TEXT, \"to\" TEXT, sender TEXT, posted INTEGER, escalated_at INTEGER, status TEXT, closed_at INTEGER)";

/// An `llm4cc` that logs its argv and answers with `$HOME/reply`, exit `$HOME/exit`.
const LIST_FAKE: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
[ "$1 $2 $3 $4" = "board dispatch list --all-boards" ] || exit 17
[ -e "$HOME/hang" ] && exec sleep 60
cat "$HOME/reply"
exit "$(cat "$HOME/exit" 2>/dev/null || echo 0)"
"#;

fn list_rig() -> PatrolRig {
    let rig = PatrolRig::new();
    write_program(&rig.path_of("bin/llm4cc"), LIST_FAKE);
    write_program(&rig.path_of("bin/tmux"), "#!/bin/sh\nexit 1\n");
    reply(&rig, vec![]);
    rig
}

fn reply(rig: &PatrolRig, dispatches: Vec<Value>) {
    std::fs::write(
        rig.path_of("reply"),
        json!({"to":[],"reader":null,"truncated":false,"dispatches":dispatches}).to_string(),
    )
    .unwrap();
}

/// A marked item as `llm4cc` lists it; every private text field is filled.
fn marked(id: u64, to: &[&str], each: Option<&str>, state: &str, assignee: Option<&str>) -> Value {
    json!({"board":"work","id":id,"for":each,"mode":if each.is_some(){"each"}else{"one"},
        "to":to,"state":state,"author":"PRIVATE","title":"PRIVATE","created_at":1,"read":true,
        "no_receipt":false,"marked_by":"PRIVATE","marked_at":now()*1000,"assignee":assignee,
        "verified":false,"accepted_at":assignee.map(|_| now()*1000),"done_at":null,
        "evidence":"PRIVATE","cancelled_by":null,"cancelled_at":null,"updated_at":0})
}

fn old_mark(mut item: Value, secs: u64) -> Value {
    item["marked_at"] = json!((now() - secs) * 1000);
    item
}

fn register(rig: &PatrolRig, host: &str, session: &str, extra: &[&str]) {
    let (rc, _, err) = set_in(&rig.db, host, session, extra);
    assert_eq!(rc, 0, "{err}");
}

fn status_of(rig: &PatrolRig, extra: &[&str], envs: &[(&str, &str)]) -> (Vec<Value>, String) {
    let mut args = vec!["fleet", "inbox", "status", "--json"];
    args.extend_from_slice(extra);
    let mut c = rig.command(&rig.db.stub.url, &args);
    c.env_remove("AIB_NAME")
        .env_remove("CLAUDECAT_DISPATCH_TIMEOUT_SECS");
    for (k, v) in envs {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let all = text(&o.stdout) + &text(&o.stderr);
    assert!(!all.contains("PRIVATE"), "{all}");
    assert!(!all.contains("TOPSECRET"), "{all}");
    (serde_json::from_slice(&o.stdout).unwrap(), text(&o.stderr))
}

fn row_of<'a>(rows: &'a [Value], host: &str, session: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["host"] == host && r["session"] == session)
        .unwrap_or_else(|| panic!("no {host}/{session} in {rows:?}"))
}

fn counts(r: &Value) -> (Value, Value, Value) {
    (
        r["awaiting_acceptance"].clone(),
        r["in_progress"].clone(),
        r["overdue"].clone(),
    )
}

/// A pushed snapshot of `host` with the watch of `session`: `unread` pending, last success `ago`.
fn push_watch(rig: &PatrolRig, host: &str, session: &str, unread: u64, age: u64, ago: u64) {
    let at = now();
    let registration: String = rig
        .db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT updated_at FROM claudecat_fleet_sessions_v2 WHERE host=?1 AND session=?2",
            [host, session],
            |r| r.get(0),
        )
        .unwrap();
    let mut snap = pushed_snapshot(at, host, age, vec![], vec![]);
    snap.inbox.insert(
        session.into(),
        serde_json::from_value(json!({
            "registration":registration,"board":"work","checked":at,"success":at-ago,
            "deadline":at+180,"once":false,"target":"%7/codex","unread":unread,
            "truncated":false,"no_receipt":false
        }))
        .unwrap(),
    );
    push_snapshot(&rig.db, &snap);
}

#[test]
fn inbox_status_mixed_fleet_never_shows_zero_or_clear_for_what_is_unknown() {
    let rig = list_rig();
    exec(&rig.db, claudecat::fleet_store::CREATE_SQL);
    exec(&rig.db, WATCH_DDL);
    exec(&rig.db, ESC_DDL);
    mark_asleep(&rig.db, "sleeping");
    for host in ["current", "old", "stale", "sleeping", "off", "quiet"] {
        let mut extra = vec!["--squad", "bsr", "--wake-on", "aib:work:alpha"];
        if host == "off" {
            extra.push("--disable");
        }
        register(&rig, host, "alpha", &extra);
    }
    exec(
        &rig.db,
        &format!(
            "INSERT INTO claudecat_fleet_dispatch_escalations (board,id,escalated_at) VALUES ('work','',{})",
            now()
        ),
    );
    for (host, age, ago) in [
        ("current", 0, 0),
        ("stale", 86400, 0),
        ("sleeping", 0, 0),
        ("off", 0, 0),
        ("quiet", 0, 86400),
    ] {
        push_watch(&rig, host, "alpha", 0, age, ago);
    }
    push_snapshot(&rig.db, &pushed_snapshot(now(), "old", 0, vec![], vec![]));
    let (rows, err) = status_of(&rig, &[], &[]);
    assert_eq!(rows.len(), 6);
    assert_eq!(err, "");
    let step = |h: &str| row_of(&rows, h, "alpha")["step"].clone();
    assert_eq!(step("current"), "clear", "{rows:?}");
    assert_eq!(step("old"), "not-watching");
    assert_eq!(step("stale"), "stale-snapshot");
    assert_eq!(step("sleeping"), "asleep");
    assert_eq!(step("off"), "disabled");
    assert_eq!(step("quiet"), "not-watching");
    for host in ["old", "stale", "sleeping", "off"] {
        assert!(row_of(&rows, host, "alpha")["unread"].is_null(), "{host}");
    }
    let c = row_of(&rows, "current", "alpha");
    assert_eq!(c["dispatch"], "ok");
    assert_eq!(c["dispatches"], json!([]));
    assert_eq!(c["escalated"], 0);
    assert!(c["oldest_waiting"].is_null());

    // Work is never hidden by a delivery problem.
    reply(&rig, vec![marked(1, &["alpha"], None, "open", None)]);
    let (rows, _) = status_of(&rig, &[], &[]);
    for host in ["current", "old", "stale", "sleeping", "off", "quiet"] {
        let r = row_of(&rows, host, "alpha");
        assert_eq!(counts(r), (json!(1), json!(0), json!(0)), "{r}");
    }
    assert_eq!(row_of(&rows, "current", "alpha")["step"], "awaiting");
    assert_eq!(row_of(&rows, "off", "alpha")["step"], "disabled");
    let w = &row_of(&rows, "current", "alpha")["oldest_waiting"];
    assert_eq!(
        (w["board"].as_str(), w["id"].as_u64()),
        (Some("work"), Some(1))
    );
    assert!(w["since"].as_u64().unwrap() > 1_000_000_000_000);
    let keys: Vec<_> = row_of(&rows, "current", "alpha")["dispatches"][0]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        keys,
        [
            "accepted_at",
            "assignee",
            "board",
            "escalated",
            "for",
            "id",
            "marked_at",
            "overdue",
            "state"
        ]
    );

    let (rows, _) = status_of(&rig, &["--host", "off"], &[]);
    assert_eq!(rows.len(), 1);
    assert_eq!(status_of(&rig, &["--squad", "other"], &[]).0.len(), 0);
    assert_eq!(status_of(&rig, &["--squad", "bsr"], &[]).0.len(), 6);

    let o = rig
        .command(&rig.db.stub.url, &["fleet", "inbox", "status"])
        .env_remove("AIB_NAME")
        .output()
        .unwrap();
    let out = text(&o.stdout);
    assert!(
        squeeze(out.lines().next().unwrap()).starts_with(
            "HOST/SESSION TARGET MODE WATCH LAST_OK UNREAD ACCEPT DOING OVERDUE ESCALATED OLDEST ERROR SLEEP SNAPSHOT STEP"
        ),
        "{out}"
    );
    let line = squeeze(out.lines().find(|l| l.starts_with("current/")).unwrap());
    assert!(line.ends_with("awaiting"), "{line}");
    assert!(out.lines().last().unwrap().starts_with("? "), "{out}");
    assert!(!out.contains("PRIVATE"));
    assert!(rig.ssh_calls().is_empty());
}

/// #45: what a pushed snapshot lets the fleet's status say of unread mail that nothing delivers.
/// A build from before the field is read as before, and then nobody can say.
#[test]
fn inbox_status_says_why_known_unread_mail_of_another_host_is_not_delivered() {
    let rig = list_rig();
    exec(&rig.db, claudecat::fleet_store::CREATE_SQL);
    mark_asleep(&rig.db, "nobody");
    let oldest = json!(["work", {"id":7,"created_at":1797476965770_u64}]);
    let read = |registration: &Value, failed: bool| {
        json!({"registration":registration,"board":"work","checked":now(),"success":now(),
            "failed":failed,"target":null})
    };
    for (host, wake, change, want) in [
        ("old-build", true, json!({}), json!("unknown")),
        ("nothing", true, json!({"oldest":null}), Value::Null),
        (
            "history",
            true,
            json!({"patrol_cursor":"history"}),
            json!("history"),
        ),
        (
            "unseen",
            true,
            json!({"patrol_cursor":"unseen"}),
            json!("history"),
        ),
        (
            "history-part",
            true,
            json!({"patrol_cursor":"history-part","board_read":false}),
            json!("history-part"),
        ),
        (
            "part-watched",
            true,
            json!({"patrol_cursor":"history-part","deliver":true}),
            Value::Null,
        ),
        // all of it passed, though the first sight took only the older part
        (
            "passed-part",
            true,
            json!({"patrol_cursor":"passed-part","board_read":false}),
            json!("passed"),
        ),
        (
            "passed-watched",
            true,
            json!({"patrol_cursor":"passed-part","deliver":true}),
            Value::Null,
        ),
        // ids of the stream alone, which no poll has held against the receipt yet
        (
            "unconfirmed",
            true,
            json!({"patrol_cursor":"unconfirmed"}),
            Value::Null,
        ),
        // the stream goes on, and the last poll that succeeded is long ago
        (
            "long-ago",
            true,
            json!({"patrol_cursor":"history","success":now()-3600}),
            json!("stale"),
        ),
        (
            "watched",
            true,
            json!({"patrol_cursor":"history","deliver":true}),
            Value::Null,
        ),
        (
            "no-ensure",
            true,
            json!({"patrol_cursor":"no-ensure","deliver":true}),
            json!("no-ensure"),
        ),
        (
            "passed",
            true,
            json!({"patrol_cursor":"passed"}),
            json!("passed"),
        ),
        (
            "patrolled",
            true,
            json!({"patrol_cursor":"ahead","board_read":false}),
            Value::Null,
        ),
        (
            "unread-board",
            true,
            json!({"patrol_cursor":"ahead","board_read":true}),
            json!("unknown"),
        ),
        (
            "nobody-reads",
            true,
            json!({"patrol_cursor":"ahead"}),
            json!("unknown"),
        ),
        (
            "newer-build",
            true,
            json!({"patrol_cursor":"else","deliver":true}),
            json!("unknown"),
        ),
        (
            "no-target",
            true,
            json!({"patrol_cursor":"ahead","target":null}),
            json!("no-target"),
        ),
        (
            "other-board",
            true,
            json!({"patrol_cursor":"unseen","board":"else"}),
            json!("other-board"),
        ),
        (
            "manual",
            false,
            json!({"patrol_cursor":"unseen"}),
            json!("no-wake-on"),
        ),
        (
            "failed-poll",
            true,
            json!({"patrol_cursor":"history","error":"pending-unavailable"}),
            json!("stale"),
        ),
    ] {
        let wake: &[&str] = if wake {
            &["--wake-on", "aib:work:alpha"]
        } else {
            &[]
        };
        register(&rig, host, "alpha", wake);
        push_watch(&rig, host, "alpha", 2, 0, 0);
        let payload = |db: &rusqlite::Connection| -> Value {
            let text: String = db
                .query_row(
                    "SELECT payload FROM claudecat_fleet WHERE host=?1",
                    [host],
                    |r| r.get(0),
                )
                .unwrap();
            serde_json::from_str(&text).unwrap()
        };
        let mut snap = payload(&rig.db.conn.lock().unwrap());
        let pulse = &mut snap["inbox"]["alpha"];
        assert!(pulse.get("patrol_cursor").is_none(), "{pulse}");
        pulse["oldest"] = oldest.clone();
        for (key, value) in change.as_object().unwrap() {
            pulse[key] = match value {
                Value::Bool(failed) if key == "board_read" => read(&pulse["registration"], *failed),
                other => other.clone(),
            };
        }
        exec(
            &rig.db,
            &format!(
                "UPDATE claudecat_fleet SET payload={} WHERE host='{host}'",
                sql_text(&snap.to_string())
            ),
        );
        let (rows, _) = status_of(&rig, &["--host", host], &[]);
        assert_eq!(rows[0]["undelivered"], want, "{host}: {}", rows[0]);
        if host != "failed-poll" {
            assert_eq!(rows[0]["unread"], 2, "{host}: {}", rows[0]);
        }
    }
    // a snapshot too old to count says nothing of now
    exec(
        &rig.db,
        "UPDATE claudecat_fleet SET updated_at='2026-01-01T00:00:00Z' WHERE host='history'",
    );
    let (rows, _) = status_of(&rig, &["--host", "history"], &[]);
    assert_eq!(rows[0]["undelivered"], "stale", "{}", rows[0]);
    // unread then is not unread now; only where the poll counts is there unread mail to speak of
    for (host, line) in [
        (
            "history",
            "上次查到時有未讀，之後查詢失敗或過期，現在是否仍未讀不明",
        ),
        (
            "failed-poll",
            "上次查到時有未讀，之後查詢失敗或過期，現在是否仍未讀不明",
        ),
        ("old-build", "有未讀，是否會投遞不明"),
    ] {
        let o = rig.run(&["fleet", "inbox", "status", "--host", host]);
        let out = text(&o.stdout);
        assert!(out.lines().any(|l| l.trim() == line), "{host}: {out}");
    }
}

#[test]
fn inbox_status_attributes_one_each_assignee_and_group_names() {
    let rig = list_rig();
    register(&rig, "h1", "alpha", &["--group", "team"]);
    register(
        &rig,
        "h2",
        "beta",
        &["--group", "team", "--aib-alias", "Bee"],
    );
    let both = |items: Vec<Value>| {
        reply(&rig, items);
        let (rows, _) = status_of(&rig, &[], &[]);
        let a = counts(row_of(&rows, "h1", "alpha"));
        let b = counts(row_of(&rows, "h2", "beta"));
        ((a.0, a.1), (b.0, b.1))
    };
    let n = |x: u64, y: u64| (json!(x), json!(y));
    assert_eq!(
        both(vec![marked(1, &["TEAM"], None, "open", None)]),
        (n(1, 0), n(1, 0))
    );
    // open to two sessions by name, then taken by one
    assert_eq!(
        both(vec![marked(1, &["alpha", "beta"], None, "open", None)]),
        (n(1, 0), n(1, 0))
    );
    assert_eq!(
        both(vec![marked(
            1,
            &["alpha", "beta"],
            None,
            "accepted",
            Some("beta")
        )]),
        (n(0, 0), n(0, 1))
    );
    assert_eq!(
        both(vec![marked(1, &["team"], None, "accepted", Some("bee"))]),
        (n(0, 0), n(0, 1))
    );
    // nobody registered has the assignee: it stays with the addressees
    assert_eq!(
        both(vec![marked(
            1,
            &["team"],
            None,
            "accepted",
            Some("stranger")
        )]),
        (n(0, 1), n(0, 1))
    );
    // ... but a registered row outside the filter takes it away from them
    reply(
        &rig,
        vec![marked(1, &["team"], None, "accepted", Some("bee"))],
    );
    let (rows, _) = status_of(&rig, &["--host", "h1"], &[]);
    assert_eq!(rows[0]["in_progress"], 0);
    assert_eq!(
        both(vec![
            marked(
                2,
                &["alpha", "beta"],
                Some("alpha"),
                "accepted",
                Some("alpha")
            ),
            marked(2, &["alpha", "beta"], Some("beta"), "open", None),
            marked(3, &["alpha"], None, "done", Some("alpha")),
            marked(4, &["alpha"], None, "cancelled", None),
            // whole names only
            marked(5, &["alph", "alpha2"], None, "open", None),
        ]),
        (n(0, 1), n(1, 0))
    );
}

#[test]
fn inbox_status_asks_once_in_chunks_of_32_names_and_dedupes() {
    let rig = list_rig();
    for i in 0..40 {
        register(&rig, "h", &format!("s{i:02}"), &[]);
    }
    reply(&rig, vec![marked(1, &["s39"], None, "open", None)]);
    let (rows, _) = status_of(&rig, &[], &[]);
    assert_eq!(row_of(&rows, "h", "s39")["awaiting_acceptance"], 1);
    assert_eq!(row_of(&rows, "h", "s00")["awaiting_acceptance"], 0);
    let calls = std::fs::read_to_string(rig.path_of("calls")).unwrap();
    let sizes: Vec<_> = calls
        .lines()
        .map(|l| l.split(' ').nth(5).unwrap().split(',').count())
        .collect();
    assert_eq!(sizes, [32, 8], "{calls}");
    assert!(calls
        .lines()
        .all(|l| l.ends_with(" --json") && !l.contains("--all ")));

    // one failed chunk fails every row
    write_program(
        &rig.path_of("bin/llm4cc"),
        "#!/bin/sh\ncase \"$6\" in *s39*) exit 3;; esac\ncat \"$HOME/reply\"\n",
    );
    let (rows, _) = status_of(&rig, &[], &[]);
    assert!(rows
        .iter()
        .all(|r| r["dispatch"] == "unavailable" && r["awaiting_acceptance"].is_null()));
}

#[test]
fn inbox_status_shows_unknown_and_never_zero_when_the_dispatch_list_fails() {
    let rig = list_rig();
    register(&rig, "h", "alpha", &[]);
    let check = |want: &str, envs: &[(&str, &str)]| {
        let (rows, err) = status_of(&rig, &[], envs);
        let r = &rows[0];
        assert_eq!(r["dispatch"], want, "{r} {err}");
        assert_eq!(counts(r), (Value::Null, Value::Null, Value::Null), "{r}");
        assert!(
            r["dispatches"].is_null() && r["oldest_waiting"].is_null(),
            "{r}"
        );
        assert_ne!(r["step"], "clear");
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains(want), "{err}");
    };
    for (exit, want) in [
        ("4", "unsupported"),
        ("2", "unsupported"),
        ("3", "unavailable"),
    ] {
        std::fs::write(rig.path_of("exit"), exit).unwrap();
        check(want, &[]);
    }
    std::fs::remove_file(rig.path_of("exit")).unwrap();
    std::fs::write(rig.path_of("reply"), "PRIVATE not json").unwrap();
    check("unavailable", &[]);
    std::fs::write(
        rig.path_of("reply"),
        json!({"truncated":true,"dispatches":[]}).to_string(),
    )
    .unwrap();
    check("truncated", &[]);
    reply(&rig, vec![marked(1, &["alpha"], None, "someday", None)]);
    check("unavailable", &[]);
    reply(
        &rig,
        vec![marked(1, &["alpha"], None, "accepted", Some("a\u{1b}[2J"))],
    );
    check("unavailable", &[]);
    // whatever name the board takes must not blind the whole fleet
    for name in ["-agent", "all"] {
        reply(
            &rig,
            vec![marked(1, &["alpha"], None, "accepted", Some(name))],
        );
        let (rows, _) = status_of(&rig, &[], &[]);
        assert_eq!(rows[0]["in_progress"], 1, "{name} {rows:?}");
    }
    std::fs::write(rig.path_of("hang"), "").unwrap();
    let started = std::time::Instant::now();
    check(
        "unavailable",
        &[("CLAUDECAT_DISPATCH_LIST_TIMEOUT_MS", "500")],
    );
    // well under the 20 s it has without the seam
    assert!(started.elapsed() < std::time::Duration::from_secs(15));
}

#[test]
fn inbox_status_a_row_with_unresolved_names_does_not_break_the_others() {
    let rig = list_rig();
    register(&rig, "h", "alpha", &[]);
    register(&rig, "h", "beta", &[]);
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_sessions_v2 SET env='{\"AIB_NAME\":\"bad name\"}' WHERE session='beta'",
    );
    reply(
        &rig,
        vec![marked(1, &["alpha", "beta"], None, "open", None)],
    );
    let (rows, err) = status_of(&rig, &[], &[]);
    assert_eq!(row_of(&rows, "h", "alpha")["awaiting_acceptance"], 1);
    let b = row_of(&rows, "h", "beta");
    assert_eq!(counts(b), (Value::Null, Value::Null, Value::Null), "{b}");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("h/beta") && err.contains("names"), "{err}");
}

fn watch_state(rig: &PatrolRig, jobs: Value) {
    exec(&rig.db, WATCH_DDL);
    exec(
        &rig.db,
        &format!(
            "INSERT OR REPLACE INTO claudecat_fleet_dispatch_watch VALUES ('work',{})",
            sql_text(&json!({"cursor":5,"jobs":jobs}).to_string())
        ),
    );
}

fn job(id: u64, host: &str, session: &str, posted: u64) -> Value {
    json!({"id":id,"squad":"bsr","host":host,"session":session,"to":session,"sender":"boss","posted":posted})
}

#[test]
fn inbox_status_overdue_counts_marks_and_text_jobs_and_the_mark_wins() {
    let rig = list_rig();
    exec(&rig.db, claudecat::fleet_store::CREATE_SQL);
    push_snapshot(&rig.db, &pushed_snapshot(now(), "h", 0, vec![], vec![]));
    register(&rig, "h", "alpha", &[]);
    let overdue = |envs: &[(&str, &str)]| {
        let (rows, err) = status_of(&rig, &[], envs);
        (rows[0]["overdue"].clone(), rows[0]["step"].clone(), err)
    };
    // no watch table: unknown
    assert!(overdue(&[]).0.is_null());
    watch_state(&rig, json!([job(7, "h", "alpha", 100)]));
    reply(
        &rig,
        vec![old_mark(marked(1, &["alpha"], None, "open", None), 2000)],
    );
    let (n, step, _) = overdue(&[]);
    assert_eq!((n, step), (json!(2), json!("overdue")));
    // not yet past a longer timeout
    assert_eq!(overdue(&[("CLAUDECAT_DISPATCH_TIMEOUT_SECS", "4000")]).0, 1);
    // a job under the timeout does not count
    watch_state(&rig, json!([job(7, "h", "alpha", now())]));
    assert_eq!(overdue(&[]).0, 1);
    // the mark wins over the job of the same message: open and past due once, accepted none,
    // done none
    watch_state(&rig, json!([job(1, "h", "alpha", 100)]));
    assert_eq!(overdue(&[]).0, 1);
    reply(
        &rig,
        vec![old_mark(
            marked(1, &["alpha"], None, "accepted", Some("alpha")),
            2000,
        )],
    );
    assert_eq!(overdue(&[]).0, 0);
    reply(
        &rig,
        vec![marked(1, &["alpha"], None, "done", Some("alpha"))],
    );
    assert_eq!(overdue(&[]).0, 0);
    assert!(std::fs::read_to_string(rig.path_of("calls"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .contains(" --all "));
    let (n, _, err) = overdue(&[("CLAUDECAT_DISPATCH_TIMEOUT_SECS", "soon")]);
    assert!(n.is_null());
    assert!(
        err.contains("invalid CLAUDECAT_DISPATCH_TIMEOUT_SECS"),
        "{err}"
    );
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_dispatch_watch SET state='nonsense'",
    );
    assert!(overdue(&[]).0.is_null());
}

fn escalation(rig: &PatrolRig, id: u64, host: &str, session: &str) {
    exec(
        &rig.db,
        &format!(
            "INSERT INTO claudecat_fleet_dispatch_escalations VALUES ('work','{id}',{},{},'bsr','{session}','boss',1,2,'sent',NULL)",
            sql_text(host),
            sql_text(session)
        ),
    );
}

fn covered(rig: &PatrolRig, board: &str, at: u64) {
    exec(
        &rig.db,
        &format!(
            "DELETE FROM claudecat_fleet_dispatch_escalations WHERE board='{board}' AND id='';
             INSERT INTO claudecat_fleet_dispatch_escalations (board,id,escalated_at) VALUES ('{board}','',{at})"
        ),
    );
}

#[test]
fn inbox_status_escalated_needs_the_table_and_a_fresh_record_of_every_board() {
    let rig = list_rig();
    exec(&rig.db, claudecat::fleet_store::CREATE_SQL);
    push_snapshot(&rig.db, &pushed_snapshot(now(), "h", 0, vec![], vec![]));
    register(
        &rig,
        "h",
        "alpha",
        &["--squad", "bsr", "--wake-on", "aib:work:alpha"],
    );
    register(
        &rig,
        "i",
        "beta",
        &["--squad", "bsr", "--wake-on", "aib:other:beta"],
    );
    register(&rig, "h", "solo", &[]);
    exec(&rig.db, WATCH_DDL);
    let escalated = || {
        let (rows, _) = status_of(&rig, &[], &[]);
        let r = row_of(&rows, "h", "alpha");
        assert!(row_of(&rows, "h", "solo")["escalated"].is_null());
        (r["escalated"].clone(), r["step"].clone())
    };
    assert!(escalated().0.is_null(), "no table");
    exec(&rig.db, ESC_DDL);
    assert!(escalated().0.is_null(), "no coverage");
    covered(&rig, "work", now());
    assert!(
        escalated().0.is_null(),
        "one board of the squad is not covered"
    );
    covered(&rig, "other", now() - 86400);
    assert!(escalated().0.is_null(), "stale coverage");
    covered(&rig, "other", now());
    assert_eq!(escalated().0, 0);
    assert!(!std::fs::read_to_string(rig.path_of("calls"))
        .unwrap()
        .contains(" --all "));
    escalation(&rig, 3, "h", "alpha");
    escalation(&rig, 4, "h", "alpha");
    escalation(&rig, 5, "h", "alpha");
    escalation(&rig, 6, "h", "alpha");
    escalation(&rig, 7, "i", "beta");
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_dispatch_escalations SET closed_at=3 WHERE id='6'",
    );
    reply(
        &rig,
        vec![
            old_mark(marked(3, &["alpha"], None, "open", None), 9000),
            marked(4, &["alpha"], None, "accepted", Some("alpha")),
            marked(5, &["alpha"], None, "done", Some("alpha")),
        ],
    );
    let (rows, _) = status_of(&rig, &[], &[]);
    let r = row_of(&rows, "h", "alpha");
    assert_eq!(
        (r["escalated"].clone(), r["step"].clone()),
        (json!(1), json!("escalated")),
        "{r}"
    );
    let open = r["dispatches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == 3)
        .unwrap();
    assert_eq!(
        (&open["escalated"], &open["overdue"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(
        r["dispatches"].as_array().unwrap().len(),
        2,
        "done is never shown"
    );
    assert!(std::fs::read_to_string(rig.path_of("calls"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .contains(" --all "));
    // with records to tell apart and no dispatch list, the number is unknown
    std::fs::write(rig.path_of("exit"), "3").unwrap();
    assert!(escalated().0.is_null());
    std::fs::remove_file(rig.path_of("exit")).unwrap();

    // status only ever reads
    rig.db.ran.lock().unwrap().clear();
    status_of(&rig, &[], &[]);
    let ran = rig.db.ran.lock().unwrap();
    assert!(!ran.is_empty());
    assert!(ran.iter().all(|s| s.starts_with("SELECT ")), "{ran:?}");
}

/// A patrol rig with an overdue text dispatch to `alpha` waiting in the watch table.
fn overdue_patrol(db: Sqlited) -> (PatrolRig, String) {
    let rig = PatrolRig::on_store(claudecat::fleet_patrol::CREATE_PATROL_SQL, db);
    let me = this_host();
    rig.host(&me, "u@me");
    rig.host("gpu", "u@gpu");
    rig.host("nuc", "u@nuc");
    assert_eq!(code(&rig.assign(".", "gpu")), 0);
    register(
        &rig,
        "nuc",
        "leader",
        &["--squad", "bsr", "--flagship", "--wake-on", "aib:work:NUC"],
    );
    register(&rig, &me, "alpha", &["--squad", "bsr", "--disable"]);
    watch_state(&rig, json!([job(3, &me, "alpha", 100)]));
    std::fs::write(
        rig.path_of("replies"),
        json!({"board":"work","messages":[],"truncated":false}).to_string(),
    )
    .unwrap();
    write_program(
        &rig.path_of("bin/llm4cc"),
        r#"#!/bin/sh
case "$2" in
read) cat "$HOME/replies";;
pending) echo '{"boards":[{"board":"work","receipt":99}]}';;
post) echo "$*" >> "$HOME/posts"; [ ! -e "$HOME/post-fails" ];;
*) exit 4;;
esac
"#,
    );
    (rig, me)
}

fn patrol_once(rig: &PatrolRig) -> String {
    let o = rig
        .command(&rig.db.stub.url, &["fleet", "patrol"])
        .env("CLAUDECAT_LLM4CC", rig.path_of("bin/llm4cc"))
        .env("CLAUDECAT_DISPATCH_TIMEOUT_SECS", "1")
        .output()
        .unwrap();
    assert_eq!(code(&o), 0, "{} {}", text(&o.stdout), text(&o.stderr));
    text(&o.stderr)
}

type Record = (String, String, String, i64, Option<i64>);
fn records(rig: &PatrolRig) -> Vec<Record> {
    let db = rig.db.conn.lock().unwrap();
    let mut s = db
        .prepare("SELECT id, session, status, escalated_at, closed_at FROM claudecat_fleet_dispatch_escalations WHERE id<>''")
        .unwrap();
    let rows = s
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

#[test]
fn inbox_dispatch_patrol_records_an_escalation_and_a_later_reply_closes_it() {
    let (rig, _) = overdue_patrol(sqlited());
    patrol_once(&rig);
    let r = records(&rig);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(
        (r[0].0.as_str(), r[0].1.as_str(), r[0].2.as_str()),
        ("3", "alpha", "sent")
    );
    assert!(r[0].4.is_none());
    let ddl: String = rig
        .db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='claudecat_fleet_dispatch_escalations'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for word in ["PRIMARY", "UNIQUE", "NOT NULL", "CHECK"] {
        assert!(!ddl.to_uppercase().contains(word), "{ddl}");
    }
    let covered = |rig: &PatrolRig| -> (i64, i64) {
        rig.db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*), max(escalated_at) FROM claudecat_fleet_dispatch_escalations WHERE board='work' AND id=''",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(covered(&rig).0, 1);
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_dispatch_escalations SET escalated_at=1 WHERE id=''",
    );
    // a reply of another session closes nothing; the addressee's does
    let say = |rig: &PatrolRig, id: u64, author: &str, body: &str| {
        std::fs::write(
            rig.path_of("replies"),
            json!({"board":"work","messages":[{"id":id,"author":author,"body":body,"created_at":1000}],"truncated":false}).to_string(),
        )
        .unwrap();
        patrol_once(rig);
    };
    say(&rig, 6, "stranger", "Re #3\nok");
    assert!(records(&rig)[0].4.is_none());
    assert_eq!(covered(&rig).0, 1, "one coverage row, updated");
    assert!(covered(&rig).1 > 1);
    say(&rig, 7, "alpha", "Re #3\nok");
    assert!(records(&rig)[0].4.is_some());
    assert_eq!(
        std::fs::read_to_string(rig.path_of("posts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn inbox_dispatch_patrol_leaves_unconfirmed_when_the_post_fails_and_the_sender_may_cancel() {
    let (rig, _) = overdue_patrol(sqlited());
    std::fs::write(rig.path_of("post-fails"), "").unwrap();
    let err = patrol_once(&rig);
    assert!(err.contains("dispatch notice unconfirmed work #3"), "{err}");
    assert_eq!(records(&rig)[0].2, "unconfirmed");
    std::fs::write(
        rig.path_of("replies"),
        json!({"board":"work","messages":[{"id":8,"author":"boss","body":"Re #3\n取消","created_at":1000}],"truncated":false}).to_string(),
    )
    .unwrap();
    patrol_once(&rig);
    assert!(records(&rig)[0].4.is_some());
}

#[test]
fn inbox_dispatch_patrol_posts_once_even_when_the_escalation_table_refuses_everything() {
    let (rig, _) = overdue_patrol(faulty(|_, sql| {
        sql.contains("claudecat_fleet_dispatch_escalations")
            .then(|| "no such table".to_owned())
    }));
    let err = patrol_once(&rig);
    patrol_once(&rig);
    assert!(!err.contains("dispatch check"), "{err}");
    assert_eq!(
        std::fs::read_to_string(rig.path_of("posts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn inbox_dispatch_patrol_writes_a_record_that_failed_on_its_next_round() {
    let inserts = std::sync::atomic::AtomicUsize::new(0);
    let (rig, _) = overdue_patrol(faulty(move |_, sql| {
        (sql.starts_with("INSERT INTO claudecat_fleet_dispatch_escalations")
            && sql.contains("unconfirmed")
            && inserts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0)
            .then(|| "busy".to_owned())
    }));
    let covered = || -> i64 {
        let db = rig.db.conn.lock().unwrap();
        db.query_row(
            "SELECT count(*) FROM claudecat_fleet_dispatch_escalations WHERE id=''",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    patrol_once(&rig);
    // told, not recorded: nothing may call that zero
    assert!(records(&rig).is_empty());
    assert_eq!(covered(), 0);
    patrol_once(&rig);
    let r = records(&rig);
    assert_eq!((r.len(), r[0].0.as_str()), (1, "3"), "{r:?}");
    assert_eq!(covered(), 1);
    patrol_once(&rig);
    assert_eq!(records(&rig).len(), 1);
    assert_eq!(
        std::fs::read_to_string(rig.path_of("posts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn inbox_status_a_bad_stored_row_is_unknown_only_where_its_board_is_watched() {
    let rig = list_rig();
    for (session, squad, wake) in [
        ("alpha", "bsr", "aib:work:alpha"),
        ("beta", "wf", "aib:other:beta"),
    ] {
        register(&rig, "h", session, &["--squad", squad, "--wake-on", wake]);
    }
    exec(&rig.db, ESC_DDL);
    covered(&rig, "work", now());
    covered(&rig, "other", now());
    watch_state(&rig, json!([job(7, "h", "alpha", 100)]));
    let both = || {
        let (rows, _) = status_of(&rig, &[], &[]);
        ["alpha", "beta"].map(|s| {
            let r = row_of(&rows, "h", s);
            (r["overdue"].clone(), r["escalated"].clone())
        })
    };
    assert_eq!(both(), [(json!(1), json!(0)), (json!(0), json!(0))]);
    // told but not on record yet: unknown, however fresh the last complete check is
    exec(
        &rig.db,
        &format!(
            "UPDATE claudecat_fleet_dispatch_watch SET state={}",
            sql_text(
                &json!({"cursor":5,"jobs":[],"unrecorded":[job(7, "h", "alpha", 100)]}).to_string()
            )
        ),
    );
    assert_eq!(both(), [(json!(0), Value::Null), (json!(0), json!(0))]);
    watch_state(&rig, json!([job(7, "h", "alpha", 100)]));
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_dispatch_watch VALUES('other','nonsense')",
    );
    exec(
        &rig.db,
        "INSERT INTO claudecat_fleet_dispatch_escalations (board,id) VALUES('other','x')",
    );
    assert_eq!(both(), [(json!(1), json!(0)), (Value::Null, Value::Null)]);
}

#[test]
fn inbox_status_step_takes_the_first_word_that_applies() {
    let rig = list_rig();
    exec(&rig.db, claudecat::fleet_store::CREATE_SQL);
    exec(&rig.db, WATCH_DDL);
    exec(&rig.db, ESC_DDL);
    let hosts = ["busy", "gone", "failed", "unread", "fresh", "plain"];
    for host in hosts {
        register(&rig, host, "alpha", &["--aib-alias", &format!("at-{host}")]);
    }
    push_watch(&rig, "busy", "alpha", 2, 0, 0);
    push_watch(&rig, "unread", "alpha", 2, 0, 0);
    push_watch(&rig, "plain", "alpha", 0, 0, 0);
    for (host, key, value) in [
        ("failed", "error", json!("pending-unavailable")),
        ("fresh", "no_receipt", json!(true)),
    ] {
        push_watch(&rig, host, "alpha", 0, 0, 0);
        exec(
            &rig.db,
            &format!(
                "UPDATE claudecat_fleet SET payload=json_set(payload,'$.inbox.alpha.{key}',json({})) WHERE host='{host}'",
                sql_text(&value.to_string())
            ),
        );
    }
    mark_asleep(&rig.db, "nobody");
    reply(
        &rig,
        vec![marked(1, &["at-busy"], None, "accepted", Some("at-busy"))],
    );
    let (rows, _) = status_of(&rig, &[], &[]);
    let step = |h: &str| row_of(&rows, h, "alpha")["step"].clone();
    assert_eq!(step("busy"), "in-progress", "{rows:?}");
    assert_eq!(step("gone"), "no-snapshot");
    assert_eq!(step("failed"), "read-failed");
    assert_eq!(step("unread"), "unread");
    assert_eq!(step("fresh"), "no-receipt");
    // no squad: nobody can be escalated to, so it is never clear
    assert_eq!(step("plain"), "unknown");
}

#[test]
fn inbox_dispatch_patrol_that_loses_the_swap_neither_posts_nor_records() {
    let updates = std::sync::atomic::AtomicUsize::new(0);
    let (rig, _) = overdue_patrol(faulty(move |db, sql| {
        // the first update stores the page; before the second, the one that takes the job,
        // another patrol has moved the row on
        if sql.starts_with("UPDATE claudecat_fleet_dispatch_watch")
            && updates.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
        {
            db.execute(
                "UPDATE claudecat_fleet_dispatch_watch SET state='{\"cursor\":6,\"jobs\":[]}'",
                [],
            )
            .unwrap();
        }
        None
    }));
    patrol_once(&rig);
    assert!(!rig.path_of("posts").exists());
    assert!(records(&rig).is_empty());
}

#[test]
fn inbox_status_text_never_carries_control_characters_to_the_terminal() {
    let rig = list_rig();
    register(&rig, "h", "alpha", &[]);
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_sessions_v2 SET session='al' || char(27) || '[2J'",
    );
    let o = rig.run(&["fleet", "inbox", "status"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let out = text(&o.stdout) + &text(&o.stderr);
    assert!(out.contains("al?[2J"), "{out:?}");
    assert!(!out.contains('\u{1b}'), "{out:?}");
}

// ---- acceptance of #31: the inbox end to end, with a real tmux ------------------------------------
//
// The tmux is the real one on a socket of the test's own; in its panes run stand-ins for an agent
// (a python3 called `claude` or `codex` that draws the input box, keeps a claude's pid file and
// writes down every byte it is typed). The board is a file behind an `llm4cc` of the tests that
// keeps llm4cc's contract: `To:` with `all` and `*`, pending from the receipt with at most 1000
// messages looked at, 200 a page, and a receipt that moves only with a contiguous read. Without
// tmux or python3 these tests fail: a skip would pass for evidence.

/// `llm4cc board pending|wait|read|post|dispatch list`, on the files of `stream_msg` and its like.
#[cfg(target_os = "linux")]
const DESK_BOARD: &str = r##"#!/usr/bin/env python3
import json,os,sys,time
H=os.environ["HOME"];S=H+"/fakeboard"
def load(name):
 for _ in range(200):
  try:
   with open(f"{S}/{name}") as f: return json.load(f)
  except ValueError: time.sleep(0.01)
 sys.exit(3)
def save(name,value):
 tmp=f"{S}/{name}.{os.getpid()}"
 with open(tmp,"w") as f: json.dump(value,f)
 os.replace(tmp,f"{S}/{name}")
def flag(name): return os.path.exists(f"{S}/flags/{name}")
def names(body):
 lines=[l.rstrip("\r") for l in body.split("\n")[:2]]
 if lines and lines[0].strip().startswith("Re #") and lines[0].strip()[4:].isdigit(): lines=lines[1:]
 if not lines or lines[0][:3].lower()!="to:": return set()
 return {n.strip().lower() for n in lines[0][3:].split(",") if n.strip()}
args=sys.argv[1:]
def get(name,default=""): return args[args.index(name)+1] if name in args else default
with open(H+"/calls.log","a") as f: f.write(" ".join(args).replace("\n","|")+"\n")
if args[:1]!=["board"]: sys.exit(4)
if flag("fail_all"): sys.exit(3)
verb,board=args[1],args[2]
if verb=="dispatch":
 with open(H+"/reply") as f: print(f.read())
 sys.exit(0)
to=[n.strip() for n in get("--to").split(",") if n.strip()]
mine={n.lower() for n in to}
def ours(m): return bool(names(m["body"])&(mine|{"all","*"}))
def since(n): return sorted((m for m in load("messages.json") if m["board"]==board and m["id"]>n),key=lambda m:m["id"])
if verb=="pending":
 if flag("fail_pending"): sys.exit(3)
 reader=get("--reader",to[0]);receipt=load("receipts.json").get(reader,{}).get(board)
 all_=since(receipt or 0);seen=all_[-50:] if receipt is None else all_[:1000]
 print(json.dumps({"reader":reader,"to":to,"failed":[],"boards":[{"board":board,"receipt":receipt,
  "no_receipt":receipt is None,"truncated":receipt is None or len(all_)>len(seen),"pending":[m for m in seen if ours(m)]}]}))
elif verb=="read":
 if "--since" in args:
  start=int(get("--since"));rest=since(start);page=rest[:200];more=len(rest)>200
 else:
  rest=since(0);page=rest[-int(get("--last","20")):];start=page[0]["id"]-1 if page else 0;more=False
 reader=get("--reader")
 if reader and page:
  receipts=load("receipts.json");old=receipts.setdefault(reader,{}).get(board)
  if old is None or start<=old<page[-1]["id"]:
   receipts[reader][board]=page[-1]["id"];save("receipts.json",receipts)
 print(json.dumps({"board":board,"messages":[m for m in page if not to or ours(m)],"truncated":more}))
elif verb=="post":
 every=load("messages.json")
 every.append({"board":board,"id":max([m["id"] for m in every],default=0)+1,"author":get("--author"),
  "body":"To: "+get("--to")+"\n"+get("--body"),"created_at":int(time.time()*1000)})
 save("messages.json",every)
 with open(H+"/posts","a") as f: f.write(" ".join(args).replace("\n","|")+"\n")
elif verb=="wait":
 if "--no-receipt" not in args or "--reader" in args: sys.exit(5)
 if flag("fail_wait"): sys.exit(3)
 path=get("--cursor-file");end=time.time()+int(get("--timeout"))
 def keep(n):
  with open(path,"w") as f: f.write(f"{n}\n")
 if not os.path.exists(path): keep(max([m["id"] for m in since(0)],default=0))
 with open(path) as f: at=int(f.read())
 while True:
  rest=since(at);page=rest[:200];hits=[m for m in page if ours(m)];more=len(rest)>200
  if hits: print(json.dumps({"board":board,"cursor":page[-1]["id"],"messages":hits,"truncated":more}));sys.exit(0)
  if page: at=page[-1]["id"];keep(at)
  if more or time.time()>=end: break
  time.sleep(0.1)
 print(json.dumps({"board":board,"cursor":at,"messages":[],"truncated":more}));sys.exit(124)
else: sys.exit(4)
"##;

/// The agent in a pane: `<claude|codex> agent.py <label> <claude|codex>`. Every byte typed goes to
/// `agents/<label>.keys`, every line submitted to `agents/<label>.lines`; `agents/<label>.mode`
/// makes it `busy` or puts a `dialog` on its screen.
#[cfg(target_os = "linux")]
const DESK_AGENT: &str = r##"import codecs,json,os,select,sys,time,tty
label,program=sys.argv[1:3]
home=os.environ["HOME"];me=f"{home}/agents/{label}"
claude=program=="claude"
decode=codecs.getincrementaldecoder("utf-8")().decode
typed="";said=[];until=0.0;shown=None
def mode():
 try:
  with open(me+".mode") as f: wanted=f.read().strip()
 except FileNotFoundError: wanted=""
 return wanted or ("busy" if time.time()<until else "idle")
def draw(now):
 if claude:
  where=home+"/.claude/sessions";os.makedirs(where,exist_ok=True)
  status={"busy":"busy","dialog":"waiting"}.get(now,"idle")
  with open(f"{me}.new","w") as f: json.dump({"pid":os.getpid(),"sessionId":label,"cwd":os.getcwd(),"status":status},f)
  os.replace(f"{me}.new",f"{where}/{os.getpid()}.json")
 rule="\u2500"*60;prompt="\u276f\u00a0" if claude else "\u203a ";out=list(said[-3:])
 if now=="busy" and not claude: out.append("\u2022 Working (1s \u2022 esc to interrupt)")
 if now=="dialog": out+=[rule,prompt+"1. Yes","  2. No",rule,"Enter to confirm"]
 else: out+=[rule,prompt+(typed or ("" if claude else "\033[2mAsk Codex to do anything\033[0m")),rule,"  esc to interrupt" if now=="busy" and claude else "  ? for shortcuts"]
 sys.stdout.buffer.write(("\033[2J\033[H"+"\r\n".join(out)).encode());sys.stdout.buffer.flush()
tty.setraw(0)
while True:
 now=mode()
 if (now,typed,len(said))!=shown:
  draw(now);shown=(now,typed,len(said))
  open(me+".ready","w").close()
 if not select.select([0],[],[],0.05)[0]: continue
 raw=os.read(0,65536)
 if not raw: sys.exit(0)
 with open(me+".keys","ab") as f: f.write(raw)
 for c in decode(raw):
  if c in "\r\n":
   if typed:
    with open(me+".lines","a") as f: f.write(typed+"\n")
    said.append(("> " if claude else "\u203a ")+typed);typed="";until=time.time()+1.5
  elif c=="\x15": typed=""
  else: typed+=c
"##;

#[cfg(target_os = "linux")]
struct Desk {
    _server: Server,
    tmux: std::path::PathBuf,
    socket: String,
    rig: PatrolRig,
}

#[cfg(target_os = "linux")]
impl Desk {
    /// A host with an ensure state of this boot, no session registered and an empty board.
    fn new() -> Desk {
        let tmux = real_tmux().expect("these tests need tmux");
        let python = on_path("python3");
        assert!(!python.is_empty(), "these tests need python3");
        let python = std::fs::canonicalize(python).unwrap();
        let rig = PatrolRig::new();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket = format!("claudecat-test-31-{}-{nanos}", std::process::id());
        let quoted = claudecat::fleet_sessions::quote(&tmux.to_string_lossy());
        // `fleet inbox target` names no socket: it is given the test's, never the default one
        write_program(
            &rig.path_of("bin/tmux"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = -L ] || set -- -L {socket} \"$@\"\n[ \"$2\" = {socket} ] || exit 97\nexec {quoted} -f /dev/null \"$@\"\n"
            ),
        );
        write_program(&rig.path_of("bin/systemctl"), "#!/bin/sh\nexit 0\n");
        write_program(&rig.path_of("bin/llm4cc"), DESK_BOARD);
        for dir in ["fakeboard/flags", "agents", "real"] {
            std::fs::create_dir_all(rig.path_of(dir)).unwrap();
        }
        std::fs::write(rig.path_of("fakeboard/messages.json"), "[]").unwrap();
        std::fs::write(rig.path_of("fakeboard/receipts.json"), "{}").unwrap();
        std::fs::write(rig.path_of("agent.py"), DESK_AGENT).unwrap();
        for program in ["claude", "codex"] {
            std::fs::copy(&python, rig.path_of(&format!("real/{program}"))).unwrap();
        }
        reply(&rig, vec![]);
        let desk = Desk {
            _server: Server {
                tmux: tmux.clone(),
                socket: socket.clone(),
                home: rig.home.path().to_path_buf(),
            },
            tmux,
            socket,
            rig,
        };
        desk.tmux(&["new-session", "-d", "-s", "setup"]);
        desk.tmux(&["set-option", "-g", "default-shell", "/bin/sh"]);
        let o = desk.run(&["fleet", "ensure"]);
        assert_eq!(code(&o), 0, "{} {}", text(&o.stdout), text(&o.stderr));
        desk
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = self.rig.command(&self.rig.db.stub.url, args);
        c.env("CLAUDECAT_TMUX_SOCKET_NAME", &self.socket)
            .env("CLAUDECAT_LLM4CC", self.rig.path_of("bin/llm4cc"))
            .env_remove("TMUX")
            .env_remove("TMUX_PANE");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn tmux(&self, args: &[&str]) -> String {
        let o = Command::new(&self.tmux)
            .args(["-f", "/dev/null", "-L", &self.socket])
            .args(args)
            .env("HOME", self.rig.home.path())
            .env("PATH", &self.rig.path)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap();
        assert!(o.status.success(), "tmux {args:?}: {}", text(&o.stderr));
        text(&o.stdout).trim().to_owned()
    }

    /// `session` registered on this host in `work/<dir>`, read up to message 0 of `work`.
    fn register(&self, session: &str, dir: &str, extra: &[&str]) {
        register(&self.rig, &this_host(), session, extra);
        let dir = self.rig.path_of(&format!("work/{dir}"));
        std::fs::create_dir_all(&dir).unwrap();
        exec(
            &self.rig.db,
            &format!(
                "UPDATE claudecat_fleet_sessions_v2 SET dir={} WHERE session='{session}'",
                sql_text(&dir.to_string_lossy())
            ),
        );
        stream_receipt(&self.rig, session, "work", Some(0));
    }

    /// The agent `label` started in `pane`, from its shell; waits until it is drawn.
    fn start_agent(&self, pane: &str, label: &str, program: &str) {
        let _ = std::fs::remove_file(self.rig.path_of(&format!("agents/{label}.ready")));
        let line = format!(
            "{} {} {label} {program}",
            self.rig.path_of(&format!("real/{program}")).display(),
            self.rig.path_of("agent.py").display()
        );
        self.tmux(&["send-keys", "-t", pane, "-l", "--", &line]);
        self.tmux(&["send-keys", "-t", pane, "Enter"]);
        let ready = self.rig.path_of(&format!("agents/{label}.ready"));
        assert!(wait_until(|| ready.exists()), "{}", self.screen(pane));
    }

    /// A pane of `session` (its first, or one split off) in `work/<dir>` with an agent in it.
    fn agent(&self, session: &str, dir: &str, label: &str, program: &str) -> String {
        let dir = self.rig.path_of(&format!("work/{dir}"));
        let dir = dir.to_str().unwrap();
        let there = self
            .tmux(&["list-sessions", "-F", "#{session_name}"])
            .lines()
            .any(|s| s == session);
        let mut args = if there {
            vec!["split-window", "-d", "-v", "-t", session]
        } else {
            vec!["new-session", "-d", "-s", session, "-x", "400", "-y", "60"]
        };
        args.extend(["-c", dir, "-P", "-F", "#{pane_id}"]);
        let pane = self.tmux(&args);
        self.start_agent(&pane, label, program);
        pane
    }

    fn screen(&self, pane: &str) -> String {
        self.tmux(&["capture-pane", "-p", "-t", pane])
    }

    /// Waits until the shell of `pane` is in front again.
    fn pane_shell(&self, pane: &str) {
        let name = || {
            self.tmux(&[
                "display-message",
                "-p",
                "-t",
                pane,
                "#{pane_current_command}",
            ])
        };
        assert!(wait_until(|| name() == "sh"), "{}", name());
        // raw mode died with the agent
        self.tmux(&["send-keys", "-t", pane, "-l", "--", "stty sane"]);
        self.tmux(&["send-keys", "-t", pane, "C-j"]);
        quiet_for(1);
    }

    fn mode(&self, pane: &str, label: &str, mode: &str, drawn: &str) {
        std::fs::write(self.rig.path_of(&format!("agents/{label}.mode")), mode).unwrap();
        assert!(
            wait_until(|| self.screen(pane).contains(drawn)),
            "{}",
            self.screen(pane)
        );
    }

    /// The bytes typed into an agent so far, by anyone.
    fn keys(&self, label: &str) -> Vec<u8> {
        std::fs::read(self.rig.path_of(&format!("agents/{label}.keys"))).unwrap_or_default()
    }

    /// The lines submitted to an agent so far.
    fn lines(&self, label: &str) -> Vec<String> {
        std::fs::read_to_string(self.rig.path_of(&format!("agents/{label}.lines")))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// One round of the watcher that may type, and what it complained of.
    fn deliver(&self, session: &str) -> String {
        let o = self.run(&[
            "fleet",
            "inbox",
            "watch",
            "--session",
            session,
            "--once",
            "--deliver",
        ]);
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        text(&o.stderr)
    }

    /// The patrol's own way to a pane: a round of `fleet ensure`.
    fn ensure(&self) -> String {
        let o = self.run(&["fleet", "ensure"]);
        text(&o.stdout) + &text(&o.stderr)
    }

    fn say(&self, id: u64, body: &str) {
        stream_msg(&self.rig, "work", id, "boss", body);
    }

    /// What an agent does with a wake: works on it for a moment (the stand-in is busy for 1.5 s)
    /// and reads the board itself, from its receipt, as its own name.
    fn reads(&self, reader: &str) {
        quiet_for(2);
        let since = self.receipt(reader).to_string();
        let o = Command::new(self.rig.path_of("bin/llm4cc"))
            .args(["board", "read", "work", "--since", &since])
            .args(["--reader", reader, "--json"])
            .env("HOME", self.rig.home.path())
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
    }

    fn receipt(&self, reader: &str) -> u64 {
        let path = self.rig.path_of("fakeboard/receipts.json");
        let all: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        all[reader]["work"].as_u64().unwrap()
    }

    fn target(&self, session: &str, extra: &[&str]) -> Output {
        let mut args = vec!["fleet", "inbox", "target", "--session", session, "--json"];
        args.extend(extra);
        self.run(&args)
    }

    fn pin(&self, session: &str, pane: &str) {
        let o = self.target(session, &["--pane", pane, "--apply"]);
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    }

    fn reason(&self, session: &str) -> String {
        let o = self.target(session, &[]);
        let v: Value = serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", text(&o.stderr)));
        v["reason"].as_str().unwrap().to_owned()
    }

    /// The watcher left running, every five seconds, its words in `watcher.err`.
    fn watcher(&self, session: &str) -> KillChild {
        use std::os::unix::process::CommandExt;
        let err = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.rig.path_of("watcher.err"))
            .unwrap();
        KillChild(Some(
            self.command(&[
                "fleet",
                "inbox",
                "watch",
                "--session",
                session,
                "--deliver",
                "--interval",
                "5",
                "--max-backoff",
                "5",
            ])
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(err)
            .spawn()
            .unwrap(),
        ))
    }
}

/// `ok` within a minute: a round of the watcher, the wait before its keys and their watching.
#[cfg(target_os = "linux")]
fn soon(mut ok: impl FnMut() -> bool) -> bool {
    (0..4).any(|_| wait_until(&mut ok))
}

#[cfg(target_os = "linux")]
fn quiet_for(secs: u64) {
    std::thread::sleep(std::time::Duration::from_secs(secs));
}

/// Scenario 1: personal, group and broadcast mail reach the sessions named and no other.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_two_sessions_of_a_host_get_only_their_own_mail() {
    let desk = Desk::new();
    for (session, program) in [("alpha", "claude"), ("beta", "codex")] {
        let wake = format!("aib:work:{session},team");
        desk.register(session, session, &["--group", "team", "--wake-on", &wake]);
        desk.agent(session, session, session, program);
    }
    let mut want = [0, 0];
    for (id, body, alpha, beta) in [
        (1, "To: gamma\nnot theirs", 0, 0),
        (2, "to nobody at all", 0, 0),
        (3, "To: alpha\npersonal", 1, 0),
        (4, "To: BETA\npersonal", 0, 1),
        (5, "To: alpha2,team-x\nwhole names only", 0, 0),
        (6, "To: team\ngroup", 1, 1),
        (7, "Re #3\nTo: all\nbroadcast", 1, 1),
        (8, "To: *\nbroadcast", 1, 1),
    ] {
        desk.say(id, body);
        for (i, (session, n)) in [("alpha", alpha), ("beta", beta)].into_iter().enumerate() {
            let err = desk.deliver(session);
            want[i] += n;
            let lines = desk.lines(session);
            assert_eq!(lines.len(), want[i], "#{id} {session}: {lines:?} {err}");
            if n == 1 {
                let last = lines.last().unwrap();
                assert!(
                    last.contains(&format!("#{id} 起給 {session},team")),
                    "{last}"
                );
                assert!(last.contains(&format!("--reader {session} ")), "{last}");
            }
            // a wake is no read: the receipt moves only when the agent reads
            assert!(desk.receipt(session) < id);
            desk.reads(session);
            assert_eq!(desk.receipt(session), id);
        }
    }
    // nothing of a message is typed, only its number
    let typed = [desk.keys("alpha"), desk.keys("beta")].concat();
    let typed = String::from_utf8(typed).unwrap();
    assert!(!typed.contains("personal") && !typed.contains("broadcast"));
}

/// Scenario 1, as documented: mail to a name that `wake_on` leaves out is seen and wakes nobody.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_group_mail_outside_wake_on_is_unread_but_types_nothing() {
    let desk = Desk::new();
    desk.register(
        "alpha",
        "a",
        &["--group", "team", "--wake-on", "aib:work:alpha"],
    );
    desk.agent("alpha", "a", "a", "claude");
    desk.say(1, "To: team\ngroup");
    desk.deliver("alpha");
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [1]);
    assert!(desk.keys("a").is_empty());
    desk.say(2, "To: alpha\npersonal");
    desk.deliver("alpha");
    assert_eq!(desk.lines("a").len(), 1);
}

/// Scenario 2: two agents in one directory of one session. Unbound nobody is typed into, bound
/// only the bound one is, whichever pane has the focus and whichever way the wake comes.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_of_two_panes_only_the_bound_one_is_typed_into() {
    for programs in [
        ["claude", "claude"],
        ["claude", "codex"],
        ["codex", "codex"],
    ] {
        let desk = Desk::new();
        desk.register("alpha", "same", &["--wake-on", "aib:work:alpha"]);
        let a = desk.agent("alpha", "same", "a", programs[0]);
        let b = desk.agent("alpha", "same", "b", programs[1]);
        assert_eq!(desk.reason("alpha"), "ambiguous");
        desk.say(1, "To: alpha\none");
        assert!(desk.deliver("alpha").contains("ambiguous"));
        desk.ensure();
        assert!(desk.keys("a").is_empty() && desk.keys("b").is_empty());

        desk.pin("alpha", &b);
        assert_eq!(desk.reason("alpha"), "explicit");
        desk.tmux(&["select-pane", "-t", &a]);
        let err = desk.deliver("alpha");
        assert_eq!(desk.lines("b").len(), 1, "{programs:?} {err}");
        desk.reads("alpha");
        desk.say(2, "To: alpha\ntwo");
        let said = desk.ensure();
        assert_eq!(desk.lines("b").len(), 2, "{programs:?} {said}");
        desk.reads("alpha");
        assert!(desk.keys("a").is_empty(), "{programs:?}");

        // the other one chosen, the keys follow
        let before = desk.keys("b");
        desk.pin("alpha", &a);
        desk.say(3, "To: alpha\nthree");
        let err = desk.deliver("alpha");
        assert_eq!(desk.lines("a").len(), 1, "{programs:?} {err}");
        assert_eq!(desk.keys("b"), before, "{programs:?}");
    }
}

/// Scenario 3: a draft, a dialog, a busy agent, copy mode and somebody at the keyboard each hold
/// the wake back without a key, and it comes once they are gone.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_draft_a_dialog_or_a_busy_target_is_left_alone_until_clear() {
    for program in ["claude", "codex"] {
        let desk = Desk::new();
        desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
        let pane = desk.agent("alpha", "a", "a", program);
        let mut id = 0;
        let mut held = |what: &str, undo: &dyn Fn()| {
            id += 1;
            desk.say(id, "To: alpha\nwork");
            let (keys, lines) = (desk.keys("a"), desk.lines("a").len());
            for _ in 0..2 {
                desk.deliver("alpha");
                desk.ensure();
            }
            assert_eq!(desk.keys("a"), keys, "{program}: typed over {what}");
            assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [id]);
            undo();
            let err = desk.deliver("alpha");
            assert_eq!(desk.lines("a").len(), lines + 1, "{program} {what}: {err}");
            assert!(desk.lines("a")[lines].contains(&format!("#{id} ")));
            desk.reads("alpha");
        };
        desk.tmux(&["send-keys", "-t", &pane, "-l", "--", "half a thought"]);
        assert!(wait_until(|| desk.screen(&pane).contains("half a thought")));
        held("a draft", &|| {
            assert!(desk.screen(&pane).contains("half a thought"));
            desk.tmux(&["send-keys", "-t", &pane, "C-u"]);
            assert!(wait_until(|| !desk
                .screen(&pane)
                .contains("half a thought")));
        });
        desk.mode(&pane, "a", "dialog", "1. Yes");
        held("a dialog", &|| desk.mode(&pane, "a", "", "for shortcuts"));
        desk.mode(&pane, "a", "busy", "esc to interrupt");
        held("a busy agent", &|| {
            desk.mode(&pane, "a", "", "for shortcuts")
        });
        desk.tmux(&["copy-mode", "-t", &pane]);
        held("copy mode", &|| {
            desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
        });
        assert!(!desk.lines("a").iter().any(|l| l.contains("half a thought")));
    }
}

/// Scenario 3: a person at the session's keyboard a moment ago, with nothing in the box yet.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_session_somebody_is_at_is_left_alone_until_they_leave() {
    assert!(!on_path("script").is_empty(), "this test needs script");
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    desk.agent("alpha", "a", "a", "claude");
    // the board is known to ensure (see `acceptance_31_a_wake_put_off_survives_the_patrols_first_sight_of_the_board` below for where it is not)
    desk.ensure();
    let attach = format!(
        "stty rows 60 cols 400; exec {} -f /dev/null -L {} attach-session -t alpha",
        desk.tmux.display(),
        desk.socket
    );
    let mut client = Command::new("script")
        .args(["-q", "-c", &attach, "/dev/null"])
        .env("HOME", desk.rig.home.path())
        .env("TERM", "xterm-256color")
        .env_remove("TMUX")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut keyboard = client.stdin.take().unwrap();
    let client = ChildGuard(client);
    let attached = || desk.tmux(&["list-clients", "-F", "#{client_session}"]) == "alpha";
    assert!(wait_until(attached));
    // typed at the terminal and taken back, as a person does
    keyboard.write_all(b"hm\x15").unwrap();
    assert!(wait_until(|| desk.keys("a") == b"hm\x15"));
    desk.say(1, "To: alpha\nwork");
    desk.deliver("alpha");
    desk.ensure();
    assert_eq!(desk.keys("a"), b"hm\x15");
    drop((keyboard, client));
    assert!(wait_until(|| !attached()));
    let err = desk.deliver("alpha");
    assert_eq!(desk.lines("a").len(), 1, "{err}");
}

/// Scenario 4: watching, the wake, the read, the acceptance and the end each move a number of
/// their own, and where one cannot be told it is null and the row is not clear.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_every_step_has_its_own_evidence_and_unknown_is_never_zero() {
    let desk = Desk::new();
    let rig = &desk.rig;
    for sql in [WATCH_DDL, ESC_DDL] {
        exec(&rig.db, sql);
    }
    mark_asleep(&rig.db, "nobody");
    covered(rig, "work", now());
    desk.register(
        "alpha",
        "a",
        &["--squad", "bsr", "--wake-on", "aib:work:alpha"],
    );
    let pane = desk.agent("alpha", "a", "a", "claude");
    let row = || status_of(rig, &[], &[]).0.remove(0);
    let steps = |r: &Value| {
        (
            r["unread"].as_u64(),
            r["awaiting_acceptance"].as_u64(),
            r["in_progress"].as_u64(),
            r["step"].as_str().unwrap().to_owned(),
        )
    };
    let told = |u, a, d, s: &str| (Some(u), Some(a), Some(d), s.to_owned());

    // nobody listens yet
    let r = row();
    assert_eq!(
        (r["watch"].as_str(), &r["unread"]),
        (Some("unknown"), &Value::Null)
    );
    assert_eq!(r["step"], "not-watching");
    // listened and nothing there: the one state that is clear
    desk.deliver("alpha");
    assert_eq!(steps(&row()), told(0, 0, 0, "clear"));

    // listened, not reminded: the target is busy
    desk.mode(&pane, "a", "busy", "esc to interrupt");
    desk.say(1, "To: alpha\n[dispatch] work");
    reply(rig, vec![marked(1, &["alpha"], None, "open", None)]);
    desk.deliver("alpha");
    assert!(desk.lines("a").is_empty());
    assert_eq!(steps(&row()), told(1, 1, 0, "awaiting"));
    // reminded, not read
    desk.mode(&pane, "a", "", "for shortcuts");
    desk.deliver("alpha");
    assert_eq!((desk.lines("a").len(), desk.receipt("alpha")), (1, 0));
    assert_eq!(steps(&row()), told(1, 1, 0, "awaiting"));
    let sent: String = rig
        .db
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT status FROM claudecat_fleet_dispatch_delivery WHERE id='1' AND session='alpha'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sent, "woken");
    // read, not accepted
    desk.reads("alpha");
    desk.deliver("alpha");
    assert_eq!(steps(&row()), told(0, 1, 0, "awaiting"));
    // accepted, not done
    reply(
        rig,
        vec![marked(1, &["alpha"], None, "accepted", Some("alpha"))],
    );
    assert_eq!(steps(&row()), told(0, 0, 1, "in-progress"));
    reply(
        rig,
        vec![marked(1, &["alpha"], None, "done", Some("alpha"))],
    );
    assert_eq!(steps(&row()), told(0, 0, 0, "clear"));

    // the board is out of reach: nothing is known, what was known is no number
    stream_flag(rig, "fail_all", true);
    let o = desk.run(&["fleet", "inbox", "watch", "--session", "alpha", "--once"]);
    assert_ne!(code(&o), 0);
    let r = row();
    assert_eq!(
        (&r["unread"], &r["step"]),
        (&Value::Null, &json!("read-failed"))
    );
    assert!(
        r["awaiting_acceptance"].is_null() && r["in_progress"].is_null(),
        "{r}"
    );
    stream_flag(rig, "fail_all", false);
    // no receipt
    stream_receipt(rig, "alpha", "work", None);
    desk.deliver("alpha");
    let r = row();
    assert_eq!(
        (&r["unread"], &r["step"]),
        (&Value::Null, &json!("no-receipt"))
    );
    // a watcher that went silent: its last numbers, zero among them, are too old to count
    stream_receipt(rig, "alpha", "work", Some(1));
    desk.deliver("alpha");
    assert_eq!(steps(&row()), told(0, 0, 0, "clear"));
    let path = rig.path_of("data/inbox-watch-alpha.json");
    let mut obs = stream_obs(rig, "alpha");
    for key in ["checked", "success", "deadline"] {
        obs[key] = json!(obs[key].as_u64().unwrap() - 7200);
    }
    obs["once"] = json!(false);
    std::fs::write(path, obs.to_string()).unwrap();
    let r = row();
    assert_eq!(
        (&r["watch"], &r["unread"]),
        (&json!("lost"), &Value::Null),
        "{r}"
    );
    assert_ne!(r["step"], "clear", "{r}");
}

/// Scenario 5: the watcher is killed and started again with the board out of reach: what came in
/// between wakes once, and what is seen twice wakes nobody again.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_killed_watcher_catches_up_and_wakes_once() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    desk.agent("alpha", "a", "a", "claude");
    let woken = |n: usize| {
        assert!(
            soon(|| desk.lines("a").len() >= n),
            "{:?}\n{}",
            desk.lines("a"),
            std::fs::read_to_string(desk.rig.path_of("watcher.err")).unwrap()
        );
        assert_eq!(desk.lines("a").len(), n);
    };
    let watcher = desk.watcher("alpha");
    desk.say(1, "To: alpha\none");
    woken(1);
    desk.reads("alpha");
    quiet_for(8);
    drop(watcher); // SIGKILL
    for id in 2..=4 {
        desk.say(id, "To: alpha\nwhile it was dead");
    }
    stream_flag(&desk.rig, "fail_all", true);
    let watcher = desk.watcher("alpha");
    let failed = || stream_obs(&desk.rig, "alpha")["error"] == "pending-unavailable";
    assert!(wait_until(failed));
    quiet_for(8);
    assert_eq!(desk.lines("a").len(), 1);
    stream_flag(&desk.rig, "fail_all", false);
    woken(2);
    assert!(desk.lines("a")[1].contains("#2 "));
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [2, 3, 4]);
    // unread still, over several rounds
    quiet_for(15);
    assert_eq!(desk.lines("a").len(), 2);
    drop(watcher);
    // the same messages once more, from the first
    for cursor in stream_cursors(&desk.rig, "alpha") {
        std::fs::write(cursor, "0\n").unwrap();
    }
    let _watcher = desk.watcher("alpha");
    quiet_for(15);
    assert_eq!(desk.lines("a").len(), 2);
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [2, 3, 4]);
    // and it still listens
    desk.reads("alpha");
    desk.say(5, "To: alpha\nnew");
    woken(3);
    assert!(desk.lines("a")[2].contains("#5 "));
}

/// Scenario 5: a watcher stopped in its tracks, as by a host asleep, with more than a page of
/// messages when it goes on. (SIGSTOP: the machine's clocks go on, as they do not in a sleep.)
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_frozen_watcher_catches_up_over_pages() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    desk.agent("alpha", "a", "a", "codex");
    let watcher = desk.watcher("alpha");
    let group = -(watcher.0.as_ref().unwrap().id() as i32);
    let listening = || desk.rig.path_of("data/inbox-watch-alpha.json").exists();
    assert!(wait_until(listening));
    // SAFETY: `kill(2)` on the group the watcher was started in.
    assert_eq!(unsafe { libc::kill(group, libc::SIGSTOP) }, 0);
    let all: Vec<Value> = (1..=450_u64)
        .map(|id| {
            let to = if id == 220 || id == 450 { "alpha" } else { "other" };
            json!({"board":"work","id":id,"author":"boss","body":format!("To: {to}\nx"),"created_at":id})
        })
        .collect();
    let path = desk.rig.path_of("fakeboard/messages.json");
    std::fs::write(path, json!(all).to_string()).unwrap();
    quiet_for(10);
    assert!(desk.keys("a").is_empty());
    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(group, libc::SIGCONT) }, 0);
    assert!(soon(|| !desk.lines("a").is_empty()));
    assert!(
        desk.lines("a")[0].contains("#220 "),
        "{:?}",
        desk.lines("a")
    );
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [220, 450]);
    // all of it read as the line says: the rest of the pages wakes nobody
    for _ in 0..3 {
        desk.reads("alpha");
    }
    assert_eq!(desk.receipt("alpha"), 450);
    quiet_for(20);
    assert_eq!(desk.lines("a").len(), 1);
}

/// Scenario 5, the worst moment: killed after the Enter and before the wake is on record, again
/// and again. The batch may be typed again after a restart, at most three times in all, and
/// what is typed only says to read the board.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_watcher_killed_after_every_enter_wakes_three_times_at_most() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    desk.agent("alpha", "a", "a", "claude");
    desk.say(1, "To: alpha\none");
    let mut killed_after_enter = 0;
    for _ in 0..5 {
        let before = desk.lines("a").len();
        let watcher = desk.watcher("alpha");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while desk.lines("a").len() == before && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(watcher);
        killed_after_enter += usize::from(desk.lines("a").len() > before);
        // the stand-in works on a line for 1.5 s
        quiet_for(3);
    }
    let lines = desk.lines("a");
    assert!(killed_after_enter >= 1, "nothing was typed");
    assert!(lines.len() <= 3, "{lines:?}");
    for line in &lines {
        assert!(
            line.starts_with("[claudecat wake] 看 work 板 #1 起給 alpha 的新訊息（aib read work"),
            "{line}"
        );
    }
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [1], "still unread");
    eprintln!("typed {} times", lines.len());
}

/// Scenarios 6 and 7: an overdue dispatch is told once, to whoever is the flagship then, and the
/// notice wakes that flagship's pane and not the one's before; an announcement and a broadcast
/// are never told of.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_an_overdue_dispatch_wakes_the_flagship_of_the_day_once() {
    let desk = Desk::new();
    let me = this_host();
    desk.rig.host(&me, "u@me");
    desk.rig.host("gpu", "u@gpu");
    assert_eq!(code(&desk.rig.assign(".", "gpu")), 0);
    for (session, extra) in [
        ("old", &["--flagship"][..]),
        ("new", &[]),
        ("alpha", &["--disable"]),
    ] {
        let wake = format!("aib:work:{session}");
        let mut args = vec!["--squad", "bsr", "--wake-on", &wake];
        args.extend(extra);
        desk.register(session, session, &args);
        desk.agent(session, session, session, "claude");
    }
    let patrol = || {
        let o = desk
            .command(&["fleet", "patrol"])
            .env("CLAUDECAT_DISPATCH_TIMEOUT_SECS", "1")
            .output()
            .unwrap();
        let err = text(&o.stderr);
        assert!(!err.contains("dispatch check"), "{err}");
        text(&o.stdout) + &err
    };
    let posts = || {
        std::fs::read_to_string(desk.rig.path_of("posts"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("--author fleet-dispatch"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let rounds = || {
        let mut said = String::new();
        for _ in 0..3 {
            said += &patrol();
        }
        said + &desk.deliver("old") + &desk.deliver("new")
    };
    let woken = || (desk.lines("old").len(), desk.lines("new").len());
    desk.say(1, "To: nobody\nthe tail the patrol starts from");
    patrol();
    desk.say(2, "To: alpha\nan announcement, 派工給大家");
    desk.say(3, "To: all\n[dispatch] everyone");
    let said = rounds();
    assert_eq!(posts(), [""; 0], "{said}");
    // the broadcast is mail to both all the same
    assert_eq!(woken(), (1, 1), "{said}");
    let read = || {
        desk.reads("old");
        desk.reads("new");
    };
    read();
    desk.say(4, "To: alpha\n[dispatch] one");
    let said = rounds();
    assert_eq!(posts().len(), 1, "{said}");
    assert!(posts()[0].contains("--to old ") && posts()[0].contains("work #4 "));
    assert_eq!(woken(), (2, 1), "{said}");
    read();
    let to = format!("{me}/new");
    let (rc, _, err) = coord(&desk.rig.db, &["transfer", "--squad", "bsr", "--to", &to]);
    assert_eq!(rc, 0, "{err}");
    let before = desk.keys("old");
    desk.say(6, "To: alpha\n[dispatch] two");
    let said = rounds();
    assert_eq!(posts().len(), 2, "{said}");
    assert!(posts()[1].contains("--to new ") && posts()[1].contains("work #6 "));
    assert_eq!(woken(), (2, 2), "{said}");
    assert_eq!(desk.keys("old"), before);
    assert!(
        desk.keys("alpha").is_empty(),
        "a disabled session was typed into"
    );
}

/// Scenario 7: the agent restarted in its pane is still the target, remembered or chosen, and gets
/// its mail once. The pane closed and made again is another target: nobody is typed into, the
/// neighbour least of all, until the pane is chosen again.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_restarted_agent_stays_the_target_and_a_rebuilt_pane_waits_to_be_chosen() {
    let desk = Desk::new();
    desk.register("alpha", "same", &["--wake-on", "aib:work:alpha"]);
    let a = desk.agent("alpha", "same", "a", "claude");
    // first seen alone: remembered without being chosen
    desk.say(1, "To: alpha\none");
    desk.deliver("alpha");
    assert_eq!(desk.lines("a").len(), 1);
    desk.reads("alpha");
    let restart = |pane: &str, label: &str| {
        let pid = desk.tmux(&["display-message", "-p", "-t", pane, "#{pane_pid}"]);
        let agent = procs().foreground_pid(pid.parse().unwrap()).unwrap();
        // SAFETY: `kill(2)` on the stand-in this test started in its own pane.
        assert_eq!(unsafe { libc::kill(agent as i32, libc::SIGKILL) }, 0);
        desk.pane_shell(pane);
        desk.start_agent(pane, label, "claude");
    };
    let refused = |labels: &[&str]| {
        let before: Vec<_> = labels.iter().map(|l| desk.keys(l)).collect();
        assert_eq!(desk.reason("alpha"), "target-changed");
        assert!(desk.deliver("alpha").contains("target-changed"));
        let said = desk.ensure();
        assert!(said.contains("target-changed"), "{said}");
        let after: Vec<_> = labels.iter().map(|l| desk.keys(l)).collect();
        assert_eq!(before, after);
    };
    let before = desk.keys("a");
    restart(&a, "a2");
    desk.say(2, "To: alpha\ntwo");
    assert_eq!(desk.reason("alpha"), "unique");
    desk.deliver("alpha");
    desk.ensure();
    assert_eq!((desk.lines("a2").len(), desk.keys("a")), (1, before));
    desk.reads("alpha");
    desk.pin("alpha", &a);

    let _b = desk.agent("alpha", "same", "b", "claude");
    desk.tmux(&["kill-pane", "-t", &a]);
    desk.say(3, "To: alpha\nthree");
    // the neighbour is the only candidate left, and is still not the one that was chosen
    refused(&["a2", "b"]);
    let c = desk.agent("alpha", "same", "c", "claude");
    refused(&["a2", "b", "c"]);
    desk.pin("alpha", &c);
    desk.deliver("alpha");
    assert_eq!((desk.lines("c").len(), desk.lines("b").len()), (1, 0));
    desk.reads("alpha");

    // chosen, and restarted beside the neighbour: the neighbour gets nothing
    restart(&c, "c2");
    desk.say(4, "To: alpha\nfour");
    assert_eq!(desk.reason("alpha"), "explicit");
    desk.deliver("alpha");
    desk.ensure();
    assert_eq!((desk.lines("c2").len(), desk.lines("c").len()), (1, 1));
    assert_eq!(desk.keys("b"), b"");
}

/// A session its mail does not reach is told of in the second round of ensure: the notice wakes
/// the squad's flagship, and where there is nobody to tell, stderr says so.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_session_its_mail_does_not_reach_is_told_to_the_flagship_once() {
    for squad in [true, false] {
        let desk = Desk::new();
        let of = |extra: &[&'static str]| {
            let squad: &[&str] = if squad { &["--squad", "bsr"] } else { &[] };
            [squad, extra].concat()
        };
        desk.register("alpha", "alpha", &of(&["--wake-on", "aib:work:alpha"]));
        let mut lead = of(&["--wake-on", "aib:work:lead"]);
        if squad {
            lead.push("--flagship");
        }
        desk.register("lead", "lead", &lead);
        desk.agent("lead", "lead", "lead", "claude");
        let a = desk.agent("alpha", "alpha", "a", "claude");
        desk.pin("alpha", &a);
        desk.ensure();
        desk.agent("alpha", "alpha", "b", "claude");
        desk.tmux(&["kill-pane", "-t", &a]);
        let posts = || {
            std::fs::read_to_string(desk.rig.path_of("posts"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let nobody = "fleet ensure: alpha: unreached:target-changed: nobody to tell";
        let said = desk.ensure();
        assert!(posts().is_empty() && !said.contains(nobody), "{said}");
        let o = desk.run(&["fleet", "ensure"]);
        let err = text(&o.stderr);
        assert_eq!(code(&o), 0, "{err}");
        assert_eq!(posts().len(), usize::from(squad), "{:?}", posts());
        assert_eq!(err.contains(nobody), !squad, "{err}");
        if squad {
            let post = &posts()[0];
            assert!(post.contains("board post work --to lead "), "{post}");
            assert!(post.contains("/alpha：從 "), "{post}");
            for _ in 0..2 {
                desk.ensure();
            }
            assert_eq!(posts().len(), 1);
            assert_eq!(desk.lines("lead").len(), 1, "the notice wakes the flagship");
        }
        assert!(desk.keys("b").is_empty(), "nobody chose that pane");
    }
}

/// `ids` on the board, the last of them for alpha and the others for somebody else.
#[cfg(target_os = "linux")]
fn last_one_is_alphas(desk: &Desk, ids: u64) {
    let all: Vec<Value> = (1..=ids)
        .map(|id| {
            let to = if id == ids { "alpha" } else { "other" };
            json!({"board":"work","id":id,"author":"boss","body":format!("To: {to}\nx"),"created_at":id})
        })
        .collect();
    let path = desk.rig.path_of("fakeboard/messages.json");
    std::fs::write(path, json!(all).to_string()).unwrap();
}

/// Scenario 8 (#45): more than one `pending` page since the receipt. The reply is truncated and
/// the watcher still delivers: it knows the ids from its stream. `sight` is what the patrol did
/// before: it never saw the board, saw it empty, or took the unread mail for history.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_reader_far_behind_is_woken_by_the_watcher_once() {
    for sight in ["none", "empty", "history"] {
        let desk = Desk::new();
        desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
        desk.agent("alpha", "a", "a", "claude");
        if sight == "empty" {
            desk.ensure();
        }
        last_one_is_alphas(&desk, 1101);
        if sight == "history" {
            desk.ensure();
        }
        let mut err = String::new();
        // a page of 200 a round: the mail is on the sixth
        for _ in 0..8 {
            err += &desk.deliver("alpha");
        }
        let obs = stream_obs(&desk.rig, "alpha");
        assert_eq!(obs["boards"][0]["truncated"], true);
        assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [1101]);
        let lines = desk.lines("a");
        assert_eq!(lines.len(), 1, "{sight}: {err}");
        assert!(lines[0].contains("看 work 板 #1101 起"), "{lines:?}");
        // unread still, and truncated still: nobody is woken for it again
        quiet_for(2);
        for _ in 0..3 {
            desk.deliver("alpha");
            desk.ensure();
        }
        assert_eq!(desk.lines("a").len(), 1, "{sight}: {:?}", desk.lines("a"));
    }
}

/// #45: a reader that never read the board has no receipt to go back to. The watcher starts just
/// before the oldest unread message it knows, not at the start of the board, and wakes once.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_reader_without_a_receipt_is_woken_by_the_watcher_once() {
    for history in [false, true] {
        let desk = Desk::new();
        desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
        stream_receipt(&desk.rig, "alpha", "work", None);
        desk.agent("alpha", "a", "a", "claude");
        last_one_is_alphas(&desk, 301);
        if history {
            desk.ensure();
            assert!(desk.keys("a").is_empty(), "history to the patrol");
        }
        // in the first round: from the start of the board it would be the second page
        let err = desk.deliver("alpha");
        let obs = stream_obs(&desk.rig, "alpha");
        assert_eq!(obs["boards"][0]["no_receipt"], true);
        let lines = desk.lines("a");
        assert_eq!(lines.len(), 1, "history={history}: {err}");
        assert!(lines[0].contains("看 work 板 #301 起"), "{lines:?}");
        // the id stays known, as nothing says it was read, and wakes nobody again
        quiet_for(2);
        for _ in 0..3 {
            desk.deliver("alpha");
            desk.ensure();
        }
        assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [301]);
        assert_eq!(desk.lines("a").len(), 1, "{:?}", desk.lines("a"));
        // a poll that fails knows of unread ids and still sends no key
        desk.say(302, "To: alpha\nnew");
        stream_flag(&desk.rig, "fail_all", true);
        let before = desk.keys("a");
        let o = desk.run(&[
            "fleet",
            "inbox",
            "watch",
            "--session",
            "alpha",
            "--once",
            "--deliver",
        ]);
        assert_ne!(code(&o), 0);
        assert_eq!(desk.keys("a"), before);
        stream_flag(&desk.rig, "fail_all", false);
        desk.deliver("alpha");
        let lines = desk.lines("a");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("#302 起"), "{lines:?}");
    }
}

/// #45: a wake put off with no receipt waits for the pane, and the mail that comes meanwhile does
/// not move its start.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_wake_put_off_without_a_receipt_starts_at_the_first_message() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    stream_receipt(&desk.rig, "alpha", "work", None);
    let pane = desk.agent("alpha", "a", "a", "claude");
    desk.say(1, "To: alpha\none");
    desk.ensure();
    desk.tmux(&["copy-mode", "-t", &pane]);
    assert!(desk.deliver("alpha").contains("target not ready"));
    desk.say(2, "To: alpha\ntwo");
    desk.deliver("alpha");
    desk.ensure();
    assert!(desk.keys("a").is_empty());
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    for _ in 0..3 {
        desk.deliver("alpha");
        quiet_for(2);
    }
    let lines = desk.lines("a");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("看 work 板 #1 起"), "{lines:?}");
}

/// #45: where a reply is cut short, the watcher may come to know of older mail later than of newer.
/// The patrol's first sight is then still to be put back, for the older one.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_older_mail_found_later_is_still_not_history() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    let pane = desk.agent("alpha", "a", "a", "claude");
    last_one_is_alphas(&desk, 1101);
    desk.ensure();
    desk.run(&["fleet", "inbox", "watch", "--session", "alpha", "--once"]);
    // as where 1102 comes in the second between the stream's start and the poll
    desk.say(1102, "To: alpha\nnewer");
    let cursor = stream_cursors(&desk.rig, "alpha").remove(0);
    std::fs::write(&cursor, "1101\n").unwrap();
    desk.tmux(&["copy-mode", "-t", &pane]);
    desk.deliver("alpha");
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [1102]);
    std::fs::write(&cursor, "0\n").unwrap();
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    for _ in 0..8 {
        desk.deliver("alpha");
    }
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [1101, 1102]);
    let lines = desk.lines("a");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("#1101 起"), "{lines:?}");
}

/// #45: with no receipt the way back starts only at the oldest id known by then. One found later
/// that is older still is woken for too, whoever saw the board first, and nothing after it again.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_older_mail_found_after_the_way_back_is_woken_for_once() {
    for case in ["patrol", "watcher", "receipt"] {
        let desk = Desk::new();
        desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
        stream_receipt(&desk.rig, "alpha", "work", None);
        desk.agent("alpha", "a", "a", "claude");
        let board = |upto: u64| {
            let all: Vec<Value> = (1..=upto)
                .map(|id| {
                    let to = if id == 110 || id == 180 { "alpha" } else { "other" };
                    json!({"board":"work","id":id,"author":"boss","body":format!("To: {to}\nx"),"created_at":id})
                })
                .collect();
            let path = desk.rig.path_of("fakeboard/messages.json");
            std::fs::write(path, json!(all).to_string()).unwrap();
        };
        // the stream has read to 100, and stopped
        board(100);
        desk.run(&["fleet", "inbox", "watch", "--session", "alpha", "--once"]);
        board(190);
        if case != "watcher" {
            desk.ensure();
        }
        stream_flag(&desk.rig, "fail_wait", true);
        desk.deliver("alpha");
        assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [180]);
        quiet_for(2);
        desk.deliver("alpha");
        let lines = desk.lines("a");
        assert_eq!(lines.len(), 1, "{case}: {lines:?}");
        assert!(lines[0].contains("#180 起"), "{case}: {lines:?}");
        stream_flag(&desk.rig, "fail_wait", false);
        if case == "receipt" {
            stream_receipt(&desk.rig, "alpha", "work", Some(105));
        }
        for round in 0..5 {
            if round == 3 {
                // with or without a receipt from here on, it is the same mail
                stream_receipt(&desk.rig, "alpha", "work", None);
            }
            desk.deliver("alpha");
            quiet_for(2);
            desk.ensure();
        }
        assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [110, 180]);
        let lines = desk.lines("a");
        assert_eq!(lines.len(), 2, "{case}: {lines:?}");
        assert!(lines[1].contains("#110 起"), "{case}: {lines:?}");
    }
}

/// #45: where only the older part of the unread mail was taken for history, only that part is
/// said to stay undelivered: the patrol wakes for the newer.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_history_beside_newer_mail_is_said_of_the_older_part_only() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    let pane = desk.agent("alpha", "a", "a", "claude");
    desk.say(1, "To: alpha\none");
    desk.ensure();
    desk.tmux(&["copy-mode", "-t", &pane]);
    desk.say(2, "To: alpha\ntwo");
    desk.run(&["fleet", "inbox", "watch", "--session", "alpha", "--once"]);
    let why = "有未讀，其中較舊的不會投遞：巡檢第一次看板時把它當成歷史";
    for args in [
        &["fleet", "inbox", "status"][..],
        &["fleet", "inbox", "doctor", "--session", "alpha"],
    ] {
        let out = text(&desk.run(args).stdout);
        assert!(out.contains(why), "{out}");
        assert!(!out.contains("有未讀但不會投遞"), "{out}");
    }
    let doctor = desk.run(&["fleet", "inbox", "doctor", "--session", "alpha", "--json"]);
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doctor["undelivered"], "history-part");
    let envs = [("CLAUDECAT_TMUX_SOCKET_NAME", desk.socket.as_str())];
    let row = status_of(&desk.rig, &[], &envs).0.remove(0);
    assert_eq!(row["undelivered"], "history-part");
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    // with no receipt the patrol's cursor passes what it woke for, and then all of it is passed
    stream_receipt(&desk.rig, "alpha", "work", None);
    desk.ensure();
    let lines = desk.lines("a");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("#2 起"), "{lines:?}");
    desk.run(&["fleet", "inbox", "watch", "--session", "alpha", "--once"]);
    for args in [
        &["fleet", "inbox", "status"][..],
        &["fleet", "inbox", "doctor", "--session", "alpha"],
    ] {
        let out = text(&desk.run(args).stdout);
        assert!(out.contains("有未讀但目前不會再叫"), "{out}");
    }
    // a one-shot that failed and ended is no watcher that will go back for it
    stream_flag(&desk.rig, "fail_all", true);
    let o = desk.run(&[
        "fleet",
        "inbox",
        "watch",
        "--session",
        "alpha",
        "--once",
        "--deliver",
    ]);
    assert_ne!(code(&o), 0);
    stream_flag(&desk.rig, "fail_all", false);
    let doctor = desk.run(&["fleet", "inbox", "doctor", "--session", "alpha", "--json"]);
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doctor["watch"], "degraded");
    assert_eq!(doctor["undelivered"], "passed");
}

/// #45: the stream brings ids without a look at the receipt, and the reader may have read them.
/// Until a poll that succeeds has told, nobody says that there is unread mail.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_ids_of_the_stream_alone_are_not_said_to_be_unread() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    desk.agent("alpha", "a", "a", "claude");
    let poll = || desk.run(&["fleet", "inbox", "watch", "--session", "alpha", "--once"]);
    let status = |why: Value| {
        let envs = [("CLAUDECAT_TMUX_SOCKET_NAME", desk.socket.as_str())];
        let row = status_of(&desk.rig, &[], &envs).0.remove(0);
        assert_eq!(row["undelivered"], why, "{row}");
        let out = text(&desk.run(&["fleet", "inbox", "status"]).stdout);
        assert_eq!(out.contains("有未讀"), !why.is_null(), "{out}");
    };
    let doctor = |why: Value| {
        let o = desk.run(&["fleet", "inbox", "doctor", "--session", "alpha", "--json"]);
        let d: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(d["undelivered"], why, "{d}");
    };
    assert_eq!(code(&poll()), 0);
    desk.say(1, "To: alpha\none");
    stream_flag(&desk.rig, "fail_pending", true);
    assert_ne!(code(&poll()), 0);
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [1]);
    status(Value::Null);
    doctor(Value::Null);
    // as it is stored before the poll, and while listening: no error, and the same ids
    let path = desk.rig.path_of("data/inbox-watch-alpha.json");
    let mut obs = stream_obs(&desk.rig, "alpha");
    obs["error"] = Value::Null;
    std::fs::write(&path, obs.to_string()).unwrap();
    status(Value::Null);
    // the poll tells
    stream_flag(&desk.rig, "fail_pending", false);
    assert_eq!(code(&poll()), 0);
    status(json!("history"));
    doctor(json!("history"));
    // told long ago, however fresh the stream is
    let mut obs = stream_obs(&desk.rig, "alpha");
    obs["success"] = json!(obs["success"].as_u64().unwrap() - 7200);
    std::fs::write(&path, obs.to_string()).unwrap();
    status(json!("stale"));
}

/// #45: unread mail that is known and that nothing will deliver is said to be so, with the
/// reason, by `status` and by `doctor`; where a wake is to come, or nobody can say, that is said.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_unread_mail_that_is_not_delivered_is_said_with_its_reason() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    stream_receipt(&desk.rig, "alpha", "work", None);
    let pane = desk.agent("alpha", "a", "a", "claude");
    // the board is named, as it has to be where the row has no wake_on
    let poll = || {
        desk.run(&[
            "fleet",
            "inbox",
            "watch",
            "--session",
            "alpha",
            "--board",
            "work",
            "--once",
        ]);
    };
    let said = || {
        let doctor = desk.run(&[
            "fleet",
            "inbox",
            "doctor",
            "--session",
            "alpha",
            "--board",
            "work",
            "--json",
        ]);
        assert_eq!(code(&doctor), 0, "{}", text(&doctor.stderr));
        let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
        let row = status_of(
            &desk.rig,
            &[],
            &[("CLAUDECAT_TMUX_SOCKET_NAME", &desk.socket)],
        )
        .0
        .remove(0);
        (row["undelivered"].clone(), doctor["undelivered"].clone())
    };
    let both = |why: &str| (json!(why), json!(why));
    let shown = |args: &[&str]| {
        let o = desk.run(args);
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        text(&o.stdout)
    };

    poll();
    assert_eq!(said(), (Value::Null, Value::Null), "nothing unread");
    // nobody delivers, and the patrol is about to take it for history, or has
    desk.say(1, "To: alpha\none");
    poll();
    assert_eq!(said(), both("history"));
    desk.ensure();
    assert_eq!(said(), both("history"));
    let why = "有未讀但不會投遞：巡檢第一次看板時會把既有訊息當成歷史";
    for args in [
        &["fleet", "inbox", "status"][..],
        &["fleet", "inbox", "doctor", "--session", "alpha"],
    ] {
        assert!(shown(args).contains(why), "{}", shown(args));
    }
    // the last poll failed: what was unread may have been read since
    stream_flag(&desk.rig, "fail_all", true);
    let last = "上次查到時有未讀，之後查詢失敗或過期，現在是否仍未讀不明";
    let doctor = &["fleet", "inbox", "doctor", "--session", "alpha"][..];
    poll();
    assert_eq!(said(), both("stale"));
    for args in [&["fleet", "inbox", "status"][..], doctor] {
        let out = shown(args);
        let lines: Vec<_> = out.lines().map(str::trim).collect();
        assert!(lines.contains(&last), "{out}");
        assert!(!lines.iter().any(|l| l.starts_with("有未讀")), "{out}");
    }
    stream_flag(&desk.rig, "fail_all", false);
    // a watcher that delivers is on its way, and only the pane is not ready
    desk.tmux(&["copy-mode", "-t", &pane]);
    let watcher = desk.watcher("alpha");
    let watching = || {
        let obs = stream_obs(&desk.rig, "alpha");
        obs["deliver"] == true && obs["error"].is_null()
    };
    assert!(soon(watching));
    assert_eq!(said(), (Value::Null, Value::Null));
    assert!(
        shown(&["fleet", "inbox", "status"]).contains("有未讀，總數不明"),
        "the count is `?`, and yet there is unread mail"
    );
    // woken and still unread, as far as anybody can know without a receipt
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    assert!(soon(|| desk.lines("a").len() == 1));
    let passed = || said() == both("passed");
    assert!(soon(passed), "{:?}", said());
    // newer mail is still to come for a pane that is not ready: not all of it is passed
    desk.tmux(&["copy-mode", "-t", &pane]);
    desk.say(2, "To: alpha\ntwo");
    assert!(soon(|| stream_ids(&desk.rig, "alpha", "work") == [1, 2]));
    // once a poll has confirmed it
    let coming = || said() == (Value::Null, Value::Null);
    assert!(soon(coming), "{:?}", said());
    let pulse = shown(&["fleet", "inbox", "watch", "--session", "alpha", "--status"]);
    let pulse: Value = serde_json::from_str(&pulse).unwrap();
    assert_eq!(pulse["last"]["patrol_cursor"], "ahead", "{pulse}");
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    assert!(soon(|| desk.lines("a").len() == 2));
    assert!(soon(passed), "{:?}", said());
    drop(watcher);
    // what the registration says, and the pane
    for (sql, why) in [
        ("enabled=0", "disabled"),
        ("enabled=1,wake_on=NULL", "no-wake-on"),
        ("wake_on='aib:work:alpha'", "passed"),
    ] {
        exec(
            &desk.rig.db,
            &format!("UPDATE claudecat_fleet_sessions_v2 SET {sql}"),
        );
        poll();
        if why == "disabled" {
            assert_eq!(said().1, why, "its watcher does not run");
        } else {
            assert_eq!(said(), both(why));
        }
    }
    desk.tmux(&["kill-session", "-t", "alpha"]);
    poll();
    assert_eq!(said(), both("no-target"));
}

/// Scenario 3 (#44): mail the watcher put off waits for the pane, also when the patrol comes
/// first: the watcher has set the cursor, so the patrol does not take the mail for history.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_wake_put_off_survives_the_patrols_first_sight_of_the_board() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    let pane = desk.agent("alpha", "a", "a", "claude");
    desk.tmux(&["copy-mode", "-t", &pane]);
    desk.say(1, "To: alpha\nwork");
    assert!(desk.deliver("alpha").contains("target not ready"));
    let state = || -> Value {
        let path = desk.rig.path_of("data/fleet-ensure-state.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    };
    let kept = json!({"board": "work", "cursor": 0});
    let board = |s: &Value| json!({"board": s["boards"]["alpha"]["board"], "cursor": s["boards"]["alpha"]["cursor"]});
    assert_eq!(board(&state()), kept, "the receipt, not the newest message");
    let o = desk.run(&["fleet", "ensure"]);
    assert_eq!(code(&o), 0, "{} {}", text(&o.stdout), text(&o.stderr));
    assert_eq!(board(&state()), kept, "{}", text(&o.stdout));
    assert!(desk.keys("a").is_empty(), "the pane is still in a mode");
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    for _ in 0..3 {
        desk.deliver("alpha");
        desk.ensure();
    }
    assert_eq!(stream_ids(&desk.rig, "alpha", "work"), [1]);
    assert_eq!(
        desk.lines("a").len(),
        1,
        "unread, the pane free, and no wake"
    );
}

/// #44 by the other way: the patrol holds the lock when the watcher has mail to deliver, and
/// then sees the board for the first time. History from before any watcher stays history.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_wake_put_off_by_a_running_patrol_is_not_history_to_it() {
    use std::os::fd::AsRawFd;
    let desk = Desk::new();
    for s in ["alpha", "beta"] {
        desk.register(s, s, &["--wake-on", &format!("aib:work:{s}")]);
        desk.agent(s, s, s, "claude");
    }
    desk.say(1, "To: alpha,beta\nwork");
    let name = claudecat::fleet_ensure::LOCK_FILE;
    let found = Command::new("find")
        .args([desk.rig.home.path().to_str().unwrap(), "-name", name])
        .output()
        .unwrap();
    let path = text(&found.stdout).trim().to_owned();
    let lock = std::fs::File::options().write(true).open(path).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let said = desk.deliver("alpha");
    assert!(said.contains("patrol in progress"), "{said}");
    drop(lock);
    let o = desk.run(&["fleet", "ensure"]);
    assert_eq!(code(&o), 0, "{} {}", text(&o.stdout), text(&o.stderr));
    assert!(desk.keys("alpha").is_empty(), "history to the patrol");
    for _ in 0..3 {
        desk.deliver("alpha");
        quiet_for(2);
        desk.ensure();
    }
    assert_eq!(desk.lines("alpha").len(), 1, "unread to the watcher, once");
    assert!(desk.keys("beta").is_empty(), "no watcher: history");
}

/// #44, a patrol later: more mail comes and the patrol reads it, but the pane is not ready and
/// nothing is typed. The first message is still no history when the watcher comes.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_wake_put_off_twice_still_starts_at_the_first_message() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    let pane = desk.agent("alpha", "a", "a", "claude");
    desk.say(1, "To: alpha\none");
    desk.ensure();
    desk.tmux(&["copy-mode", "-t", &pane]);
    desk.say(2, "To: alpha\ntwo");
    desk.ensure();
    assert!(desk.keys("a").is_empty());
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    for _ in 0..2 {
        desk.deliver("alpha");
        quiet_for(2);
    }
    let lines = desk.lines("a");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("看 work 板 #1 起"), "{lines:?}");
}

/// #44, the patrol woke for later mail: that nudge starts past the first message, which the
/// watcher still wakes for, once, and not again after its restart.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_wake_for_later_mail_does_not_hide_the_first_message() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    desk.agent("alpha", "a", "a", "claude");
    desk.say(1, "To: alpha\none");
    desk.ensure();
    desk.say(2, "To: alpha\ntwo");
    desk.ensure();
    quiet_for(2);
    let lines = desk.lines("a");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("看 work 板 #2 起"), "{lines:?}");
    for _ in 0..3 {
        desk.deliver("alpha");
        quiet_for(2);
        desk.ensure();
    }
    let lines = desk.lines("a");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].contains("看 work 板 #1 起"), "{lines:?}");
}

/// #44 with no history unread: mail the patrol has woken for is not woken for again when a
/// watcher comes.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_watcher_that_comes_later_does_not_repeat_the_patrols_wake() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    desk.agent("alpha", "a", "a", "claude");
    desk.say(1, "To: other\none");
    desk.ensure();
    desk.say(2, "To: alpha\ntwo");
    desk.ensure();
    quiet_for(2);
    assert_eq!(desk.lines("a").len(), 1);
    for _ in 0..3 {
        desk.deliver("alpha");
        quiet_for(2);
    }
    assert_eq!(desk.lines("a").len(), 1, "{:?}", desk.lines("a"));
}

/// The same without the patrol in between: the watcher alone keeps the wake.
#[cfg(target_os = "linux")]
#[test]
fn acceptance_31_a_wake_put_off_by_the_watcher_alone_comes_later() {
    let desk = Desk::new();
    desk.register("alpha", "a", &["--wake-on", "aib:work:alpha"]);
    let pane = desk.agent("alpha", "a", "a", "claude");
    desk.tmux(&["copy-mode", "-t", &pane]);
    desk.say(1, "To: alpha\nwork");
    assert!(desk.deliver("alpha").contains("target not ready"));
    desk.tmux(&["send-keys", "-t", &pane, "-X", "cancel"]);
    desk.deliver("alpha");
    assert_eq!(desk.lines("a").len(), 1);
}

// ---- `fleet ssh config` (#43) ------------------------------------------------------

const SSH_INCLUDE: &str = "Include ~/.ssh/claudecat.conf\n";

/// A registry of two hosts (one on a port of its own, one with a nickname ssh must match byte by
/// byte) and a home with no `~/.ssh`.
struct SshConfigRig {
    home: tempfile::TempDir,
    db: Sqlited,
}

fn ssh_config_rig() -> SshConfigRig {
    let rig = SshConfigRig {
        home: tempfile::tempdir().unwrap(),
        db: sqlited(),
    };
    put_ssh_host(&rig.db, "BoxA", "ann@192.0.2.10:2222");
    put_ssh_host(&rig.db, "boxb.local", "ben@192.0.2.11");
    put_nick(&rig.db, "BoxA", "紅機");
    put_nick(&rig.db, "boxb.local", "bee");
    rig
}

fn put_nick(db: &Sqlited, host: &str, nick: &str) {
    exec(db, claudecat::fleet_nicks::CREATE_NICKS_SQL);
    exec(
        db,
        &format!(
            "INSERT OR REPLACE INTO claudecat_fleet_nicks VALUES ({}, {}, '2026-01-01T00:00:00Z')",
            sql_text(host),
            sql_text(nick)
        ),
    );
}

/// Whether the ssh of this machine takes a host name that is not ASCII: some refuse it on the
/// command line (the one of a Mac does), and then no config can make it work.
fn ssh_takes_other_scripts() -> bool {
    Command::new("ssh")
        .args(["-G", "-F", "/dev/null", "--", "紅機"])
        .output()
        .expect("these tests need the real ssh: install the OpenSSH client")
        .status
        .success()
}

/// Every name that is to lead to `BoxA` on this machine.
fn names_of_box_a() -> Vec<&'static str> {
    let mut names = vec!["BoxA", "boxa", "192.0.2.10"];
    if ssh_takes_other_scripts() {
        names.push("紅機");
    }
    names
}

fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

impl SshConfigRig {
    fn dir(&self) -> std::path::PathBuf {
        self.home.path().join(".ssh")
    }

    fn config(&self) -> std::path::PathBuf {
        self.dir().join("config")
    }

    fn generated(&self) -> std::path::PathBuf {
        self.dir().join("claudecat.conf")
    }

    /// `~/.ssh` with `config` holding `bytes`, with mode `mode`.
    fn with_config(self, bytes: &[u8], mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        self.make_dir();
        std::fs::write(self.config(), bytes).unwrap();
        std::fs::set_permissions(self.config(), std::fs::Permissions::from_mode(mode)).unwrap();
        self
    }

    fn make_dir(&self) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(self.dir()).unwrap();
        std::fs::set_permissions(self.dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn run(&self, more: &[&str]) -> Output {
        let args = [&["fleet", "ssh", "config"], more].concat();
        run_home(self.home.path(), &self.db.stub, &args)
    }

    fn ok(&self, more: &[&str]) -> String {
        let o = self.run(more);
        assert_eq!(o.status.code(), Some(0), "{more:?}: {}", text(&o.stderr));
        text(&o.stdout)
    }

    /// The run refuses, whether or not it is told to write, and leaves `~/.ssh` as it was.
    /// Returns what it said.
    fn refused(&self) -> String {
        let before = self.files();
        let mut said = String::new();
        for more in [&[][..], &["--apply"][..]] {
            let o = self.run(more);
            said = text(&o.stderr);
            assert_eq!(o.status.code(), Some(1), "{}{said}", text(&o.stdout));
            assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
            assert_eq!(self.files(), before, "{said}");
        }
        said
    }

    /// Every file of `~/.ssh`: name, inode, mode and bytes, so a rewrite with the same bytes shows.
    fn files(&self) -> Vec<(String, u64, u32, Vec<u8>)> {
        use std::os::unix::fs::MetadataExt;
        let Ok(entries) = std::fs::read_dir(self.dir()) else {
            return Vec::new();
        };
        let mut files: Vec<_> = entries
            .map(|e| {
                let path = e.unwrap().path();
                let meta = std::fs::metadata(&path).unwrap();
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    meta.ino(),
                    meta.mode(),
                    std::fs::read(&path).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    fn backups(&self) -> Vec<Vec<u8>> {
        self.files()
            .into_iter()
            .filter(|(name, ..)| name.starts_with(".claudecat-backup-config-"))
            .map(|(.., bytes)| bytes)
            .collect()
    }

    /// What the real `ssh -G -F <config>` makes of `args`: `user@hostname:port`, and the rest.
    ///
    /// ssh takes `~` from the passwd entry, never from `$HOME`, so the config as written would
    /// include the file of whoever runs the tests. ssh is given a copy in which the one path of
    /// our Include line is this home's, spelled out; every other byte is the written config's.
    fn ssh_g(&self, args: &[&str]) -> (String, String) {
        let written = std::fs::read(self.config()).unwrap();
        let written = String::from_utf8_lossy(&written).into_owned();
        assert_eq!(written.matches(SSH_INCLUDE).count(), 1, "{written}");
        let copy = self.home.path().join("config-for-ssh");
        let spelled = format!("Include {}\n", self.generated().display());
        std::fs::write(&copy, written.replace(SSH_INCLUDE, &spelled)).unwrap();
        let o = Command::new("ssh")
            .args(["-G", "-F"])
            .arg(&copy)
            .args(args)
            .output()
            .expect("these tests need the real ssh: install the OpenSSH client");
        let out = text(&o.stdout);
        assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
        let value = |key: &str| {
            out.lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
                .unwrap_or_else(|| panic!("no {key} in {out}"))
                .to_owned()
        };
        (
            format!("{}@{}:{}", value("user"), value("hostname"), value("port")),
            out,
        )
    }

    fn goes_to_the_registry(&self) {
        for name in names_of_box_a() {
            assert_eq!(self.ssh_g(&[name]).0, "ann@192.0.2.10:2222", "{name}");
        }
        for name in ["boxb.local", "bee", "192.0.2.11"] {
            assert_eq!(self.ssh_g(&[name]).0, "ben@192.0.2.11:22", "{name}");
        }
    }
}

#[test]
fn ssh_config_previews_both_files_and_writes_nothing_without_apply() {
    let rig = ssh_config_rig();
    let out = rig.ok(&[]);
    assert!(out.contains(".ssh/claudecat.conf: create"), "{out}");
    let names = if ssh_takes_other_scripts() {
        "+Host BoxA boxa 紅機 192.0.2.10"
    } else {
        "+Host BoxA boxa 192.0.2.10"
    };
    assert!(out.contains(names), "{out}");
    assert!(out.contains("+    Port 2222"), "{out}");
    assert!(out.contains(".ssh/config: create"), "{out}");
    assert!(out.contains("+Include ~/.ssh/claudecat.conf"), "{out}");
    assert!(out.contains("--apply"), "{out}");
    assert!(!rig.dir().exists());

    // with a config of one's own, only our line of it is shown
    let rig = ssh_config_rig().with_config(b"Host mine\n  User me\n", 0o600);
    let before = rig.files();
    let out = rig.ok(&[]);
    assert!(out.contains(".ssh/config: update"), "{out}");
    assert!(!out.contains("mine"), "{out}");
    assert_eq!(rig.files(), before);
}

#[test]
fn ssh_config_makes_every_name_of_a_host_resolve_to_the_registered_address() {
    let rig = ssh_config_rig();
    rig.ok(&["--apply"]);
    rig.goes_to_the_registry();
    // `user@address`, the way agents type it, gets the port too
    assert_eq!(rig.ssh_g(&["ann@192.0.2.10"]).0, "ann@192.0.2.10:2222");
    // so does another user of that address: the port is the machine's, whoever logs in
    assert_eq!(rig.ssh_g(&["bob@192.0.2.10"]).0, "bob@192.0.2.10:2222");
    // the command line wins, and a host of nobody's is left alone
    assert_eq!(rig.ssh_g(&["-p", "99", "BoxA"]).0, "ann@192.0.2.10:99");
    assert_eq!(rig.ssh_g(&["zed@BoxA"]).0, "zed@192.0.2.10:2222");
    assert_eq!(rig.ssh_g(&["u@192.0.2.99"]).0, "u@192.0.2.99:22");
    assert_eq!(
        std::fs::read_to_string(rig.config()).unwrap(),
        SSH_INCLUDE,
        "a new config holds our line alone"
    );
    let generated = std::fs::read_to_string(rig.generated()).unwrap();
    assert!(generated.starts_with("# Written by `claudecat fleet ssh config`"));
    assert!(rig.backups().is_empty(), "there was nothing to back up");
}

/// ssh refuses a config others can write, so the modes are set, never left to the umask.
#[test]
fn ssh_config_sets_its_modes_whatever_the_umask() {
    use std::os::unix::process::CommandExt;
    for umask in [0o002, 0o000, 0o077] {
        let apply = |rig: &SshConfigRig| {
            let mut cmd = claudecat_command(rig.home.path());
            cmd.args(["fleet", "ssh", "config", "--apply"])
                .env("CLAUDECAT_FLEET_URL", &rig.db.stub.url)
                .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
                .env("HOME", rig.home.path());
            // SAFETY: `umask` is async-signal-safe and cannot fail; it acts on the child only.
            unsafe {
                cmd.pre_exec(move || {
                    libc::umask(umask);
                    Ok(())
                });
            }
            let o = cmd.output().unwrap();
            assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        };
        let rig = ssh_config_rig();
        apply(&rig);
        assert_eq!(mode_of(&rig.dir()), 0o700, "umask {umask:03o}");
        assert_eq!(mode_of(&rig.config()), 0o600, "umask {umask:03o}");
        assert_eq!(mode_of(&rig.generated()), 0o600, "umask {umask:03o}");

        let rig = ssh_config_rig().with_config(b"Host mine\n", 0o644);
        apply(&rig);
        assert_eq!(mode_of(&rig.config()), 0o644, "umask {umask:03o}");
        for (name, _, mode, _) in rig.files() {
            if name != "config" {
                assert_eq!(mode & 0o7777, 0o600, "{name}, umask {umask:03o}");
            }
        }
    }
}

#[test]
fn ssh_config_keeps_every_byte_and_the_mode_of_an_existing_config() {
    // CRLF, a byte that is not UTF-8, options above any Host, and no newline at the end
    let old = b"# mine \xff\r\nCompression yes\r\n\r\nHost *\n\tUser other\n\tPort 99\n  IdentityFile ~/k".to_vec();
    let rig = ssh_config_rig().with_config(&old, 0o644);
    let out = rig.ok(&["--apply"]);
    let now = std::fs::read(rig.config()).unwrap();
    assert_eq!(now, [SSH_INCLUDE.as_bytes(), &old].concat());
    assert_eq!(mode_of(&rig.config()), 0o644);
    assert_eq!(rig.backups(), std::slice::from_ref(&old));
    let backup = out
        .lines()
        .find_map(|l| l.strip_prefix("backup: "))
        .expect("the backup's path is told");
    assert_eq!(std::fs::read(backup).unwrap(), old);
    // ours come before `Host *`, and what stood above any Host still holds for every host
    rig.goes_to_the_registry();
    assert!(rig.ssh_g(&["BoxA"]).1.contains("compression yes"));
    let (elsewhere, all) = rig.ssh_g(&["192.0.2.99"]);
    assert_eq!(elsewhere, "other@192.0.2.99:99");
    assert!(all.contains("compression yes"), "{all}");

    // again: nothing written, no second line, no second backup
    let before = rig.files();
    let out = rig.ok(&["--apply"]);
    assert!(out.contains(".ssh/config: unchanged"), "{out}");
    assert!(out.contains(".ssh/claudecat.conf: unchanged"), "{out}");
    assert_eq!(rig.files(), before);
}

#[test]
fn ssh_config_takes_an_include_that_is_there_and_moves_one_a_host_block_hides() {
    for first in [
        SSH_INCLUDE.to_owned(),
        format!("# top\n\n{SSH_INCLUDE}"),
        "include claudecat.conf\n".to_owned(),
    ] {
        let old = format!("{first}Host mine\n  User me\n");
        let rig = ssh_config_rig().with_config(old.as_bytes(), 0o600);
        rig.ok(&["--apply"]);
        assert_eq!(std::fs::read_to_string(rig.config()).unwrap(), old);
        assert!(rig.backups().is_empty());
    }
    let old = format!("Host mine\n  User me\n{SSH_INCLUDE}Host more\n");
    let rig = ssh_config_rig().with_config(old.as_bytes(), 0o600);
    rig.ok(&["--apply"]);
    assert_eq!(
        std::fs::read_to_string(rig.config()).unwrap(),
        format!("{SSH_INCLUDE}Host mine\n  User me\nHost more\n")
    );
    assert_eq!(rig.backups(), [old.into_bytes()]);
    rig.goes_to_the_registry();
}

#[test]
fn ssh_config_writes_the_target_of_a_symlinked_config_and_keeps_the_link() {
    let rig = ssh_config_rig();
    rig.make_dir();
    let target = rig.home.path().join("dotfiles-ssh");
    std::fs::write(&target, "Host mine\n").unwrap();
    std::os::unix::fs::symlink("../dotfiles-ssh", rig.config()).unwrap();
    rig.ok(&["--apply"]);
    assert_eq!(
        std::fs::read_link(rig.config()).unwrap(),
        std::path::Path::new("../dotfiles-ssh")
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        format!("{SSH_INCLUDE}Host mine\n")
    );
    assert_eq!(rig.backups(), [b"Host mine\n".to_vec()]);
    rig.goes_to_the_registry();

    // a link to nothing is refused, not replaced
    let rig = ssh_config_rig();
    rig.make_dir();
    std::os::unix::fs::symlink("nowhere", rig.config()).unwrap();
    let o = rig.run(&["--apply"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("symlink"), "{}", text(&o.stderr));
    assert!(!rig.generated().exists());
}

#[test]
fn ssh_config_follows_the_registry_when_it_changes() {
    let rig = ssh_config_rig();
    rig.ok(&["--apply"]);
    let config = std::fs::read(rig.config()).unwrap();
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_hosts SET ssh='ann@192.0.2.10:2200' WHERE host='BoxA'",
    );
    let out = rig.ok(&[]);
    assert!(out.contains("-    Port 2222\n"), "{out}");
    assert!(out.contains("+    Port 2200\n"), "{out}");
    assert_eq!(rig.ssh_g(&["boxa"]).0, "ann@192.0.2.10:2222");
    rig.ok(&["--apply"]);
    assert_eq!(rig.ssh_g(&["boxa"]).0, "ann@192.0.2.10:2200");
    assert_eq!(std::fs::read(rig.config()).unwrap(), config);
    assert!(rig.backups().is_empty(), "the config itself did not change");
}

#[test]
fn ssh_config_remove_takes_out_our_line_and_file_and_needs_no_registry() {
    let old = b"Host mine\r\n  User me";
    let rig = ssh_config_rig().with_config(old, 0o640);
    rig.ok(&["--apply"]);
    let before = rig.files();
    let down = stub(vec![], 500);
    let remove = |more: &[&str]| {
        let args = [&["fleet", "ssh", "config", "--remove"], more].concat();
        let o = run_home(rig.home.path(), &down, &args);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        text(&o.stdout)
    };
    let out = remove(&[]);
    assert!(out.contains(".ssh/claudecat.conf: delete"), "{out}");
    assert!(out.contains("-Include ~/.ssh/claudecat.conf"), "{out}");
    assert_eq!(rig.files(), before);
    remove(&["--apply"]);
    assert_eq!(std::fs::read(rig.config()).unwrap(), old);
    assert_eq!(mode_of(&rig.config()), 0o640);
    assert!(!rig.generated().exists());
    let before = rig.files();
    let out = remove(&["--apply"]);
    assert!(out.contains(".ssh/config: unchanged"), "{out}");
    assert_eq!(rig.files(), before);
    assert!(down.requests.lock().unwrap().is_empty());
}

#[test]
fn ssh_config_refuses_a_registry_it_cannot_read_or_that_is_empty() {
    let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
    rig.ok(&["--apply"]);
    let before = rig.files();
    // a server that fails, one that answers without the table, and a table with no host in it
    let empty = sqlited();
    exec(&empty, claudecat::fleet_sessions::CREATE_HOSTS_SQL);
    for broken in [&stub(vec![], 500), &stub(vec![], 200), &empty.stub] {
        for more in [&[][..], &["--apply"][..]] {
            let args = [&["fleet", "ssh", "config"], more].concat();
            let o = run_home(rig.home.path(), broken, &args);
            assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
            assert!(!o.stderr.is_empty());
            assert_eq!(rig.files(), before);
        }
    }
}

#[test]
fn ssh_config_refuses_registered_values_that_are_ssh_config_syntax() {
    for (host, ssh) in [
        ("BoxC", "u@192.0.2.12\nProxyCommand x"),
        ("BoxC", "u@192.0.2.12 x"),
        ("BoxC", "u@*"),
        ("BoxC", "-oProxyCommand=x@192.0.2.12"),
        ("Box*", "u@192.0.2.12"),
        ("Box?", "u@192.0.2.12"),
        ("!BoxC", "u@192.0.2.12"),
        ("-BoxC", "u@192.0.2.12"),
        ("Box,C", "u@192.0.2.12"),
        ("Box\nC", "u@192.0.2.12"),
    ] {
        let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
        put_ssh_host(&rig.db, host, ssh);
        rig.refused();
    }
    for nick in [
        "a b", "a\nb", "a\tb", "a*", "a?", "!a", "a,b", "#a", "a%h", "-a", "\"a\"", "'a'", "a\\b",
        "a=b", "a@b", "$a", "a/b",
    ] {
        let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
        put_nick(&rig.db, "BoxA", nick);
        let said = rig.refused();
        assert!(said.contains("BoxA"), "{nick:?}: {said}");
    }
}

#[test]
fn ssh_config_refuses_a_name_two_hosts_claim() {
    for (host, ssh, nick) in [
        ("BoxC", "u@192.0.2.12", "boxa"), // a nickname that is another's host name
        ("BoxC", "u@192.0.2.12", "紅機"), // the same nickname twice
        ("boxa", "u@192.0.2.12", "cee"),  // host names that differ by case only
        ("BoxC", "u@192.0.2.10:2200", "cee"), // one address, two ports
    ] {
        let rig = ssh_config_rig();
        put_ssh_host(&rig.db, host, ssh);
        put_nick(&rig.db, host, nick);
        let said = rig.refused();
        assert!(said.contains("BoxA") && said.contains(host), "{said}");
        assert!(!rig.dir().exists());
    }
}

#[test]
fn ssh_config_refuses_to_cover_an_entry_of_the_users_own_that_goes_elsewhere() {
    for own in [
        "Host BoxA\n  HostName 192.0.2.10\n  User ann\n", // port 22
        "Host other boxa\n  HostName 192.0.2.10\n  User bob\n  Port 2222\n",
        "Host 192.0.2.10\n  User ann\n",
        "Host=\"boxa\"\n  HostName 192.0.2.77\n  User ann\n  Port 2222\n",
        "Match originalhost BoxA\n  HostName 192.0.2.10\n  User ann\n",
        // whether the Match holds cannot be told, so neither can the port
        "Match user x\n  Port 2222\nHost BoxA\n  HostName 192.0.2.10\n  User ann\n",
    ] {
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        let said = rig.refused();
        assert!(said.contains(".ssh/config:"), "{own}: {said}");
        assert!(said.contains("ann@192.0.2.10:2222"), "{own}: {said}");
    }
    // in a file the config includes
    let rig = ssh_config_rig().with_config(b"Include conf.d/*\n", 0o600);
    std::fs::create_dir(rig.dir().join("conf.d")).unwrap();
    std::fs::create_dir(rig.dir().join("conf.d/old")).unwrap();
    let part = rig.dir().join("conf.d/work");
    std::fs::write(&part, "Host bee\n  HostName 192.0.2.99\n").unwrap();
    for more in [&[][..], &["--apply"][..]] {
        let o = rig.run(more);
        assert_eq!(o.status.code(), Some(1));
        let said = text(&o.stderr);
        assert!(said.contains("conf.d/work:1"), "{said}");
        assert!(!rig.generated().exists());
    }
}

#[test]
fn ssh_config_goes_on_beside_an_entry_that_goes_to_the_same_place() {
    for own in [
        "Host BoxA boxa\n  HostName 192.0.2.10\n  User ann\n  Port 2222\n  ServerAliveInterval 7\n",
        // what the entry leaves open comes from a later block
        "Host BoxA\n  HostName=192.0.2.10\n  ServerAliveInterval 7\nHost *\n  User ann\n  Port 2222\n",
        // `Host *` is a default, which ours goes before; a narrower pattern may add what is not ours
        "Port 3\nHost Box*\n  ServerAliveInterval 7\nHost *\n  User other\n  HostName x\n",
        // of the values ssh finds, only the first counts
        "Host BoxA\n  HostName 192.0.2.10\n  User ann\n  Port 2222\n  ServerAliveInterval 7\nHost Box*\n  Port 1\n",
        "Host Box*\n  Port 2222\n  ServerAliveInterval 7\n  ProxyJump none\n",
        // a proxy for every host is a default, and stays one
        "Host *\n  ServerAliveInterval 7\n  ProxyJump bastion.example.org\n",
    ] {
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        rig.ok(&["--apply"]);
        let (to, all) = rig.ssh_g(&["BoxA"]);
        assert_eq!(to, "ann@192.0.2.10:2222");
        assert!(all.contains("serveraliveinterval 7"), "{all}");
    }
    // a wildcard that takes in our own file too: what we wrote is no entry of the user's, so a
    // changed registry is followed, not refused
    let rig = ssh_config_rig();
    let all = format!("Include {}/*.conf\n", rig.dir().display());
    let rig = rig.with_config(all.as_bytes(), 0o600);
    rig.ok(&["--apply"]);
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_hosts SET ssh='ann@192.0.2.10:2200' WHERE host='BoxA'",
    );
    rig.ok(&["--apply"]);
}

#[test]
fn ssh_config_leaves_a_claudecat_conf_it_did_not_write() {
    // an empty one has no mark of ours either
    for foreign in ["Host mine\n", ""] {
        let rig = ssh_config_rig().with_config(b"", 0o600);
        std::fs::write(rig.generated(), foreign).unwrap();
        let said = rig.refused();
        assert!(said.contains("claudecat.conf"), "{said}");
    }
}

#[test]
fn ssh_config_json_tells_the_files_the_diff_and_the_backup() {
    let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
    let json = |more: &[&str]| -> Value { serde_json::from_str(&rig.ok(more)).unwrap() };
    let v = json(&["--json"]);
    assert_eq!(v["applied"], false);
    assert_eq!(v["changed"], true);
    assert_eq!(v["backup"], Value::Null);
    assert_eq!(v["files"][0]["action"], "create");
    assert_eq!(v["files"][1]["action"], "update");
    assert_eq!(
        v["files"][1]["diff"],
        json!(["+Include ~/.ssh/claudecat.conf"])
    );
    let v = json(&["--json", "--apply"]);
    assert_eq!(v["applied"], true);
    let backup = v["backup"].as_str().unwrap();
    assert_eq!(std::fs::read(backup).unwrap(), b"Host mine\n");
    let v = json(&["--json", "--apply"]);
    assert_eq!(v["changed"], false);
    assert_eq!(v["applied"], false);
    assert_eq!(v["files"][0]["action"], "unchanged");
}

#[test]
fn ssh_status_tells_whether_this_machines_ssh_config_matches_the_registry() {
    let rig = ssh_config_rig();
    let fake = rig.home.path().join("ssh");
    write_program(&fake, "#!/bin/sh\necho connected\necho listening\n");
    let status = |json: bool| {
        let mut cmd = claudecat_command(rig.home.path());
        cmd.args(["fleet", "ssh", "status", "--host", "BoxA"])
            .env("CLAUDECAT_FLEET_URL", &rig.db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_TEST_SEAMS", "1")
            .env("CLAUDECAT_SSH_PROGRAM", &fake)
            .env("HOME", rig.home.path());
        if json {
            cmd.arg("--json");
        }
        let o = cmd.output().unwrap();
        // whatever the config is, the exit code is the connection's
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        text(&o.stdout)
    };
    let fix = "claudecat fleet ssh config --apply";
    let check = |state: &str| {
        let v: Value = serde_json::from_str(&status(true)).unwrap();
        assert_eq!(v["ssh_config"], state);
        let expected = if state == "ok" {
            Value::Null
        } else {
            json!(fix)
        };
        assert_eq!(v["ssh_config_fix"], expected);
        assert_eq!(v["connected"], true);
        assert_eq!(v["port"], 2222);
        let out = status(false);
        assert!(
            out.starts_with("BoxA:2222 connected=true listener=listening "),
            "{out}"
        );
        assert!(out.contains(&format!("ssh_config={state}")), "{out}");
        assert_eq!(out.contains(fix), state != "ok", "{out}");
    };
    check("missing");
    rig.ok(&["--apply"]);
    check("ok");
    // where `fleet ssh config` would refuse, it is not the command to run: the reason is told
    let own = format!("{SSH_INCLUDE}Host BoxA\n  Port 7\n");
    std::fs::write(rig.config(), own).unwrap();
    let v: Value = serde_json::from_str(&status(true)).unwrap();
    assert_eq!(v["ssh_config"], "conflict");
    assert_eq!(v["ssh_config_fix"], Value::Null);
    let reason = v["ssh_config_reason"].as_str().unwrap();
    assert!(reason.contains(".ssh/config:2"), "{reason}");
    let out = status(false);
    assert!(out.contains("ssh_config=conflict"), "{out}");
    assert!(out.contains(".ssh/config:2"), "{out}");
    std::fs::write(rig.config(), SSH_INCLUDE).unwrap();
    check("ok");
    exec(
        &rig.db,
        "UPDATE claudecat_fleet_hosts SET ssh='ben@192.0.2.11:2200' WHERE host='boxb.local'",
    );
    check("differs");
    rig.ok(&["--apply"]);
    check("ok");
    let hidden = format!("Host mine\n{SSH_INCLUDE}");
    std::fs::write(rig.config(), hidden).unwrap();
    check("differs");
    std::fs::write(rig.config(), "Host mine\n").unwrap();
    check("missing");
}

#[test]
fn ssh_config_remove_takes_only_the_line_and_the_file_that_are_ours() {
    // the user's own ways to write it, and files without our mark
    let own = "Include claudecat.conf # reserved for later\ninclude ~/.ssh/claudecat.conf\n";
    for (config, generated) in [(own.to_owned(), ""), (own.to_owned(), "Host mine\n")] {
        let rig = ssh_config_rig().with_config(config.as_bytes(), 0o600);
        std::fs::write(rig.generated(), generated).unwrap();
        let before = rig.files();
        rig.ok(&["--remove", "--apply"]);
        assert_eq!(rig.files(), before);
    }
    // a line like ours that includes a file that is not ours is the user's as well
    let rig = ssh_config_rig().with_config(SSH_INCLUDE.as_bytes(), 0o600);
    std::fs::write(rig.generated(), "Host mine\n").unwrap();
    let before = rig.files();
    let out = rig.ok(&["--remove", "--apply"]);
    assert!(out.contains("claudecat.conf: kept"), "{out}");
    assert_eq!(rig.files(), before);
    // and so is one that includes nothing yet: no file of ours says that we wrote it
    let rig = ssh_config_rig().with_config(SSH_INCLUDE.as_bytes(), 0o600);
    let before = rig.files();
    let out = rig.ok(&["--remove", "--apply"]);
    assert!(out.contains("note: the Include line is kept"), "{out}");
    assert_eq!(rig.files(), before);
}

#[test]
fn ssh_config_backup_is_not_taken_in_by_an_include_of_the_users_own() {
    let rig = ssh_config_rig();
    let dir = rig.dir().display().to_string();
    let own = format!("Include {dir}/config.*\nInclude {dir}/config*.*\n");
    let rig = rig.with_config(own.as_bytes(), 0o600);
    rig.ok(&["--apply"]);
    // a backup read as a config would include itself until ssh gives up
    rig.goes_to_the_registry();
    assert_eq!(rig.ssh_g(&["u@192.0.2.99"]).0, "u@192.0.2.99:22");
    assert_eq!(rig.backups(), [own.into_bytes()]);
}

#[test]
fn ssh_config_refuses_a_result_the_real_ssh_does_not_take() {
    let rig = ssh_config_rig().with_config(b"NoSuchOption yes\n", 0o600);
    let said = rig.refused();
    assert!(said.to_lowercase().contains("nosuchoption"), "{said}");
}

/// The path of the real ssh, for a fake one on the PATH to hand over to.
fn real_ssh() -> String {
    let o = Command::new("sh")
        .args(["-c", "command -v ssh"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "these tests need the real ssh: install the OpenSSH client"
    );
    text(&o.stdout).trim().to_owned()
}

impl SshConfigRig {
    /// `--apply` with `script` as the only `ssh` on the PATH, or none at all.
    fn apply_with_ssh(&self, script: Option<&str>) -> Output {
        self.config_with_ssh(script, &["--apply"])
    }

    fn config_with_ssh(&self, script: Option<&str>, args: &[&str]) -> Output {
        let bin = self.home.path().join("ssh-bin");
        std::fs::create_dir_all(&bin).unwrap();
        // a Mac tells its own name by this program alone
        for dir in ["/bin", "/usr/bin"] {
            let hostname = std::path::Path::new(dir).join("hostname");
            if hostname.exists() && !bin.join("hostname").exists() {
                std::os::unix::fs::symlink(hostname, bin.join("hostname")).unwrap();
            }
        }
        if let Some(script) = script {
            write_program(&bin.join("ssh"), script);
        }
        claudecat_command(self.home.path())
            .args(["fleet", "ssh", "config"])
            .args(args)
            .env("CLAUDECAT_FLEET_URL", &self.db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_DATA_DIR", self.home.path().join("data"))
            .env("HOME", self.home.path())
            .env("PATH", &bin)
            .output()
            .unwrap()
    }
}

#[test]
fn ssh_config_puts_the_old_files_back_when_ssh_fails_on_the_written_ones() {
    // well until our file stands in ~/.ssh, then broken
    let script = format!(
        "#!/bin/sh\nif [ -e \"$HOME/.ssh/claudecat.conf\" ]; then echo 'no good' >&2; exit 255; fi\nexec {} \"$@\"\n",
        real_ssh()
    );
    let rig = ssh_config_rig();
    let o = rig.apply_with_ssh(Some(&script));
    let said = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(said.contains("no good"), "{said}");
    assert!(!rig.dir().exists(), "the directory it made is gone too");

    let rig = ssh_config_rig().with_config(b"Host mine\n", 0o644);
    let o = rig.apply_with_ssh(Some(&script));
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    let files = rig.files();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0].3, b"Host mine\n");
    assert_eq!(mode_of(&rig.config()), 0o644);
}

#[test]
fn ssh_config_goes_on_without_ssh_and_says_so() {
    let rig = ssh_config_rig();
    let o = rig.apply_with_ssh(None);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains("ssh is not installed"), "{out}");
    rig.goes_to_the_registry();
}

/// The command may go by the destination (`%h`), which ours changes, and it is never run: what it
/// would say of a host of ours cannot be told.
#[test]
fn ssh_config_refuses_a_match_exec_that_may_lead_a_host_of_ours_elsewhere() {
    for (block, line) in [
        ("Match exec \"grep -Fqx '%h' list\"\n  ProxyJump bastion\n", 2),
        ("Match exec \"true\"\n  Compression yes\n  ProxyCommand nc %h %p\n", 3),
        ("Match user x exec \"true\"\n  User bob\n", 2),
        ("Match originalhost BOX* !exec=true\n  HostName x\n", 2),
        // neither holds together with the other until our HostName is there
        (
            "Match originalhost BoxA host 192.0.2.10 exec \"true\"\n  Port 2222\n",
            2,
        ),
        // even where it says what the registry does
        ("Match exec \"true\" host BoxA\n  Port 2222\n", 2),
        ("Host BoxA\n  HostName 192.0.2.10\n  User ann\n  Port 2222\nMatch exec \"true\"\n  Port 1\n", 6),
    ] {
        let rig = ssh_config_rig().with_config(block.as_bytes(), 0o600);
        let said = rig.refused();
        assert!(
            said.contains(&format!(".ssh/config:{line}")) && said.contains("exec"),
            "{block}: {said}"
        );
    }
    // a host that is not of ours, or no such directive
    for block in [
        "Match originalhost mine exec \"true\"\n  ProxyJump bastion\n",
        "Match exec \"true\" host *,!box*,!bee,!192.0.2.*,!紅機\n  Port 1\n",
        "Match exec \"true\"\n  Compression yes\nHost mine\n  Port 1\n",
    ] {
        let rig = ssh_config_rig().with_config(block.as_bytes(), 0o600);
        rig.ok(&["--apply"]);
        rig.goes_to_the_registry();
    }
}

/// `Match` goes by the host without regard to case and `Host` does not: what the real ssh says of
/// `BoxA` is what decides here, and the block is refused exactly where it holds.
#[test]
fn ssh_config_compares_names_with_the_case_rules_of_ssh() {
    for (block, holds) in [
        ("Match originalhost BOXA", true),
        ("Match host BOXA", true),
        ("Match originalhost BOXA*", true),
        ("Match host boxa*,!BOXB", true),
        ("Match originalhost BOXA*,!bOXA", false),
        ("Match host BOXA*,!bOXA", false),
        ("Match originalhost BOXA* !originalhost bOXA", false),
        ("Host BOXA", false),
        ("Host BOXA*", false),
        ("Host BoxA* !BOXA", true),
    ] {
        let own = format!("{block}\n  Port 7\n");
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        let o = Command::new("ssh")
            .args(["-G", "-F"])
            .arg(rig.config())
            .arg("BoxA")
            .output()
            .expect("these tests need the real ssh: install the OpenSSH client");
        let out = text(&o.stdout);
        assert!(o.status.success(), "{block}: {}", text(&o.stderr));
        assert_eq!(out.contains("port 7\n"), holds, "{block}: {out}");
        if holds {
            let said = rig.refused();
            assert!(said.contains(".ssh/config:"), "{block}: {said}");
        } else {
            rig.ok(&["--apply"]);
            rig.goes_to_the_registry();
        }
    }
}

#[test]
fn ssh_config_never_runs_a_match_exec() {
    let rig = ssh_config_rig();
    let ran = rig.home.path().join("ran");
    let own = format!(
        "Match exec \"touch {}\"\n  Compression yes\n",
        ran.display()
    );
    let rig = rig.with_config(own.as_bytes(), 0o600);
    rig.ok(&[]);
    rig.ok(&["--apply"]);
    assert!(!ran.exists());
}

#[test]
fn ssh_config_refuses_when_an_included_file_changes_before_the_write() {
    for (file, add) in [
        ("conf.d/work", "Host BoxA\\n  Port 7\\n"),
        ("config", "Host BoxA\\n  Port 7\\n"),
        ("conf.d/new", "Host BoxA\\n  Port 7\\n"),
    ] {
        let rig = ssh_config_rig();
        let own = format!("Include {}/conf.d/*\n", rig.dir().display());
        let rig = rig.with_config(own.as_bytes(), 0o600);
        std::fs::create_dir(rig.dir().join("conf.d")).unwrap();
        std::fs::write(rig.dir().join("conf.d/work"), "Host mine\n").unwrap();
        rig.ok(&["--apply"]);
        let generated = std::fs::read(rig.generated()).unwrap();
        // only claudecat.conf is to change; the edit comes after the entries were looked at
        // (a run with `/dev/null` for its config asks about a name, before that)
        exec(
            &rig.db,
            "UPDATE claudecat_fleet_hosts SET ssh='ann@192.0.2.10:2200' WHERE host='BoxA'",
        );
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in */dev/null*) ;; *) [ -e \"$HOME/edited\" ] || {{ printf '{add}' >> \"$HOME/.ssh/{file}\"; : > \"$HOME/edited\"; }};; esac\nexec {} \"$@\"\n",
            real_ssh()
        );
        let o = rig.apply_with_ssh(Some(&script));
        let said = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{file}: {}", text(&o.stdout));
        assert!(said.contains("changed in the meantime"), "{said}");
        assert_eq!(std::fs::read(rig.generated()).unwrap(), generated);
        let edited = std::fs::read_to_string(rig.dir().join(file)).unwrap();
        assert!(edited.ends_with("Port 7\n"), "{edited}");
    }
}

#[test]
fn ssh_config_refuses_names_that_are_localhost_or_the_ip_address_of_another() {
    for nick in [
        "localhost",
        "LocalHost",
        "a.localhost",
        "127.0.0.1",
        "192.0.2.99",
        "127.1",
        "2130706433",
        "0x7f.1",
    ] {
        let rig = ssh_config_rig();
        put_nick(&rig.db, "BoxA", nick);
        let said = rig.refused();
        assert!(said.contains(nick) && said.contains("BoxA"), "{said}");
    }
    for (host, ssh) in [
        ("localhost", "u@192.0.2.12"),
        ("192.0.2.99", "u@192.0.2.12"),
        ("BoxC", "u@localhost:2200"),
        ("BoxC", "u@127.0.0.1:2200"),
    ] {
        let rig = ssh_config_rig();
        put_ssh_host(&rig.db, host, ssh);
        let said = rig.refused();
        assert!(said.contains(host), "{said}");
    }
    // a host that goes by its own address is fine
    let rig = ssh_config_rig();
    put_ssh_host(&rig.db, "192.0.2.12", "u@192.0.2.12:2200");
    rig.ok(&["--apply"]);
    assert_eq!(rig.ssh_g(&["192.0.2.12"]).0, "u@192.0.2.12:2200");
}

#[test]
fn ssh_config_refuses_to_cover_a_narrower_pattern_that_goes_elsewhere() {
    for (own, line) in [
        ("Host Box*\n  Port 1\n", 2),
        ("Host Box*\n  User bob\n", 2),
        ("Host Box*\n  HostName bastion.example.org\n", 2),
        (
            "Host Box*\n  Compression yes\n  ProxyJump bastion.example.org\n",
            3,
        ),
        ("Host 192.0.2.*\n  ProxyCommand nc %h %p\n", 2),
        ("Host * !mine\n  Port 1\n", 2),
        // a proxy on an entry that is right in all else
        (
            "Host BoxA\n  HostName 192.0.2.10\n  User ann\n  Port 2222\n  ProxyJump bastion\n",
            5,
        ),
        (
            "Host BoxA\n  HostName 192.0.2.10\n  User ann\n  Port 2222\n  ProxyCommand nc %h %p\n",
            5,
        ),
    ] {
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        let said = rig.refused();
        assert!(
            said.contains(&format!(".ssh/config:{line}")),
            "{own}: {said}"
        );
    }
}

#[test]
fn ssh_config_refuses_to_cover_a_match_whatever_the_order_of_its_criteria() {
    for own in [
        "Match localuser alice originalhost BoxA\n  HostName private.example.org\n",
        "Match originalhost BoxA localuser alice\n  Port 1\n",
        "Match exec \"true\" host Box*\n  User bob\n",
        "Match user=x originalhost=mine,boxa\n  ProxyJump bastion\n",
        "Match !originalhost mine localuser alice\n  Port 1\n",
        "Match final host 192.0.2.10\n  ProxyCommand nc %h %p\n",
    ] {
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        let said = rig.refused();
        assert!(said.contains(".ssh/config:2"), "{own}: {said}");
    }
    for own in [
        // the same as registered, not of our names, or not of these directives
        "Match localuser alice originalhost BoxA\n  Port 2222\n",
        "Match localuser alice originalhost mine\n  Port 1\n",
        "Match localuser alice originalhost BoxA\n  Compression yes\n",
        "Match localuser alice\n  Port 1\n",
    ] {
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        rig.ok(&["--apply"]);
        rig.goes_to_the_registry();
    }
}

#[test]
fn ssh_config_refuses_a_directory_others_can_write() {
    use std::os::unix::fs::PermissionsExt;
    let chmod = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    for mode in [0o770, 0o702] {
        let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
        chmod(&rig.dir(), mode);
        let said = rig.refused();
        assert!(
            said.contains("chmod go-w") && said.contains(".ssh"),
            "{said}"
        );

        // where a linked config really is
        let rig = ssh_config_rig();
        rig.make_dir();
        let shared = rig.home.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("config"), "Host mine\n").unwrap();
        std::os::unix::fs::symlink(shared.join("config"), rig.config()).unwrap();
        chmod(&shared, mode);
        let said = rig.refused();
        assert!(
            said.contains("chmod go-w") && said.contains("shared"),
            "{said}"
        );
        // sticky: nobody else can put a file in the place of ours
        chmod(&shared, mode | 0o1000);
        rig.ok(&["--apply"]);
    }
}

#[test]
fn ssh_config_expands_a_variable_in_an_include_and_refuses_one_that_is_not_set() {
    for own in ["Include ${HOME}/other\n", "Include ${HOME}/%%/../oth*\n"] {
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        std::fs::create_dir(rig.home.path().join("%")).unwrap();
        std::fs::write(rig.home.path().join("other"), "Host mine\n").unwrap();
        rig.ok(&[]);
        std::fs::write(rig.home.path().join("other"), "Host BoxA\n  Port 1\n").unwrap();
        let said = rig.refused();
        assert!(said.contains("other:1"), "{said}");
    }
    let rig = ssh_config_rig().with_config(b"Include ${NO_SUCH_VARIABLE_43}/x\n", 0o600);
    let said = rig.refused();
    assert!(said.contains("NO_SUCH_VARIABLE_43"), "{said}");
}

/// A library in `dir` that, loaded into a program, makes `$HOME` the home of the passwd entry.
#[cfg(target_os = "linux")]
fn passwd_home_is_home(dir: &std::path::Path) -> std::path::PathBuf {
    let (source, so) = (dir.join("pw.c"), dir.join("pw.so"));
    std::fs::write(
        &source,
        "#define _GNU_SOURCE\n#include <dlfcn.h>\n#include <pwd.h>\n#include <stdlib.h>\n\
         struct passwd *getpwuid(uid_t uid) {\n\
           struct passwd *(*real)(uid_t) = dlsym(RTLD_NEXT, \"getpwuid\");\n\
           struct passwd *pw = real(uid);\n\
           if (pw) pw->pw_dir = getenv(\"HOME\");\n\
           return pw;\n\
         }\n",
    )
    .unwrap();
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&so)
        .arg(&source)
        .arg("-ldl")
        .output()
        .expect("cc, which rustc links with");
    assert!(built.status.success(), "{}", text(&built.stderr));
    so
}

/// ssh takes `~` from the passwd entry, so here the entry itself is this test's: a small library
/// loaded into claudecat and ssh answers `getpwuid` with the rig's home. Nothing of the files is
/// rewritten, ssh is run with no `-F`, and the `~/.ssh` of whoever runs the tests is not read.
/// Linux only: the ssh of a Mac loads no library it is told to.
#[cfg(target_os = "linux")]
#[test]
fn ssh_config_is_loaded_by_the_real_ssh_from_the_home_of_the_passwd_entry() {
    let lib = tempfile::tempdir().unwrap();
    let so = passwd_home_is_home(lib.path());

    let apply = |rig: &SshConfigRig| {
        claudecat_command(rig.home.path())
            .args(["fleet", "ssh", "config", "--apply"])
            .env("CLAUDECAT_FLEET_URL", &rig.db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("HOME", rig.home.path())
            .env("LD_PRELOAD", &so)
            .output()
            .unwrap()
    };
    let ssh = |rig: &SshConfigRig, name: &str| {
        let o = Command::new("ssh")
            .args(["-G", name])
            .env("HOME", rig.home.path())
            .env("LD_PRELOAD", &so)
            .output()
            .expect("these tests need the real ssh: install the OpenSSH client");
        assert!(o.status.success(), "{}", text(&o.stderr));
        text(&o.stdout)
    };
    let rig = ssh_config_rig().with_config(b"Host *\n  Port 99\n", 0o600);
    let o = apply(&rig);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(!text(&o.stdout).contains("note:"), "{}", text(&o.stdout));
    for name in names_of_box_a() {
        let out = ssh(&rig, name);
        assert!(out.contains("hostname 192.0.2.10\n"), "{name}: {out}");
        assert!(out.contains("user ann\n"), "{name}: {out}");
        assert!(out.contains("port 2222\n"), "{name}: {out}");
    }
    // and it was our file that said so
    std::fs::remove_file(rig.generated()).unwrap();
    assert!(ssh(&rig, "BoxA").contains("port 99\n"));

    // what only the real files show: ssh takes no config that others can write (for the group
    // alone Debian's lets it pass, where the group is the user's own)
    let rig = ssh_config_rig().with_config(b"Host mine\n", 0o666);
    let before = rig.files();
    let o = apply(&rig);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    let said = text(&o.stderr);
    assert!(said.contains("Bad owner or permissions"), "{said}");
    let bytes = |files: Vec<(String, u64, u32, Vec<u8>)>| -> Vec<_> {
        files.into_iter().map(|(n, _, m, b)| (n, m, b)).collect()
    };
    assert_eq!(bytes(rig.files()), bytes(before));
}

#[test]
fn ssh_config_leaves_out_a_name_this_machines_ssh_refuses() {
    let refuses = format!(
        "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in *紅機*) echo 'hostname contains invalid characters' >&2; exit 255;; esac\nexec {} \"$@\"\n",
        real_ssh()
    );
    let rig = ssh_config_rig();
    let o = rig.apply_with_ssh(Some(&refuses));
    let said = text(&o.stderr);
    assert_eq!(o.status.code(), Some(0), "{said}");
    let told: Vec<&str> = said.lines().filter(|l| l.contains("紅機")).collect();
    assert_eq!(told.len(), 1, "{said}");
    assert!(
        told[0].contains("BoxA") && told[0].contains("invalid characters"),
        "{said}"
    );
    let generated = std::fs::read_to_string(rig.generated()).unwrap();
    assert!(
        generated.contains("\nHost BoxA boxa 192.0.2.10\n"),
        "{generated}"
    );
    assert!(!generated.contains("紅機"), "{generated}");
    for name in ["BoxA", "boxa", "192.0.2.10"] {
        assert_eq!(rig.ssh_g(&[name]).0, "ann@192.0.2.10:2222", "{name}");
    }

    // the same rule everywhere: nothing to change, and `ok` to `fleet ssh status`
    let bin = rig.home.path().join("ssh-bin");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let fake = rig.home.path().join("ssh");
    write_program(&fake, "#!/bin/sh\necho connected\necho listening\n");
    let json = |args: &[&str]| -> Value {
        let o = claudecat_command(rig.home.path())
            .args(["fleet", "ssh"])
            .args(args)
            .env("CLAUDECAT_FLEET_URL", &rig.db.stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_DATA_DIR", rig.home.path().join("data"))
            .env("CLAUDECAT_TEST_SEAMS", "1")
            .env("CLAUDECAT_SSH_PROGRAM", &fake)
            .env("HOME", rig.home.path())
            .env("PATH", &path)
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    };
    let v = json(&["config", "--json"]);
    assert_eq!(v["changed"], false);
    assert_eq!(v["left_out"][0]["host"], "BoxA");
    assert_eq!(v["left_out"][0]["name"], "紅機");
    let reason = v["left_out"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("invalid characters"), "{reason}");
    let v = json(&["status", "--host", "BoxA", "--json"]);
    assert_eq!(v["ssh_config"], "ok");

    // an ssh that takes nothing at all is no reason to leave a name out: the check refuses
    let rig = ssh_config_rig();
    let o = rig.apply_with_ssh(Some("#!/bin/sh\necho broken >&2\nexit 255\n"));
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains("broken"), "{}", text(&o.stderr));
    assert!(!rig.dir().exists());
}

#[test]
fn ssh_config_refuses_a_proxy_that_our_host_name_would_bring_in() {
    // neither criterion pair holds before: `BoxA` has no HostName yet
    for proxy in [
        "ProxyCommand nc bastion.example.org 22",
        "ProxyJump bastion",
    ] {
        let own = format!("Match originalhost BoxA host 192.0.2.10\n  {proxy}\n");
        let rig = ssh_config_rig().with_config(own.as_bytes(), 0o600);
        let said = rig.refused();
        assert!(said.contains("BoxA") && said.contains("proxy"), "{said}");
    }
}

#[test]
fn ssh_config_rollback_leaves_a_file_saved_since_and_keeps_the_backup() {
    let script = format!(
        "#!/bin/sh\nif [ -e \"$HOME/.ssh/claudecat.conf\" ]; then echo 'Host theirs' > \"$HOME/.ssh/config\"; exit 255; fi\nexec {} \"$@\"\n",
        real_ssh()
    );
    let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
    let o = rig.apply_with_ssh(Some(&script));
    let said = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert_eq!(std::fs::read(rig.config()).unwrap(), b"Host theirs\n");
    assert_eq!(rig.backups(), [b"Host mine\n".to_vec()]);
    assert!(said.contains(".claudecat-backup-config-"), "{said}");
}

#[test]
fn ssh_config_remove_puts_the_files_back_when_ssh_does_not_take_the_result() {
    let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
    rig.ok(&["--apply"]);
    let before: Vec<_> = rig.files().into_iter().map(|f| (f.0, f.2, f.3)).collect();
    let script = format!(
        "#!/bin/sh\n[ -e \"$HOME/.ssh/claudecat.conf\" ] || {{ echo 'no good' >&2; exit 255; }}\nexec {} \"$@\"\n",
        real_ssh()
    );
    let o = rig.config_with_ssh(Some(&script), &["--remove", "--apply"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains("no good"), "{}", text(&o.stderr));
    let after: Vec<_> = rig.files().into_iter().map(|f| (f.0, f.2, f.3)).collect();
    assert_eq!(after, before);
}

#[test]
fn ssh_config_refuses_where_an_include_would_read_the_backup() {
    let rig = ssh_config_rig();
    let hidden = format!("Include {}/.claudecat-*\n", rig.dir().display());
    let rig = rig.with_config(hidden.as_bytes(), 0o600);
    let refused = |rig: &SshConfigRig, args: &[&str]| {
        let before = rig.files();
        let o = rig.run(args);
        let said = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
        assert!(said.contains("backup"), "{said}");
        assert_eq!(rig.files(), before);
    };
    refused(&rig, &["--apply"]);

    // added once ours was installed
    let rig = ssh_config_rig();
    rig.ok(&["--apply"]);
    let hidden = format!(
        "{SSH_INCLUDE}Include {}/.claudecat-*\n",
        rig.dir().display()
    );
    std::fs::write(rig.config(), hidden).unwrap();
    refused(&rig, &["--remove", "--apply"]);
}

#[test]
fn ssh_config_refuses_a_name_of_this_machine_registered_to_another() {
    let me = this_host();
    let short = me.split('.').next().unwrap();
    for name in [me.as_str(), short] {
        let rig = ssh_config_rig();
        put_ssh_host(&rig.db, "BoxC", &format!("u@{name}:2200"));
        let said = rig.refused();
        assert!(said.contains(name) && said.contains("BoxC"), "{said}");
    }
    if short.chars().count() <= claudecat::fleet_nicks::NICK_MAX_CHARS {
        let rig = ssh_config_rig();
        put_nick(&rig.db, "BoxA", &short.to_lowercase());
        let said = rig.refused();
        assert!(said.contains("BoxA"), "{said}");
    }
    // the machine's own row is no other host's
    let rig = ssh_config_rig();
    put_ssh_host(&rig.db, &me, "u@192.0.2.12:2200");
    rig.ok(&["--apply"]);
    assert_eq!(rig.ssh_g(&[&me]).0, "u@192.0.2.12:2200");
}

#[test]
fn ssh_config_takes_an_ssh_that_cannot_be_asked_for_a_failure() {
    // it answers until our files are there
    let script = format!(
        "#!/bin/sh\n[ -e \"$HOME/.ssh/claudecat.conf\" ] && exit 127\nexec {} \"$@\"\n",
        real_ssh()
    );
    let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
    let o = rig.apply_with_ssh(Some(&script));
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert_eq!(std::fs::read(rig.config()).unwrap(), b"Host mine\n");
    assert_eq!(rig.files().len(), 1);
    // it is there and exits as `env` does for no program: not "ssh is not installed"
    let o = rig.apply_with_ssh(Some("#!/bin/sh\nexit 127\n"));
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert_eq!(rig.files().len(), 1);
}

#[test]
fn ssh_config_leaves_no_name_out_for_any_other_failure_of_ssh() {
    for fails in [
        "echo 'out of memory' >&2; exit 255",
        "echo 'hostname contains invalid characters' >&2; exit 1",
        "kill -9 $$",
    ] {
        let script = format!(
            "#!/bin/sh\nfor last; do :; done\n[ \"$last\" = 紅機 ] && [ ! -e \"$HOME/failed\" ] && {{ : > \"$HOME/failed\"; {fails}; }}\nexec {} \"$@\"\n",
            real_ssh()
        );
        let rig = ssh_config_rig();
        let o = rig.apply_with_ssh(Some(&script));
        let said = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{fails}: {}", text(&o.stdout));
        assert!(said.contains("紅機"), "{said}");
        assert!(!rig.dir().exists(), "{said}");
    }
}

/// `fleet ssh config` with the system-wide config of ssh under the test's control, and the files
/// in `~/.ssh` the very ones ssh reads. The `ssh` on the PATH is a stand-in: run without `-F`, it
/// has the real one read `~/.ssh/config` and then `$HOME/system`, as ssh reads the system's
/// after the user's (`$HOME/system-after` once our file stands in `~/.ssh`, when there is one).
/// The real `/etc/ssh` is not read: ssh leaves it out when it is given `-F`.
#[cfg(target_os = "linux")]
fn run_with_system_config(rig: &SshConfigRig, system: &str, after: &str, args: &[&str]) -> Output {
    let home = rig.home.path();
    let so = passwd_home_is_home(home);
    std::fs::write(home.join("system"), system).unwrap();
    std::fs::write(home.join("system-after"), after).unwrap();
    let bin = home.join("system-bin");
    std::fs::create_dir_all(&bin).unwrap();
    write_program(
        &bin.join("ssh"),
        &format!(
            "#!/bin/sh\nfor a; do [ \"$a\" = -F ] && exec {ssh} \"$@\"; done\n\
             system=$HOME/system; [ -e \"$HOME/.ssh/claudecat.conf\" ] && system=$HOME/system-after\n\
             {{ cat \"$HOME/.ssh/config\" 2>/dev/null; printf '\\nMatch all\\n'; cat \"$system\"; }} > \"$HOME/both\"\n\
             exec {ssh} -F \"$HOME/both\" \"$@\"\n",
            ssh = real_ssh()
        ),
    );
    claudecat_command(home)
        .args(["fleet", "ssh", "config"])
        .args(args)
        .env("CLAUDECAT_FLEET_URL", &rig.db.stub.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", home.join("data"))
        .env("HOME", home)
        .env("LD_PRELOAD", &so)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn ssh_config_keeps_a_proxy_the_system_config_gives() {
    for proxy in ["ProxyJump bastion", "ProxyCommand nc %h %p"] {
        let key = proxy.split(' ').next().unwrap().to_lowercase();
        for system in [
            // lost once our HostName is an address
            format!("Match host boxb.*\n  {proxy}\n"),
            format!("Match exec \"true\" host boxb.*\n  {proxy}\n"),
            // the same, seen only by `ssh ben@boxb.local`: whoever runs this is not called that
            format!("Match host boxb.* user ben\n  {proxy}\n"),
            format!("Match host boxb.* user ben\n  {proxy}\nHost boxb.local\n  User ben\n"),
            format!("Match exec \"true\" user ben host boxb.*\n  {proxy}\n"),
            // brought in by it
            format!("Match originalhost BoxA host 192.0.2.10\n  {proxy}\n"),
        ] {
            let rig = ssh_config_rig();
            for args in [&[][..], &["--apply"][..]] {
                let o = run_with_system_config(&rig, &system, &system, args);
                let said = text(&o.stderr);
                assert_eq!(o.status.code(), Some(1), "{system}: {}", text(&o.stdout));
                assert!(said.contains(&key), "{system}: {said}");
                assert!(!rig.dir().exists(), "{system}: {said}");
            }
        }
        // registered with the local user, where the config logs `ssh <name>` in as another
        let me = Command::new("id").arg("-un").output().unwrap();
        let me = text(&me.stdout).trim().to_owned();
        let rig = ssh_config_rig();
        put_ssh_host(&rig.db, "boxc.local", &format!("{me}@192.0.2.12"));
        let system = format!("Host *\n  User other\nMatch host boxc.* user {me}\n  {proxy}\n");
        let o = run_with_system_config(&rig, &system, &system, &[]);
        let said = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
        assert!(said.contains(&format!("{me}@boxc.local")), "{said}");

        // one for every host stays, and is no reason to refuse, on the next run either
        let rig = ssh_config_rig();
        let system = format!("Host *\n  {proxy}\n");
        for _ in 0..2 {
            let o = run_with_system_config(&rig, &system, &system, &["--apply"]);
            assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        }

        // what only the files themselves show: the old ones come back
        let rig = ssh_config_rig().with_config(b"Host mine\n", 0o600);
        let o = run_with_system_config(&rig, &system, "", &["--apply"]);
        let said = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
        assert!(said.contains(&key), "{said}");
        assert_eq!(std::fs::read(rig.config()).unwrap(), b"Host mine\n");
        assert_eq!(rig.files().len(), 1);
    }
}

/// The flags of the project and join commands (#47), read from the help: no store is reached.
#[test]
fn project_and_join_help_list_their_flags() {
    let home = tempfile::tempdir().unwrap();
    let help = |args: &[&str]| {
        let out = claudecat_command(home.path())
            .env("HOME", home.path())
            .args(args)
            .arg("--help")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for (args, listed) in [
        (
            &["fleet", "project"][..],
            &["show", "status", "register", "backfill"][..],
        ),
        (&["fleet", "project", "status"], &["--dir", "--json"]),
        (&["fleet", "project", "show"], &["--dir", "--json"]),
        (
            &["fleet", "project", "register"],
            &[
                "--squad",
                "--project",
                "--dir",
                "--as",
                "--by",
                "--quote",
                "--replace",
            ],
        ),
        (&["fleet", "project", "backfill"], &["--apply"]),
        (&["fleet", "join"], &["--dir", "--as", "--json"]),
        (&["fleet", "captain"], &["take", "end", "show"]),
        (
            &["fleet", "captain", "take"],
            &["--squad", "--as", "--reason", "--by", "--quote"],
        ),
    ] {
        let said = help(args);
        for word in listed {
            assert!(said.contains(word), "{args:?} lacks {word}: {said}");
        }
    }
}

/// An identity argument that does not read is a usage error (#47), before any store.
#[test]
fn bad_owner_is_usage_exit_2() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["fleet", "join", "--as", "foo"][..],
        &["fleet", "whoami", "--as", "foo"],
        &["fleet", "peek", "--as", "foo"],
        // one session or one squad
        &["fleet", "peek"],
        &["fleet", "peek", "--as", "h/s", "--squad", "q"],
        &[
            "fleet",
            "project",
            "register",
            "--squad",
            "s",
            "--project",
            "k",
            "--as",
            "foo",
        ],
        &["fleet", "captain", "take", "--as", "foo", "--reason", "r"],
        &["fleet", "captain", "end", "--as", "foo", "--reason", "r"],
        // who asks and why: one of the two, whole
        &["fleet", "captain", "take", "--as", "h/s"],
        &["fleet", "captain", "take", "--as", "h/s", "--quote", "q"],
        &[
            "fleet",
            "captain",
            "end",
            "--as",
            "h/s",
            "--by",
            "supervisor",
        ],
        &[
            "fleet",
            "captain",
            "take",
            "--as",
            "h/s",
            "--reason",
            "r",
            "--by",
            "supervisor",
            "--quote",
            "q",
        ],
        // roles there are no more
        &["fleet", "role", "show"],
    ] {
        let out = claudecat_command(home.path())
            .env("HOME", home.path())
            .args(args)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {said}");
    }
}

/// `fleet sessions edit gpu s <extra>`: exit code, stdout, stderr.
fn edit_in(db: &Sqlited, session: &str, extra: &[&str]) -> (i32, String, String) {
    let mut args = vec!["fleet", "sessions", "edit", "gpu", session];
    args.extend_from_slice(extra);
    let o = run(&db.stub, &args);
    (
        o.status.code().unwrap_or(-1),
        text(&o.stdout),
        text(&o.stderr),
    )
}

/// A row with every field given, for `edit` to leave alone.
fn full_row(db: &Sqlited, session: &str) {
    let given = [
        "--window",
        "claude",
        "--start",
        "resume",
        "--arg",
        "--remote-control",
        "rc",
        "--arg",
        "--model",
        "old",
        "--env",
        "NO_COLOR=1",
        "--env",
        "API_TOKEN=first-value",
        "--nudge",
        "go on",
        "--notify",
        "aib:b:n",
        "--wake-on",
        "aib:b:w",
        "--group",
        "grp",
        "--aib-alias",
        "one",
        "--aib-alias",
        "two",
        "--squad",
        "tools",
        "--flagship",
    ];
    let (code, _, err) = set_in(db, "gpu", session, &given);
    assert_eq!(code, 0, "{err}");
}

/// The one listed row `session`, as the JSON has it.
fn listed_row(db: &Sqlited, session: &str) -> Value {
    listed(&db.stub, &["fleet", "sessions", "--json"])
        .into_iter()
        .find(|r| r["session"] == session)
        .unwrap()
}

/// The stored cells of a row, but for `updated_at`: also what the listing masks.
fn cells_of(db: &Sqlited, session: &str) -> Vec<String> {
    db.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT json_array(window, dir, name, start, launcher, args, enabled, squad, flagship, env, nudge, notify, wake_on, group_name, aib_aliases) FROM claudecat_fleet_sessions_v2 WHERE session = ?",
            [session],
            |r| r.get::<_, String>(0),
        )
        .map(|text| {
            serde_json::from_str::<Vec<Value>>(&text)
                .unwrap()
                .iter()
                .map(Value::to_string)
                .collect()
        })
        .unwrap()
}

/// `edit` shows the change and writes nothing; with `--apply` it writes that field and every other
/// one stays, the flagship, the aliases and a masked env value included.
#[test]
fn sessions_edit_changes_what_is_given_and_keeps_the_rest() {
    let db = sqlited();
    full_row(&db, "s");
    let before = cells_of(&db, "s");
    let shown = "  args: [\"--remote-control\",\"rc\",\"--model\",\"old\"] -> [\"--remote-control\",\"rc\",\"--model\",\"new\"]\n";
    let (code, out, err) = edit_in(&db, "s", &["--model", "new"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.starts_with(&format!("would change: gpu s\n{shown}")),
        "{out}"
    );
    assert!(
        out.ends_with("nothing is written; give --apply to write it\n"),
        "{out}"
    );
    assert_eq!(cells_of(&db, "s"), before);

    let (code, out, err) = edit_in(&db, "s", &["--model", "new", "--apply"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with(&format!("change: gpu s\n{shown}")), "{out}");
    assert!(out.contains("saved: gpu s\n"), "{out}");
    assert!(out.contains("not checked: whether gpu"), "{out}");
    let mut wanted = before.clone();
    wanted[5] = json!("[\"--remote-control\",\"rc\",\"--model\",\"new\"]").to_string();
    assert_eq!(cells_of(&db, "s"), wanted);

    // the same again: nothing to change, nothing sent to be written
    let (code, out, _) = edit_in(&db, "s", &["--model", "new", "--apply"]);
    assert_eq!((code, out.as_str()), (0, "no change: gpu s\n"));
}

/// Every option reaches its own field, and `--clear` empties the ones a row may be without.
#[test]
fn sessions_edit_reaches_every_field() {
    let db = sqlited();
    full_row(&db, "s");
    let given = [
        "--dir",
        "/srv/new",
        "--name",
        "m",
        "--window",
        "w2",
        "--start",
        "new",
        "--launcher",
        "zcode",
        "--arg",
        "--effort",
        "high",
        "--rm-arg",
        "--remote-control",
        "--env",
        "API_TOKEN=second-value",
        "--rm-env",
        "NO_COLOR",
        "--nudge",
        "on",
        "--notify",
        "aib:b:n2",
        "--wake-on",
        "aib:b:w2",
        "--group",
        "g2",
        "--aib-alias",
        "three",
        "--disable",
        "--no-flagship",
        "--apply",
    ];
    let (code, out, err) = edit_in(&db, "s", &given);
    assert_eq!(code, 0, "{err}");
    assert!(
        !out.contains("second-value") && !out.contains("first-value"),
        "{out}"
    );
    assert!(out.contains("  env: "), "{out}");
    let text = |s: &str| json!(s).to_string();
    assert_eq!(
        cells_of(&db, "s"),
        [
            text("w2"),
            text("/srv/new"),
            text("m"),
            text("new"),
            text("zcode"),
            text("[\"--model\",\"old\",\"--effort\",\"high\"]"),
            "0".into(),
            text("tools"),
            "0".into(),
            text("{\"API_TOKEN\":\"second-value\"}"),
            text("on"),
            text("aib:b:n2"),
            text("aib:b:w2"),
            text("g2"),
            text("[\"three\"]"),
        ]
    );
    let cleared = [
        "--clear",
        "window",
        "--clear",
        "nudge",
        "--clear",
        "notify",
        "--clear",
        "wake-on",
        "--clear",
        "group",
        "--clear",
        "aib-alias",
        "--clear",
        "squad",
        "--enable",
        "--apply",
    ];
    let (code, _, err) = edit_in(&db, "s", &cleared);
    assert_eq!(code, 0, "{err}");
    let row = listed_row(&db, "s");
    for field in ["window", "nudge", "notify", "wake_on", "group", "squad"] {
        assert_eq!(row[field], Value::Null, "{field}: {row}");
    }
    assert_eq!(row["aib_aliases"], json!([]));
    assert_eq!(row["enabled"], json!(true));
}

/// A masked env value that changes is told as a change, without either value.
#[test]
fn sessions_edit_tells_a_masked_change() {
    let db = sqlited();
    full_row(&db, "s");
    let both = [
        "--env",
        "API_TOKEN=other-value",
        "--env",
        "NO_COLOR=0",
        "--apply",
    ];
    let (code, out, err) = edit_in(&db, "s", &both);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"NO_COLOR\":\"0\""), "{out}");
    assert!(
        out.contains("  env, not shown: a value -> another value (API_TOKEN)\n"),
        "{out}"
    );
    assert!(
        !out.contains("first-value") && !out.contains("other-value"),
        "{out}"
    );
    assert!(cells_of(&db, "s")[9].contains("other-value"));
}

/// What cannot be meant is refused with nothing written.
#[test]
fn sessions_edit_refuses_what_it_cannot_do() {
    let db = sqlited();
    full_row(&db, "s");
    let twice = ["--arg", "--add-dir", "/a", "--arg", "--add-dir", "/b"];
    let (code, _, err) = set_in(&db, "gpu", "t", &twice);
    assert_eq!(code, 0, "{err}");
    let before = (cells_of(&db, "s"), cells_of(&db, "t"));
    for (session, args, said) in [
        (
            "s",
            &["--rm-arg", "--effort"][..],
            "the row has no flag --effort",
        ),
        ("s", &["--rm-env", "NONE"], "the row has no env key `NONE`"),
        (
            "s",
            &["--env", "A=1", "--rm-env", "A"],
            "env key `A` is both given and removed",
        ),
        (
            "s",
            &["--model", "a", "--arg", "--model", "b"],
            "the flag --model is named twice",
        ),
        (
            "s",
            &["--group", "g", "--clear", "group"],
            "--group is both given and cleared",
        ),
        (
            "s",
            &["--aib-alias", "g", "--clear", "aib-alias"],
            "--aib-alias is both given and cleared",
        ),
        ("s", &["--model=-x"], "args value must not start with -"),
        (
            "s",
            &["--dir", "/srv/t"],
            "is already session `t`'s directory",
        ),
        (
            "t",
            &["--arg", "--add-dir", "/c"],
            "the row has the flag --add-dir 2 times",
        ),
        ("t", &["--flagship"], "--flagship needs a squad"),
        (
            "t",
            &["--squad", "tools", "--flagship"],
            "squad tools already has a flagship: gpu/s",
        ),
        ("none", &["--model", "x"], "no session none on host gpu"),
    ] {
        let mut args = args.to_vec();
        args.push("--apply");
        let (code, out, err) = edit_in(&db, session, &args);
        assert_eq!(code, 1, "{args:?}: {out}");
        assert!(err.contains(said), "{args:?}: {err}");
        assert!(out.is_empty(), "{args:?}: {out}");
    }
    let o = run(
        &db.stub,
        &["fleet", "sessions", "--host", "gpu", "edit", "gpu", "s"],
    );
    assert_eq!(o.status.code(), Some(1));
    assert_eq!((cells_of(&db, "s"), cells_of(&db, "t")), before);
}

/// A cell that cannot be read reads as none given: written back, it would be lost with nobody told.
#[test]
fn sessions_edit_refuses_a_row_it_cannot_read_whole() {
    for (column, said) in [
        ("nudge", "nudge is not text"),
        ("squad", "its squad or flagship cannot be read"),
        ("flagship", "its squad or flagship cannot be read"),
    ] {
        let db = sqlited();
        full_row(&db, "s");
        let sql = format!("UPDATE claudecat_fleet_sessions_v2 SET {column} = x'0102'");
        db.conn.lock().unwrap().execute(&sql, []).unwrap();
        let (code, out, err) = edit_in(&db, "s", &["--model", "new", "--apply"]);
        assert_eq!(code, 1, "{column}: {out}");
        assert!(err.contains(said), "{column}: {err}");
        let sql = format!(
            "SELECT {column} = x'0102' AND args LIKE '%old%' FROM claudecat_fleet_sessions_v2"
        );
        let kept: bool = db
            .conn
            .lock()
            .unwrap()
            .query_row(&sql, [], |r| r.get(0))
            .unwrap();
        assert!(kept, "{column}");
    }
}

/// A flagship moved to another squad is a member there: that squad may have its own.
#[test]
fn sessions_edit_moves_a_flagship_as_a_member() {
    let db = sqlited();
    full_row(&db, "s");
    let (code, out, err) = edit_in(&db, "s", &["--squad", "other", "--apply"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("  squad: 'tools' -> 'other'\n  flagship: 1 -> 0\n"),
        "{out}"
    );
    let row = listed_row(&db, "s");
    assert_eq!(
        (&row["squad"], &row["flagship"]),
        (&json!("other"), &json!(false))
    );
}

/// A row written by somebody else between the reading and the writing is not overwritten, and one
/// removed meanwhile is not made again.
#[test]
fn sessions_edit_does_not_overwrite_a_change_made_meanwhile() {
    for meanwhile in [
        "UPDATE claudecat_fleet_sessions_v2 SET name = 'theirs', updated_at = '2026-01-01T00:00:00Z'",
        "DELETE FROM claudecat_fleet_sessions_v2",
    ] {
        let armed = Arc::new(Mutex::new(false));
        let on = Arc::clone(&armed);
        let db = store_with(move |conn, body| {
            // after the row was read
            if body.to_string().contains("FROM claudecat_fleet_sessions_v2 WHERE host = ?")
                && std::mem::take(&mut *on.lock().unwrap())
            {
                conn.execute(meanwhile, []).unwrap();
            }
        });
        full_row(&db, "s");
        *armed.lock().unwrap() = true;
        let (code, out, err) = edit_in(&db, "s", &["--model", "new", "--apply"]);
        assert_eq!(code, 1, "{out}");
        assert!(err.contains("was changed or removed meanwhile"), "{err}");
        assert!(!out.contains("saved: "), "{out}");
        let names: Vec<Value> = listed(&db.stub, &["fleet", "sessions", "--json"])
            .iter()
            .map(|r| r["name"].clone())
            .collect();
        let left = if meanwhile.starts_with("UPDATE") {
            vec![json!("theirs")]
        } else {
            vec![]
        };
        assert_eq!(names, left);
    }
}

/// On the row's own machine its allowlist is asked, and a row it would not start is told of.
#[test]
fn sessions_edit_warns_of_a_row_this_machine_would_not_start() {
    let db = sqlited();
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", ".", "s", "--dir", "/srv/s", "--name", "n",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let edit = |flag: &[&str]| {
        let mut args = vec!["fleet", "sessions", "edit", ".", "s"];
        args.extend_from_slice(flag);
        let o = run(&db.stub, &args);
        assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
        assert!(!text(&o.stdout).contains("not checked"));
        text(&o.stderr)
    };
    let err = edit(&["--launcher", "zcode"]);
    assert!(
        err.contains("this machine would not start the row: launcher `zcode`"),
        "{err}"
    );
    assert_eq!(edit(&["--start", "new"]), "");
}

/// The listing without `--wide`: the columns a person reads first, and in PROBLEM only what needs
/// somebody. `--wide` has every column and is no matter for the JSON.
#[test]
fn sessions_listing_shows_first_what_a_person_reads_first() {
    let db = sqlited();
    full_row(&db, "s");
    let (code, _, err) = set_in(&db, "gpu", "bad", &["--launcher", "zcode", "--disable"]);
    assert_eq!(code, 0, "{err}");
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<String> = out.lines().skip(1).map(squeeze).collect();
    assert_eq!(lines[0], "SQUAD HOST SESSION EN RUN ACTIVE MODEL PROBLEM");
    assert!(lines[1].starts_with("tools* gpu s 1 - - old "), "{out}");
    assert_eq!(
        lines[2],
        "- gpu bad 0 - - - launcher `zcode` is not in this machine's allowlist"
    );
    assert_eq!(lines[3], "MODEL is what the row gives; all columns: --wide");
    let o = run(&db.stub, &["fleet", "sessions", "--wide", "--json"]);
    assert_eq!(o.status.code(), Some(2));
}

/// `fleet config` keeps the zsh setting beside the synced files (#53).
#[test]
fn config_installs_and_reports_the_zsh_setting() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join(".zshenv");
    std::fs::write(&file, "export MINE=1\n").unwrap();
    let run = |what: &str, shell: &str| {
        claudecat_command(home.path())
            .args(["fleet", "config", what])
            .env("HOME", home.path())
            .env("SHELL", shell)
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap()
    };
    assert_eq!(code(&run("install", "/bin/bash")), 0);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "export MINE=1\n");
    let bash = run("status", "/bin/bash");
    assert_eq!(code(&bash), 0, "{}", text(&bash.stdout));
    assert!(text(&bash.stdout).contains("~/.zshenv: not applicable (login shell: bash)"));
    let lacking = run("status", "/bin/zsh");
    assert_eq!(code(&lacking), 1);
    assert!(text(&lacking.stdout).contains("~/.zshenv: missing"));
    assert_eq!(code(&run("install", "/bin/zsh")), 0);
    let now = std::fs::read_to_string(&file).unwrap();
    assert!(now.starts_with("export MINE=1\n") && now.contains("sh_word_split no_nomatch\n"));
    let good = run("status", "/bin/zsh");
    assert_eq!(code(&good), 0, "{}", text(&good.stdout));
}

// ---- the LAN first (#54) -----------------------------------------------------------

/// Registers this machine, and gives `caps` to it and to `BoxA`.
fn on_one_lan(rig: &SshConfigRig, mine: &str, of_box_a: &str) {
    exec(
        &rig.db,
        &format!(
            "INSERT OR REPLACE INTO claudecat_fleet_hosts (host, ssh, updated_at, caps) VALUES ({}, 'me@192.0.2.50', '2026-01-01T00:00:00Z', {})",
            sql_text(&this_host()),
            sql_text(mine)
        ),
    );
    exec(
        &rig.db,
        &format!(
            "UPDATE claudecat_fleet_hosts SET caps = {} WHERE host = 'BoxA'",
            sql_text(of_box_a)
        ),
    );
}

#[test]
fn ssh_config_tries_the_lan_first_only_between_hosts_of_one_lan() {
    let rig = ssh_config_rig();
    on_one_lan(&rig, "[]", "[]");
    rig.ok(&["--apply"]);
    let plain = std::fs::read_to_string(rig.generated()).unwrap();
    assert!(!plain.contains("ProxyCommand"), "{plain}");

    // one side alone, or two LANs, change nothing
    for (mine, theirs) in [
        (r#"["lan-home"]"#, "[]"),
        ("[]", r#"["lan-home"]"#),
        (r#"["lan-home"]"#, r#"["lan-office"]"#),
        (r#"["gpu"]"#, r#"["gpu"]"#),
    ] {
        on_one_lan(&rig, mine, theirs);
        assert!(rig.ok(&[]).contains("nothing to change"), "{mine} {theirs}");
    }

    on_one_lan(&rig, r#"["gpu","lan-home"]"#, r#"["lan-home"]"#);
    rig.ok(&["--apply"]);
    let lan = std::fs::read_to_string(rig.generated()).unwrap();
    let line = lan
        .split_inclusive('\n')
        .find(|l| l.contains("ProxyCommand"))
        .unwrap();
    assert!(
        line.starts_with("    ProxyCommand /")
            && line.ends_with("/claudecat fleet ssh dial boxa.local %h %p\n"),
        "{line}"
    );
    assert_eq!(lan.matches("ProxyCommand").count(), 1, "{lan}");
    assert_eq!(lan.replace(line, ""), plain, "nothing else changes");
    rig.goes_to_the_registry();
    assert!(rig.ssh_g(&["ann@192.0.2.10"]).1.contains("boxa.local"));
    // the ssh of a Mac says `proxycommand none`
    assert!(!rig.ssh_g(&["boxb.local"]).1.contains(" dial "));
    assert!(rig.ok(&["--apply"]).contains("nothing to change"));

    // and back
    on_one_lan(&rig, "[]", r#"["lan-home"]"#);
    rig.ok(&["--apply"]);
    assert_eq!(std::fs::read_to_string(rig.generated()).unwrap(), plain);
}

#[test]
fn ssh_config_does_not_take_the_place_of_the_users_own_proxy() {
    for own in ["ProxyCommand nc %h %p", "ProxyJump gate.example"] {
        let rig = ssh_config_rig().with_config(format!("Host *\n  {own}\n").as_bytes(), 0o600);
        on_one_lan(&rig, r#"["lan-home"]"#, r#"["lan-home"]"#);
        let said = rig.refused();
        assert!(said.contains("proxy"), "{said}");
    }
}

/// The dialler passes bytes both ways as they come, and ends when the other end does. The name is
/// on no LAN, so it is the registered address that answers, within the time a lookup may take.
#[test]
fn ssh_dial_falls_back_to_the_registered_address_and_passes_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        // no line end: it must not wait for one
        s.write_all(b"SSH-").unwrap();
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        s.write_all(&got).unwrap();
        got.len()
    });
    let started = std::time::Instant::now();
    let home = tempfile::tempdir().unwrap();
    let mut child = claudecat_command(home.path())
        .args(["fleet", "ssh", "dial", "no-such-box.invalid"])
        .args(["127.0.0.1", &port])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    // a dialler that holds bytes back fails this test instead of hanging it
    let pid = child.id();
    let (done, ended) = std::sync::mpsc::channel::<()>();
    let watch = std::thread::spawn(move || {
        if ended.recv_timeout(std::time::Duration::from_secs(20))
            == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    });
    let mut head = [0u8; 4];
    out.read_exact(&mut head).unwrap();
    assert_eq!(&head, b"SSH-");
    let waited = started.elapsed();
    assert!(waited < std::time::Duration::from_secs(5), "{waited:?}");
    let sent: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut input = child.stdin.take().unwrap();
    let copy = sent.clone();
    let writer = std::thread::spawn(move || input.write_all(&copy).unwrap());
    let mut back = Vec::new();
    out.read_to_end(&mut back).unwrap();
    writer.join().unwrap();
    assert!(back == sent, "{} bytes came back", back.len());
    assert_eq!(server.join().unwrap(), sent.len());
    drop(done);
    watch.join().unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn ssh_dial_says_which_host_did_not_answer() {
    let port = {
        let gone = TcpListener::bind("127.0.0.1:0").unwrap();
        gone.local_addr().unwrap().port().to_string()
    };
    let home = tempfile::tempdir().unwrap();
    let o = claudecat_command(home.path())
        .args(["fleet", "ssh", "dial", "no-such-box.invalid"])
        .args(["127.0.0.1", &port])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    let said = text(&o.stderr);
    assert!(
        said.contains(&format!("connect to host 127.0.0.1 port {port}: ")),
        "{said}"
    );
    assert!(o.stdout.is_empty());
}

/// ssh killed, and a server that neither answers nor closes: the dialler does not stay behind.
#[test]
fn ssh_dial_ends_soon_after_its_input_does() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let home = tempfile::tempdir().unwrap();
    let mut child = claudecat_command(home.path())
        .args(["fleet", "ssh", "dial", "no-such-box.invalid"])
        .args(["127.0.0.1", &port])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let _silent = listener.accept().unwrap();
    let started = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > std::time::Duration::from_secs(40) {
            let _ = child.kill();
            panic!("the dialler is still there");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// `fleet watch --once` with the fleet's own table out of reach and llm4cc answering: the page is
/// printed, says what it could not read, and still tells the jobs.
#[test]
fn watch_prints_the_page_with_what_could_not_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("llm4cc");
    std::fs::write(
        &fake,
        "#!/bin/sh\n[ \"$*\" = 'board dispatch list --all-boards --json --everyone' ] && exec echo '{\"to\":[],\"truncated\":false,\"dispatches\":[{\"id\":7,\"state\":\"accepted\",\"assignee\":\"eve\",\"author\":\"bob\",\"title\":\"t\"}]}'\n[ \"$*\" = 'run status --json' ] || exit 2\necho '{\"fleet_available\":true,\"unreachable\":[],\"hosts\":[{\"label\":\"boxa\",\"runs\":[{\"agent\":\"codex\",\"name\":\"job1\",\"state\":\"running\",\"finished_at\":null,\"eta_remaining_s\":600,\"from\":{\"name\":\"\",\"window\":\"amy\"}}]}]}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let stub = stub(vec![], 500);
    let watch = |args: &[&str]| {
        claudecat_command(home.path())
            .args(["fleet", "watch"])
            .args(args)
            .env("CLAUDECAT_FLEET_URL", &stub.url)
            .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
            .env("CLAUDECAT_DATA_DIR", home.path().join("data"))
            .env("HOME", home.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap()
    };
    let o = watch(&["--once"]);
    let page = String::from_utf8_lossy(&o.stdout).into_owned();
    assert_eq!(o.status.code(), Some(0), "{page}");
    assert!(page.contains("■ 等你決定：不確定，有資料讀不到"), "{page}");
    assert!(
        page.contains("codex 版本不明@boxa  job1（amy 派）"),
        "{page}"
    );
    // asked of everyone, so the sessions need not be known
    assert!(page.contains("#7 t（bob 派）"), "{page}");
    assert!(page.contains("讀不到視窗："), "{page}");
    assert!(!page.contains("TOPSECRET"), "{page}");
    // a list of everyone that fails is not covered up by a shorter one
    let broken = std::fs::read_to_string(&fake)
        .unwrap()
        .replace("&& exec echo '{\"to\"", "&& exit 1; : '{\"to\"");
    std::fs::write(&fake, broken).unwrap();
    let page = String::from_utf8_lossy(&watch(&["--once"]).stdout).into_owned();
    assert!(
        page.contains("讀不到看板派工：指令失敗（結束碼 1）"),
        "{page}"
    );
    // not a terminal, and not asked for one page
    assert_eq!(watch(&[]).status.code(), Some(1));
}

/// The page on a terminal goes on as the claudecat installed since, and stays whole while that
/// one cannot be run (#63).
#[test]
fn watch_on_a_terminal_goes_on_as_the_claudecat_installed_since() {
    use std::io::Read as _;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    let rig = PatrolRig::new();
    stream_install(&rig);
    let wanted = "fleet watch --every 5";
    let args: Vec<&str> = wanted.split(' ').collect();
    let installed = rig.path_of("bin/installed-claudecat");
    let mut command = command_of_a_copy(&rig.command(&rig.db.stub.url, &args), &installed);
    let (mut ours, mut theirs) = (-1, -1);
    // SAFETY: both numbers are written by the call, and the three null pointers ask for the
    // defaults; each descriptor is then owned by one `File` alone.
    let (mut screen, terminal) = unsafe {
        let made = libc::openpty(
            &raw mut ours,
            &raw mut theirs,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert_eq!(made, 0);
        libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC);
        (
            std::fs::File::from_raw_fd(ours),
            std::fs::File::from_raw_fd(theirs),
        )
    };
    let watcher = KillChild(Some(
        command
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stderr(terminal.try_clone().unwrap())
            .stdout(terminal)
            .spawn()
            .unwrap(),
    ));
    drop(command);
    let pid = watcher.0.as_ref().unwrap().id();
    let shown = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = std::sync::Arc::clone(&shown);
    std::thread::spawn(move || {
        let mut part = [0; 4096];
        while let Ok(n @ 1..) = screen.read(&mut part) {
            kept.lock().unwrap().extend_from_slice(&part[..n]);
        }
    });
    let text_shown = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();
    // each drawing begins at the top left
    let drawings = || text_shown().matches("\x1b[H").count();
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "never {what}: {}",
                text_shown()
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    until("drawn", &|| drawings() >= 2);
    let next = rig.path_of("bin/next");
    std::fs::write(&next, "not a program").unwrap();
    std::fs::rename(&next, &installed).unwrap();
    let before = drawings();
    until("went on as before", &|| drawings() >= before + 8);
    // cleared once, by the one process, and nothing of the failure is on the page
    assert_eq!(text_shown().matches("\x1b[2J").count(), 1);
    assert!(!text_shown().contains("cannot run"), "{}", text_shown());
    write_program(&next, SAYS_IT_RUNS);
    std::fs::rename(&next, &installed).unwrap();
    let renewed = rig.path_of("renewed");
    until("renewed", &|| renewed.exists());
    assert_eq!(
        std::fs::read_to_string(&renewed).unwrap().trim(),
        format!("{pid} {wanted}")
    );
}

// ---- `fleet peek` ---------------------------------------------------------------------------

const DOER: &str = "3925cdfc-68cf-44b7-ad23-77d0764802f7";
const QUIET: &str = "989b465e-8cfc-4901-a72c-d4daabf7d0a3";
const FAR: &str = "cb8d97e3-e611-4542-8c08-82a292860a1e";

/// Records how it was asked; answers `cort-reply` and ends with the code in `cort-exit`.
const PEEK_CORT: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/cort-calls"
cat "$HOME/cort-reply"
exit "$(cat "$HOME/cort-exit" 2>/dev/null || echo 0)"
"#;

/// Squad `bsr`: `doer` runs, with a note and dispatches; `quiet` runs and wrote no note; `old` is
/// told by a build without conversation ids; `far` is on a machine that went silent 3 hours ago.
/// `other` is in no squad.
fn peek_rig() -> PatrolRig {
    let rig = list_rig();
    write_program(&rig.path_of("bin/fake-cort-notes"), PEEK_CORT);
    write_program(
        &rig.path_of("bin/tmux"),
        "#!/bin/sh\necho \"$*\" >> \"$HOME/tmux-calls\"\nexit 1\n",
    );
    for (host, session, extra) in [
        ("gpu", "doer", &["--squad", "bsr", "--aib-alias", "Do"][..]),
        ("gpu", "quiet", &["--squad", "bsr"]),
        ("gpu", "old", &["--squad", "bsr"]),
        ("far", "far", &["--squad", "bsr"]),
        ("gpu", "other", &[]),
    ] {
        register(&rig, host, session, extra);
    }
    let at = now();
    let running = |session: &str, id: Option<&str>| {
        let mut told = json!({"session": session, "enabled": true, "state": "ok",
            "running": true, "pid": 42, "health": "busy",
            "activity_at": claudecat::fleet::rfc3339_utc(at - 300)});
        if let Some(id) = id {
            told["session_id"] = json!(id);
        }
        serde_json::from_value(told).unwrap()
    };
    let here = vec![
        running("doer", Some(DOER)),
        running("quiet", Some(QUIET)),
        running("old", None),
    ];
    push_snapshot(&rig.db, &pushed_snapshot(at, "gpu", 120, here, vec![]));
    let far = vec![running("far", Some(FAR))];
    push_snapshot(&rig.db, &pushed_snapshot(at, "far", 3 * 3600, far, vec![]));
    let note = |id: &str, doing: &str| {
        json!({"session": id, "found": true, "doing": doing, "next": "run the tests",
            "written_at": claudecat::fleet::rfc3339_utc(at - 1200), "waiting": ["the owner"]})
    };
    cort_says(
        &rig,
        &json!({"read_at": claudecat::fleet::rfc3339_utc(at), "notes": [
            note(DOER, "peek\u{1b}[2J"), {"session": QUIET, "found": false}, note(FAR, "x")
        ]}),
        0,
    );
    let mut taken = marked(12, &["Do"], None, "accepted", Some("doer"));
    taken["eta_due_at"] = json!((at + 600) * 1000);
    let mut held = marked(13, &["doer"], None, "accepted", Some("doer"));
    held["held_for"] = json!("the deploy");
    held["held_at"] = json!((at - 60) * 1000);
    reply(&rig, vec![taken, held]);
    rig.db.ran.lock().unwrap().clear();
    rig
}

fn cort_says(rig: &PatrolRig, answer: &Value, exit: i32) {
    std::fs::write(rig.path_of("cort-reply"), answer.to_string()).unwrap();
    std::fs::write(rig.path_of("cort-exit"), exit.to_string()).unwrap();
}

fn peek(rig: &PatrolRig, args: &[&str]) -> (i32, String, String) {
    let o = rig
        .command(&rig.db.stub.url, &[&["fleet", "peek"], args].concat())
        .env("CORT_BIN", rig.path_of("bin/fake-cort-notes"))
        .output()
        .unwrap();
    (code(&o), text(&o.stdout), text(&o.stderr))
}

fn peek_json(rig: &PatrolRig, args: &[&str]) -> Vec<Value> {
    let (rc, out, err) = peek(rig, &[args, &["--json"]].concat());
    assert_eq!(rc, 0, "{err}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn peek_tells_state_note_and_dispatches_and_only_reads() {
    let rig = peek_rig();
    let (rc, out, err) = peek(&rig, &["--as", "gpu/doer"]);
    assert_eq!((rc, err.as_str()), (0, ""), "{out}");
    for said in [
        "gpu/doer（小隊 bsr）\n",
        "狀態：在跑，busy，最後活動 ",
        "自己寫的：在做 peek\\u{1b}[2J；下一步 run the tests；在等 the owner（",
        "手上的派工：2 件\n",
        "work #12 進行中 ",
        "work #13 等核准 the deploy（已等 ",
    ] {
        assert!(out.contains(said), "no {said:?} in {out}");
    }
    assert!(!out.contains('\u{1b}'), "{out:?}");
    let told = &peek_json(&rig, &["--as", "gpu/doer"])[0];
    assert_eq!(told["state"]["actual"]["session_id"], DOER);
    assert_eq!(told["note"]["session_id"], DOER);
    for part in ["state", "note", "dispatches"] {
        assert_eq!(told[part]["read"], "ok", "{told}");
        assert!(told[part]["at"].is_string(), "{told}");
    }
    assert_eq!(told["dispatches"]["items"].as_array().unwrap().len(), 2);

    // the squad: all its sessions and no other, each source asked once
    std::fs::remove_file(rig.path_of("calls")).unwrap();
    std::fs::remove_file(rig.path_of("cort-calls")).unwrap();
    let squad = peek_json(&rig, &["--squad", "bsr"]);
    assert_eq!(squad.len(), 4, "{squad:?}");
    let read = |session: &str, part: &str| {
        let host = if session == "far" { "far" } else { "gpu" };
        row_of(&squad, host, session)[part]["read"].clone()
    };
    assert_eq!(read("quiet", "note"), "none");
    assert_eq!(read("quiet", "dispatches"), "none");
    assert_eq!(
        read("old", "state"),
        "ok",
        "a snapshot without the id reads"
    );
    assert_eq!(read("old", "note"), "unreadable");
    let calls = std::fs::read_to_string(rig.path_of("calls")).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
    let asked = calls
        .trim()
        .strip_prefix("board dispatch list --all-boards --to ")
        .and_then(|rest| rest.strip_suffix(" --json"))
        .unwrap_or_else(|| panic!("{calls}"));
    let mut asked: Vec<&str> = asked.split(',').collect();
    asked.sort_unstable();
    assert_eq!(asked, ["Do", "doer", "far", "old", "quiet"]);
    assert_eq!(
        std::fs::read_to_string(rig.path_of("cort-calls")).unwrap(),
        format!("handoff note --session {DOER} --session {QUIET} --session {FAR} -f json\n")
    );

    // nothing but SELECTs, and no pane or machine was gone to
    let ran = rig.db.ran.lock().unwrap().clone();
    assert!(!ran.is_empty());
    assert!(ran.iter().all(|sql| sql.starts_with("SELECT ")), "{ran:?}");
    assert!(!rig.path_of("tmux-calls").exists());
    assert!(rig.ssh_calls().is_empty());
}

#[test]
fn peek_says_a_stale_snapshot_is_stale() {
    let rig = peek_rig();
    let (rc, out, _) = peek(&rig, &["--as", "far/far"]);
    assert_eq!(rc, 0);
    assert!(out.contains("狀態：快照過舊（3 時"), "{out}");
    assert!(out.contains("現在怎樣不知道；那時在跑"), "{out}");
    assert!(out.contains("舊快照裡的那個對話"), "{out}");
    let told = &peek_json(&rig, &["--as", "far/far"])[0];
    assert_eq!(told["state"]["read"], "stale");
    assert_eq!(told["state"]["actual"], Value::Null);
    assert_eq!(told["state"]["last_seen"]["running"], true);
    assert_eq!(told["note"]["read"], "stale");
}

#[test]
fn peek_tells_no_answer_from_nothing_and_a_broken_source_hides_no_other() {
    let rig = peek_rig();
    let reads = |rig: &PatrolRig| {
        let told = peek_json(rig, &["--as", "gpu/doer"]).remove(0);
        let read = |part: &str| told[part]["read"].as_str().unwrap().to_owned();
        (
            read("state"),
            read("note"),
            told["note"]["reason"].as_str().unwrap_or("").to_owned(),
            read("dispatches"),
        )
    };
    let note = |read: &str, why: &str| {
        (
            "ok".to_owned(),
            read.to_owned(),
            why.to_owned(),
            "ok".to_owned(),
        )
    };
    cort_says(
        &rig,
        &json!({"notes": [{"session": DOER, "found": false}]}),
        0,
    );
    assert_eq!(
        reads(&rig),
        note("none", "沒寫過、已清掉，或那個對話已正常結束")
    );
    cort_says(&rig, &json!({"error": "unknown_command"}), 1);
    assert_eq!(
        reads(&rig),
        note("unreadable", "這台的 cort 還沒有這個指令")
    );
    cort_says(&rig, &json!({"error": "database"}), 1);
    assert_eq!(reads(&rig), note("unreadable", "cort 失敗（結束碼 1）"));
    // an answer that leaves the conversation out says nothing of it
    cort_says(&rig, &json!({"notes": []}), 0);
    assert_eq!(reads(&rig), note("unreadable", "cort 沒有回答這個對話"));

    // a list that was cut is not the whole of it, even with nothing on it
    std::fs::write(
        rig.path_of("reply"),
        json!({"truncated": true, "dispatches": []}).to_string(),
    )
    .unwrap();
    let (rc, out, _) = peek(&rig, &["--as", "gpu/doer"]);
    assert_eq!(rc, 0);
    assert!(out.contains("0 件，看板只給了一部分"), "{out}");
    std::fs::write(rig.path_of("exit"), "3").unwrap();
    let (rc, out, _) = peek(&rig, &["--as", "gpu/doer"]);
    assert_eq!(rc, 0);
    assert!(out.contains("手上的派工：讀不到（"), "{out}");
    assert!(out.contains("狀態：在跑，busy"), "{out}");
}

#[test]
fn peek_of_no_session_or_no_database_exits_1() {
    let rig = peek_rig();
    for args in [["--as", "gpu/nobody"], ["--squad", "none"]] {
        let (rc, out, err) = peek(&rig, &args);
        assert_eq!((rc, out.as_str()), (1, ""), "{err}");
        assert!(err.contains("沒有"), "{err}");
    }
    // the snapshots alone gone: the rest is told, and the exit code says it
    exec(&rig.db, "DROP TABLE claudecat_fleet");
    let (rc, out, err) = peek(&rig, &["--as", "gpu/doer"]);
    assert_eq!(rc, 1, "{err}");
    assert!(out.contains("狀態：讀不到（"), "{out}");
    assert!(out.contains("手上的派工：2 件"), "{out}");
    let down = stub(vec![], 500);
    let o = run(&down, &["fleet", "peek", "--as", "gpu/doer"]);
    assert_eq!((code(&o), text(&o.stdout).as_str()), (1, ""));
}
