//! Installed apps this app declares as dependencies (Brain, Papercuts,
//! LastSecrets), run through the bindings the LastDB launcher gives this process.
use crate::lastdb::LastDbError;
use serde_json::Value;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OUTPUT_LIMIT: usize = 1024 * 1024;

fn error(status: u16, code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

/// Enumerate only versioned dependencies declared by this app. A missing,
/// inactive, inconsistent or unlisted receipt is never replaced by a PATH guess.
#[derive(Clone)]
pub struct NativeDependency {
    pub app_id: String,
    pub version: String,
    pub launcher: PathBuf,
}

pub fn installed_dependencies() -> Result<Vec<NativeDependency>, LastDbError> {
    let root = crate::config_env::lastdb_apps_root();
    let mut result = Vec::new();
    for id in crate::registry_catalog::self_declared_dependencies() {
        let current = root.join(&id).join("current");
        let Ok(bytes) = std::fs::read(current.join("lastdb-app-install.json")) else {
            continue;
        };
        let receipt: Value = serde_json::from_slice(&bytes).map_err(|_| {
            error(
                409,
                "dependency_receipt_invalid",
                "Installed dependency receipt is invalid",
            )
        })?;
        if receipt["inactive"].as_bool() == Some(true)
            || receipt["app_id"].as_str() != Some(id.as_str())
            || receipt.pointer("/listing/status").and_then(Value::as_str) != Some("listed")
        {
            continue;
        }
        let source = std::fs::canonicalize(current.join("source")).map_err(|_| {
            error(
                409,
                "dependency_source_missing",
                "Installed dependency source is missing",
            )
        })?;
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(source.join("lastdb-app.json")).map_err(|_| {
                error(
                    409,
                    "dependency_manifest_missing",
                    "Installed dependency manifest is missing",
                )
            })?,
        )
        .map_err(|_| {
            error(
                409,
                "dependency_manifest_invalid",
                "Installed dependency manifest is invalid",
            )
        })?;
        if manifest["app_id"].as_str() != Some(id.as_str()) {
            continue;
        }
        let Some(version) = crate::registry_catalog::receipt_app_version(&receipt) else {
            continue;
        };
        let sha = receipt["sha"].as_str().unwrap_or("");
        if manifest["version"].as_str() != Some(version)
            || sha.len() != 40
            || !sha.bytes().all(|c| c.is_ascii_hexdigit())
        {
            continue;
        }
        let Some(links) = manifest.pointer("/install/links").and_then(Value::as_array) else {
            continue;
        };
        let mut launcher = None;
        for link in links {
            let Some(relative) = link["source"].as_str() else {
                continue;
            };
            if std::path::Path::new(relative).is_absolute() {
                continue;
            }
            let Ok(binary) = std::fs::canonicalize(source.join(relative)) else {
                continue;
            };
            if !binary.starts_with(&source) || !binary.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if std::fs::metadata(&binary)
                    .map(|m| m.permissions().mode() & 0o111 == 0)
                    .unwrap_or(true)
                {
                    continue;
                }
            }
            launcher = Some(binary);
            break;
        }
        if let Some(launcher) = launcher {
            result.push(NativeDependency {
                app_id: id,
                version: version.into(),
                launcher,
            });
        }
    }
    Ok(result)
}

/// The signed release of an app on this computer that was built from a repository.
pub struct InstalledRelease {
    pub app_id: String,
    pub version: String,
    pub sha: String,
}

/// Which release built from `repo` this computer runs: this app itself or an app that it
/// declares as a dependency. The LastDB installer writes the receipt after it has checked the
/// release's signature against the pinned key; a receipt without that is not reported.
pub fn installed_from(repo: &str) -> Option<InstalledRelease> {
    let root = crate::config_env::lastdb_apps_root();
    let mut ids = vec![crate::registry_catalog::self_app_id().to_string()];
    ids.extend(crate::registry_catalog::self_declared_dependencies());
    ids.into_iter().find_map(|id| {
        // For this app the release is the one this process was started from. `current` can
        // already name a newer one that has not taken over.
        let home = if id == crate::registry_catalog::self_app_id() {
            let program = crate::provider_host::startup_executable().ok()?;
            program.ancestors().nth(3)?.to_path_buf()
        } else {
            root.join(&id).join("current")
        };
        let bytes = std::fs::read(home.join("lastdb-app-install.json")).ok()?;
        let receipt: Value = serde_json::from_slice(&bytes).ok()?;
        let source = receipt.pointer("/listing/source").and_then(Value::as_str)?;
        let sha = receipt["sha"].as_str()?;
        let version = crate::registry_catalog::receipt_app_version(&receipt)?;
        let good = receipt["inactive"].as_bool() != Some(true)
            && receipt["app_id"].as_str() == Some(id.as_str())
            && receipt.pointer("/listing/status").and_then(Value::as_str) == Some("listed")
            && crate::registry_catalog::pinned_receipt(&receipt)
            && source
                .strip_prefix("https://github.com/")
                .map(|name| name.strip_suffix(".git").unwrap_or(name))
                .is_some_and(|name| name.eq_ignore_ascii_case(repo))
            && sha.len() == 40
            && sha.bytes().all(|c| c.is_ascii_hexdigit());
        good.then(|| InstalledRelease {
            app_id: id.clone(),
            version: version.into(),
            sha: sha.into(),
        })
    })
}

pub struct DependencyOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
}

/// The native LastDB launcher already binds the declared dependency closure.
/// The SDK used by some dependency CLIs does not read this map itself: calling
/// their source launcher without materializing its entry falls back to the
/// legacy node socket and config directory. Never discover an owner socket.
fn dependency_binding(dep: &NativeDependency) -> Result<(PathBuf, PathBuf), LastDbError> {
    let missing = || {
        error(503, "dependency_binding_missing", "The native launcher has not supplied this declared dependency's scoped binding. Launch the installed app through LastDB with its declared dependencies; no owner-socket fallback is allowed.")
    };
    let raw = std::env::var("LASTDB_BOUND_APP_SOCKETS").map_err(|_| missing())?;
    if raw.len() > 128 * 1024 {
        return Err(missing());
    }
    let bindings: Value = serde_json::from_str(&raw).map_err(|_| missing())?;
    let entry = &bindings[&dep.app_id];
    let socket = entry["socket"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(missing)?;
    let data = entry["data_dir"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(missing)?;
    if !socket.is_absolute() || !data.is_absolute() {
        return Err(missing());
    }
    let socket = socket.canonicalize().map_err(|_| missing())?;
    let data = data.canonicalize().map_err(|_| missing())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::metadata(&socket).is_ok_and(|m| m.file_type().is_socket()) {
            return Err(missing());
        }
    }
    let home = std::env::var_os("LASTDB_HOME")
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok())
        .ok_or_else(missing)?;
    if socket.starts_with(&home) || data.starts_with(&home) || !data.is_dir() {
        return Err(missing());
    }
    Ok((socket, data))
}

pub async fn run_dependency(
    dep: &NativeDependency,
    args: &[String],
    input: Option<&[u8]>,
    maximum: usize,
) -> Result<DependencyOutput, LastDbError> {
    if maximum == 0 || maximum > OUTPUT_LIMIT {
        return Err(error(
            400,
            "dependency_output_limit",
            "Invalid native output limit",
        ));
    }
    let run = async {
        let (socket, data) = dependency_binding(dep)?;
        let mut command = tokio::process::Command::new(&dep.launcher);
        command
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // These are trusted native children, using their own declared binding.
        // No run token, caller binding or ambient GitHub credential is forwarded.
        for key in [
            "LASTDB_APP",
            "LASTDB_APP_ID",
            "LASTDB_SOCKET_PATH",
            "FOLDDB_SOCKET_PATH",
            "LASTDB_APP_DATA",
            "LASTDB_APP_DATA_DIR",
            "LASTDB_APP_CAPABILITY_ID",
            "LASTDB_SOCKET",
            "LASTCORP_RUN_TOKEN",
            "LASTCORP_RUN_ID",
            "LASTCORP_CONTROL_SOCKET",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_PAT",
        ] {
            command.env_remove(key);
        }
        // Materialize the exact native binding for this dependency only. Raw
        // sockets/data bindings never appear in model prompts or tool replies.
        command
            .env("LASTDB_APP", &dep.app_id)
            .env("LASTDB_SOCKET_PATH", socket)
            .env("LASTDB_APP_DATA", data);
        let mut child = command.spawn().map_err(|_| {
            error(
                503,
                "dependency_launch_failed",
                "Native dependency could not start",
            )
        })?;
        if let Some(bytes) = input {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| error(503, "dependency_stdin", "Native input is unavailable"))?;
            stdin
                .write_all(bytes)
                .await
                .map_err(|_| error(503, "dependency_stdin", "Native input was not accepted"))?;
            drop(stdin);
        }
        let mut stdout = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(|| error(503, "dependency_stdout", "Native output is unavailable"))?
            .take(maximum as u64 + 1)
            .read_to_end(&mut stdout)
            .await
            .map_err(|_| error(503, "dependency_stdout", "Native output could not be read"))?;
        if stdout.len() > maximum {
            return Err(error(
                413,
                "dependency_output_too_large",
                "Native output exceeds its bound; request a smaller page",
            ));
        }
        let status = child.wait().await.map_err(|_| {
            error(
                503,
                "dependency_wait_failed",
                "Native dependency did not finish",
            )
        })?;
        Ok(DependencyOutput {
            success: status.success(),
            stdout,
        })
    };
    tokio::time::timeout(Duration::from_secs(45), run)
        .await
        .map_err(|_| {
            error(
                504,
                "dependency_timeout",
                "Native dependency exceeded its operation deadline",
            )
        })?
}

/// Raw values stay in native callers. Never put this output in diagnostics.
pub async fn dependency_output(
    dep: &NativeDependency,
    args: &[String],
    input: Option<&[u8]>,
    maximum: usize,
) -> Result<Vec<u8>, LastDbError> {
    let output = run_dependency(dep, args, input, maximum).await?;
    if !output.success {
        return Err(error(
            502,
            "dependency_refused",
            "Native dependency refused the operation",
        ));
    }
    Ok(output.stdout)
}
