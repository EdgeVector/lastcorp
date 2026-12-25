//! Running an installer that its publisher serves as a shell script.
//!
//! This program holds no download or verification code for LastDB. It fetches the installer
//! from lastdb.com and runs it. The installer downloads the current stable release, checks its
//! hashes, its Apple Developer ID signature and its notarization, and runs `lastdb setup`.
//! `ai.rs` runs OpenAI's installer for Codex the same way.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use crate::lastdb;

const INSTALLER_URL: &str = "https://lastdb.com/install.sh";
const MAX_INSTALLER_BYTES: u64 = 262_144;
/// The PATH of a program started from the Finder. The installer finds no Homebrew on it, so it
/// installs LastDB the same way on every Mac and leaves the owner's Homebrew alone.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
const MESSAGE_CHARS: usize = 160;

/// Read an installer script over HTTPS. `what` names it in an error.
pub fn fetch(url: &str, what: &str) -> Result<Vec<u8>, String> {
    let reply = ureq::AgentBuilder::new()
        .https_only(true)
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .build()
        .get(url)
        .call()
        .map_err(|e| format!("could not read {url}: {e}"))?;
    let mut script = Vec::new();
    reply
        .into_reader()
        .take(MAX_INSTALLER_BYTES + 1)
        .read_to_end(&mut script)
        .map_err(|e| format!("could not read {url}: {e}"))?;
    // A shell script and nothing else: an error page or a redirect to a web page is refused.
    let shell = [&b"#!/bin/sh\n"[..], b"#!/bin/bash\n"]
        .iter()
        .any(|start| script.starts_with(start));
    if script.len() as u64 > MAX_INSTALLER_BYTES || !shell {
        return Err(format!("{url} did not return {what}"));
    }
    Ok(script)
}

/// How a script ended, what it wrote to stdout, and the last lines it wrote to stderr.
pub struct Run {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub tail: String,
}

/// Run a script with `/bin/sh`, with no terminal. Each line it writes to stderr goes to
/// `progress`.
pub fn run(
    script: Vec<u8>,
    env: &[(&str, &str)],
    path: OsString,
    progress: &dyn Fn(&str),
) -> Result<Run, String> {
    let mut child = Command::new("/bin/bash")
        .arg("-s")
        .env("PATH", path)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start the installer: {e}"))?;
    let (Some(mut stdin), Some(mut stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("could not reach the installer".into());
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
    Ok(Run {
        status,
        stdout: collect.join().unwrap_or_default(),
        tail: tail.join("\n"),
    })
}

/// Install LastDB and start it. Returns the version that is running afterwards.
///
/// The installer writes one JSON object from `lastdb setup` to stdout and what it is doing to
/// stderr.
pub fn install(progress: &dyn Fn(&str)) -> Result<String, String> {
    progress("Fetching the LastDB installer");
    let script = fetch(INSTALLER_URL, "the LastDB installer")?;
    let run = run(script, &[], OsString::from(SYSTEM_PATH), progress)?;
    let reply = lastdb::setup_reply(run.status, &run.stdout, &run.tail)?;
    reply
        .pointer("/database/build")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| "the LastDB installer did not report the running version".into())
}
