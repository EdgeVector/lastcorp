//! `lastcorp open`: show the Mac app, and fetch it first when it is not on this Mac.
//!
//! The Mac app (`desktop/` in this repository) is a window around the owner's page. Its build
//! publishes one signed and notarized bundle at an address that does not change. This command
//! downloads that bundle, checks it against this publisher's Apple team and Apple's
//! notarization, puts it in `~/Applications` and opens it. It never needs the database.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;

const USAGE: &str = "usage: lastcorp open

Show the LastCorp Mac app. When the app is not on this Mac yet, download it, check its
signature and notarization, and put it in ~/Applications first.";

const BUNDLE: &str = "LastCorp.app";
const ARCHIVE: &str = "LastCorp.app.zip";
const SUMS: &str = "SHA256SUMS";
/// Where the desktop workflow publishes the bundle.
const RELEASE: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/download/desktop");
/// What the bundle's signature must say: a Developer ID certificate issued by Apple, to this
/// publisher's team, for this app.
const REQUIREMENT: &str = "anchor apple generic \
     and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
     and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
     and certificate leaf[subject.OU] = \"AMF33YZX7Z\" \
     and identifier \"com.edgevector.lastcorp.desktop\"";
const NO_SCREEN: &str = "The LastCorp window is a Mac app, and this session has no Mac desktop. \
     Run `lastcorp serve` and open http://127.0.0.1:3000 in a browser.";

pub fn command(args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        None => {}
        Some("-h" | "--help" | "help") => return Ok(USAGE.to_owned()),
        Some(other) => return Err(format!("unknown argument `{other}`\n\n{USAGE}")),
    }
    if !cfg!(target_os = "macos") || !has_desktop() {
        return Ok(NO_SCREEN.to_owned());
    }
    let (app, fetched) = match installed()? {
        Some(app) => (app, false),
        None => (install()?, true),
    };
    let opened = Command::new("/usr/bin/open").arg(&app).status();
    if !opened.is_ok_and(|status| status.success()) {
        return Err(format!(
            "LastCorp is at {} but could not be opened from here. Open it in the Finder.",
            app.display()
        ));
    }
    Ok(match fetched {
        true => format!("Installed and opened {}", app.display()),
        false => format!("Opened {}", app.display()),
    })
}

/// A login at the Mac itself, not a remote shell or a background job.
fn has_desktop() -> bool {
    match Command::new("/bin/launchctl").arg("managername").output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim() == "Aqua"
        }
        // The answer is not available. Try the app; `open` reports a real failure.
        _ => true,
    }
}

fn user_applications() -> PathBuf {
    PathBuf::from(crate::config_env::home_dir()).join("Applications")
}

/// The app that is already on this Mac. Something else with its name is refused, not replaced.
fn installed() -> Result<Option<PathBuf>, String> {
    for folder in [user_applications(), PathBuf::from("/Applications")] {
        let app = folder.join(BUNDLE);
        if !app.exists() {
            continue;
        }
        return match signed_by_publisher(&app) {
            Ok(()) => Ok(Some(app)),
            Err(why) => Err(format!(
                "{} is not the published LastCorp app ({why}). Move it away and run `lastcorp open` again.",
                app.display()
            )),
        };
    }
    Ok(None)
}

fn run(program: &str, args: &[&std::ffi::OsStr], what: &str) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    match output.status.success() {
        true => Ok(text),
        false => Err(format!("{what}: {}", text.trim())),
    }
}

fn signed_by_publisher(app: &Path) -> Result<(), String> {
    let requirement = format!("-R={REQUIREMENT}");
    run(
        "/usr/bin/codesign",
        &[
            "--verify".as_ref(),
            "--deep".as_ref(),
            "--strict".as_ref(),
            requirement.as_ref(),
            app.as_os_str(),
        ],
        "its signature is not this publisher's Developer ID",
    )
    .map(|_| ())
}

fn notarized(app: &Path) -> Result<(), String> {
    let verdict = run(
        "/usr/sbin/spctl",
        &["-a".as_ref(), "-vv".as_ref(), app.as_os_str()],
        "Gatekeeper does not accept it",
    )?;
    match verdict.contains("source=Notarized Developer ID") {
        true => Ok(()),
        false => Err("Apple has not notarized it".to_owned()),
    }
}

fn download(name: &str, into: &Path) -> Result<PathBuf, String> {
    let file = into.join(name);
    let url = format!("{RELEASE}/{name}");
    run(
        "/usr/bin/curl",
        &[
            "-fsSL".as_ref(),
            "--proto".as_ref(),
            "=https".as_ref(),
            "--tlsv1.2".as_ref(),
            "--retry".as_ref(),
            "2".as_ref(),
            "--max-time".as_ref(),
            "300".as_ref(),
            "-o".as_ref(),
            file.as_os_str(),
            url.as_ref(),
        ],
        &format!("cannot download {url}"),
    )?;
    Ok(file)
}

fn checksum_matches(archive: &Path, sums: &Path) -> Result<(), String> {
    let listed = std::fs::read_to_string(sums).map_err(|e| format!("cannot read {SUMS}: {e}"))?;
    let want = listed
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find(|(_, name)| *name == ARCHIVE)
        .map(|(sum, _)| sum.to_owned())
        .ok_or_else(|| format!("{SUMS} does not list {ARCHIVE}"))?;
    let bytes = std::fs::read(archive).map_err(|e| format!("cannot read the download: {e}"))?;
    let have = format!("{:x}", Sha256::digest(&bytes));
    match have == want {
        true => Ok(()),
        false => Err("the download does not match its published checksum".to_owned()),
    }
}

/// The bundle and its checksum. A new build replaces the published files one after another, so
/// a download during those seconds can miss a file or get a pair that does not match. Try again.
fn fetch(stage: &Path) -> Result<PathBuf, String> {
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
        let pair = download(ARCHIVE, stage).and_then(|archive| {
            let sums = download(SUMS, stage)?;
            checksum_matches(&archive, &sums).map(|()| archive)
        });
        match pair {
            Ok(archive) => return Ok(archive),
            Err(why) => last = why,
        }
    }
    Err(last)
}

/// Download, check and place the app. Nothing reaches `~/Applications` before every check has
/// passed, and the folder gets the whole bundle or nothing.
fn install() -> Result<PathBuf, String> {
    let stage = std::env::var_os("LASTDB_APP_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("desktop-download-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)
        .map_err(|e| format!("cannot create {}: {e}", stage.display()))?;
    let result = install_from(&stage);
    let _ = std::fs::remove_dir_all(&stage);
    result
}

fn install_from(stage: &Path) -> Result<PathBuf, String> {
    eprintln!("LastCorp is not on this Mac yet. Downloading it from {RELEASE}");
    let archive = fetch(stage)?;
    let unpacked = stage.join("unpacked");
    run(
        "/usr/bin/ditto",
        &[
            "-x".as_ref(),
            "-k".as_ref(),
            archive.as_os_str(),
            unpacked.as_os_str(),
        ],
        "cannot unpack the download",
    )?;
    let fresh = unpacked.join(BUNDLE);
    eprintln!("Checking its signature and notarization");
    signed_by_publisher(&fresh).map_err(|why| format!("The download was refused: {why}"))?;
    notarized(&fresh).map_err(|why| format!("The download was refused: {why}"))?;

    let folder = user_applications();
    std::fs::create_dir_all(&folder)
        .map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
    // One partial folder for each run of the command. Two runs at once never write to the same
    // one, and the rename puts a whole bundle in place or nothing.
    let partial = folder.join(format!(".LastCorp.app.partial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&partial);
    // ditto keeps the signature and the stapled notarization ticket.
    let copied = run(
        "/usr/bin/ditto",
        &[fresh.as_os_str(), partial.as_os_str()],
        &format!("cannot copy the app to {}", folder.display()),
    );
    let app = folder.join(BUNDLE);
    let placed = copied.and_then(|_| {
        std::fs::rename(&partial, &app).map_err(|e| format!("cannot place {}: {e}", app.display()))
    });
    if let Err(why) = placed {
        let _ = std::fs::remove_dir_all(&partial);
        // Another run of the command placed the app first. Its bundle is whole; use it.
        if app.exists() && signed_by_publisher(&app).is_ok() {
            return Ok(app);
        }
        return Err(why);
    }
    eprintln!("Put LastCorp in {}", folder.display());
    Ok(app)
}
