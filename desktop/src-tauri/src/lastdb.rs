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
    /// LastDB is installed and the app's listing is active, while the database is stopped.
    NeedsDatabase(PathBuf),
    /// LastDB is installed, and the app's listing needs to be installed or reactivated.
    NeedsSetup {
        cli: PathBuf,
        channel: Option<String>,
    },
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

fn registry_channel(raw: &str) -> Option<&str> {
    let ch = raw.trim();
    if ch.is_empty()
        || matches!(ch, "local" | "unknown")
        || ch.starts_with('-')
        || ch.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        None
    } else {
        Some(ch)
    }
}

fn receipt_channel(item: &Value) -> Option<String> {
    if matches!(
        item.pointer("/receipt/trust")
            .and_then(Value::as_str)
            .map(str::trim),
        Some("local_checkout" | "local-checkout" | "unknown")
    ) {
        return None;
    }
    if item
        .pointer("/receipt/index")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|index| index.starts_with("file://"))
    {
        return None;
    }
    let candidate = item
        .pointer("/receipt/channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|ch| !ch.is_empty() && *ch != "unknown")
        .or_else(|| {
            item.pointer("/receipt/listing/channel")
                .and_then(Value::as_str)
                .map(str::trim)
        })?;
    registry_channel(candidate).map(str::to_owned)
}

fn app_status(cli: &Path) -> (bool, Option<String>) {
    let Some(reply) = json_of(cli, &["app", "status", APP_ID, "--json"]) else {
        return (false, None);
    };
    let Some(items) = reply.get("items").and_then(Value::as_array) else {
        return (false, None);
    };
    let installed_active = items.iter().any(|item| {
        item.get("app").and_then(Value::as_str) == Some(APP_ID)
            && item
                .get("installed_release")
                .and_then(Value::as_str)
                .is_some()
            && item.pointer("/receipt/inactive").and_then(Value::as_bool) != Some(true)
    });
    let prior_channel = items
        .iter()
        .filter(|item| item.get("app").and_then(Value::as_str) == Some(APP_ID))
        .find_map(receipt_channel);
    (installed_active, prior_channel)
}

pub fn probe() -> Probe {
    let Some(cli) = find_cli() else {
        return Probe::NotInstalled;
    };
    let (installed_active, prior_channel) = app_status(&cli);
    if installed_active && database_running(&cli) {
        Probe::Ready(cli)
    } else if installed_active {
        Probe::NeedsDatabase(cli)
    } else {
        Probe::NeedsSetup {
            cli,
            channel: prior_channel,
        }
    }
}

/// Run `lastdb setup`, with the app when `with_app` (and `--channel` when `channel` is
/// given). It starts or reuses the database and, with the app, installs the app's listing
/// and what the listing depends on.
pub fn setup(cli: &Path, with_app: bool, channel: Option<&str>) -> Result<(), String> {
    let mut cmd = command(cli);
    cmd.arg("setup");
    if with_app {
        cmd.args(["--app", APP_ID]);
        if let Some(ch) = channel.and_then(registry_channel) {
            cmd.args(["--channel", ch]);
        }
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
