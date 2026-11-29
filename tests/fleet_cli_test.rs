//! `claudecat fleet ...` end to end against a local stub of Turso's HTTP pipeline endpoint.
use claudecat::fleet::assemble;
use claudecat::fleet_store::NO_CONFIG;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

struct Stub {
    url: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>, // (authorization header, body)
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

/// Serve the pipeline endpoint on 127.0.0.1, answering each request body with `reply` (as the
/// status line `status_code`); every (authorization header, body) is recorded.
fn serve(status_code: u16, reply: impl Fn(&Value) -> Value + Send + 'static) -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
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
            let _ = write!(
                stream,
                "HTTP/1.1 {status_code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    Stub { url, requests }
}

/// SELECTs get `rows`, anything else succeeds, unless `status_code` says to fail every call.
fn stub(rows: Vec<Vec<Value>>, status_code: u16) -> Stub {
    serve(status_code, move |body| {
        let is_select = body.to_string().contains("SELECT host");
        if is_select {
            json!({"results":[
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows}}},
                {"type":"ok","response":{"type":"close"}}]})
        } else {
            json!({"results":[
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[]}}},
                {"type":"ok","response":{"type":"close"}}]})
        }
    })
}

/// A stub with a memory: every statement of a pipeline runs on one in-memory SQLite, and the
/// reply is shaped as Turso shapes it. The SQL the binary sends is really executed, and nothing
/// is asserted by comparing a constant with itself.
struct Sqlited {
    stub: Stub,
    conn: Arc<Mutex<rusqlite::Connection>>,
}

fn sqlited() -> Sqlited {
    let conn = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
    let seen = Arc::clone(&conn);
    let stub = serve(200, move |body| {
        let db = seen.lock().unwrap();
        let results: Vec<Value> = body["requests"]
            .as_array()
            .map(|requests| {
                requests
                    .iter()
                    .map(|r| match r["type"].as_str() {
                        Some("execute") => json!({"type":"ok","response":{"type":"execute",
                            "result": sql_result(&db, r["stmt"]["sql"].as_str().unwrap_or_default(),
                                r["stmt"]["args"].as_array())}}),
                        _ => json!({"type":"ok","response":{"type":"close"}}),
                    })
                    .collect()
            })
            .unwrap_or_default();
        json!({"results": results})
    });
    Sqlited { stub, conn }
}

/// One statement on SQLite, answered as Turso answers: the rows of a SELECT, else how many rows
/// changed. Integers travel as decimal strings, as in a Turso reply.
fn sql_result(db: &rusqlite::Connection, sql: &str, args: Option<&Vec<Value>>) -> Value {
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
    let mut stmt = db.prepare(sql).unwrap();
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
        json!({"cols": [], "rows": out})
    } else {
        let n = stmt.execute(rusqlite::params_from_iter(values)).unwrap();
        json!({"cols": [], "rows": [], "affected_row_count": n})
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

fn run_home(home: &std::path::Path, stub: &Stub, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_claudecat"))
        .args(args)
        .env("CLAUDECAT_FLEET_URL", &stub.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", home.join("data"))
        .env("CLAUDECAT_GATE_DIR", home.join("gate"))
        .env("HOME", home)
        .output()
        .unwrap()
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
    let o = Command::new(env!("CARGO_BIN_EXE_claudecat"))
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
    let o = run(&s, &["fleet", "push"]);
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
    assert!(!text(&o.stdout).contains("TOPSECRET"));
    assert!(!text(&o.stderr).contains("TOPSECRET"));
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
    let cells: Vec<&str> = out.lines().nth(1).unwrap().split_whitespace().collect();
    assert_eq!(cells[..2], ["quiet", "IDLE"], "{out}");
    assert_eq!(cells[10..12], ["-", "-"], "{out}");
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
    assert!(out.lines().next().unwrap().starts_with("HOST"), "{out}");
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
    assert_eq!(
        lines[0],
        [
            "HOST", "STATE", "AGE", "CPUS", "MEM_GB", "LOAD", "HEADROOM", "FREE_GB", "BLOCKED",
            "WARM", "RUN", "COMP", "SESS",
        ],
        "{out}"
    );
    // The age is 10s or 11s, by when the clock last turned over: not what this is about.
    let row = |i: usize| {
        let mut cells = lines[i].clone();
        cells.remove(2);
        cells
    };
    // A build with capacity: headroom after the reservations (none here), who is warming up, the
    // two `gate run` holders and the one compiler, each to its own column.
    assert_eq!(
        row(1),
        [
            "gpu",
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
            "0"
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
            "0"
        ],
        "{out}"
    );
    // The same row when old: the last reported figures, marked as such.
    assert_eq!(
        row(3),
        [
            "old",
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
            "0",
        ],
        "{out}"
    );
    assert_eq!(
        row(4),
        ["mac", "UNKNOWN", "-", "-", "-", "-", "-", "-", "-", "-", "-", "0",],
        "{out}"
    );
    assert!(lines[5][0].starts_with('*'), "{out}");
}

/// Most load headroom first, then most memory. A row of any build counts, an IDLE one too with its
/// figures flagged old, and an unreadable one never.
#[test]
fn pick_json_orders_by_load_headroom_includes_idle_and_skips_unknown() {
    let s = stub(
        vec![
            db_row("small", 10, Ok(status(2000, 0.25, 0))),
            db_row("big", 10, Ok(status(9000, 0.25, 2))),
            db_row("full", 10, Ok(status(30000, 0.0, 3))),
            db_row("old", 600, Ok(status(40000, 0.0, 0))),
            db_row("mac", 600, Err("x".into())),
        ],
        200,
    );
    let v = json_of(&s, &["fleet", "pick", "--json"]);
    assert_eq!(hosts(&v), ["old", "full", "big", "small"]);
    assert_eq!(v[0]["idle"], true);
    assert_eq!(v[1]["idle"], false);
    // Per host: what is left of its load and memory, the totals they are a share of, and why it
    // would be blocked, which is never, or it would not be listed.
    assert_eq!(
        sorted_keys(&v[1]),
        [
            "blocked",
            "cpus",
            "host",
            "idle",
            "load_1m",
            "load_headroom",
            "max_load",
            "mem_headroom_mb",
            "mem_total_mb",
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
    ] {
        assert_eq!(full[key], value, "{key}");
    }
    assert!(!v.to_string().contains("slot"), "{v}");
    // The same in text, one line per host, best first.
    let o = run(&s, &["fleet", "pick"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        [
            "old load_headroom=6.00 mem_headroom_mb=40000 load=0.00/6.00",
            "full load_headroom=6.00 mem_headroom_mb=30000 load=0.00/6.00",
            "big load_headroom=5.75 mem_headroom_mb=9000 load=0.25/6.00",
            "small load_headroom=5.75 mem_headroom_mb=2000 load=0.25/6.00",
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
            r
        })
        .collect()
}

#[test]
fn sessions_list_is_empty_with_exit_0_in_text_and_json_and_host_narrows_it() {
    let db = sqlited();
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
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

    // `--host` reads that host's rows only; `.` is this machine, stored under its name
    let me = this_host();
    for (host, session) in [("nuc", "a"), ("gpu", "b"), (me.as_str(), "c")] {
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
    let keys = |args: &[&str]| {
        let mut keys: Vec<String> = listed(&db.stub, args)
            .iter()
            .map(|r| {
                format!(
                    "{} {}",
                    r["host"].as_str().unwrap(),
                    r["session"].as_str().unwrap()
                )
            })
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&["fleet", "sessions", "--json"]),
        ["gpu b", &format!("{me} c"), "nuc a"]
    );
    assert_eq!(
        keys(&["fleet", "sessions", "--json", "--host", "nuc"]),
        ["nuc a"]
    );
    assert_eq!(
        keys(&["fleet", "sessions", "--json", "--host", "."]),
        [format!("{me} c")]
    );
    assert_eq!(
        keys(&["fleet", "sessions", "--json", "--host", "nowhere"]),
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
        "saved: gpu bsrgpu window=claude start=new dir='~/b/finance-engineering' name='Bsr gpu' launcher=zcode args=[\"--remote-control\",\"finance-engineering\",\"--model\",\"opus\"] enabled=0"
    );
    // every field comes back as it went in: a NULL window, a JSON array of flags, a 0
    assert_eq!(
        Value::Array(listed(&db.stub, &["fleet", "sessions", "--json"])),
        json!([{
            "host": "gpu", "session": "bsrgpu", "window": "claude",
            "dir": "~/b/finance-engineering", "name": "Bsr gpu", "start": "new",
            "launcher": "zcode",
            "args": ["--remote-control", "finance-engineering", "--model", "opus"],
            "enabled": false, "state": "invalid",
            "reason": "launcher `zcode` is not in this machine's allowlist",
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
        "saved: nuc bsrnuc start=continue dir='~/c/agent-portal-tpm' name='Bsr nuc' launcher=claude args=[] enabled=1"
    );
    assert_eq!(
        listed(&db.stub, &["fleet", "sessions", "--json"])[1],
        json!({
            "host": "nuc", "session": "bsrnuc", "dir": "~/c/agent-portal-tpm",
            "name": "Bsr nuc", "start": "continue", "launcher": "claude", "args": [],
            "enabled": true, "state": "ok",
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
    exec(&db, "INSERT INTO claudecat_fleet_sessions_v2 VALUES ('gpu', 'a:b', NULL, '/x', 'n', 'continue', 'claude', '[]', 1, '2026-11-28T00:00:00Z')");
    let o = run(&db.stub, &["fleet", "sessions", "rm", "gpu", "a:b"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(
        text(&o.stdout).trim(),
        "removed: gpu a:b (no future automatic start; a running session is not stopped)"
    );
    assert_eq!(listed(&db.stub, &["fleet", "sessions", "--json"]).len(), 2);
}

#[test]
fn sessions_set_rejects_a_row_that_breaks_a_rule_before_touching_turso() {
    let db = sqlited();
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
        ["fleet sessions set: warning: no machine has pushed under host `nuc`; it must be that machine's own name"]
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
    assert_eq!(text(&o.stderr), "", "{}", text(&o.stdout));
    let o = run(
        &db.stub,
        &[
            "fleet", "sessions", "set", ".", "s2", "--dir", "/y", "--name", "n",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr), "");
}

#[test]
fn sessions_reports_every_row_and_says_why_one_is_invalid() {
    let db = sqlited();
    run(&db.stub, &["fleet", "sessions"]);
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
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout).lines().map(squeeze).collect();
    assert_eq!(
        lines,
        [
            "HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS EN STATE REASON",
            "gpu attach - - n ~/c/u claude [] 1 invalid cannot be read: start `attach` is unknown",
            "gpu evil - continue n ~/c/v claude [\"--dangerously-skip-permissions\",\"x\"] 1 invalid flag `--dangerously-skip-permissions` is not in this machine's allowlist",
            "gpu off - resume n ~/c/t claude [] 0 ok",
            "gpu path - continue n ~/c/z ./sh [] 0 invalid launcher must be a bare name of A-Z a-z 0-9 _ -",
            "nuc a:b - continue n ~/c/x claude [] 1 invalid session must be 1-64 of A-Z a-z 0-9 _ -",
            "nuc bsrnuc - continue Bsr nuc ~/c/agent-portal-tpm claude [\"--remote-control\",\"finance-engineering\"] 1 ok",
            "nuc dash - continue -x ~/c/y claude [] 1 invalid name must not start with - (it would be read as a flag)",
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
            ("a:b", "invalid", "session must be 1-64 of A-Z a-z 0-9 _ -"),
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
            "args": [], "enabled": true, "state": "invalid",
            "reason": "cannot be read: start `attach` is unknown",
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
    let o = run(&db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stderr).lines().collect::<Vec<_>>(), [hint]);
    assert_eq!(
        text(&o.stdout).lines().map(squeeze).collect::<Vec<_>>(),
        [
            "HOST SESSION WINDOW START NAME DIR LAUNCHER ARGS EN STATE REASON",
            "nuc new - continue New ~/y claude [] 1 ok",
        ]
    );
    // without the old table nothing is said of it
    let clean = sqlited();
    let o = run(&clean.stub, &["fleet", "sessions"]);
    assert!(
        !text(&o.stderr).contains("old table"),
        "{}",
        text(&o.stderr)
    );
    run(
        &clean.stub,
        &[
            "fleet", "sessions", "set", "nuc", "s", "--dir", "/x", "--name", "n",
        ],
    );
    let o = run(&clean.stub, &["fleet", "sessions"]);
    assert_eq!(text(&o.stderr), "");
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
            "HOST  {:<24}  STATE  REASON\naaa   {:<24}  ok\nzzz   {ssh}  ok\n",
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
            ("aaa", "u@h", 4, "ok"),
            ("zzz", "yanggf@100.69.52.22:2222", 4, "ok")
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
            .any(|l| squeeze(l) == "gpu v@gpu:2223 ok"),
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
        let o = Command::new(env!("CARGO_BIN_EXE_claudecat"))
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
    assert_eq!(lines[0], "HOST SSH STATE REASON");
    assert_eq!(
        lines[1],
        format!("evil -oProxyCommand=evil@x invalid {why}")
    );
    assert_eq!(lines[2], "good u@h ok");
    assert_eq!(lines[3], "none - invalid cannot be read: ssh is NULL");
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
    assert_eq!(v[0].as_object().unwrap().len(), 5);
    assert_eq!(v[1].as_object().unwrap().len(), 4);
    assert_eq!(v[2]["ssh"], Value::Null);
    assert_eq!(v[2].as_object().unwrap().len(), 4);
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
    let o = run_home(home.path(), &db.stub, &["fleet", "sessions"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let lines: Vec<String> = text(&o.stdout).lines().map(squeeze).collect();
    assert_eq!(lines.len(), 4);
    for (line, session, mine, other) in [
        (1, "first", "~/real", "link"),
        (2, "link", "~/link/", "first"),
    ] {
        assert!(
            lines[line].contains(&format!(" {session} - continue "))
                && lines[line].ends_with(&format!(
                " invalid dir `{mine}` is already session `{other}`'s directory on this host {one}"
            )),
            "{}",
            lines[line]
        );
    }
    assert!(
        lines[3].ends_with(" own - continue Own ~/own claude [] 1 ok"),
        "{}",
        lines[3]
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
        &["fleet", "sessions"][..],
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

/// Run `claudecat <args>` on the real /proc (no fixture marker), as an agent would.
fn run_live(s: &Stub, data: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_claudecat"))
        .args(args)
        .env("CLAUDECAT_FLEET_URL", &s.url)
        .env("CLAUDECAT_FLEET_TOKEN", "TOPSECRET-TOKEN")
        .env("CLAUDECAT_DATA_DIR", data)
        .env("CLAUDECAT_GATE_DIR", data.join("gate"))
        .env("CLAUDECAT_MIN_AVAILABLE_MB", "1")
        .env("CLAUDECAT_MAX_LOAD", "100000")
        .env("CLAUDECAT_MAX_MEM_PRESSURE", "100")
        .env_remove("CLAUDECAT_PROC_ROOT")
        .output()
        .unwrap()
}

#[test]
fn status_pushes_in_the_background_at_most_once_a_minute() {
    let s = stub(vec![], 200);
    let data = tempfile::tempdir().unwrap();
    let first = run_live(&s, data.path(), &["status"]);
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert_eq!(wait_for(&s, 1), 1, "first status must push");
    run_live(&s, data.path(), &["status"]);
    std::thread::sleep(std::time::Duration::from_millis(1500));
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
}

#[test]
fn an_unreachable_fleet_never_fails_or_delays_the_gate() {
    let dead = Stub {
        url: "http://127.0.0.1:9".into(),
        requests: Default::default(),
    };
    let data = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let o = run_live(
        &dead,
        data.path(),
        &["gate", "run", "--kind", "other", "--", "true"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(!text(&o.stderr).contains("fleet"), "{}", text(&o.stderr));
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
    Command::new(env!("CARGO_BIN_EXE_claudecat"))
        .args(["status"])
        .env("CLAUDECAT_FLEET_URL", &s.url)
        .env("CLAUDECAT_FLEET_TOKEN", "T")
        .env("CLAUDECAT_DATA_DIR", data.path())
        .env("CLAUDECAT_GATE_DIR", data.path().join("gate"))
        .env("CLAUDECAT_PROC_ROOT", &proc_dir)
        .output()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(s.requests.lock().unwrap().is_empty());
}
