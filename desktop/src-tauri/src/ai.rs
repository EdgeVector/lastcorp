//! The AI program that does an employee's work, and the owner's sign-in to it.
//!
//! LastCorp runs every turn of an employee with Codex, OpenAI's program, under the owner's
//! ChatGPT account (`dispatch_operational` in `src/router.rs` of this repository). Without
//! Codex, or without a sign-in, the company shows on the page and nobody in it can work.
//!
//! This program holds no sign-in code. It runs OpenAI's own installer when the Mac has no
//! Codex, and then Codex's own `login`, which opens ChatGPT's sign-in page in the browser and
//! keeps what it gets in Codex's own files. This program never sees a password or a token.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::installer;
use crate::lastdb;

const CODEX: &str = "codex";
/// OpenAI publishes its installer with every Codex release.
const INSTALLER_URL: &str = "https://github.com/openai/codex/releases/latest/download/install.sh";
/// What a Codex that OpenAI built must meet: Apple's Developer ID chain and OpenAI's team.
const OPENAI_REQUIREMENT: &str = "=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"2DC432GLL2\"";

/// Codex, in the order in which LastCorp looks for it (`resolve_binary_path` in
/// `src/router.rs`), so that the sign-in goes to the program that will run the turns.
pub fn find() -> Option<PathBuf> {
    let mut places = vec![PathBuf::from("/opt/homebrew/bin").join(CODEX)];
    if let Some(home) = std::env::var_os("HOME") {
        places.push(PathBuf::from(home).join(".local/bin").join(CODEX));
    }
    places
        .into_iter()
        .find(|file| file.is_file())
        .or_else(|| lastdb::find_tool(CODEX))
}

/// Whether Codex has a sign-in. `codex login status` reads Codex's own files and calls nobody.
pub fn signed_in(codex: &Path) -> bool {
    let Ok(out) = lastdb::command(codex).args(["login", "status"]).output() else {
        return false;
    };
    let said = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_ascii_lowercase();
    out.status.success() && said.contains("logged in") && !said.contains("not logged in")
}

fn built_by_openai(codex: &Path) -> bool {
    let Ok(file) = codex.canonicalize() else {
        return false;
    };
    Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(format!("-R{OPENAI_REQUIREMENT}"))
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Install Codex with OpenAI's installer and return where it is.
///
/// The installer downloads the newest release, checks it against the checksum OpenAI
/// published, and links it in `~/.local/bin`. That folder is on the PATH it is given, so it
/// edits no shell file, and it asks nothing. Before this program uses the result, it checks
/// that the file carries OpenAI's Developer ID signature.
pub fn install(progress: &dyn Fn(&str)) -> Result<PathBuf, String> {
    progress("Fetching OpenAI's installer for Codex");
    let script = installer::fetch(INSTALLER_URL, "OpenAI's installer for Codex")?;
    let run = installer::run(
        script,
        &[("CODEX_NON_INTERACTIVE", "1")],
        lastdb::tool_path(),
        &|line| progress(line.trim_start_matches("==> ")),
    )?;
    if !run.status.success() {
        return Err(format!(
            "OpenAI's installer for Codex failed ({}).\n{}",
            run.status, run.tail
        ));
    }
    let codex = find().ok_or("OpenAI's installer finished, and this Mac still has no Codex")?;
    if !built_by_openai(&codex) {
        return Err(format!(
            "{} is not signed by OpenAI, so LastCorp does not use it",
            codex.display()
        ));
    }
    Ok(codex)
}

/// Start Codex's own sign-in. It opens ChatGPT's page in the browser and ends by itself when
/// the owner has signed in. What it prints goes to `log`.
pub fn start_login(codex: &Path, log: &Path) -> Result<Child, String> {
    let out = File::create(log).map_err(|e| format!("cannot write {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    lastdb::command(codex)
        .arg("login")
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .map_err(|e| format!("could not start Codex's sign-in: {e}"))
}
