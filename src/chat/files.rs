//! The company's files for a phone, which holds only the chat database: each of the newest
//! files as one record with the file attached, and an index record that lists them.
//!
//! LastDB links a record's `file` to the original path and does not copy it. So the bytes of
//! a published file are written once to a folder of this computer, and stay there.
use super::records::text;
use super::{Bridge, RETRY};
use crate::company::COMPANY;
use crate::files::{self, Document};
use crate::lastdb::{mutation, LastDbError, StoredRecord};
use crate::schemas::SCHEMA_CHAT_FILE;
use crate::shifts::Runtime;
use crate::time_util::{format_rfc3339_millis, now_epoch_ms};
use lastdb_api::FileLink;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use tokio::time::Instant;

/// The newest files that are published and listed.
const LISTED: usize = 200;
/// The files attached in one step. Mirroring and delivery run between steps, so a backlog
/// of files does not hold up messages.
const BATCH: usize = 4;
/// The largest file a record can name: 32 MiB less 29 bytes of LastDB's sealing.
const MAX_ATTACHED: usize = 32 * 1024 * 1024 - 29;
const INDEX_RANGE: &str = "index";
const FILE_HASH: &str = "file";

/// What the bridge's loop keeps between passes about published files.
#[derive(Default)]
pub(super) struct Publisher {
    /// A file may have been saved since the last complete publication.
    due: bool,
    started: bool,
    retry_at: Option<Instant>,
    /// Ids whose file record exists.
    published: HashSet<String>,
    /// Ids that can never be attached. They are not tried again.
    refused: HashSet<String>,
    /// The stored index, once read: `files_json` and `total`.
    index: Option<(String, String)>,
    /// Files already reported as failed.
    reported: HashSet<String>,
    /// The last error line of the step, so that a retry does not print it again.
    logged: String,
    /// New files this step may still attach, and whether it left some for the next step.
    budget: usize,
    more: bool,
}

impl Publisher {
    /// Publish what is new. Nothing is done unless the chat database is a database of its
    /// own: only that one reaches a phone. A failure is tried again after `RETRY`.
    pub(super) async fn step(&mut self, bridge: &Bridge, rt: &Runtime, saved: bool) {
        if !bridge.db.is_separate_from(&rt.db) {
            return;
        }
        self.due |= saved || !self.started;
        self.started = true;
        if !self.due || self.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        match self.publish(bridge, rt).await {
            Ok(()) => {
                self.due = self.more;
                self.retry_at = None;
                self.logged.clear();
            }
            Err(e) => {
                self.retry_at = Some(Instant::now() + RETRY);
                let line = format!("lastcorp: chat: files: {}: {}", e.code, e.message);
                if self.logged != line {
                    eprintln!("{line}");
                    self.logged = line;
                }
            }
        }
    }

    async fn publish(&mut self, bridge: &Bridge, rt: &Runtime) -> Result<(), LastDbError> {
        // The index is read first: what it lists has a file record already, and a chat
        // database that does not hold the schema fails here, before any file is read.
        if self.index.is_none() {
            let row = bridge
                .db
                .read_one(SCHEMA_CHAT_FILE, COMPANY, Some(INDEX_RANGE))
                .await?;
            let stored = row.map(|r| (text(&r.record, "files_json"), text(&r.record, "total")));
            if let Some((files_json, _)) = &stored {
                let listed: Vec<Value> = serde_json::from_str(files_json).unwrap_or_default();
                self.published
                    .extend(listed.iter().map(|entry| text(entry, "id")));
            }
            self.index = Some(stored.unwrap_or_default());
        }
        let mut entries = files::list(&rt.db).await?;
        let total = entries.len().to_string();
        entries.sort_by(|a, b| {
            (text(&b.record, "updated_at"), &b.key.range)
                .cmp(&(text(&a.record, "updated_at"), &a.key.range))
        });
        // One file that fails does not stop the others. The first error is the answer.
        let mut failed = None;
        let mut listed = Vec::new();
        self.budget = BATCH;
        self.more = false;
        for row in entries.iter().take(LISTED) {
            match self.publish_one(bridge, rt, row).await {
                Ok(Some(entry)) => listed.push(entry),
                Ok(None) => {}
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        let files_json = Value::Array(listed).to_string();
        let index = Some((files_json.clone(), total.clone()));
        if self.index != index {
            let record = json!({"files_json": files_json, "total": total,
                "updated_at": format_rfc3339_millis(now_epoch_ms())});
            bridge
                .db
                .upsert_with(SCHEMA_CHAT_FILE, COMPANY, Some(INDEX_RANGE), |_| {
                    record.clone()
                })
                .await?;
            self.index = index;
        }
        failed.map_or(Ok(()), Err)
    }

    /// The index entry of one company file, after its file record exists. `None`: the file
    /// is left out for good.
    async fn publish_one(
        &mut self,
        bridge: &Bridge,
        rt: &Runtime,
        row: &StoredRecord,
    ) -> Result<Option<Value>, LastDbError> {
        let doc = files::metadata(row).inspect_err(|e| {
            self.report(row.key.range.as_deref().unwrap_or(""), e);
        })?;
        let id = doc.id();
        let created_at = text(&row.record, "updated_at");
        let media_type = media_type(&doc.name);
        if !self.published.contains(&id) {
            if self.refused.contains(&id) {
                return Ok(None);
            }
            if self.budget == 0 {
                // Listed once a later step has attached it.
                self.more = true;
                return Ok(None);
            }
            self.budget -= 1;
            match attach(bridge, rt, &doc, &id, &created_at, media_type).await {
                Ok(()) => {
                    self.published.insert(id.clone());
                }
                Err(e) => {
                    self.report(&id, &e);
                    if e.code == "too_large" {
                        self.refused.insert(id);
                        return Ok(None);
                    }
                    return Err(e);
                }
            }
        }
        Ok(Some(
            json!({"id": id, "name": doc.name, "agent_id": doc.agent, "size": doc.size,
            "created_at": created_at, "media_type": media_type}),
        ))
    }

    fn report(&mut self, id: &str, e: &LastDbError) {
        if self.reported.insert(id.to_string()) {
            eprintln!("lastcorp: chat: file {id}: {}", e.code);
        }
    }
}

/// Create the record (`file`, `id`) with the file attached. A record that is already there
/// counts as done: it is never replaced.
async fn attach(
    bridge: &Bridge,
    rt: &Runtime,
    doc: &Document,
    id: &str,
    created_at: &str,
    media_type: &str,
) -> Result<(), LastDbError> {
    if doc.size > MAX_ATTACHED {
        return Err(crate::company::error(
            413,
            "too_large",
            "The file is too large to attach to a record",
        ));
    }
    let bytes = files::contents(&rt.db, doc).await?;
    let path = keep(&originals(), id, &bytes).map_err(|e| {
        crate::company::error(422, "file_io", format!("Cannot keep a file: {}", e.kind()))
    })?;
    let mut link = FileLink::new(path.to_string_lossy().into_owned());
    link.name = Some(doc.name.clone());
    link.media_type = Some(media_type.to_string());
    let record = json!({"id": id, "name": doc.name, "agent_id": doc.agent,
        "size": doc.size.to_string(), "sha256": doc.sha256, "media_type": media_type,
        "created_at": created_at});
    let mut write = mutation::create(
        SCHEMA_CHAT_FILE,
        mutation::key_range(FILE_HASH, id),
        mutation::object(record)?,
    );
    if let WriteItem::Create(create) = &mut write {
        create.file = Some(link);
    }
    match bridge.db.write_list(vec![write]).await {
        Ok(_) => Ok(()),
        Err(e) if e.is_conflict() => Ok(()),
        Err(e) => {
            // A refusal says that no record names the copy. After any other error the
            // write may have happened, so the copy stays.
            if e.status < 500 {
                let _ = std::fs::remove_file(&path);
            }
            Err(e)
        }
    }
}

/// The folder of the originals that the file records link to.
fn originals() -> PathBuf {
    crate::config_env::worktree_root().join("chat-files")
}

/// Write `bytes` as `<dir>/<id>`, readable by this user only. The id names the content, so a
/// copy that is already whole stays as it is.
fn keep(dir: &Path, id: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let path = dir.join(id);
    if std::fs::read(&path).is_ok_and(|kept| kept == bytes) {
        return Ok(path);
    }
    let staged = dir.join(format!("{id}.{}", uuid::Uuid::new_v4()));
    let written = std::fs::OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&staged)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| std::fs::rename(&staged, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    written.map(|()| path)
}

/// The media type that the file's name extension says.
fn media_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension.to_ascii_lowercase().as_str() {
        "md" => "text/markdown",
        "txt" => "text/plain",
        "json" => "application/json",
        "html" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "csv" => "text/csv",
        _ => "application/octet-stream",
    }
}
