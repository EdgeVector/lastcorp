//! The app keeps itself current.
//!
//! Every build of main is published at one address, with a small file that names the build
//! (`latest.json`). This module reads that file, and when it names a newer build it downloads
//! the bundle, checks it and keeps it ready. The ready build replaces this one when the app
//! quits, or at once when the owner picks **Restart to update** in the menu bar.
//!
//! What makes a download acceptable is the signature, not the address it came from:
//!
//! | Check | Why |
//! |---|---|
//! | The archive has the checksum that `latest.json` names | The two files belong together. |
//! | The bundle meets this app's own signing requirement | Same Developer ID team, same app. |
//! | Apple notarized it | Gatekeeper accepts it. |
//! | Its build number is the one named, and higher than this one | Never an older build. |
//!
//! A copy that is not signed with a Developer ID, runs from a place macOS chose, or sits in a
//! folder this user cannot write to does not update itself, and says why in its status.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::NotificationExt;

use crate::{flow, native};

/// Where the desktop workflow publishes each build of main.
const RELEASE: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/download/desktop");
/// Read the builds from another address. The checks on the bundle stay the same. It exists so
/// that a machine can prove an update without a newer published build.
const URL_ENV: &str = "LASTCORP_DESKTOP_UPDATE_URL";
const INDEX: &str = "latest.json";
const FIRST_CHECK: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// After a check that did not finish: no network yet, or the published files were being
/// replaced at that moment.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
const MAX_INDEX_BYTES: u64 = 4096;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The first check has not run yet.
    #[default]
    Starting,
    /// This copy does not update itself. The message says why.
    Off,
    /// No newer build is published.
    Current,
    /// A newer build is downloaded and checked. It is installed when the app quits.
    Ready,
    /// The last check did not finish. The next one tries again.
    Failed,
}

/// What the updater knows. It is part of the status file, so a machine can read it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Update {
    pub state: State,
    /// The build number of the running app.
    pub build: Option<u64>,
    /// The build that is ready to install.
    pub ready_build: Option<u64>,
    /// Checks for a newer build since the app started.
    pub checks: u32,
    pub message: String,
}

/// The running app: where its bundle is, which build it is and what its signature requires.
struct Own {
    bundle: PathBuf,
    build: u64,
    requirement: String,
}

/// A downloaded and checked bundle, and the folder to delete after it is installed.
struct Plan {
    bundle: PathBuf,
    fresh: PathBuf,
    folder: PathBuf,
}

#[derive(Default)]
struct Staged {
    plan: Mutex<Option<Plan>>,
    /// The owner asked for the new build now: start the app again after the swap.
    restart: AtomicBool,
}

/// Run a system tool. Returns what it printed, or why it failed.
fn tool(program: &str, args: &[&OsStr], what: &str) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{what}: could not run {program}: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        return Ok(text);
    }
    let tail = text.lines().last().unwrap_or("no output").trim().to_owned();
    Err(format!("{what}: {tail}"))
}

fn build_of(bundle: &Path) -> Option<u64> {
    let plist = bundle.join("Contents/Info.plist");
    tool(
        "/usr/libexec/PlistBuddy",
        &[
            "-c".as_ref(),
            "Print :CFBundleVersion".as_ref(),
            plist.as_os_str(),
        ],
        "cannot read the build number",
    )
    .ok()?
    .trim()
    .parse()
    .ok()
}

impl Own {
    fn read() -> Result<Own, String> {
        let exe = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .map_err(|e| format!("cannot find this program: {e}"))?;
        // LastCorp.app/Contents/MacOS/lastcorp-desktop
        let bundle = exe
            .ancestors()
            .nth(3)
            .filter(|b| b.extension().is_some_and(|e| e == "app"))
            .ok_or("this program does not run from an app bundle")?
            .to_path_buf();
        if bundle
            .components()
            .any(|c| c.as_os_str() == "AppTranslocation")
        {
            return Err(
                "macOS runs this copy from a temporary place. Move LastCorp to Applications to get updates"
                    .into(),
            );
        }
        let build = build_of(&bundle).ok_or("this build has no build number")?;
        let shown = tool(
            "/usr/bin/codesign",
            &["-d".as_ref(), "-r-".as_ref(), bundle.as_os_str()],
            "cannot read this app's signature",
        )?;
        let requirement = shown
            .lines()
            .find_map(|line| line.strip_prefix("designated => "))
            .filter(|r| r.contains("anchor apple generic") && r.contains("subject.OU"))
            .ok_or("this build is not signed with a Developer ID")?
            .to_owned();
        let folder = bundle.parent().ok_or("the app has no folder")?;
        let probe = folder.join(format!(".lastcorp-update-probe-{}", std::process::id()));
        File::create(&probe)
            .map_err(|_| format!("LastCorp cannot write to {}", folder.display()))?;
        let _ = fs::remove_file(&probe);
        Ok(Own {
            bundle,
            build,
            requirement,
        })
    }
}

/// The address of the published builds, and whether the owner's environment chose it.
fn source() -> (String, bool) {
    match std::env::var(URL_ENV) {
        Ok(url) if !url.is_empty() => (url.trim_end_matches('/').to_owned(), true),
        _ => (RELEASE.to_owned(), false),
    }
}

fn reader(url: &str, chosen: bool) -> Result<Box<dyn Read + Send + Sync>, String> {
    let reply = ureq::AgentBuilder::new()
        .https_only(!chosen)
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .build()
        .get(url)
        .call()
        .map_err(|e| format!("could not read {url}: {e}"))?;
    Ok(reply.into_reader())
}

fn sha256_of(file: &Path) -> Result<String, String> {
    let printed = tool(
        "/usr/bin/shasum",
        &["-a".as_ref(), "256".as_ref(), file.as_os_str()],
        "cannot compute the checksum",
    )?;
    printed
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| "cannot compute the checksum".to_owned())
}

/// The one app bundle in a folder.
fn bundle_in(folder: &Path) -> Result<PathBuf, String> {
    let mut found = fs::read_dir(folder)
        .map_err(|e| format!("cannot read {}: {e}", folder.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "app"));
    match (found.next(), found.next()) {
        (Some(bundle), None) => Ok(bundle),
        _ => Err("the download does not hold one app".into()),
    }
}

/// The folder that holds downloaded builds, one folder for each build.
fn downloads(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_cache_dir()
        .map_err(|e| e.to_string())?
        .join("update"))
}

/// Look for a build newer than `known`. Download and check it. `None` means there is none.
fn check(app: &AppHandle, own: &Own, known: u64) -> Result<Option<(u64, Plan)>, String> {
    let (base, chosen) = source();
    let mut index = String::new();
    reader(&format!("{base}/{INDEX}"), chosen)?
        .take(MAX_INDEX_BYTES)
        .read_to_string(&mut index)
        .map_err(|e| format!("could not read {INDEX}: {e}"))?;
    let index: Value =
        serde_json::from_str(&index).map_err(|_| format!("{INDEX} is not valid JSON"))?;
    let build = index["build"]
        .as_u64()
        .ok_or_else(|| format!("{INDEX} names no build"))?;
    if build <= known {
        return Ok(None);
    }
    let (Some(archive), Some(sha256)) = (index["archive"].as_str(), index["sha256"].as_str())
    else {
        return Err(format!("{INDEX} names no archive"));
    };
    if archive.is_empty() || archive.contains(['/', '\\']) || archive.starts_with('.') {
        return Err(format!("{INDEX} names a strange archive"));
    }

    let folder = downloads(app)?.join(build.to_string());
    let fetched = fetch(own, &base, chosen, archive, sha256, build, &folder);
    if fetched.is_err() {
        let _ = fs::remove_dir_all(&folder);
    }
    let fresh = fetched?;
    Ok(Some((
        build,
        Plan {
            bundle: own.bundle.clone(),
            fresh,
            folder,
        },
    )))
}

/// Download one build into `folder` and check it. Returns the checked bundle.
fn fetch(
    own: &Own,
    base: &str,
    chosen: bool,
    archive: &str,
    sha256: &str,
    build: u64,
    folder: &Path,
) -> Result<PathBuf, String> {
    let _ = fs::remove_dir_all(folder);
    fs::create_dir_all(folder).map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
    let file = folder.join(archive);
    let mut out = File::create(&file).map_err(|e| format!("cannot write the download: {e}"))?;
    let copied = std::io::copy(
        &mut reader(&format!("{base}/{archive}"), chosen)?.take(MAX_ARCHIVE_BYTES + 1),
        &mut out,
    )
    .map_err(|e| format!("the download stopped: {e}"))?;
    drop(out);
    if copied > MAX_ARCHIVE_BYTES {
        return Err("the download is too large".into());
    }
    // A new build replaces the published files one after another. A check in those seconds
    // gets a pair that does not match; the next check gets the new pair.
    if !sha256_of(&file)?.eq_ignore_ascii_case(sha256) {
        return Err("the download does not match its published checksum".into());
    }
    let unpacked = folder.join("unpacked");
    tool(
        "/usr/bin/ditto",
        &[
            "-x".as_ref(),
            "-k".as_ref(),
            file.as_os_str(),
            unpacked.as_os_str(),
        ],
        "cannot unpack the download",
    )?;
    let _ = fs::remove_file(&file);
    let fresh = bundle_in(&unpacked)?;
    let requirement = format!("-R={}", own.requirement);
    tool(
        "/usr/bin/codesign",
        &[
            "--verify".as_ref(),
            "--deep".as_ref(),
            "--strict".as_ref(),
            requirement.as_ref(),
            fresh.as_os_str(),
        ],
        "the download is not signed by the publisher of this app",
    )?;
    let verdict = tool(
        "/usr/sbin/spctl",
        &["-a".as_ref(), "-vv".as_ref(), fresh.as_os_str()],
        "Gatekeeper does not accept the download",
    )?;
    if !verdict.contains("source=Notarized Developer ID") {
        return Err("the download is not notarized by Apple".into());
    }
    if build_of(&fresh) != Some(build) {
        return Err(format!("the download is not build {build}"));
    }
    Ok(fresh)
}

fn menu_line(update: &Update) -> &'static str {
    match update.state {
        State::Starting => "Checking for updates",
        State::Off => "Updates are off for this copy",
        State::Current => "LastCorp is up to date",
        State::Ready => "Restart to update",
        State::Failed => "Could not check for updates",
    }
}

fn show(app: &AppHandle, update: &Update) {
    native::set_update_line(app, menu_line(update), update.state == State::Ready);
    flow::set_update(app, update.clone());
}

fn watch(app: &AppHandle) {
    let mut update = Update::default();
    let own = match Own::read() {
        Ok(own) => own,
        Err(why) => {
            update.state = State::Off;
            update.message = why;
            show(app, &update);
            return;
        }
    };
    update.build = Some(own.build);
    show(app, &update);
    // Downloads of an earlier run that was not installed.
    if let Ok(folder) = downloads(app) {
        let _ = fs::remove_dir_all(folder);
    }
    std::thread::sleep(FIRST_CHECK);
    loop {
        update.checks += 1;
        let mut wait = CHECK_EVERY;
        match check(app, &own, update.ready_build.unwrap_or(own.build)) {
            Ok(Some((build, plan))) => {
                if let Some(staged) = app.try_state::<Staged>() {
                    let earlier = staged
                        .plan
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .replace(plan);
                    if let Some(earlier) = earlier {
                        let _ = fs::remove_dir_all(&earlier.folder);
                    }
                }
                update.state = State::Ready;
                update.ready_build = Some(build);
                update.message =
                    "A newer LastCorp is ready. It is installed when LastCorp quits".into();
                show(app, &update);
                if flow::autorun() {
                    restart(app);
                    return;
                }
                let _ = app
                    .notification()
                    .builder()
                    .title("A LastCorp update is ready")
                    .body("It installs when you quit LastCorp. To use it now, choose Restart to update in the menu bar.")
                    .show();
            }
            // A build that is ready stays ready, whatever a later check finds.
            Ok(None) if update.state != State::Ready => {
                update.state = State::Current;
                update.message = "LastCorp is up to date".into();
            }
            Err(why) => {
                wait = RETRY_AFTER;
                if update.state != State::Ready {
                    update.state = State::Failed;
                    update.message = why;
                }
            }
            Ok(None) => {}
        }
        show(app, &update);
        std::thread::sleep(wait);
    }
}

/// Start the updater. Call it once, from the app's setup, after the menu bar item exists.
pub fn begin(app: &AppHandle) {
    app.manage(Staged::default());
    let app = app.clone();
    std::thread::spawn(move || watch(&app));
}

/// **Restart to update**: quit, install the ready build and start it.
pub fn restart(app: &AppHandle) {
    if let Some(staged) = app.try_state::<Staged>() {
        staged.restart.store(true, Ordering::Relaxed);
    }
    app.exit(0);
}

/// Put the checked bundle where the running one is. The old bundle is moved away first and
/// moved back if the new one cannot take its place, so the folder never holds half an app.
fn install(plan: &Plan) -> Result<(), String> {
    let folder = plan.bundle.parent().ok_or("the app has no folder")?;
    let name = plan
        .bundle
        .file_name()
        .ok_or("the app has no name")?
        .to_string_lossy();
    let pid = std::process::id();
    let incoming = folder.join(format!(".{name}.update-{pid}"));
    let outgoing = folder.join(format!(".{name}.old-{pid}"));
    let _ = fs::remove_dir_all(&incoming);
    let _ = fs::remove_dir_all(&outgoing);
    // ditto keeps the signature and the stapled notarization ticket.
    if let Err(why) = tool(
        "/usr/bin/ditto",
        &[plan.fresh.as_os_str(), incoming.as_os_str()],
        "cannot copy the new build",
    ) {
        let _ = fs::remove_dir_all(&incoming);
        return Err(why);
    }
    if let Err(e) = fs::rename(&plan.bundle, &outgoing) {
        let _ = fs::remove_dir_all(&incoming);
        return Err(format!("cannot move the old build away: {e}"));
    }
    if let Err(e) = fs::rename(&incoming, &plan.bundle) {
        let _ = fs::rename(&outgoing, &plan.bundle);
        let _ = fs::remove_dir_all(&incoming);
        return Err(format!("cannot place the new build: {e}"));
    }
    let _ = fs::remove_dir_all(&outgoing);
    Ok(())
}

/// Start the app again once this process has ended.
fn start_again(bundle: &Path) {
    let _ = Command::new("/bin/sh")
        .arg("-c")
        .arg("while /bin/kill -0 \"$1\" 2>/dev/null; do /bin/sleep 0.2; done; exec /usr/bin/open \"$2\"")
        .arg("sh")
        .arg(std::process::id().to_string())
        .arg(bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

/// The app is quitting. Install the build that is ready, if there is one. Call it after the
/// server that this app started has stopped.
pub fn finish(app: &AppHandle) {
    let Some(staged) = app.try_state::<Staged>() else {
        return;
    };
    let plan = staged.plan.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(plan) = plan else {
        return;
    };
    let outcome = install(&plan);
    let _ = fs::remove_dir_all(&plan.folder);
    if let (Err(why), Ok(logs)) = (&outcome, app.path().app_log_dir()) {
        // The old build is still in place. The next start downloads the update again.
        let _ = fs::create_dir_all(&logs);
        let _ = fs::write(logs.join("update.log"), format!("{why}\n"));
    }
    if staged.restart.load(Ordering::Relaxed) {
        start_again(&plan.bundle);
    }
}
