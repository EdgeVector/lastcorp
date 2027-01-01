//! The only automatic inputs are standalone outputs on an agent's managed desk
//! and in its deliverables directory. Never walk repositories or follow paths in
//! incoming mail. File downloads use LastDB only.
use super::{error, io_error, save, valid_name, Document, LastDbClient, Result, MAX_BYTES};
use crate::company;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};

type Stamp = (u64, u64, i64, i64);
pub type Snapshot = BTreeMap<PathBuf, Stamp>;

fn refused() -> crate::lastdb::LastDbError {
    error(
        400,
        "file_source",
        "Use a regular output file on your desk or in deliverables/",
    )
}

fn allowed(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    valid_name(name)
        && !["credentials", "secrets", "id_rsa", "id_ed25519"]
            .iter()
            .any(|s| lower.starts_with(s))
        && ![".key", ".pem", ".p12", ".pfx", ".env", ".tmp", ".lock"]
            .iter()
            .any(|s| lower.ends_with(s))
}

fn managed(desk: &Path) -> bool {
    desk.parent() == Some(company::desks_root().as_path())
        && desk
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(valid_name)
}

pub fn snapshot(desk: &Path) -> Result<Snapshot> {
    if !managed(desk) || !desk.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(refused());
    }
    let mut files = Snapshot::new();
    for dir in [desk.to_owned(), desk.join("deliverables")] {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        for entry in std::fs::read_dir(dir).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            if !entry.file_name().to_str().is_some_and(allowed) {
                continue;
            }
            let m = entry.metadata().map_err(io_error)?;
            if m.is_file() && m.nlink() == 1 {
                files.insert(entry.path(), (m.ino(), m.len(), m.mtime(), m.mtime_nsec()));
            }
        }
    }
    Ok(files)
}

// Pin each directory and the final descriptor. A symlink swap between discovery
// and publication must not turn an output into an arbitrary host file.
fn open_child(parent: &File, name: &str, directory: bool) -> Result<File> {
    if !valid_name(name) {
        return Err(refused());
    }
    let name = std::ffi::CString::new(name).map_err(|_| refused())?;
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: parent and the NUL-terminated single path component live across openat.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(refused());
    }
    // SAFETY: openat returned a new descriptor owned solely by this File.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn safe_inbox_name(name: &str) -> String {
    let (raw_stem, raw_ext) = match name.rsplit_once('.') {
        Some((s, e))
            if !e.is_empty() && e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (s, Some(e))
        }
        _ => (name, None),
    };
    let mut stem = String::new();
    let mut prev_underscore = false;
    for ch in raw_stem.chars() {
        if stem.len() >= 160 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-') {
            stem.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            stem.push('_');
            prev_underscore = true;
        }
    }
    let stem = stem.trim_matches(['_', '.']);
    let stem = if stem.is_empty() { "file" } else { stem };
    match raw_ext {
        Some(ext) => format!("{stem}.{ext}"),
        None => stem.to_string(),
    }
}

/// Stage a LastDB file into `<desk>/inbox/<12hex>-<safe_name>` without following symlinks.
/// `snapshot` and `publish` only inspect `<desk>` and `<desk>/deliverables`, so staged inbox
/// files are never republished as outgoing deliverables.
pub fn stage_inbox_file(desk: &Path, id: &str, doc: &Document, bytes: &[u8]) -> Result<String> {
    if !managed(desk) {
        return Err(refused());
    }
    let id = id.to_ascii_lowercase();
    if id.len() != 64 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(error(
            404,
            "file_missing",
            "File not found in this database",
        ));
    }
    if bytes.len() > MAX_BYTES {
        return Err(error(
            413,
            "file_size",
            "Deliverables can be at most 32 MiB",
        ));
    }
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(company::desks_root())
        .map_err(io_error)?;
    let dir = open_child(
        &root,
        desk.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(refused)?,
        true,
    )?;
    let inbox_c = std::ffi::CString::new("inbox").map_err(|_| refused())?;
    // SAFETY: dir is a live directory descriptor and inbox_c is a NUL-terminated component.
    let created = unsafe { libc::mkdirat(dir.as_raw_fd(), inbox_c.as_ptr(), 0o700) };
    if created < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(io_error(err));
        }
    }
    let inbox = open_child(&dir, "inbox", true)?;
    let entry_name = format!("{}-{}", &id[..12], safe_inbox_name(&doc.name));
    let rel_path = format!("inbox/{entry_name}");
    if let Ok(existing) = open_child(&inbox, &entry_name, false) {
        if let Ok(meta) = existing.metadata() {
            if meta.is_file() && meta.nlink() == 1 && meta.len() == bytes.len() as u64 {
                let mut current = Vec::with_capacity(bytes.len());
                if existing
                    .take((bytes.len() + 1) as u64)
                    .read_to_end(&mut current)
                    .is_ok()
                    && current == bytes
                {
                    return Ok(rel_path);
                }
            }
        }
    }
    let tmp_name = format!(".tmp-{}-{}", &id[..12], uuid::Uuid::new_v4().simple());
    let tmp_c = std::ffi::CString::new(tmp_name).map_err(|_| refused())?;
    let entry_c = std::ffi::CString::new(entry_name).map_err(|_| refused())?;
    let create_flags =
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: inbox is a live directory descriptor, tmp_c is a NUL-terminated single component,
    // and variadic mode 0o600 is passed as c_uint per C default argument promotion.
    let fd = unsafe {
        libc::openat(
            inbox.as_raw_fd(),
            tmp_c.as_ptr(),
            create_flags,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io_error(std::io::Error::last_os_error()));
    }
    // SAFETY: openat returned a new descriptor owned solely by this File.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let written = file.write_all(bytes);
    drop(file);
    if let Err(e) = written {
        // SAFETY: inbox and tmp_c are valid across unlinkat.
        unsafe {
            libc::unlinkat(inbox.as_raw_fd(), tmp_c.as_ptr(), 0);
        }
        return Err(io_error(e));
    }
    // SAFETY: inbox is a live directory descriptor and both names are single components.
    let renamed = unsafe {
        libc::renameat(
            inbox.as_raw_fd(),
            tmp_c.as_ptr(),
            inbox.as_raw_fd(),
            entry_c.as_ptr(),
        )
    };
    if renamed < 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: inbox and tmp_c are valid across unlinkat.
        unsafe {
            libc::unlinkat(inbox.as_raw_fd(), tmp_c.as_ptr(), 0);
        }
        return Err(io_error(err));
    }
    Ok(rel_path)
}

pub async fn publish(db: &LastDbClient, agent: &str, desk: &Path, path: &Path) -> Result<Document> {
    if !managed(desk) {
        return Err(refused());
    }
    let relative = if path.is_absolute() {
        path.strip_prefix(desk).map_err(|_| refused())?
    } else {
        path
    };
    let name = relative
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|n| allowed(n))
        .ok_or_else(refused)?;
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(company::desks_root())
        .map_err(io_error)?;
    let dir = open_child(
        &root,
        desk.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(refused)?,
        true,
    )?;
    let parent = match relative.parent().and_then(|p| p.to_str()) {
        Some("" | ".") => dir,
        Some("deliverables") => open_child(&dir, "deliverables", true)?,
        _ => return Err(refused()),
    };
    let file = open_child(&parent, name, false)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(refused());
    }
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    save(db, agent, name, &bytes).await
}

fn replace_path(text: &str, path: &str, link: &str) -> String {
    let mut out = String::new();
    let mut at = 0;
    for (start, _) in text.match_indices(path) {
        let end = start + path.len();
        // A forwarded link must retain its original author and version.
        if text[end..].starts_with("](/files/")
            || text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || "/_-.".contains(c))
            || text[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || "/_-".contains(c))
        {
            continue;
        }
        out.push_str(&text[at..start]);
        out.push_str(link);
        at = end;
    }
    out.push_str(&text[at..]);
    out
}

/// Publish referenced desk files before delivery. At turn completion also collect
/// new or changed outputs, even when the agent omitted the filename in its summary.
pub async fn report(
    db: &LastDbClient,
    agent: &str,
    desk: &Path,
    text: &str,
    before: Option<&Snapshot>,
) -> Result<String> {
    let mut out = text.to_owned();
    let mut links = Vec::new();
    for (path, stamp) in snapshot(desk)? {
        let Some(full) = path.to_str() else { continue };
        let relative = path
            .strip_prefix(desk)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(refused)?;
        let changed = before.is_some_and(|old| old.get(&path) != Some(&stamp));
        let mentioned =
            replace_path(text, full, "") != text || replace_path(text, relative, "") != text;
        if !changed && !mentioned {
            continue;
        }
        let doc = publish(db, agent, desk, &path).await?;
        let link = doc.link();
        if mentioned {
            out = replace_path(&out, full, &link);
            out = replace_path(&out, relative, &link);
        }
        if changed && !out.contains(&link) {
            links.push(link);
        }
    }
    for link in links {
        out.push('\n');
        out.push_str(&link);
    }
    Ok(out)
}
