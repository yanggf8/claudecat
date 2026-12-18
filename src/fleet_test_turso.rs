//! Turso as the fleet role tests have it: every statement of a pipeline runs on one in-memory
//! SQLite and the reply is shaped as Turso shapes it, so the SQL is really executed.

use crate::fleet_store::{Config, Http, Store};
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{params_from_iter, Connection};
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::Mutex;
use std::time::Duration;

pub(crate) struct Sqlite {
    conn: Mutex<Connection>,
    /// Turso is not reached at all: every call fails before any statement is run.
    down: Cell<bool>,
}

impl Sqlite {
    /// An empty database.
    pub(crate) fn new() -> Sqlite {
        Sqlite {
            conn: Mutex::new(Connection::open_in_memory().unwrap()),
            down: Cell::new(false),
        }
    }

    pub(crate) fn store(&self) -> Store<'_, Sqlite> {
        Store {
            config: Config {
                url: "turso://db.example.io".into(),
                token: "SECRET-TOKEN".into(),
            },
            http: self,
            timeout: Duration::from_secs(2),
        }
    }

    /// Run `sql` straight on the database, to set data up.
    pub(crate) fn exec(&self, sql: &str) {
        self.conn.lock().unwrap().execute_batch(sql).unwrap();
    }

    /// The rows `sql` reads straight from the database, integers as their digits; SQL NULL is
    /// `None`.
    pub(crate) fn query_strings(&self, sql: &str) -> Vec<Vec<Option<String>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        let mut out = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            out.push(
                (0..columns)
                    .map(|i| match row.get_ref(i).unwrap() {
                        ValueRef::Null => None,
                        ValueRef::Integer(n) => Some(n.to_string()),
                        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                        other => Some(format!("{other:?}")),
                    })
                    .collect(),
            );
        }
        out
    }

    /// From now on every call is an `Err` (`false`: it is reached again).
    pub(crate) fn set_down(&self, down: bool) {
        self.down.set(down);
    }
}

impl Http for Sqlite {
    fn post(
        &self,
        _url: &str,
        _token: &str,
        body: &str,
        _timeout: Duration,
    ) -> Result<String, String> {
        if self.down.get() {
            return Err("cannot reach Turso: connection refused".to_owned());
        }
        let body: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
        let conn = self.conn.lock().unwrap();
        let mut results = Vec::new();
        for r in body["requests"].as_array().unwrap() {
            if r["type"] != "execute" {
                results.push(json!({"type": "ok", "response": {"type": "close"}}));
                continue;
            }
            let sql = r["stmt"]["sql"].as_str().unwrap_or_default();
            let args = r["stmt"]["args"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|v| match v["type"].as_str() {
                            Some("null") => Sql::Null,
                            Some("integer") => Sql::Integer(
                                v["value"]
                                    .as_str()
                                    .and_then(|s| s.parse().ok())
                                    .unwrap_or(0),
                            ),
                            _ => Sql::Text(v["value"].as_str().unwrap_or_default().to_owned()),
                        })
                        .collect::<Vec<Sql>>()
                })
                .unwrap_or_default();
            let mut stmt = match conn.prepare(sql) {
                Ok(stmt) => stmt,
                Err(e) => {
                    results.push(json!({"type": "error", "error": {"message": e.to_string()}}));
                    continue;
                }
            };
            if sql.starts_with("SELECT") {
                let columns = stmt.column_count();
                let mut rows = stmt.query(params_from_iter(args)).unwrap();
                let mut out = Vec::new();
                while let Some(row) = rows.next().unwrap() {
                    let cells: Vec<Value> = (0..columns)
                        .map(|i| match row.get_ref(i).unwrap() {
                            ValueRef::Null => json!({"type": "null"}),
                            ValueRef::Integer(n) => {
                                json!({"type": "integer", "value": n.to_string()})
                            }
                            ValueRef::Text(t) => json!({
                                "type": "text",
                                "value": String::from_utf8_lossy(t)
                            }),
                            other => json!({"type": "float", "value": format!("{other:?}")}),
                        })
                        .collect();
                    out.push(Value::Array(cells));
                }
                results.push(json!({"type": "ok", "response": {"type": "execute",
                    "result": {"cols": [], "rows": out}}}));
            } else {
                match stmt.execute(params_from_iter(args)) {
                    Ok(n) => results.push(json!({"type": "ok", "response": {"type": "execute",
                        "result": {"cols": [], "rows": [], "affected_row_count": n}}})),
                    Err(e) => {
                        results.push(json!({"type": "error", "error": {"message": e.to_string()}}))
                    }
                }
            }
        }
        Ok(json!({"results": results}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_store::execute;

    #[test]
    fn down_fails_every_call() {
        let db = Sqlite::new();
        let store = db.store();
        assert!(store.pipeline(vec![execute("SELECT 1")]).is_ok());
        db.set_down(true);
        assert!(store.pipeline(vec![execute("SELECT 1")]).is_err());
        assert!(store.pipeline(vec![execute("SELECT 1")]).is_err());
    }
}
