//! Native, owner-installed provider host. It has no LastDB client and accepts
//! only authenticated, same-user requests carrying the scoped runtime bridge.
//! The host's private authentication state is never an input to the provider.
use crate::agent_role::AgentRole;
use crate::provider_outcome;
use crate::router::{CallFailureKind, OperationalFailure, OperationalReply};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::ffi::{c_void, CString};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicI32, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Semaphore};
use uuid::Uuid;

#[path = "native_app_host.rs"]
mod native_app_host;

// JSON escaping can expand the bounded 1.5 MiB prompt by up to six times.
// Keep the encoded transport bound separate from the smaller payload limits.
/// Model calls at the same time: every agent turn (`shifts::MAX_ACTIVE`), one more for the
/// owner, and room for the secretaries' short calls.
const JOBS: usize = crate::shifts::MAX_ACTIVE + 6;

const CONNECTIONS: usize = 2 * JOBS;
const WIRE_LIMIT: usize = 12 * 1024 * 1024;
const LABEL: &str = "com.lastdb.lastcorp.provider-host";
const MAX_COORDINATORS: usize = 256;
/// The kind of a frame that carries one step of a turn that is still running.
const PROGRESS: &str = "progress";
const SIGN_IN: &str = "sign_in";
/// How long the owner has to finish a sign-in in the browser.
const SIGN_IN_PATIENCE: Duration = Duration::from_secs(600);
#[cfg(target_os = "macos")]
const SCREEN_PROTOCOL: u32 = 1;
#[cfg(target_os = "macos")]
const SCREEN_LEASE_MS: u64 = 5_000;
#[cfg(target_os = "macos")]
const SCREEN_WIRE_LIMIT: usize = 4 * 1024;
static PRIVATE_APP_DATA: OnceLock<PathBuf> = OnceLock::new();
static PROCESS_IDENTITY: OnceLock<ProcessIdentity> = OnceLock::new();
static OUTCOME_BARRIER: Mutex<()> = Mutex::new(());

struct ProcessIdentity {
    executable: PathBuf,
    device: u64,
    inode: u64,
}

/// Capture the running image before the registry's mutable bootstrap can move.
/// Main calls this before SDK initialization or any command dispatch.
pub fn initialize_process_identity() -> Result<(), String> {
    let executable = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|_| "Cannot resolve the startup native executable")?;
    let metadata = std::fs::metadata(&executable)
        .map_err(|_| "Cannot identify the startup native executable")?;
    PROCESS_IDENTITY
        .set(ProcessIdentity {
            executable,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
        .map_err(|_| "Native executable identity was already initialized".into())
}

fn process_identity() -> Result<&'static ProcessIdentity, String> {
    PROCESS_IDENTITY
        .get()
        .ok_or_else(|| "Native executable identity was not captured at startup".into())
}

pub fn startup_executable() -> Result<&'static Path, String> {
    Ok(process_identity()?.executable.as_path())
}

/// Resolve the agent's sole MCP adapter to the captured native image,
/// never a model-provided command or the registry's mutable current link.
pub(crate) fn scoped_mcp_executable(
    extra_env: &[(String, String)],
) -> Result<&'static Path, String> {
    let identity = process_identity()?;
    let supplied: Vec<_> = extra_env
        .iter()
        .filter(|(key, _)| key == "LASTCORP_TOOL_BIN")
        .collect();
    if supplied.len() != 1 {
        return Err("The native MCP adapter requires one scoped tool path".into());
    }
    let path = Path::new(&supplied[0].1);
    let canonical = path
        .canonicalize()
        .map_err(|_| "Cannot resolve the native MCP adapter")?;
    let metadata =
        std::fs::metadata(&canonical).map_err(|_| "Cannot identify the native MCP adapter")?;
    if canonical != path
        || canonical != identity.executable
        || metadata.dev() != identity.device
        || metadata.ino() != identity.inode
    {
        return Err("The MCP adapter is not the captured canonical native executable".into());
    }
    Ok(identity.executable.as_path())
}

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
    // Older requests omit this field; the enum default grants no worker exec.
    #[serde(default)]
    execution_role: AgentRole,
    // Older requests omit this field; an empty name is Codex, the first provider.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    provider: String,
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
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ScreenAction {
    MovePointer { x: i32, y: i32 },
    LeftClick { x: i32, y: i32 },
    KeyPress { key_code: u16, modifiers: u8 },
    Scroll { delta_y: i32 },
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreenState {
    protocol: u32,
    pid: u32,
    socket: String,
    auth: String,
}

#[cfg(target_os = "macos")]
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ScreenRequest<'a> {
    Acquire {
        auth: &'a str,
        lease_id: &'a str,
        expires_at_unix_ms: u64,
    },
    Action {
        auth: &'a str,
        lease_id: &'a str,
        receipt: &'a str,
        action: &'a ScreenAction,
    },
    Status {
        auth: &'a str,
        receipt: &'a str,
        action: &'a ScreenAction,
    },
    Release {
        auth: &'a str,
        lease_id: &'a str,
    },
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreenReply {
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    receipt: String,
    #[serde(default)]
    status: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreenOperation {
    receipt: String,
    action: ScreenAction,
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
    unfinished_provider_outcomes: usize,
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
    #[serde(default)]
    unfinished_provider_outcomes: usize,
    #[serde(default)]
    provider_started: Option<bool>,
    #[serde(default)]
    cleanup_confirmed: bool,
    #[serde(default)]
    outcome_run_id: Option<String>,
    #[serde(default)]
    outcome_recorded: bool,
    #[serde(default)]
    retryable_no_start: bool,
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
        unfinished_provider_outcomes: 0,
        provider_started: None,
        cleanup_confirmed: false,
        outcome_run_id: None,
        outcome_recorded: false,
        retryable_no_start: false,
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

pub(crate) fn data_dir(args: &[String]) -> Result<PathBuf, String> {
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
    if matches!(
        args.first().map(String::as_str),
        Some("serve" | "install" | "launch")
    ) {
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
    let own = process_identity()?;
    let host = std::fs::metadata(&state.executable)
        .map_err(|_| "Cannot identify provider host binary".to_string())?;
    if own.device != host.dev() || own.inode != host.ino() {
        return Err(
            "Provider host uses another app version; drain and reinstall the native helper".into(),
        );
    }
    Ok(())
}

/// Raise this when `launch` itself changes. `install` then replaces the launcher copy.
const LAUNCHER_REVISION: &str = "1";
static LAUNCHED: AtomicI32 = AtomicI32::new(0);

/// The launcher is a copy of this program at a path that no app version changes. macOS
/// remembers the owner's answer to a privacy question (Photos, iCloud Drive, the media
/// library) by the path of the program that launchd started, and every process below it
/// counts as that program. A registry install has a new path for each version, so a host
/// started from there made macOS ask again after every update.
fn launcher_path(data: &Path) -> PathBuf {
    data.join("provider-host/launcher/lastcorp")
}

/// Put the launcher in place. An existing copy of this revision stays untouched, so the
/// program macOS knows keeps its path and its code.
fn place_launcher(data: &Path, binary: &Path) -> Result<PathBuf, String> {
    private_dir(&data.join("provider-host"))?;
    let folder = data.join("provider-host/launcher");
    private_dir(&folder)?;
    let launcher = launcher_path(data);
    let mark = folder.join("revision");
    let current = std::fs::read_to_string(&mark).is_ok_and(|text| text.trim() == LAUNCHER_REVISION);
    if current && launcher.is_file() {
        return Ok(launcher);
    }
    let fresh = folder.join(format!("lastcorp.{}.tmp", Uuid::new_v4().simple()));
    let placed = std::fs::copy(binary, &fresh)
        .and_then(|_| std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o700)))
        .and_then(|_| std::fs::rename(&fresh, &launcher));
    if placed.is_err() {
        let _ = std::fs::remove_file(&fresh);
        return Err("Cannot place the provider host launcher".into());
    }
    write_private(&mark, format!("{LAUNCHER_REVISION}\n").as_bytes())?;
    Ok(launcher)
}

/// As a `Background` job the host gets almost no processor time on a busy Mac, and nothing it
/// starts can rise above that: sign-in checks that take a second did not end in ten. The turns
/// put themselves in the background (`invoke_tracked_operational`).
const PROCESS_TYPE: &str = "<key>ProcessType</key><string>Standard</string>";

/// True when the LaunchAgent starts the host through the launcher of this revision, at the
/// priority of this version.
fn launcher_installed(data: &Path) -> bool {
    let launcher = xml(&launcher_path(data).to_string_lossy());
    let revision = data.join("provider-host/launcher/revision");
    launcher_path(data).is_file()
        && std::fs::read_to_string(revision).is_ok_and(|text| text.trim() == LAUNCHER_REVISION)
        && std::fs::read_to_string(plist_path()).is_ok_and(|plist| {
            plist.contains(&format!("<string>{launcher}</string>")) && plist.contains(PROCESS_TYPE)
        })
}

/// A host whose LaunchAgent is out of date cannot be moved by `install` while a company is
/// registered with it, and a company is registered for as long as it runs. So such a host
/// moves itself when it starts, before any company can register: it starts `install` in a
/// session of its own and waits. `install` then finds no host, writes the new LaunchAgent and
/// loads it, which ends this process. One try for each installed binary: if the move fails,
/// this host serves as before.
fn renew_launch_agent(data: &Path) {
    use std::os::unix::process::CommandExt;
    // The launcher stands between launchd and the host, which inherits the name of the job.
    let from_launchd = unsafe { libc::getppid() } == 1
        || std::env::var("XPC_SERVICE_NAME").is_ok_and(|name| name == LABEL);
    if !from_launchd || !plist_path().is_file() || launcher_installed(data) {
        return;
    }
    let Ok(own) = process_identity() else {
        return;
    };
    if private_dir(&data.join("provider-host")).is_err() {
        return;
    }
    let mark = data.join("provider-host/launcher-move");
    let tried = format!("{}:{}", own.device, own.inode);
    if std::fs::read_to_string(&mark).is_ok_and(|text| text.trim() == tried) {
        return;
    }
    if write_private(&mark, format!("{tried}\n").as_bytes()).is_err() {
        return;
    }
    let mut install = std::process::Command::new(&own.executable);
    install
        .args(["provider-host", "install", "--data-dir"])
        .arg(data)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // A session of its own: launchd ends what is left of this job when the host leaves.
    unsafe {
        install.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let Ok(mut install) = install.spawn() else {
        return;
    };
    // Leaving now would let launchd start this host again before `install` has replaced the job.
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    while std::time::Instant::now() < deadline {
        if !matches!(install.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

extern "C" fn forward_signal(signal: libc::c_int) {
    let pid = LAUNCHED.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe { libc::kill(pid, signal) };
    }
}

/// `provider-host launch`: start the installed host as a child, pass on the signals launchd
/// sends, and leave with the host's exit code. It does nothing else, so an old copy keeps
/// working with every later app version.
fn launch(data: &Path) -> Result<Value, String> {
    let mut host = std::process::Command::new(installed_binary())
        .args(["provider-host", "serve", "--data-dir"])
        .arg(data)
        .spawn()
        .map_err(|_| "Cannot start the installed provider host".to_string())?;
    LAUNCHED.store(host.id() as i32, Ordering::SeqCst);
    let forward = forward_signal as extern "C" fn(libc::c_int);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::signal(signal, forward as libc::sighandler_t) };
    }
    let status = host
        .wait()
        .map_err(|_| "Cannot wait for the provider host".to_string())?;
    std::process::exit(status.code().unwrap_or(1));
}

fn installed_binary() -> PathBuf {
    crate::config_env::lastdb_apps_root()
        .join(crate::registry_catalog::self_app_id())
        .join("current/source/dist/lastcorp")
}

impl Lifecycle {
    fn observe_registry_current(&mut self) {
        if let Some(path) = &self.watched_binary {
            match std::fs::metadata(path) {
                Ok(installed) => {
                    self.upgrade_pending =
                        installed.dev() != self.own_device || installed.ino() != self.own_inode;
                    self.upgrade_identity_unknown = false;
                }
                Err(_) => self.upgrade_identity_unknown = true,
            }
        }
    }

    fn load(directory: &Path) -> Result<Self, String> {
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
        let own = process_identity()?;
        // A manual, unregistered candidate can still be qualified. It must not
        // retire itself in response to an unrelated installed app's version.
        let watched_binary = std::fs::metadata(&stable)
            .ok()
            .filter(|file| file.dev() == own.device && file.ino() == own.inode)
            .map(|_| stable);
        Ok(Self {
            coordinators,
            native_launch_unknown,
            unfinished_provider_outcomes: provider_outcome::unfinished(
                private_app_data().ok_or("Native host has no app state binding")?,
            )?,
            upgrade_pending: false,
            upgrade_identity_unknown: false,
            watched_binary,
            own_device: own.device,
            own_inode: own.inode,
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
        response.unfinished_provider_outcomes = self.unfinished_provider_outcomes;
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
        let observed = crate::process_identity::process_marker(record.pid).await;
        observations.push((record, observed));
    }
    let installed = stable.map(std::fs::metadata);
    let mut value = lifecycle
        .lock()
        .map_err(|_| "Provider lifecycle lock failed".to_string())?;
    let mut changed = false;
    for (record, observed) in observations {
        if value
            .coordinators
            .get(&record.pid)
            .is_none_or(|current| current.start_marker != record.start_marker)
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

fn refresh_provider_outcomes(
    lifecycle: &Mutex<Lifecycle>,
    owned_receipts: &AtomicUsize,
) -> Result<(), String> {
    let _barrier = OUTCOME_BARRIER
        .lock()
        .map_err(|_| "Provider outcome barrier failed")?;
    refresh_provider_outcomes_locked(lifecycle, owned_receipts)
}

fn refresh_provider_outcomes_locked(
    lifecycle: &Mutex<Lifecycle>,
    owned_receipts: &AtomicUsize,
) -> Result<(), String> {
    let data = private_app_data().ok_or("Native host has no app state binding")?;
    let unfinished = provider_outcome::unfinished(data)?;
    // Current cleanup futures own their unfinished receipts. Separate active
    // and connection guards remain held through reply flush. Everything not
    // owned here is uncertain and cannot be treated as healthy admission.
    let owned = owned_receipts.load(Ordering::SeqCst);
    lifecycle
        .lock()
        .map_err(|_| "Provider lifecycle lock failed")?
        .unfinished_provider_outcomes = unfinished.saturating_sub(owned);
    Ok(())
}

/// A turn that could not confirm its provider's stop leaves an unfinished receipt and never
/// returns to it, and one such receipt closes admission for every agent. Each readiness check
/// that still counts one looks again, and finishes those whose provider is provably gone.
async fn reconcile_abandoned_outcomes(
    lifecycle: &Mutex<Lifecycle>,
    owned_receipts: &AtomicUsize,
) -> Result<(), String> {
    let waiting = lifecycle
        .lock()
        .map_err(|_| "Provider lifecycle lock failed")?
        .unfinished_provider_outcomes;
    if waiting == 0 {
        return Ok(());
    }
    let data = private_app_data().ok_or("Native host has no app state binding")?;
    match provider_outcome::reconcile(data).await {
        Ok(0) | Err(_) => Ok(()),
        Ok(finished) => {
            eprintln!(
                "lastcorp: provider host: finished {finished} abandoned provider outcome(s); their providers are gone"
            );
            refresh_provider_outcomes(lifecycle, owned_receipts)
        }
    }
}

async fn write_frame<T: Serialize>(
    stream: &mut (impl AsyncWriteExt + Unpin),
    value: &T,
) -> Result<(), String> {
    let bytes = frame_bytes(value)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(&bytes).await
    })
    .await
    .map_err(|_| "Provider host write timed out".to_string())?
    .map_err(|_| "Provider host connection failed".into())
}

fn frame_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "Cannot encode provider host message")?;
    if bytes.is_empty() || bytes.len() > WIRE_LIMIT {
        return Err("Encoded provider host message exceeds 12 MiB".into());
    }
    Ok(bytes)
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

#[cfg(target_os = "macos")]
fn peer_pid(stream: &UnixStream) -> Result<libc::pid_t, String> {
    let mut pid = 0 as libc::pid_t;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut length,
        )
    };
    if result != 0 || length as usize != std::mem::size_of::<libc::pid_t>() || pid <= 0 {
        return Err("Cannot identify screen-control peer process".into());
    }
    Ok(pid)
}

#[cfg(target_os = "macos")]
fn signed_process(pid: libc::pid_t, identifier: &str) -> Result<(), String> {
    type Cf = *const c_void;
    type MutableCf = *mut c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: Cf, text: *const libc::c_char, encoding: u32)
            -> Cf;
        fn CFNumberCreate(allocator: Cf, number_type: i32, value: *const c_void) -> Cf;
        fn CFDictionaryCreate(
            allocator: Cf,
            keys: *const Cf,
            values: *const Cf,
            count: libc::c_long,
            key_callbacks: Cf,
            value_callbacks: Cf,
        ) -> Cf;
        fn CFRelease(value: Cf);
    }
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecGuestAttributePid: Cf;
        fn SecCodeCopyGuestWithAttributes(
            host: Cf,
            attributes: Cf,
            flags: u32,
            guest: *mut MutableCf,
        ) -> i32;
        fn SecRequirementCreateWithString(text: Cf, flags: u32, requirement: *mut MutableCf)
            -> i32;
        fn SecCodeCheckValidity(code: Cf, flags: u32, requirement: Cf) -> i32;
    }

    let requirement = format!(
        "identifier \"{identifier}\" and anchor apple generic and certificate leaf[subject.OU] = \"AMF33YZX7Z\""
    );
    let requirement = CString::new(requirement).map_err(|_| "Invalid code requirement")?;
    const UTF8: u32 = 0x0800_0100;
    const SINT32: i32 = 3;
    unsafe {
        let number = CFNumberCreate(
            std::ptr::null(),
            SINT32,
            (&pid as *const libc::pid_t).cast(),
        );
        let text = CFStringCreateWithCString(std::ptr::null(), requirement.as_ptr(), UTF8);
        if number.is_null() || text.is_null() {
            if !number.is_null() {
                CFRelease(number);
            }
            if !text.is_null() {
                CFRelease(text);
            }
            return Err("Cannot construct screen-control identity requirement".into());
        }
        let key = kSecGuestAttributePid;
        let attributes = CFDictionaryCreate(
            std::ptr::null(),
            &key,
            &number,
            1,
            std::ptr::null(),
            std::ptr::null(),
        );
        let mut code: MutableCf = std::ptr::null_mut();
        let mut rule: MutableCf = std::ptr::null_mut();
        let copied = !attributes.is_null()
            && SecCodeCopyGuestWithAttributes(std::ptr::null(), attributes, 0, &mut code) == 0;
        let parsed = SecRequirementCreateWithString(text, 0, &mut rule) == 0;
        let valid =
            copied && parsed && SecCodeCheckValidity(code.cast_const(), 0, rule.cast_const()) == 0;
        if !attributes.is_null() {
            CFRelease(attributes);
        }
        if !code.is_null() {
            CFRelease(code.cast_const());
        }
        if !rule.is_null() {
            CFRelease(rule.cast_const());
        }
        CFRelease(number);
        CFRelease(text);
        if valid {
            Ok(())
        } else {
            Err("Screen control refused an unsigned or unexpected peer identity".into())
        }
    }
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
        home.join(".gemini"),
        home.join(".antigravity"),
        home.join(".grok"),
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

fn validate(request: &Request, own_device: u64, own_inode: u64) -> Result<(), String> {
    if !request.provider.is_empty() && !crate::agent_cli::runs_turns(&request.provider) {
        return Err("Provider request names a program that cannot run an acting turn".into());
    }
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
    if canonical_cwd != cwd || forbidden_directory(&canonical_cwd) {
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
    let tool =
        std::fs::metadata(&tool.1).map_err(|_| "Cannot identify provider tool".to_string())?;
    if own_device != tool.dev() || own_inode != tool.ino() {
        return Err("Provider bridge tool is not this installed native binary".into());
    }
    scoped_mcp_executable(&request.extra_env)?;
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
    run_id(request)?;
    Ok(())
}

fn run_id(request: &Request) -> Result<&str, String> {
    let values: Vec<_> = request
        .extra_env
        .iter()
        .filter(|(key, _)| key == "LASTCORP_RUN_ID")
        .collect();
    if values.len() != 1 || Uuid::parse_str(&values[0].1).is_err() {
        return Err("Provider request lacks one native run UUID".into());
    }
    Ok(&values[0].1)
}

fn scope_digest(request: &Request, device: u64, inode: u64) -> Result<String, String> {
    let git_dirs = request
        .extra_env
        .iter()
        .find(|(key, _)| key == "LASTCORP_GIT_DIRS_JSON")
        .map(|(_, value)| serde_json::from_str::<Value>(value))
        .transpose()
        .map_err(|_| "Invalid native Git scope")?
        .unwrap_or_else(|| json!([]));
    // Only immutable native scope enters this digest. No prompt, auth value,
    // environment dump, run token, stdout or final reply is retained.
    let mut scope = json!({"run_id":run_id(request)?,"coordinator":request.coordinator,
        "execution_role":request.execution_role,"model":request.model,"workspace":request.cwd,
        "tool_device":device,"tool_inode":inode,"git_dirs":git_dirs});
    // A Codex run keeps the digest that earlier versions wrote for it.
    if !matches!(request.provider.as_str(), "" | "codex") {
        scope["provider"] = json!(request.provider);
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&scope).map_err(|_| "Cannot encode native provider scope")?
        )
    ))
}

fn confirmed_refusal(message: &str) -> Reply {
    let mut value = reply(
        "runtime",
        "operational_provider_not_started",
        message.into(),
    );
    value.provider_started = Some(false);
    value.cleanup_confirmed = true;
    value
}

async fn reject_provider(
    stream: &mut UnixStream,
    request: Option<&Request>,
    reason: &str,
    message: &str,
) -> Result<(), String> {
    let response = refused_provider_metadata(request, reason, message).unwrap_or_else(|_| {
        reply(
            "runtime",
            "operational_stop_unconfirmed",
            "Native provider outcome membership is uncertain; preserve this run".into(),
        )
    });
    write_frame(stream, &response).await
}

fn refused_provider_metadata(
    request: Option<&Request>,
    reason: &str,
    message: &str,
) -> Result<Reply, String> {
    let _barrier = OUTCOME_BARRIER
        .lock()
        .map_err(|_| "Provider outcome barrier failed")?;
    let mut response = confirmed_refusal(message);
    response.retryable_no_start = matches!(reason, "provider_busy" | "provider_admission_paused");
    if let Some(request) = request {
        if let (Ok(run), Some(coordinator), Ok(identity)) = (
            run_id(request),
            request.coordinator.as_ref(),
            process_identity(),
        ) {
            if valid_coordinator(coordinator) {
                if let Ok(scope) = scope_digest(request, identity.device, identity.inode) {
                    match provider_outcome::ProviderOutcome::prepare(
                        private_app_data().ok_or("Native host has no app state binding")?,
                        run,
                        coordinator.pid,
                        &coordinator.start_marker,
                        &scope,
                    ) {
                        Ok(mut outcome) => {
                            if let Ok(metadata) = outcome
                                .no_spawn()
                                .and_then(|()| outcome.finish("runtime", reason))
                            {
                                response.outcome_run_id = Some(run.into());
                                response.outcome_recorded = metadata["finished"] == true;
                            }
                        }
                        Err(_) => {
                            // A previous request with this run may already have
                            // started. Never overwrite it with a no-start claim.
                            response = match provider_outcome::inspect(private_app_data().ok_or("Native host has no app state binding")?, run) {
                                Ok(metadata) => recovered_outcome(&metadata, run, &scope, coordinator),
                                Err(_) => reply("runtime", "operational_stop_unconfirmed", "Existing provider outcome cannot be established; preserve this run".into()),
                            };
                        }
                    }
                }
            }
        }
    }
    Ok(response)
}

fn recovered_outcome(value: &Value, run: &str, scope: &str, coordinator: &Coordinator) -> Reply {
    if value["run_id"] != run
        || value["scope_digest"] != scope
        || value["coordinator"]["pid"] != coordinator.pid
        || value["coordinator"]["start_marker"] != coordinator.start_marker
        || value["finished"] != true
        || value["cleanup_confirmed"] != true
    {
        return reply(
            "runtime",
            "operational_stop_unconfirmed",
            "Provider outcome remains uncertain; preserve and reconcile the recorded run".into(),
        );
    }
    let mut response = if value["provider_started"] == false {
        let mut response =
            confirmed_refusal("Native outcome confirms this provider was not started");
        response.retryable_no_start = matches!(
            value["outcome_code"].as_str(),
            Some("provider_busy" | "provider_admission_paused")
        );
        response
    } else if value["provider_started"] == true {
        let mut response = reply("runtime", "operational_reply_lost", "Native outcome confirms provider cleanup; its reply was not delivered. Continue from durable work and context without replaying effects".into());
        response.provider_started = Some(true);
        response.cleanup_confirmed = true;
        response
    } else {
        return reply(
            "runtime",
            "operational_stop_unconfirmed",
            "Provider start identity remains unknown; preserve this run".into(),
        );
    };
    response.outcome_run_id = Some(run.into());
    response.outcome_recorded = true;
    response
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
    if !reply.cleanup_confirmed {
        return Err(failed(
            "operational_stop_unconfirmed",
            "Native provider cleanup is not confirmed; inspect its durable outcome",
        ));
    }
    if reply.kind == "runtime"
        && reply.code == "operational_provider_not_started"
        && reply.retryable_no_start
    {
        return Err(OperationalFailure::runtime(
            "operational_provider_deferred",
            reply.text,
        ));
    }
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
                "operational_provider_not_started" => "operational_provider_not_started",
                "operational_reply_lost" => "operational_reply_lost",
                "operational_stop_unconfirmed" => "operational_stop_unconfirmed",
                _ => "operational_turn_failed",
            };
            Err(OperationalFailure::runtime(code, reply.text))
        }
        _ => Err(failed(
            "operational_stop_unconfirmed",
            "Provider host returned an unknown outcome; reconcile before resuming",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn invoke(
    provider: &str,
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    mut cancel: watch::Receiver<bool>,
    timeout_ms: u64,
    report: Option<crate::live::Report>,
) -> Result<OperationalReply, OperationalFailure> {
    if *cancel.borrow() {
        return Ok(OperationalReply::Cancelled);
    }
    let data = data_dir(&[]).map_err(|message| {
        OperationalFailure::runtime("operational_provider_not_started", message)
    })?;
    let identity = process_identity().map_err(|message| {
        OperationalFailure::runtime("operational_provider_not_started", message)
    })?;
    let state = read_state(&data)
        .and_then(|state| {
            same_binary(&state)?;
            Ok(state)
        })
        .map_err(|message| {
            OperationalFailure::runtime("operational_provider_not_started", message)
        })?;
    let mut stream =
        tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&state.socket))
            .await
            .map_err(|_| {
                failed(
                    "operational_provider_not_started",
                    "Provider host is unavailable",
                )
            })?
            .map_err(|_| {
                failed(
            "operational_provider_not_started",
            "Provider host is unavailable; install the native helper outside the app sandbox",
        )
            })?;
    peer(&stream).map_err(|_| {
        failed(
            "operational_provider_not_started",
            "Provider host identity was refused",
        )
    })?;
    let request = Request {
        auth: state.auth,
        operation: "invoke".into(),
        execution_role,
        provider: if provider == "codex" {
            String::new()
        } else {
            provider.into()
        },
        model: model.into(),
        prompt: prompt.into(),
        cwd: cwd.into(),
        extra_env: extra_env.to_vec(),
        timeout_ms,
        coordinator: Some(Coordinator {
            pid: std::process::id(),
            start_marker: crate::process_identity::process_marker(std::process::id())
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
    validate(&request, identity.device, identity.inode).map_err(|message| {
        OperationalFailure::runtime("operational_provider_not_started", message)
    })?;
    frame_bytes(&request).map_err(|_| {
        failed(
            "operational_provider_not_started",
            "Encoded provider request exceeds its wire bound; no provider was started",
        )
    })?;
    let run = run_id(&request)
        .map_err(|message| {
            OperationalFailure::runtime("operational_provider_not_started", message)
        })?
        .to_string();
    let scope = scope_digest(&request, identity.device, identity.inode).map_err(|message| {
        OperationalFailure::runtime("operational_provider_not_started", message)
    })?;
    let coordinator = request.coordinator.clone().unwrap();
    if write_frame(&mut stream, &request).await.is_err() {
        return recover_reply_loss(&run, &scope, &coordinator).await;
    }
    let (mut input, mut output) = stream.into_split();
    // Steps of the running turn come first, each in its own frame; the last frame is the reply.
    let receive = async {
        loop {
            let frame = read_frame::<Reply>(&mut input).await?;
            if frame.kind != PROGRESS {
                return Ok::<Reply, String>(frame);
            }
            if let (Some(report), Ok(step)) = (&report, serde_json::from_str(&frame.text)) {
                report(step);
            }
        }
    };
    tokio::pin!(receive);
    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms.saturating_add(15_000)));
    tokio::pin!(deadline);
    let mut cancellation_sent = false;
    loop {
        tokio::select! {
            response = &mut receive => return match response {
                Ok(response) => decode(response),
                Err(_) => recover_reply_loss(&run, &scope, &coordinator).await,
            },
            _ = cancel.changed(), if !cancellation_sent => {
                if *cancel.borrow() || cancel.has_changed().is_err() {
                    cancellation_sent = true;
                    if output.write_all(b"C").await.is_err() {
                        return recover_reply_loss(&run, &scope, &coordinator).await;
                    }
                }
            },
            _ = &mut deadline => {
                let _ = output.write_all(b"C").await;
                return recover_reply_loss(&run, &scope, &coordinator).await;
            },
        }
    }
}

async fn recover_reply_loss(
    run: &str,
    scope: &str,
    coordinator: &Coordinator,
) -> Result<OperationalReply, OperationalFailure> {
    match outcome(run).await {
        Ok(value) => decode(recovered_outcome(&value, run, scope, coordinator)),
        Err(_) => Err(failed(
            "operational_stop_unconfirmed",
            "Provider reply and durable outcome are unavailable; preserve this run without replay",
        )),
    }
}

struct Active(Arc<AtomicUsize>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(target_os = "macos")]
fn screen_state_path(data: &Path) -> PathBuf {
    data.join("screen-control.json")
}

#[cfg(target_os = "macos")]
fn read_screen_state(data: &Path) -> Result<ScreenState, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(screen_state_path(data))
        .map_err(|_| "LastCorp screen control is unavailable")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Cannot inspect LastCorp screen-control state")?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() == 0
        || metadata.len() > SCREEN_WIRE_LIMIT as u64
    {
        return Err("LastCorp screen-control state is not private".into());
    }
    let mut bytes = Vec::new();
    file.take(SCREEN_WIRE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read LastCorp screen-control state")?;
    let state: ScreenState =
        serde_json::from_slice(&bytes).map_err(|_| "LastCorp screen-control state is invalid")?;
    if state.protocol != SCREEN_PROTOCOL
        || state.pid == 0
        || state.pid > i32::MAX as u32
        || state.auth.len() != 64
        || !state.auth.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !Path::new(&state.socket).is_absolute()
    {
        return Err("LastCorp screen-control state is incompatible".into());
    }
    Ok(state)
}

#[cfg(target_os = "macos")]
async fn write_screen_frame<T: Serialize>(
    stream: &mut UnixStream,
    value: &T,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "Cannot encode screen-control request")?;
    if bytes.is_empty() || bytes.len() > SCREEN_WIRE_LIMIT {
        return Err("Screen-control request exceeds its bound".into());
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(&bytes).await
    })
    .await
    .map_err(|_| "LastCorp screen control did not accept its request")?
    .map_err(|_| "LastCorp screen-control connection ended".into())
}

#[cfg(target_os = "macos")]
async fn read_screen_frame(stream: &mut UnixStream) -> Result<ScreenReply, String> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let length = stream
            .read_u32()
            .await
            .map_err(|_| "LastCorp screen-control connection ended")? as usize;
        if length == 0 || length > SCREEN_WIRE_LIMIT {
            return Err("LastCorp screen-control reply exceeds its bound".into());
        }
        let mut bytes = vec![0; length];
        stream
            .read_exact(&mut bytes)
            .await
            .map_err(|_| "LastCorp screen-control connection ended")?;
        serde_json::from_slice(&bytes)
            .map_err(|_| "LastCorp screen-control reply is invalid".into())
    })
    .await
    .map_err(|_| "LastCorp screen control did not answer")?
}

#[cfg(target_os = "macos")]
fn screen_reply(reply: &ScreenReply, stage: &str) -> Result<(), String> {
    if reply.ok {
        Ok(())
    } else if reply.error.is_empty() {
        Err(format!("LastCorp screen control refused {stage}"))
    } else {
        Err(reply.error.clone())
    }
}

#[cfg(target_os = "macos")]
fn screen_action_reply(reply: &ScreenReply, receipt: &str) -> Result<Option<String>, String> {
    if let Err(reason) = screen_reply(reply, "the bounded action") {
        return Ok(Some(reason));
    }
    if reply.receipt != receipt || reply.status != "completed" {
        return Err("LastCorp screen control returned an invalid action receipt".into());
    }
    Ok(None)
}

#[cfg(target_os = "macos")]
fn validate_screen_action(action: &ScreenAction) -> Result<(), String> {
    let coordinate = |value: i32| (-32_768..=32_768).contains(&value);
    match action {
        ScreenAction::MovePointer { x, y } | ScreenAction::LeftClick { x, y }
            if coordinate(*x) && coordinate(*y) =>
        {
            Ok(())
        }
        ScreenAction::KeyPress {
            key_code,
            modifiers,
        } if *key_code <= 127 && *modifiers & !0x0f == 0 => Ok(()),
        ScreenAction::Scroll { delta_y } if (1..=10).contains(&delta_y.abs()) => Ok(()),
        _ => Err("Screen-control action is outside its fixed bounds".into()),
    }
}

#[cfg(target_os = "macos")]
async fn open_screen(state: &ScreenState) -> Result<UnixStream, String> {
    let stream = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(&state.socket))
        .await
        .map_err(|_| "LastCorp screen control is unavailable")?
        .map_err(|_| "LastCorp screen control is unavailable")?;
    peer(&stream)?;
    let pid = peer_pid(&stream)?;
    if pid as u32 != state.pid {
        return Err("LastCorp screen-control process identity changed".into());
    }
    signed_process(pid, "com.edgevector.lastcorp.desktop")?;
    Ok(stream)
}

#[cfg(target_os = "macos")]
fn screen_outcome(receipt: &str, outcome: &str, cleanup: &str) -> Value {
    json!({
        "screen_control": outcome,
        "receipt": receipt,
        "retry": "forbidden",
        "cleanup": cleanup,
    })
}

#[cfg(target_os = "macos")]
fn screen_refusal(receipt: &str, stage: &str, reason: String) -> Value {
    json!({
        "screen_control": "not_completed",
        "receipt": receipt,
        "retry": "forbidden",
        "cleanup": "uncertain",
        "stage": stage,
        "reason": reason,
    })
}

#[cfg(target_os = "macos")]
async fn screen_status(
    state: &ScreenState,
    receipt: &str,
    action: &ScreenAction,
) -> Result<bool, String> {
    let mut stream = open_screen(state).await?;
    write_screen_frame(
        &mut stream,
        &ScreenRequest::Status {
            auth: &state.auth,
            receipt,
            action,
        },
    )
    .await?;
    let reply = read_screen_frame(&mut stream).await?;
    if reply.receipt != receipt {
        return Err("LastCorp screen control returned the wrong action receipt".into());
    }
    let status = reply.status.clone();
    screen_reply(&reply, "the action receipt")?;
    match status.as_str() {
        "completed" => Ok(true),
        "absent" => Ok(false),
        _ => Err("LastCorp screen control returned an invalid receipt status".into()),
    }
}

#[cfg(target_os = "macos")]
async fn relay_screen_action(operation: &ScreenOperation) -> Result<Value, String> {
    validate_screen_action(&operation.action)?;
    if Uuid::parse_str(&operation.receipt).is_err() {
        return Err("Screen-control action receipt is invalid".into());
    }
    let data = private_app_data().ok_or("Native host has no app state binding")?;
    let state = read_screen_state(data)?;
    let mut stream = open_screen(&state).await?;

    let lease_id = Uuid::new_v4().to_string();
    let expires_at_unix_ms: u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Cannot establish screen-control lease time")?
        .as_millis()
        .try_into()
        .map_err(|_| "Cannot establish screen-control lease time")?;
    let expires_at_unix_ms = expires_at_unix_ms + SCREEN_LEASE_MS;
    write_screen_frame(
        &mut stream,
        &ScreenRequest::Acquire {
            auth: &state.auth,
            lease_id: &lease_id,
            expires_at_unix_ms,
        },
    )
    .await?;
    let lease_reply = read_screen_frame(&mut stream).await?;
    if let Err(reason) = screen_reply(&lease_reply, "the visible lease") {
        return Ok(screen_refusal(&operation.receipt, "visible_lease", reason));
    }
    write_screen_frame(
        &mut stream,
        &ScreenRequest::Action {
            auth: &state.auth,
            lease_id: &lease_id,
            receipt: &operation.receipt,
            action: &operation.action,
        },
    )
    .await?;
    let action_reply = match read_screen_frame(&mut stream).await {
        Ok(reply) => reply,
        Err(_) => {
            drop(stream);
            return match screen_status(&state, &operation.receipt, &operation.action).await {
                Ok(true) => Ok(screen_outcome(&operation.receipt, "completed", "uncertain")),
                _ => Ok(screen_outcome(
                    &operation.receipt,
                    "unknown_no_retry",
                    "uncertain",
                )),
            };
        }
    };
    if let Some(reason) = screen_action_reply(&action_reply, &operation.receipt)? {
        return Ok(screen_refusal(&operation.receipt, "action", reason));
    }
    let release = match write_screen_frame(
        &mut stream,
        &ScreenRequest::Release {
            auth: &state.auth,
            lease_id: &lease_id,
        },
    )
    .await
    {
        Ok(()) => read_screen_frame(&mut stream)
            .await
            .and_then(|reply| screen_reply(&reply, "lease release")),
        Err(error) => Err(error),
    };
    Ok(screen_outcome(
        &operation.receipt,
        "completed",
        if release.is_ok() {
            "released"
        } else {
            "uncertain"
        },
    ))
}

#[cfg(not(target_os = "macos"))]
async fn relay_screen_action(_operation: &ScreenOperation) -> Result<Value, String> {
    Err("Screen control is available only in signed LastCorp for macOS".into())
}

#[cfg(not(target_os = "macos"))]
pub async fn screen_control(_payload: Value) -> Result<Value, String> {
    Err("Screen control is available only in signed LastCorp for macOS".into())
}

#[cfg(target_os = "macos")]
pub async fn screen_control(payload: Value) -> Result<Value, String> {
    let action: ScreenAction =
        serde_json::from_value(payload).map_err(|_| "Screen-control action is invalid")?;
    validate_screen_action(&action)?;
    let operation = ScreenOperation {
        receipt: Uuid::new_v4().to_string(),
        action,
    };
    let result = native_call(
        "screen_control",
        serde_json::to_value(&operation).map_err(|_| "Cannot encode screen-control action")?,
    )
    .await;
    match result {
        Ok(outcome) => Ok(outcome),
        Err(_) => Ok(screen_outcome(
            &operation.receipt,
            "unknown_no_retry",
            "uncertain",
        )),
    }
}

async fn native_call(operation: &str, payload: Value) -> Result<Value, String> {
    let data = data_dir(&[])?;
    let state = read_state(&data)?;
    if operation != "provider_outcome" {
        same_binary(&state)?;
    }
    let mut stream =
        tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&state.socket))
            .await
            .map_err(|_| "Native host is unavailable")?
            .map_err(|_| "Native host is unavailable")?;
    peer(&stream)?;
    let pid = std::process::id();
    let marker = crate::process_identity::process_marker(pid)
        .await
        .map_err(|_| "Native client identity is unknown")?
        .ok_or("Native client exited")?;
    let request = Request {
        auth: state.auth,
        operation: operation.into(),
        execution_role: AgentRole::Orchestrator,
        provider: String::new(),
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
    let response: Reply = tokio::time::timeout(
        Duration::from_secs(match operation {
            "provider_outcome" => 5,
            // The sign-in and then the quota, eight seconds each.
            SIGN_IN => 20,
            _ => 1800,
        }),
        read_frame(&mut stream),
    )
    .await
    .map_err(|_| "Native effect outcome is unknown; observe its durable receipt")??;
    match response.kind.as_str() {
        "native_result" => serde_json::from_str(&response.text)
            .map_err(|_| "Native effect receipt is invalid".into()),
        "native_error" => Err(response.text),
        _ => Err("Native effect outcome is unknown; observe its durable receipt".into()),
    }
}

/// Ask the host about the owner's sign-in to one provider (`check`), or start it (`start`).
pub async fn sign_in(action: &str, provider: &str) -> Result<Value, String> {
    native_call(SIGN_IN, json!({"action": action, "provider": provider})).await
}

/// The maker's own sign-in command. It opens the maker's page in the browser, waits on this
/// computer for the browser's answer, and ends by itself.
fn sign_in_command(provider: &str) -> Option<&'static [&'static str]> {
    match provider {
        "codex" | "agy" | "grok" => Some(&["login"]),
        "claude" => Some(&["auth", "login"]),
        _ => None,
    }
}

/// How the last sign-in of each provider goes. The host owns the command, so it outlives the
/// page and every agent's turn, and a second request joins the one that is open.
#[derive(Clone)]
enum SignInRun {
    Open,
    Ended(String),
}
static SIGN_INS: Mutex<BTreeMap<String, SignInRun>> = Mutex::new(BTreeMap::new());

fn sign_in_run(provider: &str) -> Option<SignInRun> {
    SIGN_INS.lock().ok()?.get(provider).cloned()
}

async fn owner_sign_in(
    payload: &Value,
    accepting: &Mutex<bool>,
    active: &Arc<AtomicUsize>,
) -> Result<Value, String> {
    let provider = payload["provider"].as_str().unwrap_or("");
    let command = sign_in_command(provider).ok_or("LastCorp does not know this AI provider")?;
    // Read before the check: a sign-in that ends during it is then still reported as open, and
    // the next request gets the answer after it.
    let was_open = matches!(sign_in_run(provider), Some(SignInRun::Open));
    let (binary, answer, note) = crate::router::check_sign_in_here(provider).await;
    let signed_in = answer == crate::router::SignIn::Yes;
    let quota = if signed_in {
        crate::router::quota_here(provider).await
    } else {
        None
    };
    match payload["action"].as_str() {
        Some("check") => {}
        // With a sign-in there is nothing to open.
        Some("start") if signed_in => {}
        Some("start") if binary.is_empty() => {
            return Err("This program is not installed on this Mac".into())
        }
        Some("start") => start_sign_in(provider, &binary, command, accepting, active)?,
        _ => return Err("Unknown sign-in action".into()),
    }
    let run = sign_in_run(provider);
    Ok(json!({
        "sign_in": answer.word(),
        "note": note,
        "quota": quota,
        "open": !signed_in && (was_open || matches!(run, Some(SignInRun::Open))),
        "problem": match run {
            Some(SignInRun::Ended(why)) if !signed_in => why,
            _ => String::new(),
        },
    }))
}

fn start_sign_in(
    provider: &str,
    binary: &str,
    command: &[&str],
    accepting: &Mutex<bool>,
    active: &Arc<AtomicUsize>,
) -> Result<(), String> {
    let admission = accepting
        .lock()
        .map_err(|_| "Provider admission lock failed")?;
    if !*admission {
        return Err("LastCorp is changing to a new version. Try again in a minute".into());
    }
    let mut runs = SIGN_INS.lock().map_err(|_| "Sign-in state lock failed")?;
    if matches!(runs.get(provider), Some(SignInRun::Open)) {
        return Ok(());
    }
    // What it prints can hold the address of the open sign-in, so nothing keeps it.
    let mut child = tokio::process::Command::new(binary)
        .args(command)
        .env("PATH", crate::router::standard_path_env())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("The sign-in did not start: {error}"))?;
    runs.insert(provider.into(), SignInRun::Open);
    // The host does not change to a new version while the browser may still answer.
    active.fetch_add(1, Ordering::SeqCst);
    let open = Active(active.clone());
    let provider = provider.to_string();
    tokio::spawn(async move {
        let _open = open;
        let why = match tokio::time::timeout(SIGN_IN_PATIENCE, child.wait()).await {
            Ok(Ok(status)) if status.success() => String::new(),
            Ok(_) => "The sign-in ended before it was complete".into(),
            Err(_) => {
                let _ = child.kill().await;
                "The sign-in was not completed in ten minutes".into()
            }
        };
        crate::router::forget_sign_in_answers().await;
        if let Ok(mut runs) = SIGN_INS.lock() {
            runs.insert(provider, SignInRun::Ended(why));
        }
    });
    Ok(())
}

/// Native owner/client point read. Absence is unknown, never proof of no start.
pub async fn outcome(run: &str) -> Result<Value, String> {
    if Uuid::parse_str(run).is_err() {
        return Err("Provider outcome requires a native run UUID".into());
    }
    match native_call("provider_outcome", json!({"run_id":run})).await {
        Ok(value) => Ok(value),
        Err(_) => outcome_at(&data_dir(&[])?, run),
    }
}

fn outcome_at(data: &Path, run: &str) -> Result<Value, String> {
    if Uuid::parse_str(run).is_err() {
        return Err("Provider outcome requires a native run UUID".into());
    }
    provider_outcome::inspect(data, run)
}

async fn connection(
    mut stream: UnixStream,
    state: Arc<HostState>,
    accepting: Arc<Mutex<bool>>,
    active: Arc<AtomicUsize>,
    jobs: Arc<Semaphore>,
    native_jobs: Arc<Semaphore>,
    owned_receipts: Arc<AtomicUsize>,
    lifecycle: Arc<Mutex<Lifecycle>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    if peer(&stream).is_err() {
        return reject_provider(
            &mut stream,
            None,
            "provider_peer_refused",
            "Provider peer was refused before launch",
        )
        .await;
    }
    let request: Request =
        match tokio::time::timeout(Duration::from_secs(5), read_frame(&mut stream)).await {
            Ok(Ok(request)) => request,
            _ => {
                return reject_provider(
                    &mut stream,
                    None,
                    "provider_request_invalid",
                    "Provider request was invalid or incomplete; no provider was started",
                )
                .await
            }
        };
    if !authenticated(&request, &state) {
        return reject_provider(
            &mut stream,
            None,
            "provider_auth_refused",
            "Provider authentication was refused before launch",
        )
        .await;
    }
    if request.operation == "provider_outcome" {
        let response = match request
            .native
            .as_ref()
            .and_then(|value| value["run_id"].as_str())
        {
            Some(run) => match outcome_at(
                private_app_data().ok_or("Native host has no app state binding")?,
                run,
            ) {
                Ok(value) => reply(
                    "native_result",
                    "",
                    serde_json::to_string(&value).map_err(|_| "Cannot encode native outcome")?,
                ),
                Err(_) => reply(
                    "native_error",
                    "",
                    "Native provider outcome is unavailable; absence is not proof of no start"
                        .into(),
                ),
            },
            None => reply(
                "native_error",
                "",
                "Provider outcome requires a native run UUID".into(),
            ),
        };
        return write_frame(&mut stream, &response).await;
    }
    if request.operation == SIGN_IN {
        let payload = request.native.as_ref().unwrap_or(&Value::Null);
        let response = match owner_sign_in(payload, &accepting, &active).await {
            Ok(value) => reply("native_result", "", value.to_string()),
            Err(why) => reply("native_error", "", why),
        };
        return write_frame(&mut stream, &response).await;
    }
    if matches!(request.operation.as_str(), "ping" | "drain") {
        refresh_provider_outcomes(&lifecycle, &owned_receipts)?;
        reconcile_abandoned_outcomes(&lifecycle, &owned_receipts).await?;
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
                && value.unfinished_provider_outcomes == 0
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
        response.accepting &= response.unfinished_provider_outcomes == 0;
        return write_frame(&mut stream, &response).await;
    }
    if matches!(
        request.operation.as_str(),
        "app_delivery" | "start_coordinator" | "screen_control"
    ) {
        refresh_provider_outcomes(&lifecycle, &owned_receipts)?;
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
            || crate::process_identity::process_marker(coordinator.pid)
                .await
                .map_err(|_| "Native effect client identity is unknown")?
                .as_deref()
                != Some(coordinator.start_marker.as_str())
        {
            return Err("Native effect client identity changed".into());
        }
        if request.operation == "screen_control" {
            #[cfg(target_os = "macos")]
            signed_process(coordinator.pid as libc::pid_t, "com.edgevector.lastcorp")?;
            #[cfg(not(target_os = "macos"))]
            return Err("Screen control requires the signed LastCorp macOS runtime".into());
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
            refresh_provider_outcomes(&lifecycle, &owned_receipts)?;
            let unfinished = lifecycle
                .lock()
                .map_err(|_| "Native lifecycle lock failed")?
                .unfinished_provider_outcomes;
            if *admission && !*shutdown.borrow() && unfinished == 0 {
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
        } else if request.operation == "screen_control" {
            let operation: ScreenOperation = serde_json::from_value(payload.clone())
                .map_err(|_| "Screen-control action is invalid")?;
            relay_screen_action(&operation).await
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
        return reject_provider(
            &mut stream,
            None,
            "provider_operation_invalid",
            "Unknown provider operation; no provider was started",
        )
        .await;
    }
    let identity = lifecycle
        .lock()
        .map(|value| (value.own_device, value.own_inode))
        .map_err(|_| ());
    let (device, inode) = match identity {
        Ok(identity) => identity,
        Err(_) => {
            return reject_provider(
                &mut stream,
                Some(&request),
                "provider_identity_unknown",
                "Native provider identity could not be established; no provider was started",
            )
            .await
        }
    };
    if let Err(message) = validate(&request, device, inode) {
        return reject_provider(
            &mut stream,
            Some(&request),
            "provider_request_refused",
            &message,
        )
        .await;
    }
    let coordinator = request.coordinator.as_ref().unwrap();
    let peer_matches = stream
        .peer_cred()
        .is_ok_and(|peer| peer.pid().is_none_or(|pid| pid as u32 == coordinator.pid));
    if !peer_matches {
        return reject_provider(
            &mut stream,
            Some(&request),
            "provider_coordinator_refused",
            "Provider coordinator does not match its native client; no provider was started",
        )
        .await;
    }
    if !matches!(crate::process_identity::process_marker(coordinator.pid).await, Ok(Some(marker)) if marker == coordinator.start_marker)
    {
        return reject_provider(
            &mut stream,
            Some(&request),
            "provider_coordinator_unknown",
            "Provider coordinator identity is unknown or changed; no provider was started",
        )
        .await;
    }
    if refresh_provider_outcomes(&lifecycle, &owned_receipts).is_err() {
        return reject_provider(
            &mut stream,
            Some(&request),
            "provider_outcome_index_unknown",
            "Native provider outcome membership is unknown; no new provider was started",
        )
        .await;
    }
    let Ok(_permit) = jobs.try_acquire_owned() else {
        return reject_provider(
            &mut stream,
            Some(&request),
            "provider_busy",
            "Provider host is busy; no provider was started",
        )
        .await;
    };
    let admitted = (|| -> Result<bool, String> {
        let admission = accepting
            .lock()
            .map_err(|_| "Provider admission lock failed")?;
        refresh_provider_outcomes(&lifecycle, &owned_receipts)?;
        let mut value = lifecycle
            .lock()
            .map_err(|_| "Provider lifecycle lock failed")?;
        value.observe_registry_current();
        let already_registered = value
            .coordinators
            .get(&coordinator.pid)
            .is_some_and(|existing| existing.start_marker == coordinator.start_marker);
        if (value.upgrade_pending || value.upgrade_identity_unknown) && !already_registered {
            return Ok(false);
        }
        if *admission && !*shutdown.borrow() && value.unfinished_provider_outcomes == 0 {
            value.register(coordinator)?;
            active.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        } else {
            Ok(false)
        }
    })();
    let admitted = match admitted {
        Ok(value) => value,
        Err(_) => {
            return reject_provider(
                &mut stream,
                Some(&request),
                "provider_admission_refused",
                "Native provider admission could not be established; no provider was started",
            )
            .await
        }
    };
    if !admitted {
        return reject_provider(
            &mut stream,
            Some(&request),
            "provider_admission_paused",
            "Provider admission is paused or has unresolved outcomes; no provider was started",
        )
        .await;
    }
    let _active = Active(active);
    let data = private_app_data().ok_or("Native host has no app state binding")?;
    let run = run_id(&request)?;
    let scope = scope_digest(&request, device, inode)?;
    let prepared = (|| -> Result<_, String> {
        let _barrier = OUTCOME_BARRIER
            .lock()
            .map_err(|_| "Provider outcome barrier failed")?;
        let outcome = provider_outcome::ProviderOutcome::prepare(
            data,
            run,
            coordinator.pid,
            &coordinator.start_marker,
            &scope,
        )?;
        owned_receipts.fetch_add(1, Ordering::SeqCst);
        Ok((outcome, Active(owned_receipts.clone())))
    })();
    let (mut outcome, owned_receipt) = match prepared {
        Ok(prepared) => prepared,
        Err(_) => {
            let response = match provider_outcome::inspect(data, run) {
                Ok(metadata) => recovered_outcome(&metadata, run, &scope, coordinator),
                Err(_) => reply(
                    "runtime",
                    "operational_stop_unconfirmed",
                    "Existing provider outcome could not be inspected; preserve this run".into(),
                ),
            };
            return write_frame(&mut stream, &response).await;
        }
    };
    let (cancel, receiver) = watch::channel(false);
    let (mut input, mut output) = stream.into_split();
    let (steps, mut reported) = tokio::sync::mpsc::channel(64);
    let result = {
        let dispatch = crate::router::invoke_local_operational(
            if request.provider.is_empty() {
                "codex"
            } else {
                &request.provider
            },
            request.execution_role,
            &request.model,
            &request.prompt,
            &request.cwd,
            &request.extra_env,
            receiver,
            request.timeout_ms,
            &mut outcome,
            steps,
        );
        tokio::pin!(dispatch);
        let mut control = [0u8; 1];
        loop {
            tokio::select! {
                result = &mut dispatch => break result,
                _ = input.read(&mut control) => { let _ = cancel.send(true); break dispatch.await },
                _ = shutdown.changed() => { let _ = cancel.send(true); break dispatch.await },
                Some(step) = reported.recv() => {
                    let Ok(text) = serde_json::to_string(&step) else { continue };
                    let frame = reply(PROGRESS, "", text);
                    // A reader that is gone or stuck must not hold the turn: it loses the reply
                    // too, and recovers the outcome from the receipt.
                    if !matches!(
                        tokio::time::timeout(Duration::from_secs(5), write_frame(&mut output, &frame)).await,
                        Ok(Ok(()))
                    ) {
                        let _ = cancel.send(true);
                        break dispatch.await;
                    }
                },
            }
        }
    };
    let mut response = encode(result);
    let metadata = {
        let _admission = accepting
            .lock()
            .map_err(|_| "Provider admission lock failed")?;
        let _barrier = OUTCOME_BARRIER
            .lock()
            .map_err(|_| "Provider outcome barrier failed")?;
        drop(owned_receipt);
        let metadata = outcome.finish(&response.kind, &response.code);
        if refresh_provider_outcomes_locked(&lifecycle, &owned_receipts).is_err() {
            lifecycle
                .lock()
                .map_err(|_| "Provider lifecycle lock failed")?
                .unfinished_provider_outcomes = 1;
        }
        metadata
    };
    match metadata {
        Ok(metadata) => {
            response.provider_started = metadata["provider_started"].as_bool();
            response.cleanup_confirmed = metadata["cleanup_confirmed"] == true;
            response.outcome_recorded = metadata["finished"] == true;
            response.outcome_run_id = Some(run.into());
            if response.provider_started == Some(false) && response.cleanup_confirmed {
                response.kind = "runtime".into();
                response.code = "operational_provider_not_started".into();
            }
            if frame_bytes(&response).is_err() {
                response = recovered_outcome(&metadata, run, &scope, coordinator);
            }
        }
        Err(_) => {
            response = if outcome.cleanup_confirmed() {
                let mut known = if outcome.provider_started() == Some(false) {
                    confirmed_refusal(
                        "Provider was not started; native outcome storage needs owner attention",
                    )
                } else {
                    reply("runtime", "operational_reply_lost", "Provider cleanup is confirmed, but native outcome storage needs owner attention; inspect saved work without replay".into())
                };
                known.provider_started = outcome.provider_started();
                known.cleanup_confirmed = true;
                known.outcome_run_id = Some(run.into());
                known
            } else {
                reply(
                    "runtime",
                    "operational_stop_unconfirmed",
                    "Native provider cleanup remains unconfirmed; preserve this run".into(),
                )
            };
        }
    }
    // The local dispatcher confirms process-group disappearance before its
    // future resolves. EOF/cancel never drops that cleanup future prematurely.
    write_frame(&mut output, &response).await
}

fn authenticated(request: &Request, state: &HostState) -> bool {
    request.auth.len() == 64
        && request
            .auth
            .bytes()
            .zip(state.auth.bytes())
            .fold(0u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

async fn refuse_saturated_connection(
    mut stream: UnixStream,
    state: &HostState,
) -> Result<(), String> {
    // Read at most one bounded request in the accept loop. Do not spawn an
    // unbounded overload task or close a valid invocation without its refusal.
    let request = if peer(&stream).is_ok() {
        match tokio::time::timeout(Duration::from_secs(5), read_frame::<Request>(&mut stream)).await
        {
            Ok(Ok(request)) if authenticated(&request, state) => Some(request),
            _ => None,
        }
    } else {
        None
    };
    if let Some(request) = request {
        if request.operation == "invoke" {
            return reject_provider(
                &mut stream,
                Some(&request),
                "provider_busy",
                "Provider host connections are busy; no provider was started",
            )
            .await;
        }
        return write_frame(
            &mut stream,
            &reply(
                "native_error",
                "",
                "Native host connections are busy; no native effect was admitted".into(),
            ),
        )
        .await;
    }
    reject_provider(
        &mut stream,
        None,
        "provider_request_refused",
        "Provider connection was refused before launch",
    )
    .await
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
    renew_launch_agent(&data);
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
        executable: process_identity()?.executable.to_string_lossy().into(),
    });
    write_private(
        &state_path(&data),
        &serde_json::to_vec(&*state)
            .map_err(|_| "Cannot encode native provider state".to_string())?,
    )?;
    let accepting = Arc::new(Mutex::new(true));
    let lifecycle = Arc::new(Mutex::new(Lifecycle::load(&directory)?));
    let active = Arc::new(AtomicUsize::new(0));
    let jobs = Arc::new(Semaphore::new(JOBS));
    let native_jobs = Arc::new(Semaphore::new(2));
    let owned_receipts = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(Semaphore::new(CONNECTIONS));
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
                let Ok(permit) = connections.clone().try_acquire_owned() else {
                    let _ = refuse_saturated_connection(stream, &state).await;
                    continue;
                };
                let (state, accepting, active, jobs, native_jobs, owned_receipts, lifecycle, signal) = (state.clone(), accepting.clone(), active.clone(), jobs.clone(), native_jobs.clone(), owned_receipts.clone(), lifecycle.clone(), signal.clone());
                tasks.spawn(async move { let _permit = permit; let _ = connection(stream, state, accepting, active, jobs, native_jobs, owned_receipts, lifecycle, signal).await; });
            },
            _ = rollover.tick() => {
                if refresh_lifecycle(&lifecycle, &state).await.is_err()
                    || refresh_provider_outcomes(&lifecycle, &owned_receipts).is_err() {
                    if let Ok(mut value) = lifecycle.lock() { value.upgrade_identity_unknown = true; }
                    continue;
                }
                let mut admission = accepting.lock().map_err(|_| "Provider admission lock failed".to_string())?;
                let value = lifecycle.lock().map_err(|_| "Provider lifecycle lock failed".to_string())?;
                if value.upgrade_pending && !value.upgrade_identity_unknown && value.coordinators.is_empty()
                    && value.native_launch_unknown == 0
                    && value.unfinished_provider_outcomes == 0
                    && active.load(Ordering::SeqCst) == 0 && connections.available_permits() == CONNECTIONS {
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
        execution_role: AgentRole::Orchestrator,
        provider: String::new(),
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
        "unfinished_provider_outcomes":status.unfinished_provider_outcomes,
        "upgrade_pending":status.upgrade_pending,"upgrade_identity_unknown":status.upgrade_identity_unknown,
        "upgrade_monitored":status.upgrade_monitored,"lifecycle_protocol":status.lifecycle_protocol}),
    )
}

/// Why a running host takes no turn right now, from its own readiness answer, in words the owner
/// reads in the notice. The first cause that holds is the one to act on.
pub fn refusal_reason(host: &Value) -> String {
    let count = |name: &str| host[name].as_u64().unwrap_or(0);
    let unfinished = count("unfinished_provider_outcomes");
    if host["matching_binary"].as_bool() != Some(true) {
        "it runs another LastCorp version than this one and is changing over".into()
    } else if unfinished > 0 {
        format!(
            "{unfinished} earlier turn(s) could not confirm that their model program stopped, and it waits until that is known"
        )
    } else if count("native_launch_unknown") > 0 {
        "it cannot tell whether an earlier native action is still running".into()
    } else if count("coordinator_unknown") > 0 {
        "it cannot tell whether the LastCorp that started it is still running".into()
    } else if host["upgrade_pending"].as_bool() == Some(true)
        || host["upgrade_identity_unknown"].as_bool() == Some(true)
    {
        "a new LastCorp version is installed and it is changing over".into()
    } else {
        "it is finishing its current turns before it stops".into()
    }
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
        // Between unloading and loading the job, giving up would leave no host.
        Duration::from_secs(60),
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
    let own = process_identity()?;
    let installed = std::fs::metadata(&binary)
        .map_err(|_| "Provider host requires the registry-installed native binary".to_string())?;
    if own.device != installed.dev() || own.inode != installed.ino() {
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
            // A host that launchd started directly moves behind the launcher: drain it below.
            if launcher_installed(&data) {
                return readiness_at(&data).await;
            }
        }
        if status.lifecycle_protocol == 0 {
            return Err("Existing provider host cannot establish coordinator ownership; reconcile its old roots before replacement".into());
        }
        if status.native_launch_unknown != 0
            || status.unfinished_provider_outcomes != 0
            || status.coordinator_unknown != 0
            || status.upgrade_identity_unknown
        {
            return Err("Provider host has unknown launch, coordinator or upgrade identity; preserve and reconcile it before replacement".into());
        }
        let drained = control(&data, "drain").await?;
        if drained.native_launch_unknown != 0
            || drained.unfinished_provider_outcomes != 0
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
                || status.unfinished_provider_outcomes != 0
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
    let launcher = place_launcher(&data, &binary)?;
    let home = crate::config_env::home_dir();
    let path = format!("{home}/.local/bin:{home}/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
    let contents = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>{LABEL}</string><key>ProgramArguments</key><array><string>{}</string><string>provider-host</string><string>launch</string><string>--data-dir</string><string>{}</string></array><key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string><key>PATH</key><string>{}</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer>{PROCESS_TYPE}<key>StandardOutPath</key><string>/dev/null</string><key>StandardErrorPath</key><string>/dev/null</string></dict></plist>\n", xml(&launcher.to_string_lossy()), xml(&data.to_string_lossy()), xml(&home), xml(&path));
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
    if action == "outcome" {
        let run = args
            .iter()
            .position(|arg| arg == "--run")
            .and_then(|index| args.get(index + 1))
            .ok_or(
                "usage: provider-host outcome --run <native-run-UUID> [--data-dir <app-data>]",
            )?;
        return outcome_at(&data_dir(args)?, run);
    }
    if !matches!(action, "serve" | "install" | "launch" | "status") {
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
    if matches!(action, "serve" | "install" | "launch") {
        owner()?;
    }
    let data = data_dir(args)?;
    match action {
        "launch" => launch(&data),
        "serve" => serve(data).await,
        "install" => install(data).await,
        _ => readiness_at(&data).await,
    }
}
