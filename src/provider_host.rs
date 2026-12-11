//! Native, owner-installed provider host. It has no LastDB client and accepts
//! only authenticated, same-user requests carrying the scoped runtime bridge.
//! The host's private authentication state is never an input to the provider.
use crate::router::{CallFailureKind, OperationalFailure, OperationalReply};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Semaphore};
use uuid::Uuid;

#[path = "native_app_host.rs"]
mod native_app_host;

pub fn validate_app_delivery_target(target: &Value) -> Result<(), String> {
    native_app_host::validate_target(target)
}

const WIRE_LIMIT: usize = 2 * 1024 * 1024;
const LABEL: &str = "com.lastdb.lastcorp.provider-host";
const MAX_COORDINATORS: usize = 256;
static PRIVATE_APP_DATA: OnceLock<PathBuf> = OnceLock::new();

/// The trusted local launcher uses this for deny rules; it is never forwarded
/// to the model as an environment variable or a provider request field.
pub fn private_app_data() -> Option<&'static Path> {
    PRIVATE_APP_DATA.get().map(PathBuf::as_path)
}
const ENV_KEYS: &[&str] = &[
    "LASTCORP_CONTROL_SOCKET",
    "LASTCORP_RUN_TOKEN",
    "LASTCORP_RUN_ID",
    "LASTCORP_TOOL_BIN",
    "LASTCORP_GIT_DIRS_JSON",
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostState {
    protocol: u32,
    pid: u32,
    socket: String,
    auth: String,
    executable: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    auth: String,
    operation: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    extra_env: Vec<(String, String)>,
    #[serde(default)]
    timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordinator: Option<Coordinator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native: Option<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Coordinator {
    pid: u32,
    start_marker: String,
}

struct TrackedCoordinator {
    start_marker: String,
    unknown: bool,
}

struct Lifecycle {
    coordinators: BTreeMap<u32, TrackedCoordinator>,
    native_launch_unknown: usize,
    upgrade_pending: bool,
    upgrade_identity_unknown: bool,
    watched_binary: Option<PathBuf>,
    own_device: u64,
    own_inode: u64,
    journal: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    kind: String,
    code: String,
    text: String,
    active: usize,
    accepting: bool,
    #[serde(default)]
    coordinators: usize,
    #[serde(default)]
    coordinator_unknown: usize,
    #[serde(default)]
    native_launch_unknown: usize,
    #[serde(default)]
    upgrade_pending: bool,
    #[serde(default)]
    upgrade_identity_unknown: bool,
    #[serde(default)]
    upgrade_monitored: bool,
    #[serde(default)]
    lifecycle_protocol: u32,
}

fn reply(kind: &str, code: &str, text: String) -> Reply {
    Reply {
        kind: kind.into(),
        code: code.into(),
        text,
        active: 0,
        accepting: true,
        coordinators: 0,
        coordinator_unknown: 0,
        native_launch_unknown: 0,
        upgrade_pending: false,
        upgrade_identity_unknown: false,
        upgrade_monitored: false,
        lifecycle_protocol: 1,
    }
}

fn failed(code: &'static str, message: &str) -> OperationalFailure {
    OperationalFailure::runtime(code, message)
}

#[cfg(target_os = "macos")]
pub fn actually_sandboxed() -> Result<bool, String> {
    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            operation: *const libc::c_char,
            filter: libc::c_int,
            ...
        ) -> libc::c_int;
    }
    // A null operation asks the kernel whether this PID has a sandbox profile;
    // no environment marker or permitted-path probe can waive that profile.
    let result = unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) };
    if result < 0 {
        Err("Cannot establish native sandbox status".into())
    } else {
        Ok(result != 0)
    }
}

#[cfg(not(target_os = "macos"))]
pub fn actually_sandboxed() -> Result<bool, String> {
    Err("The native provider host is supported on macOS".into())
}

fn owner() -> Result<(), String> {
    if std::env::var_os("LASTCORP_RUN_TOKEN").is_some() {
        return Err("Provider host lifecycle is an owner operation".into());
    }
    if actually_sandboxed()? {
        return Err("Run provider-host serve/install from the native installed binary outside the app sandbox".into());
    }
    Ok(())
}

fn data_dir(args: &[String]) -> Result<PathBuf, String> {
    let explicit = args
        .iter()
        .position(|v| v == "--data-dir")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let path = explicit
        .or_else(|| std::env::var("LASTDB_APP_DATA").ok())
        .or_else(|| std::env::var("LASTDB_APP_DATA_DIR").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            crate::config_env::lastdb_apps_root()
                .join(crate::registry_catalog::self_app_id())
                .join("data")
        });
    if !path.is_absolute() {
        return Err("Provider host data directory must be absolute".into());
    }
    if matches!(args.first().map(String::as_str), Some("serve" | "install")) {
        std::fs::create_dir_all(&path)
            .map_err(|_| "Cannot create provider host app data".to_string())?;
    }
    path.canonicalize()
        .map_err(|_| "Cannot resolve provider host app data".into())
}

fn private_dir(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta)
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != unsafe { libc::geteuid() } =>
        {
            return Err("Provider host directory ownership is invalid".into())
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|_| "Cannot create private provider host directory".to_string())?,
        Err(_) => return Err("Cannot inspect provider host directory".into()),
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|_| "Cannot protect provider host directory".into())
}

fn state_path(data: &Path) -> PathBuf {
    data.join("provider-host/state.json")
}

fn read_state(data: &Path) -> Result<HostState, String> {
    let parent = data.join("provider-host");
    let meta = std::fs::symlink_metadata(&parent)
        .map_err(|_| "Provider host is not installed".to_string())?;
    if !meta.is_dir()
        || meta.file_type().is_symlink()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
    {
        return Err("Provider host directory is not private".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(state_path(data))
        .map_err(|_| "Provider host is not running".to_string())?;
    let meta = file
        .metadata()
        .map_err(|_| "Cannot inspect provider host state".to_string())?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > 8192
    {
        return Err("Provider host state is not private".into());
    }
    let mut bytes = Vec::new();
    file.take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read provider host state".to_string())?;
    let state: HostState =
        serde_json::from_slice(&bytes).map_err(|_| "Provider host state is invalid".to_string())?;
    if state.protocol != 1
        || state.auth.len() != 64
        || !state.auth.bytes().all(|b| b.is_ascii_hexdigit())
        || !Path::new(&state.socket).is_absolute()
    {
        return Err("Provider host state is incompatible".into());
    }
    Ok(state)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary)
        .map_err(|_| "Cannot create private provider host state".to_string())?;
    let result = file
        .write_all(bytes)
        .and_then(|_| file.sync_all())
        .and_then(|_| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|_| "Cannot save provider host state".into())
}

fn same_binary(state: &HostState) -> Result<(), String> {
    let own = std::env::current_exe()
        .and_then(std::fs::metadata)
        .map_err(|_| "Cannot identify provider client binary".to_string())?;
    let host = std::fs::metadata(&state.executable)
        .map_err(|_| "Cannot identify provider host binary".to_string())?;
    if own.dev() != host.dev() || own.ino() != host.ino() {
        return Err(
            "Provider host uses another app version; drain and reinstall the native helper".into(),
        );
    }
    Ok(())
}

fn installed_binary() -> PathBuf {
    crate::config_env::lastdb_apps_root()
        .join(crate::registry_catalog::self_app_id())
        .join("current/source/dist/lastcorp")
}

impl Lifecycle {
    fn load(directory: &Path, state: &HostState) -> Result<Self, String> {
        let journal = directory.join("coordinators.json");
        let records: Vec<Coordinator> = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&journal)
        {
            Ok(file) => {
                let metadata = file
                    .metadata()
                    .map_err(|_| "Cannot inspect provider coordinator state".to_string())?;
                if !metadata.is_file()
                    || metadata.uid() != unsafe { libc::geteuid() }
                    || metadata.mode() & 0o077 != 0
                    || metadata.len() > 128 * 1024
                {
                    return Err("Provider coordinator state is not private or bounded".into());
                }
                let mut bytes = Vec::new();
                file.take(128 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "Cannot read provider coordinator state".to_string())?;
                serde_json::from_slice(&bytes).map_err(|_| {
                    "Provider coordinator state is invalid; preserve it for reconciliation"
                        .to_string()
                })?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => return Err("Cannot inspect provider coordinator state".into()),
        };
        if records.len() > MAX_COORDINATORS {
            return Err("Provider coordinator state exceeds its bound".into());
        }
        let mut coordinators = BTreeMap::new();
        for record in records {
            if !valid_coordinator(&record)
                || coordinators
                    .insert(
                        record.pid,
                        TrackedCoordinator {
                            start_marker: record.start_marker,
                            unknown: true,
                        },
                    )
                    .is_some()
            {
                return Err(
                    "Provider coordinator state has invalid or duplicate identities".into(),
                );
            }
        }
        let (owned, native_launch_unknown) = native_app_host::owned_coordinators(
            private_app_data().ok_or("Native host has no app state binding")?,
        )?;
        for (pid, start_marker) in owned {
            let record = Coordinator { pid, start_marker };
            if !valid_coordinator(&record) {
                return Err("Owned native coordinator receipt has invalid identity".into());
            }
            coordinators
                .entry(record.pid)
                .or_insert(TrackedCoordinator {
                    start_marker: record.start_marker,
                    unknown: true,
                });
        }
        if coordinators.len() > MAX_COORDINATORS {
            return Err("Native coordinator receipts exceed provider capacity".into());
        }
        let stable = installed_binary();
        let own = std::fs::metadata(&state.executable)
            .map_err(|_| "Cannot identify provider host executable".to_string())?;
        // A manual, unregistered candidate can still be qualified. It must not
        // retire itself in response to an unrelated installed app's version.
        let watched_binary = std::fs::metadata(&stable)
            .ok()
            .filter(|file| file.dev() == own.dev() && file.ino() == own.ino())
            .map(|_| stable);
        Ok(Self {
            coordinators,
            native_launch_unknown,
            upgrade_pending: false,
            upgrade_identity_unknown: false,
            watched_binary,
            own_device: own.dev(),
            own_inode: own.ino(),
            journal,
        })
    }

    fn persist(&self) -> Result<(), String> {
        let records: Vec<_> = self
            .coordinators
            .iter()
            .map(|(pid, record)| Coordinator {
                pid: *pid,
                start_marker: record.start_marker.clone(),
            })
            .collect();
        write_private(
            &self.journal,
            &serde_json::to_vec(&records)
                .map_err(|_| "Cannot encode provider coordinator state".to_string())?,
        )
    }

    fn register(&mut self, coordinator: &Coordinator) -> Result<(), String> {
        if self
            .coordinators
            .get(&coordinator.pid)
            .is_some_and(|value| value.start_marker == coordinator.start_marker)
        {
            return Ok(());
        }
        if !self.coordinators.contains_key(&coordinator.pid)
            && self.coordinators.len() >= MAX_COORDINATORS
        {
            return Err(
                "Provider coordinator capacity is full; wait for known coordinators to finish"
                    .into(),
            );
        }
        let previous = self.coordinators.insert(
            coordinator.pid,
            TrackedCoordinator {
                start_marker: coordinator.start_marker.clone(),
                unknown: false,
            },
        );
        if let Err(error) = self.persist() {
            match previous {
                Some(value) => {
                    self.coordinators.insert(coordinator.pid, value);
                }
                None => {
                    self.coordinators.remove(&coordinator.pid);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    fn status(&self, response: &mut Reply) {
        response.coordinators = self.coordinators.len();
        response.coordinator_unknown = self
            .coordinators
            .values()
            .filter(|record| record.unknown)
            .count();
        response.native_launch_unknown = self.native_launch_unknown;
        response.upgrade_pending = self.upgrade_pending;
        response.upgrade_identity_unknown = self.upgrade_identity_unknown;
        response.upgrade_monitored = self.watched_binary.is_some();
    }
}

fn valid_coordinator(value: &Coordinator) -> bool {
    value.pid > 0
        && value.pid <= i32::MAX as u32
        && !value.start_marker.is_empty()
        && value.start_marker.len() <= 256
        && value
            .start_marker
            .bytes()
            .all(|value| value.is_ascii_graphic())
}

async fn refresh_lifecycle(lifecycle: &Mutex<Lifecycle>, _state: &HostState) -> Result<(), String> {
    let (records, stable, own_device, own_inode) = {
        let value = lifecycle
            .lock()
            .map_err(|_| "Provider lifecycle lock failed".to_string())?;
        (
            value
                .coordinators
                .iter()
                .map(|(pid, record)| Coordinator {
                    pid: *pid,
                    start_marker: record.start_marker.clone(),
                })
                .collect::<Vec<_>>(),
            value.watched_binary.clone(),
            value.own_device,
            value.own_inode,
        )
    };
    let mut observations = Vec::new();
    for record in records {
        let observed = crate::agent_owner::process_marker(record.pid).await;
        observations.push((record, observed));
    }
    let installed = stable.map(std::fs::metadata);
    let mut value = lifecycle
        .lock()
        .map_err(|_| "Provider lifecycle lock failed".to_string())?;
    let mut changed = false;
    for (record, observed) in observations {
        if !value
            .coordinators
            .get(&record.pid)
            .is_some_and(|current| current.start_marker == record.start_marker)
        {
            continue;
        }
        match observed {
            Ok(Some(marker)) if marker == record.start_marker => {
                value.coordinators.get_mut(&record.pid).unwrap().unknown = false;
            }
            Ok(_) => {
                value.coordinators.remove(&record.pid);
                changed = true;
            }
            Err(_) => {
                value.coordinators.get_mut(&record.pid).unwrap().unknown = true;
            }
        }
    }
    match installed {
        Some(Ok(installed)) => {
            value.upgrade_pending = installed.dev() != own_device || installed.ino() != own_inode;
            value.upgrade_identity_unknown = false;
        }
        Some(_) => {
            value.upgrade_identity_unknown = true;
        }
        None => {}
    }
    if changed {
        value.persist()?;
    }
    Ok(())
}

async fn write_frame<T: Serialize>(
    stream: &mut (impl AsyncWriteExt + Unpin),
    value: &T,
) -> Result<(), String> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| "Cannot encode provider host message".to_string())?;
    if bytes.len() > WIRE_LIMIT {
        return Err("Provider host message exceeds 2 MiB".into());
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(&bytes).await
    })
    .await
    .map_err(|_| "Provider host write timed out".to_string())?
    .map_err(|_| "Provider host connection failed".into())
}

async fn read_frame<T: for<'de> Deserialize<'de>>(
    stream: &mut (impl AsyncReadExt + Unpin),
) -> Result<T, String> {
    let length = stream
        .read_u32()
        .await
        .map_err(|_| "Provider host connection ended".to_string())? as usize;
    if length == 0 || length > WIRE_LIMIT {
        return Err("Provider host message exceeds its bound".into());
    }
    let mut bytes = vec![0; length];
    stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| "Provider host connection ended".to_string())?;
    serde_json::from_slice(&bytes).map_err(|_| "Provider host message is invalid".into())
}

fn peer(stream: &UnixStream) -> Result<(), String> {
    if stream
        .peer_cred()
        .map_err(|_| "Cannot identify provider host peer".to_string())?
        .uid()
        != unsafe { libc::geteuid() }
    {
        return Err("Provider host peer is not the owner".into());
    }
    Ok(())
}

fn forbidden_directory(path: &Path) -> bool {
    let Ok(home) = PathBuf::from(crate::config_env::home_dir()).canonicalize() else {
        return true;
    };
    if home.starts_with(path) {
        return true;
    }
    let codex = home.join(".codex");
    let codex = codex.canonicalize().unwrap_or(codex);
    let worktrees = codex.join("worktrees");
    let worktrees = worktrees.canonicalize().unwrap_or(worktrees);
    // DEV lives below .codex/worktrees. Granting that exact owner-approved
    // descendant must not grant auth/config/session files beside worktrees.
    if (path.starts_with(&codex) || codex.starts_with(path))
        && !(path.starts_with(&worktrees) && path != worktrees.as_path())
    {
        return true;
    }
    let mut private = vec![
        home.join(".lastdb"),
        home.join(".ssh"),
        home.join(".aws"),
        home.join(".claude"),
        home.join(".config/gh"),
        crate::config_env::lastdb_apps_root(),
    ];
    if let Some(data) = private_app_data() {
        private.push(data.to_path_buf());
    }
    if let Some(custom) = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        let custom = custom.canonicalize().unwrap_or(custom);
        if custom != codex {
            private.push(custom);
        }
    }
    private.into_iter().any(|secret| {
        let secret = secret.canonicalize().unwrap_or(secret);
        path.starts_with(&secret) || secret.starts_with(path)
    })
}

fn validate(request: &Request) -> Result<(), String> {
    if request.model.is_empty()
        || request.model.len() > 200
        || request.model.contains('\0')
        || request.prompt.is_empty()
        || request.prompt.len() > 1536 * 1024
        || !(1..=1_800_000).contains(&request.timeout_ms)
    {
        return Err("Provider request model, prompt or deadline is invalid".into());
    }
    let cwd = Path::new(&request.cwd);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err("Provider workspace must be an absolute directory".into());
    }
    let canonical_cwd = cwd
        .canonicalize()
        .map_err(|_| "Cannot resolve provider workspace".to_string())?;
    if forbidden_directory(&canonical_cwd) {
        return Err(
            "Provider workspace overlaps private native state or a broad owner directory".into(),
        );
    }
    crate::config_env::refuse_install_tree(cwd, "provider host")?;
    if request.extra_env.len() != ENV_KEYS.len() {
        return Err("Provider request must carry exactly the scoped runtime bridge".into());
    }
    for key in ENV_KEYS {
        let values: Vec<_> = request
            .extra_env
            .iter()
            .filter(|(name, _)| name == key)
            .collect();
        if values.len() != 1
            || values[0].1.is_empty()
            || values[0].1.len() > 4096
            || values[0].1.contains('\0')
        {
            return Err("Provider bridge environment is invalid".into());
        }
        if matches!(*key, "LASTCORP_TOOL_BIN" | "LASTCORP_CONTROL_SOCKET")
            && !Path::new(&values[0].1).is_absolute()
        {
            return Err("Provider bridge paths must be absolute".into());
        }
    }
    let tool = request
        .extra_env
        .iter()
        .find(|(key, _)| key == "LASTCORP_TOOL_BIN")
        .unwrap();
    let own = std::env::current_exe()
        .and_then(std::fs::metadata)
        .map_err(|_| "Cannot identify provider tool".to_string())?;
    let tool =
        std::fs::metadata(&tool.1).map_err(|_| "Cannot identify provider tool".to_string())?;
    if own.dev() != tool.dev() || own.ino() != tool.ino() {
        return Err("Provider bridge tool is not this installed native binary".into());
    }
    let git_dirs = request
        .extra_env
        .iter()
        .find(|(key, _)| key == "LASTCORP_GIT_DIRS_JSON")
        .unwrap();
    let git_dirs: Vec<String> = serde_json::from_str(&git_dirs.1)
        .map_err(|_| "Provider Git directory policy must be a JSON array".to_string())?;
    if git_dirs.len() > 8 {
        return Err("Provider Git directory policy exceeds its bound".into());
    }
    for directory in git_dirs {
        let path = PathBuf::from(&directory);
        if !path.is_absolute()
            || !path.is_dir()
            || path.canonicalize().ok().as_ref() != Some(&path)
            || path.parent().is_none()
            || forbidden_directory(&path)
        {
            return Err(
                "Provider Git directory policy contains an invalid, noncanonical or private path"
                    .into(),
            );
        }
    }
    let coordinator = request
        .coordinator
        .as_ref()
        .ok_or_else(|| "Provider request lacks its native coordinator identity".to_string())?;
    if !valid_coordinator(coordinator) {
        return Err("Provider native coordinator identity is invalid".into());
    }
    Ok(())
}

fn encode(result: Result<OperationalReply, OperationalFailure>) -> Reply {
    match result {
        Ok(OperationalReply::Completed(text)) => reply("completed", "", text),
        Ok(OperationalReply::Cancelled) => reply("cancelled", "", String::new()),
        Err(OperationalFailure::Provider(kind)) => match kind {
            CallFailureKind::Exhausted(text) => reply("provider", "exhausted", text),
            CallFailureKind::RateLimited(text) => reply("provider", "rate_limited", text),
            CallFailureKind::AuthError(text) => reply("provider", "auth_error", text),
            CallFailureKind::Transient(text) => reply("provider", "transient", text),
        },
        Err(OperationalFailure::Runtime { code, message }) => reply("runtime", code, message),
    }
}

fn decode(reply: Reply) -> Result<OperationalReply, OperationalFailure> {
    match reply.kind.as_str() {
        "completed" => Ok(OperationalReply::Completed(reply.text)),
        "cancelled" => Ok(OperationalReply::Cancelled),
        "provider" => Err(OperationalFailure::Provider(match reply.code.as_str() {
            "exhausted" => CallFailureKind::Exhausted(reply.text),
            "rate_limited" => CallFailureKind::RateLimited(reply.text),
            "auth_error" => CallFailureKind::AuthError(reply.text),
            _ => CallFailureKind::Transient(reply.text),
        })),
        "runtime" => {
            let code = match reply.code.as_str() {
                "operational_turn_failed" => "operational_turn_failed",
                "operational_turn_timeout" => "operational_turn_timeout",
                _ => "operational_stop_unconfirmed",
            };
            Err(OperationalFailure::runtime(code, reply.text))
        }
        _ => Err(failed(
            "operational_stop_unconfirmed",
            "Provider host returned an unknown outcome; reconcile before resuming",
        )),
    }
}

pub async fn invoke(
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    mut cancel: watch::Receiver<bool>,
    timeout_ms: u64,
) -> Result<OperationalReply, OperationalFailure> {
    if *cancel.borrow() {
        return Ok(OperationalReply::Cancelled);
    }
    let data = data_dir(&[])
        .map_err(|message| OperationalFailure::runtime("operational_turn_failed", message))?;
    let state = read_state(&data)
        .and_then(|state| {
            same_binary(&state)?;
            Ok(state)
        })
        .map_err(|message| OperationalFailure::runtime("operational_turn_failed", message))?;
    let mut stream =
        tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&state.socket))
            .await
            .map_err(|_| failed("operational_turn_failed", "Provider host is unavailable"))?
            .map_err(|_| {
                failed(
            "operational_turn_failed",
            "Provider host is unavailable; install the native helper outside the app sandbox",
        )
            })?;
    peer(&stream).map_err(|_| {
        failed(
            "operational_turn_failed",
            "Provider host identity was refused",
        )
    })?;
    let request = Request {
        auth: state.auth,
        operation: "invoke".into(),
        model: model.into(),
        prompt: prompt.into(),
        cwd: cwd.into(),
        extra_env: extra_env.to_vec(),
        timeout_ms,
        coordinator: Some(Coordinator {
            pid: std::process::id(),
            start_marker: crate::agent_owner::process_marker(std::process::id())
                .await
                .map_err(|_| {
                    failed(
                        "operational_turn_failed",
                        "Cannot identify the native provider coordinator",
                    )
                })?
                .ok_or_else(|| {
                    failed(
                        "operational_turn_failed",
                        "Native provider coordinator is no longer present",
                    )
                })?,
        }),
        native: None,
    };
    validate(&request)
        .map_err(|message| OperationalFailure::runtime("operational_turn_failed", message))?;
    write_frame(&mut stream, &request).await.map_err(|_| {
        failed(
            "operational_stop_unconfirmed",
            "Provider host admission result is unknown; reconcile before resuming",
        )
    })?;
    let (mut input, mut output) = stream.into_split();
    let receive = async { read_frame::<Reply>(&mut input).await };
    tokio::pin!(receive);
    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms.saturating_add(15_000)));
    tokio::pin!(deadline);
    let mut cancellation_sent = false;
    loop {
        tokio::select! {
            response = &mut receive => return decode(response.map_err(|_| failed("operational_stop_unconfirmed", "Provider host disconnected before confirmed provider cleanup"))?),
            _ = cancel.changed(), if !cancellation_sent => {
                if *cancel.borrow() || cancel.has_changed().is_err() {
                    cancellation_sent = true;
                    output.write_all(b"C").await.map_err(|_| failed("operational_stop_unconfirmed", "Cannot confirm provider cancellation"))?;
                }
            },
            _ = &mut deadline => return Err(failed("operational_stop_unconfirmed", "Provider host did not confirm its owned process group stopped; preserve and reconcile")),
        }
    }
}

struct Active(Arc<AtomicUsize>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn native_call(operation: &str, payload: Value) -> Result<Value, String> {
    let data = data_dir(&[])?;
    let state = read_state(&data)?;
    same_binary(&state)?;
    let mut stream =
        tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&state.socket))
            .await
            .map_err(|_| "Native host is unavailable")?
            .map_err(|_| "Native host is unavailable")?;
    peer(&stream)?;
    let pid = std::process::id();
    let marker = crate::agent_owner::process_marker(pid)
        .await
        .map_err(|_| "Native client identity is unknown")?
        .ok_or("Native client exited")?;
    let request = Request {
        auth: state.auth,
        operation: operation.into(),
        model: String::new(),
        prompt: String::new(),
        cwd: String::new(),
        extra_env: Vec::new(),
        timeout_ms: 0,
        coordinator: Some(Coordinator {
            pid,
            start_marker: marker,
        }),
        native: Some(payload),
    };
    write_frame(&mut stream, &request).await?;
    let response: Reply = tokio::time::timeout(Duration::from_secs(1800), read_frame(&mut stream))
        .await
        .map_err(|_| "Native effect outcome is unknown; observe its durable receipt")??;
    match response.kind.as_str() {
        "native_result" => serde_json::from_str(&response.text)
            .map_err(|_| "Native effect receipt is invalid".into()),
        "native_error" => Err(response.text),
        _ => Err("Native effect outcome is unknown; observe its durable receipt".into()),
    }
}

/// Trusted broker only. Native effects finish and journal their result even if
/// this client disconnects; a model never supplies target policy or app argv.
pub async fn app_delivery(operation: &str, request: &Value) -> Result<Value, String> {
    if !matches!(operation, "deliver" | "observe") {
        return Err("Unsupported native app operation".into());
    }
    native_call(
        "app_delivery",
        json!({"operation":operation,"request":request}),
    )
    .await
}

pub async fn start_coordinator(request: &Value) -> Result<Value, String> {
    native_call("start_coordinator", request.clone()).await
}

async fn connection(
    mut stream: UnixStream,
    state: Arc<HostState>,
    accepting: Arc<Mutex<bool>>,
    active: Arc<AtomicUsize>,
    jobs: Arc<Semaphore>,
    native_jobs: Arc<Semaphore>,
    lifecycle: Arc<Mutex<Lifecycle>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    peer(&stream)?;
    let request: Request = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut stream))
        .await
        .map_err(|_| "Provider request timed out".to_string())??;
    if request.auth.len() != 64
        || request
            .auth
            .bytes()
            .zip(state.auth.bytes())
            .fold(0u8, |difference, (a, b)| difference | (a ^ b))
            != 0
    {
        return Err("Provider host authentication refused".into());
    }
    if matches!(request.operation.as_str(), "ping" | "drain") {
        if request.operation == "drain" {
            let mut admission = accepting
                .lock()
                .map_err(|_| "Provider admission lock failed".to_string())?;
            let value = lifecycle
                .lock()
                .map_err(|_| "Provider lifecycle lock failed".to_string())?;
            // Installation must not strand a coordinator between turns. The
            // same admission gate serializes this check with registration.
            if value.coordinators.is_empty()
                && value.native_launch_unknown == 0
                && !value.upgrade_identity_unknown
                && active.load(Ordering::SeqCst) == 0
            {
                *admission = false;
            }
        }
        let mut response = reply("status", "", String::new());
        response.active = active.load(Ordering::SeqCst);
        response.accepting = accepting.lock().map(|value| *value).unwrap_or(false);
        lifecycle
            .lock()
            .map_err(|_| "Provider lifecycle lock failed".to_string())?
            .status(&mut response);
        return write_frame(&mut stream, &response).await;
    }
    if matches!(
        request.operation.as_str(),
        "app_delivery" | "start_coordinator"
    ) {
        let coordinator = request
            .coordinator
            .as_ref()
            .filter(|value| valid_coordinator(value))
            .ok_or("Native effect client identity is missing")?;
        if stream
            .peer_cred()
            .map_err(|_| "Cannot identify native effect peer")?
            .pid()
            .is_some_and(|pid| pid as u32 != coordinator.pid)
            || crate::agent_owner::process_marker(coordinator.pid)
                .await
                .map_err(|_| "Native effect client identity is unknown")?
                .as_deref()
                != Some(coordinator.start_marker.as_str())
        {
            return Err("Native effect client identity changed".into());
        }
        let payload = request
            .native
            .as_ref()
            .filter(|v| v.is_object())
            .ok_or("Native effect payload is missing")?;
        let admitted = {
            let admission = accepting
                .lock()
                .map_err(|_| "Native admission lock failed")?;
            if *admission && !*shutdown.borrow() {
                active.fetch_add(1, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        if !admitted {
            return write_frame(
                &mut stream,
                &reply(
                    "native_error",
                    "",
                    "Native host is draining; inspect the durable effect receipt before retrying"
                        .into(),
                ),
            )
            .await;
        }
        let _active = Active(active);
        // Separate native slots avoid deadlock when model turns await a native
        // delivery. Active includes queued effects, preventing helper rollover.
        let _permit = native_jobs
            .acquire_owned()
            .await
            .map_err(|_| "Native effects stopped")?;
        let data = private_app_data().ok_or("Native host has no app state binding")?;
        let result = if request.operation == "app_delivery" {
            native_app_host::delivery(
                data,
                payload["operation"].as_str().unwrap_or(""),
                &payload["request"],
            )
            .await
        } else {
            let result = native_app_host::start_coordinator(data, payload).await;
            // A failed response can follow a successful spawn. Reload the
            // durable native receipts before releasing active admission, and
            // preserve unknown identities even when the call returned Err.
            let recovery = native_app_host::owned_coordinators(data);
            let mut value = lifecycle
                .lock()
                .map_err(|_| "Native lifecycle lock failed")?;
            match recovery {
                Ok((records, unknown)) => {
                    value.native_launch_unknown = unknown;
                    for (pid, start_marker) in records {
                        if let Err(error) = value.register(&Coordinator { pid, start_marker }) {
                            value.native_launch_unknown = value.native_launch_unknown.max(1);
                            return Err(error);
                        }
                    }
                }
                Err(error) => {
                    value.native_launch_unknown = value.native_launch_unknown.max(1);
                    return Err(error);
                }
            }
            result
        };
        // Never select on client EOF or shutdown here: privileged effects own
        // their process/receipt until complete or explicitly uncertain.
        let response = match result {
            Ok(value) => reply(
                "native_result",
                "",
                serde_json::to_string(&value).map_err(|_| "Cannot encode native receipt")?,
            ),
            Err(error) => reply("native_error", "", error),
        };
        return write_frame(&mut stream, &response).await;
    }
    if request.operation != "invoke" {
        return Err("Unknown provider host operation".into());
    }
    validate(&request)?;
    let coordinator = request.coordinator.as_ref().unwrap();
    if stream
        .peer_cred()
        .map_err(|_| "Cannot identify native coordinator peer".to_string())?
        .pid()
        .is_some_and(|pid| pid as u32 != coordinator.pid)
    {
        return Err("Provider coordinator does not match its native client".into());
    }
    if crate::agent_owner::process_marker(coordinator.pid)
        .await
        .map_err(|_| "Provider native coordinator identity is unknown".to_string())?
        .as_deref()
        != Some(coordinator.start_marker.as_str())
    {
        return Err("Provider native coordinator birth marker changed".into());
    }
    let Ok(_permit) = jobs.try_acquire_owned() else {
        return write_frame(
            &mut stream,
            &reply(
                "runtime",
                "operational_turn_failed",
                "Provider host is busy; no process was started".into(),
            ),
        )
        .await;
    };
    let admitted = {
        let admission = accepting
            .lock()
            .map_err(|_| "Provider admission lock failed".to_string())?;
        if *admission && !*shutdown.borrow() {
            lifecycle
                .lock()
                .map_err(|_| "Provider lifecycle lock failed".to_string())?
                .register(coordinator)?;
            active.fetch_add(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    };
    if !admitted {
        return write_frame(
            &mut stream,
            &reply(
                "runtime",
                "operational_turn_failed",
                "Provider host is draining; no process was started".into(),
            ),
        )
        .await;
    }
    let _active = Active(active);
    let (cancel, receiver) = watch::channel(false);
    let (mut input, mut output) = stream.into_split();
    let dispatch = crate::router::invoke_local_operational_codex(
        &request.model,
        &request.prompt,
        &request.cwd,
        &request.extra_env,
        receiver,
        request.timeout_ms,
    );
    tokio::pin!(dispatch);
    let mut control = [0u8; 1];
    let result = tokio::select! {
        result = &mut dispatch => result,
        _ = input.read(&mut control) => { let _ = cancel.send(true); dispatch.await },
        _ = shutdown.changed() => { let _ = cancel.send(true); dispatch.await },
    };
    // The local dispatcher confirms process-group disappearance before its
    // future resolves. EOF/cancel never drops that cleanup future prematurely.
    write_frame(&mut output, &encode(result)).await
}

struct HostCleanup {
    data: PathBuf,
    socket_dir: PathBuf,
    auth: String,
    _lock: File,
}
impl Drop for HostCleanup {
    fn drop(&mut self) {
        if read_state(&self.data).is_ok_and(|state| state.auth == self.auth) {
            let _ = std::fs::remove_file(state_path(&self.data));
        }
        let _ = std::fs::remove_file(self.socket_dir.join("host.sock"));
        let _ = std::fs::remove_dir(&self.socket_dir);
    }
}

async fn serve(data: PathBuf) -> Result<Value, String> {
    owner()?;
    PRIVATE_APP_DATA
        .set(data.clone())
        .map_err(|_| "Provider host app data is already bound".to_string())?;
    let directory = data.join("provider-host");
    private_dir(&directory)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory.join("host.lock"))
        .map_err(|_| "Cannot lock provider host".to_string())?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Provider host already owns this app data".into());
    }
    let socket_dir =
        PathBuf::from("/tmp").join(format!("lastcorp-provider-{}", Uuid::new_v4().simple()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&socket_dir)
        .map_err(|_| "Cannot create owned provider socket directory".to_string())?;
    let auth = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let _cleanup = HostCleanup {
        data: data.clone(),
        socket_dir: socket_dir.clone(),
        auth: auth.clone(),
        _lock: lock,
    };
    let socket = socket_dir.join("host.sock");
    let listener = UnixListener::bind(&socket)
        .map_err(|_| "Cannot bind private provider socket".to_string())?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| "Cannot protect provider socket".to_string())?;
    let state = Arc::new(HostState {
        protocol: 1,
        pid: std::process::id(),
        socket: socket.to_string_lossy().into(),
        auth,
        executable: std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|_| "Cannot identify native provider binary".to_string())?
            .to_string_lossy()
            .into(),
    });
    write_private(
        &state_path(&data),
        &serde_json::to_vec(&*state)
            .map_err(|_| "Cannot encode native provider state".to_string())?,
    )?;
    let accepting = Arc::new(Mutex::new(true));
    let lifecycle = Arc::new(Mutex::new(Lifecycle::load(&directory, &state)?));
    let active = Arc::new(AtomicUsize::new(0));
    let jobs = Arc::new(Semaphore::new(4));
    let native_jobs = Arc::new(Semaphore::new(2));
    let connections = Arc::new(Semaphore::new(16));
    let (shutdown, signal) = watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();
    let termination = async {
        let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|_| "Cannot install provider host termination handler".to_string())?;
        tokio::select! { _ = signal.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        Ok::<(), String>(())
    };
    tokio::pin!(termination);
    let mut rollover = tokio::time::interval(Duration::from_secs(10));
    rollover.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let stopped = loop {
        tokio::select! {
            result = &mut termination => break result,
            result = listener.accept() => {
                let (stream, _) = match result { Ok(connection) => connection, Err(_) => break Err("Provider host listener failed".to_string()) };
                let Ok(permit) = connections.clone().try_acquire_owned() else { continue; };
                let (state, accepting, active, jobs, native_jobs, lifecycle, signal) = (state.clone(), accepting.clone(), active.clone(), jobs.clone(), native_jobs.clone(), lifecycle.clone(), signal.clone());
                tasks.spawn(async move { let _permit = permit; let _ = connection(stream, state, accepting, active, jobs, native_jobs, lifecycle, signal).await; });
            },
            _ = rollover.tick() => {
                if refresh_lifecycle(&lifecycle, &state).await.is_err() {
                    if let Ok(mut value) = lifecycle.lock() { value.upgrade_identity_unknown = true; }
                    continue;
                }
                let mut admission = accepting.lock().map_err(|_| "Provider admission lock failed".to_string())?;
                let value = lifecycle.lock().map_err(|_| "Provider lifecycle lock failed".to_string())?;
                if value.upgrade_pending && !value.upgrade_identity_unknown && value.coordinators.is_empty()
                    && value.native_launch_unknown == 0
                    && active.load(Ordering::SeqCst) == 0 && connections.available_permits() == 16 {
                    *admission = false;
                    break Ok(());
                }
            },
            _ = tasks.join_next(), if !tasks.is_empty() => {},
        }
    };
    if let Ok(mut value) = accepting.lock() {
        *value = false;
    }
    let _ = shutdown.send(true);
    while tasks.join_next().await.is_some() {}
    stopped?;
    Ok(json!({"provider_host":"stopped","active":active.load(Ordering::SeqCst)}))
}

async fn control(data: &Path, operation: &str) -> Result<Reply, String> {
    let state = read_state(data)?;
    let mut stream =
        tokio::time::timeout(Duration::from_secs(3), UnixStream::connect(&state.socket))
            .await
            .map_err(|_| "Provider host is unavailable".to_string())?
            .map_err(|_| "Provider host is unavailable".to_string())?;
    peer(&stream)?;
    let request = Request {
        auth: state.auth,
        operation: operation.into(),
        model: String::new(),
        prompt: String::new(),
        cwd: String::new(),
        extra_env: Vec::new(),
        timeout_ms: 0,
        coordinator: None,
        native: None,
    };
    write_frame(&mut stream, &request).await?;
    tokio::time::timeout(Duration::from_secs(3), read_frame(&mut stream))
        .await
        .map_err(|_| "Provider host status timed out".to_string())?
}

fn plist_path() -> PathBuf {
    PathBuf::from(crate::config_env::home_dir())
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// Pure local configuration discovery. No credentials, LastDB calls or owner
/// lifecycle permission are involved in deciding whether admission can wait.
pub fn configured() -> bool {
    plist_path().is_file()
        || data_dir(&[])
            .ok()
            .is_some_and(|data| state_path(&data).is_file())
}

async fn readiness_at(data: &Path) -> Result<Value, String> {
    let status = control(data, "ping").await?;
    if status.kind != "status" {
        return Err("Provider host status is unknown".into());
    }
    let state = read_state(data)?;
    Ok(
        json!({"provider_host":"running","pid":state.pid,"active":status.active,"accepting":status.accepting,
        "matching_binary":same_binary(&state).is_ok(),"coordinators":status.coordinators,"coordinator_unknown":status.coordinator_unknown,
        "native_launch_unknown":status.native_launch_unknown,
        "upgrade_pending":status.upgrade_pending,"upgrade_identity_unknown":status.upgrade_identity_unknown,
        "upgrade_monitored":status.upgrade_monitored,"lifecycle_protocol":status.lifecycle_protocol}),
    )
}

/// Read-only router admission: callable inside the app sandbox and independent
/// of the owner-only installation/serve commands and their environment guard.
pub async fn readiness() -> Result<Value, String> {
    readiness_at(&data_dir(&[])?).await
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

async fn launchctl(args: &[&str], required: bool) -> Result<(), String> {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new("/bin/launchctl")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "Provider host launchctl timed out".to_string())?
    .map_err(|_| "Cannot manage provider host LaunchAgent".to_string())?;
    if required && !output.status.success() {
        return Err("Provider host LaunchAgent command failed".into());
    }
    Ok(())
}

async fn install(data: PathBuf) -> Result<Value, String> {
    owner()?;
    let binary = installed_binary();
    let own = std::env::current_exe()
        .and_then(std::fs::metadata)
        .map_err(|_| "Cannot identify installer binary".to_string())?;
    let installed = std::fs::metadata(&binary)
        .map_err(|_| "Provider host requires the registry-installed native binary".to_string())?;
    if own.dev() != installed.dev() || own.ino() != installed.ino() {
        return Err(
            "Install the provider host using the registry current/source/dist/lastcorp binary"
                .into(),
        );
    }
    if let Ok(status) = control(&data, "ping").await {
        let state = read_state(&data)?;
        if same_binary(&state).is_ok() && status.accepting {
            if !plist_path().is_file() {
                return Err("A manual provider host is running; finish its coordinators and stop it before installing the LaunchAgent".into());
            }
            return readiness_at(&data).await;
        }
        if status.lifecycle_protocol == 0 {
            return Err("Existing provider host cannot establish coordinator ownership; reconcile its old roots before replacement".into());
        }
        if status.native_launch_unknown != 0
            || status.coordinator_unknown != 0
            || status.upgrade_identity_unknown
        {
            return Err("Provider host has unknown launch, coordinator or upgrade identity; preserve and reconcile it before replacement".into());
        }
        let drained = control(&data, "drain").await?;
        if drained.native_launch_unknown != 0
            || drained.coordinator_unknown != 0
            || drained.upgrade_identity_unknown
        {
            return Err(
                "Provider host identity became unknown while draining; replacement was refused"
                    .into(),
            );
        }
        if drained.accepting {
            let mut pending = readiness_at(&data).await?;
            pending["provider_host"] = json!("upgrade_pending");
            pending["upgrade_pending"] = json!(true);
            return Ok(pending);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let status = control(&data, "ping").await?;
            if status.native_launch_unknown != 0
                || status.coordinator_unknown != 0
                || status.upgrade_identity_unknown
            {
                return Err(
                    "Provider host identity became unknown while draining; replacement was refused"
                        .into(),
                );
            }
            if status.active == 0 && status.coordinators == 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(
                    "Provider host is draining active work; run install again after it finishes"
                        .into(),
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    } else if state_path(&data).exists() {
        let state = read_state(&data)?;
        let alive = unsafe { libc::kill(state.pid as libc::pid_t, 0) };
        if alive == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err("Provider host process is alive or uncertain but unavailable; reconcile it before reinstalling".into());
        }
    }
    let directory = PathBuf::from(crate::config_env::home_dir()).join("Library/LaunchAgents");
    std::fs::create_dir_all(&directory)
        .map_err(|_| "Cannot create owner LaunchAgents directory".to_string())?;
    let plist = directory.join(format!("{LABEL}.plist"));
    let home = crate::config_env::home_dir();
    let path = format!("{home}/.local/bin:{home}/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
    let contents = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>{LABEL}</string><key>ProgramArguments</key><array><string>{}</string><string>provider-host</string><string>serve</string><string>--data-dir</string><string>{}</string></array><key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string><key>PATH</key><string>{}</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer><key>ProcessType</key><string>Background</string><key>StandardOutPath</key><string>/dev/null</string><key>StandardErrorPath</key><string>/dev/null</string></dict></plist>\n", xml(&binary.to_string_lossy()), xml(&data.to_string_lossy()), xml(&home), xml(&path));
    let contents = contents.replace(
        "</dict><key>RunAtLoad",
        &format!(
            "<key>LASTDB_APPS_ROOT</key><string>{}</string></dict><key>RunAtLoad",
            xml(&crate::config_env::lastdb_apps_root().to_string_lossy())
        ),
    );
    write_private(&plist, contents.as_bytes())?;
    let domain = format!("gui/{}", unsafe { libc::geteuid() });
    let service = format!("{domain}/{LABEL}");
    launchctl(&["bootout", &service], false).await?;
    launchctl(&["bootstrap", &domain, &plist.to_string_lossy()], true).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(status) = control(&data, "ping").await {
            if status.accepting {
                let state = read_state(&data)?;
                same_binary(&state)?;
                return Ok(
                    json!({"provider_host":"running","pid":state.pid,"active":status.active,"native":true}),
                );
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Provider host LaunchAgent did not become ready".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Called by main BEFORE any LastDB SDK initialization. This path never reads a
/// LastDB socket/capability or GitHub credential and never starts company loops.
pub async fn command(args: &[String]) -> Result<Value, String> {
    if std::env::var_os("LASTCORP_RUN_TOKEN").is_some() {
        return Err("Provider host lifecycle is an owner operation".into());
    }
    let action = args.first().map(String::as_str).unwrap_or("status");
    if !matches!(action, "serve" | "install" | "status") {
        return Err(
            "usage: lastcorp provider-host serve|install|status [--data-dir <app-data>]".into(),
        );
    }
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    match rest {
        [flag, path] if flag == "--data-dir" && !path.trim().is_empty() => {},
        [] if action == "status" => {},
        _ => return Err("usage: provider-host serve|install --data-dir <app-data>; provider-host status [--data-dir <app-data>]".into()),
    }
    if matches!(action, "serve" | "install") {
        owner()?;
    }
    let data = data_dir(args)?;
    match action {
        "serve" => serve(data).await,
        "install" => install(data).await,
        _ => readiness_at(&data).await,
    }
}
