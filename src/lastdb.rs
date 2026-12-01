use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

#[derive(Clone, Debug)]
pub struct LastDbClient {
    socket_path: String,
    owner_socket_path: String,
    app_id: Option<String>,
    client_name: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyObj {
    pub hash: String,
    #[serde(default)]
    pub range: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredRecord {
    pub key: KeyObj,
    pub revision: String,
    pub record: Value,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteReply {
    pub written: usize,
    pub revisions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesReply {
    pub id: String,
    pub head: u64,
    pub through: u64,
    pub gap: bool,
    pub changes: Vec<Value>,
}

/// One range page request under one hash, for `read_range_pages`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RangeSpec {
    pub hash: String,
    pub prefix: Option<String>,
    pub via: Option<String>,
    pub cursor: Option<String>,
    pub limit: usize,
}

/// One bounded range-read page and the opaque cursor for the following page.
#[derive(Debug, Clone, Default)]
pub struct RangePage {
    pub records: Vec<StoredRecord>,
    pub next_cursor: Option<String>,
}

/// The owner socket path as the `lastdb` CLI reports it: `lastdb status --json`, key `socket`.
/// Both the build before and the build after the home move report it. The inherited socket
/// variables are removed so the CLI resolves the owner socket from the home, not the app socket.
fn owner_socket_from_cli() -> Option<String> {
    let out = std::process::Command::new("lastdb")
        .args(["status", "--json"])
        .env_remove("LASTDB_SOCKET_PATH")
        .env_remove("FOLDDB_SOCKET_PATH")
        .output()
        .ok()?;
    let reply: Value = serde_json::from_slice(&out.stdout).ok()?;
    reply.get("socket")?.as_str().map(String::from)
}

impl LastDbClient {
    pub fn from_env() -> Self {
        // The launcher (`lastdb app run`, through the ~/.local/bin link) gives the app socket in
        // LASTDB_SOCKET_PATH. Without it (a standalone run) ask the `lastdb` CLI where the owner
        // socket is. This program does not build the socket path: the layout of the home belongs
        // to the installed LastDB build.
        let explicit = env::var("LASTDB_SOCKET_PATH").ok().filter(|p| !p.trim().is_empty());
        let owner_socket_path = match &explicit {
            Some(path) => path.clone(),
            None => owner_socket_from_cli()
                .unwrap_or_else(|| "(`lastdb status --json` reported no socket)".to_string()),
        };
        let socket_path = explicit.unwrap_or_else(|| owner_socket_path.clone());
        let app_id = env::var("LASTDB_APP").ok().filter(|s| !s.trim().is_empty());

        Self {
            socket_path,
            owner_socket_path,
            app_id,
            client_name: "lastcorp".to_string(),
            watch: Arc::new(crate::change_watch::ChangeWatch::new()),
        }
    }

    /// Dashboard change detection: page versions and the changes-list position.
    pub fn change_watch(&self) -> &crate::change_watch::ChangeWatch {
        &self.watch
    }

    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    async fn raw_http(
        &self,
        use_owner_socket: bool,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>), LastDbError> {
        let target_sock = if use_owner_socket {
            &self.owner_socket_path
        } else {
            &self.socket_path
        };

        let mut stream = UnixStream::connect(target_sock).await.map_err(|e| LastDbError {
            status: 503,
            code: "socket_error".to_string(),
            message: format!("failed to connect to {}: {}", target_sock, e),
            index: None,
            reason: None,
        })?;

        let identity_header = if !use_owner_socket {
            if let Some(app) = &self.app_id {
                format!("X-LastDB-App: {}\r\n", app)
            } else {
                format!("X-LastDB-Client: {}\r\n", self.client_name)
            }
        } else {
            format!("X-LastDB-Client: {}\r\n", self.client_name)
        };

        let payload = body.unwrap_or(&[]);
        let content_headers = if body.is_some() {
            format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            )
        } else {
            String::new()
        };

        // Replies run to hundreds of KB; a 1 MiB receive buffer lets the node drain a reply
        // without waiting on us between small reads. Best effort: the kernel may clamp it.
        let _ = socket2::SockRef::from(&stream).set_recv_buffer_size(1 << 20);

        let header_block = format!(
            "{} {} HTTP/1.1\r\nHost: localhost\r\n{}{}Connection: close\r\n\r\n",
            method, path, identity_header, content_headers
        );

        // Headers and body go out in one write.
        let mut request = Vec::with_capacity(header_block.len() + payload.len());
        request.extend_from_slice(header_block.as_bytes());
        request.extend_from_slice(payload);
        stream.write_all(&request).await.map_err(|e| LastDbError {
            status: 503,
            code: "socket_write_error".to_string(),
            message: e.to_string(),
            index: None,
            reason: None,
        })?;

        let mut raw = Vec::with_capacity(64 * 1024);
        stream.read_to_end(&mut raw).await.map_err(|e| LastDbError {
            status: 503,
            code: "socket_read_error".to_string(),
            message: e.to_string(),
            index: None,
            reason: None,
        })?;

        parse_http_response(&raw)
    }

    async fn request_json(
        &self,
        use_owner_socket: bool,
        method: &str,
        path: &str,
        body: Option<&Value>,
        retry_on_busy: bool,
    ) -> Result<Value, LastDbError> {
        let encoded = match body {
            Some(v) => Some(serde_json::to_vec(v).map_err(|e| LastDbError {
                status: 400,
                code: "serialize_error".to_string(),
                message: e.to_string(),
                index: None,
                reason: None,
            })?),
            None => None,
        };

        let mut attempt = 0u32;
        loop {
            let (status, resp_bytes) = self
                .raw_http(use_owner_socket, method, path, encoded.as_deref())
                .await?;

            if (200..300).contains(&status) {
                if resp_bytes.is_empty() {
                    return Ok(json!({}));
                }
                return serde_json::from_slice::<Value>(&resp_bytes).map_err(|e| LastDbError {
                    status,
                    code: "invalid_json_reply".to_string(),
                    message: format!(
                        "{}: {}",
                        e,
                        String::from_utf8_lossy(&resp_bytes[..resp_bytes.len().min(240)])
                    ),
                    index: None,
                    reason: None,
                });
            }

            let err = parse_error_envelope(status, &resp_bytes);
            if retry_on_busy && (status == 503 || err.code == "busy") && attempt < 3 {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(120 * attempt as u64)).await;
                continue;
            }
            return Err(err);
        }
    }

    /// Owner-socket schema declaration for local development (`POST /api/apps/declare-schema`).
    pub async fn declare_schema(&self, app_id: &str, schema: Value) -> Result<Value, LastDbError> {
        let req = json!({
            "app_id": app_id,
            "schema": schema,
        });
        self.request_json(true, "POST", "/api/apps/declare-schema", Some(&req), true)
            .await
    }

    /// Core batched `/v1/read` (chunks of <=64 items, one call per chunk, in order).
    /// last-corp keeps no copy of records: every read goes to LastDB, whose warm set is the
    /// only cache. App code uses the keyed and range reads below, not this.
    pub async fn read_batch(&self, reads: Vec<Value>) -> Result<Vec<Value>, LastDbError> {
        if reads.is_empty() {
            return Ok(Vec::new());
        }
        let mut all_results = Vec::with_capacity(reads.len());
        for chunk in reads.chunks(64) {
            all_results.extend(self.read_chunk(chunk.to_vec()).await?);
        }
        Ok(all_results)
    }

    async fn read_chunk(&self, chunk: Vec<Value>) -> Result<Vec<Value>, LastDbError> {
        let req = json!({ "reads": chunk });
        let reply = self
            .request_json(false, "POST", "/v1/read", Some(&req), true)
            .await?;
        Ok(reply
            .get("results")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// Records by key: 64 keys per `/v1/read`, up to `READ_CONCURRENCY` calls in flight.
    /// One entry per key, in key order; `None` when the record does not exist.
    async fn read_keyed_items(&self, items: Vec<Value>) -> Result<Vec<Option<StoredRecord>>, LastDbError> {
        let chunks: Vec<Vec<Value>> = items.chunks(64).map(|c| c.to_vec()).collect();
        let mut out = Vec::with_capacity(items.len());
        for group in chunks.chunks(READ_CONCURRENCY) {
            let mut handles = Vec::with_capacity(group.len());
            for chunk in group {
                let db = self.clone();
                let chunk = chunk.clone();
                handles.push(tokio::spawn(async move { db.read_chunk(chunk).await }));
            }
            for h in handles {
                let results = h.await.map_err(|e| LastDbError {
                    status: 500,
                    code: "join_error".to_string(),
                    message: e.to_string(),
                    index: None,
                    reason: None,
                })??;
                for res in results {
                    if let Some(err) = item_error(&res, "read failed") {
                        if err.code == "not_found" {
                            out.push(None);
                            continue;
                        }
                        return Err(err);
                    }
                    out.push(parse_records_from_result(&res).into_iter().next());
                }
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
        let items: Vec<Value> = keys
            .iter()
            .map(|(schema, hash, range)| {
                crate::change_watch::note_dep(crate::change_watch::ReadDep::Hash(
                    schema.to_string(),
                    hash.to_string(),
                ));
                json!({ "schema": schema, "key": key_json(hash, *range) })
            })
            .collect();
        self.read_keyed_items(items).await
    }

    /// List all primary keys of a schema using `keys_only: true` cursor pagination.
    pub async fn list_all_keys(&self, schema: &str) -> Result<Vec<KeyObj>, LastDbError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut item = json!({
                "schema": schema,
                "keys_only": true,
                "limit": 500,
            });
            if let Some(c) = &cursor {
                item["cursor"] = Value::String(c.clone());
            }
            let results = self.read_batch(vec![item]).await?;
            let Some(first) = results.into_iter().next() else {
                break;
            };
            if let Some(err) = first.get("error") {
                return Err(LastDbError {
                    status: 400,
                    code: err
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("read_error")
                        .to_string(),
                    message: err
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("keys_only read failed")
                        .to_string(),
                    index: None,
                    reason: None,
                });
            }
            if let Some(keys) = first.get("keys").and_then(|v| v.as_array()) {
                for k in keys {
                    if let Ok(parsed) = serde_json::from_value::<KeyObj>(k.clone()) {
                        out.push(parsed);
                    }
                }
            }
            match first.get("next_cursor").and_then(|v| v.as_str()) {
                Some(next) if !next.is_empty() => cursor = Some(next.to_string()),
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
        let items: Vec<Value> = keys
            .iter()
            .map(|k| json!({ "schema": schema, "key": key_json(&k.hash, k.range.as_deref()) }))
            .collect();
        Ok(self.read_keyed_items(items).await?.into_iter().flatten().collect())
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
    /// `prefix` is the value of the first `order_by` part. A read LastDB refuses with
    /// "alternate key filling" is sent again.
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
        let item = range_read_item(schema, Some(hash), prefix, via, cursor, limit, false);
        self.read_range_item(item).await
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
        let item = range_read_item(schema, None, None, Some(via), cursor, limit, false);
        self.read_range_item(item).await
    }

    async fn read_range_item(&self, item: Value) -> Result<RangePage, LastDbError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let results = self.read_batch(vec![item.clone()]).await;
            let outcome = match results {
                Ok(results) => match results.into_iter().next() {
                    Some(first) => parse_range_page_result(&first),
                    None => return Ok(RangePage::default()),
                },
                Err(e) => Err(e),
            };
            match outcome {
                Err(e) if is_key_filling(&e) && attempt < KEY_FILLING_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                other => return other,
            }
        }
    }

    /// Several range pages of one schema in one batched `/v1/read` (records in the reply).
    /// One result per spec, in spec order.
    #[allow(dead_code)]
    pub async fn read_range_pages(
        &self,
        schema: &str,
        specs: &[RangeSpec],
    ) -> Vec<Result<RangePage, LastDbError>> {
        let items: Vec<Value> = specs
            .iter()
            .map(|s| {
                crate::change_watch::note_range_dep(schema, &s.hash, s.via.as_deref());
                range_read_item(
                    schema,
                    Some(&s.hash),
                    s.prefix.as_deref(),
                    s.via.as_deref(),
                    s.cursor.as_deref(),
                    s.limit,
                    false,
                )
            })
            .collect();
        match self.read_batch(items).await {
            Ok(results) => specs
                .iter()
                .enumerate()
                .map(|(i, _)| match results.get(i) {
                    Some(item) => parse_range_page_result(item),
                    None => Ok(RangePage::default()),
                })
                .collect(),
            Err(e) => specs.iter().map(|_| Err(e.clone())).collect(),
        }
    }

    /// Core conditional `/v1/write`. Every WorkItem create/replace gets its `finished` and
    /// `finished_at` fields here (see `work_index.rs`), so no writer can leave them out. The
    /// app sends no alternate key values: LastDB computes the entries of marked fields.
    pub async fn write_mutations(&self, mut mutations: Vec<Value>) -> Result<WriteReply, LastDbError> {
        crate::work_index::complete_work_fields(&mut mutations);
        if mutations.is_empty() {
            return Ok(WriteReply {
                written: 0,
                revisions: Vec::new(),
            });
        }
        let req = json!({ "mutations": mutations });
        let reply = self
            .request_json(false, "POST", "/v1/write", Some(&req), false)
            .await;
        // The next dashboard version answer polls past this write (see `change_watch.rs`).
        self.watch.note_write();
        let reply = reply?;
        serde_json::from_value::<WriteReply>(reply).map_err(|e| LastDbError {
            status: 500,
            code: "decode_write_reply".to_string(),
            message: e.to_string(),
            index: None,
            reason: None,
        })
    }

    /// Create a brand-new record (`op: "create"`).
    pub async fn create_record(
        &self,
        schema: &str,
        hash: &str,
        range: Option<&str>,
        record: Value,
    ) -> Result<String, LastDbError> {
        let key = match range {
            Some(r) => json!({ "hash": hash, "range": r }),
            None => json!({ "hash": hash }),
        };
        let m = json!({
            "schema": schema,
            "op": "create",
            "key": key,
            "record": record,
        });
        let reply = self.write_mutations(vec![m]).await?;
        Ok(reply.revisions.into_iter().next().unwrap_or_default())
    }

    /// Conditional read-modify-write (`create` when absent, `replace` at `revision` when present).
    /// On 409 conflict (`exists`, `absent`, `revision`), re-reads current state and resolves cleanly.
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
            let key = match range {
                Some(r) => json!({ "hash": hash, "range": r }),
                None => json!({ "hash": hash }),
            };

            let mutation = match &existing {
                None => json!({
                    "schema": schema,
                    "op": "create",
                    "key": key,
                    "record": new_record.clone(),
                }),
                Some(cur) => json!({
                    "schema": schema,
                    "op": "replace",
                    "key": key,
                    "revision": cur.revision,
                    "record": new_record.clone(),
                }),
            };

            match self.write_mutations(vec![mutation]).await {
                Ok(reply) => {
                    let rev = reply.revisions.into_iter().next().unwrap_or_default();
                    let created = existing.is_none();
                    let stored = StoredRecord {
                        key: KeyObj {
                            hash: hash.to_string(),
                            range: range.map(|s| s.to_string()),
                        },
                        revision: rev,
                        record: new_record,
                        created_by: existing.as_ref().and_then(|e| e.created_by.clone()),
                        updated_by: None,
                    };
                    return Ok((stored, created));
                }
                Err(err) if err.status == 409 || err.code == "conflict" => {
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
            message: format!("exceeded conditional conflict resolution attempts for {}/{}", schema, hash),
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
        let mut req = json!({
            "after": after,
            "limit": limit.min(500),
        });
        if let Some(list) = schemas {
            req["schemas"] = json!(list);
        }
        let reply = self
            .request_json(false, "POST", "/v1/x/changes", Some(&req), true)
            .await?;
        serde_json::from_value::<ChangesReply>(reply).map_err(|e| LastDbError {
            status: 500,
            code: "decode_changes_reply".to_string(),
            message: e.to_string(),
            index: None,
            reason: None,
        })
    }
}

/// Batched `/v1/read` calls in flight for one keyed read.
const READ_CONCURRENCY: usize = 4;

fn key_json(hash: &str, range: Option<&str>) -> Value {
    match range {
        Some(r) => json!({ "hash": hash, "range": r }),
        None => json!({ "hash": hash }),
    }
}

/// One `/v1/read` range item under `hash` (optional `prefix`, alternate key `via`, `cursor`).
/// A range read item. `hash` is left out only in a read through a sorted field. With `via`, the
/// `prefix` is the value of the first ordered part of the marked field, sent as a one-element
/// list; without `via` it is a text prefix of the primary range.
pub(crate) fn range_read_item(
    schema: &str,
    hash: Option<&str>,
    prefix: Option<&str>,
    via: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
    keys_only: bool,
) -> Value {
    let mut range = serde_json::Map::new();
    if let Some(h) = hash {
        range.insert("hash".to_string(), json!(h));
    }
    match prefix {
        Some(p) if !p.is_empty() => {
            let value = if via.is_some() { json!([p]) } else { json!(p) };
            range.insert("prefix".to_string(), value);
        }
        _ => {}
    }
    let mut item = json!({
        "schema": schema,
        "range": Value::Object(range),
        "limit": limit.min(1000),
    });
    if keys_only {
        item["keys_only"] = Value::Bool(true);
    }
    if let Some(v) = via {
        item["via"] = Value::String(v.to_string());
    }
    if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
        item["cursor"] = Value::String(cursor.to_string());
    }
    item
}

/// LastDB refused a read through a marked field it is still filling; the read is sent again.
fn is_key_filling(e: &LastDbError) -> bool {
    e.message.contains("alternate key filling")
}

/// Most sends of one read that LastDB refuses with "alternate key filling" (1 s apart).
const KEY_FILLING_ATTEMPTS: usize = 30;

fn item_error(item: &Value, fallback: &str) -> Option<LastDbError> {
    let err = item.get("error")?;
    Some(LastDbError {
        status: 400,
        code: err
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("read_error")
            .to_string(),
        message: err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or(fallback)
            .to_string(),
        index: None,
        reason: None,
    })
}

fn item_next_cursor(item: &Value) -> Option<String> {
    item.get("next_cursor")
        .and_then(|v| v.as_str())
        .filter(|c| !c.is_empty())
        .map(ToOwned::to_owned)
}

/// The records and next cursor of one range result.
fn parse_range_page_result(item: &Value) -> Result<RangePage, LastDbError> {
    if let Some(e) = item_error(item, "range read failed") {
        return Err(e);
    }
    Ok(RangePage {
        records: parse_records_from_result(item),
        next_cursor: item_next_cursor(item),
    })
}

pub(crate) fn parse_records_from_result(item: &Value) -> Vec<StoredRecord> {
    item.get("records")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| serde_json::from_value::<StoredRecord>(r.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_error_envelope(status: u16, body: &[u8]) -> LastDbError {
    if let Ok(val) = serde_json::from_slice::<Value>(body) {
        if let Some(err) = val.get("error") {
            return LastDbError {
                status,
                code: err
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("error")
                    .to_string(),
                message: err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("request refused")
                    .to_string(),
                index: err.get("index").and_then(|v| v.as_u64()).map(|n| n as usize),
                reason: err
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            };
        }
    }
    LastDbError {
        status,
        code: format!("http_{}", status),
        message: String::from_utf8_lossy(body).trim().to_string(),
        index: None,
        reason: None,
    }
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), LastDbError> {
    let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(LastDbError {
            status: 502,
            code: "malformed_http".to_string(),
            message: "missing HTTP header terminator from LastDB socket".to_string(),
            index: None,
            reason: None,
        });
    };

    let head_str = String::from_utf8_lossy(&raw[..sep]);
    let mut lines = head_str.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(500);

    let is_chunked = lines.any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });

    let body_slice = &raw[sep + 4..];
    let body = if is_chunked {
        decode_chunked(body_slice)
    } else {
        body_slice.to_vec()
    };

    Ok((status, body))
}

fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while !input.is_empty() {
        let Some(line_end) = input.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_hex = String::from_utf8_lossy(&input[..line_end]);
        let size_token = size_hex.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(size_token, 16) else {
            break;
        };
        if chunk_len == 0 {
            break;
        }
        let start = line_end + 2;
        if input.len() < start + chunk_len {
            out.extend_from_slice(&input[start..]);
            break;
        }
        out.extend_from_slice(&input[start..start + chunk_len]);
        let next = start + chunk_len + 2;
        if input.len() <= next {
            break;
        }
        input = &input[next..];
    }
    out
}
