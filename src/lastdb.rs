//! The one place lastcorp talks to LastDB: a small async facade over `lastdb_app_client`.
//!
//! The crate is blocking, so each call runs in `tokio::task::spawn_blocking` here and nowhere
//! else. Busy refusals, key-filling waits, request splitting and the typed errors come from
//! the crate. What stays is lastcorp's own shape: `StoredRecord`/`KeyObj`/`RangePage`, the
//! keyed and range readers its code is written against, the WorkItem `finished` fields on
//! every write, the conditional upsert, and the dashboard change counters.

use lastdb_app_client::{
    node_ops, node_status, retry_busy, retry_key_filling, Answer, Changes, Client, Error, Key,
    Read, Record, Retry, Write, Written, READS_PER_REQUEST,
};
use serde_json::{json, Value};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct LastDbClient {
    client: Client,
    /// Dashboard change detection (counters only, no records), shared by every clone.
    watch: Arc<crate::change_watch::ChangeWatch>,
}

#[derive(Debug, Clone)]
pub struct LastDbError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub index: Option<usize>,
    pub reason: Option<String>,
}

impl fmt::Display for LastDbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(reason) = &self.reason {
            write!(
                f,
                "LastDB {} {} (reason={}, index={:?}): {}",
                self.status, self.code, reason, self.index, self.message
            )
        } else {
            write!(f, "LastDB {} {}: {}", self.status, self.code, self.message)
        }
    }
}

impl std::error::Error for LastDbError {}

impl From<Error> for LastDbError {
    fn from(error: Error) -> Self {
        let (status, code, index, reason) = match error.api() {
            Some(api) => (api.status, api.code.clone(), api.index, api.reason.clone()),
            None => {
                let (status, code) = match &error {
                    Error::NoSocket(_) | Error::Transport(_) | Error::NodeTooOld { .. } => {
                        (503, "socket_error")
                    }
                    Error::Request(_) => (400, "request_refused"),
                    _ => (502, "unexpected_reply"),
                };
                (status, code.to_string(), None, None)
            }
        };
        let message = match error.api() {
            Some(api) => api.message.clone(),
            None => error.to_string(),
        };
        LastDbError {
            status,
            code,
            message,
            index,
            reason,
        }
    }
}

#[derive(Debug, Clone)]
pub struct KeyObj {
    pub hash: String,
    pub range: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StoredRecord {
    pub key: KeyObj,
    pub revision: String,
    pub record: Value,
    pub created_by: Option<String>,
}

impl From<Record> for StoredRecord {
    fn from(r: Record) -> Self {
        StoredRecord {
            key: KeyObj {
                hash: r.key.hash.unwrap_or_default(),
                range: r.key.range,
            },
            revision: r.revision,
            record: r.record,
            created_by: r.created_by,
        }
    }
}

/// One bounded range-read page and the opaque cursor for the following page.
#[derive(Debug, Clone, Default)]
pub struct RangePage {
    pub records: Vec<StoredRecord>,
    pub next_cursor: Option<String>,
}

/// The changes-list reply, as the crate types it.
pub use lastdb_app_client::ChangesReply;

/// Batched `/v1/read` calls in flight for one keyed read.
const READ_CONCURRENCY: usize = 4;

/// Most runs of one read that LastDB refuses while a marked field is still filling.
const KEY_FILLING_ATTEMPTS: u32 = 30;

fn key_of(hash: &str, range: Option<&str>) -> Key {
    match range {
        Some(r) => Key::hash_range(hash, r),
        None => Key::hash(hash),
    }
}

fn join_error(e: tokio::task::JoinError) -> Error {
    Error::Transport(format!("the blocking LastDB task failed: {e}"))
}

/// The one funnel from async code to the blocking client.
async fn blocking<T, F>(client: &Client, call: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce(Client) -> Result<T, Error> + Send + 'static,
{
    let client = client.clone();
    tokio::task::spawn_blocking(move || call(client))
        .await
        .map_err(join_error)?
}

/// `lastdb status --json`, through the crate.
pub async fn status_json(timeout: Duration) -> Result<Value, LastDbError> {
    tokio::task::spawn_blocking(move || node_status(timeout))
        .await
        .map_err(join_error)?
        .map_err(Into::into)
}

/// `lastdb ops --json`, through the crate.
pub async fn ops_json(timeout: Duration) -> Result<Value, LastDbError> {
    tokio::task::spawn_blocking(move || node_ops(timeout))
        .await
        .map_err(join_error)?
        .map_err(Into::into)
}

impl LastDbClient {
    /// The crate finds the socket: `LASTDB_SOCKET_PATH` (the launcher gives the app socket), then
    /// `FOLDDB_SOCKET_PATH`, then the owner socket in the LastDB home. Nothing is checked until
    /// the first call, so `lastcorp help` and `--version` run with no node.
    pub fn from_env() -> Self {
        let socket = lastdb_app_client::socket_path().unwrap_or_default();
        Self {
            client: Client::at(&socket, "lastcorp"),
            watch: Arc::new(crate::change_watch::ChangeWatch::new()),
        }
    }

    /// Dashboard change detection: page versions and the changes-list position.
    pub fn change_watch(&self) -> &crate::change_watch::ChangeWatch {
        &self.watch
    }

    pub fn socket_path(&self) -> String {
        self.client.socket().display().to_string()
    }

    /// A read list of any length: 64 reads per call, up to `READ_CONCURRENCY` calls in flight,
    /// one answer per read in order. last-corp keeps no copy of records: every read goes to
    /// LastDB, whose warm set is the only cache.
    async fn read_list(&self, reads: Vec<Read>) -> Result<Vec<Answer>, LastDbError> {
        let calls: Vec<Vec<Read>> = reads
            .chunks(READS_PER_REQUEST)
            .map(<[Read]>::to_vec)
            .collect();
        let mut out = Vec::with_capacity(reads.len());
        for group in calls.chunks(READ_CONCURRENCY) {
            let tasks: Vec<_> = group
                .iter()
                .cloned()
                .map(|chunk| {
                    let client = self.client.clone();
                    tokio::task::spawn_blocking(move || client.read_many(&chunk, Retry::default()))
                })
                .collect();
            for task in tasks {
                out.extend(task.await.map_err(join_error)??);
            }
        }
        Ok(out)
    }

    /// Records by key: one entry per key, in key order; `None` when the record does not exist.
    async fn read_keyed(
        &self,
        keys: Vec<(String, Key)>,
    ) -> Result<Vec<Option<StoredRecord>>, LastDbError> {
        let reads: Vec<Read> = keys.iter().map(|(s, k)| Read::key(s, k.clone())).collect();
        let mut out = Vec::with_capacity(reads.len());
        for answer in self.read_list(reads).await? {
            match answer {
                Answer::Error(api) if api.code == "not_found" => out.push(None),
                other => out.push(
                    other
                        .into_records()
                        .map_err(LastDbError::from)?
                        .records
                        .into_iter()
                        .next()
                        .map(StoredRecord::from),
                ),
            }
        }
        Ok(out)
    }

    /// Read one record by key (`hash` and optional `range`).
    pub async fn read_one(
        &self,
        schema: &str,
        hash: &str,
        range: Option<&str>,
    ) -> Result<Option<StoredRecord>, LastDbError> {
        Ok(self
            .read_keys(&[(schema, hash, range)])
            .await?
            .into_iter()
            .next()
            .flatten())
    }

    /// Several records by key, of one or more schemas, in one batched read (64 keys per
    /// call). One entry per key, in key order; `None` when the record does not exist.
    pub async fn read_keys(
        &self,
        keys: &[(&str, &str, Option<&str>)],
    ) -> Result<Vec<Option<StoredRecord>>, LastDbError> {
        let items = keys
            .iter()
            .map(|(schema, hash, range)| {
                crate::change_watch::note_dep(crate::change_watch::ReadDep::Hash(
                    schema.to_string(),
                    hash.to_string(),
                ));
                (schema.to_string(), key_of(hash, *range))
            })
            .collect();
        self.read_keyed(items).await
    }

    /// List all primary keys of a schema using `keys_only` cursor pagination.
    pub async fn list_all_keys(&self, schema: &str) -> Result<Vec<KeyObj>, LastDbError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut read = Read::key_list(schema).limit(500);
            if let Some(c) = &cursor {
                read = read.cursor(c);
            }
            let Some(first) = self.read_list(vec![read]).await?.into_iter().next() else {
                break;
            };
            let page = first.into_keys().map_err(LastDbError::from)?;
            out.extend(page.keys.into_iter().filter_map(|k| {
                k.hash.map(|hash| KeyObj {
                    hash,
                    range: k.range,
                })
            }));
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(out)
    }

    /// Every record of a schema, in key-listing order: `keys_only` pages (500 keys a call),
    /// then batched reads by key. Costs about n/64 calls; prefer a key or range read when the
    /// caller needs only some records.
    pub async fn read_all_in_schema(&self, schema: &str) -> Result<Vec<StoredRecord>, LastDbError> {
        crate::change_watch::note_dep(crate::change_watch::ReadDep::Schema(schema.to_string()));
        let keys = self.list_all_keys(schema).await?;
        let items = keys
            .iter()
            .map(|k| (schema.to_string(), key_of(&k.hash, k.range.as_deref())))
            .collect();
        Ok(self
            .read_keyed(items)
            .await?
            .into_iter()
            .flatten()
            .collect())
    }

    /// Read a range under one hash (optionally with `prefix` and/or alternate key `via`).
    pub async fn read_range(
        &self,
        schema: &str,
        hash: &str,
        prefix: Option<&str>,
        via: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StoredRecord>, LastDbError> {
        Ok(self
            .read_range_page(schema, hash, prefix, via, None, limit)
            .await?
            .records)
    }

    /// One bounded range page under a hash (records in the reply, one call) and LastDB's
    /// opaque cursor for the next page. With `via`, the read goes through a field marked as
    /// an alternate key: `hash` is the field's value as text (`"false"` for a Boolean) and
    /// `prefix` is the value of the first `order_by` part. A read through a key that is still
    /// filling is sent again by the crate.
    pub async fn read_range_page(
        &self,
        schema: &str,
        hash: &str,
        prefix: Option<&str>,
        via: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<RangePage, LastDbError> {
        crate::change_watch::note_range_dep(schema, hash, via);
        self.read_range_item(range_read(schema, Some(hash), prefix, via, cursor, limit))
            .await
    }

    /// One bounded page through a field marked as sorted: every record in the field's order.
    /// A sorted field takes no hash.
    pub async fn read_sorted_page(
        &self,
        schema: &str,
        via: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<RangePage, LastDbError> {
        crate::change_watch::note_range_dep(schema, "", Some(via));
        self.read_range_item(range_read(schema, None, None, Some(via), cursor, limit))
            .await
    }

    async fn read_range_item(&self, read: Read) -> Result<RangePage, LastDbError> {
        let page = blocking(&self.client, move |c| {
            retry_key_filling(KEY_FILLING_ATTEMPTS, || {
                match c
                    .read_many(std::slice::from_ref(&read), Retry::default())?
                    .into_iter()
                    .next()
                {
                    Some(answer) => answer.into_records().map(Some),
                    None => Ok(None),
                }
            })
        })
        .await?;
        Ok(match page {
            Some(page) => RangePage {
                records: page.records.into_iter().map(StoredRecord::from).collect(),
                next_cursor: page.next_cursor.filter(|c| !c.is_empty()),
            },
            None => RangePage::default(),
        })
    }

    /// One conditional write list (all or nothing). Every WorkItem create/replace gets its
    /// `finished` and `finished_at` fields here (see `work_index.rs`), so no writer can leave
    /// them out. The app sends no alternate key values: LastDB computes the entries of marked
    /// fields. Returns the new revisions. A busy refusal is sent again by the crate.
    pub(crate) async fn write_list(&self, mutations: Vec<Write>) -> Result<Vec<String>, Error> {
        let written = blocking(&self.client, move |c| {
            retry_busy(Retry::default(), || c.write(&mutations, None))
        })
        .await;
        // The next dashboard version answer polls past this write (see `change_watch.rs`).
        self.watch.note_write();
        match written? {
            Written::Applied { revisions } => Ok(revisions),
            Written::Pending { .. } => Err(Error::Unexpected(
                "the write became a proposal, not a commit".to_string(),
            )),
        }
    }

    /// Create a brand-new record (`op: "create"`).
    pub async fn create_record(
        &self,
        schema: &str,
        hash: &str,
        range: Option<&str>,
        mut record: Value,
    ) -> Result<String, LastDbError> {
        crate::work_index::complete_work_fields(schema, &mut record);
        let m = Write::create(schema, key_of(hash, range), record);
        Ok(self
            .write_list(vec![m])
            .await?
            .into_iter()
            .next()
            .unwrap_or_default())
    }

    /// Conditional read-modify-write (`create` when absent, `replace` at `revision` when present).
    /// On a conflict (`exists`, `absent`, `revision`), re-reads current state and resolves cleanly.
    pub async fn upsert_with<F>(
        &self,
        schema: &str,
        hash: &str,
        range: Option<&str>,
        mut build_record: F,
    ) -> Result<(StoredRecord, bool), LastDbError>
    where
        F: FnMut(Option<&StoredRecord>) -> Value,
    {
        if range.is_none()
            && matches!(
                schema,
                crate::schemas::SCHEMA_WORK_ITEM | crate::schemas::SCHEMA_WORKER_RUN
            )
        {
            return crate::work_ownership::legacy_upsert_with(self, schema, hash, build_record)
                .await;
        }
        for _attempt in 0..4 {
            let existing = self.read_one(schema, hash, range).await?;
            let new_record = build_record(existing.as_ref());
            let mut to_write = new_record.clone();
            crate::work_index::complete_work_fields(schema, &mut to_write);
            let key = key_of(hash, range);
            let mutation = match &existing {
                None => Write::create(schema, key, to_write),
                Some(cur) => Write::replace(schema, key, to_write, &cur.revision),
            };
            match self.write_list(vec![mutation]).await {
                Ok(revisions) => {
                    let stored = StoredRecord {
                        key: KeyObj {
                            hash: hash.to_string(),
                            range: range.map(|s| s.to_string()),
                        },
                        revision: revisions.into_iter().next().unwrap_or_default(),
                        record: new_record,
                        created_by: existing.as_ref().and_then(|e| e.created_by.clone()),
                    };
                    return Ok((stored, existing.is_none()));
                }
                Err(err) if err.is_conflict() => {
                    // Conflict (`exists`, `absent`, or `revision`): re-read on next iteration and decide cleanly.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    continue;
                }
                Err(err) => return Err(err.into()),
            }
        }

        Err(LastDbError {
            status: 409,
            code: "conflict".to_string(),
            message: format!(
                "exceeded conditional conflict resolution attempts for {}/{}",
                schema, hash
            ),
            index: None,
            reason: Some("revision".to_string()),
        })
    }

    /// Read LastDB change stream (`POST /v1/x/changes`).
    pub async fn changes(
        &self,
        after: u64,
        schemas: Option<&[&str]>,
        limit: usize,
    ) -> Result<ChangesReply, LastDbError> {
        let mut request = Changes::default().after(after).limit(limit.min(500) as u32);
        if let Some(list) = schemas {
            request = request.schemas(list);
        }
        Ok(blocking(&self.client, move |c| {
            retry_busy(Retry::default(), || c.changes(&request))
        })
        .await?)
    }
}

/// One range read under `hash` (optional `prefix`, alternate key `via`, `cursor`). `hash` is
/// left out only in a read through a sorted field. With `via`, the `prefix` is the value of the
/// first ordered part of the marked field, sent as a one-element list; without `via` it is a
/// text prefix of the primary range.
fn range_read(
    schema: &str,
    hash: Option<&str>,
    prefix: Option<&str>,
    via: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
) -> Read {
    let mut range = serde_json::Map::new();
    if let Some(h) = hash {
        range.insert("hash".to_string(), json!(h));
    }
    if let Some(p) = prefix.filter(|p| !p.is_empty()) {
        let value = if via.is_some() { json!([p]) } else { json!(p) };
        range.insert("prefix".to_string(), value);
    }
    let mut read = Read::range(schema, Value::Object(range)).limit(limit.min(1000) as u32);
    if let Some(v) = via {
        read = read.via(v);
    }
    if let Some(c) = cursor.filter(|c| !c.is_empty()) {
        read = read.cursor(c);
    }
    read
}
