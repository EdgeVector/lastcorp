//! WorkItem reads by state through the `by_state` alternate key, and the one-time fill.
//!
//! Decision `decision-2026-11-28-lastdb-allows-adding-alternate-keys`: the existing
//! `LastCorporation/WorkItem` schema gains the alternate key `by_state` (hash_range, String).
//!
//! - Open items (any status other than completed/rejected): hash `open`,
//!   range `<owner_agent>#<item_id>`.
//! - Finished items (completed or rejected): hash `done`,
//!   range `<inverted updated_at ms>#<owner_agent>#<item_id>`, so a range read returns the
//!   newest first (the same inverted form ActionLedger uses).
//!
//! Every WorkItem create/replace gets its `by_state` coordinates from `by_state_alternate`;
//! `LastDbClient::write_mutations` applies it to each WorkItem mutation, so no writer can
//! leave it out.
//!
//! LastDB does not fill a new alternate key for existing records. Readers use `by_state`
//! only after `last-corp work-index fill` has rewritten every WorkItem and checked that the
//! keys under `open` plus the keys under `done` equal all primary keys, with none missing or
//! duplicated. The fill records that result in the AgentDoc `SYSTEM/work-by-state`. Until
//! then the readers below read the whole schema and filter, as before.
//!
//! WorkerRun records are read by key, batched, for the items a caller holds.
//!
//! This file, `lastdb.rs` and `read_gate.rs` are the only places that may read the whole
//! WorkItem or WorkerRun schema; the Stage 4 read gate enforces that.

use crate::lastdb::{KeyObj, LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_WORKER_RUN, SCHEMA_WORK_ITEM};
use crate::time_util::{inv_ts_range_key, now_rfc3339, parse_rfc3339_secs};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const BY_STATE: &str = "by_state";
pub const OPEN: &str = "open";
pub const DONE: &str = "done";

/// Records per range page.
const RANGE_PAGE: usize = 1000;
/// Mutations per fill write.
const FILL_BATCH: usize = 32;
/// The AgentDoc that records a passed fill check.
const READY_OWNER: &str = "SYSTEM";
const READY_SLUG: &str = "work-by-state";
/// While the fill is not recorded, look for it at most this often.
const READY_RECHECK: Duration = Duration::from_secs(30);

/// True for the finished statuses that live under hash `done`.
pub fn is_finished(status: &str) -> bool {
    matches!(status, "completed" | "rejected")
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The `by_state` coordinates (hash, range) of a WorkItem record at primary key `item_key`.
pub fn by_state_coords(item_key: &str, record: &Value) -> (&'static str, String) {
    let owner = str_field(record, "owner_agent");
    if is_finished(str_field(record, "work_status")) {
        let ts = parse_rfc3339_secs(str_field(record, "updated_at"))
            .or_else(|| parse_rfc3339_secs(str_field(record, "created_at")))
            .unwrap_or(0);
        (DONE, inv_ts_range_key(ts * 1000, &format!("{}#{}", owner, item_key)))
    } else {
        (OPEN, format!("{}#{}", owner, item_key))
    }
}

/// `{"by_state": {"hash": ..., "range": ...}}` for a WorkItem record.
pub fn by_state_alternate(item_key: &str, record: &Value) -> Value {
    let (hash, range) = by_state_coords(item_key, record);
    json!({ "hash": hash, "range": range })
}

/// Called by `LastDbClient::write_mutations` for every write: each WorkItem create or
/// replace carries its current `by_state` coordinates.
pub fn complete_alternates(mutations: &mut [Value]) {
    for m in mutations.iter_mut() {
        if m.get("schema").and_then(Value::as_str) != Some(SCHEMA_WORK_ITEM) {
            continue;
        }
        if !matches!(m.get("op").and_then(Value::as_str), Some("create" | "replace")) {
            continue;
        }
        let Some(key) = m.pointer("/key/hash").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let alt = match m.get("record") {
            Some(record) => by_state_alternate(&key, record),
            None => continue,
        };
        if !m.get("alternates").map(Value::is_object).unwrap_or(false) {
            m["alternates"] = json!({});
        }
        m["alternates"][BY_STATE] = alt;
    }
}

// ---------------------------------------------------------------------------------------
// Ready flag
// ---------------------------------------------------------------------------------------

static READY: AtomicBool = AtomicBool::new(false);
static READY_CHECKED: Mutex<Option<Instant>> = Mutex::new(None);

/// True once the fill check passed (AgentDoc `SYSTEM/work-by-state` says `status: ready`).
/// Latches true; while false it reads that one doc at most every `READY_RECHECK`.
pub async fn ready(db: &LastDbClient) -> bool {
    if READY.load(Ordering::Relaxed) {
        return true;
    }
    {
        let mut last = READY_CHECKED.lock().unwrap_or_else(|e| e.into_inner());
        if last.map(|t| t.elapsed() < READY_RECHECK).unwrap_or(false) {
            return false;
        }
        *last = Some(Instant::now());
    }
    let doc = db
        .read_one(SCHEMA_AGENT_DOC, READY_OWNER, Some(READY_SLUG))
        .await
        .ok()
        .flatten();
    let ok = doc
        .as_ref()
        .map(|d| str_field(&d.record, "body_markdown").lines().any(|l| l.trim() == "status: ready"))
        .unwrap_or(false);
    if ok {
        READY.store(true, Ordering::Relaxed);
    }
    ok
}

// ---------------------------------------------------------------------------------------
// Readers
// ---------------------------------------------------------------------------------------

/// Every record under one `by_state` hash (optionally with a range prefix), in range order.
async fn range_all(
    db: &LastDbClient,
    hash: &str,
    prefix: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<StoredRecord>, LastDbError> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let want = limit.map(|l| l.saturating_sub(out.len())).unwrap_or(RANGE_PAGE);
        if want == 0 {
            break;
        }
        let page = db
            .read_range_page(
                SCHEMA_WORK_ITEM,
                hash,
                prefix,
                Some(BY_STATE),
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

fn sort_newest_first(items: &mut [StoredRecord]) {
    items.sort_by(|a, b| str_field(&b.record, "updated_at").cmp(str_field(&a.record, "updated_at")));
}

/// Open WorkItems (any status other than completed/rejected).
pub async fn open_items(db: &LastDbClient) -> Result<Vec<StoredRecord>, LastDbError> {
    if ready(db).await {
        return range_all(db, OPEN, None, None).await;
    }
    Ok(db
        .read_all_in_schema(SCHEMA_WORK_ITEM)
        .await?
        .into_iter()
        .filter(|w| !is_finished(str_field(&w.record, "work_status")))
        .collect())
}

/// Open WorkItems owned by `owner` (range prefix `<owner>#` under `open`).
pub async fn owner_open_items(db: &LastDbClient, owner: &str) -> Result<Vec<StoredRecord>, LastDbError> {
    if ready(db).await {
        return range_all(db, OPEN, Some(&format!("{}#", owner)), None).await;
    }
    Ok(db
        .read_all_in_schema(SCHEMA_WORK_ITEM)
        .await?
        .into_iter()
        .filter(|w| {
            !is_finished(str_field(&w.record, "work_status")) && str_field(&w.record, "owner_agent") == owner
        })
        .collect())
}

/// Finished WorkItems (completed or rejected), newest first, at most `limit` (all with None).
pub async fn done_items(db: &LastDbClient, limit: Option<usize>) -> Result<Vec<StoredRecord>, LastDbError> {
    if ready(db).await {
        return range_all(db, DONE, None, limit).await;
    }
    let mut done: Vec<StoredRecord> = db
        .read_all_in_schema(SCHEMA_WORK_ITEM)
        .await?
        .into_iter()
        .filter(|w| is_finished(str_field(&w.record, "work_status")))
        .collect();
    sort_newest_first(&mut done);
    if let Some(l) = limit {
        done.truncate(l);
    }
    Ok(done)
}

/// Every WorkItem: open items, then finished items newest first. For pages and reports that
/// show every item (the Work list, the shipped history, rollups that count finished items
/// per owner and status); a loop wants `open_items` or `owner_open_items` instead.
pub async fn all_items(db: &LastDbClient) -> Result<Vec<StoredRecord>, LastDbError> {
    if ready(db).await {
        let (open, done) = tokio::join!(range_all(db, OPEN, None, None), range_all(db, DONE, None, None));
        // An item that moved from open to done between the two reads appears once.
        let mut seen = HashSet::new();
        let mut out = open?;
        out.retain(|w| seen.insert(w.key.hash.clone()));
        out.extend(done?.into_iter().filter(|w| seen.insert(w.key.hash.clone())));
        return Ok(out);
    }
    db.read_all_in_schema(SCHEMA_WORK_ITEM).await
}

/// WorkerRun records for the given item ids, by key in one batched read, keyed by item id.
pub async fn worker_runs_for(
    db: &LastDbClient,
    item_ids: &[&str],
) -> Result<HashMap<String, StoredRecord>, LastDbError> {
    let mut seen = HashSet::new();
    let ids: Vec<&str> = item_ids.iter().copied().filter(|id| !id.is_empty() && seen.insert(*id)).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let keys: Vec<(&str, &str, Option<&str>)> = ids.iter().map(|id| (SCHEMA_WORKER_RUN, *id, None)).collect();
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

// ---------------------------------------------------------------------------------------
// One-time fill (CLI: `last-corp work-index fill`)
// ---------------------------------------------------------------------------------------

/// Rewrite every WorkItem unchanged with its `by_state` entry, then check membership.
/// Records the result in AgentDoc `SYSTEM/work-by-state` only when the check passes.
pub async fn fill(db: &LastDbClient) -> Result<bool, LastDbError> {
    let keys = db.list_all_keys(SCHEMA_WORK_ITEM).await?;
    println!("WorkItem primary keys: {}", keys.len());

    let mut rewritten = 0usize;
    let mut gone = 0usize;
    for chunk in keys.chunks(FILL_BATCH) {
        let mut pending: Vec<&KeyObj> = chunk.iter().collect();
        let mut attempt = 0;
        while !pending.is_empty() {
            attempt += 1;
            let wanted: Vec<(&str, &str, Option<&str>)> =
                pending.iter().map(|k| (SCHEMA_WORK_ITEM, k.hash.as_str(), k.range.as_deref())).collect();
            let current = db.read_keys(&wanted).await?;
            let mut mutations = Vec::new();
            let mut held = Vec::new();
            for (k, rec) in pending.iter().zip(current) {
                let Some(rec) = rec else {
                    gone += 1;
                    continue;
                };
                let mut key = json!({ "hash": k.hash });
                if let Some(r) = &k.range {
                    key["range"] = json!(r);
                }
                mutations.push(json!({
                    "schema": SCHEMA_WORK_ITEM,
                    "op": "replace",
                    "key": key,
                    "revision": rec.revision,
                    "record": rec.record,
                    "alternates": { BY_STATE: by_state_alternate(&k.hash, &rec.record) },
                }));
                held.push(*k);
            }
            if mutations.is_empty() {
                break;
            }
            match db.write_mutations(mutations).await {
                Ok(reply) => {
                    rewritten += reply.written;
                    break;
                }
                Err(e) if (e.status == 409 || e.code == "conflict") && attempt < 6 => {
                    // A record moved since the read: read this batch again at its new revision.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    pending = held;
                }
                Err(e) => return Err(e),
            }
        }
    }
    println!("rewritten: {}  deleted while filling: {}", rewritten, gone);

    // Membership check. Writers keep running, so an item can move from open to done between
    // two listings; check up to three times.
    let mut last_report = String::new();
    for check in 1..=3 {
        let (all, open, done) = tokio::join!(
            db.list_all_keys(SCHEMA_WORK_ITEM),
            db.list_range_keys(SCHEMA_WORK_ITEM, OPEN, Some(BY_STATE)),
            db.list_range_keys(SCHEMA_WORK_ITEM, DONE, Some(BY_STATE)),
        );
        let (all, open, done) = (all?, open?, done?);
        let all_set: HashSet<&str> = all.iter().map(|k| k.hash.as_str()).collect();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut duplicated: Vec<&str> = Vec::new();
        for k in open.iter().chain(done.iter()) {
            if !seen.insert(k.hash.as_str()) {
                duplicated.push(k.hash.as_str());
            }
        }
        let missing: Vec<&str> = all_set.iter().copied().filter(|k| !seen.contains(k)).collect();
        let extra: Vec<&str> = seen.iter().copied().filter(|k| !all_set.contains(k)).collect();
        last_report = format!(
            "check {}: primary keys {} | open {} | done {} | open+done {} | missing {} | duplicated {} | extra {}",
            check,
            all.len(),
            open.len(),
            done.len(),
            open.len() + done.len(),
            missing.len(),
            duplicated.len(),
            extra.len()
        );
        println!("{}", last_report);
        if missing.is_empty() && duplicated.is_empty() && extra.is_empty() && all.len() == open.len() + done.len() {
            let body = format!(
                "status: ready\nchecked_at: {}\nprimary_keys: {}\nopen: {}\ndone: {}\nrewritten: {}\n",
                now_rfc3339(),
                all.len(),
                open.len(),
                done.len(),
                rewritten
            );
            let now = now_rfc3339();
            db.upsert_with(SCHEMA_AGENT_DOC, READY_OWNER, Some(READY_SLUG), |_| {
                (
                    json!({
                        "owner_id": READY_OWNER,
                        "doc_slug": READY_SLUG,
                        "title": "WorkItem by_state fill check",
                        "doc_kind": "runbook",
                        "body_markdown": body,
                        "updated_by_agent": "work-index-fill",
                        "updated_at": now,
                    }),
                    None,
                )
            })
            .await?;
            println!("PASS: readers switch to by_state (recorded in AgentDoc {}/{}).", READY_OWNER, READY_SLUG);
            return Ok(true);
        }
        for (label, list) in [("missing", &missing), ("duplicated", &duplicated), ("extra", &extra)] {
            if !list.is_empty() {
                let sample: Vec<&str> = list.iter().take(20).copied().collect();
                println!("  {} (first {}): {}", label, sample.len(), sample.join(", "));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    println!("FAIL: membership does not match; readers stay on whole-schema reads. {}", last_report);
    Ok(false)
}

/// Print the current membership counts without writing anything.
pub async fn status(db: &LastDbClient) -> Result<(), LastDbError> {
    let (all, open, done, doc) = tokio::join!(
        db.list_all_keys(SCHEMA_WORK_ITEM),
        db.list_range_keys(SCHEMA_WORK_ITEM, OPEN, Some(BY_STATE)),
        db.list_range_keys(SCHEMA_WORK_ITEM, DONE, Some(BY_STATE)),
        db.read_one(SCHEMA_AGENT_DOC, READY_OWNER, Some(READY_SLUG)),
    );
    println!(
        "primary keys {} | open {} | done {}",
        all?.len(),
        open?.len(),
        done?.len()
    );
    match doc? {
        Some(d) => println!("{}", str_field(&d.record, "body_markdown")),
        None => println!("no fill recorded (readers use whole-schema reads)"),
    }
    Ok(())
}
