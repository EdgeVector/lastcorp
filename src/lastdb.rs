//! The one place lastcorp talks to LastDB: a small async facade over `lastdb_app_client`.
//!
//! The crate is blocking, so each call runs in `tokio::task::spawn_blocking` here and nowhere
//! else. Requests, replies and refusals are the `lastdb_api` contract types; the generated
//! client sends a retryable refusal of a whole request again and splits a long list. What
//! stays is lastcorp's own shape: `StoredRecord`/`KeyObj`/`RangePage`, the keyed and range
//! readers its code is written against, the WorkItem `finished` fields on every write, the
//! conditional upsert, and the dashboard change counters.

use lastdb_api::limits::READS_PER_REQUEST;
use lastdb_api::{
    KeyInput, OnlyTrue, OrderValue, Range, RangeAll, RangeFieldPrefix, RangePrefix, RangeSorted,
    ReadByKey, ReadByRange, ReadKeyList, ReadRecordsPage, Record, SchemaName,
};
use lastdb_app_client::{
    ApiError, CallOptions, ChangesRequest, Client, Error, ErrorCode, ReadItem, ReadRequest,
    ReadResult, Retry, WriteItem, WriteReply, WriteRequest,
};
use serde_json::Value;
use std::fmt;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct LastDbClient {
    client: Client,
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

impl LastDbError {
    /// A write condition did not hold (409 `conflict`, reason `exists`, `absent` or
    /// `revision`). Read again and decide.
    pub fn is_conflict(&self) -> bool {
        self.status == 409 && self.code == ErrorCode::Conflict.as_str()
    }
}

impl From<&ApiError> for LastDbError {
    fn from(api: &ApiError) -> Self {
        LastDbError {
            status: api.status,
            code: api.error.code.as_str().to_string(),
            message: api.error.message.clone(),
            index: api.error.index,
            reason: api.error.reason.map(|reason| reason.as_str().to_string()),
        }
    }
}

impl From<Error> for LastDbError {
    fn from(error: Error) -> Self {
        if let Some(api) = error.api() {
            return api.into();
        }
        let (status, code) = match &error {
            Error::NoSocket(_) | Error::Transport(_) => (503, "socket_error"),
            // A plain refusal: this LastCorp and the node speak different app API versions.
            Error::VersionMismatch { .. } => (409, "app_api_version_mismatch"),
            Error::Request(_) => (400, "request_refused"),
            _ => (502, "unexpected_reply"),
        };
        LastDbError {
            status,
            code: code.to_string(),
            message: error.to_string(),
            index: None,
            reason: None,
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
            record: Value::Object(r.record.0),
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

/// The changes-list reply, as the contract types it.
pub use lastdb_app_client::ChangesReply;

/// Constructors of the contract mutation types (`WriteItem`, `KeyInput`). The app sends the
/// primary key and the complete record; LastDB computes the entries of marked fields.
pub mod mutation {
    use lastdb_api::write::{OpCreate, OpReplace};
    use lastdb_api::{FieldValues, FilePatch, KeyInput, SchemaName, WriteCreate, WriteReplace};
    use lastdb_app_client::WriteItem;
    use serde_json::{Map, Value};

    /// The fields of one record: the contract's field map. A record is a JSON object by type.
    pub type Fields = Map<String, Value>;

    /// The fields of a record held as a JSON value. A record is a JSON object; any other
    /// value is refused here, before a request is built, and nothing is encoded in its place.
    pub fn object(record: Value) -> Result<Fields, super::LastDbError> {
        match record {
            Value::Object(fields) => Ok(fields),
            other => Err(super::LastDbError {
                status: 400,
                code: "record_not_object".to_string(),
                message: format!(
                    "a LastDB record is a JSON object of fields, not {}",
                    match other {
                        Value::Null => "null",
                        Value::Bool(_) => "a boolean",
                        Value::Number(_) => "a number",
                        Value::String(_) => "a string",
                        Value::Array(_) => "an array",
                        Value::Object(_) => unreachable!(),
                    }
                ),
                index: None,
                reason: None,
            }),
        }
    }

    /// A key with a hash only.
    pub fn key(hash: &str) -> KeyInput {
        KeyInput {
            hash: hash.to_string(),
            range: None,
        }
    }

    /// A key with a hash and a range.
    pub fn key_range(hash: &str, range: &str) -> KeyInput {
        KeyInput {
            hash: hash.to_string(),
            range: Some(range.to_string()),
        }
    }

    /// `op: create`: the key must be absent.
    pub fn create(schema: &str, key: KeyInput, record: Fields) -> WriteItem {
        WriteItem::Create(WriteCreate {
            database: None,
            schema: SchemaName(schema.to_string()),
            op: OpCreate,
            key,
            record: FieldValues(record),
            file: None,
            inline_file: None,
        })
    }

    /// `op: replace` at `revision`.
    pub fn replace(schema: &str, key: KeyInput, record: Fields, revision: &str) -> WriteItem {
        WriteItem::Replace(WriteReplace {
            database: None,
            schema: SchemaName(schema.to_string()),
            op: OpReplace,
            key,
            record: FieldValues(record),
            revision: revision.to_string(),
            file: FilePatch::Absent,
            inline_file: FilePatch::Absent,
        })
    }
}

/// Batched `/app/read` calls in flight for one keyed read.
const READ_CONCURRENCY: usize = 4;

/// Most runs of one read that LastDB refuses while a marked field is still filling.
const KEY_FILLING_ATTEMPTS: u32 = 30;

fn key_of(hash: &str, range: Option<&str>) -> KeyInput {
    KeyInput {
        hash: hash.to_string(),
        range: range.map(str::to_string),
    }
}

fn by_key(schema: &str, key: KeyInput) -> ReadItem {
    ReadItem::ByKey(ReadByKey {
        database: None,
        schema: SchemaName(schema.to_string()),
        key,
        via: None,
        limit: None,
        cursor: None,
        keys_only: None,
        file: None,
        file_dir: None,
    })
}

/// One read list on the blocking client. The generated client sends a retryable refusal of
/// the whole request again (up to `attempts` runs). A read item refused with a retryable
/// code (a busy node, a key that LastDB is still filling) is answered inside HTTP 200, so
/// the list is sent again here, up to the same number of runs.
fn read_blocking(
    client: &Client,
    reads: Vec<ReadItem>,
    attempts: u32,
) -> Result<Vec<ReadResult>, Error> {
    let request = ReadRequest { reads };
    let retry = Retry {
        attempts,
        ..Retry::DEFAULT
    };
    let options = CallOptions {
        retry: Some(retry),
        ..CallOptions::NONE
    };
    let mut run = 1u32;
    loop {
        let results = client.read(&request, &options)?.results;
        let refused = results.iter().find_map(|result| match result {
            ReadResult::Error(envelope) => Some(ApiError::item(envelope)),
            _ => None,
        });
        match refused {
            Some(api) if api.retryable() && run < attempts => {
                std::thread::sleep(Duration::from_millis(
                    Retry::DEFAULT.first_delay.as_millis() as u64 * (1u64 << (run - 1).min(3)),
                ));
                run += 1;
            }
            _ => return Ok(results),
        }
    }
}

/// The records page of one read answer, or the item's refusal.
fn records_page(result: ReadResult) -> Result<ReadRecordsPage, Error> {
    match result {
        ReadResult::Records(page) => Ok(page),
        ReadResult::Keys(_) => Err(Error::Unexpected(
            "a key page answered a record read".to_string(),
        )),
        ReadResult::Error(envelope) => Err(Error::Api(Box::new(ApiError::item(&envelope)))),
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

impl LastDbClient {
    /// The crate finds the socket: `LASTDB_SOCKET_PATH` (the launcher gives the app socket),
    /// then the owner socket in `LASTDB_HOME` (default `~/.lastdb`). Nothing is checked until
    /// the first call, so `lastcorp help` and `--version` run with no node.
    pub fn from_env() -> Self {
        let socket = lastdb_app_client::socket_path().unwrap_or_default();
        Self {
            client: Client::at(&socket, "lastcorp"),
        }
    }

    /// Ask the node which app API it serves (`GET /app/version`) and refuse when it is not the
    /// version this binary is built against. Every database command calls this first, so a
    /// node on another app API gets one plain refusal instead of a failure in mid-command.
    pub async fn check_version(&self) -> Result<(), LastDbError> {
        blocking(&self.client, |client| client.check_version().map(|_| ()))
            .await
            .map_err(LastDbError::from)
    }

    pub fn socket_path(&self) -> String {
        self.client.socket().display().to_string()
    }

    /// A read list of any length: 64 reads per call, up to `READ_CONCURRENCY` calls in flight,
    /// one answer per read in order. last-corp keeps no copy of records: every read goes to
    /// LastDB, whose warm set is the only cache.
    async fn read_list(&self, reads: Vec<ReadItem>) -> Result<Vec<ReadResult>, LastDbError> {
        let calls: Vec<Vec<ReadItem>> = reads
            .chunks(READS_PER_REQUEST)
            .map(<[ReadItem]>::to_vec)
            .collect();
        let mut out = Vec::with_capacity(reads.len());
        for group in calls.chunks(READ_CONCURRENCY) {
            let tasks: Vec<_> = group
                .iter()
                .cloned()
                .map(|chunk| {
                    let client = self.client.clone();
                    tokio::task::spawn_blocking(move || {
                        read_blocking(&client, chunk, Retry::DEFAULT.attempts)
                    })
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
        keys: Vec<(String, KeyInput)>,
    ) -> Result<Vec<Option<StoredRecord>>, LastDbError> {
        let reads: Vec<ReadItem> = keys.into_iter().map(|(s, k)| by_key(&s, k)).collect();
        let mut out = Vec::with_capacity(reads.len());
        for answer in self.read_list(reads).await? {
            match answer {
                ReadResult::Error(envelope) if envelope.error.code == ErrorCode::NotFound => {
                    out.push(None)
                }
                other => out.push(
                    records_page(other)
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
            .map(|(schema, hash, range)| (schema.to_string(), key_of(hash, *range)))
            .collect();
        self.read_keyed(items).await
    }

    /// List all primary keys of a schema using `keys_only` cursor pagination.
    pub async fn list_all_keys(&self, schema: &str) -> Result<Vec<KeyObj>, LastDbError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let read = ReadItem::KeyList(ReadKeyList {
                database: None,
                schema: SchemaName(schema.to_string()),
                keys_only: OnlyTrue,
                limit: Some(500),
                cursor: cursor.take(),
            });
            let Some(first) = self.read_list(vec![read]).await?.into_iter().next() else {
                break;
            };
            let page = match first {
                ReadResult::Keys(page) => page,
                ReadResult::Records(_) => {
                    return Err(
                        Error::Unexpected("a record page answered a key list".to_string()).into(),
                    )
                }
                ReadResult::Error(envelope) => return Err((&ApiError::item(&envelope)).into()),
            };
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
        self.read_range_item(range_read(schema, Some(hash), prefix, via, cursor, limit))
            .await
    }

    async fn read_range_item(&self, read: ReadItem) -> Result<RangePage, LastDbError> {
        let page = blocking(&self.client, move |c| {
            match read_blocking(&c, vec![read], KEY_FILLING_ATTEMPTS)?
                .into_iter()
                .next()
            {
                Some(answer) => records_page(answer).map(Some),
                None => Ok(None),
            }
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

    /// One conditional write list (all or nothing). The app sends no alternate key values:
    /// LastDB computes the entries of marked fields. Returns the new revisions. A busy refusal
    /// is sent again by the generated client; a failed write condition is
    /// `LastDbError::is_conflict`.
    pub(crate) async fn write_list(
        &self,
        mutations: Vec<WriteItem>,
    ) -> Result<Vec<String>, LastDbError> {
        let written = blocking(&self.client, move |c| {
            c.write(&WriteRequest { mutations }, &CallOptions::NONE)
        })
        .await;
        match written? {
            WriteReply::Applied(applied) => Ok(applied.revisions),
            WriteReply::Pending(_) => Err(Error::Unexpected(
                "the write became a proposal, not a commit".to_string(),
            )
            .into()),
        }
    }

    /// Create a brand-new record (`op: "create"`).
    pub async fn create_record(
        &self,
        schema: &str,
        hash: &str,
        range: Option<&str>,
        record: Value,
    ) -> Result<String, LastDbError> {
        let m = mutation::create(schema, key_of(hash, range), mutation::object(record)?);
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
        for _attempt in 0..4 {
            let existing = self.read_one(schema, hash, range).await?;
            let new_record = build_record(existing.as_ref());
            let to_write = new_record.clone();
            let key = key_of(hash, range);
            let mutation = match &existing {
                None => mutation::create(schema, key, mutation::object(to_write)?),
                Some(cur) => {
                    mutation::replace(schema, key, mutation::object(to_write)?, &cur.revision)
                }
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
                Err(err) => return Err(err),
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

    /// Read LastDB change stream (`POST /app/x/changes`).
    pub async fn changes(
        &self,
        after: u64,
        schemas: Option<&[&str]>,
        limit: usize,
    ) -> Result<ChangesReply, LastDbError> {
        let request = ChangesRequest {
            after: Some(after),
            limit: Some(limit.min(500)),
            schemas: schemas.map(|list| list.iter().map(|s| s.to_string()).collect()),
            ..ChangesRequest::default()
        };
        Ok(blocking(&self.client, move |c| {
            c.changes(&request, &CallOptions::NONE)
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
) -> ReadItem {
    let prefix = prefix.filter(|p| !p.is_empty());
    let range = match (hash, prefix, via.is_some()) {
        (None, _, _) => Range::Sorted(RangeSorted {}),
        (Some(h), None, _) => Range::All(RangeAll {
            hash: h.to_string(),
        }),
        (Some(h), Some(p), true) => Range::FieldPrefix(RangeFieldPrefix {
            hash: Some(h.to_string()),
            prefix: vec![OrderValue::String(p.to_string())],
        }),
        (Some(h), Some(p), false) => Range::Prefix(RangePrefix {
            hash: h.to_string(),
            prefix: p.to_string(),
        }),
    };
    ReadItem::ByRange(ReadByRange {
        database: None,
        schema: SchemaName(schema.to_string()),
        range,
        via: via.map(str::to_string),
        limit: Some(limit.min(1000)),
        cursor: cursor.filter(|c| !c.is_empty()).map(str::to_string),
        keys_only: None,
        file: None,
        file_dir: None,
    })
}
