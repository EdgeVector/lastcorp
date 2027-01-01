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

pub use desk::{publish, report, snapshot, stage_inbox_file};
pub(crate) use web::index_response;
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

    pub fn image_markdown(&self) -> String {
        let label = self.name.replace(['[', ']', '\\', '`'], "_");
        format!("![{label}](/files/{})", self.id())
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

/// Supported image media type from a filename extension alone.
pub fn image_extension_media_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "heic" => Some("image/heic"),
        "heif" => Some("image/heif"),
        "avif" => Some("image/avif"),
        "svg" => Some("image/svg+xml"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        _ => None,
    }
}

fn normalized_image_content_type(content_type: Option<&str>) -> Option<&'static str> {
    let raw = content_type?.split(';').next()?.trim();
    match raw.to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/heic" | "image/heic-sequence" => Some("image/heic"),
        "image/heif" | "image/heif-sequence" => Some("image/heif"),
        "image/avif" | "image/avif-sequence" => Some("image/avif"),
        "image/svg+xml" => Some("image/svg+xml"),
        "image/bmp" | "image/x-ms-bmp" => Some("image/bmp"),
        "image/tiff" => Some("image/tiff"),
        _ => None,
    }
}

fn is_svg_bytes(data: &[u8]) -> bool {
    if data.contains(&0) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return false;
    };
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    loop {
        if rest.starts_with("<?") {
            let Some(end) = rest.find("?>") else {
                return false;
            };
            rest = rest[end + 2..].trim_start();
        } else if rest.starts_with("<!--") {
            let Some(end) = rest.find("-->") else {
                return false;
            };
            rest = rest[end + 3..].trim_start();
        } else if rest
            .as_bytes()
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"<!doctype"))
            && rest
                .as_bytes()
                .get(9)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'[' || *b == b'>')
        {
            let mut depth = 0usize;
            let mut quote: Option<u8> = None;
            let mut found = None;
            for (i, b) in rest.bytes().enumerate() {
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                    continue;
                }
                match b {
                    b'"' | b'\'' => quote = Some(b),
                    b'[' => depth += 1,
                    b']' => depth = depth.saturating_sub(1),
                    b'>' if depth == 0 => {
                        found = Some(i);
                        break;
                    }
                    _ => {}
                }
            }
            let Some(end) = found else {
                return false;
            };
            rest = rest[end + 1..].trim_start();
        } else {
            break;
        }
    }
    rest.as_bytes()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"<svg"))
        && rest
            .as_bytes()
            .get(4)
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(*b, b'>' | b'/' | b':'))
}

fn ftyp_image_media_type(
    name: &str,
    content_type: Option<&str>,
    data: &[u8],
) -> Option<&'static str> {
    if data.len() < 12 || &data[4..8] != b"ftyp" {
        return None;
    }
    let major = &data[8..12];
    match major {
        b"avif" | b"avis" | b"avio" => return Some("image/avif"),
        b"heic" | b"heix" | b"hevc" | b"hevx" => return Some("image/heic"),
        b"heif" | b"heim" | b"heis" | b"hevm" | b"hevs" => return Some("image/heif"),
        b"mif1" | b"msf1" | b"miaf" => {}
        _ => return None,
    }
    let declared = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let end = if declared == 0 {
        data.len().min(128)
    } else {
        declared.min(data.len()).min(128)
    };
    if end >= 16 {
        let mut saw_heic = false;
        for brand in data[16..end].chunks_exact(4) {
            if matches!(brand, b"avif" | b"avis" | b"avio") {
                return Some("image/avif");
            }
            if matches!(brand, b"heic" | b"heix" | b"hevc" | b"hevx") {
                saw_heic = true;
            }
        }
        if saw_heic {
            return Some("image/heic");
        }
    }
    let hint =
        normalized_image_content_type(content_type).or_else(|| image_extension_media_type(name));
    match hint {
        Some("image/avif") => Some("image/avif"),
        Some("image/heic") => Some("image/heic"),
        _ => Some("image/heif"),
    }
}

fn binary_image_magic_media_type(
    name: &str,
    content_type: Option<&str>,
    data: &[u8],
) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if let Some(ftyp) = ftyp_image_media_type(name, content_type, data) {
        return Some(ftyp);
    }
    if data.len() >= 26
        && &data[0..2] == b"BM"
        && data[6..10] == [0, 0, 0, 0]
        && matches!(
            u32::from_le_bytes([data[14], data[15], data[16], data[17]]),
            12 | 16 | 40 | 52 | 56 | 64 | 108 | 124
        )
    {
        return Some("image/bmp");
    }
    if data.len() >= 8 && (data.starts_with(b"II*\0") || data.starts_with(b"MM\0*")) {
        return Some("image/tiff");
    }
    None
}

/// Detect and verify that uploaded bytes are a supported photo or image format.
pub fn detect_uploaded_image(
    name: &str,
    content_type: Option<&str>,
    data: &[u8],
) -> Option<&'static str> {
    if let Some(media) = binary_image_magic_media_type(name, content_type, data) {
        return Some(media);
    }
    if !is_svg_bytes(data) {
        return None;
    }
    let base = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let has_other_ext = base.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && !ext.is_empty() && !ext.eq_ignore_ascii_case("svg")
    });
    if !has_other_ext || normalized_image_content_type(content_type) == Some("image/svg+xml") {
        return Some("image/svg+xml");
    }
    None
}

/// Supported image media type for a stored file, checking magic bytes and filename extension.
pub fn image_media_type(name: &str, data: &[u8]) -> Option<&'static str> {
    if let Some(media) = binary_image_magic_media_type(name, None, data) {
        return Some(media);
    }
    match image_extension_media_type(name) {
        Some("image/svg+xml") => is_svg_bytes(data).then_some("image/svg+xml"),
        other => other,
    }
}

/// Media type for serving or staging a stored file.
/// A file without an image or PDF type is text unless its bytes contain NUL or invalid UTF-8.
pub fn media_type(name: &str, data: &[u8]) -> &'static str {
    if let Some(image) = image_media_type(name, data) {
        return image;
    }
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    if ext.eq_ignore_ascii_case("pdf") {
        "application/pdf"
    } else if !data.contains(&0) && std::str::from_utf8(data).is_ok() {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

/// Sanitize an uploaded photo filename to a single safe name of at most 200 bytes with an
/// extension that matches `media`.
pub fn sanitize_image_filename(raw_name: Option<&str>, media: &str) -> String {
    let (canonical_ext, allowed_exts): (&str, &[&str]) = match media {
        "image/png" => ("png", &["png"]),
        "image/jpeg" => ("jpg", &["jpg", "jpeg"]),
        "image/gif" => ("gif", &["gif"]),
        "image/webp" => ("webp", &["webp"]),
        "image/heic" => ("heic", &["heic"]),
        "image/heif" => ("heif", &["heif"]),
        "image/avif" => ("avif", &["avif"]),
        "image/svg+xml" => ("svg", &["svg"]),
        "image/bmp" => ("bmp", &["bmp"]),
        "image/tiff" => ("tiff", &["tif", "tiff"]),
        _ => ("img", &[]),
    };
    let base = raw_name
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let base = base.trim_start_matches(|c: char| c == '.' || c.is_whitespace());
    let bare_ext = !base.contains('.')
        && matches!(
            base.to_ascii_lowercase().as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "heic"
                | "heif"
                | "avif"
                | "svg"
                | "bmp"
                | "tif"
                | "tiff"
        );
    let (raw_stem, chosen_ext) =
        if base.is_empty() || base.eq_ignore_ascii_case("clipboard") || bare_ext {
            ("photo", canonical_ext.to_string())
        } else {
            match base.rsplit_once('.') {
                Some((s, e)) => {
                    let lower = e.to_ascii_lowercase();
                    if allowed_exts.contains(&lower.as_str()) {
                        (s, lower)
                    } else if image_extension_media_type(base).is_some() {
                        (s, canonical_ext.to_string())
                    } else {
                        (base, canonical_ext.to_string())
                    }
                }
                None => (base, canonical_ext.to_string()),
            }
        };
    let mut cleaned = String::new();
    let mut prev_space = false;
    for ch in raw_stem.chars() {
        if ch.is_whitespace() {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else if ch.is_control()
            || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            cleaned.push('_');
            prev_space = false;
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let mut stem = cleaned.trim_matches(['.', ' ']).to_string();
    if stem.is_empty() || stem.eq_ignore_ascii_case("clipboard") {
        stem = "photo".to_string();
    }
    let max_stem = 200usize.saturating_sub(chosen_ext.len() + 1);
    if stem.len() > max_stem {
        let mut cut = max_stem;
        while cut > 0 && !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        stem.truncate(cut);
        stem = stem.trim_matches(['.', ' ']).to_string();
        if stem.is_empty() {
            stem = "photo".to_string();
        }
    }
    format!("{stem}.{chosen_ext}")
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

/// One file's verified directory entry by its ID, without fetching its binary parts.
pub async fn load_metadata(db: &LastDbClient, id: &str) -> Result<Document> {
    let missing = || error(404, "file_missing", "File not found in this database");
    if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(missing());
    }
    let row = db
        .read_one(DOC, COMPANY, Some(&format!("file/{id}")))
        .await?
        .ok_or_else(missing)?;
    metadata(&row)
}

/// One file by its ID, checked against its digest.
pub async fn load(db: &LastDbClient, id: &str) -> Result<(Document, Vec<u8>)> {
    let doc = load_metadata(db, id).await?;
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
