//! The app keeps itself current.
//!
//! Every build of main is published at one address, with a small file that names the build
//! (`latest.json`). This module reads that file, and when it names a newer build it downloads
//! the bundle, checks it and keeps it ready. The app then restarts itself with the ready build
//! as soon as its window is not in front: put away, or behind another app. The new build
//! starts behind the other apps, and a window that was put away stays put away. While the
//! owner is at the window nothing happens to it; the build waits, and the owner can pick
//! **Restart to update** in the menu bar. Both restarts read `latest.json` once more first,
//! so one restart ends on the newest build even when a newer one was published after the
//! download. A plain quit installs the ready build too, and never waits for the network.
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
//!
//! The owner has three lines in the menu bar item beside that command:
//!
//! | Line | What it does |
//! |---|---|
//! | **What's new** | Shows the notes that ship inside the bundle (`CHANGES.md`): of the build that is ready, else of this one. |
//! | **Skip this update** | Drops the build that is ready and does not fetch it again. A later build is offered again. |
//! | **Update automatically** | Off: no check, no download, and a build that was ready is dropped. |
//!
//! The two choices are kept in `update.json` in the app's settings folder.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

use crate::{flow, native};

/// Where the desktop workflow publishes each build of main.
const RELEASE: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/download/desktop");
/// Read the builds from another address. The checks on the bundle stay the same. It exists so
/// that a machine can prove an update without a newer published build.
const URL_ENV: &str = "LASTCORP_DESKTOP_UPDATE_URL";
const INDEX: &str = "latest.json";
const FIRST_CHECK: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// After a check that did not finish: no network yet, or the published files were being
/// replaced at that moment.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// While a build is ready and the owner is at the window: how often the updater looks
/// whether the window is still in front.
const LOOK_AGAIN: Duration = Duration::from_secs(15);
/// Tells the app that a restart starts how its window was: `away` means put away.
pub const WINDOW_ENV: &str = "LASTCORP_DESKTOP_WINDOW";
pub const WINDOW_AWAY: &str = "away";
const WINDOW_SHOWN: &str = "shown";
/// Tells the app that a restart starts which build could not be installed (`0`: none). The
/// app does not restart by itself for that build again, so a swap that keeps failing cannot
/// start the app over and over.
const HELD_ENV: &str = "LASTCORP_DESKTOP_UPDATE_HELD";
const MAX_INDEX_BYTES: u64 = 4096;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// The notes inside a bundle. The signature covers them, so the app shows only notes of a
/// bundle that passed the checks.
const NOTES: &str = "CHANGES.md";
const RESOURCES: &str = "Contents/Resources";
const MAX_NOTES_BYTES: u64 = 16 * 1024;
/// The owner's choices, in the app's settings folder.
const SETTINGS: &str = "update.json";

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
    /// A newer build is downloaded and checked. The app restarts with it once its window is
    /// not in front, and a quit installs it too.
    Ready,
    /// The newest published build is the one the owner skipped.
    Skipped,
    /// The last check did not finish. The next one tries again.
    Failed,
}

/// What the updater knows. It is part of the status file, so a machine can read it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Update {
    pub state: State,
    /// The build number of the running app.
    pub build: Option<u64>,
    /// The version of the running app.
    pub version: Option<String>,
    /// The build that is ready to install.
    pub ready_build: Option<u64>,
    pub ready_version: Option<String>,
    /// What the ready build brings, from the notes inside its checked bundle.
    pub ready_notes: Option<String>,
    /// The owner lets the app update itself. **Update automatically** changes it.
    pub automatic: bool,
    /// The build the owner chose not to install.
    pub skipped_build: Option<u64>,
    /// Checks for a newer build since the app started.
    pub checks: u32,
    pub message: String,
}

/// The running app: where its bundle is, which build it is and what its signature requires.
struct Own {
    bundle: PathBuf,
    build: u64,
    version: String,
    requirement: String,
}

/// A downloaded and checked bundle, and the folder to delete after it is installed.
struct Plan {
    bundle: PathBuf,
    fresh: PathBuf,
    folder: PathBuf,
    build: u64,
    version: String,
}

/// What a check found.
enum Found {
    Nothing,
    /// The newest build is the one the owner skipped. It was not downloaded.
    Skipped(u64),
    Build(Plan),
}

/// The owner's choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Settings {
    #[serde(default = "yes")]
    automatic: bool,
    #[serde(default)]
    skipped: Option<u64>,
}

fn yes() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            automatic: true,
            skipped: None,
        }
    }
}

/// What **What's new** shows.
#[derive(Clone)]
struct Notes {
    title: String,
    text: String,
}

struct Staged {
    plan: Mutex<Option<Plan>>,
    /// Start the app again after the swap: the owner asked for the new build now, or the app
    /// restarts by itself.
    restart: AtomicBool,
    /// The restart is the app's own. The new build starts behind the other apps.
    quiet: AtomicBool,
    /// The window was put away when the app's own restart began. It stays put away.
    away: AtomicBool,
    /// **Restart to update** was chosen. The updater looks for a newer build once more and
    /// then quits.
    wanted: AtomicBool,
    settings: Mutex<Settings>,
    notes: Mutex<Option<Notes>>,
    /// Ends the updater's wait, so a choice in the menu takes effect at once.
    wake: Mutex<Sender<()>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn settings_file(app: &AppHandle) -> Option<PathBuf> {
    Some(app.path().app_config_dir().ok()?.join(SETTINGS))
}

/// The saved choices. A missing or damaged file means the choices a new copy has.
fn saved_settings(app: &AppHandle) -> Settings {
    settings_file(app)
        .and_then(|file| fs::read(file).ok())
        .and_then(|body| serde_json::from_slice(&body).ok())
        .unwrap_or_default()
}

impl Staged {
    /// Change the owner's choices, save them and end the updater's wait.
    fn choose(&self, app: &AppHandle, change: impl FnOnce(&mut Settings)) {
        let chosen = {
            let mut settings = locked(&self.settings);
            change(&mut settings);
            *settings
        };
        // A choice that cannot be saved still holds until the app quits.
        if let (Some(file), Ok(body)) = (settings_file(app), serde_json::to_vec_pretty(&chosen)) {
            if let Some(folder) = file.parent() {
                let _ = fs::create_dir_all(folder);
            }
            let _ = fs::write(file, body);
        }
        let _ = locked(&self.wake).send(());
    }

    /// Drop the build that is ready. Returns its build number.
    fn drop_plan(&self) -> Option<u64> {
        let plan = locked(&self.plan).take()?;
        let _ = fs::remove_dir_all(&plan.folder);
        Some(plan.build)
    }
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

/// One value of a bundle's `Info.plist`.
fn plist(bundle: &Path, key: &str) -> Option<String> {
    let file = bundle.join("Contents/Info.plist");
    let print = format!("Print :{key}");
    let value = tool(
        "/usr/libexec/PlistBuddy",
        &["-c".as_ref(), print.as_ref(), file.as_os_str()],
        "cannot read the app's Info.plist",
    )
    .ok()?;
    Some(value.trim().to_owned()).filter(|v| !v.is_empty())
}

fn build_of(bundle: &Path) -> Option<u64> {
    plist(bundle, "CFBundleVersion")?.parse().ok()
}

fn version_of(bundle: &Path) -> Option<String> {
    plist(bundle, "CFBundleShortVersionString")
}

/// A version as numbers, to tell which of two is higher.
fn numbers(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.trim().parse().unwrap_or(0))
        .collect()
}

/// The notes in a bundle's resources: each version with the lines under it, in the order
/// written.
fn notes_in(resources: &Path) -> Vec<(String, String)> {
    let mut text = String::new();
    if let Ok(file) = File::open(resources.join(NOTES)) {
        let _ = file.take(MAX_NOTES_BYTES).read_to_string(&mut text);
    }
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for line in text.lines() {
        if let Some(version) = line.strip_prefix("## ") {
            found.push((version.trim().to_owned(), Vec::new()));
        } else if let Some((_, lines)) = found.last_mut() {
            lines.push(match line.strip_prefix("- ") {
                Some(item) => format!("\u{2022} {item}"),
                None => line.to_owned(),
            });
        }
    }
    found
        .into_iter()
        .map(|(version, lines)| (version, lines.join("\n").trim().to_owned()))
        .collect()
}

/// What a build brings to an app of version `mine`: the notes of every version above it.
fn news(fresh: &Path, version: &str, mine: &str) -> String {
    let newer: Vec<String> = notes_in(&fresh.join(RESOURCES))
        .into_iter()
        .filter(|(version, _)| numbers(version) > numbers(mine))
        .map(|(version, text)| format!("Version {version}\n{text}"))
        .collect();
    if newer.is_empty() {
        return format!(
            "No notes. This build is version {version}, the same version that runs now."
        );
    }
    newer.join("\n\n")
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
        let version = version_of(&bundle).ok_or("this build has no version")?;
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
            version,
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

/// Read an address. `quick` is for the read that the owner waits for.
fn reader(url: &str, chosen: bool, quick: bool) -> Result<Box<dyn Read + Send + Sync>, String> {
    let (connect, read) = if quick { (4, 8) } else { (20, 60) };
    let reply = ureq::AgentBuilder::new()
        .https_only(!chosen)
        .timeout_connect(Duration::from_secs(connect))
        .timeout_read(Duration::from_secs(read))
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

/// Look for a build newer than `known`. Download and check it, unless the owner skipped it.
/// `quick` gives up soon on an address that does not answer.
fn check(
    app: &AppHandle,
    own: &Own,
    known: u64,
    skipped: Option<u64>,
    quick: bool,
) -> Result<Found, String> {
    let (base, chosen) = source();
    let mut index = String::new();
    reader(&format!("{base}/{INDEX}"), chosen, quick)?
        .take(MAX_INDEX_BYTES)
        .read_to_string(&mut index)
        .map_err(|e| format!("could not read {INDEX}: {e}"))?;
    let index: Value =
        serde_json::from_str(&index).map_err(|_| format!("{INDEX} is not valid JSON"))?;
    let build = index["build"]
        .as_u64()
        .ok_or_else(|| format!("{INDEX} names no build"))?;
    if build <= known {
        return Ok(Found::Nothing);
    }
    if skipped == Some(build) {
        return Ok(Found::Skipped(build));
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
    let version = version_of(&fresh).unwrap_or_default();
    Ok(Found::Build(Plan {
        bundle: own.bundle.clone(),
        fresh,
        folder,
        build,
        version,
    }))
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
        &mut reader(&format!("{base}/{archive}"), chosen, false)?.take(MAX_ARCHIVE_BYTES + 1),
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

/// Put `update` in the menu bar item and in the status file. `looking` is the moment between
/// **Restart to update** and the quit.
fn show(app: &AppHandle, update: &Update, looking: bool) {
    let has_notes = app
        .try_state::<Staged>()
        .is_some_and(|staged| locked(&staged.notes).is_some());
    let ready = update.state == State::Ready;
    let skipped = update.state == State::Skipped;
    native::set_update_menu(
        app,
        &native::UpdateMenu {
            line: match update.state {
                _ if looking => "Looking for a newer build",
                State::Starting => "Checking for updates",
                State::Off if update.build.is_none() => "Updates are off for this copy",
                State::Off => "Updates are turned off",
                State::Current => "LastCorp is up to date",
                State::Skipped => "The newest update is skipped",
                State::Ready => "Restart to update",
                State::Failed => "Could not check for updates",
            },
            can_restart: ready && !looking,
            notes: if ready {
                "What's new in the update"
            } else {
                "What's new"
            },
            has_notes,
            skip: if skipped {
                "Get the skipped update"
            } else {
                "Skip this update"
            },
            can_skip: (ready || skipped) && !looking,
            automatic: update.automatic,
            // A copy that cannot update itself has nothing to turn off.
            can_choose: update.build.is_some(),
        },
    );
    flow::set_update(app, update.clone());
}

/// Wait, or until the owner changes a choice in the menu.
fn pause(wake: &Receiver<()>, wait: Duration) {
    if wake.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected) {
        std::thread::sleep(wait);
    }
    while wake.try_recv().is_ok() {}
}

fn watch(app: &AppHandle, wake: &Receiver<()>) {
    let Some(staged) = app.try_state::<Staged>() else {
        return;
    };
    let mut update = Update::default();
    let mut chosen = *locked(&staged.settings);
    update.automatic = chosen.automatic;
    update.skipped_build = chosen.skipped;
    // Until a build is ready, What's new shows the notes of this one.
    let mine = app
        .path()
        .resource_dir()
        .ok()
        .and_then(|resources| notes_in(&resources).into_iter().next())
        .map(|(version, text)| Notes {
            title: format!("What's new in LastCorp {version}"),
            text,
        });
    *locked(&staged.notes) = mine.clone();
    let own = match Own::read() {
        Ok(own) => own,
        Err(why) => {
            update.state = State::Off;
            update.message = why;
            show(app, &update, false);
            return;
        }
    };
    update.build = Some(own.build);
    update.version = Some(own.version.clone());
    show(app, &update, false);
    // Downloads of an earlier run that was not installed.
    if let Ok(folder) = downloads(app) {
        let _ = fs::remove_dir_all(folder);
    }
    // No build is ready any more: the owner skipped it or turned updates off.
    let forget = |update: &mut Update| {
        staged.drop_plan();
        update.ready_build = None;
        update.ready_version = None;
        update.ready_notes = None;
        *locked(&staged.notes) = mine.clone();
    };
    // The build that the restart before this start could not install.
    let held = std::env::var(HELD_ENV)
        .ok()
        .and_then(|build| build.parse::<u64>().ok())
        .filter(|build| *build > 0);
    let mut wait = if chosen.automatic {
        FIRST_CHECK
    } else {
        Duration::ZERO
    };
    loop {
        pause(wake, wait);
        wait = CHECK_EVERY;
        chosen = *locked(&staged.settings);
        update.automatic = chosen.automatic;
        update.skipped_build = chosen.skipped;
        if !chosen.automatic {
            staged.wanted.store(false, Ordering::Relaxed);
            forget(&mut update);
            update.state = State::Off;
            update.message =
                "Updates are turned off. Update automatically in the menu bar turns them on".into();
            show(app, &update, false);
            continue;
        }
        if update.ready_build.is_some() && update.ready_build == chosen.skipped {
            forget(&mut update);
        }
        let ready = update.ready_build.is_some();
        let asked = staged.wanted.swap(false, Ordering::Relaxed) && ready;
        // A build that is ready takes over by itself, but not under the owner's hands: the
        // updater waits until the window is put away or behind another app.
        let own_accord = ready && !asked && update.ready_build != held;
        if own_accord && native::in_front(app) {
            wait = LOOK_AGAIN;
            continue;
        }
        // The build that is ready was the newest when it was downloaded. Look once more, so
        // that one restart ends on the newest build.
        let leaving = asked || own_accord;
        if leaving {
            show(app, &update, true);
        }
        update.checks += 1;
        let known = update.ready_build.unwrap_or(own.build);
        match check(app, &own, known, chosen.skipped, leaving) {
            Ok(Found::Build(plan)) => {
                let first = update.state != State::Ready;
                let text = news(&plan.fresh, &plan.version, &own.version);
                update.state = State::Ready;
                update.ready_build = Some(plan.build);
                update.ready_version = Some(plan.version.clone());
                update.ready_notes = Some(text.clone());
                update.message = "A newer LastCorp is ready. LastCorp restarts with it when its window is not in front, and a quit installs it too".into();
                *locked(&staged.notes) = Some(Notes {
                    title: format!("LastCorp {} is ready", plan.version),
                    text,
                });
                let earlier = locked(&staged.plan).replace(plan);
                if let Some(earlier) = earlier {
                    let _ = fs::remove_dir_all(&earlier.folder);
                }
                // The next round restarts the app, or waits for the owner to leave the window.
                wait = Duration::ZERO;
                if flow::autorun() {
                    // What the click on Restart to update does.
                    staged.wanted.store(true, Ordering::Relaxed);
                } else if first && !leaving && native::in_front(app) {
                    // One notification for an update, also when a newer build takes its place.
                    // An app that restarts at once says nothing.
                    let _ = app
                        .notification()
                        .builder()
                        .title("A LastCorp update is ready")
                        .body("LastCorp restarts with it when you leave this window. To use it now, choose Restart to update in the menu bar.")
                        .show();
                }
            }
            // A build that is ready stays ready, whatever a later check finds.
            Ok(_) if update.state == State::Ready => {}
            Ok(Found::Skipped(build)) => {
                update.state = State::Skipped;
                update.message =
                    format!("Build {build} is skipped. A later build is offered again");
            }
            Ok(_) => {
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
        }
        show(app, &update, leaving);
        if leaving {
            // With the newest build when the read found one, else with the one that was ready.
            staged.quiet.store(!asked, Ordering::Relaxed);
            staged
                .away
                .store(!asked && native::put_away(app), Ordering::Relaxed);
            staged.restart.store(true, Ordering::Relaxed);
            app.exit(0);
            return;
        }
    }
}

/// Start the updater. Call it once, from the app's setup, after the menu bar item exists.
pub fn begin(app: &AppHandle) {
    let (wake, woken) = mpsc::channel();
    app.manage(Staged {
        plan: Mutex::new(None),
        restart: AtomicBool::new(false),
        quiet: AtomicBool::new(false),
        away: AtomicBool::new(false),
        wanted: AtomicBool::new(false),
        settings: Mutex::new(saved_settings(app)),
        notes: Mutex::new(None),
        wake: Mutex::new(wake),
    });
    let app = app.clone();
    std::thread::spawn(move || watch(&app, &woken));
}

/// **What's new**: the notes of the build that is ready, else of the running one. They show
/// on the app's window, which comes forward, so the notes are never behind another app.
pub fn whats_new(app: &AppHandle) {
    let notes = app
        .try_state::<Staged>()
        .and_then(|staged| locked(&staged.notes).clone());
    let Some(notes) = notes else {
        return;
    };
    native::show_window(app, false);
    let mut dialog = app
        .dialog()
        .message(notes.text)
        .title(notes.title)
        .kind(MessageDialogKind::Info);
    if let Some(window) = native::window(app) {
        dialog = dialog.parent(&window);
    }
    dialog.show(|_| {});
}

/// **Skip this update**: drop the build that is ready and do not fetch it again. With no
/// build ready the line reads **Get the skipped update**, and nothing is skipped any more.
pub fn skip(app: &AppHandle) {
    if let Some(staged) = app.try_state::<Staged>() {
        // The build is dropped here, so a quit before the next check cannot install it.
        let ready = staged.drop_plan();
        staged.choose(app, |settings| settings.skipped = ready);
    }
}

/// **Update automatically**: turn updates off, or on again.
pub fn toggle_automatic(app: &AppHandle) {
    if let Some(staged) = app.try_state::<Staged>() {
        if locked(&staged.settings).automatic {
            staged.drop_plan();
        }
        staged.choose(app, |settings| settings.automatic = !settings.automatic);
    }
}

/// **Restart to update**: look for a newer build once more, then quit, install the newest
/// build that is ready and start it. The updater does the three steps (`watch`).
pub fn restart(app: &AppHandle) {
    if let Some(staged) = app.try_state::<Staged>() {
        staged.wanted.store(true, Ordering::Relaxed);
        let _ = locked(&staged.wake).send(());
    }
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

/// Start the app again once this process has ended. `quiet` starts it behind the other apps,
/// and `away` tells it to keep its window put away. `held` is the build that could not be
/// installed. All of it is always passed, so that the new app does not go by what an earlier
/// restart left in the environment.
fn start_again(bundle: &Path, quiet: bool, away: bool, held: Option<u64>) {
    let window = if away { WINDOW_AWAY } else { WINDOW_SHOWN };
    let _ = Command::new("/bin/sh")
        .arg("-c")
        .arg("while /bin/kill -0 \"$1\" 2>/dev/null; do /bin/sleep 0.2; done; exec /usr/bin/open $3 --env \"$4\" --env \"$5\" \"$2\"")
        .arg("sh")
        .arg(std::process::id().to_string())
        .arg(bundle)
        .arg(if quiet { "-g" } else { "" })
        .arg(format!("{WINDOW_ENV}={window}"))
        .arg(format!("{HELD_ENV}={}", held.unwrap_or(0)))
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
    let plan = locked(&staged.plan).take();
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
        start_again(
            &plan.bundle,
            staged.quiet.load(Ordering::Relaxed),
            staged.away.load(Ordering::Relaxed),
            outcome.is_err().then_some(plan.build),
        );
    }
}
