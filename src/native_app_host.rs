//! Native app-launcher effects. Requests come from the trusted broker, never
//! model argv. LastDB's signed installer and app sandbox remain authoritative.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_RECORDS: usize = 256;
const MAX_OWNED_SERVICES: usize = 8;

fn field(value: &Value, key: &str, max: usize) -> Result<String, String> {
    value[key]
        .as_str()
        .filter(|v| !v.is_empty() && v.len() <= max && !v.contains('\0'))
        .map(str::to_owned)
        .ok_or_else(|| format!("Native app request requires bounded {key}"))
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn record_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

fn arguments(value: &Value) -> Result<Vec<String>, String> {
    let values = value
        .as_array()
        .filter(|v| v.len() <= 24)
        .ok_or("Native app arguments must be a bounded array")?;
    values
        .iter()
        .map(|v| {
            v.as_str()
                .filter(|s| s.len() <= 2048 && !s.contains('\0'))
                .map(str::to_owned)
                .ok_or_else(|| "Invalid fixed app argument".into())
        })
        .collect()
}

pub fn validate_target(target: &Value) -> Result<(), String> {
    if !identifier(&field(target, "app_id", 100)?)
        || !matches!(field(target, "env", 8)?.as_str(), "dev" | "prod")
        || !identifier(&field(target, "channel", 100)?)
    {
        return Err("Invalid native app registry target".into());
    }
    field(target, "publisher_key", 200)?;
    field(target, "expected_version", 100)?;
    if target
        .get("allow_channel_upgrade")
        .is_some_and(|v| !v.is_boolean())
    {
        return Err("allow_channel_upgrade must be an explicit boolean".into());
    }
    for key in ["probe", "launch"] {
        let spec = &target[key];
        if !identifier(&field(spec, "command", 100)?) {
            return Err("App commands must be registered command keys".into());
        }
        let args = arguments(&spec["args"])?;
        if key == "launch"
            && args
                .iter()
                .map(|arg| arg.matches("{port}").count())
                .sum::<usize>()
                != 1
        {
            return Err("Owned launch needs exactly one fixed {port} placeholder".into());
        }
        if key == "probe" && args.iter().any(|arg| arg.contains("{port}")) {
            return Err("Probe must not contain a service port placeholder".into());
        }
        if spec.get("expected_stdout").is_some() {
            field(spec, "expected_stdout", 1024)?;
        }
    }
    let path = field(&target["launch"], "health_path", 256)?;
    if !path.starts_with('/') || path.starts_with("//") || path.contains(['\r', '\n', '#']) {
        return Err("Health path must be a fixed local HTTP path".into());
    }
    if target["launch"]
        .get("ready_timeout_secs")
        .is_some_and(|v| !v.as_u64().is_some_and(|v| (1..=120).contains(&v)))
    {
        return Err("Service readiness deadline must be 1-120 seconds".into());
    }
    Ok(())
}

fn root(data: &Path) -> Result<PathBuf, String> {
    let path = data.join("native-app-host");
    std::fs::create_dir_all(&path).map_err(|_| "Cannot create native app effect state")?;
    let metadata =
        std::fs::symlink_metadata(&path).map_err(|_| "Cannot inspect native app effect state")?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err("Native app effect state has invalid ownership".into());
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .map_err(|_| "Cannot protect native app effect state")?;
    Ok(path)
}

fn digest(value: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).expect("JSON"))
    )
}

fn journal_path(root: &Path, kind: &str, owner: &str, action: &str) -> PathBuf {
    root.join(format!("{kind}-{}.json", digest(&json!([owner, action]))))
}

fn load(path: &Path) -> Result<Option<Value>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read native app effect receipt".into()),
    };
    let meta = file
        .metadata()
        .map_err(|_| "Cannot inspect native app effect receipt")?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > 128 * 1024
    {
        return Err("Native app effect receipt is not private or bounded".into());
    }
    let mut bytes = Vec::new();
    file.take(128 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read native app effect receipt")?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "Native app effect receipt is invalid; preserve and reconcile it".into())
}

fn save(path: &Path, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "Cannot encode native app effect receipt")?;
    if bytes.len() > 128 * 1024 {
        return Err("Native app effect receipt exceeds its bound".into());
    }
    super::write_private(path, &bytes)?;
    File::open(path.parent().ok_or("Native receipt has no directory")?)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "Native receipt directory durability is unknown".into())
}

struct Lock(File);
impl Lock {
    fn acquire(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|_| "Cannot open native app effect lock")?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("Native app effect is already running; observe its receipt".into());
        }
        Ok(Self(file))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn capacity(directory: &Path) -> Result<(), String> {
    let entries =
        std::fs::read_dir(directory).map_err(|_| "Cannot inspect native app receipt capacity")?;
    if entries.take(MAX_RECORDS * 2 + 1).count() > MAX_RECORDS * 2 {
        return Err("Native app receipt capacity requires owner cleanup".into());
    }
    Ok(())
}

fn journals(directory: &Path, prefix: &str) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let entries = std::fs::read_dir(directory).map_err(|_| "Cannot inspect native app receipts")?;
    for (index, entry) in entries.enumerate() {
        if index > MAX_RECORDS * 2 + 1 {
            return Err("Native app receipt directory exceeds its bound".into());
        }
        let entry = entry.map_err(|_| "Cannot inspect native app receipt entry")?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) && name.ends_with(".json") {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

/// Reload only host-owned coordinator identities. An incomplete launch with no
/// identity is preserved as unknown; it must not silently enable host rollover.
pub fn owned_coordinators(data: &Path) -> Result<(Vec<(u32, String)>, usize), String> {
    let directory = data.join("native-app-host");
    if !directory.exists() {
        return Ok((Vec::new(), 0));
    }
    let directory = root(data)?;
    let mut records = Vec::new();
    let mut unknown = 0;
    for path in journals(&directory, "coordinator-")? {
        let journal = load(&path)?.ok_or("Owned coordinator receipt disappeared")?;
        match (
            journal["result"]["pid"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok()),
            journal["result"]["start_marker"].as_str(),
        ) {
            (Some(pid), Some(marker)) if pid > 0 && !marker.is_empty() && marker.len() <= 256 => {
                records.push((pid, marker.to_string()));
            }
            _ if journal["effect_started"] == true => unknown += 1,
            _ => {}
        }
    }
    Ok((records, unknown))
}

async fn service_capacity(directory: &Path) -> Result<(), String> {
    let mut live_or_unknown = 0;
    for path in journals(directory, "delivery-")? {
        let journal = load(&path)?.ok_or("Owned service receipt disappeared")?;
        let identity = if journal["result"]["delivered"] == true {
            &journal["result"]["service"]
        } else {
            &journal
        };
        let (pid, marker) = (
            identity["pid"]
                .as_u64()
                .or_else(|| identity["launcher_pid"].as_u64())
                .and_then(|v| u32::try_from(v).ok()),
            identity["start_marker"]
                .as_str()
                .or_else(|| identity["launcher_marker"].as_str()),
        );
        if let (Some(pid), Some(marker)) = (pid, marker) {
            if same_process(pid, marker).await.unwrap_or(true) {
                live_or_unknown += 1;
            }
        } else if journal["status"] == "launching" {
            live_or_unknown += 1;
        }
    }
    if live_or_unknown >= MAX_OWNED_SERVICES {
        return Err("Owned app service capacity is full; preserve running services for owner reconciliation".into());
    }
    Ok(())
}

fn node_home(request: &Value) -> Result<PathBuf, String> {
    let given = PathBuf::from(field(request, "node_home", 4096)?);
    if !given.is_absolute() || given.canonicalize().ok().as_ref() != Some(&given) || !given.is_dir()
    {
        return Err("Native app launch needs a canonical existing node_home".into());
    }
    Ok(given)
}

fn lastdb() -> Result<PathBuf, String> {
    let home = crate::config_env::home_dir();
    let mut paths = Vec::new();
    if let Some(path) = std::env::var_os("LASTDB_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        paths.push(path);
    }
    paths.extend([
        PathBuf::from(home).join(".local/bin/lastdb"),
        PathBuf::from("/opt/homebrew/bin/lastdb"),
        PathBuf::from("/usr/local/bin/lastdb"),
    ]);
    paths
        .into_iter()
        .find_map(|p| p.canonicalize().ok().filter(|p| p.is_file()))
        .ok_or_else(|| "The canonical installed LastDB CLI is unavailable".into())
}

fn command(request: &Value, args: &[String]) -> Result<Command, String> {
    let mut cmd = Command::new(lastdb()?);
    cmd.env_clear().env("HOME", crate::config_env::home_dir())
        .env("PATH", format!("{}/.local/bin:{}/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",crate::config_env::home_dir(),crate::config_env::home_dir()))
        .env("LASTDB_HOME", node_home(request)?)
        .env("LASTDB_APPS_ROOT", crate::config_env::lastdb_apps_root())
        .env("LAST_STACK_APPS_OFF", "1").current_dir("/").args(args)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    Ok(cmd)
}

async fn output(request: &Value, args: &[String], seconds: u64) -> Result<(bool, Vec<u8>), String> {
    let mut child = command(request, args)?
        .kill_on_drop(false)
        .spawn()
        .map_err(|_| "Native LastDB command could not start")?;
    let group = child.id();
    let pipe = child.stdout.take();
    let reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            pipe.take(1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| "Cannot read native CLI response")?;
        }
        Ok::<_, String>(bytes)
    });
    let result = tokio::time::timeout(Duration::from_secs(seconds), child.wait()).await;
    let stopped = crate::router::stop_owned_command(&mut child, group).await;
    stopped?;
    let mut reader = reader;
    let bytes = match tokio::time::timeout(Duration::from_secs(3), &mut reader).await {
        Ok(value) => value.map_err(|_| "Native CLI response task failed")??,
        Err(_) => {
            reader.abort();
            return Err("Native CLI response did not close; reconcile its actual receipt".into());
        }
    };
    if bytes.len() > 1024 * 1024 {
        return Err("Native CLI response exceeds its bound".into());
    }
    let status = result
        .map_err(|_| "Native CLI timed out; reconcile its actual receipt")?
        .map_err(|_| "Native CLI outcome is unknown")?;
    Ok((status.success(), bytes))
}

async fn cli_json(request: &Value, args: &[String]) -> Result<Value, String> {
    let (ok, bytes) = output(request, args, 60).await?;
    if !ok {
        return Err("Native registry inspection was refused".into());
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| "Native registry inspection returned invalid JSON".into())
}

pub(crate) fn source_repository(source: &str) -> Option<&str> {
    source
        .strip_prefix("https://github.com/")?
        .strip_suffix(".git")
        .or_else(|| source.strip_prefix("https://github.com/"))
}

fn expected_receipt(receipt: &Value, request: &Value) -> bool {
    let target = &request["target"];
    receipt["app_id"] == target["app_id"]
        && receipt["sha"] == request["merge_sha"]
        && crate::registry_catalog::receipt_app_version(receipt)
            .is_some_and(|v| target["expected_version"] == v)
        && receipt["publisher"] == target["publisher_key"]
        && receipt["listing"]["publisher_key"] == target["publisher_key"]
        && receipt["listing"]["sha"] == request["merge_sha"]
        && receipt["listing"]["app_id"] == target["app_id"]
        && receipt["listing"]["app_version"] == target["expected_version"]
        && receipt["channel"] == target["channel"]
        && receipt["inactive"] == false
        && crate::registry_catalog::pinned_receipt(receipt)
        && source_repository(receipt["listing"]["source"].as_str().unwrap_or(""))
            == request["repository"].as_str()
}

fn installed_projection(receipt: &Value) -> Value {
    let source = source_repository(receipt["listing"]["source"].as_str().unwrap_or(""))
        .filter(|repository| {
            let parts = repository.split('/').collect::<Vec<_>>();
            parts.len() == 2
                && parts.iter().all(|part| {
                    !part.is_empty()
                        && part.len() <= 100
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                })
        })
        .map(|repository| format!("https://github.com/{repository}.git"));
    // Never retain an index URL, private locator, credential or installer output.
    json!({"sha":receipt["sha"],"version":crate::registry_catalog::receipt_app_version(receipt),
        "publisher":receipt["publisher"],"source":source,"observed_at":crate::time_util::now_rfc3339()})
}

async fn installed(request: &Value) -> Result<Value, String> {
    let value = cli_json(
        request,
        &[
            "app".into(),
            "status".into(),
            field(&request["target"], "app_id", 100)?,
            "--json".into(),
        ],
    )
    .await?;
    let values = value
        .as_array()
        .filter(|v| v.len() == 1)
        .ok_or("Native app status has no unambiguous installed receipt")?;
    if values[0]["app"] != request["target"]["app_id"] || values[0]["receipt"].is_null() {
        return Err("App must already be installed; new consent is not automatic".into());
    }
    if crate::registry_catalog::receipt_app_version(&values[0]["receipt"]).is_none() {
        return Err("App has an unsupported or invalid installed receipt".into());
    }
    if values[0]["state"] != "current"
        || values[0]["installed_release"] != values[0]["receipt"]["sha"]
    {
        return Err("App has no current, active installed receipt".into());
    }
    Ok(values[0].clone())
}

async fn channel(request: &Value) -> Result<Value, String> {
    let target = &request["target"];
    cli_json(
        request,
        &[
            "app".into(),
            "list".into(),
            field(target, "app_id", 100)?,
            "--catalog-entry".into(),
            "--env".into(),
            field(target, "env", 8)?,
            "--channel".into(),
            field(target, "channel", 100)?,
            "--json".into(),
        ],
    )
    .await
}

fn channel_matches(info: &Value, request: &Value) -> bool {
    let target = &request["target"];
    info["app_id"] == target["app_id"]
        && info["sha"] == request["merge_sha"]
        && info["app_version"] == target["expected_version"]
        && info["publisher_key"] == target["publisher_key"]
        && info["status"] == "listed"
        && source_repository(info["source"].as_str().unwrap_or(""))
            == request["repository"].as_str()
}

fn app_args(app: &str, command: &str, args: &[String]) -> Vec<String> {
    let mut result = vec!["app".into(), "run".into(), app.into(), command.into()];
    result.extend_from_slice(args);
    result
}

fn registered_commands(status: &Value, request: &Value) -> Result<(), String> {
    let source =
        PathBuf::from(field(status, "active_release", 4096)?).join("source/lastdb-app.json");
    let file = File::open(&source).map_err(|_| "Cannot read installed source manifest")?;
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read installed source manifest")?;
    if bytes.len() > 1024 * 1024 {
        return Err("Installed manifest exceeds its bound".into());
    }
    let manifest: Value =
        serde_json::from_slice(&bytes).map_err(|_| "Installed manifest is invalid")?;
    if manifest["app_id"] != request["target"]["app_id"]
        || manifest["version"] != request["target"]["expected_version"]
    {
        return Err("Installed manifest identity differs from its receipt".into());
    }
    for phase in ["probe", "launch"] {
        let command = &request["target"][phase]["command"];
        if !manifest["install"]["links"]
            .as_array()
            .is_some_and(|links| links.iter().any(|link| link["command"] == *command))
        {
            return Err("Policy command is not a registered signed app command".into());
        }
    }
    Ok(())
}

async fn process_identity(pid: u32) -> Result<String, String> {
    crate::process_identity::process_marker(pid)
        .await
        .map_err(|_| "Owned process identity is unknown".to_string())?
        .ok_or_else(|| "Owned process exited before its receipt".into())
}

async fn same_process(pid: u32, expected: &str) -> Result<bool, String> {
    Ok(crate::process_identity::process_marker(pid)
        .await
        .map_err(|_| "Owned process identity is unknown".to_string())?
        .as_deref()
        == Some(expected))
}

async fn http_health(port: u16, path: &str) -> Result<bool, String> {
    let read = async {
        let mut stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|_| "Owned service is not ready")?;
        stream
            .write_all(
                format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .map_err(|_| "Owned health request failed")?;
        let mut bytes = Vec::new();
        stream
            .take(64 * 1024)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| "Owned health response failed")?;
        let first = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
        Ok::<_, String>(first.starts_with(b"HTTP/1.1 200 ") || first.starts_with(b"HTTP/1.0 200 "))
    };
    tokio::time::timeout(Duration::from_secs(3), read)
        .await
        .map_err(|_| "Owned health response timed out")?
}

#[cfg(target_os = "macos")]
async fn listener_pid(port: u16, group: u32) -> Result<u32, String> {
    let value = tokio::time::timeout(
        Duration::from_secs(3),
        Command::new("/usr/sbin/lsof")
            .args([
                "-nP",
                &format!("-iTCP@127.0.0.1:{port}"),
                "-sTCP:LISTEN",
                "-Fpn",
            ])
            .env_clear()
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "Listener identity lookup timed out")?
    .map_err(|_| "Listener identity lookup is unavailable")?;
    let text = std::str::from_utf8(&value.stdout).map_err(|_| "Listener identity is unreadable")?;
    let mut found = None;
    let mut loopback = false;
    for line in text.lines().take(32) {
        if let Some(pid) = line.strip_prefix('p').and_then(|v| v.parse::<u32>().ok()) {
            if unsafe { libc::getpgid(pid as i32) } != group as i32 {
                return Err(
                    "Allocated port belongs to another process; it will not be adopted or stopped"
                        .into(),
                );
            }
            if found.replace(pid).is_some_and(|previous| previous != pid) {
                return Err("Owned service has ambiguous listener identity".into());
            }
        }
        if let Some(address) = line.strip_prefix('n') {
            if address != format!("127.0.0.1:{port}") {
                return Err(
                    "Owned service must listen only on its allocated IPv4 loopback address".into(),
                );
            }
            loopback = true;
        }
    }
    found
        .filter(|_| loopback)
        .ok_or_else(|| "Owned listener is not ready".into())
}

#[cfg(not(target_os = "macos"))]
async fn listener_pid(_port: u16, _group: u32) -> Result<u32, String> {
    Err("Owned listener attestation is supported on macOS".into())
}

async fn observe_service(service: &Value, request: &Value) -> Result<bool, String> {
    let pid = service["pid"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or("Owned service PID is missing")?;
    let marker = field(service, "start_marker", 256)?;
    let port = service["port"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .filter(|v| *v > 0)
        .ok_or("Owned service port is missing")?;
    let group = service["process_group"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or("Owned service process group is missing")?;
    if !same_process(pid, &marker).await? || listener_pid(port, group).await? != pid {
        return Ok(false);
    }
    http_health(
        port,
        &field(&request["target"]["launch"], "health_path", 256)?,
    )
    .await
}

fn semantic(request: &Value) -> Value {
    json!({"root_agent":request["root_agent"],"action_id":request["action_id"],"target":request["target"],"repository":request["repository"],"merge_action_id":request["merge_action_id"],"merge_sha":request["merge_sha"],"node_home":request["node_home"]})
}

fn blocked(journal: &mut Value, path: &Path, reason: &str) -> Result<Value, String> {
    journal["status"] = json!("blocked");
    journal["reason"] = json!(reason);
    save(path, journal)?;
    Ok(json!({"status":"blocked","effect_started":journal["effect_started"],"reason":reason}))
}

async fn observe_delivery(journal: Option<&Value>, request: &Value) -> Result<Value, String> {
    let Some(journal) = journal else {
        return Ok(json!({"status":"not_started","effect_started":false}));
    };
    if journal["effect_started"] == false {
        return Ok(json!({"status":"blocked","effect_started":false,"reason":journal["reason"]}));
    }
    let status = installed(request).await?;
    if expected_receipt(&status["receipt"], request)
        && journal["result"]["delivered"] == true
        && observe_service(&journal["result"]["service"], request).await?
    {
        let mut result = journal["result"].clone();
        result["observed_at"] = json!(crate::time_util::now_rfc3339());
        return Ok(result);
    }
    Ok(json!({"status":"uncertain","effect_started":true,"observed_sha":status["receipt"]["sha"]}))
}

pub async fn delivery(data: &Path, operation: &str, request: &Value) -> Result<Value, String> {
    validate_target(&request["target"])?;
    node_home(request)?;
    let owner = field(request, "root_agent", 100)?;
    let action = field(request, "action_id", 100)?;
    if !record_identifier(&owner)
        || !record_identifier(&action)
        || !field(request, "merge_sha", 40)?
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
        || field(request, "merge_sha", 40)?.len() != 40
    {
        return Err("Native delivery identity is invalid".into());
    }
    let directory = root(data)?;
    let path = journal_path(&directory, "delivery", &owner, &action);
    let intent = semantic(request);
    let prior = load(&path)?;
    if prior
        .as_ref()
        .is_some_and(|value| value["intent"] != intent)
    {
        return Err("Native delivery request ID names another intent".into());
    }
    if operation == "observe" {
        // A prepared journal is not proof of no effect while its admitted
        // writer could still pass inspection and start an installer or app.
        capacity(&directory)?;
        let _observation_lock = match Lock::acquire(&path.with_extension("lock")) {
            Ok(lock) => lock,
            Err(_) => return Ok(json!({"status":"running_or_uncertain","effect_started":true})),
        };
        let prior = load(&path)?;
        if prior
            .as_ref()
            .is_some_and(|value| value["intent"] != intent)
        {
            return Err("Native delivery request ID names another intent".into());
        }
        return observe_delivery(prior.as_ref(), request).await;
    }
    if operation != "deliver" {
        return Err("Unsupported native app delivery operation".into());
    }
    let _lock = Lock::acquire(&path.with_extension("lock"))?;
    let prior = load(&path)?;
    if prior
        .as_ref()
        .is_some_and(|value| value["intent"] != intent)
    {
        return Err("Native delivery request ID names another intent".into());
    }
    if prior
        .as_ref()
        .is_some_and(|value| value["effect_started"] == true)
    {
        return observe_delivery(prior.as_ref(), request).await;
    }
    capacity(&directory)?;
    // Serialize app delivery effects and bound owned services across action IDs.
    // Foreign listeners are never counted as ours or cleaned up.
    let _service_lock = Lock::acquire(&directory.join("services.lock"))?;
    service_capacity(&directory).await?;
    let mut journal = json!({"intent":intent,"status":"prepared","effect_started":false,"created_at":crate::time_util::now_rfc3339()});
    save(&path, &journal)?;
    let mut status = installed(request).await?;
    if !expected_receipt(&status["receipt"], request) {
        if request["target"]["allow_channel_upgrade"] != true {
            return blocked(&mut journal, &path, "expected_source_not_installed");
        }
        let info = channel(request).await?;
        if !channel_matches(&info, request) {
            return blocked(&mut journal, &path, "signed_channel_not_expected_source");
        }
        journal["status"] = json!("installing");
        journal["effect_started"] = json!(true);
        save(&path, &journal)?;
        let target = &request["target"];
        // Ordinary channel authority is explicit. No consent/trust overrides,
        // local index, receipt edits, rollback or primary upgrade are used.
        let outcome = output(
            request,
            &[
                "app".into(),
                "upgrade".into(),
                field(target, "app_id", 100)?,
                "--env".into(),
                field(target, "env", 8)?,
                "--channel".into(),
                field(target, "channel", 100)?,
                "--json".into(),
            ],
            900,
        )
        .await;
        status = installed(request).await?;
        journal["observed_install"] = installed_projection(&status["receipt"]);
        save(&path, &journal)?;
        if !expected_receipt(&status["receipt"], request) {
            return blocked(
                &mut journal,
                &path,
                "installed_source_mismatch_or_installer_refused",
            );
        }
        // Even an exact receipt cannot prove an unconfirmed installer process
        // stopped. Preserve uncertainty rather than launch concurrent effects.
        let (installer_passed, _) = outcome?;
        if !installer_passed {
            return blocked(&mut journal, &path, "installer_failed");
        }
    }
    registered_commands(&status, request)?;
    let target = &request["target"];
    let app = field(target, "app_id", 100)?;
    let probe = &target["probe"];
    journal["status"] = json!("probing");
    journal["effect_started"] = json!(true);
    save(&path, &journal)?;
    let (passed, bytes) = output(
        request,
        &app_args(
            &app,
            &field(probe, "command", 100)?,
            &arguments(&probe["args"])?,
        ),
        30,
    )
    .await?;
    if !passed
        || probe["expected_stdout"]
            .as_str()
            .is_some_and(|expected| !String::from_utf8_lossy(&bytes).contains(expected))
    {
        return blocked(&mut journal, &path, "installed_probe_failed");
    }
    let reservation = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .map_err(|_| "Cannot allocate owned loopback port")?;
    let port = reservation
        .local_addr()
        .map_err(|_| "Cannot inspect owned loopback port")?
        .port();
    journal["status"] = json!("launching");
    journal["effect_started"] = json!(true);
    journal["port"] = json!(port);
    save(&path, &journal)?;
    let args = arguments(&target["launch"]["args"])?
        .into_iter()
        .map(|v| v.replace("{port}", &port.to_string()))
        .collect::<Vec<_>>();
    drop(reservation);
    let mut child = command(
        request,
        &app_args(&app, &field(&target["launch"], "command", 100)?, &args),
    )?
    .stdout(Stdio::null())
    .kill_on_drop(false)
    .spawn()
    .map_err(|_| "Owned app server could not start")?;
    let group = child.id().ok_or("Owned app server PID is missing")?;
    let launcher_marker = process_identity(group).await?;
    journal["launcher_pid"] = json!(group);
    journal["launcher_marker"] = json!(launcher_marker);
    save(&path, &journal)?;
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(
            target["launch"]["ready_timeout_secs"]
                .as_u64()
                .unwrap_or(30),
        );
    let (pid, marker) = loop {
        if let Ok(pid) = listener_pid(port, group).await {
            if http_health(port, &field(&target["launch"], "health_path", 256)?)
                .await
                .unwrap_or(false)
            {
                break (pid, process_identity(pid).await?);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            crate::router::stop_owned_command(&mut child, Some(group)).await?;
            return blocked(&mut journal, &path, "owned_service_failed_health");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    // A current registry receipt is checked again AFTER startup. Existing foreign
    // servers are never selected, replaced, killed or treated as proof.
    let actual = installed(request).await?;
    journal["observed_install"] = installed_projection(&actual["receipt"]);
    save(&path, &journal)?;
    if !expected_receipt(&actual["receipt"], request) {
        crate::router::stop_owned_command(&mut child, Some(group)).await?;
        return blocked(&mut journal, &path, "app_changed_during_owned_launch");
    }
    let result = json!({"delivered":true,"registry_verified":true,"probe_passed":true,"app_id":target["app_id"],"repository":request["repository"],"sha":request["merge_sha"],"version":target["expected_version"],"publisher":target["publisher_key"],"observed_at":crate::time_util::now_rfc3339(),
        "service":{"pid":pid,"start_marker":marker,"launcher_pid":group,"launcher_marker":launcher_marker,"process_group":group,"port":port,"url":format!("http://127.0.0.1:{port}"),"health":true}});
    journal["status"] = json!("delivered");
    journal["result"] = result.clone();
    save(&path, &journal)?;
    drop(child); // kill_on_drop(false): the app's independent sandbox/binding survives helper rollover.
    Ok(result)
}

pub async fn start_coordinator(data: &Path, request: &Value) -> Result<Value, String> {
    let owner = field(request, "root_agent", 100)?;
    let action = field(request, "request_id", 100)?;
    if !record_identifier(&owner) || !record_identifier(&action) {
        return Err("Native coordinator identity is invalid".into());
    }
    node_home(request)?;
    let workspace = PathBuf::from(field(request, "workspace", 4096)?);
    if !workspace.is_absolute()
        || workspace.canonicalize().ok().as_ref() != Some(&workspace)
        || super::forbidden_directory(&workspace)
    {
        return Err(
            "Native coordinator workspace is not an approved canonical DEV directory".into(),
        );
    }
    crate::config_env::refuse_install_tree(&workspace, "native coordinator")?;
    let turns = request["max_turns"]
        .as_u64()
        .filter(|v| (1..=64).contains(v))
        .ok_or("Native coordinator budget is invalid")?;
    let timeout = request["timeout_secs"]
        .as_u64()
        .filter(|v| (15..=600).contains(v))
        .ok_or("Native coordinator timeout is invalid")?;
    let concurrency = request["concurrency"]
        .as_u64()
        .filter(|v| (1..=4).contains(v))
        .ok_or("Native coordinator concurrency is invalid")?;
    let project = field(request, "project", 256)?;
    let goal = field(request, "goal", 8000)?;
    let work_id = field(request, "work_id", 200)?;
    let manifest: Value = serde_json::from_str(include_str!("../lastdb-app.json"))
        .map_err(|_| "Native self manifest is invalid")?;
    let app = field(&manifest, "app_id", 100)?;
    let command_key = manifest["install"]["links"]
        .as_array()
        .and_then(|links| links.iter().find(|link| link["source"] == "dist/lastcorp"))
        .and_then(|link| link["command"].as_str())
        .ok_or("Self signed command is unavailable")?;
    let directory = root(data)?;
    let path = journal_path(&directory, "coordinator", &owner, &action);
    let _lock = Lock::acquire(&path.with_extension("lock"))?;
    if let Some(prior) = load(&path)? {
        if prior["intent"] != *request {
            return Err("Coordinator request ID names another prepared spec".into());
        }
        if let (Some(pid), Some(marker)) = (
            prior["result"]["pid"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok()),
            prior["result"]["start_marker"].as_str(),
        ) {
            if same_process(pid, marker).await? {
                return Ok(prior["result"].clone());
            }
        }
        return Ok(
            json!({"started":false,"status":"uncertain_or_ended","root_agent":owner,"work_id":request["work_id"]}),
        );
    }
    // The launcher resolves SELF through registry current. An old intake may
    // still be serving briefly after a publication: leave its prepared root
    // untouched rather than start newer code against the draining old host.
    // Existing matching receipts above remain observable and reusable.
    let identity = super::process_identity()?;
    if !std::fs::metadata(super::installed_binary()).is_ok_and(|installed| {
        installed.dev() == identity.device && installed.ino() == identity.inode
    }) {
        return Ok(
            json!({"started":false,"status":"upgrade_pending","effect_started":false,
            "root_agent":owner,"work_id":work_id}),
        );
    }
    capacity(&directory)?;
    let args = vec![
        "agent".into(),
        "run".into(),
        "--agent".into(),
        owner.clone(),
        "--workspace".into(),
        workspace.to_string_lossy().into(),
        "--project".into(),
        project,
        "--goal".into(),
        goal,
        "--max-turns".into(),
        turns.to_string(),
        "--timeout-secs".into(),
        timeout.to_string(),
        "--concurrency".into(),
        concurrency.to_string(),
    ];
    let mut launch = command(request, &app_args(&app, command_key, &args))?;
    let mut journal = json!({"intent":request,"status":"launching","effect_started":true});
    save(&path, &journal)?;
    let child = launch
        .stdout(Stdio::null())
        .kill_on_drop(false)
        .spawn()
        .map_err(|_| "Native coordinator launcher could not start")?;
    let pid = child
        .id()
        .ok_or("Native coordinator launcher PID is missing")?;
    let marker = process_identity(pid).await?;
    let result = json!({"started":true,"root_agent":owner,"work_id":work_id,"pid":pid,"start_marker":marker,"observed_at":crate::time_util::now_rfc3339()});
    journal["status"] = json!("started");
    journal["result"] = result.clone();
    save(&path, &journal)?;
    drop(child);
    Ok(result)
}
