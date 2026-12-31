//! What the Mac needs besides LastDB before an employee can work.
//!
//! | Piece | Why | What this program does |
//! |---|---|---|
//! | Apple's developer tools | LastDB fetches an app's source with `git`, and `git` ships with them. | Asks Apple's own installer for them and waits. |
//! | Bun | The install steps of the apps LastCorp depends on call it. | Downloads one fixed release from Bun's releases, checks its checksum and puts it in `~/.bun/bin`. |
//! | The helper | LastCorp runs in LastDB's sandbox and cannot start an AI program from there. The helper runs outside it and does that for every turn. | Runs LastCorp's own `provider-host install`. |

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

use crate::lastdb::{self, APP_COMMAND, APP_ID};

/// The Bun release this program installs when the Mac has none. The desktop workflow proves
/// the first run with exactly this file. The checksum is the one in that release's
/// `SHASUMS256.txt`.
pub const BUN_VERSION: &str = "1.3.10";
const BUN_ARCHIVE: &str =
    "https://github.com/oven-sh/bun/releases/download/bun-v1.3.10/bun-darwin-aarch64.zip";
const BUN_SHA256: &str = "82034e87c9d9b4398ea619aee2eed5d2a68c8157e9a6ae2d1052d84d533ccd8d";
const BUN_IN_ARCHIVE: &str = "bun-darwin-aarch64/bun";
const MAX_BUN_BYTES: u64 = 128 * 1024 * 1024;

const XCODE_SELECT: &str = "/usr/bin/xcode-select";
const DEVELOPER_TOOLS_INSTALLER: &str =
    "/System/Library/CoreServices/Install Command Line Developer Tools.app/";

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "this Mac reports no home folder".to_owned())
}

/// `git` works on this Mac. `/usr/bin/git` is always there, but without Apple's developer
/// tools it only opens Apple's installer. `xcode-select -p` answers without opening anything.
pub fn developer_tools() -> bool {
    Command::new(XCODE_SELECT)
        .arg("-p")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        .is_some_and(|dir| dir.is_dir())
}

/// Open Apple's installer for the developer tools. It shows its own window and does the work.
/// The command only reports whether macOS accepted the request; installation is observed
/// separately with [`developer_tools`] and [`developer_tools_installer_open`].
pub fn ask_for_developer_tools() -> Result<(), String> {
    let status = Command::new(XCODE_SELECT)
        .arg("--install")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "Apple's developer-tools installer did not open. Try again.".to_owned())?;
    if !status.success() {
        return Err("Apple's developer-tools installer did not open. Try again.".to_owned());
    }
    Ok(())
}

/// Whether Apple's command-line-tools installer window or its installation is still active.
/// `pgrep` writes nothing: LastCorp observes only whether the Apple-owned process exists.
pub fn developer_tools_installer_open() -> bool {
    Command::new("/usr/bin/pgrep")
        .args(["-f", DEVELOPER_TOOLS_INSTALLER])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn has_bun() -> bool {
    lastdb::find_tool("bun").is_some()
}

fn sha256_of(file: &Path) -> Result<String, String> {
    let out = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(file)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not check {}: {e}", file.display()))?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .filter(|_| out.status.success())
        .map(str::to_owned)
        .ok_or_else(|| format!("could not check {}", file.display()))
}

/// Put Bun in `~/.bun/bin`, the folder Bun's own installer uses. Nothing else on the Mac
/// changes: no shell file is edited. Every command this program starts, and the helper, look
/// in that folder.
pub fn install_bun() -> Result<(), String> {
    let root = home()?.join(".bun");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).map_err(|e| format!("cannot create {}: {e}", bin.display()))?;
    let scratch = root.join(format!(".lastcorp-fetch-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch)
        .map_err(|e| format!("cannot create {}: {e}", scratch.display()))?;
    let outcome = fetch_bun(&scratch, &bin.join("bun"));
    let _ = fs::remove_dir_all(&scratch);
    outcome
}

fn fetch_bun(scratch: &Path, target: &Path) -> Result<(), String> {
    let archive = scratch.join("bun.zip");
    let reply = ureq::AgentBuilder::new()
        .https_only(true)
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(120))
        .build()
        .get(BUN_ARCHIVE)
        .call()
        .map_err(|e| format!("could not download Bun {BUN_VERSION}: {e}"))?;
    let mut file =
        File::create(&archive).map_err(|e| format!("cannot write {}: {e}", archive.display()))?;
    let copied = std::io::copy(&mut reply.into_reader().take(MAX_BUN_BYTES + 1), &mut file)
        .map_err(|e| format!("could not download Bun {BUN_VERSION}: {e}"))?;
    drop(file);
    if copied > MAX_BUN_BYTES {
        return Err(format!(
            "the Bun {BUN_VERSION} download is larger than expected"
        ));
    }
    if !sha256_of(&archive)?.eq_ignore_ascii_case(BUN_SHA256) {
        return Err(format!(
            "the Bun {BUN_VERSION} download does not have the checksum that Bun published"
        ));
    }
    let unpacked = scratch.join("unpacked");
    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&archive)
        .arg(&unpacked)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("could not unpack Bun: {e}"))?;
    let fresh = unpacked.join(BUN_IN_ARCHIVE);
    if !status.success() || !fresh.is_file() {
        return Err("the Bun download does not hold the bun program".into());
    }
    fs::set_permissions(&fresh, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("cannot prepare bun: {e}"))?;
    let said = Command::new(&fresh)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("the downloaded bun does not start: {e}"))?;
    if String::from_utf8_lossy(&said.stdout).trim() != BUN_VERSION {
        return Err(format!("the downloaded bun is not version {BUN_VERSION}"));
    }
    fs::rename(&fresh, target).map_err(|e| format!("cannot write {}: {e}", target.display()))
}

/// Where LastDB keeps installed apps. LastCorp reads the same two variables
/// (`lastdb_apps_root` in `src/config_env.rs` of this repository).
pub(crate) fn apps_root() -> Result<PathBuf, String> {
    let set = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    if let Some(root) = set("LASTDB_APPS_ROOT") {
        return Ok(PathBuf::from(root));
    }
    if let Some(data) = set("XDG_DATA_HOME") {
        return Ok(PathBuf::from(data).join("lastdb-apps"));
    }
    Ok(home()?.join(".local/share/lastdb-apps"))
}

/// The version of the installed LastCorp, from its own `--version`.
pub fn lastcorp_version() -> Option<(u64, u64, u64)> {
    let program = apps_root()
        .ok()?
        .join(APP_ID)
        .join("current/source/dist")
        .join(APP_COMMAND);
    let out = lastdb::command(&program).arg("--version").output().ok()?;
    let said = String::from_utf8_lossy(&out.stdout);
    let mut parts = said
        .split_whitespace()
        .nth(1)?
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// What the helper is doing after [`ensure_helper`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Helper {
    /// It was running the installed LastCorp already.
    Running,
    /// This program installed or replaced it, and it runs.
    Installed,
    /// It finishes the turns it has, then starts again as the installed LastCorp.
    ChangingVersions,
}

impl Helper {
    pub fn word(self) -> &'static str {
        match self {
            Helper::Running => "running",
            Helper::Installed => "installed",
            Helper::ChangingVersions => "changing_versions",
        }
    }
}

/// Run one `provider-host` command of the installed LastCorp, outside LastDB's sandbox. The
/// helper's commands refuse to run inside it, so this does not go through the launcher.
fn provider_host(action: &str) -> Result<Value, String> {
    let app = apps_root()?.join(APP_ID);
    // The program the LastCorp listing links as its command (`install.links` in
    // `lastdb-app.json`). `provider-host install` accepts this file and no other.
    let program = app.join("current/source/dist").join(APP_COMMAND);
    if !program.is_file() {
        return Err(format!(
            "the installed LastCorp has no program at {}",
            program.display()
        ));
    }
    let data = app.join("data");
    let out = lastdb::command(&program)
        .args(["provider-host", action, "--data-dir"])
        .arg(&data)
        .env_remove("LASTCORP_RUN_TOKEN")
        .output()
        .map_err(|e| format!("could not run {}: {e}", program.display()))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let last = said.lines().rev().find(|l| !l.trim().is_empty());
        return Err(last.unwrap_or("it gave no reason").trim().to_owned());
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|_| format!("provider-host {action} did not answer with JSON"))
}

/// Make sure the helper runs, and runs the LastCorp that is installed now.
///
/// LastDB replaces LastCorp with newer versions by itself. The helper keeps running the
/// version it was started from until `provider-host install` runs again, so this is called at
/// every start of the server, not only on the first run.
pub fn ensure_helper() -> Result<Helper, String> {
    let flag = |reply: &Value, name: &str| reply.get(name).and_then(Value::as_bool);
    if let Ok(reply) = provider_host("status") {
        if flag(&reply, "accepting") != Some(false)
            && flag(&reply, "matching_binary") != Some(false)
            && flag(&reply, "upgrade_pending") != Some(true)
        {
            return Ok(Helper::Running);
        }
    }
    let reply = provider_host("install")
        .map_err(|e| format!("The helper that runs the AI could not be installed: {e}"))?;
    if flag(&reply, "upgrade_pending") == Some(true) {
        return Ok(Helper::ChangingVersions);
    }
    Ok(Helper::Installed)
}
