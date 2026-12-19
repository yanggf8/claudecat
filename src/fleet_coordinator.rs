//! Fleet coordinator state in Turso: the runbook, per-source health and the
//! open items of a squad (`claudecat_fleet_coordinator_*`). The flagship row
//! of `claudecat_fleet_sessions_v2` stays the fact of who holds a squad; these
//! tables only add the runbook, the backup and role names, source health and
//! items to it.

use crate::fleet_sessions::{affected_rows, cell, rows_of, Cell};
use crate::fleet_store::{execute, int_arg, text_arg, Http, Store};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const CREATE_COORDINATORS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_coordinators (squad TEXT PRIMARY KEY, runbook_text TEXT, runbook_hash TEXT, runbook_updated_at INTEGER, runbook_updated_by TEXT, backup TEXT, role TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, last_return_event_id TEXT, last_return_at INTEGER, last_return_summary TEXT, last_return_summary_at INTEGER, last_return_status TEXT)";
/// The `claudecat_fleet_coordinators` columns added after the table was first made, each with
/// what `ADD COLUMN` adds (the supervisor-return state, #16): a table made before them has
/// none, and every statement naming them would be refused until they are added. Read the
/// columns (`pragma_table_info`, as the sessions/wake tables read their own) and add each
/// missing one; a writer too old to know them never names them and leaves them standing.
pub const RETURN_COLUMNS: [(&str, &str); 5] = [
    ("last_return_event_id", "last_return_event_id TEXT"),
    ("last_return_at", "last_return_at INTEGER"),
    ("last_return_summary", "last_return_summary TEXT"),
    ("last_return_summary_at", "last_return_summary_at INTEGER"),
    ("last_return_status", "last_return_status TEXT"),
];
const SELECT_RETURN_SQL: &str = "SELECT last_return_event_id, last_return_at, last_return_summary, last_return_summary_at, last_return_status FROM claudecat_fleet_coordinators WHERE squad = ?";
const UPSERT_RETURN_SQL: &str = "INSERT INTO claudecat_fleet_coordinators (squad, created_at, updated_at, last_return_event_id, last_return_at, last_return_summary, last_return_summary_at, last_return_status) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(squad) DO UPDATE SET last_return_event_id = excluded.last_return_event_id, last_return_at = excluded.last_return_at, last_return_summary = excluded.last_return_summary, last_return_summary_at = excluded.last_return_summary_at, last_return_status = excluded.last_return_status, updated_at = excluded.updated_at";
const UPDATE_RETURN_STATUS_SQL: &str = "UPDATE claudecat_fleet_coordinators SET last_return_status = ?, updated_at = ? WHERE squad = ? AND last_return_event_id = ?";
/// Where the supervisor-return delivery stands (`last_return_status`).
pub const RETURN_PENDING: &str = "pending";
pub const RETURN_DELIVERED: &str = "delivered";
pub const RETURN_ACKED: &str = "acked";
pub const CREATE_SOURCES_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_coordinator_sources (squad TEXT NOT NULL, source TEXT NOT NULL, last_ok_at INTEGER, last_error_at INTEGER, last_error_kind TEXT, PRIMARY KEY (squad, source))";
pub const CREATE_ITEMS_SQL: &str = "CREATE TABLE IF NOT EXISTS claudecat_fleet_coordinator_items (squad TEXT NOT NULL, source TEXT NOT NULL, source_ref TEXT NOT NULL, title TEXT NOT NULL, owner TEXT NOT NULL, status TEXT NOT NULL, next_step TEXT, due_at INTEGER, evidence TEXT, last_seen_at INTEGER NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (squad, source, source_ref))";
/// The runbook as the caller hands it over in a patch: the longest text that is stored.
pub const RUNBOOK_MAX_BYTES: usize = 1_048_576;

const SELECT_COORDINATOR_SQL: &str = "SELECT squad, runbook_text, runbook_hash, runbook_updated_at, runbook_updated_by, backup, role, created_at, updated_at FROM claudecat_fleet_coordinators WHERE squad = ?";
/// Partial update in one upsert: a field moves only where its flag is 1, so an
/// untouched field keeps its stored value and a cleared one (`Some(None)` in the
/// patch, bound NULL) is written NULL. The runbook flag repeats for its four
/// columns (text, hash, updated_at, updated_by).
const UPSERT_COORDINATOR_SQL: &str = "INSERT INTO claudecat_fleet_coordinators (squad, runbook_text, runbook_hash, runbook_updated_at, runbook_updated_by, backup, role, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(squad) DO UPDATE SET runbook_text = CASE WHEN ? = 1 THEN excluded.runbook_text ELSE runbook_text END, runbook_hash = CASE WHEN ? = 1 THEN excluded.runbook_hash ELSE runbook_hash END, runbook_updated_at = CASE WHEN ? = 1 THEN excluded.runbook_updated_at ELSE runbook_updated_at END, runbook_updated_by = CASE WHEN ? = 1 THEN excluded.runbook_updated_by ELSE runbook_updated_by END, backup = CASE WHEN ? = 1 THEN excluded.backup ELSE backup END, role = CASE WHEN ? = 1 THEN excluded.role ELSE role END, updated_at = excluded.updated_at";
const SELECT_SOURCES_SQL: &str = "SELECT source, last_ok_at, last_error_at, last_error_kind FROM claudecat_fleet_coordinator_sources WHERE squad = ? ORDER BY source";
const UPSERT_SOURCE_OK_SQL: &str = "INSERT INTO claudecat_fleet_coordinator_sources (squad, source, last_ok_at, last_error_at, last_error_kind) VALUES (?, ?, ?, NULL, NULL) ON CONFLICT(squad, source) DO UPDATE SET last_ok_at = excluded.last_ok_at, last_error_at = NULL, last_error_kind = NULL";
const UPSERT_SOURCE_ERROR_SQL: &str = "INSERT INTO claudecat_fleet_coordinator_sources (squad, source, last_ok_at, last_error_at, last_error_kind) VALUES (?, ?, NULL, ?, ?) ON CONFLICT(squad, source) DO UPDATE SET last_error_at = excluded.last_error_at, last_error_kind = excluded.last_error_kind";
/// A duplicate add refreshes only `last_seen_at`; title, owner, next step and due
/// as stored stand.
const INSERT_ITEM_SQL: &str = "INSERT INTO claudecat_fleet_coordinator_items (squad, source, source_ref, title, owner, status, next_step, due_at, evidence, last_seen_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(squad, source, source_ref) DO UPDATE SET last_seen_at = excluded.last_seen_at";
const SELECT_ITEM_SQL: &str = "SELECT squad, source, source_ref, title, owner, status, next_step, due_at, evidence, last_seen_at, created_at, updated_at FROM claudecat_fleet_coordinator_items WHERE squad = ? AND source = ? AND source_ref = ?";
const SELECT_ITEMS_SQL: &str = "SELECT squad, source, source_ref, title, owner, status, next_step, due_at, evidence, last_seen_at, created_at, updated_at FROM claudecat_fleet_coordinator_items WHERE squad = ? ORDER BY CASE status WHEN 'waiting-evidence' THEN 0 WHEN 'received' THEN 1 WHEN 'read' THEN 2 WHEN 'working' THEN 3 ELSE 4 END, due_at IS NULL, due_at, source, source_ref";
const SELECT_ITEMS_OPEN_SQL: &str = "SELECT squad, source, source_ref, title, owner, status, next_step, due_at, evidence, last_seen_at, created_at, updated_at FROM claudecat_fleet_coordinator_items WHERE squad = ? AND status != 'accepted' ORDER BY CASE status WHEN 'waiting-evidence' THEN 0 WHEN 'received' THEN 1 WHEN 'read' THEN 2 WHEN 'working' THEN 3 ELSE 4 END, due_at IS NULL, due_at, source, source_ref";
/// Evidence moves only off the snapshot the caller read (`update_item`):
/// the `CASE` leaves a concurrently appended receipt standing, the trailing
/// `evidence IS ?` makes the whole update match nothing instead of washing
/// that receipt away with the snapshot value, and the caller checks the
/// affected count and the read-back. Every other field moves only where its
/// flag is 1.
const UPDATE_ITEM_SQL: &str = "UPDATE claudecat_fleet_coordinator_items SET status = CASE WHEN ? = 1 THEN ? ELSE status END, title = CASE WHEN ? = 1 THEN ? ELSE title END, next_step = CASE WHEN ? = 1 THEN ? ELSE next_step END, due_at = CASE WHEN ? = 1 THEN ? ELSE due_at END, evidence = CASE WHEN evidence IS ? THEN ? ELSE evidence END, owner = CASE WHEN ? = 1 THEN ? ELSE owner END, updated_at = ? WHERE squad = ? AND source = ? AND source_ref = ? AND evidence IS ?";
const REASSIGN_ITEMS_SQL: &str = "UPDATE claudecat_fleet_coordinator_items SET owner = ?, updated_at = ? WHERE squad = ? AND owner = ? AND owner != ? AND status != 'accepted'";

fn creates() -> Vec<Value> {
    vec![
        execute(CREATE_COORDINATORS_SQL),
        execute(CREATE_SOURCES_SQL),
        execute(CREATE_ITEMS_SQL),
    ]
}

fn opt_text_arg(v: &Option<String>) -> Value {
    match v {
        Some(text) => text_arg(text),
        None => json!({"type": "null"}),
    }
}

fn opt_int_arg(v: Option<i64>) -> Value {
    match v {
        Some(n) => int_arg(n),
        None => json!({"type": "null"}),
    }
}

fn flag(on: bool) -> Value {
    int_arg(i64::from(u8::from(on)))
}

fn cell_text(row: &Value, i: usize) -> Option<String> {
    match cell(row, i) {
        Cell::Text(text) => Some(text),
        Cell::Null | Cell::Missing => None,
        _ => None,
    }
}

fn cell_int(row: &Value, i: usize) -> Option<i64> {
    match cell(row, i) {
        Cell::Integer(n) => Some(n),
        Cell::Text(text) => text.parse().ok(),
        _ => None,
    }
}

fn parse_coordinator(row: &Value) -> Option<Coordinator> {
    Some(Coordinator {
        squad: cell_text(row, 0)?,
        runbook_text: cell_text(row, 1),
        runbook_hash: cell_text(row, 2),
        runbook_updated_at: cell_int(row, 3),
        runbook_updated_by: cell_text(row, 4),
        backup: cell_text(row, 5),
        role: cell_text(row, 6),
        created_at: cell_int(row, 7)?,
        updated_at: cell_int(row, 8)?,
        last_return_event_id: None,
        last_return_at: None,
        last_return_summary: None,
        last_return_summary_at: None,
        last_return_status: None,
    })
}

fn parse_source(row: &Value) -> Option<SourceHealth> {
    Some(SourceHealth {
        source: cell_text(row, 0)?,
        last_ok_at: cell_int(row, 1),
        last_error_at: cell_int(row, 2),
        last_error_kind: cell_text(row, 3),
    })
}

fn parse_item(row: &Value) -> Option<CoordinatorItem> {
    Some(CoordinatorItem {
        squad: cell_text(row, 0)?,
        source: cell_text(row, 1)?,
        source_ref: cell_text(row, 2)?,
        title: cell_text(row, 3)?,
        owner: cell_text(row, 4)?,
        status: ItemStatus::parse(&cell_text(row, 5)?)?,
        next_step: cell_text(row, 6),
        due_at: cell_int(row, 7),
        evidence: cell_text(row, 8),
        last_seen_at: cell_int(row, 9)?,
        created_at: cell_int(row, 10)?,
        updated_at: cell_int(row, 11)?,
    })
}

fn select_item_request(squad: &str, source: &str, source_ref: &str) -> Value {
    json!({"type": "execute", "stmt": {
        "sql": SELECT_ITEM_SQL,
        "args": [text_arg(squad), text_arg(source), text_arg(source_ref)],
    }})
}

/// The runbook's version: the first 12 hex digits of its SHA-256.
pub fn runbook_hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Make the three coordinator tables where they are not there.
pub fn ensure_tables<H: Http>(store: &Store<'_, H>) -> Result<(), String> {
    store.pipeline(creates()).map(|_| ())
}

/// What a `put_coordinator` changes: `None` leaves a field as stored,
/// `Some(None)` clears it, `Some(Some(value))` sets it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoordinatorPatch {
    pub runbook_text: Option<Option<String>>,
    pub backup: Option<Option<String>>,
    pub role: Option<Option<String>>,
}

pub fn get_coordinator<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
) -> Result<Option<Coordinator>, String> {
    let mut statements = creates();
    statements.push(json!({"type": "execute", "stmt": {
        "sql": SELECT_COORDINATOR_SQL, "args": [text_arg(squad)],
    }}));
    let results = store.pipeline(statements)?;
    Ok(rows_of(&results[3]).first().and_then(parse_coordinator))
}

/// Write the patched fields of a squad's coordinator row (see `CoordinatorPatch`).
/// A runbook given here gets its hash, update time and `by_host` in the same
/// upsert; size and emptiness of the runbook are the caller's to refuse.
#[allow(clippy::too_many_arguments)]
pub fn put_coordinator<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    patch: &CoordinatorPatch,
    now: i64,
    by_host: &str,
) -> Result<(), String> {
    let runbook = patch.runbook_text.as_ref().and_then(|t| t.as_ref());
    let runbook_given = patch.runbook_text.is_some();
    let hash = runbook.map(|text| runbook_hash(text));
    let upsert = json!({"type": "execute", "stmt": {
        "sql": UPSERT_COORDINATOR_SQL,
        "args": [
            text_arg(squad),
            opt_text_arg(&patch.runbook_text.clone().flatten()),
            opt_text_arg(&hash),
            opt_int_arg(if runbook.is_some() { Some(now) } else { None }),
            opt_text_arg(&runbook.map(|_| by_host.to_owned())),
            opt_text_arg(&patch.backup.clone().flatten()),
            opt_text_arg(&patch.role.clone().flatten()),
            int_arg(now),
            int_arg(now),
            flag(runbook_given), flag(runbook_given), flag(runbook_given), flag(runbook_given),
            flag(patch.backup.is_some()),
            flag(patch.role.is_some()),
        ],
    }});
    let mut statements = creates();
    statements.push(upsert);
    store.pipeline(statements).map(|_| ())
}

pub fn list_sources<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
) -> Result<Vec<SourceHealth>, String> {
    let mut statements = creates();
    statements.push(json!({"type": "execute", "stmt": {
        "sql": SELECT_SOURCES_SQL, "args": [text_arg(squad)],
    }}));
    let results = store.pipeline(statements)?;
    Ok(rows_of(&results[3])
        .iter()
        .filter_map(parse_source)
        .collect())
}

/// `source` of `squad` answered at `now`: the ok time moves and the error is cleared.
pub fn record_source_ok<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    source: &str,
    now: i64,
) -> Result<(), String> {
    let upsert = json!({"type": "execute", "stmt": {
        "sql": UPSERT_SOURCE_OK_SQL,
        "args": [text_arg(squad), text_arg(source), int_arg(now)],
    }});
    let mut statements = creates();
    statements.push(upsert);
    store.pipeline(statements).map(|_| ())
}

/// `source` of `squad` failed at `now` with `kind`; its last ok time stands.
pub fn record_source_error<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    source: &str,
    kind: &str,
    now: i64,
) -> Result<(), String> {
    let upsert = json!({"type": "execute", "stmt": {
        "sql": UPSERT_SOURCE_ERROR_SQL,
        "args": [text_arg(squad), text_arg(source), int_arg(now), text_arg(kind)],
    }});
    let mut statements = creates();
    statements.push(upsert);
    store.pipeline(statements).map(|_| ())
}

/// Add `item`, or bring back the stored row where its natural key is already
/// there: a duplicate refreshes only `last_seen_at` (to the attempted row's).
pub fn add_item<H: Http>(
    store: &Store<'_, H>,
    item: &CoordinatorItem,
) -> Result<CoordinatorItem, String> {
    let insert = json!({"type": "execute", "stmt": {
        "sql": INSERT_ITEM_SQL,
        "args": [
            text_arg(&item.squad), text_arg(&item.source), text_arg(&item.source_ref),
            text_arg(&item.title), text_arg(&item.owner), text_arg(item.status.as_str()),
            opt_text_arg(&item.next_step), opt_int_arg(item.due_at),
            opt_text_arg(&item.evidence), int_arg(item.last_seen_at),
            int_arg(item.created_at), int_arg(item.updated_at),
        ],
    }});
    let mut statements = creates();
    statements.push(insert);
    statements.push(select_item_request(
        &item.squad,
        &item.source,
        &item.source_ref,
    ));
    let results = store.pipeline(statements)?;
    rows_of(&results[4])
        .first()
        .and_then(parse_item)
        .ok_or_else(|| "the item just added cannot be read back".to_owned())
}

/// One AIB board message to mirror as an open item: its id, the capped title
/// made of its first meaningful line, and the next step (the board nudge's own
/// guidance, one line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardMessageSync {
    pub id: u64,
    pub title: String,
    pub next_step: String,
}

/// One AIB board read of `fleet wake`'s, mirrored into this squad's sources
/// and items: `error_kind: None` is a successful read (the source is ok and
/// each message becomes — or refreshes — its item), `Some(kind)` a failed one
/// (only the source's error is recorded; `messages` stands empty). `now` is
/// the reading machine's clock at the read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardSync {
    pub squad: String,
    pub source: String,
    pub owner: String,
    pub now: u64,
    pub error_kind: Option<String>,
    pub messages: Vec<BoardMessageSync>,
}

/// Mirror one board read into the coordinator tables, through the same
/// `record_source_*`/`add_item` writes the CLI uses: a duplicate message
/// refreshes only its item's `last_seen_at` (the natural key), so a round
/// that re-reads the same messages creates no second row. The caller owns
/// when this runs and what a failure of it means (in `fleet wake`: log only,
/// the wake goes on).
pub fn sync_board<H: Http>(store: &Store<'_, H>, sync: &BoardSync, now: i64) -> Result<(), String> {
    if let Some(kind) = &sync.error_kind {
        return record_source_error(store, &sync.squad, &sync.source, kind, now);
    }
    record_source_ok(store, &sync.squad, &sync.source, now)?;
    for message in &sync.messages {
        add_item(
            store,
            &CoordinatorItem {
                squad: sync.squad.clone(),
                source: sync.source.clone(),
                source_ref: message.id.to_string(),
                title: message.title.clone(),
                owner: sync.owner.clone(),
                status: ItemStatus::Received,
                next_step: Some(message.next_step.clone()),
                due_at: None,
                evidence: None,
                last_seen_at: now,
                created_at: now,
                updated_at: now,
            },
        )?;
    }
    Ok(())
}

/// The item `(squad, source, source_ref)`, where one stands.
pub fn get_item<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    source: &str,
    source_ref: &str,
) -> Result<Option<CoordinatorItem>, String> {
    let mut statements = creates();
    statements.push(select_item_request(squad, source, source_ref));
    let results = store.pipeline(statements)?;
    Ok(rows_of(&results[3]).first().and_then(parse_item))
}

pub fn list_items<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    include_accepted: bool,
) -> Result<Vec<CoordinatorItem>, String> {
    let mut statements = creates();
    statements.push(json!({"type": "execute", "stmt": {
        "sql": if include_accepted { SELECT_ITEMS_SQL } else { SELECT_ITEMS_OPEN_SQL },
        "args": [text_arg(squad)],
    }}));
    let results = store.pipeline(statements)?;
    Ok(rows_of(&results[3]).iter().filter_map(parse_item).collect())
}

/// What an `update_item` changes. `evidence: Some("")` clears the evidence.
/// `last_seen_at` is never moved by an update.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemPatch {
    pub status: Option<ItemStatus>,
    pub title: Option<String>,
    pub next_step: Option<Option<String>>,
    pub due_at: Option<Option<i64>>,
    pub evidence: Option<String>,
    pub owner: Option<String>,
    pub last_seen_at: Option<i64>,
}

/// The evidence an update leaves standing: an explicitly given one (empty is
/// cleared), else — where the item enters `waiting-evidence` — none (a waiting
/// item's old proof carries nothing, its next step says what is missing), else
/// the stored one.
fn effective_evidence(existing: &CoordinatorItem, patch: &ItemPatch) -> Option<String> {
    if let Some(evidence) = &patch.evidence {
        return (!evidence.is_empty()).then(|| evidence.clone());
    }
    if patch.status == Some(ItemStatus::WaitingEvidence) {
        return None;
    }
    existing.evidence.clone()
}

/// Update one item and bring it back as stored. Turning an item `accepted`
/// without a non-empty evidence (given now or already stored) is refused and
/// nothing is written. The row has to be read for that decision; the write
/// itself is one `UPDATE`.
pub fn update_item<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    source: &str,
    source_ref: &str,
    patch: &ItemPatch,
    now: i64,
) -> Result<CoordinatorItem, String> {
    let mut statements = creates();
    statements.push(select_item_request(squad, source, source_ref));
    let results = store.pipeline(statements)?;
    let existing = rows_of(&results[3])
        .first()
        .and_then(parse_item)
        .ok_or_else(|| format!("no item {source}/{source_ref} in squad {squad}"))?;
    let evidence = effective_evidence(&existing, patch);
    let new_status = patch.status.unwrap_or(existing.status);
    if new_status == ItemStatus::Accepted && evidence.as_deref().is_none_or(|e| e.trim().is_empty())
    {
        return Err(format!(
            "item {source}/{source_ref} cannot be accepted without evidence; give one with --evidence"
        ));
    }
    let next_step = patch.next_step.clone();
    let due_at = patch.due_at;
    let update = json!({"type": "execute", "stmt": {
        "sql": UPDATE_ITEM_SQL,
        "args": [
            flag(patch.status.is_some()),
            text_arg(new_status.as_str()),
            flag(patch.title.is_some()),
            opt_text_arg(&patch.title),
            flag(next_step.is_some()),
            opt_text_arg(&next_step.flatten()),
            flag(due_at.is_some()),
            opt_int_arg(due_at.flatten()),
            opt_text_arg(&existing.evidence),
            opt_text_arg(&evidence),
            flag(patch.owner.is_some()),
            opt_text_arg(&patch.owner),
            int_arg(now),
            text_arg(squad), text_arg(source), text_arg(source_ref),
            opt_text_arg(&existing.evidence),
        ],
    }});
    let results = store.pipeline(vec![update])?;
    if affected_rows(&results[0])? == 0 {
        return Err(format!(
            "item {source}/{source_ref} evidence changed concurrently; the update was not stored, read it again and retry"
        ));
    }
    let results = store.pipeline(vec![select_item_request(squad, source, source_ref)])?;
    let got = rows_of(&results[0])
        .first()
        .and_then(parse_item)
        .ok_or_else(|| "the item just updated cannot be read back".to_owned())?;
    if got.evidence != evidence {
        return Err(format!(
            "item {source}/{source_ref} evidence changed concurrently; not reported as stored"
        ));
    }
    Ok(got)
}

/// Hand every not-accepted item of `squad` owned by `from_owner` to `to_owner`;
/// how many moved. An item already owned by `to_owner` never counts.
pub fn reassign_items<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    from_owner: &str,
    to_owner: &str,
    now: i64,
) -> Result<usize, String> {
    let update = json!({"type": "execute", "stmt": {
        "sql": REASSIGN_ITEMS_SQL,
        "args": [
            text_arg(to_owner), int_arg(now), text_arg(squad),
            text_arg(from_owner), text_arg(to_owner),
        ],
    }});
    let mut statements = creates();
    statements.push(update);
    let results = store.pipeline(statements)?;
    Ok(affected_rows(&results[3])? as usize)
}

/// One squad's coordinator row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coordinator {
    pub squad: String,
    pub runbook_text: Option<String>,
    pub runbook_hash: Option<String>,
    pub runbook_updated_at: Option<i64>,
    pub runbook_updated_by: Option<String>,
    pub backup: Option<String>,
    pub role: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// The supervisor-return state (#16), read by `get_return_state` and merged
    /// in by the caller: `parse_coordinator` (the old column order) leaves
    /// these `None`, so an old binary's row shape still parses.
    pub last_return_event_id: Option<String>,
    pub last_return_at: Option<i64>,
    pub last_return_summary: Option<String>,
    pub last_return_summary_at: Option<i64>,
    pub last_return_status: Option<String>,
}

/// One squad's last supervisor-return event and where its delivery stands:
/// `pending` (queued, not yet typed into a pane), `delivered` (typed into the
/// flagship pane = 已通知） or `acked` (the flagship agent confirmed it
/// reported it, via `fleet coordinator return-ack`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnState {
    pub event_id: String,
    pub event_at: i64,
    pub summary: String,
    pub summary_at: i64,
    pub status: String,
}

/// Add each missing return column of `claudecat_fleet_coordinators` (the
/// sessions/wake tables' idempotent-ALTER idiom): the column names are read
/// (`pragma_table_info`) and each missing one is added in a call of its own;
/// a refusal as a duplicate column is another writer having added it a
/// moment before, and the column is there.
pub fn ensure_return_columns<H: Http>(store: &Store<'_, H>) -> Result<(), String> {
    let results = store.pipeline(vec![
        execute(CREATE_COORDINATORS_SQL),
        execute("SELECT name FROM pragma_table_info('claudecat_fleet_coordinators')"),
    ])?;
    let rows = results[1]["response"]["result"]["rows"]
        .as_array()
        .ok_or_else(|| "Turso reply is missing the rows of the coordinators table".to_owned())?;
    let present: Vec<String> = rows
        .iter()
        .filter_map(|row| {
            crate::fleet_sessions::cell(row, 0)
                .text()
                .map(str::to_owned)
        })
        .collect();
    for (column, definition) in RETURN_COLUMNS {
        if present.iter().any(|p| p == column) {
            continue;
        }
        match store.pipeline(vec![execute(&format!(
            "ALTER TABLE claudecat_fleet_coordinators ADD COLUMN {definition}"
        ))]) {
            Ok(_) => {}
            Err(e) if e.contains("duplicate column") => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn parse_return_state(row: &Value) -> Option<ReturnState> {
    Some(ReturnState {
        event_id: cell_text(row, 0)?,
        event_at: cell_int(row, 1)?,
        summary: cell_text(row, 2).unwrap_or_default(),
        summary_at: cell_int(row, 3).unwrap_or(0),
        status: match cell_text(row, 4).as_deref() {
            Some(s @ (RETURN_PENDING | RETURN_DELIVERED | RETURN_ACKED)) => s.to_owned(),
            _ => RETURN_PENDING.to_owned(),
        },
    })
}

/// The squad's last supervisor-return state, where one stands (ensuring the
/// return columns first, as every return read/write does).
pub fn get_return_state<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
) -> Result<Option<ReturnState>, String> {
    ensure_return_columns(store)?;
    let results = store.pipeline(vec![
        execute(CREATE_COORDINATORS_SQL),
        json!({"type": "execute", "stmt": {
            "sql": SELECT_RETURN_SQL, "args": [text_arg(squad)],
        }}),
    ])?;
    Ok(rows_of(&results[1]).first().and_then(parse_return_state))
}

/// Record `state` as squad `squad`'s last supervisor-return event (creating
/// the coordinator row where there is none, touching no other column of an
/// existing one).
pub fn record_return_state<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    state: &ReturnState,
    now: i64,
) -> Result<(), String> {
    ensure_return_columns(store)?;
    store
        .pipeline(vec![json!({"type": "execute", "stmt": {
            "sql": UPSERT_RETURN_SQL,
            "args": [
                text_arg(squad), int_arg(now), int_arg(now),
                text_arg(&state.event_id), int_arg(state.event_at),
                text_arg(&state.summary), int_arg(state.summary_at),
                text_arg(&state.status),
            ],
        }})])
        .map(|_| ())
}

/// Move the delivery status of the return event `event_id` of `squad` to
/// `status`; whether a row matched (the event is still the squad's last one).
pub fn mark_return_status<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    event_id: &str,
    status: &str,
    now: i64,
) -> Result<bool, String> {
    ensure_return_columns(store)?;
    let results = store.pipeline(vec![json!({"type": "execute", "stmt": {
        "sql": UPDATE_RETURN_STATUS_SQL,
        "args": [
            text_arg(status), int_arg(now), text_arg(squad), text_arg(event_id),
        ],
    }})])?;
    Ok(affected_rows(&results[0])? > 0)
}

/// One source's health as reported for a squad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceHealth {
    pub source: String,
    pub last_ok_at: Option<i64>,
    pub last_error_at: Option<i64>,
    pub last_error_kind: Option<String>,
}

/// An item's status. Transitions are any-to-any in the first version; only
/// `accepted` is gated, on a non-empty evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemStatus {
    Received,
    Read,
    Working,
    WaitingEvidence,
    Accepted,
}

impl ItemStatus {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "received" => Some(Self::Received),
            "read" => Some(Self::Read),
            "working" => Some(Self::Working),
            "waiting-evidence" => Some(Self::WaitingEvidence),
            "accepted" => Some(Self::Accepted),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Read => "read",
            Self::Working => "working",
            Self::WaitingEvidence => "waiting-evidence",
            Self::Accepted => "accepted",
        }
    }
}

/// One open (or accepted) item of a squad, keyed by `(squad, source, source_ref)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoordinatorItem {
    pub squad: String,
    pub source: String,
    pub source_ref: String,
    pub title: String,
    pub owner: String,
    pub status: ItemStatus,
    pub next_step: Option<String>,
    pub due_at: Option<i64>,
    pub evidence: Option<String>,
    pub last_seen_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Whether a wake can be typed into the flagship's pane, from what its row
/// registers against what actually runs in front of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeCapability {
    /// An actual claude or codex: a board wake can be typed into its pane.
    BoardWake,
    /// Something else runs there: notice only, a person wakes it.
    NotifyOnly,
    /// The actual program cannot be told (none runs, a shell is in front, or
    /// the snapshot is too old to stand for now).
    Unknown,
}

impl WakeCapability {
    /// The stable word `--json` carries.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BoardWake => "board-wake",
            Self::NotifyOnly => "notify-only",
            Self::Unknown => "unknown",
        }
    }
}

fn known_program(program: &str) -> bool {
    !program.is_empty() && !crate::fleet_actual::is_shell_comm(program)
}

/// Whether the registered launcher and the actual program are told apart: both
/// known (non-shell) and different, on a fresh enough actual. An unconfirmed
/// actual is never called a mismatch.
pub fn capability_mismatch(launcher: &str, actual: Option<&str>, actual_known_fresh: bool) -> bool {
    actual_known_fresh
        && actual.is_some_and(known_program)
        && known_program(launcher)
        && actual != Some(launcher)
}

/// Wakeable exactly where an actual claude or codex runs (the board wake types
/// into both panes); notice-only where a known other program runs; otherwise
/// unconfirmed. `backup` takes no part in the classification (it names who is
/// told instead, in `describe_capability`).
pub fn wake_capability(
    launcher: &str,
    actual: Option<&str>,
    _backup: Option<&str>,
    actual_known_fresh: bool,
) -> WakeCapability {
    if !actual_known_fresh {
        return WakeCapability::Unknown;
    }
    match actual {
        Some("claude" | "codex") => WakeCapability::BoardWake,
        Some(program) if known_program(program) && known_program(launcher) => {
            WakeCapability::NotifyOnly
        }
        _ => WakeCapability::Unknown,
    }
}

/// The one line `show` prints for a capability, backup included where the wake
/// cannot be typed.
pub fn describe_capability(
    capability: WakeCapability,
    launcher: &str,
    actual: Option<&str>,
    backup: Option<&str>,
    actual_known_fresh: bool,
) -> String {
    let backup = backup.unwrap_or("未設定");
    match capability {
        WakeCapability::BoardWake => {
            if capability_mismatch(launcher, actual, actual_known_fresh) {
                format!(
                    "可喚醒（board wake）；⚠️ 不符：登記 launcher {launcher}、實際程式 {}",
                    actual.unwrap_or("-")
                )
            } else {
                "可喚醒（board wake）".to_owned()
            }
        }
        WakeCapability::NotifyOnly => {
            if capability_mismatch(launcher, actual, actual_known_fresh) {
                format!(
                    "⚠️ 不符：登記 launcher {launcher}、實際程式 {}，僅通知、需人工喚醒，備援 {backup}",
                    actual.unwrap_or("-")
                )
            } else {
                format!("僅通知、需人工喚醒，備援 {backup}")
            }
        }
        WakeCapability::Unknown => {
            if actual_known_fresh {
                "尚無法確認（實際程式未知）".to_owned()
            } else {
                "尚無法確認（snapshot 過舊）".to_owned()
            }
        }
    }
}

/// A squad's flagship as `show` reads it: its sessions row, what its host's
/// snapshot last told of the program in front of its window pane, and whether
/// that snapshot is fresh enough to stand for now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlagshipView {
    pub host: String,
    pub session: String,
    pub launcher: Option<String>,
    pub actual_program: Option<String>,
    pub actual_fresh: bool,
    pub snapshot_age_secs: Option<u64>,
    pub snapshot_at: Option<String>,
    pub notify: Option<String>,
    pub enabled: Option<bool>,
}

/// One squad member beside the flagship, for the no-flagship listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberView {
    pub host: String,
    pub session: String,
    pub enabled: Option<bool>,
}

fn fmt_epoch(at: Option<i64>) -> String {
    match at {
        None => "-".to_owned(),
        Some(t) if t >= 0 => crate::fleet::rfc3339_utc(t as u64),
        Some(t) => t.to_string(),
    }
}

fn status_rank(status: ItemStatus) -> u8 {
    match status {
        ItemStatus::WaitingEvidence => 0,
        ItemStatus::Received => 1,
        ItemStatus::Read => 2,
        ItemStatus::Working => 3,
        ItemStatus::Accepted => 4,
    }
}

fn open_items_sorted(items: &[CoordinatorItem]) -> Vec<&CoordinatorItem> {
    let mut open: Vec<&CoordinatorItem> = items
        .iter()
        .filter(|i| i.status != ItemStatus::Accepted)
        .collect();
    open.sort_by(|a, b| {
        (status_rank(a.status), a.due_at.is_none(), a.due_at)
            .cmp(&(status_rank(b.status), b.due_at.is_none(), b.due_at))
            .then_with(|| {
                (a.source.as_str(), a.source_ref.as_str())
                    .cmp(&(b.source.as_str(), b.source_ref.as_str()))
            })
    });
    open
}

fn effective_backup<'a>(
    coordinator: Option<&'a Coordinator>,
    flagship: Option<&'a FlagshipView>,
) -> Option<&'a str> {
    coordinator
        .and_then(|c| c.backup.as_deref())
        .or_else(|| flagship.and_then(|f| f.notify.as_deref()))
}

fn member_label(member: &MemberView) -> String {
    let state = match member.enabled {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    format!("{}/{} ({state})", member.host, member.session)
}

/// The text `fleet coordinator show` prints: flagship and wake capability,
/// the flagship host's tools, the runbook, source health, and the open items
/// (accepted ones counted only).
#[allow(clippy::too_many_arguments)]
pub fn render_show(
    squad: &str,
    coordinator: Option<&Coordinator>,
    flagship: Option<&FlagshipView>,
    members: &[MemberView],
    sources: &[SourceHealth],
    items: &[CoordinatorItem],
    tools: Option<&crate::fleet_tools::Tools>,
    full: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("squad: {squad}\n"));
    match flagship {
        Some(flagship) => {
            let launcher = flagship.launcher.as_deref().unwrap_or("-");
            let backup = effective_backup(coordinator, Some(flagship));
            let capability = wake_capability(
                launcher,
                flagship.actual_program.as_deref(),
                backup,
                flagship.actual_fresh,
            );
            let stale_mark = if flagship.actual_fresh { "" } else { "*" };
            out.push_str(&format!("旗艦: {}/{}\n", flagship.host, flagship.session));
            out.push_str(&format!("  登記 launcher: {launcher}\n"));
            out.push_str(&format!(
                "  實際程式: {}{stale_mark}\n",
                flagship.actual_program.as_deref().unwrap_or("未知")
            ));
            if !flagship.actual_fresh {
                if let Some(age) = flagship.snapshot_age_secs {
                    out.push_str(&format!(
                        "  snapshot: {} 前（{}）\n",
                        crate::fleet_view::format_age(age),
                        flagship.snapshot_at.as_deref().unwrap_or("-")
                    ));
                }
            }
            out.push_str(&format!(
                "  喚醒能力: {}\n",
                describe_capability(
                    capability,
                    launcher,
                    flagship.actual_program.as_deref(),
                    backup,
                    flagship.actual_fresh,
                )
            ));
            match tools {
                Some(tools) => {
                    out.push_str("  工具（旗艦主機）:\n");
                    for (name, info) in [
                        ("codex", &tools.codex),
                        ("turso", &tools.turso),
                        ("wrangler", &tools.wrangler),
                    ] {
                        match info {
                            Some(info) => out.push_str(&format!(
                                "    {name}: {} logged_in={}\n",
                                info.version.as_deref().unwrap_or("-"),
                                match info.logged_in {
                                    Some(true) => "true",
                                    Some(false) => "false",
                                    None => "未知",
                                }
                            )),
                            None => out.push_str(&format!("    {name}: 未安裝/未回報\n")),
                        }
                    }
                    if launcher == "codex"
                        && tools.codex.as_ref().and_then(|c| c.logged_in) != Some(true)
                    {
                        out.push_str(
                            "  ⚠️ 旗艦登記 launcher 為 codex，但 codex 登入狀態未確認（未登入或未知）\n",
                        );
                    }
                }
                None => {
                    out.push_str("  工具（旗艦主機）: 無資料（尚無 snapshot）\n");
                    if launcher == "codex" {
                        out.push_str(
                            "  ⚠️ 旗艦登記 launcher 為 codex，但 codex 登入狀態未知（無 snapshot）\n",
                        );
                    }
                }
            }
        }
        None => {
            out.push_str("旗艦: 此隊無旗艦\n");
            if members.is_empty() {
                out.push_str("  隊員: -\n");
            } else {
                for member in members {
                    out.push_str(&format!("  隊員: {}\n", member_label(member)));
                }
            }
        }
    }
    match coordinator {
        Some(coordinator) => {
            match &coordinator.runbook_hash {
                Some(hash) => {
                    out.push_str(&format!(
                        "守則: hash={hash} 更新時間={} 更新者={}\n",
                        fmt_epoch(coordinator.runbook_updated_at),
                        coordinator.runbook_updated_by.as_deref().unwrap_or("-")
                    ));
                    if full {
                        if let Some(text) = &coordinator.runbook_text {
                            out.push_str("--- 守則全文 ---\n");
                            out.push_str(text);
                            if !text.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                    }
                }
                None => out.push_str("守則: 未設定\n"),
            }
            out.push_str(&format!(
                "備援: {}\n",
                coordinator.backup.as_deref().unwrap_or("-")
            ));
            out.push_str(&format!(
                "cort 角色: {}\n",
                coordinator.role.as_deref().unwrap_or("-")
            ));
        }
        None => out.push_str("守則: 未設定\n"),
    }
    out.push_str("來源健康:\n");
    if sources.is_empty() {
        out.push_str("  （無已回報來源）\n");
    }
    for source in sources {
        match (source.last_ok_at, source.last_error_at) {
            (None, Some(_)) => out.push_str(&format!(
                "  {}: 查詢失敗（最後失敗 {} kind={}，無最後成功）\n",
                source.source,
                fmt_epoch(source.last_error_at),
                source.last_error_kind.as_deref().unwrap_or("-")
            )),
            (Some(_), Some(_)) => out.push_str(&format!(
                "  {}: 最後成功 {}；最後失敗 {} ({})\n",
                source.source,
                fmt_epoch(source.last_ok_at),
                fmt_epoch(source.last_error_at),
                source.last_error_kind.as_deref().unwrap_or("-")
            )),
            (Some(_), None) => out.push_str(&format!(
                "  {}: 最後成功 {}\n",
                source.source,
                fmt_epoch(source.last_ok_at)
            )),
            (None, None) => out.push_str(&format!("  {}: 未回報\n", source.source)),
        }
    }
    let open = open_items_sorted(items);
    let accepted = items
        .iter()
        .filter(|i| i.status == ItemStatus::Accepted)
        .count();
    out.push_str("未結事項:\n");
    if open.is_empty() {
        out.push_str("  （無）\n");
    }
    for item in open {
        out.push_str(&format!(
            "  [{}] {}/{} {} owner={} next={} due={} evidence={}\n",
            item.status.as_str(),
            item.source,
            item.source_ref,
            item.title,
            item.owner,
            item.next_step.as_deref().unwrap_or("-"),
            fmt_epoch(item.due_at),
            item.evidence.as_deref().unwrap_or("-")
        ));
    }
    out.push_str(&format!("accepted: {accepted}（不列出）\n"));
    out.push_str("監督回來:\n");
    match coordinator {
        Some(c) if c.last_return_event_id.is_some() => {
            out.push_str(&format!(
                "  狀態: {}\n",
                c.last_return_status.as_deref().unwrap_or("-")
            ));
            out.push_str(&format!(
                "  事件: {}（{}）\n",
                c.last_return_event_id.as_deref().unwrap_or("-"),
                fmt_epoch(c.last_return_at)
            ));
            out.push_str(&format!(
                "  更新時間: {}\n",
                fmt_epoch(c.last_return_summary_at)
            ));
            for line in c.last_return_summary.as_deref().unwrap_or_default().lines() {
                out.push_str(&format!("  {line}\n"));
            }
        }
        _ => out.push_str("  （無回來事件摘要）\n"),
    }
    out
}

/// The JSON `fleet coordinator show --json` prints. The script-facing minimum:
/// top-level and per-flagship `wake_capability`/`mismatch` (a flagship absent is
/// `unknown`/`false`), and `runbook_text` only with `--full`.
#[allow(clippy::too_many_arguments)]
pub fn render_show_json(
    squad: &str,
    coordinator: Option<&Coordinator>,
    flagship: Option<&FlagshipView>,
    members: &[MemberView],
    sources: &[SourceHealth],
    items: &[CoordinatorItem],
    tools: Option<&crate::fleet_tools::Tools>,
    full: bool,
) -> Value {
    let (capability_word, mismatch) = match flagship {
        Some(flagship) => {
            let launcher = flagship.launcher.as_deref().unwrap_or("");
            let backup = effective_backup(coordinator, Some(flagship));
            (
                wake_capability(
                    launcher,
                    flagship.actual_program.as_deref(),
                    backup,
                    flagship.actual_fresh,
                )
                .as_str()
                .to_owned(),
                capability_mismatch(
                    launcher,
                    flagship.actual_program.as_deref(),
                    flagship.actual_fresh,
                ),
            )
        }
        None => ("unknown".to_owned(), false),
    };
    let flagship_json = flagship.map(|flagship| {
        json!({
            "host": flagship.host,
            "session": flagship.session,
            "launcher": flagship.launcher,
            "actual_program": flagship.actual_program,
            "actual_fresh": flagship.actual_fresh,
            "snapshot_at": flagship.snapshot_at,
            "snapshot_age_secs": flagship.snapshot_age_secs,
            "enabled": flagship.enabled,
            "notify": flagship.notify,
            "backup": effective_backup(coordinator, Some(flagship)),
            "wake_capability": capability_word,
            "mismatch": mismatch,
        })
    });
    let mut runbook = json!({
        "hash": coordinator.and_then(|c| c.runbook_hash.as_deref()),
        "updated_at": coordinator.and_then(|c| c.runbook_updated_at),
        "updated_by": coordinator.and_then(|c| c.runbook_updated_by.as_deref()),
        "backup": coordinator.and_then(|c| c.backup.as_deref()),
        "role": coordinator.and_then(|c| c.role.as_deref()),
    });
    if full {
        runbook["runbook_text"] = json!(coordinator.and_then(|c| c.runbook_text.as_deref()));
    }
    let accepted = items
        .iter()
        .filter(|i| i.status == ItemStatus::Accepted)
        .count();
    json!({
        "squad": squad,
        "wake_capability": capability_word,
        "mismatch": mismatch,
        "flagship": flagship_json,
        "members": members.iter().map(|m| json!({
            "host": m.host, "session": m.session, "enabled": m.enabled,
        })).collect::<Vec<_>>(),
        "runbook": runbook,
        "sources": sources.iter().map(|s| json!({
            "source": s.source,
            "last_ok_at": s.last_ok_at,
            "last_error_at": s.last_error_at,
            "last_error_kind": s.last_error_kind,
        })).collect::<Vec<_>>(),
        "items": open_items_sorted(items).iter().map(|i| json!({
            "squad": i.squad,
            "source": i.source,
            "source_ref": i.source_ref,
            "title": i.title,
            "owner": i.owner,
            "status": i.status.as_str(),
            "next_step": i.next_step,
            "due_at": i.due_at,
            "evidence": i.evidence,
            "last_seen_at": i.last_seen_at,
            "created_at": i.created_at,
            "updated_at": i.updated_at,
        })).collect::<Vec<_>>(),
        "accepted_count": accepted,
        "return": json!({
            "event_id": coordinator.and_then(|c| c.last_return_event_id.as_deref()),
            "event_at": coordinator.and_then(|c| c.last_return_at),
            "summary": coordinator.and_then(|c| c.last_return_summary.as_deref()),
            "summary_at": coordinator.and_then(|c| c.last_return_summary_at),
            "status": coordinator.and_then(|c| c.last_return_status.as_deref()),
        }),
        "tools": tools.map(serde_json::to_value).transpose().ok().flatten()
            .unwrap_or(Value::Null),
    })
}

/// What a handover came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferReport {
    /// The flagship handed over from, where this run changed it.
    pub from: Option<String>,
    /// The new flagship, `host/session`.
    pub to: String,
    /// Open items moved to the new flagship.
    pub reassigned: usize,
}

const SELECT_SQUAD_ROWS_SQL: &str = "SELECT host, session, squad, flagship, enabled FROM claudecat_fleet_sessions_v2 WHERE squad = ? ORDER BY host, session";
const CLEAR_FLAGSHIPS_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET flagship = 0 WHERE squad = ? AND flagship = 1 AND NOT (host = ? AND session = ?)";
const SET_FLAGSHIP_SQL: &str = "UPDATE claudecat_fleet_sessions_v2 SET flagship = 1 WHERE squad = ? AND host = ? AND session = ?";

/// Hand squad `squad` over to the row `to_host`/`to_session`.
///
/// The flagship switch is surgical — two one-column `UPDATE`s (the squad's other
/// flagships cleared, then the target set) — never a whole-row upsert, so no
/// other column of any row moves. The target must be a row of this squad and
/// enabled; otherwise nothing is written. Then every not-accepted item owned by
/// the old flagship moves to the target. Where there is no old flagship distinct
/// from the target — a rerun after a handover that stopped between the switch
/// and the reassign — the open items of every other row of the squad move
/// instead, which is what makes a rerun complete the handover and a second
/// full run a no-op.
pub fn transfer<H: Http>(
    store: &Store<'_, H>,
    squad: &str,
    to_host: &str,
    to_session: &str,
    now: i64,
) -> Result<TransferReport, String> {
    let to = format!("{to_host}/{to_session}");
    let mut statements = creates();
    statements.push(execute(crate::fleet_sessions::CREATE_SESSIONS_SQL));
    statements.push(json!({"type": "execute", "stmt": {
        "sql": SELECT_SQUAD_ROWS_SQL, "args": [text_arg(squad)],
    }}));
    let results = store.pipeline(statements)?;
    let mut rows: Vec<(String, String, bool, bool)> = Vec::new();
    for row in rows_of(&results[4]) {
        let (Some(host), Some(session)) = (cell_text(row, 0), cell_text(row, 1)) else {
            continue;
        };
        rows.push((
            host,
            session,
            cell_int(row, 3) == Some(1),
            cell_int(row, 4) == Some(1),
        ));
    }
    let target = rows
        .iter()
        .find(|(host, session, _, _)| host == to_host && session == to_session)
        .ok_or_else(|| format!("transfer target {to} is not a row of squad {squad}"))?;
    if !target.3 {
        return Err(format!("transfer target {to} is disabled"));
    }
    let old_flagship = rows
        .iter()
        .find(|(_, _, flagship, _)| *flagship)
        .map(|(host, session, _, _)| format!("{host}/{session}"));
    let clear = json!({"type": "execute", "stmt": {
        "sql": CLEAR_FLAGSHIPS_SQL,
        "args": [text_arg(squad), text_arg(to_host), text_arg(to_session)],
    }});
    let set = json!({"type": "execute", "stmt": {
        "sql": SET_FLAGSHIP_SQL,
        "args": [text_arg(squad), text_arg(to_host), text_arg(to_session)],
    }});
    store.pipeline(vec![clear, set])?;
    let from_owners: Vec<String> = match &old_flagship {
        Some(old) if *old != to => vec![old.clone()],
        _ => rows
            .iter()
            .map(|(host, session, _, _)| format!("{host}/{session}"))
            .filter(|owner| owner != &to)
            .collect(),
    };
    let mut reassigned = 0;
    for owner in &from_owners {
        reassigned += reassign_items(store, squad, owner, &to, now)?;
    }
    Ok(TransferReport {
        from: old_flagship.filter(|old| old != &to),
        to,
        reassigned,
    })
}

/// Append a worker receipt without changing the owner's status or losing a concurrent receipt.
/// A handoff, acceptance or a coordinator changing the next step takes precedence.
/// On success, the item's stored `next_step` as read back (`None` where it
/// stores none): the caller's `next` only lands where nothing moved it, so a
/// caller reporting the next step must use this confirmed value, never its own.
pub fn append_receipt<H: Http>(
    store: &Store<'_, H>,
    item: &CoordinatorItem,
    receipt: &str,
    next: &str,
    now: i64,
) -> Result<Option<String>, String> {
    let sql = "UPDATE claudecat_fleet_coordinator_items SET evidence=COALESCE(evidence || char(10),'') || ?, next_step=CASE WHEN next_step IS ? THEN ? ELSE next_step END, updated_at=? WHERE squad=? AND source=? AND source_ref=? AND owner=? AND status!='accepted' AND created_at=?";
    let update = json!({"type":"execute","stmt":{"sql":sql,"args":[text_arg(receipt),opt_text_arg(&item.next_step),text_arg(next),int_arg(now),text_arg(&item.squad),text_arg(&item.source),text_arg(&item.source_ref),text_arg(&item.owner),int_arg(item.created_at)]}});
    store.pipeline(vec![update])?;
    let row = get_item(store, &item.squad, &item.source, &item.source_ref)?;
    match row {
        Some(r)
            if r.evidence
                .as_ref()
                .is_some_and(|e| e.lines().any(|line| line == receipt)) =>
        {
            Ok(r.next_step)
        }
        _ => Err("receipt not confirmed; check ownership and item status".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_store::{Http, Store};
    use serde_json::{json, Value};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::Duration;

    /// Turso as a queue of replies, one per pipeline call, recording each body.
    struct QueueMock {
        replies: RefCell<VecDeque<Value>>,
        calls: RefCell<Vec<Value>>,
    }

    impl Http for QueueMock {
        fn post(
            &self,
            _url: &str,
            _token: &str,
            body: &str,
            _t: Duration,
        ) -> Result<String, String> {
            self.calls
                .borrow_mut()
                .push(serde_json::from_str(body).unwrap());
            Ok(self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("a reply queued for every pipeline call")
                .to_string())
        }
    }

    fn queue_store(replies: Vec<Value>) -> (Store<'static, QueueMock>, &'static QueueMock) {
        let http: &'static QueueMock = Box::leak(Box::new(QueueMock {
            replies: RefCell::new(replies.into_iter().collect()),
            calls: RefCell::default(),
        }));
        (
            Store {
                config: crate::fleet_store::Config {
                    url: "turso://db.example.io".into(),
                    token: "SECRET-TOKEN".into(),
                },
                http,
                timeout: Duration::from_secs(2),
            },
            http,
        )
    }

    fn reply(results: Vec<Value>) -> Value {
        let mut results = results;
        results.push(json!({"type":"ok","response":{"type":"close"}}));
        json!({"results": results})
    }

    fn ok(rows: Value) -> Value {
        json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":rows,"affected_row_count":1}}})
    }

    fn text(v: &str) -> Value {
        json!({"type":"text","value":v})
    }

    fn int(v: i64) -> Value {
        json!({"type":"integer","value":v.to_string()})
    }

    fn nil() -> Value {
        json!({"type":"null"})
    }

    /// One item row in `SELECT_ITEM_SQL` cell order.
    fn item_row(status: &str, evidence: Option<&str>) -> Value {
        json!([
            text("bsr"),
            text("jira"),
            text("T-1"),
            text("title"),
            text("gpu/main"),
            text(status),
            nil(),
            nil(),
            evidence.map(text).unwrap_or_else(nil),
            int(100),
            int(90),
            int(90)
        ])
    }

    fn sample_item() -> CoordinatorItem {
        CoordinatorItem {
            squad: "bsr".into(),
            source: "jira".into(),
            source_ref: "T-1".into(),
            title: "title".into(),
            owner: "gpu/main".into(),
            status: ItemStatus::Received,
            next_step: None,
            due_at: None,
            evidence: None,
            last_seen_at: 100,
            created_at: 90,
            updated_at: 90,
        }
    }

    fn sqls(call: &Value) -> Vec<String> {
        call["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["stmt"]["sql"].as_str().map(str::to_owned))
            .collect()
    }

    #[test]
    fn tables_are_created_idempotently() {
        let (store, http) = queue_store(vec![reply(vec![ok(json!([])); 3])]);
        ensure_tables(&store).unwrap();
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 1, "one pipeline call");
        assert_eq!(
            sqls(&calls[0]),
            [
                CREATE_COORDINATORS_SQL,
                CREATE_SOURCES_SQL,
                CREATE_ITEMS_SQL
            ]
        );
        for sql in [
            CREATE_COORDINATORS_SQL,
            CREATE_SOURCES_SQL,
            CREATE_ITEMS_SQL,
        ] {
            assert!(sql.contains("IF NOT EXISTS"), "{sql}");
            assert!(sql.contains("claudecat_fleet_coordinator"), "{sql}");
        }
    }

    #[test]
    fn add_item_returns_the_existing_row_for_a_duplicate_ref() {
        // the insert hits the natural key, so the select brings back the stored
        // row (title/owner of the stored row, not of the attempted insert) with
        // only last_seen_at refreshed by the upsert
        let mut stored = item_row("working", None);
        let _ = &mut stored;
        let (store, http) = queue_store(vec![reply(vec![
            ok(json!([])),
            ok(json!([])),
            ok(json!([])),
            ok(json!([])),
            ok(json!([item_row("working", None)])),
        ])]);
        let mut attempted = sample_item();
        attempted.title = "a different title".into();
        attempted.owner = "other/host".into();
        attempted.status = ItemStatus::Received;
        let got = add_item(&store, &attempted).unwrap();
        assert_eq!(got.status, ItemStatus::Working, "the stored row stands");
        assert_eq!(got.title, "title", "a duplicate add overwrites nothing");
        assert_eq!(got.owner, "gpu/main");
        assert_eq!(got.last_seen_at, 100);
        let calls = http.calls.borrow();
        let sent = sqls(&calls[0]);
        assert!(
            sent.iter()
                .any(|s| s.contains("ON CONFLICT(squad, source, source_ref)")),
            "{sent:?}"
        );
        assert!(
            sent.iter()
                .any(|s| s.contains("last_seen_at = excluded.last_seen_at")),
            "only last_seen_at is refreshed: {sent:?}"
        );
        assert!(
            !sent.iter().any(|s| s.contains("title = excluded.title")),
            "title is never overwritten by a duplicate add: {sent:?}"
        );
    }

    #[test]
    fn sync_board_ok_records_the_source_and_adds_each_message_as_a_received_item() {
        let (store, http) = queue_store(vec![
            reply(vec![ok(json!([])); 4]),
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([item_row("received", None)])),
            ]),
        ]);
        let sync = BoardSync {
            squad: "bsr".into(),
            source: "aib:claude-code".into(),
            owner: "me/bsr".into(),
            now: 200,
            error_kind: None,
            messages: vec![BoardMessageSync {
                id: 101,
                title: "請處理這件事".into(),
                next_step: "看 claude-code 板 #101 起給 catgpu 的新訊息".into(),
            }],
        };
        sync_board(&store, &sync, 200).unwrap();
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 2, "source ok, then the item add");
        let source_sql = sqls(&calls[0]);
        assert!(
            source_sql
                .iter()
                .any(|s| s.contains("claudecat_fleet_coordinator_sources")),
            "{source_sql:?}"
        );
        let item_sql = sqls(&calls[1]);
        assert!(
            item_sql
                .iter()
                .any(|s| s.contains("INSERT INTO claudecat_fleet_coordinator_items")),
            "{item_sql:?}"
        );
        assert!(
            item_sql
                .iter()
                .any(|s| s.contains("ON CONFLICT(squad, source, source_ref)")),
            "a duplicate round refreshes last_seen only: {item_sql:?}"
        );
        let args = calls[1]["requests"][3]["stmt"]["args"].as_array().unwrap();
        let values: Vec<&str> = args
            .iter()
            .map(|a| a["value"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(values[0], "bsr");
        assert_eq!(values[1], "aib:claude-code");
        assert_eq!(values[2], "101", "the ref is the message id");
        assert_eq!(values[3], "請處理這件事");
        assert_eq!(values[4], "me/bsr");
        assert_eq!(values[5], "received");
    }

    #[test]
    fn sync_board_error_records_only_the_source_kind_and_no_item() {
        let (store, http) = queue_store(vec![reply(vec![ok(json!([])); 4])]);
        let sync = BoardSync {
            squad: "bsr".into(),
            source: "aib:claude-code".into(),
            owner: "me/bsr".into(),
            now: 200,
            error_kind: Some("unreachable".into()),
            messages: vec![],
        };
        sync_board(&store, &sync, 200).unwrap();
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 1, "the error is one source upsert");
        let sent = sqls(&calls[0]);
        assert!(
            sent.iter().any(|s| s.contains("last_error_kind")),
            "{sent:?}"
        );
        assert!(
            !sent
                .iter()
                .any(|s| s.contains("INSERT INTO claudecat_fleet_coordinator_items")),
            "a failed read creates no item: {sent:?}"
        );
        let args = calls[0]["requests"][3]["stmt"]["args"].as_array().unwrap();
        assert_eq!(args[3]["value"].as_str(), Some("unreachable"));
    }

    #[test]
    fn an_item_turned_accepted_without_evidence_is_refused() {
        let (store, http) = queue_store(vec![reply(vec![
            ok(json!([])),
            ok(json!([])),
            ok(json!([])),
            ok(json!([item_row("read", None)])),
        ])]);
        let patch = ItemPatch {
            status: Some(ItemStatus::Accepted),
            ..ItemPatch::default()
        };
        let err = update_item(&store, "bsr", "jira", "T-1", &patch, 200).unwrap_err();
        assert!(err.contains("evidence"), "{err}");
        assert_eq!(
            http.calls.borrow().len(),
            1,
            "refused on the read alone: nothing is written"
        );
    }

    #[test]
    fn an_item_with_evidence_can_be_accepted() {
        let (store, http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([item_row("read", None)])),
            ]),
            reply(vec![ok(json!([]))]),
            reply(vec![ok(json!([item_row(
                "accepted",
                Some("csv rows: 100")
            )]))]),
        ]);
        let patch = ItemPatch {
            status: Some(ItemStatus::Accepted),
            evidence: Some("csv rows: 100".into()),
            ..ItemPatch::default()
        };
        let got = update_item(&store, "bsr", "jira", "T-1", &patch, 200).unwrap();
        assert_eq!(got.status, ItemStatus::Accepted);
        assert_eq!(got.evidence.as_deref(), Some("csv rows: 100"));
        assert_eq!(http.calls.borrow().len(), 3, "read, update, read back");
    }

    #[test]
    fn entering_waiting_evidence_clears_the_stored_evidence() {
        let (store, _http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([item_row("working", Some("old proof"))])),
            ]),
            reply(vec![ok(json!([]))]),
            reply(vec![ok(json!([item_row("waiting-evidence", None)]))]),
        ]);
        let patch = ItemPatch {
            status: Some(ItemStatus::WaitingEvidence),
            next_step: Some(Some("CSV truncated; ask for a resend".into())),
            ..ItemPatch::default()
        };
        let got = update_item(&store, "bsr", "jira", "T-1", &patch, 200).unwrap();
        assert_eq!(got.status, ItemStatus::WaitingEvidence);
        assert_eq!(got.evidence, None, "the old evidence does not carry over");
    }

    fn flagship(launcher: &str, program: Option<&str>, fresh: bool) -> FlagshipView {
        FlagshipView {
            host: "gpu".into(),
            session: "main".into(),
            launcher: Some(launcher.into()),
            actual_program: program.map(str::to_owned),
            actual_fresh: fresh,
            snapshot_age_secs: Some(60),
            snapshot_at: Some("2026-12-14T00:00:00Z".into()),
            notify: Some("aib:board:gpu".into()),
            enabled: Some(true),
        }
    }

    fn item(status: ItemStatus, source_ref: &str) -> CoordinatorItem {
        CoordinatorItem {
            squad: "bsr".into(),
            source: "jira".into(),
            source_ref: source_ref.into(),
            title: format!("title {source_ref}"),
            owner: "gpu/main".into(),
            status,
            next_step: Some("next".into()),
            due_at: None,
            evidence: None,
            last_seen_at: 100,
            created_at: 90,
            updated_at: 90,
        }
    }

    #[test]
    fn capability_table() {
        let backup = Some("aib:board:gpu");
        assert_eq!(
            wake_capability("claude", Some("claude"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(!capability_mismatch("claude", Some("claude"), true));
        assert_eq!(
            wake_capability("claude", Some("codex"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(capability_mismatch("claude", Some("codex"), true));
        assert_eq!(
            wake_capability("codex", Some("codex"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(!capability_mismatch("codex", Some("codex"), true));
        // the reverse mismatch: registered codex, a claude actually runs
        assert_eq!(
            wake_capability("codex", Some("claude"), backup, true),
            WakeCapability::BoardWake
        );
        assert!(capability_mismatch("codex", Some("claude"), true));
        // any other non-shell program against a known launcher is a mismatch too
        assert_eq!(
            wake_capability("claude", Some("vim"), backup, true),
            WakeCapability::NotifyOnly
        );
        assert!(capability_mismatch("claude", Some("vim"), true));
        // unknown actual, a shell, and a stale actual are all unconfirmed
        for (actual, fresh) in [
            (None, true),
            (Some("zsh"), true),
            (Some("codex"), false),
            (None, false),
        ] {
            assert_eq!(
                wake_capability("claude", actual, backup, fresh),
                WakeCapability::Unknown,
                "{actual:?} fresh={fresh}"
            );
            assert!(
                !capability_mismatch("claude", actual, fresh),
                "an unconfirmed actual is never called a mismatch: {actual:?}"
            );
        }
        // a wakeable mismatch still says so, naming the actual program; a
        // notify-only mismatch line names the backup standing in for the wake
        let line = describe_capability(
            WakeCapability::BoardWake,
            "claude",
            Some("codex"),
            backup,
            true,
        );
        assert!(line.contains("可喚醒"), "{line}");
        assert!(line.contains("不符"), "{line}");
        assert!(line.contains("codex"), "{line}");
        let line = describe_capability(
            WakeCapability::NotifyOnly,
            "claude",
            Some("vim"),
            backup,
            true,
        );
        assert!(line.contains("不符"), "{line}");
        assert!(line.contains("aib:board:gpu"), "{line}");
        assert_eq!(WakeCapability::BoardWake.as_str(), "board-wake");
        assert_eq!(WakeCapability::NotifyOnly.as_str(), "notify-only");
        assert_eq!(WakeCapability::Unknown.as_str(), "unknown");
    }

    #[test]
    fn show_flags_a_stale_actual_as_unconfirmed() {
        let view = flagship("claude", Some("codex"), false);
        let text = render_show("bsr", None, Some(&view), &[], &[], &[], None, false);
        assert!(text.contains("尚無法確認"), "{text}");
        assert!(text.contains("codex*"), "stale actual marked *: {text}");
        assert!(!text.contains("不符"), "never claimed a mismatch: {text}");
    }

    #[test]
    fn show_says_a_registered_claude_actually_running_codex_is_wakeable_but_mismatched() {
        let view = flagship("claude", Some("codex"), true);
        let text = render_show("bsr", None, Some(&view), &[], &[], &[], None, false);
        assert!(text.contains("可喚醒（board wake）"), "{text}");
        assert!(
            text.contains("不符"),
            "the registration is still wrong: {text}"
        );
        assert!(text.contains("codex"), "{text}");
        assert!(!text.contains("僅通知"), "no longer notify-only: {text}");
        let matching = flagship("codex", Some("codex"), true);
        let text = render_show("bsr", None, Some(&matching), &[], &[], &[], None, false);
        assert!(text.contains("可喚醒（board wake）"), "{text}");
        assert!(!text.contains("不符"), "{text}");
    }

    #[test]
    fn show_with_no_flagship_says_so_and_lists_members() {
        let members = vec![MemberView {
            host: "nuc".into(),
            session: "a".into(),
            enabled: Some(true),
        }];
        let text = render_show("bsr", None, None, &members, &[], &[], None, false);
        assert!(text.contains("此隊無旗艦"), "{text}");
        assert!(text.contains("nuc/a"), "{text}");
        assert!(text.contains("守則: 未設定"), "{text}");
    }

    #[test]
    fn show_with_coordinator_but_no_flagship() {
        let coordinator = Coordinator {
            squad: "bsr".into(),
            runbook_text: Some("the runbook".into()),
            runbook_hash: Some(runbook_hash("the runbook")),
            runbook_updated_at: Some(1_700_000_000),
            runbook_updated_by: Some("gpu".into()),
            backup: Some("aib:board:backup".into()),
            role: Some("coordinator".into()),
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            last_return_event_id: None,
            last_return_at: None,
            last_return_summary: None,
            last_return_summary_at: None,
            last_return_status: None,
        };
        let text = render_show("bsr", Some(&coordinator), None, &[], &[], &[], None, false);
        assert!(text.contains("此隊無旗艦"), "{text}");
        assert!(
            text.contains(coordinator.runbook_hash.as_deref().unwrap()),
            "{text}"
        );
        assert!(text.contains("aib:board:backup"), "{text}");
        assert!(
            !text.contains("the runbook\n\n"),
            "no full runbook without --full: {text}"
        );
        let full = render_show("bsr", Some(&coordinator), None, &[], &[], &[], None, true);
        assert!(full.contains("the runbook"), "{full}");
    }

    #[test]
    fn show_lists_open_items_and_only_counts_accepted() {
        let view = flagship("claude", Some("claude"), true);
        let items = vec![
            item(ItemStatus::Accepted, "T-done"),
            item(ItemStatus::Working, "T-open"),
            item(ItemStatus::WaitingEvidence, "T-wait"),
        ];
        let text = render_show("bsr", None, Some(&view), &[], &[], &items, None, false);
        assert!(text.contains("T-open"), "{text}");
        assert!(text.contains("T-wait"), "{text}");
        assert!(
            !text.contains("T-done\n"),
            "accepted items are not listed: {text}"
        );
        assert!(text.contains("accepted: 1"), "{text}");
        // a source with only an error is a failed query, never "no items"
        let sources = vec![SourceHealth {
            source: "jira".into(),
            last_ok_at: None,
            last_error_at: Some(1_700_000_100),
            last_error_kind: Some("login_expired".into()),
        }];
        let text = render_show("bsr", None, Some(&view), &[], &sources, &[], None, false);
        assert!(text.contains("查詢失敗"), "{text}");
        assert!(text.contains("login_expired"), "{text}");
    }

    #[test]
    fn show_keeps_a_failed_source_and_a_healthy_one_apart() {
        // acceptance case 5, at the presentation layer: one source only ever
        // failed (a query failure, never zero items) beside another whose
        // last read succeeded — each line stands on its own
        let view = flagship("claude", Some("claude"), true);
        let sources = vec![
            SourceHealth {
                source: "aib:claude-code".into(),
                last_ok_at: None,
                last_error_at: Some(1_700_000_100),
                last_error_kind: Some("unreachable".into()),
            },
            SourceHealth {
                source: "jira".into(),
                last_ok_at: Some(1_700_000_200),
                last_error_at: None,
                last_error_kind: None,
            },
        ];
        let text = render_show("bsr", None, Some(&view), &[], &sources, &[], None, false);
        let failed = text
            .lines()
            .find(|line| line.contains("aib:claude-code"))
            .expect("the failed source is shown");
        assert!(failed.contains("查詢失敗"), "{failed}");
        assert!(failed.contains("kind=unreachable"), "{failed}");
        assert!(failed.contains("無最後成功"), "{failed}");
        let healthy = text
            .lines()
            .find(|line| line.contains("jira"))
            .expect("the healthy source is shown");
        assert!(!healthy.contains("查詢失敗"), "{healthy}");
        assert!(healthy.contains("最後成功"), "{healthy}");
    }

    #[test]
    fn show_warns_when_the_flagship_launcher_codex_is_not_logged_in() {
        let view = flagship("codex", Some("codex"), true);
        let tools = crate::fleet_tools::Tools {
            codex: Some(crate::fleet_tools::ToolInfo {
                version: Some("codex-cli 1".into()),
                path: None,
                logged_in: Some(false),
                login_expires_at: None,
                login_probe: None,
            }),
            turso: None,
            wrangler: None,
            cort: None,
            agy: None,
        };
        let text = render_show("bsr", None, Some(&view), &[], &[], &[], Some(&tools), false);
        assert!(text.contains("codex"), "{text}");
        assert!(text.contains("登入"), "the login warning stands: {text}");
        let logged_in = crate::fleet_tools::Tools {
            codex: Some(crate::fleet_tools::ToolInfo {
                version: Some("codex-cli 1".into()),
                path: None,
                logged_in: Some(true),
                login_expires_at: None,
                login_probe: None,
            }),
            ..tools
        };
        let text = render_show(
            "bsr",
            None,
            Some(&view),
            &[],
            &[],
            &[],
            Some(&logged_in),
            false,
        );
        assert!(!text.contains("⚠️"), "logged in: no warning: {text}");
    }

    #[test]
    fn show_json_carries_the_capability_contract() {
        let view = flagship("claude", Some("codex"), true);
        let coordinator = Coordinator {
            squad: "bsr".into(),
            runbook_text: Some("the runbook".into()),
            runbook_hash: Some(runbook_hash("the runbook")),
            runbook_updated_at: Some(1_700_000_000),
            runbook_updated_by: Some("gpu".into()),
            backup: None,
            role: None,
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            last_return_event_id: None,
            last_return_at: None,
            last_return_summary: None,
            last_return_summary_at: None,
            last_return_status: None,
        };
        let items = vec![item(ItemStatus::Working, "T-open")];
        let v = render_show_json(
            "bsr",
            Some(&coordinator),
            Some(&view),
            &[],
            &[],
            &items,
            None,
            false,
        );
        assert_eq!(v["squad"], "bsr");
        assert_eq!(v["wake_capability"], "board-wake");
        assert_eq!(v["mismatch"], true);
        assert_eq!(v["flagship"]["wake_capability"], "board-wake");
        assert_eq!(v["flagship"]["actual_program"], "codex");
        assert_eq!(v["flagship"]["launcher"], "claude");
        assert!(
            v["runbook"].get("runbook_text").is_none(),
            "no runbook text without --full: {v}"
        );
        let full = render_show_json(
            "bsr",
            Some(&coordinator),
            Some(&view),
            &[],
            &[],
            &items,
            None,
            true,
        );
        assert_eq!(full["runbook"]["runbook_text"], "the runbook");
        assert_eq!(full["accepted_count"], 0);
        assert_eq!(full["items"].as_array().unwrap().len(), 1);
    }

    fn pragma_reply(with_return_columns: bool) -> Value {
        let mut names = vec![
            "squad",
            "runbook_text",
            "runbook_hash",
            "runbook_updated_at",
            "runbook_updated_by",
            "backup",
            "role",
            "created_at",
            "updated_at",
        ];
        if with_return_columns {
            names.extend(RETURN_COLUMNS.iter().map(|(n, _)| *n));
        }
        let rows: Vec<Value> = names.iter().map(|n| json!([text(n)])).collect();
        reply(vec![ok(json!([])), ok(Value::Array(rows))])
    }

    fn return_row(status: &str) -> Value {
        json!([
            text("1700000000"),
            int(1_700_000_000),
            text("監督回來摘要"),
            int(1_700_000_100),
            text(status)
        ])
    }

    #[test]
    fn ensure_return_columns_adds_only_the_missing_ones_idempotently() {
        // an old table (no return columns): each missing column gets its ALTER
        let (store, http) = queue_store(vec![
            pragma_reply(false),
            reply(vec![ok(json!([]))]),
            reply(vec![ok(json!([]))]),
            reply(vec![ok(json!([]))]),
            reply(vec![ok(json!([]))]),
            reply(vec![ok(json!([]))]),
        ]);
        ensure_return_columns(&store).unwrap();
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 6, "pragma read, then one ALTER per column");
        for (i, (column, _)) in RETURN_COLUMNS.iter().enumerate() {
            let sql = sqls(&calls[i + 1]);
            assert!(
                sql[0].contains(&format!(
                    "ALTER TABLE claudecat_fleet_coordinators ADD COLUMN {column}"
                )),
                "{sql:?}"
            );
        }
        // a table already carrying them (a fresh CREATE): no ALTER at all
        let (store, http) = queue_store(vec![pragma_reply(true)]);
        ensure_return_columns(&store).unwrap();
        assert_eq!(http.calls.borrow().len(), 1);
    }

    #[test]
    fn return_state_round_trips_and_status_marks_only_its_event() {
        let state = ReturnState {
            event_id: "1700000000".into(),
            event_at: 1_700_000_000,
            summary: "監督回來摘要".into(),
            summary_at: 1_700_000_100,
            status: RETURN_PENDING.into(),
        };
        let (store, http) = queue_store(vec![
            pragma_reply(true),
            reply(vec![ok(json!([]))]),
            pragma_reply(true),
            reply(vec![
                ok(json!([])),
                ok(json!([return_row(RETURN_DELIVERED)])),
            ]),
            pragma_reply(true),
            reply(vec![ok_affected(1)]),
        ]);
        record_return_state(&store, "bsr", &state, 1_700_000_100).unwrap();
        let got = get_return_state(&store, "bsr").unwrap().expect("a state");
        assert_eq!(got.status, RETURN_DELIVERED);
        assert_eq!(got.event_id, "1700000000");
        assert!(mark_return_status(&store, "bsr", "1700000000", RETURN_ACKED, 200).unwrap());
        let calls = http.calls.borrow();
        let upsert = sqls(&calls[1]);
        assert!(
            upsert[0].contains("last_return_event_id"),
            "the return upsert names the new columns: {upsert:?}"
        );
        let update = sqls(&calls[5]);
        assert!(
            update[0].contains("last_return_event_id = ?"),
            "a status mark is scoped to its event: {update:?}"
        );
    }

    #[test]
    fn show_carries_the_supervisor_return_block_in_all_three_states() {
        let view = flagship("claude", Some("claude"), true);
        let mut coordinator = Coordinator {
            squad: "bsr".into(),
            runbook_text: None,
            runbook_hash: None,
            runbook_updated_at: None,
            runbook_updated_by: None,
            backup: None,
            role: None,
            created_at: 1,
            updated_at: 1,
            last_return_event_id: Some("1700000000".into()),
            last_return_at: Some(1_700_000_000),
            last_return_summary: Some("監督回來摘要正文".into()),
            last_return_summary_at: Some(1_700_000_100),
            last_return_status: Some(RETURN_PENDING.into()),
        };
        for status in [RETURN_PENDING, RETURN_DELIVERED, RETURN_ACKED] {
            coordinator.last_return_status = Some(status.into());
            let text = render_show(
                "bsr",
                Some(&coordinator),
                Some(&view),
                &[],
                &[],
                &[],
                None,
                false,
            );
            assert!(text.contains("監督回來:"), "{text}");
            assert!(text.contains(&format!("狀態: {status}")), "{text}");
            assert!(text.contains("監督回來摘要正文"), "{text}");
            let v = render_show_json(
                "bsr",
                Some(&coordinator),
                Some(&view),
                &[],
                &[],
                &[],
                None,
                false,
            );
            assert_eq!(v["return"]["status"], status);
            assert_eq!(v["return"]["event_id"], "1700000000");
        }
        coordinator.last_return_event_id = None;
        let text = render_show(
            "bsr",
            Some(&coordinator),
            Some(&view),
            &[],
            &[],
            &[],
            None,
            false,
        );
        assert!(text.contains("（無回來事件摘要）"), "{text}");
    }

    fn ok_affected(n: u64) -> Value {
        json!({"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[],"affected_row_count":n}}})
    }

    fn squad_row(host: &str, session: &str, flagship: bool, enabled: bool) -> Value {
        json!([
            text(host),
            text(session),
            text("bsr"),
            int(i64::from(u8::from(flagship))),
            int(i64::from(u8::from(enabled)))
        ])
    }

    #[test]
    fn transfer_swaps_flagship_and_reassigns_open_items_only() {
        let (store, http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([
                    squad_row("gpu", "main", true, true),
                    squad_row("nuc", "alt", false, true)
                ])),
            ]),
            reply(vec![ok_affected(1), ok_affected(1)]),
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok_affected(2),
            ]),
        ]);
        let report = transfer(&store, "bsr", "nuc", "alt", 300).unwrap();
        assert_eq!(report.from.as_deref(), Some("gpu/main"));
        assert_eq!(report.to, "nuc/alt");
        assert_eq!(report.reassigned, 2);
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 3, "read squad, swap flagship, reassign");
        let swap = sqls(&calls[1]);
        assert!(swap[0].contains("flagship = 0"), "cleared first: {swap:?}");
        assert!(swap[1].contains("flagship = 1"), "then set: {swap:?}");
        assert!(
            !swap
                .iter()
                .any(|s| s.contains("INSERT INTO claudecat_fleet_sessions_v2")),
            "surgical updates only, no whole-row upsert: {swap:?}"
        );
        let reassign = sqls(&calls[2]);
        assert!(
            reassign.iter().any(|s| s.contains("status != 'accepted'")),
            "accepted items are never reassigned: {reassign:?}"
        );
    }

    #[test]
    fn transfer_rerun_is_a_noop() {
        // the target already is the flagship and nothing open is owned elsewhere:
        // the swap writes the same values and the reassign moves nothing
        let (store, http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([
                    squad_row("gpu", "main", false, true),
                    squad_row("nuc", "alt", true, true)
                ])),
            ]),
            reply(vec![ok_affected(0), ok_affected(1)]),
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok_affected(0),
            ]),
        ]);
        let report = transfer(&store, "bsr", "nuc", "alt", 300).unwrap();
        assert_eq!(report.from, None, "already the flagship");
        assert_eq!(report.reassigned, 0);
        assert_eq!(http.calls.borrow().len(), 3);
    }

    #[test]
    fn append_receipt_returns_the_stored_next_step_not_the_callers() {
        // the coordinator moved next_step while the worker ran: the CASE in the
        // append keeps it, and the read-back hands that stored value back
        let mut stored = item_row("working", Some("worker done exit=0 at=1 pid=2"));
        stored[6] = text("coordinator changed next");
        let (store, _http) = queue_store(vec![
            reply(vec![ok(json!([]))]),
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([stored])),
            ]),
        ]);
        let item = sample_item();
        let got = append_receipt(
            &store,
            &item,
            "worker done exit=0 at=1 pid=2",
            "caller next",
            200,
        )
        .unwrap();
        assert_eq!(got.as_deref(), Some("coordinator changed next"));
    }

    #[test]
    fn append_receipt_errors_when_the_receipt_cannot_be_read_back() {
        // no row comes back: the receipt is not confirmed, so no next step is
        // handed back as if it were synced
        let (store, _http) = queue_store(vec![
            reply(vec![ok(json!([]))]),
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
            ]),
        ]);
        let item = sample_item();
        let err = append_receipt(
            &store,
            &item,
            "worker done exit=0 at=1 pid=2",
            "caller next",
            200,
        )
        .unwrap_err();
        assert!(err.contains("receipt not confirmed"), "{err}");
    }

    #[test]
    fn update_item_cas_refuses_when_evidence_moved_concurrently() {
        // evidence moved between the read and the write (a receipt append):
        // the CAS matches nothing and the update must not pretend it stored
        let (store, http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([item_row("working", Some("old proof"))])),
            ]),
            reply(vec![ok_affected(0)]),
        ]);
        let patch = ItemPatch {
            title: Some("new title".into()),
            ..ItemPatch::default()
        };
        let err = update_item(&store, "bsr", "jira", "T-1", &patch, 200).unwrap_err();
        assert!(err.contains("evidence"), "{err}");
        let calls = http.calls.borrow();
        assert_eq!(calls.len(), 2, "read, then the refused CAS update");
        let sent = sqls(&calls[1]);
        assert!(
            sent[0].contains("evidence IS ?"),
            "evidence is compared against the snapshot: {sent:?}"
        );
        assert!(
            sent[0].contains("CASE WHEN evidence IS ?"),
            "evidence only moves off the snapshot: {sent:?}"
        );
    }

    #[test]
    fn update_item_errors_when_the_readback_evidence_is_not_what_it_stored() {
        // the write landed but the read-back carries a concurrent receipt on
        // top: reporting the snapshot as stored would wash that receipt away
        let (store, _http) = queue_store(vec![
            reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([item_row("working", Some("old proof"))])),
            ]),
            reply(vec![ok_affected(1)]),
            reply(vec![ok(json!([item_row(
                "working",
                Some("old proof\nconcurrent receipt")
            )]))]),
        ]);
        let patch = ItemPatch {
            title: Some("new title".into()),
            ..ItemPatch::default()
        };
        let err = update_item(&store, "bsr", "jira", "T-1", &patch, 200).unwrap_err();
        assert!(err.contains("evidence"), "{err}");
    }

    #[test]
    fn transfer_to_a_row_outside_the_squad_or_disabled_is_refused_and_changes_nothing() {
        for (rows, why) in [
            (json!([squad_row("gpu", "main", true, true)]), "outside"),
            (
                json!([
                    squad_row("gpu", "main", true, true),
                    squad_row("nuc", "alt", false, false)
                ]),
                "disabled",
            ),
        ] {
            let (store, http) = queue_store(vec![reply(vec![
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(json!([])),
                ok(rows),
            ])]);
            let err = transfer(&store, "bsr", "nuc", "alt", 300).unwrap_err();
            assert!(err.contains("nuc/alt"), "{why}: {err}");
            assert_eq!(
                http.calls.borrow().len(),
                1,
                "{why}: refused on the read, nothing written"
            );
        }
    }
}
