//! Immutable deliverables in the selected LastDB. AgentDoc's file/ prefix is separate
//! from agents and notes. Listing documents never fetches their binary parts.
mod desk;
mod web;

use crate::company::{doc_record, error, COMPANY};
use crate::lastdb::{mutation, LastDbClient, LastDbError, StoredRecord};
use crate::schemas::SCHEMA_AGENT_DOC as DOC;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use lastdb_api::{limits::MAX_INLINE_FILE_BYTES as PART, FileLink};
use lastdb_app_client::WriteItem;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

pub use desk::{publish, report, snapshot};
pub use web::{router, serve};

pub const MAX_BYTES: usize = 32 * 1024 * 1024;
const BATCH: usize = 8;
type Result<T> = std::result::Result<T, LastDbError>;

#[derive(Serialize, Deserialize, PartialEq)]
pub struct Document {
    pub name: String,
    pub agent: String,
    pub size: usize,
    pub sha256: String,
}

impl Document {
    pub fn id(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(self.agent.as_bytes());
        hash.update([0]);
        hash.update(self.name.as_bytes());
        hash.update([0]);
        hash.update(self.sha256.as_bytes());
        format!("{:x}", hash.finalize())
    }

    pub fn link(&self) -> String {
        let label = self.name.replace(['[', ']', '\\', '`'], "_");
        format!("[{label}](/files/{})", self.id())
    }

    fn count(&self) -> usize {
        self.size.div_ceil(PART).max(1)
    }
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn invalid() -> LastDbError {
    error(
        409,
        "file_incomplete",
        "File is incomplete or failed verification. Retry after sync.",
    )
}

/// The start of the range of a file's directory entry, under the company's hash.
const ENTRY: &str = "file/";

/// A written `AgentDoc` key that may be a file's directory entry. A part of the change that
/// is not named counts as a match.
pub fn is_entry_key(hash: Option<&str>, range: Option<&str>) -> bool {
    hash.is_none_or(|h| h == COMPANY) && range.is_none_or(|r| r.starts_with(ENTRY))
}

/// Every directory entry, in key order. No file part is read.
pub async fn list(db: &LastDbClient) -> Result<Vec<StoredRecord>> {
    let mut cursor = None;
    let mut entries = Vec::new();
    loop {
        let page = db
            .read_range_page(DOC, COMPANY, Some(ENTRY), None, cursor.as_deref(), 200)
            .await?;
        entries.extend(page.records);
        let Some(next) = page.next_cursor else {
            return Ok(entries);
        };
        cursor = Some(next);
    }
}

/// The file that a directory entry describes.
pub fn metadata(row: &StoredRecord) -> Result<Document> {
    let doc: Document =
        serde_json::from_str(row.record["body_markdown"].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
    let slug = format!("file/{}", doc.id());
    if row.record["doc_kind"] != "file"
        || row.key.range.as_ref() != Some(&slug)
        || !valid_name(&doc.name)
        || doc.size > MAX_BYTES
    {
        return Err(invalid());
    }
    Ok(doc)
}

fn io_error(e: std::io::Error) -> LastDbError {
    error(
        422,
        "file_io",
        format!("Cannot process deliverable: {}", e.kind()),
    )
}

// App API 6 takes a path even for inline bytes. Only the node sees these private,
// short-lived snapshots. A file link to an agent's working copy would not be durable.
struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Staging {
    fn new() -> Result<Self> {
        let root = PathBuf::from("/tmp");
        let dir = root.join(format!("lc-file-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(io_error)?;
        Ok(Self(dir))
    }

    fn part(&self, doc: &Document, index: usize, bytes: &[u8]) -> Result<WriteItem> {
        use std::io::Write;
        let path = self.0.join(index.to_string());
        std::fs::OpenOptions::new()
            .create_new(true)
            .mode(0o600)
            .write(true)
            .open(&path)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(io_error)?;
        let mut file = FileLink::new(path.to_str().ok_or_else(invalid)?.into());
        file.name = Some(doc.name.clone());
        let hash = format!("file/{}", doc.id());
        let slug = index.to_string();
        let fields = doc_record(&hash, &slug, "file_part", &doc.name, "", &doc.agent);
        let mut write = mutation::create(
            DOC,
            mutation::key_range(&hash, &slug),
            mutation::object(fields)?,
        );
        if let WriteItem::Create(create) = &mut write {
            create.inline_file = Some(file);
        }
        Ok(write)
    }
}

async fn parts(
    db: &LastDbClient,
    doc: &Document,
    start: usize,
) -> Result<Vec<Option<StoredRecord>>> {
    let hash = format!("file/{}", doc.id());
    let slugs: Vec<_> = (start..(start + BATCH).min(doc.count()))
        .map(|i| i.to_string())
        .collect();
    let keys: Vec<_> = slugs
        .iter()
        .map(|s| (DOC, hash.as_str(), Some(s.as_str())))
        .collect();
    let rows = db.read_keys(&keys).await?;
    if rows.len() != keys.len() {
        return Err(invalid());
    }
    Ok(rows)
}

fn decode(row: StoredRecord) -> Result<Vec<u8>> {
    let file = row.inline_file.ok_or_else(invalid)?;
    let bytes = STANDARD.decode(file.data).map_err(|_| invalid())?;
    if bytes.len() > PART
        || file.size != bytes.len() as u64
        || format!("{:x}", Sha256::digest(&bytes)) != file.blob_id
    {
        return Err(invalid());
    }
    Ok(bytes)
}

/// The bytes of a file, read from its parts and checked against its digest.
pub async fn contents(db: &LastDbClient, doc: &Document) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(doc.size);
    for start in (0..doc.count()).step_by(BATCH) {
        for row in parts(db, doc, start).await? {
            bytes.extend(decode(row.ok_or_else(invalid)?)?);
        }
    }
    if bytes.len() != doc.size || format!("{:x}", Sha256::digest(&bytes)) != doc.sha256 {
        return Err(invalid());
    }
    Ok(bytes)
}

/// One file by its ID, checked against its digest.
pub async fn load(db: &LastDbClient, id: &str) -> Result<(Document, Vec<u8>)> {
    let missing = || error(404, "file_missing", "File not found in this database");
    if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(missing());
    }
    let row = db
        .read_one(DOC, COMPANY, Some(&format!("file/{id}")))
        .await?
        .ok_or_else(missing)?;
    let doc = metadata(&row)?;
    let bytes = contents(db, &doc).await?;
    Ok((doc, bytes))
}

pub async fn save(db: &LastDbClient, agent: &str, name: &str, bytes: &[u8]) -> Result<Document> {
    if !valid_name(name) {
        return Err(error(
            400,
            "file_name",
            "Provide a single, visible filename",
        ));
    }
    if bytes.len() > MAX_BYTES {
        return Err(error(
            413,
            "file_size",
            "Deliverables can be at most 32 MiB",
        ));
    }
    let doc = Document {
        name: name.into(),
        agent: agent.into(),
        size: bytes.len(),
        sha256: format!("{:x}", Sha256::digest(bytes)),
    };
    let slug = format!("file/{}", doc.id());
    if let Some(row) = db.read_one(DOC, COMPANY, Some(&slug)).await? {
        if metadata(&row)? != doc {
            return Err(invalid());
        }
        contents(db, &doc).await?;
        return Ok(doc);
    }
    // Bounded, atomic batches. An interrupted publish can reuse existing parts.
    // The directory entry (and the link) only appears after a verified readback.
    for start in (0..doc.count()).step_by(BATCH) {
        let staging = Staging::new()?;
        let mut writes = Vec::new();
        for (offset, row) in parts(db, &doc, start).await?.into_iter().enumerate() {
            let index = start + offset;
            let chunk = &bytes[index * PART..((index + 1) * PART).min(bytes.len())];
            if let Some(existing) = row {
                if decode(existing)? != chunk {
                    return Err(invalid());
                }
            } else {
                writes.push(staging.part(&doc, index, chunk)?);
            }
        }
        if !writes.is_empty() {
            if let Err(e) = db.write_list(writes).await {
                if !e.is_conflict() {
                    return Err(e);
                }
            }
        }
    }
    contents(db, &doc).await?;
    let json = serde_json::to_string(&doc).map_err(|_| invalid())?;
    let record = doc_record(COMPANY, &slug, "file", name, &json, agent);
    if let Err(e) = db.create_record(DOC, COMPANY, Some(&slug), record).await {
        if !e.is_conflict() {
            return Err(e);
        }
        let row = db
            .read_one(DOC, COMPANY, Some(&slug))
            .await?
            .ok_or_else(invalid)?;
        if metadata(&row)? != doc {
            return Err(invalid());
        }
    }
    Ok(doc)
}
