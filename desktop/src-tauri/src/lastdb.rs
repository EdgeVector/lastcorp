//! The installed `lastdb` command: where it is, what state the Mac is in, and setup.
//!
//! Everything goes through the command. This program opens no LastDB socket and builds no
//! path inside the LastDB home except the command's own location.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use serde_json::Value;

/// The registry id of the app this window shows, and the command its listing links.
pub const APP_ID: &str = "lastcorp";
pub const APP_COMMAND: &str = "lastcorp";

pub enum Probe {
    NotInstalled,
    /// LastDB is installed. The database is stopped or the app's listing is not installed.
    NeedsSetup(PathBuf),
    Ready(PathBuf),
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// The `lastdb` command, in the places an install puts it.
pub fn find_cli() -> Option<PathBuf> {
    let mut places = Vec::new();
    if let Some(custom) = std::env::var_os("LASTDB_HOME").filter(|v| !v.is_empty()) {
        places.push(PathBuf::from(custom).join("current/lastdb"));
    }
    if let Some(home) = home() {
        places.push(home.join(".lastdb/current/lastdb"));
        places.push(home.join(".local/bin/lastdb"));
    }
    places.push(PathBuf::from("/opt/homebrew/bin/lastdb"));
    places.push(PathBuf::from("/usr/local/bin/lastdb"));
    places.into_iter().find(|p| p.is_file())
}

/// A program started from the Finder gets a short PATH. Install steps of registry apps call
/// tools that live elsewhere, so add the usual folders after what is already there.
pub fn tool_path() -> OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let mut extra = Vec::new();
    if let Some(home) = home() {
        extra.push(home.join(".local/bin"));
        extra.push(home.join(".bun/bin"));
        extra.push(home.join(".cargo/bin"));
    }
    for fixed in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ] {
        extra.push(PathBuf::from(fixed));
    }
    for dir in extra {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// A tool by name, in the folders of the tool PATH.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&tool_path())
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}

/// A command with the tool PATH and no terminal.
pub fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("PATH", tool_path()).stdin(Stdio::null());
    cmd
}

fn json_of(cli: &Path, args: &[&str]) -> Option<Value> {
    let out = command(cli)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

fn database_running(cli: &Path) -> bool {
    json_of(cli, &["status", "--json"])
        .and_then(|v| v.get("running").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn app_installed(cli: &Path) -> bool {
    let Some(reply) = json_of(cli, &["app", "status", APP_ID, "--json"]) else {
        return false;
    };
    let Some(items) = reply.get("items").and_then(Value::as_array) else {
        return false;
    };
    items.iter().any(|item| {
        item.get("app").and_then(Value::as_str) == Some(APP_ID)
            && item
                .get("installed_release")
                .and_then(Value::as_str)
                .is_some()
            && item.pointer("/receipt/inactive").and_then(Value::as_bool) != Some(true)
    })
}

pub fn probe() -> Probe {
    match find_cli() {
        None => Probe::NotInstalled,
        Some(cli) if database_running(&cli) && app_installed(&cli) => Probe::Ready(cli),
        Some(cli) => Probe::NeedsSetup(cli),
    }
}

/// Run `lastdb setup`, with the app when `with_app`. It starts or reuses the database and,
/// with the app, installs the app's listing and what the listing depends on.
pub fn setup(cli: &Path, with_app: bool) -> Result<(), String> {
    let mut cmd = command(cli);
    cmd.arg("setup");
    if with_app {
        cmd.args(["--app", APP_ID]);
    }
    let out = cmd
        .args(["--non-interactive", "--json"])
        .output()
        .map_err(|e| format!("could not run {}: {e}", cli.display()))?;
    let tail: String = String::from_utf8_lossy(&out.stderr)
        .lines()
        .rev()
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    setup_reply(out.status, &out.stdout, &tail).map(|_| ())
}

/// The JSON object that `lastdb setup --json` wrote, when setup succeeded. Otherwise its
/// error, or the end of stderr when it wrote none.
pub fn setup_reply(status: ExitStatus, stdout: &[u8], stderr_tail: &str) -> Result<Value, String> {
    let reply: Value = serde_json::from_slice(stdout).unwrap_or(Value::Null);
    if status.success() && reply.get("ready").and_then(Value::as_bool) == Some(true) {
        return Ok(reply);
    }
    let text = |pointer: &str| {
        reply
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    match (text("/error/stage"), text("/error/detail")) {
        (Some(stage), Some(detail)) => Err(format!("LastDB setup stopped at {stage}: {detail}")),
        _ => Err(format!("LastDB setup failed ({status}). {stderr_tail}")),
    }
}
