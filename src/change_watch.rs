//! Dashboard change detection: counters only, no records.
//!
//! last-corp keeps no copy of LastDB records (Tom, 2026-11-28,
//! `decision-2026-11-28-last-corp-keeps-no-copy-of-lastdb-records`). LastDB's warm set is the
//! only cache; every read goes to LastDB by key or by range, batched (see `lastdb.rs`).
//!
//! What this module keeps:
//! - One shared `/v1/x/changes` poll for the dashboard. `/api/changes` callers (every browser
//!   tab) reuse a poll that started within `POLL_REUSE` and after last-corp's own latest write
//!   returned, so all tabs together cause at most one upstream poll per `POLL_REUSE`.
//! - Per-schema and per-(schema, primary hash) counts of the changes that poll saw. A changes
//!   list restart, a gap, or a poll that cannot catch up bumps `epoch`, which changes every
//!   version.
//! - Per dashboard page, the schemas and hashes its latest load read. Dashboard GET handlers
//!   run inside `READ_CTX` (set by the web layer); every read in `lastdb.rs` records its
//!   dependency there. A page's version is the sum of its dependencies' counters, so a tab
//!   reloads a page only when data that page shows was written.

use crate::lastdb::{KeyObj, LastDbClient, LastDbError};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// What one dashboard read depended on: a whole schema, or one primary hash of a schema.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReadDep {
    Schema(String),
    Hash(String, String),
}

/// The read context of one dashboard request: the set that collects what it read.
#[derive(Clone, Default)]
pub struct ReadCtx {
    pub deps: Arc<std::sync::Mutex<HashSet<ReadDep>>>,
}

tokio::task_local! {
    /// Set by the web layer around dashboard GET handlers; absent in agent loops.
    pub static READ_CTX: ReadCtx;
}

/// Record one read dependency in the current dashboard request, if there is one.
pub(crate) fn note_dep(dep: ReadDep) {
    let _ = READ_CTX.try_with(|c| {
        if let Ok(mut d) = c.deps.lock() {
            d.insert(dep);
        }
    });
}

/// A range read under `hash`: a primary-hash range depends on that hash; an alternate-key
/// (`via`) range can change through any record of the schema.
pub(crate) fn note_range_dep(schema: &str, hash: &str, via: Option<&str>) {
    if via.is_some() {
        note_dep(ReadDep::Schema(schema.to_string()));
    } else {
        note_dep(ReadDep::Hash(schema.to_string(), hash.to_string()));
    }
}

/// How long one changes poll serves every `/api/changes` caller.
pub const POLL_REUSE: Duration = Duration::from_secs(2);
/// Most changes-list pages (500 entries each) one poll follows before it moves `epoch`.
const MAX_CHANGE_PAGES_PER_POLL: usize = 40;
/// Most per-hash counters kept; past this they are dropped and `epoch` moves.
const MAX_HASH_COUNTERS: usize = 50_000;
/// Most dashboard pages whose reads are remembered.
const MAX_PAGES: usize = 256;

#[derive(Default)]
struct WatchState {
    stream_id: Option<String>,
    through: u64,
    synced: bool,
    last_poll_started: Option<Instant>,
    epoch: u64,
    schema_changes: HashMap<String, u64>,
    hash_changes: HashMap<(String, String), u64>,
}

impl WatchState {
    /// Start counting again from `head` (changes list restarted, gap, or too far behind).
    fn restart(&mut self, stream_id: String, head: u64, started: Instant) {
        self.epoch += 1;
        self.schema_changes.clear();
        self.hash_changes.clear();
        self.stream_id = Some(stream_id);
        self.through = head;
        self.synced = true;
        self.last_poll_started = Some(started);
    }

    fn count(&mut self, change: &Value) {
        let Some(schema) = change.get("schema").and_then(Value::as_str) else {
            return;
        };
        let Some(key) = change
            .get("key")
            .and_then(|k| serde_json::from_value::<KeyObj>(k.clone()).ok())
        else {
            return;
        };
        *self.schema_changes.entry(schema.to_string()).or_default() += 1;
        if self.hash_changes.len() >= MAX_HASH_COUNTERS {
            self.hash_changes.clear();
            self.epoch += 1;
        }
        *self
            .hash_changes
            .entry((schema.to_string(), key.hash))
            .or_default() += 1;
    }

    fn dep_changes(&self, dep: &ReadDep) -> u64 {
        match dep {
            ReadDep::Schema(s) => self.schema_changes.get(s).copied().unwrap_or(0),
            ReadDep::Hash(s, h) => self
                .hash_changes
                .get(&(s.clone(), h.clone()))
                .copied()
                .unwrap_or(0),
        }
    }
}

/// One dashboard page to version.
pub struct PageSpec<'a> {
    /// `overview`, `shipped` or `agent:<id>`.
    pub key: String,
    /// When > 0, the version also moves every `bucket_secs` (pages with server-computed ages
    /// or outside data such as GitHub PR state).
    pub bucket_secs: u64,
    /// Schemas whose changes do not move this page's version (they show up at the next
    /// time bucket instead).
    pub ignore_schemas: &'a [&'a str],
}

pub struct ChangeWatch {
    /// Guards the poll only; reads never take it.
    state: Mutex<WatchState>,
    /// When last-corp's own latest write returned, as nanoseconds after `base`.
    base: Instant,
    last_write_ns: AtomicU64,
    /// Per dashboard page: (generation, what its latest load read).
    pages: std::sync::Mutex<HashMap<String, (u64, Vec<ReadDep>)>>,
    page_gen: AtomicU64,
}

impl std::fmt::Debug for ChangeWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChangeWatch")
    }
}

impl Default for ChangeWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl ChangeWatch {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(WatchState::default()),
            base: Instant::now(),
            last_write_ns: AtomicU64::new(0),
            pages: std::sync::Mutex::new(HashMap::new()),
            page_gen: AtomicU64::new(0),
        }
    }

    /// Note that one of last-corp's own writes just returned: the next version answer polls.
    pub fn note_write(&self) {
        let ns = self.base.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.last_write_ns.fetch_max(ns, Ordering::Relaxed);
    }

    /// Remember what a dashboard page's latest load read. A different set moves the page's
    /// generation, which changes its version.
    pub fn record_page_deps(&self, page: &str, deps: HashSet<ReadDep>) {
        let mut deps: Vec<ReadDep> = deps.into_iter().collect();
        deps.sort();
        let Ok(mut pages) = self.pages.lock() else {
            return;
        };
        if pages.get(page).map(|(_, d)| d == &deps).unwrap_or(false) {
            return;
        }
        if pages.len() >= MAX_PAGES && !pages.contains_key(page) {
            pages.clear();
        }
        let gen = self.page_gen.fetch_add(1, Ordering::Relaxed) + 1;
        pages.insert(page.to_string(), (gen, deps));
    }

    /// Versions of the given pages after the shared changes poll. A page with no recorded load
    /// answers `"unloaded"`. Also returns the changes-list id and position.
    pub async fn page_versions(
        &self,
        db: &LastDbClient,
        pages: &[PageSpec<'_>],
        schemas: &[&str],
    ) -> Result<(HashMap<String, String>, Option<String>, u64), LastDbError> {
        let now = Instant::now();
        let window = now.checked_sub(POLL_REUSE).unwrap_or(self.base);
        let last_write =
            self.base + Duration::from_nanos(self.last_write_ns.load(Ordering::Relaxed));
        let as_of = window.max(last_write).min(now);

        let mut st = self.state.lock().await;
        if let Err(e) = poll(&mut st, db, as_of, schemas).await {
            st.synced = false;
            return Err(e);
        }
        let recorded = self.pages.lock().map(|p| p.clone()).unwrap_or_default();
        let now_secs = crate::time_util::now_epoch_secs();
        let mut out = HashMap::new();
        for page in pages {
            let v = match recorded.get(&page.key) {
                Some((gen, deps)) => {
                    let sum: u64 = deps
                        .iter()
                        .filter(|d| {
                            let s = match d {
                                ReadDep::Schema(s) | ReadDep::Hash(s, _) => s.as_str(),
                            };
                            !page.ignore_schemas.contains(&s)
                        })
                        .map(|d| st.dep_changes(d))
                        .sum();
                    let mut v = format!("{}.{}.{}.{}", std::process::id(), st.epoch, gen, sum);
                    if page.bucket_secs > 0 {
                        v.push_str(&format!(".t{}", now_secs / page.bucket_secs));
                    }
                    v
                }
                None => "unloaded".to_string(),
            };
            out.insert(page.key.clone(), v);
        }
        Ok((out, st.stream_id.clone(), st.through))
    }

    /// The changes-list id and the position of the latest poll (no poll).
    pub async fn position(&self) -> (Option<String>, u64) {
        let st = self.state.lock().await;
        (st.stream_id.clone(), st.through)
    }
}

/// Follow the changes list from `through` for `schemas`, counting each change, unless a poll
/// that started at or after `as_of` already did.
async fn poll(
    st: &mut WatchState,
    db: &LastDbClient,
    as_of: Instant,
    schemas: &[&str],
) -> Result<(), LastDbError> {
    if st.synced && st.last_poll_started.map(|t| t >= as_of).unwrap_or(false) {
        return Ok(());
    }
    let started = Instant::now();
    if !st.synced {
        let head = db.changes(0, None, 0).await?;
        st.restart(head.id, head.head, started);
        return Ok(());
    }
    let mut head = st.through;
    for _ in 0..MAX_CHANGE_PAGES_PER_POLL {
        let reply = db.changes(st.through, Some(schemas), 500).await?;
        head = reply.head;
        if st.stream_id.as_deref() != Some(reply.id.as_str()) || reply.gap {
            st.restart(reply.id, reply.head, started);
            return Ok(());
        }
        for change in &reply.changes {
            st.count(change);
        }
        // A filtered page scans a bounded window: `through` can advance with no entries while
        // still short of `head`, so keep reading until it reaches `head`.
        let progressed = reply.through > st.through;
        if progressed {
            st.through = reply.through;
        }
        if st.through >= reply.head {
            st.last_poll_started = Some(started);
            return Ok(());
        }
        if !progressed {
            st.restart(reply.id, reply.head, started);
            return Ok(());
        }
    }
    let id = st.stream_id.clone().unwrap_or_default();
    st.restart(id, head, started);
    Ok(())
}
