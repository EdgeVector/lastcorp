//! Getting LastDB onto the Mac: the installer that LastDB publishes.
//!
//! This program holds no download or verification code of its own. It fetches the installer
//! from lastdb.com and runs it. The installer downloads the current stable release, checks its
//! hashes, its Apple Developer ID signature and its notarization, and runs `lastdb setup`.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::lastdb;

const INSTALLER_URL: &str = "https://lastdb.com/install.sh";
const MAX_INSTALLER_BYTES: u64 = 262_144;
/// The PATH of a program started from the Finder. The installer finds no Homebrew on it, so it
/// installs LastDB the same way on every Mac and leaves the owner's Homebrew alone.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
const MESSAGE_CHARS: usize = 160;

fn fetch_installer() -> Result<Vec<u8>, String> {
    let reply = ureq::AgentBuilder::new()
        .https_only(true)
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .build()
        .get(INSTALLER_URL)
        .call()
        .map_err(|e| format!("could not read {INSTALLER_URL}: {e}"))?;
    let mut script = Vec::new();
    reply
        .into_reader()
        .take(MAX_INSTALLER_BYTES + 1)
        .read_to_end(&mut script)
        .map_err(|e| format!("could not read {INSTALLER_URL}: {e}"))?;
    if script.len() as u64 > MAX_INSTALLER_BYTES || !script.starts_with(b"#!/bin/sh\n") {
        return Err(format!(
            "{INSTALLER_URL} did not return the LastDB installer"
        ));
    }
    Ok(script)
}

/// Install LastDB and start it. Returns the version that is running afterwards.
///
/// The installer writes one JSON object from `lastdb setup` to stdout and what it is doing to
/// stderr. Each stderr line goes to `progress`.
pub fn install(progress: &dyn Fn(&str)) -> Result<String, String> {
    progress("Fetching the LastDB installer");
    let script = fetch_installer()?;
    let mut child = Command::new("/bin/sh")
        .arg("-s")
        .env("PATH", SYSTEM_PATH)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start the LastDB installer: {e}"))?;
    let (Some(mut stdin), Some(mut stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("could not reach the LastDB installer".into());
    };
    // Feed the script and collect stdout on their own threads, so that no pipe fills while
    // this thread reads stderr.
    let feed = std::thread::spawn(move || stdin.write_all(&script));
    let collect = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let mut tail: Vec<String> = Vec::new();
    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let shown: String = line.chars().take(MESSAGE_CHARS).collect();
        progress(&shown);
        tail.push(shown);
        if tail.len() > 5 {
            tail.remove(0);
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let _ = feed.join();
    let out = collect.join().unwrap_or_default();
    let reply = lastdb::setup_reply(status, &out, &tail.join("\n"))?;
    reply
        .pointer("/database/build")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| "the LastDB installer did not report the running version".into())
}
