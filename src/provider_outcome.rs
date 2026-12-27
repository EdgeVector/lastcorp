//! Private, metadata-only provider execution receipts. A run is admitted once;
//! missing or incomplete records never authorize another provider launch.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_RECORDS: usize = 1024;
const MAX_ACTIVE: usize = 256;
/// When this many runs are known, the oldest finished ones are retired down to `KEEP_RECORDS`.
/// Without it every company stops for good at `MAX_RECORDS` runs.
const RETIRE_AT: usize = 512;
const KEEP_RECORDS: usize = 256;
/// A receipt answers for a reply that got lost, which is asked for within seconds of the run.
const RETIRE_AFTER_SECS: u64 = 3600;
const MAX_INDEX_BYTES: usize = 128 * 1024;
const MAX_RECEIPT_BYTES: usize = 8192;

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

fn marker(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|b| b.is_ascii_graphic())
}

fn pid(value: &Value) -> bool {
    value
        .as_u64()
        .is_some_and(|n| n > 0 && n <= i32::MAX as u64)
}

fn digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

struct Lock(File);
impl Lock {
    fn acquire(path: &Path) -> Result<Self, String> {
        Self::open(path, true)
    }

    // The index protects only bounded synchronous file operations. Serialize
    // concurrent native writers instead of treating ordinary contention as
    // unknown execution. No await or provider lifetime holds this mutex.
    fn serialize(path: &Path) -> Result<Self, String> {
        Self::open(path, false)
    }

    fn open(path: &Path, nonblocking: bool) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| "Cannot open private provider outcome lock")?;
        let meta = file
            .metadata()
            .map_err(|_| "Cannot inspect provider outcome lock")?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o077 != 0
        {
            return Err("Provider outcome lock is not private".into());
        }
        let operation = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
        if unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
            return Err("Provider outcome is busy; inspect its existing receipt".into());
        }
        Ok(Self(file))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn save(path: &Path, value: &Value, limit: usize) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "Cannot encode provider outcome")?;
    if bytes.len() > limit {
        return Err("Provider outcome exceeds its metadata bound".into());
    }
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary)
        .map_err(|_| "Cannot create private provider outcome")?;
    let result = file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temporary, path))
        .and_then(|()| File::open(path.parent().expect("private outcome parent"))?.sync_all());
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|_| "Provider outcome durability is unknown".into())
}

fn load(path: &Path, limit: usize) -> Result<Option<Value>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read provider outcome".into()),
    };
    let meta = file
        .metadata()
        .map_err(|_| "Cannot inspect provider outcome")?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > limit as u64
    {
        return Err("Provider outcome is not private or bounded".into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read provider outcome")?;
    if bytes.len() > limit {
        return Err("Provider outcome exceeds its metadata bound".into());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "Provider outcome is invalid; preserve it for reconciliation".into())
}

fn directory(data: &Path) -> Result<PathBuf, String> {
    if !data.is_absolute() || data.canonicalize().ok().as_deref() != Some(data) || !data.is_dir() {
        return Err("Provider outcomes require canonical native app data".into());
    }
    let directory = data.join("provider-outcomes");
    let created = match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(_) => return Err("Cannot create private provider outcome state".into()),
    };
    let meta = std::fs::symlink_metadata(&directory)
        .map_err(|_| "Cannot inspect provider outcome state")?;
    if !meta.is_dir()
        || meta.file_type().is_symlink()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
    {
        return Err("Provider outcome state is not private".into());
    }
    if created {
        let _lock = Lock::serialize(&directory.join("index.lock"))?;
        // Only a newly created directory can establish an empty history. An
        // existing directory with a missing index must remain unknown.
        save(
            &directory.join("index.json"),
            &json!({"schema_version":1,"known_runs":[],"active_runs":[]}),
            MAX_INDEX_BYTES,
        )?;
        File::open(data)
            .and_then(|file| file.sync_all())
            .map_err(|_| "Provider outcome directory durability is unknown")?;
    }
    Ok(directory)
}

fn keys(value: &Value, name: &str, maximum: usize) -> Result<Vec<String>, String> {
    let values = value[name]
        .as_array()
        .filter(|values| values.len() <= maximum)
        .ok_or("Provider outcome index exceeds its bound or is incomplete")?;
    let mut found = BTreeSet::new();
    let mut result = Vec::with_capacity(values.len());
    for value in values {
        let value = value
            .as_str()
            .filter(|value| identifier(value))
            .ok_or("Invalid provider outcome run ID")?;
        if !found.insert(value) {
            return Err("Duplicate provider outcome run ID".into());
        }
        result.push(value.to_string());
    }
    Ok(result)
}

fn index(directory: &Path) -> Result<Value, String> {
    let value = load(&directory.join("index.json"), MAX_INDEX_BYTES)?
        .ok_or("Provider outcome index is missing; execution identity is unknown")?;
    if value["schema_version"] != 1 {
        return Err("Unknown provider outcome index format".into());
    }
    let known = keys(&value, "known_runs", MAX_RECORDS)?;
    if keys(&value, "active_runs", MAX_ACTIVE)?
        .iter()
        .any(|run| !known.contains(run))
    {
        return Err("Provider outcome active membership is incomplete".into());
    }
    Ok(value)
}

fn receipt_path(directory: &Path, run: &str) -> PathBuf {
    directory.join(format!("run-{:x}.json", Sha256::digest(run.as_bytes())))
}

fn valid_receipt(value: &Value, run: &str) -> Result<(), String> {
    if value["schema_version"] != 1
        || value["run_id"] != run
        || !value["scope_digest"].as_str().is_some_and(digest)
        || !pid(&value["coordinator"]["pid"])
        || !value["coordinator"]["start_marker"]
            .as_str()
            .is_some_and(marker)
        || !(value["provider_started"].is_null() || value["provider_started"].is_boolean())
        || !value["cleanup_confirmed"].is_boolean()
        || !value["finished"].is_boolean()
    {
        return Err("Provider outcome identity or state is invalid".into());
    }
    if !matches!(
        value["state"].as_str(),
        Some(
            "admitted"
                | "spawned"
                | "not_started"
                | "cleanup_confirmed"
                | "cleanup_unknown"
                | "finished"
                | "uncertain"
        )
    ) || value["updated_at"]
        .as_str()
        .and_then(crate::time_util::parse_rfc3339_secs)
        .is_none()
        || !(value["outcome_kind"].is_null()
            || value["outcome_kind"].as_str().is_some_and(identifier))
        || !(value["outcome_code"].is_null()
            || value["outcome_code"]
                .as_str()
                .is_some_and(|code| code.is_empty() || identifier(code)))
        || (value["finished"] == true
            && (!value["outcome_kind"].is_string() || !value["outcome_code"].is_string()))
    {
        return Err("Provider outcome phase or native outcome code is invalid".into());
    }
    if value["provider_started"] == true
        && (!pid(&value["provider"]["pid"])
            || value["provider"]["process_group"] != value["provider"]["pid"]
            || !(value["provider"]["start_marker"].is_null()
                || value["provider"]["start_marker"]
                    .as_str()
                    .is_some_and(marker)))
    {
        return Err("Provider process identity is invalid".into());
    }
    if (value["provider_started"] != true && !value["provider"].is_null())
        || (value["cleanup_confirmed"] == true && value["provider_started"].is_null())
        || (value["finished"] == true && value["cleanup_confirmed"] != true)
    {
        return Err("Provider outcome contains contradictory cleanup evidence".into());
    }
    Ok(())
}

/// Takes the oldest finished runs out of the index and returns them. An unfinished, unreadable or
/// recent receipt always stays: it still says something nobody else knows.
fn retire(directory: &Path, known: &mut Vec<String>, active: &[String]) -> Vec<String> {
    if known.len() < RETIRE_AT {
        return Vec::new();
    }
    let before = crate::time_util::now_epoch_secs().saturating_sub(RETIRE_AFTER_SECS);
    let mut excess = known.len() - KEEP_RECORDS;
    let mut retired = Vec::new();
    known.retain(|id| {
        let done = excess > 0
            && !active.contains(id)
            && matches!(load(&receipt_path(directory, id), MAX_RECEIPT_BYTES),
                Ok(Some(ref value)) if valid_receipt(value, id).is_ok()
                    && value["finished"] == true
                    && value["updated_at"].as_str()
                        .and_then(crate::time_util::parse_rfc3339_secs)
                        .is_some_and(|at| at < before));
        if done {
            excess -= 1;
            retired.push(id.clone());
        }
        !done
    });
    retired
}

/// Owns admission through the terminal receipt. Dropping the handle does not
/// manufacture cleanup: its indexed incomplete record survives the process.
pub struct ProviderOutcome {
    directory: PathBuf,
    path: PathBuf,
    value: Value,
    finished_durable: bool,
    _lock: Lock,
}

impl ProviderOutcome {
    pub fn prepare(
        data: &Path,
        run: &str,
        coordinator_pid: u32,
        coordinator_marker: &str,
        scope_digest: &str,
    ) -> Result<Self, String> {
        if !identifier(run)
            || coordinator_pid == 0
            || coordinator_pid > i32::MAX as u32
            || !marker(coordinator_marker)
            || !digest(scope_digest)
        {
            return Err(
                "Provider outcome needs a native run, coordinator identity and scope digest".into(),
            );
        }
        let directory = directory(data)?;
        let path = receipt_path(&directory, run);
        let _index_lock = Lock::serialize(&directory.join("index.lock"))?;
        let mut membership = index(&directory)?;
        let mut known = keys(&membership, "known_runs", MAX_RECORDS)?;
        let mut active = keys(&membership, "active_runs", MAX_ACTIVE)?;
        if load(&path, MAX_RECEIPT_BYTES)?.is_some() {
            return Err(
                "Provider run already has a receipt; inspect it, never resubmit execution".into(),
            );
        }
        if known.iter().any(|id| id == run) {
            return Err(
                "Provider run has a missing indexed receipt; preserve it for reconciliation".into(),
            );
        }
        // A terminal point receipt is authoritative even if a prior process
        // stopped before retiring its active-index membership.
        active.retain(|id| {
            !matches!(load(&receipt_path(&directory, id), MAX_RECEIPT_BYTES),
            Ok(Some(ref value)) if valid_receipt(value, id).is_ok() && value["finished"] == true)
        });
        let retired = retire(&directory, &mut known, &active);
        if known.len() >= MAX_RECORDS || active.len() >= MAX_ACTIVE {
            return Err("Provider outcome capacity requires explicit owner maintenance; receipts were retained".into());
        }
        known.push(run.to_string());
        active.push(run.to_string());
        membership["known_runs"] = json!(known);
        membership["active_runs"] = json!(active);
        // Index first: a crash before creating the point receipt leaves a known
        // missing record, which blocks healthy rollover instead of losing it.
        save(&directory.join("index.json"), &membership, MAX_INDEX_BYTES)?;
        // The index no longer names the retired runs, so a crash here only leaves unused files.
        for id in &retired {
            let receipt = receipt_path(&directory, id);
            let _ = std::fs::remove_file(receipt.with_extension("lock"));
            let _ = std::fs::remove_file(receipt);
        }
        // Create per-run lock files only after their durable indexed slot, so
        // repeated rejected admissions cannot grow unindexed state files.
        let lock = Lock::acquire(&path.with_extension("lock"))?;
        let value = json!({"schema_version":1,"run_id":run,"scope_digest":scope_digest,
            "coordinator":{"pid":coordinator_pid,"start_marker":coordinator_marker},
            "state":"admitted","provider_started":null,"provider":null,"cleanup_confirmed":false,
            "finished":false,"outcome_kind":null,"outcome_code":null,"updated_at":crate::time_util::now_rfc3339()});
        save(&path, &value, MAX_RECEIPT_BYTES)?;
        Ok(Self {
            directory,
            path,
            value,
            finished_durable: false,
            _lock: lock,
        })
    }

    pub fn has_spawned(&self) -> bool {
        self.provider_started() == Some(true)
    }

    pub fn provider_started(&self) -> Option<bool> {
        self.value["provider_started"].as_bool()
    }

    pub fn cleanup_confirmed(&self) -> bool {
        self.value["cleanup_confirmed"] == true
    }

    fn write(&mut self) -> Result<(), String> {
        self.value["updated_at"] = json!(crate::time_util::now_rfc3339());
        valid_receipt(
            &self.value,
            self.value["run_id"].as_str().expect("native run"),
        )?;
        save(&self.path, &self.value, MAX_RECEIPT_BYTES)
    }

    pub async fn spawned(&mut self, process: u32) -> Result<(), String> {
        if !self.value["provider_started"].is_null()
            || self.value["finished"] == true
            || process == 0
            || process > i32::MAX as u32
        {
            return Err("Provider spawn receipt cannot be reused".into());
        }
        self.value["provider_started"] = json!(true);
        self.value["provider"] = json!({"pid":process,"start_marker":null,"process_group":process});
        self.value["state"] = json!("spawned");
        self.write()?;
        let start = crate::process_identity::process_marker(process)
            .await
            .map_err(|_| {
                "Provider birth identity is unknown; retain the child for owned cleanup"
            })?;
        self.value["provider"]["start_marker"] = json!(start);
        self.write()
    }

    pub fn no_spawn(&mut self) -> Result<(), String> {
        if !self.value["provider_started"].is_null() || self.value["finished"] == true {
            return Err("A provider admission cannot be relabeled as unstarted".into());
        }
        self.value["provider_started"] = json!(false);
        self.value["cleanup_confirmed"] = json!(true);
        self.value["state"] = json!("not_started");
        self.write()
    }

    pub fn cleanup(&mut self, confirmed: bool) -> Result<(), String> {
        if !self.has_spawned() || self.value["finished"] == true {
            return Err("Provider cleanup requires this admission's actual spawned process".into());
        }
        self.value["cleanup_confirmed"] = json!(confirmed);
        self.value["state"] = json!(if confirmed {
            "cleanup_confirmed"
        } else {
            "cleanup_unknown"
        });
        self.write()
    }

    pub fn finish(&mut self, kind: &str, code: &str) -> Result<Value, String> {
        if !identifier(kind) || (!code.is_empty() && !identifier(code)) {
            return Err("Provider outcome accepts bounded native kind/code tokens only".into());
        }
        if self.value["finished"] == true {
            if self.value["outcome_kind"] != kind || self.value["outcome_code"] != code {
                return Err("Finished provider outcome cannot be overwritten".into());
            }
            if !self.finished_durable {
                self.write()?;
                self.finished_durable = true;
            }
            return Ok(projection(&self.value));
        }
        self.value["outcome_kind"] = json!(kind);
        self.value["outcome_code"] = json!(code);
        self.value["finished"] = json!(
            self.value["cleanup_confirmed"] == true && !self.value["provider_started"].is_null()
        );
        self.value["state"] = json!(if self.value["finished"] == true {
            "finished"
        } else {
            "uncertain"
        });
        self.write()?;
        if self.value["finished"] == true {
            self.finished_durable = true;
            // Terminal point evidence is already durable. Index retirement is
            // bookkeeping: contention must not erase known cleanup. A later
            // prepare prunes only validated terminal active entries; a damaged
            // index still independently blocks global admission/rollover.
            let _retired: Result<(), String> = (|| {
                let _index_lock = Lock::serialize(&self.directory.join("index.lock"))?;
                let mut membership = index(&self.directory)?;
                let run = self.value["run_id"].as_str().expect("native run");
                let active: Vec<_> = keys(&membership, "active_runs", MAX_ACTIVE)?
                    .into_iter()
                    .filter(|id| id != run)
                    .collect();
                membership["active_runs"] = json!(active);
                save(
                    &self.directory.join("index.json"),
                    &membership,
                    MAX_INDEX_BYTES,
                )
            })();
        }
        Ok(projection(&self.value))
    }
}

pub fn inspect(data: &Path, run: &str) -> Result<Value, String> {
    if !identifier(run) {
        return Err("Invalid provider outcome run ID".into());
    }
    let directory = directory(data)?;
    // A point read never implies no start, including before a delayed request
    // has acquired its admission lock. Only explicit native no_spawn can do so.
    let Some(value) = load(&receipt_path(&directory, run), MAX_RECEIPT_BYTES)? else {
        return Ok(json!({"state":"absent","run_id":run,"finished":false,
            "provider_started":null,"cleanup_confirmed":false}));
    };
    valid_receipt(&value, run)?;
    Ok(projection(&value))
}

fn projection(value: &Value) -> Value {
    json!({"schema_version":value["schema_version"],"run_id":value["run_id"],"scope_digest":value["scope_digest"],
        "coordinator":{"pid":value["coordinator"]["pid"],"start_marker":value["coordinator"]["start_marker"]},
        "state":value["state"],"provider_started":value["provider_started"],"cleanup_confirmed":value["cleanup_confirmed"],
        "finished":value["finished"],"outcome_kind":value["outcome_kind"],"outcome_code":value["outcome_code"],
        "provider":if value["provider_started"] == true { json!({"pid":value["provider"]["pid"],"start_marker":value["provider"]["start_marker"],"process_group":value["provider"]["process_group"]}) } else { Value::Null },
        "updated_at":value["updated_at"]})
}

/// Which file a receipt was when it was read. Every write replaces the file, and any other
/// change to it moves the change time.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(Stamp {
        device: meta.dev(),
        inode: meta.ino(),
        size: meta.len(),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

/// Receipts that were read and are finished. Nothing writes a finished receipt again, so the
/// same file needs no second read. Every check and every turn counts the unfinished receipts,
/// one at a time; reading hundreds of files each time made them wait for each other.
static FINISHED: Mutex<BTreeMap<PathBuf, Stamp>> = Mutex::new(BTreeMap::new());

pub fn unfinished(data: &Path) -> Result<usize, String> {
    let directory = directory(data)?;
    let _lock = Lock::serialize(&directory.join("index.lock"))?;
    let membership = index(&directory)?;
    let mut finished = FINISHED.lock().unwrap_or_else(|e| e.into_inner());
    let mut still = BTreeMap::new();
    let mut unfinished = 0;
    // Known-key point reads bound both reconciliation work and total retained
    // files. Missing/corrupt records cannot disappear from the safety count.
    for run in keys(&membership, "known_runs", MAX_RECORDS)? {
        let path = receipt_path(&directory, &run);
        // Taken before the read: a file replaced in between has another stamp next time.
        let now = stamp(&path);
        if now.is_none() || finished.get(&path) != now.as_ref() {
            match load(&path, MAX_RECEIPT_BYTES) {
                Ok(Some(value))
                    if valid_receipt(&value, &run).is_ok() && value["finished"] == true => {}
                _ => {
                    unfinished += 1;
                    continue;
                }
            }
        }
        if let Some(now) = now {
            still.insert(path, now);
        }
    }
    // Only the runs that the index still names: the retired ones go.
    *finished = still;
    Ok(unfinished)
}

/// Whether the provider that a receipt names is gone for good: no process has its recorded
/// birth marker, and its own process group has no member left. Any doubt answers `false`.
async fn provider_gone(provider: &Value) -> bool {
    let Some(process) = provider["pid"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0 && *value <= i32::MAX as u32)
    else {
        return false;
    };
    match crate::process_identity::process_marker(process).await {
        Ok(None) => {}
        // Another process took the number. Without a recorded birth marker nothing tells the two
        // apart, so that receipt stays as it is.
        Ok(Some(now))
            if provider["start_marker"]
                .as_str()
                .is_some_and(|then| then != now) => {}
        _ => return false,
    }
    // SAFETY: kill takes scalar values. Signal 0 delivers nothing; it only asks whether the
    // provider's own process group still has a member.
    let members = unsafe { libc::kill(-(process as libc::pid_t), 0) };
    members != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Finishes the receipts of turns that could not confirm their provider's stop, once that
/// provider is provably gone. One such receipt closes admission for every agent, and the turn
/// that wrote it never comes back to it. A receipt that a live turn still holds, one whose
/// provider never started or may still run, and an unreadable one all stay untouched. Returns
/// how many receipts it finished.
pub async fn reconcile(data: &Path) -> Result<usize, String> {
    let directory = directory(data)?;
    let active = {
        let _index_lock = Lock::serialize(&directory.join("index.lock"))?;
        keys(&index(&directory)?, "active_runs", MAX_ACTIVE)?
    };
    let mut finished = Vec::new();
    for run in active {
        let path = receipt_path(&directory, &run);
        // A live turn holds this lock for as long as it owns the receipt.
        let Ok(_owner) = Lock::acquire(&path.with_extension("lock")) else {
            continue;
        };
        let Ok(Some(mut value)) = load(&path, MAX_RECEIPT_BYTES) else {
            continue;
        };
        if valid_receipt(&value, &run).is_err()
            || value["finished"] == true
            || value["provider_started"] != true
            || value["cleanup_confirmed"] == true
            || !provider_gone(&value["provider"]).await
        {
            continue;
        }
        // The turn's own outcome stays when it recorded one. A turn that ended before it could
        // record one stopped without confirmation, which is what this code already means.
        if !value["outcome_kind"].is_string() || !value["outcome_code"].is_string() {
            value["outcome_kind"] = json!("runtime");
            value["outcome_code"] = json!("operational_stop_unconfirmed");
        }
        value["cleanup_confirmed"] = json!(true);
        value["finished"] = json!(true);
        value["state"] = json!("finished");
        value["updated_at"] = json!(crate::time_util::now_rfc3339());
        if valid_receipt(&value, &run).is_ok() && save(&path, &value, MAX_RECEIPT_BYTES).is_ok() {
            finished.push(run);
        }
    }
    if !finished.is_empty() {
        // The finished receipt is already durable, and `prepare` drops finished runs from the
        // active list too, so a failure here loses nothing.
        let _retired: Result<(), String> = (|| {
            let _index_lock = Lock::serialize(&directory.join("index.lock"))?;
            let mut membership = index(&directory)?;
            let active: Vec<_> = keys(&membership, "active_runs", MAX_ACTIVE)?
                .into_iter()
                .filter(|id| !finished.contains(id))
                .collect();
            membership["active_runs"] = json!(active);
            save(&directory.join("index.json"), &membership, MAX_INDEX_BYTES)
        })();
    }
    Ok(finished.len())
}
