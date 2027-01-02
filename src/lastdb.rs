//! The one place lastcorp talks to LastDB: a small async facade over `lastdb_app_client`.
//!
//! The crate is blocking, so each call runs in `tokio::task::spawn_blocking` here and nowhere
//! else. Requests, replies and refusals are the `lastdb_api` contract types; the generated
//! client sends a retryable refusal of a whole request again and splits a long list. What
//! stays is lastcorp's own shape: `StoredRecord`/`KeyObj`/`RangePage`, the keyed and range
//! readers its code is written against, the conditional upsert, and the dashboard change counters.

use lastdb_api::limits::READS_PER_REQUEST;
use lastdb_api::{
    DatabaseName, DatabaseSelector, DatabasesDeclareRequest, DatabasesGrantRequest,
    DatabasesGrantsRequest, DatabasesRemoveMemberRequest, DatabasesSchema, GranteeSelector,
    KeyInput, OrderValue, Range, RangeAll, RangeBounds, RangeFieldPrefix, RangePrefix, RangeSorted,
    ReadByKey, ReadByRange, ReadKeyList, ReadRecordsPage, Record, Role, SchemaName,
};
use lastdb_app_client::{
    ApiError, CallOptions, ChangesRequest, Client, Error, ErrorCode, ReadItem, ReadRequest,
    ReadResult, Retry, WriteItem, WriteReply, WriteRequest,
};
use serde_json::Value;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct LastDbClient {
    client: Client,
    foreground: Client,
    /// The database that holds the company's records. `None`: the default database of the
    /// socket. Every read, write and changes call of this facade names it.
    database: Option<DatabaseName>,
    /// The database of the cards and projects, once this process has read its name.
    boards: Arc<OnceLock<DatabaseName>>,
}

/// The company document that names the database of the cards and projects.
pub const BOARDS_DOC: &str = "boards-database";

// This follows the request future across executor threads. Polls and separately
// spawned tasks do not inherit the priority of a concurrent window action.
tokio::task_local! {
    pub(crate) static FOREGROUND: ();
}

/// The variable that names the company's database.
const DATABASE_ENV: &str = "LASTCORP_DATABASE";
/// The file in the app data folder that names it when the variable is absent.
const DATABASE_FILE: &str = "company-database";
/// The same pair for the database that holds the owner's chat records.
const CHAT_DATABASE_ENV: &str = "LASTCORP_CHAT_DATABASE";
const CHAT_DATABASE_FILE: &str = "chat-database";

/// A database name or id as the contract types it: 1 to 64 ASCII letters, digits, hyphens
/// and underscores. Anything else is no selector.
fn database_name(raw: &str) -> Option<DatabaseName> {
    let name = raw.trim();
    let valid = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then(|| DatabaseName(name.to_owned()))
}

/// The company's database: `LASTCORP_DATABASE`, else the one line of `company-database` in
/// the app data folder (`LASTDB_APP_DATA`). The file makes every start of the app agree: the
/// server, a command in a terminal, and a child an agent starts. A value that is set and is
/// not a database name stops the program, so that no command reads another database by mistake.
fn company_database() -> Option<DatabaseName> {
    named_database(DATABASE_ENV, DATABASE_FILE)
}

/// The database that the variable `env` names, else the one line of `file` in the app data
/// folder.
fn named_database(env: &str, file: &str) -> Option<DatabaseName> {
    let from_env = std::env::var(env).ok().filter(|v| !v.trim().is_empty());
    let (source, raw) = match from_env {
        Some(value) => (env.to_owned(), value),
        None => {
            let path = std::path::PathBuf::from(std::env::var_os("LASTDB_APP_DATA")?).join(file);
            let text = std::fs::read_to_string(&path).ok()?;
            if text.trim().is_empty() {
                return None;
            }
            (path.display().to_string(), text)
        }
    };
    match database_name(&raw) {
        Some(name) => Some(name),
        None => {
            eprintln!("error: {source} does not hold a database name");
            std::process::exit(2);
        }
    }
}

/// Name `database` in a read, unless the read already names one.
fn in_database(mut read: ReadItem, database: Option<&DatabaseName>) -> ReadItem {
    let Some(database) = database else {
        return read;
    };
    let slot = match &mut read {
        ReadItem::ByKey(item) => &mut item.database,
        ReadItem::ByRange(item) => &mut item.database,
        ReadItem::KeyList(item) => &mut item.database,
        #[allow(unreachable_patterns)]
        _ => return read,
    };
    if slot.is_none() {
        *slot = Some(database.clone());
    }
    read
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
    pub inline_file: Option<lastdb_api::InlineFileInfo>,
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
            inline_file: r.inline_file,
        }
    }
}

/// One bounded range-read page and the opaque cursor for the following page.
#[derive(Debug, Clone, Default)]
pub struct RangePage {
    pub records: Vec<StoredRecord>,
    pub next_cursor: Option<String>,
}

/// One node that may use a database now, from the database's grants.
#[derive(Debug, Clone)]
pub struct Member {
    /// The node key: 64 lowercase hex characters.
    pub key: String,
    /// When the current grant period ends, in milliseconds since the epoch.
    pub until_ms: u64,
    /// Until when the grant is renewed, in milliseconds since the epoch. At or before now:
    /// the member is being removed.
    pub renew_until_ms: Option<u64>,
}

/// The changes-list reply, as the contract types it.
pub use lastdb_app_client::ChangesReply;

/// Constructors of the contract mutation types (`WriteItem`, `KeyInput`). The app sends the
/// primary key and the complete record; LastDB computes the entries of marked fields.
pub mod mutation {
    use lastdb_api::{FieldValues, KeyInput, SchemaName, WriteCreate, WriteDelete, WriteReplace};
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
        KeyInput::new(hash.to_owned())
    }

    /// A key with a hash and a range.
    pub fn key_range(hash: &str, range: &str) -> KeyInput {
        super::key_of(hash, Some(range))
    }

    /// `op: create`: the key must be absent.
    pub fn create(schema: &str, key: KeyInput, record: Fields) -> WriteItem {
        WriteItem::Create(WriteCreate::new(
            SchemaName(schema.to_owned()),
            key,
            FieldValues(record),
        ))
    }

    /// `op: replace` at `revision`.
    pub fn replace(schema: &str, key: KeyInput, record: Fields, revision: &str) -> WriteItem {
        WriteItem::Replace(WriteReplace::new(
            SchemaName(schema.to_owned()),
            key,
            FieldValues(record),
            revision.to_owned(),
        ))
    }

    /// `op: delete` at `revision`.
    pub fn delete(schema: &str, key: KeyInput, revision: &str) -> WriteItem {
        WriteItem::Delete(WriteDelete::new(
            SchemaName(schema.to_owned()),
            key,
            revision.to_owned(),
        ))
    }
}

/// Batched `/app/v6/read` calls in flight for one keyed read.
const READ_CONCURRENCY: usize = 4;

/// Most runs of one read that LastDB refuses while a marked field is still filling.
const KEY_FILLING_ATTEMPTS: u32 = 30;

fn key_of(hash: &str, range: Option<&str>) -> KeyInput {
    let mut key = KeyInput::new(hash.to_owned());
    key.range = range.map(str::to_owned);
    key
}

fn by_key(schema: &str, key: KeyInput) -> ReadItem {
    ReadItem::ByKey(ReadByKey::new(SchemaName(schema.to_owned()), key))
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
    let request = ReadRequest::new(reads);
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
        _ => Err(Error::Unexpected("unknown record read result".to_owned())),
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
            foreground: Client::at(&socket, "lastcorp.foreground"),
            database: company_database(),
            boards: Arc::default(),
        }
    }

    /// A client of the chat database on the same socket: `LASTCORP_CHAT_DATABASE`, else the
    /// one line of `chat-database` in the app data folder, else this client's own database.
    pub fn chat(&self) -> Self {
        Self {
            client: self.client.clone(),
            foreground: self.foreground.clone(),
            database: named_database(CHAT_DATABASE_ENV, CHAT_DATABASE_FILE)
                .or_else(|| self.database.clone()),
            boards: self.boards.clone(),
        }
    }

    /// The client of the database that holds the cards and projects: the one that the company's
    /// document `BOARDS_DOC` names, else this one. The name never changes once it is written.
    pub async fn boards(&self) -> Result<Self, LastDbError> {
        if self.boards.get().is_none() {
            let row = self
                .read_one(
                    crate::schemas::SCHEMA_AGENT_DOC,
                    crate::company::COMPANY,
                    Some(BOARDS_DOC),
                )
                .await?;
            let Some(row) = row else {
                return Ok(self.clone());
            };
            let name = database_name(row.record["body_markdown"].as_str().unwrap_or_default())
                .ok_or_else(|| {
                    LastDbError::from(Error::Unexpected(format!(
                        "{BOARDS_DOC} does not hold a database name"
                    )))
                })?;
            let _ = self.boards.set(name);
        }
        Ok(Self {
            database: self.boards.get().cloned(),
            ..self.clone()
        })
    }

    /// This client names a database of its own, not the one `other` uses.
    pub fn is_separate_from(&self, other: &Self) -> bool {
        self.database.is_some() && self.database != other.database
    }

    /// Ask the node which app API it serves (`GET /app/v6/version`) and refuse when it is not the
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

    fn read_client(&self) -> &Client {
        FOREGROUND
            .try_with(|_| &self.foreground)
            .unwrap_or(&self.client)
    }

    /// A read list of any length: 64 reads per call, up to `READ_CONCURRENCY` calls in flight,
    /// one answer per read in order. Consumers decide when a snapshot needs a new read.
    async fn read_list(&self, reads: Vec<ReadItem>) -> Result<Vec<ReadResult>, LastDbError> {
        let reads: Vec<ReadItem> = reads
            .into_iter()
            .map(|read| in_database(read, self.database.as_ref()))
            .collect();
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
                    let client = self.read_client().clone();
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
            let mut list = ReadKeyList::new(SchemaName(schema.to_owned()));
            list.limit = Some(500);
            list.cursor = cursor.take();
            let read = ReadItem::KeyList(list);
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
                _ => return Err(Error::Unexpected("unknown key list result".to_owned()).into()),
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

    /// Several reads through the marked field `via` in one request: the first page of each
    /// (value, first `order_by` part, limit), in order.
    pub async fn read_ranges_via(
        &self,
        schema: &str,
        via: &str,
        reads: &[(&str, Option<&str>, Option<usize>)],
    ) -> Result<Vec<RangePage>, LastDbError> {
        let items = reads
            .iter()
            .map(|(hash, prefix, limit)| {
                range_read(
                    schema,
                    Some(hash),
                    *prefix,
                    Some(via),
                    None,
                    limit.unwrap_or(500),
                )
            })
            .collect();
        self.read_list(items)
            .await?
            .into_iter()
            .map(|answer| Ok(range_page(records_page(answer)?)))
            .collect()
    }

    /// `read_ranges_via` to the end: every record behind each (value, prefix), or the newest
    /// `limit` of them, in the order of the reads.
    pub async fn read_all_via(
        &self,
        schema: &str,
        via: &str,
        reads: &[(&str, Option<&str>, Option<usize>)],
    ) -> Result<Vec<StoredRecord>, LastDbError> {
        let mut out = Vec::new();
        for ((hash, prefix, limit), page) in reads
            .iter()
            .zip(self.read_ranges_via(schema, via, reads).await?)
        {
            let mut page = page;
            loop {
                out.extend(page.records);
                // A read with a limit wants the newest only; the others want every record.
                let Some(next) = page.next_cursor.filter(|_| limit.is_none()) else {
                    break;
                };
                page = self
                    .read_range_page(schema, hash, *prefix, Some(via), Some(&next), 500)
                    .await?;
            }
        }
        Ok(out)
    }

    /// The records behind one value of a marked field, page by page in its order, as long as
    /// `more` holds for the last record of a page.
    pub async fn read_via_while(
        &self,
        schema: &str,
        via: &str,
        value: &str,
        more: impl Fn(&StoredRecord) -> bool,
    ) -> Result<Vec<StoredRecord>, LastDbError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .read_range_page(schema, value, None, Some(via), cursor.as_deref(), 200)
                .await?;
            let go_on = page.records.last().is_some_and(&more);
            out.extend(page.records);
            cursor = page.next_cursor.filter(|_| go_on);
            if cursor.is_none() {
                return Ok(out);
            }
        }
    }

    /// One page of the records under `hash` whose range is from `start` (included) up to
    /// `end` (not included), in range order.
    pub async fn read_range_bounds(
        &self,
        schema: &str,
        hash: &str,
        start: &str,
        end: &str,
        limit: usize,
    ) -> Result<Vec<StoredRecord>, LastDbError> {
        let range = Range::Bounds(RangeBounds::new(
            hash.to_owned(),
            start.to_owned(),
            end.to_owned(),
        ));
        let mut read = ReadByRange::new(SchemaName(schema.to_owned()), range);
        read.limit = Some(limit.min(1000));
        Ok(self.read_range_item(ReadItem::ByRange(read)).await?.records)
    }

    /// Delete these records of one schema, each at the revision that was read, in one write.
    pub async fn delete_records(
        &self,
        schema: &str,
        records: &[StoredRecord],
    ) -> Result<(), LastDbError> {
        let mutations = records
            .iter()
            .map(|r| {
                mutation::delete(
                    schema,
                    key_of(&r.key.hash, r.key.range.as_deref()),
                    &r.revision,
                )
            })
            .collect();
        self.write_list(mutations).await.map(|_| ())
    }

    async fn read_range_item(&self, read: ReadItem) -> Result<RangePage, LastDbError> {
        let read = in_database(read, self.database.as_ref());
        let page = blocking(self.read_client(), move |c| {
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
            Some(page) => range_page(page),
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
        if mutations.len() > 1024 {
            return Err(
                Error::Request("an atomic write cannot exceed 1024 mutations".into()).into(),
            );
        }
        let mut request = WriteRequest::new(mutations);
        request.database = self.database.clone();
        let written = blocking(&self.client, move |c| c.write(&request, &CallOptions::NONE)).await;
        match written? {
            WriteReply::Applied(applied) => Ok(applied.revisions),
            WriteReply::Pending(_) => Err(Error::Unexpected(
                "the write became a proposal, not a commit".to_string(),
            )
            .into()),
            _ => Err(Error::Unexpected("unknown write result".to_owned()).into()),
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
                        inline_file: existing.as_ref().and_then(|e| e.inline_file.clone()),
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

    fn selector(&self) -> Option<DatabaseSelector> {
        self.database
            .as_ref()
            .map(|name| DatabaseSelector(name.0.clone()))
    }

    /// The database of this client as another app's command names it.
    pub fn database_selector(&self) -> Option<String> {
        self.database.as_ref().map(|name| name.0.clone())
    }

    fn grantee(node_key: &str) -> Result<GranteeSelector, LastDbError> {
        match GranteeSelector::parse(node_key) {
            Some(grantee @ GranteeSelector::Member(_)) => Ok(grantee),
            _ => Err(Error::Request("a node key is 64 lowercase hex characters".into()).into()),
        }
    }

    /// Place the app's schemas in this client's database (action `declare_schema`), as
    /// `lastdb --db <name> app prepare lastcorp` does. An upgrade of the app places them in the
    /// default database only. A schema that is there already stays, with its records.
    pub async fn place_schemas(&self) -> Result<(), LastDbError> {
        for schema in crate::schemas::all() {
            let schema: DatabasesSchema = serde_json::from_value(schema)
                .map_err(|e| Error::Request(format!("a schema of the manifest: {e}")))?;
            let mut request = DatabasesDeclareRequest::new(schema);
            request.database = self.selector();
            blocking(&self.client, move |c| {
                c.databases_declare_schema_action(&request, &CallOptions::NONE)
            })
            .await?;
        }
        Ok(())
    }

    /// The company's records are in a database that `LASTCORP_DATABASE` or `company-database`
    /// names, not in the default one.
    pub fn has_own_database(&self) -> bool {
        self.database.is_some()
    }

    /// Let the node with `node_key` write this client's database (`POST /app/v6/x/databases`,
    /// action `grant`). With `period_ms` the grant ends that long from now, else after the
    /// node's default period. With `renew_until_ms` the node renews the grant, one period at a
    /// time, until then; without it the grant ends by itself.
    /// A busy refusal is sent once more only, so that the caller answers soon.
    pub async fn grant_write(
        &self,
        node_key: &str,
        period_ms: Option<u64>,
        renew_until_ms: Option<u64>,
    ) -> Result<(), LastDbError> {
        let mut request = DatabasesGrantRequest::new(Self::grantee(node_key)?, Role::Write);
        request.database = self.selector();
        request.period_ms = period_ms;
        request.renew_until_ms = renew_until_ms;
        let options = CallOptions {
            retry: Some(Retry {
                attempts: 2,
                ..Retry::DEFAULT
            }),
            ..CallOptions::NONE
        };
        blocking(&self.client, move |c| {
            c.databases_grant_action(&request, &options)
        })
        .await?;
        Ok(())
    }

    /// Stop renewing the grant of the node with `node_key` (action `remove_member`). Its
    /// access ends at the end of the current grant period. `false`: it held no grant.
    pub async fn remove_member(&self, node_key: &str) -> Result<bool, LastDbError> {
        let mut request = DatabasesRemoveMemberRequest::new(Self::grantee(node_key)?);
        request.database = self.selector();
        let removed = blocking(&self.client, move |c| {
            c.databases_remove_member_action(&request, &CallOptions::NONE)
        })
        .await;
        match removed {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .api()
                    .is_some_and(|api| api.error.code == ErrorCode::NotFound) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The nodes that may use this client's database now (action `grants`).
    pub async fn members(&self) -> Result<Vec<Member>, LastDbError> {
        let mut request = DatabasesGrantsRequest::new();
        request.database = self.selector();
        let reply = blocking(&self.client, move |c| {
            c.databases_grants_action(&request, &CallOptions::NONE)
        })
        .await?;
        Ok(reply
            .members
            .into_iter()
            .map(|member| Member {
                key: member.signer,
                until_ms: member.until_ms,
                renew_until_ms: member.renew_until_ms,
            })
            .collect())
    }

    /// Read LastDB change stream (`POST /app/v6/x/changes`).
    pub async fn changes(
        &self,
        after: u64,
        schemas: Option<&[&str]>,
        limit: usize,
    ) -> Result<ChangesReply, LastDbError> {
        let mut request = ChangesRequest::new();
        request.database = self.database.clone();
        request.after = Some(after);
        request.limit = Some(limit.min(500));
        request.schemas = schemas.map(|list| list.iter().map(|s| s.to_string()).collect());
        Ok(blocking(self.read_client(), move |c| {
            c.changes(&request, &CallOptions::NONE)
        })
        .await?)
    }
}

/// One range read under `hash` (optional `prefix`, alternate key `via`, `cursor`). `hash` is
/// left out only in a read through a sorted field. With `via`, the `prefix` is the value of the
/// first ordered part of the marked field, sent as a one-element list; without `via` it is a
/// text prefix of the primary range.
fn range_page(page: ReadRecordsPage) -> RangePage {
    RangePage {
        records: page.records.into_iter().map(StoredRecord::from).collect(),
        next_cursor: page.next_cursor.filter(|c| !c.is_empty()),
    }
}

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
        (None, _, _) => Range::Sorted(RangeSorted::default()),
        (Some(h), None, _) => Range::All(RangeAll::new(h.to_owned())),
        (Some(h), Some(p), true) => {
            let mut part = RangeFieldPrefix::new(vec![OrderValue::String(p.to_owned())]);
            part.hash = Some(h.to_owned());
            Range::FieldPrefix(part)
        }
        (Some(h), Some(p), false) => Range::Prefix(RangePrefix::new(h.to_owned(), p.to_owned())),
    };
    let mut read = ReadByRange::new(SchemaName(schema.to_owned()), range);
    read.via = via.map(str::to_owned);
    read.limit = Some(limit.min(1000));
    read.cursor = cursor.filter(|c| !c.is_empty()).map(str::to_owned);
    ReadItem::ByRange(read)
}
