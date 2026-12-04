//! WorkItem reads through the fields the schema marks as alternate keys.
//!
//! `lastcorp/WorkItem` marks two fields (see `lastdb-app.json`, `field_keys`):
//!
//! - `finished` (Boolean), `alternate_key` ordered by `owner_agent`: open items are the
//!   records under value `false`, ordered by owner, then by item id (the primary key).
//! - `finished_at` (DateTime or null), `sorted` largest first: every finished item, newest
//!   first. An open item has no `finished_at`, so it has no entry there.
//!
//! The app computes no key value. It writes the two fields on every WorkItem create and
//! replace (`complete_work_fields`, called by `LastDbClient`, so no writer
//! can leave them out); LastDB computes the entries from the record in the write's transaction.
//! A WorkItem written before these fields existed has no entry under either key until the
//! record is written again.
//!
//! A read through a key that is still filling is sent again by the crate (`lastdb.rs`).
//!
//! WorkerRun records are read by key, batched, for the items a caller holds.
//!
//! This file, `lastdb.rs` and `read_gate.rs` are the only places that may read the whole
//! WorkItem or WorkerRun schema; the Stage 4 read gate enforces that.

use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_WORKER_RUN, SCHEMA_WORK_ITEM};
use crate::time_util::{format_rfc3339_secs, parse_rfc3339_secs};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// The marked field whose value `false` holds the open items.
const FINISHED: &str = "finished";
/// The sorted field that lists the finished items, newest first.
const FINISHED_AT: &str = "finished_at";
/// Hash of the open items under `finished` (a Boolean's value as text).
const OPEN: &str = "false";

/// Records per range page.
const RANGE_PAGE: usize = 1000;

/// True for the finished statuses.
pub fn is_finished(status: &str) -> bool {
    matches!(status, "completed" | "rejected")
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `(finished, finished_at)` of a WorkItem record: `finished_at` is the record's `updated_at`
/// (`created_at` when that is empty, the epoch when neither parses) while finished, else null.
fn finished_fields(record: &Value) -> (bool, Value) {
    if !is_finished(str_field(record, "work_status")) {
        return (false, Value::Null);
    }
    let secs = parse_rfc3339_secs(str_field(record, "updated_at"))
        .or_else(|| parse_rfc3339_secs(str_field(record, "created_at")))
        .unwrap_or(0);
    (true, json!(format_rfc3339_secs(secs)))
}

/// Called by `LastDbClient` for every record it creates or replaces: a WorkItem carries its
/// current `finished` and `finished_at`.
pub fn complete_work_fields(schema: &str, record: &mut Value) {
    if schema != SCHEMA_WORK_ITEM || !record.is_object() {
        return;
    }
    let (finished, finished_at) = finished_fields(record);
    record["finished"] = json!(finished);
    record["finished_at"] = finished_at;
}

// ---------------------------------------------------------------------------------------
// Readers
// ---------------------------------------------------------------------------------------

/// Every open item (through `finished`, hash `false`), optionally of one owner (prefix
/// `[<owner>]`), in order: owner, then item id.
async fn open_all(
    db: &LastDbClient,
    owner: Option<&str>,
) -> Result<Vec<StoredRecord>, LastDbError> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = db
            .read_range_page(
                SCHEMA_WORK_ITEM,
                OPEN,
                owner,
                Some(FINISHED),
                cursor.as_deref(),
                RANGE_PAGE,
            )
            .await?;
        out.extend(page.records);
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    Ok(out)
}

/// Finished items through the sorted field `finished_at`, newest first, at most `limit`.
async fn finished_all(
    db: &LastDbClient,
    limit: Option<usize>,
) -> Result<Vec<StoredRecord>, LastDbError> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let want = limit
            .map(|l| l.saturating_sub(out.len()))
            .unwrap_or(RANGE_PAGE);
        if want == 0 {
            break;
        }
        let page = db
            .read_sorted_page(
                SCHEMA_WORK_ITEM,
                FINISHED_AT,
                cursor.as_deref(),
                want.min(RANGE_PAGE),
            )
            .await?;
        out.extend(page.records);
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    Ok(out)
}

/// Open WorkItems (any status other than completed/rejected).
pub async fn open_items(db: &LastDbClient) -> Result<Vec<StoredRecord>, LastDbError> {
    open_all(db, None).await
}

/// Open WorkItems owned by `owner`.
pub async fn owner_open_items(
    db: &LastDbClient,
    owner: &str,
) -> Result<Vec<StoredRecord>, LastDbError> {
    open_all(db, Some(owner)).await
}

/// Finished WorkItems (completed or rejected), newest first, at most `limit` (all with None).
pub async fn done_items(
    db: &LastDbClient,
    limit: Option<usize>,
) -> Result<Vec<StoredRecord>, LastDbError> {
    finished_all(db, limit).await
}

/// Every WorkItem: open items, then finished items newest first. For pages and reports that
/// show every item (the Work list, the shipped history, rollups that count finished items
/// per owner and status); a loop wants `open_items` or `owner_open_items` instead.
pub async fn all_items(db: &LastDbClient) -> Result<Vec<StoredRecord>, LastDbError> {
    let (open, done) = tokio::join!(open_all(db, None), finished_all(db, None));
    // An item that moved from open to finished between the two reads appears once.
    let mut seen = HashSet::new();
    let mut out = open?;
    out.retain(|w| seen.insert(w.key.hash.clone()));
    out.extend(
        done?
            .into_iter()
            .filter(|w| seen.insert(w.key.hash.clone())),
    );
    Ok(out)
}

/// WorkerRun records for the given item ids, by key in one batched read, keyed by item id.
pub async fn worker_runs_for(
    db: &LastDbClient,
    item_ids: &[&str],
) -> Result<HashMap<String, StoredRecord>, LastDbError> {
    let mut seen = HashSet::new();
    let ids: Vec<&str> = item_ids
        .iter()
        .copied()
        .filter(|id| !id.is_empty() && seen.insert(*id))
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let keys: Vec<(&str, &str, Option<&str>)> = ids
        .iter()
        .map(|id| (SCHEMA_WORKER_RUN, *id, None))
        .collect();
    let runs = db.read_keys(&keys).await?;
    Ok(ids
        .into_iter()
        .zip(runs)
        .filter_map(|(id, run)| run.map(|r| (id.to_string(), r)))
        .collect())
}

/// The item id of a WorkItem record (its `item_id` field, else its primary key).
pub fn item_id(w: &StoredRecord) -> &str {
    w.record
        .get("item_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&w.key.hash)
}
