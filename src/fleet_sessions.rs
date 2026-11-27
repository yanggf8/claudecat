//! Desired fleet state in Turso, over the same HTTP pipeline as the snapshots: which tmux
//! sessions each host should keep running (`claudecat_fleet_sessions`) and how a host is reached
//! (`claudecat_fleet_hosts`). This module stores that state and builds the command lines for it;
//! nothing here starts or stops a session.
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use crate::fleet_view::align;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const CREATE_SESSIONS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_sessions (host TEXT NOT NULL, session TEXT NOT NULL, dir TEXT NOT NULL, name TEXT NOT NULL, start TEXT NOT NULL, extra TEXT NOT NULL DEFAULT '', enabled INTEGER NOT NULL DEFAULT 1, updated_at TEXT NOT NULL, PRIMARY KEY(host, session))";
pub const UPSERT_SESSION_SQL: &str = "INSERT INTO claudecat_fleet_sessions (host, session, dir, name, start, extra, enabled, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(host, session) DO UPDATE SET dir = excluded.dir, name = excluded.name, start = excluded.start, extra = excluded.extra, enabled = excluded.enabled, updated_at = excluded.updated_at";
pub const SELECT_SESSIONS_SQL: &str = "SELECT host, session, dir, name, start, extra, enabled, updated_at FROM claudecat_fleet_sessions ORDER BY host, session";
pub const SELECT_SESSIONS_OF_HOST_SQL: &str = "SELECT host, session, dir, name, start, extra, enabled, updated_at FROM claudecat_fleet_sessions WHERE host = ? ORDER BY host, session";
pub const DELETE_SESSION_SQL: &str =
    "DELETE FROM claudecat_fleet_sessions WHERE host = ? AND session = ?";
pub const CREATE_HOSTS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_hosts (host TEXT PRIMARY KEY, ssh TEXT NOT NULL, updated_at TEXT NOT NULL)";
pub const UPSERT_HOST_SQL: &str = "INSERT INTO claudecat_fleet_hosts (host, ssh, updated_at) VALUES (?, ?, ?) ON CONFLICT(host) DO UPDATE SET ssh = excluded.ssh, updated_at = excluded.updated_at";
pub const SELECT_HOSTS_SQL: &str =
    "SELECT host, ssh, updated_at FROM claudecat_fleet_hosts ORDER BY host";
pub const DELETE_HOST_SQL: &str = "DELETE FROM claudecat_fleet_hosts WHERE host = ?";

/// How to start a session that is not running. The default is `continue`: `resume` with an
/// unknown name opens an interactive picker, which hangs a start nobody attends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Start {
    /// Continue the project's most recent conversation
    Continue,
    /// Start a new conversation
    New,
    /// Resume the conversation called `name`
    Resume,
}

impl Start {
    pub fn as_str(self) -> &'static str {
        match self {
            Start::Continue => "continue",
            Start::New => "new",
            Start::Resume => "resume",
        }
    }
}

/// One row of `claudecat_fleet_sessions`: a session a host should keep running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionRow {
    pub host: String,
    /// The tmux target: a session name, optionally with a window (`bsrgpu:claude`).
    pub session: String,
    /// As given; may start with `~`.
    pub dir: String,
    pub name: String,
    pub start: Start,
    /// Appended verbatim to the claude command line.
    pub extra: String,
    pub enabled: bool,
    pub updated_at: String,
}

/// One row of `claudecat_fleet_hosts`: `local`, or an ssh destination such as `u@h:2222`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HostRow {
    pub host: String,
    pub ssh: String,
    pub updated_at: String,
}

pub fn upsert_session_request(row: &SessionRow) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_SESSION_SQL,
        "args": [
            text_arg(&row.host),
            text_arg(&row.session),
            text_arg(&row.dir),
            text_arg(&row.name),
            text_arg(row.start.as_str()),
            text_arg(&row.extra),
            int_arg(i64::from(u8::from(row.enabled))),
            text_arg(&row.updated_at),
        ],
    }})
}

pub fn upsert_host_request(row: &HostRow) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": UPSERT_HOST_SQL,
        "args": [text_arg(&row.host), text_arg(&row.ssh), text_arg(&row.updated_at)],
    }})
}

/// A text cell; `None` when it is missing or of another type.
fn text(row: &Value, i: usize) -> Option<String> {
    row[i]["value"].as_str().map(str::to_owned)
}

/// An integer cell. Turso sends integers as decimal strings.
fn integer(row: &Value, i: usize) -> Option<i64> {
    let v = &row[i]["value"];
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// The rows in one statement's result; a reply without rows reads as none.
fn rows_of(result: &Value) -> &[Value] {
    match result["response"]["result"]["rows"].as_array() {
        Some(rows) => rows,
        None => &[],
    }
}

/// A row this version cannot read (missing or odd cell, unknown start) is `None`, not an error.
fn parse_session_row(row: &Value) -> Option<SessionRow> {
    let start = match text(row, 4)?.as_str() {
        "continue" => Start::Continue,
        "new" => Start::New,
        "resume" => Start::Resume,
        _ => return None,
    };
    Some(SessionRow {
        host: text(row, 0)?,
        session: text(row, 1)?,
        dir: text(row, 2)?,
        name: text(row, 3)?,
        start,
        extra: text(row, 5)?,
        enabled: integer(row, 6)? != 0,
        updated_at: text(row, 7)?,
    })
}

fn parse_host_row(row: &Value) -> Option<HostRow> {
    Some(HostRow {
        host: text(row, 0)?,
        ssh: text(row, 1)?,
        updated_at: text(row, 2)?,
    })
}

/// Rows a statement changed. A reply without the count cannot say whether a row existed.
fn affected_rows(result: &Value) -> Result<u64, String> {
    let v = &result["response"]["result"]["affected_row_count"];
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| "Turso reply is missing affected_row_count".to_owned())
}

impl<H: Http> Store<'_, H> {
    /// Every desired session, or only host `host`'s, ordered by host then session.
    pub fn list_sessions(&self, host: Option<&str>) -> Result<Vec<SessionRow>, String> {
        let select = match host {
            Some(h) => json!({"type": "execute", "stmt": {
                "sql": SELECT_SESSIONS_OF_HOST_SQL, "args": [text_arg(h)],
            }}),
            None => execute(SELECT_SESSIONS_SQL),
        };
        let results = self.pipeline(vec![execute(CREATE_SESSIONS_SQL), select])?;
        Ok(rows_of(&results[1])
            .iter()
            .filter_map(parse_session_row)
            .collect())
    }

    /// Create or replace one desired session; the row's `updated_at` is stored as given.
    pub fn upsert_session(&self, row: &SessionRow) -> Result<(), String> {
        self.pipeline(vec![
            execute(CREATE_SESSIONS_SQL),
            upsert_session_request(row),
        ])
        .map(|_| ())
    }

    /// Delete one desired session; `Ok(false)` when there was no such row.
    pub fn remove_session(&self, host: &str, session: &str) -> Result<bool, String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_SESSION_SQL, "args": [text_arg(host), text_arg(session)],
        }});
        let results = self.pipeline(vec![execute(CREATE_SESSIONS_SQL), delete])?;
        Ok(affected_rows(&results[1])? > 0)
    }

    /// Every known host and how to reach it, ordered by host.
    pub fn list_hosts(&self) -> Result<Vec<HostRow>, String> {
        let results = self.pipeline(vec![execute(CREATE_HOSTS_SQL), execute(SELECT_HOSTS_SQL)])?;
        Ok(rows_of(&results[1])
            .iter()
            .filter_map(parse_host_row)
            .collect())
    }

    /// Create or replace how `row.host` is reached; the row's `updated_at` is stored as given.
    pub fn upsert_host(&self, row: &HostRow) -> Result<(), String> {
        self.pipeline(vec![execute(CREATE_HOSTS_SQL), upsert_host_request(row)])
            .map(|_| ())
    }

    /// Delete one host; `Ok(false)` when there was no such row.
    pub fn remove_host(&self, host: &str) -> Result<bool, String> {
        let delete = json!({"type": "execute", "stmt": {
            "sql": DELETE_HOST_SQL, "args": [text_arg(host)],
        }});
        let results = self.pipeline(vec![execute(CREATE_HOSTS_SQL), delete])?;
        Ok(affected_rows(&results[1])? > 0)
    }
}

/// A key (`host`, `session`): non-empty, no whitespace.
pub fn check_key(what: &str, value: &str) -> Result<(), String> {
    if value.split_whitespace().count() == 1 {
        Ok(())
    } else {
        Err(format!(
            "{what} must be non-empty and contain no whitespace"
        ))
    }
}

/// A value that must be given: not empty, not only blanks.
pub fn check_non_empty(what: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("{what} must not be empty"))
    } else {
        Ok(())
    }
}

/// How the patrol reaches a host: `local`, or `user@host[:port]`, never with whitespace.
pub fn check_ssh(ssh: &str) -> Result<(), String> {
    if ssh.split_whitespace().count() == 1 && (ssh == "local" || ssh.contains('@')) {
        Ok(())
    } else {
        Err(format!(
            "ssh must be `local` or `user@host[:port]` without whitespace, got `{ssh}`"
        ))
    }
}

/// `s` as one POSIX shell word: single-quoted, a `'` inside as `'\''`.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The claude command line to type in the pane for `row`.
pub fn claude_command(row: &SessionRow) -> String {
    let mut cmd = match row.start {
        Start::Continue => format!("claude --continue -n {}", quote(&row.name)),
        Start::New => format!("claude -n {}", quote(&row.name)),
        Start::Resume => format!("claude --resume {}", quote(&row.name)),
    };
    if !row.extra.is_empty() {
        cmd.push(' ');
        cmd.push_str(&row.extra);
    }
    cmd
}

/// `cd <dir> && ` for the pane. A dir that is `~` or starts with `~/` is under `home`; anything
/// else (including `~otheruser`, which only that user's shell could expand) is taken literally.
pub fn cd_command(dir: &str, home: &str) -> String {
    let path = match dir.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None if dir == "~" => home.to_owned(),
        None => dir.to_owned(),
    };
    format!("cd {} && ", quote(&path))
}

/// The sessions table: HOST SESSION START NAME DIR EXTRA ENABLED.
pub fn render_sessions_table(rows: &[SessionRow]) -> String {
    let mut cells: Vec<Vec<String>> = vec![[
        "HOST", "SESSION", "START", "NAME", "DIR", "EXTRA", "ENABLED",
    ]
    .map(str::to_owned)
    .to_vec()];
    for r in rows {
        cells.push(vec![
            r.host.clone(),
            r.session.clone(),
            r.start.as_str().to_owned(),
            r.name.clone(),
            r.dir.clone(),
            if r.extra.is_empty() {
                "-".to_owned()
            } else {
                r.extra.clone()
            },
            u8::from(r.enabled).to_string(),
        ]);
    }
    align(&cells)
}

/// The hosts table: HOST SSH.
pub fn render_hosts_table(rows: &[HostRow]) -> String {
    let mut cells: Vec<Vec<String>> = vec![["HOST", "SSH"].map(str::to_owned).to_vec()];
    for r in rows {
        cells.push(vec![r.host.clone(), r.ssh.clone()]);
    }
    align(&cells)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_store::Config;
    use std::cell::RefCell;
    use std::time::Duration;

    /// Records every call as (url, token, body) and answers each with `reply(body)`.
    struct Mock {
        calls: RefCell<Vec<(String, String, Value)>>,
        reply: Box<dyn Fn(&Value) -> Value>,
    }

    impl Http for Mock {
        fn post(&self, url: &str, token: &str, body: &str, _t: Duration) -> Result<String, String> {
            let body: Value = serde_json::from_str(body).unwrap();
            let reply = (self.reply)(&body).to_string();
            self.calls
                .borrow_mut()
                .push((url.into(), token.into(), body));
            Ok(reply)
        }
    }

    /// One ok result per request: `result(sql)` for each execute, then close.
    fn answering(result: impl Fn(&str) -> Value + 'static) -> impl Fn(&Value) -> Value + 'static {
        move |body| {
            let results: Vec<Value> = body["requests"]
                .as_array()
                .map(|reqs| {
                    reqs.iter()
                        .map(|r| match r["type"].as_str() {
                            Some("execute") => json!({"type":"ok","response":{"type":"execute",
                                "result": result(r["stmt"]["sql"].as_str().unwrap_or_default())}}),
                            _ => json!({"type":"ok","response":{"type":"close"}}),
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({"results": results})
        }
    }

    fn mock(result: impl Fn(&str) -> Value + 'static) -> Mock {
        Mock {
            calls: RefCell::new(Vec::new()),
            reply: Box::new(answering(result)),
        }
    }

    fn store(m: &Mock) -> Store<'_, Mock> {
        Store {
            config: Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: m,
            timeout: Duration::from_secs(2),
        }
    }

    fn requests(call: &(String, String, Value)) -> &Vec<Value> {
        call.2["requests"].as_array().unwrap()
    }

    /// The result of a SELECT returning `rows`.
    fn selected(rows: Vec<Value>) -> Value {
        json!({"cols": [], "rows": rows})
    }

    /// A session row as Turso returns it; cell `i` is replaced by `odd` when given.
    fn session_cells(host: &str, session: &str, odd: Option<(usize, Value)>) -> Vec<Value> {
        let mut cells = vec![
            json!({"type":"text","value":host}),
            json!({"type":"text","value":session}),
            json!({"type":"text","value":"~/c/agent-portal-tpm"}),
            json!({"type":"text","value":"Bsr nuc"}),
            json!({"type":"text","value":"continue"}),
            json!({"type":"text","value":"--remote-control finance-engineering"}),
            json!({"type":"integer","value":"1"}),
            json!({"type":"text","value":"2026-11-20T00:00:00Z"}),
        ];
        if let Some((i, v)) = odd {
            cells[i] = v;
        }
        cells
    }

    fn row(host: &str, session: &str) -> SessionRow {
        SessionRow {
            host: host.into(),
            session: session.into(),
            dir: "~/c/agent-portal-tpm".into(),
            name: "Bsr nuc".into(),
            start: Start::Continue,
            extra: String::new(),
            enabled: true,
            updated_at: "2026-11-20T00:00:00Z".into(),
        }
    }

    #[test]
    fn list_sessions_posts_create_then_select_and_parses_rows() {
        let m = mock(|sql| {
            if sql.starts_with("SELECT") {
                selected(vec![
                    Value::Array(session_cells("nuc", "bsrnuc", None)),
                    Value::Array(session_cells("mgpu", "bsrgpu:claude", None)),
                ])
            } else {
                json!({"cols": [], "rows": [], "affected_row_count": 0})
            }
        });
        let rows = store(&m).list_sessions(None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].host, "mgpu");
        assert_eq!(rows[1].session, "bsrgpu:claude");
        assert_eq!(rows[1].dir, "~/c/agent-portal-tpm");
        assert_eq!(rows[1].name, "Bsr nuc");
        assert_eq!(rows[1].start, Start::Continue);
        assert_eq!(rows[1].extra, "--remote-control finance-engineering");
        assert!(rows[1].enabled);
        assert_eq!(rows[1].updated_at, "2026-11-20T00:00:00Z");
        let calls = m.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "https://db.example.io/v2/pipeline");
        assert_eq!(calls[0].1, "SECRET-TOKEN");
        let reqs = requests(&calls[0]);
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0], execute(CREATE_SESSIONS_SQL));
        assert_eq!(reqs[1]["stmt"]["sql"], SELECT_SESSIONS_SQL);
        assert!(reqs[1]["stmt"].get("args").is_none());
        assert_eq!(reqs[2], json!({"type":"close"}));
    }

    #[test]
    fn list_sessions_of_one_host_binds_the_host() {
        let m = mock(|_| selected(vec![]));
        assert!(store(&m).list_sessions(Some("nuc")).unwrap().is_empty());
        let calls = m.calls.borrow();
        let reqs = requests(&calls[0]);
        assert_eq!(reqs[0]["stmt"]["sql"], CREATE_SESSIONS_SQL);
        assert_eq!(reqs[1]["stmt"]["sql"], SELECT_SESSIONS_OF_HOST_SQL);
        assert!(SELECT_SESSIONS_OF_HOST_SQL.contains("WHERE host = ?"));
        assert_eq!(
            reqs[1]["stmt"]["args"],
            json!([{"type":"text","value":"nuc"}])
        );
    }

    #[test]
    fn list_sessions_skips_a_malformed_row() {
        fn odd(i: usize, v: Value) -> Option<(usize, Value)> {
            Some((i, v))
        }
        let m = mock(|_| {
            selected(vec![
                // a missing cell
                Value::Array(session_cells("a", "short", None)[..4].to_vec()),
                Value::Array(session_cells("b", "null", odd(2, json!({"type":"null"})))),
                // a cell whose value is not text
                Value::Array(session_cells(
                    "c",
                    "number",
                    odd(3, json!({"type":"integer","value":7})),
                )),
                // a start this version does not know
                Value::Array(session_cells(
                    "d",
                    "start",
                    odd(4, json!({"type":"text","value":"attach"})),
                )),
                Value::Array(session_cells(
                    "e",
                    "enabled",
                    odd(6, json!({"type":"text","value":"x"})),
                )),
                Value::Array(session_cells("f", "noenabled", odd(6, json!(null)))),
                Value::Array(session_cells(
                    "g",
                    "off",
                    odd(6, json!({"type":"integer","value":"0"})),
                )),
                // not a row of cells at all
                json!("nonsense"),
                Value::Array(session_cells("nuc", "ok", None)),
            ])
        });
        let rows = store(&m).list_sessions(None).unwrap();
        let keys: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.host.as_str(), r.session.as_str()))
            .collect();
        assert_eq!(keys, [("g", "off"), ("nuc", "ok")]);
        assert!(!rows[0].enabled);
        assert!(rows[1].enabled);
    }

    #[test]
    fn upsert_session_binds_eight_args_with_enabled_as_an_integer() {
        let m = mock(|_| json!({"cols": [], "rows": [], "affected_row_count": 1}));
        let mut r = row("nuc", "bsrgpu:claude");
        r.start = Start::New;
        r.extra = "--remote-control finance-engineering".into();
        store(&m).upsert_session(&r).unwrap();
        let on = requests(&m.calls.borrow()[0])[1].clone();
        r.enabled = false;
        store(&m).upsert_session(&r).unwrap();
        let off = requests(&m.calls.borrow()[1])[1].clone();
        for req in [&on, &off] {
            assert_eq!(req["type"], "execute");
            assert_eq!(req["stmt"]["sql"], UPSERT_SESSION_SQL);
        }
        assert!(UPSERT_SESSION_SQL.contains("ON CONFLICT(host, session) DO UPDATE"));
        assert_eq!(
            on["stmt"]["args"],
            json!([
                {"type":"text","value":"nuc"},
                {"type":"text","value":"bsrgpu:claude"},
                {"type":"text","value":"~/c/agent-portal-tpm"},
                {"type":"text","value":"Bsr nuc"},
                {"type":"text","value":"new"},
                {"type":"text","value":"--remote-control finance-engineering"},
                {"type":"integer","value":"1"},
                {"type":"text","value":"2026-11-20T00:00:00Z"},
            ])
        );
        assert_eq!(
            off["stmt"]["args"][6],
            json!({"type":"integer","value":"0"})
        );
        assert_eq!(on["stmt"]["args"][6], json!({"type":"integer","value":"1"}));
        // every write creates the table first and closes the pipeline last
        let calls = m.calls.borrow();
        let first = requests(&calls[0]);
        assert_eq!(first[0], execute(CREATE_SESSIONS_SQL));
        assert_eq!(first.len(), 3);
        assert_eq!(first[2], json!({"type":"close"}));
    }

    #[test]
    fn remove_session_reads_affected_row_count() {
        let (host, session) = ("nuc", "bsrgpu:claude");
        let existing = mock(|_| json!({"cols": [], "rows": [], "affected_row_count": 1}));
        assert!(store(&existing).remove_session(host, session).unwrap());
        let calls = existing.calls.borrow();
        let reqs = requests(&calls[0]);
        assert_eq!(reqs[0], execute(CREATE_SESSIONS_SQL));
        assert_eq!(reqs[1]["stmt"]["sql"], DELETE_SESSION_SQL);
        assert_eq!(
            reqs[1]["stmt"]["args"],
            json!([{"type":"text","value":"nuc"}, {"type":"text","value":"bsrgpu:claude"}])
        );
        assert_eq!(reqs.len(), 3);

        let missing = mock(|_| json!({"cols": [], "rows": [], "affected_row_count": 0}));
        assert!(!store(&missing).remove_session(host, session).unwrap());

        // a count sent as a string still reads; no count at all cannot say
        let textual = mock(|_| json!({"cols": [], "rows": [], "affected_row_count": "1"}));
        assert!(store(&textual).remove_session(host, session).unwrap());
        let silent = mock(|_| json!({"cols": [], "rows": []}));
        let err = store(&silent).remove_session(host, session).unwrap_err();
        assert!(err.contains("affected_row_count"), "{err}");
        assert!(!err.contains("SECRET-TOKEN"), "{err}");
    }

    #[test]
    fn host_methods_post_create_then_their_statement() {
        let m = mock(|sql| {
            if sql.starts_with("SELECT") {
                selected(vec![Value::Array(vec![
                    json!({"type":"text","value":"nuc"}),
                    json!({"type":"text","value":"local"}),
                    json!({"type":"text","value":"2026-11-20T00:00:00Z"}),
                ])])
            } else {
                json!({"cols": [], "rows": [], "affected_row_count": 1})
            }
        });
        let s = store(&m);
        let h = HostRow {
            host: "gpu".into(),
            ssh: "yanggf@100.69.52.22:2222".into(),
            updated_at: "2026-11-28T00:00:00Z".into(),
        };
        s.upsert_host(&h).unwrap();
        let listed = s.list_hosts().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].host, "nuc");
        assert_eq!(listed[0].ssh, "local");
        assert!(s.remove_host("nuc").unwrap());
        let calls = m.calls.borrow();
        assert_eq!(calls.len(), 3);
        let upsert = requests(&calls[0]);
        assert_eq!(upsert[0]["stmt"]["sql"], CREATE_HOSTS_SQL);
        assert_eq!(upsert[1], upsert_host_request(&h));
        assert_eq!(upsert[1]["stmt"]["sql"], UPSERT_HOST_SQL);
        assert_eq!(
            upsert[1]["stmt"]["args"],
            json!([
                {"type":"text","value":"gpu"},
                {"type":"text","value":"yanggf@100.69.52.22:2222"},
                {"type":"text","value":"2026-11-28T00:00:00Z"},
            ])
        );
        let select = requests(&calls[1]);
        assert_eq!(select[0]["stmt"]["sql"], CREATE_HOSTS_SQL);
        assert_eq!(select[1]["stmt"]["sql"], SELECT_HOSTS_SQL);
        let delete = requests(&calls[2]);
        assert_eq!(delete[0]["stmt"]["sql"], CREATE_HOSTS_SQL);
        assert_eq!(delete[1]["stmt"]["sql"], DELETE_HOST_SQL);
        assert_eq!(
            delete[1]["stmt"]["args"],
            json!([{"type":"text","value":"nuc"}])
        );
        assert_eq!(delete[2], json!({"type":"close"}));
    }

    #[test]
    fn a_statement_error_is_reported_without_the_token() {
        let m = Mock {
            calls: RefCell::new(Vec::new()),
            reply: Box::new(
                |_| json!({"results": [{"type":"error","error":{"message":"no such table"}}]}),
            ),
        };
        let err = store(&m).list_sessions(None).unwrap_err();
        assert!(err.contains("no such table"), "{err}");
        assert!(!err.contains("SECRET-TOKEN"), "{err}");
    }

    #[test]
    fn claude_command_covers_every_start() {
        let mut r = row("nuc", "s");
        r.name = "Bsr nuc".into();
        r.start = Start::Continue;
        assert_eq!(claude_command(&r), "claude --continue -n 'Bsr nuc'");
        r.start = Start::New;
        assert_eq!(claude_command(&r), "claude -n 'Bsr nuc'");
        r.start = Start::Resume;
        assert_eq!(claude_command(&r), "claude --resume 'Bsr nuc'");
    }

    #[test]
    fn claude_command_appends_extra_verbatim_and_quotes_the_name() {
        let mut r = row("nuc", "s");
        r.extra = "--remote-control finance-engineering".into();
        assert_eq!(
            claude_command(&r),
            "claude --continue -n 'Bsr nuc' --remote-control finance-engineering"
        );
        r.name = "it's".into();
        assert_eq!(
            claude_command(&r),
            "claude --continue -n 'it'\\''s' --remote-control finance-engineering"
        );
        // `$`, backticks and spaces in a name are data, not shell syntax
        r.name = "$(rm -rf ~) `x` a b".into();
        assert_eq!(
            claude_command(&r),
            "claude --continue -n '$(rm -rf ~) `x` a b' --remote-control finance-engineering"
        );
        // every word of the command round-trips through a POSIX shell
        for start in [Start::Continue, Start::New, Start::Resume] {
            r.start = start;
            let script = format!("printf '%s\\n' {}", claude_command(&r));
            let out = std::process::Command::new("sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            let words: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_owned)
                .collect();
            let mut expected = vec!["claude".to_owned()];
            match start {
                Start::Continue => expected.extend(["--continue", "-n"].map(str::to_owned)),
                Start::New => expected.push("-n".into()),
                Start::Resume => expected.push("--resume".into()),
            }
            expected.extend([
                r.name.clone(),
                "--remote-control".into(),
                "finance-engineering".into(),
            ]);
            assert_eq!(words, expected);
        }
    }

    #[test]
    fn cd_command_expands_a_leading_tilde_and_quotes_the_path() {
        let home = "/home/u";
        assert_eq!(cd_command("~", home), "cd '/home/u' && ");
        assert_eq!(
            cd_command("~/c/agent-portal-tpm", home),
            "cd '/home/u/c/agent-portal-tpm' && "
        );
        assert_eq!(cd_command("/srv/work", home), "cd '/srv/work' && ");
        assert_eq!(cd_command("~/my repo", home), "cd '/home/u/my repo' && ");
        assert_eq!(cd_command("/o'brien", home), "cd '/o'\\''brien' && ");
        // `~other` is not this user's home: left alone, so cd fails instead of going elsewhere
        assert_eq!(cd_command("~root/x", home), "cd '~root/x' && ");
        assert_eq!(cd_command("/not~", home), "cd '/not~' && ");
    }

    #[test]
    fn cd_and_claude_commands_join_into_the_pane_line() {
        let mut r = row("bsrnuc", "bsrnuc");
        r.dir = "~/c/agent-portal-tpm".into();
        r.name = "Bsr nuc".into();
        assert_eq!(
            format!("{}{}", cd_command(&r.dir, "/home/u"), claude_command(&r)),
            "cd '/home/u/c/agent-portal-tpm' && claude --continue -n 'Bsr nuc'"
        );
    }

    #[test]
    fn keys_and_ssh_destinations_are_validated() {
        assert_eq!(check_key("SESSION", "work"), Ok(()));
        assert_eq!(check_key("SESSION", "bsrgpu:claude"), Ok(()));
        for bad in ["", " ", "a b", "a\nb", "a\tb"] {
            let err = check_key("SESSION", bad).unwrap_err();
            assert!(err.starts_with("SESSION must be non-empty"), "{err}");
        }
        assert_eq!(check_non_empty("--name", "Bsr nuc"), Ok(()));
        for bad in ["", "  "] {
            assert_eq!(
                check_non_empty("--name", bad),
                Err("--name must not be empty".to_owned())
            );
        }
        for good in [
            "local",
            "yanggf@100.93.98.4",
            "yanggf@100.69.52.22:2222",
            "u@h",
        ] {
            assert_eq!(check_ssh(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "100.93.98.4",
            "yanggf @100.93.98.4",
            "yanggf@100.93.98.4\n2222",
            "Local",
        ] {
            let err = check_ssh(bad).unwrap_err();
            assert!(
                err.starts_with("ssh must be `local` or `user@host[:port]`"),
                "{err}"
            );
        }
    }

    #[test]
    fn start_is_lowercase_in_json_and_on_the_command_line() {
        assert_eq!(
            serde_json::to_value(Start::Continue).unwrap(),
            json!("continue")
        );
        assert_eq!(
            serde_json::to_value(Start::Resume).unwrap(),
            json!("resume")
        );
        assert_eq!(
            serde_json::from_str::<Start>("\"new\"").unwrap(),
            Start::New
        );
        assert_eq!(
            <Start as ValueEnum>::from_str("resume", false).unwrap(),
            Start::Resume
        );
        assert_eq!(
            <Start as ValueEnum>::from_str("continue", false).unwrap(),
            Start::Continue
        );
        assert!(<Start as ValueEnum>::from_str("attach", false).is_err());
    }

    #[test]
    fn tables_render_a_header_then_one_line_per_row() {
        let mut a = row("nuc", "bsrnuc");
        a.extra = "--remote-control finance-engineering".into();
        let b = row("gpu", "bsrgpu:claude");
        let off = SessionRow {
            enabled: false,
            ..row("gpu", "zeta")
        };
        let text = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            render_sessions_table(&[a, b, off]),
            align(&[
                text(&["HOST", "SESSION", "START", "NAME", "DIR", "EXTRA", "ENABLED"]),
                text(&[
                    "nuc",
                    "bsrnuc",
                    "continue",
                    "Bsr nuc",
                    "~/c/agent-portal-tpm",
                    "--remote-control finance-engineering",
                    "1",
                ]),
                text(&[
                    "gpu",
                    "bsrgpu:claude",
                    "continue",
                    "Bsr nuc",
                    "~/c/agent-portal-tpm",
                    "-",
                    "1",
                ]),
                text(&[
                    "gpu",
                    "zeta",
                    "continue",
                    "Bsr nuc",
                    "~/c/agent-portal-tpm",
                    "-",
                    "0",
                ]),
            ])
        );
        assert_eq!(
            render_sessions_table(&[]),
            "HOST  SESSION  START  NAME  DIR  EXTRA  ENABLED\n"
        );
        let host = |host: &str, ssh: &str| HostRow {
            host: host.into(),
            ssh: ssh.into(),
            updated_at: String::new(),
        };
        assert_eq!(
            render_hosts_table(&[
                host("nuc", "local"),
                host("gpu", "yanggf@100.69.52.22:2222"),
            ]),
            "HOST  SSH\nnuc   local\ngpu   yanggf@100.69.52.22:2222\n"
        );
    }
}
