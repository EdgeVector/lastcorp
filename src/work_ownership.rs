//! The legacy drain and managed runner share one WorkItem identity. A handoff
//! holds the same process lock as legacy execution and atomically fences legacy
//! writes; an elapsed deadline never establishes that a worker has stopped.
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_WORKER_RUN, SCHEMA_WORK_ITEM};
use lastdb_app_client::{Key, Write};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

fn error(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 409,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

/// Keep this value alive through the operation AND its failure handling. Files
/// are never unlinked: unlinking a held lock permits a second inode/owner.
pub struct WorkLock {
    _file: File,
}

pub fn try_lock(db: &LastDbClient, work_id: &str) -> Result<WorkLock, LastDbError> {
    crate::agent_tools::identifier(work_id, "work_id")?;
    lock(db, work_id)
}

#[cfg(unix)]
fn lock(_db: &LastDbClient, work_id: &str) -> Result<WorkLock, LastDbError> {
    use sha2::{Digest, Sha256};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    // A launcher can create a different capability proxy socket per consumer.
    // Its socket parent is neither writable app state nor a node identity.
    let node = std::env::var_os("LASTDB_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .and_then(|path| path.canonicalize().ok())
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            error(
                "work_lock_unavailable",
                "The native launcher must supply an absolute, known LASTDB_HOME",
            )
        })?;
    let data = std::env::var_os("LASTDB_APP_DATA")
        .or_else(|| std::env::var_os("LASTDB_APP_DATA_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            crate::config_env::lastdb_apps_root()
                .join(crate::registry_catalog::self_app_id())
                .join("data")
        });
    let data = if data.is_absolute() {
        data.canonicalize().ok()
    } else {
        None
    }
    .filter(|path| path.is_dir())
    .ok_or_else(|| {
        error(
            "work_lock_unavailable",
            "Cannot identify existing app-owned work state",
        )
    })?;
    let namespace = format!("{:x}", Sha256::digest(node.as_os_str().as_bytes()));
    let directory = data.join("native-work-locks").join(namespace);
    std::fs::create_dir_all(&directory)
        .map_err(|_| error("work_lock_unavailable", "Cannot create work lock directory"))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join(format!("{work_id}.lock")))
        .map_err(|_| error("work_lock_unavailable", "Cannot open work lock"))?;
    // SAFETY: the descriptor belongs to this open File. The nonblocking lock is
    // released by close/Drop, including when its owning process terminates.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(error(
            "work_in_progress",
            "Another process owns this work; wait for its confirmed exit",
        ));
    }
    Ok(WorkLock { _file: file })
}

#[cfg(not(unix))]
fn lock(_db: &LastDbClient, _work_id: &str) -> Result<WorkLock, LastDbError> {
    Err(error(
        "work_lock_unavailable",
        "This platform cannot establish exclusive work ownership",
    ))
}

/// All legacy WorkItem/WorkerRun upserts enter here. Managed tools deliberately
/// use explicit conditional write lists instead. The WorkItem condition and a
/// WorkerRun replacement commit together, closing the read/check/write race.
pub async fn legacy_upsert_with<F>(
    db: &LastDbClient,
    schema: &str,
    work_id: &str,
    mut build: F,
) -> Result<(StoredRecord, bool), LastDbError>
where
    F: FnMut(Option<&StoredRecord>) -> Value,
{
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_WORK_ITEM, work_id, None),
                (SCHEMA_WORKER_RUN, work_id, None),
            ])
            .await?;
        let work = rows[0].as_ref();
        if work.is_none() && schema == SCHEMA_WORKER_RUN {
            return Err(error(
                "work_not_found",
                "Legacy worker has no parent WorkItem",
            ));
        }
        if work.is_some_and(|work| crate::agent_tools::is_managed_work(&work.record)) {
            return Err(error(
                "managed_work_owned",
                "This work belongs to the common runner; legacy writers cannot change it",
            ));
        }
        let existing = if schema == SCHEMA_WORK_ITEM {
            work
        } else {
            rows[1].as_ref()
        };
        let mut record = build(existing);
        if schema == SCHEMA_WORK_ITEM && crate::agent_tools::is_managed_work(&record) {
            return Err(error(
                "managed_work_owned",
                "Use the atomic managed ownership transfer for this work",
            ));
        }
        crate::work_index::complete_work_fields(schema, &mut record);
        let mut writes = Vec::new();
        if schema == SCHEMA_WORKER_RUN {
            let work = work.expect("WorkerRun parent checked above");
            writes.push(Write::replace(
                SCHEMA_WORK_ITEM,
                Key::hash(work_id),
                work.record.clone(),
                &work.revision,
            ));
        }
        writes.push(match existing {
            Some(row) => Write::replace(schema, Key::hash(work_id), record.clone(), &row.revision),
            None => Write::create(schema, Key::hash(work_id), record.clone()),
        });
        match db.write_list(writes).await {
            Ok(revisions) => {
                return Ok((
                    StoredRecord {
                        key: crate::lastdb::KeyObj {
                            hash: work_id.into(),
                            range: None,
                        },
                        revision: revisions.last().cloned().unwrap_or_default(),
                        record,
                        created_by: existing.and_then(|row| row.created_by.clone()),
                    },
                    existing.is_none(),
                ))
            }
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        "work_ownership_conflict",
        "Work ownership changed; inspect its current owner before retrying",
    ))
}

pub struct LegacyImport {
    pub work: StoredRecord,
    pub worker_run: Option<StoredRecord>,
    _lock: WorkLock,
}

impl LegacyImport {
    /// Commit ready-root membership, WorkItem transfer, metadata and receipt
    /// while retaining the process lock. The caller supplies those conditional
    /// writes; this method includes the untouched historical worker fence.
    pub async fn commit(
        self,
        db: &LastDbClient,
        mut writes: Vec<Write>,
    ) -> Result<Vec<String>, LastDbError> {
        if let Some(fence) = self.worker_fence() {
            writes.push(fence);
        }
        let result = db.write_list(writes).await.map_err(LastDbError::from);
        drop(self);
        result
    }

    /// Include this condition in the SAME write list as ownership/root metadata.
    /// The historical worker contents are retained unchanged.
    pub fn worker_fence(&self) -> Option<Write> {
        self.worker_run.as_ref().map(|row| {
            Write::replace(
                SCHEMA_WORKER_RUN,
                Key::hash(&self.work.key.hash),
                row.record.clone(),
                &row.revision,
            )
        })
    }
}

/// Owner-only preparation. The caller must keep this snapshot alive until its
/// atomic WorkItem + ready-root membership + metadata + receipt commit finishes.
pub async fn inspect_import(
    db: &LastDbClient,
    work_id: &str,
    confirmed_stopped: bool,
    stop_evidence: &str,
) -> Result<LegacyImport, LastDbError> {
    if !confirmed_stopped || stop_evidence.trim().is_empty() || stop_evidence.len() > 4000 {
        return Err(error(
            "legacy_stop_evidence_required",
            "Confirm legacy exit and supply 1-4000 bytes of observed stop/remote-PR evidence",
        ));
    }
    let lock = try_lock(db, work_id)?;
    ensure_fenced_processes().await?;
    let rows = db
        .read_keys(&[
            (SCHEMA_WORK_ITEM, work_id, None),
            (SCHEMA_WORKER_RUN, work_id, None),
        ])
        .await?;
    let work = rows[0]
        .as_ref()
        .ok_or_else(|| error("work_not_found", "Work item is missing"))?;
    if crate::agent_tools::is_managed_work(&work.record) {
        return Err(error(
            "work_already_managed",
            "Inspect the existing managed owner instead of importing this work again",
        ));
    }
    if work.record["item_id"].as_str() != Some(work_id) {
        return Err(error(
            "work_identity_changed",
            "Stored WorkItem identity does not match its primary key",
        ));
    }
    let run = rows[1].as_ref();
    let status = work.record["work_status"].as_str().unwrap_or("");
    let never_started = run.is_none() && matches!(status, "active" | "agent_paused");
    let stopped_failure = status == "agent_paused"
        && run.is_some_and(|row| {
            matches!(
                row.record["exec_stage"].as_str(),
                Some("failed" | "cancelled")
            )
        });
    if !never_started && !stopped_failure {
        return Err(error(
            "legacy_work_active",
            "Only never-started or paused failed legacy work can transfer; active work must drain",
        ));
    }
    if run.is_some_and(|row| {
        !row.record["pr_url"]
            .as_str()
            .unwrap_or("")
            .trim()
            .is_empty()
            || !matches!(
                row.record["pr_number"].as_str().unwrap_or("").trim(),
                "" | "0"
            )
    }) {
        return Err(error(
            "legacy_pr_active",
            "Legacy work with a recorded PR must drain before ownership transfer",
        ));
    }
    Ok(LegacyImport {
        work: work.clone(),
        worker_run: run.cloned(),
        _lock: lock,
    })
}

#[cfg(unix)]
async fn ensure_fenced_processes() -> Result<(), LastDbError> {
    use std::os::unix::fs::MetadataExt;
    let own = std::env::current_exe()
        .and_then(std::fs::metadata)
        .map_err(|_| {
            error(
                "legacy_process_unknown",
                "Cannot identify this ownership-aware executable",
            )
        })?;
    // No command arguments or environment are read, retained or exposed.
    let output = tokio::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,comm="])
        .output()
        .await
        .map_err(|_| {
            error(
                "legacy_process_unknown",
                "Cannot inspect legacy process identities",
            )
        })?;
    if !output.status.success() {
        return Err(error(
            "legacy_process_unknown",
            "Process identity inventory failed; do not transfer work",
        ));
    }
    let inventory = std::str::from_utf8(&output.stdout).map_err(|_| {
        error(
            "legacy_process_unknown",
            "Process identity inventory is unreadable",
        )
    })?;
    for line in inventory.lines() {
        let line = line.trim();
        let Some(split) = line.find(char::is_whitespace) else {
            continue;
        };
        let command = line[split..].trim();
        let name = Path::new(command)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !matches!(name, "lastcorp" | "last-corp") {
            continue;
        }
        let pid: u32 = line[..split]
            .parse()
            .map_err(|_| error("legacy_process_unknown", "Cannot identify a legacy process"))?;
        let executable = process_executable(pid)?;
        let Some(executable) = executable else {
            continue;
        };
        let metadata = std::fs::metadata(executable).map_err(|_| {
            error(
                "legacy_process_unknown",
                format!("Cannot identify LastCorp process {pid}; wait for its exit"),
            )
        })?;
        if metadata.dev() != own.dev() || metadata.ino() != own.ino() {
            return Err(error("legacy_process_unfenced", format!("LastCorp process {pid} uses another executable; allow existing work to drain and the daemon to roll over before import")));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
async fn ensure_fenced_processes() -> Result<(), LastDbError> {
    Err(error(
        "legacy_process_unknown",
        "This platform cannot establish legacy process exit",
    ))
}

#[cfg(target_os = "linux")]
fn process_executable(pid: u32) -> Result<Option<PathBuf>, LastDbError> {
    let path = PathBuf::from(format!("/proc/{pid}/exe"));
    match std::fs::read_link(path) {
        Ok(path) => Ok(Some(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(error(
            "legacy_process_unknown",
            format!("Cannot inspect LastCorp process {pid}"),
        )),
    }
}

#[cfg(target_os = "macos")]
fn process_executable(pid: u32) -> Result<Option<PathBuf>, LastDbError> {
    use std::os::unix::ffi::OsStringExt;
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: buffer has the advertised writable length; proc_pidpath writes at
    // most that many bytes. PID came from the process inventory.
    let length = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if length <= 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        if matches!(errno, Some(libc::ESRCH | libc::ENOENT)) {
            return Ok(None);
        }
        return Err(error(
            "legacy_process_unknown",
            format!("Cannot inspect LastCorp process {pid}"),
        ));
    }
    let end = buffer
        .iter()
        .position(|b| *b == 0)
        .unwrap_or(length as usize);
    buffer.truncate(end);
    Ok(Some(PathBuf::from(std::ffi::OsString::from_vec(buffer))))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_executable(_pid: u32) -> Result<Option<PathBuf>, LastDbError> {
    Err(error(
        "legacy_process_unknown",
        "This platform cannot identify legacy executable processes",
    ))
}
