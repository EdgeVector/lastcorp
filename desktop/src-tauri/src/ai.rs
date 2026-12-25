//! The AI programs that do an employee's work, and the owner's sign-in to one of them.
//!
//! LastCorp runs every turn of an employee with one of four programs, under the owner's own
//! account with its maker: Codex, Claude Code, Antigravity or Grok Build (`src/agent_cli.rs`
//! and `dispatch_operational` in `src/router.rs` of this repository). It takes the first
//! one that is signed in. Without a program, or without a sign-in, the company shows on the
//! page and nobody in it can work. A LastCorp before 0.14.0 runs turns with Codex only.
//!
//! This program holds no sign-in code. It runs the maker's own installer when the Mac does
//! not have the program, and then the program's own sign-in command, which opens the maker's
//! page in the browser and keeps what it gets in the program's own place. This program never
//! sees a password or a token.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::installer;
use crate::lastdb;

/// How a program says that it has a sign-in. None of these commands calls a model.
enum SignedIn {
    /// It ends well and prints the first text, and not the second.
    Says(&'static str, &'static str),
    /// It prints JSON in which this key is `true`.
    Json(&'static str),
    /// It ends well.
    EndsWell,
}

pub struct Program {
    /// LastCorp's name for it, and the name on its button in the page.
    pub id: &'static str,
    pub name: &'static str,
    pub maker: &'static str,
    /// The account the owner signs in to.
    pub account: &'static str,
    file: &'static str,
    /// Where LastCorp looks for it, in its order (`resolve_binary_path` in `src/router.rs`),
    /// so that the sign-in goes to the program that will run the turns. `~/` is the home.
    places: &'static [&'static str],
    /// The maker's own installer.
    installer: &'static str,
    installer_env: &'static [(&'static str, &'static str)],
    /// The maker's Apple developer team.
    team: &'static str,
    status: &'static [&'static str],
    signed_in: SignedIn,
    login: &'static [&'static str],
}

/// An installer may add lines to the startup file of the shell it finds in SHELL. Each of
/// these puts the program in `~/.local/bin`, which is on the PATH, so those lines are not
/// needed. With no shell it knows, xAI's installer leaves the owner's files alone.
/// Google's still adds one PATH line, to `~/.bash_profile`: it ends with `agy install`, and
/// the installer passes no way to skip that.
const NO_SHELL: &[(&str, &str)] = &[("SHELL", "/bin/sh")];

pub const PROGRAMS: &[Program] = &[
    Program {
        id: "codex",
        name: "Codex",
        maker: "OpenAI",
        account: "ChatGPT",
        file: "codex",
        places: &["/opt/homebrew/bin", "~/.local/bin"],
        installer: "https://github.com/openai/codex/releases/latest/download/install.sh",
        installer_env: &[("CODEX_NON_INTERACTIVE", "1")],
        team: "2DC432GLL2",
        status: &["login", "status"],
        signed_in: SignedIn::Says("logged in", "not logged in"),
        login: &["login"],
    },
    Program {
        id: "claude",
        name: "Claude Code",
        maker: "Anthropic",
        account: "Claude",
        file: "claude",
        places: &["~/.local/bin", "/opt/homebrew/bin"],
        installer: "https://claude.ai/install.sh",
        installer_env: NO_SHELL,
        team: "Q6L2SF6YDW",
        status: &["auth", "status"],
        signed_in: SignedIn::Json("loggedIn"),
        login: &["auth", "login"],
    },
    Program {
        id: "agy",
        name: "Antigravity",
        maker: "Google",
        account: "Google",
        file: "agy",
        places: &[
            "~/.local/bin",
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "~/.antigravity/antigravity/bin",
        ],
        installer: "https://antigravity.google/cli/install.sh",
        installer_env: NO_SHELL,
        team: "EQHXZ8M8AV",
        status: &["login", "--status"],
        signed_in: SignedIn::EndsWell,
        login: &["login"],
    },
    Program {
        id: "grok",
        name: "Grok Build",
        maker: "xAI",
        account: "Grok",
        file: "grok",
        places: &["~/.local/bin", "~/.grok/bin", "/opt/homebrew/bin"],
        installer: "https://x.ai/cli/install.sh",
        installer_env: NO_SHELL,
        team: "5Y6N3AJ54S",
        status: &["whoami", "--format", "json"],
        signed_in: SignedIn::Json("isAuthenticated"),
        login: &["login"],
    },
];

pub fn program(id: &str) -> Option<&'static Program> {
    PROGRAMS.iter().find(|program| program.id == id)
}

/// The programs that the installed LastCorp can run turns with.
pub fn offered(lastcorp: Option<(u64, u64, u64)>) -> Vec<&'static Program> {
    let all = lastcorp.is_some_and(|version| version >= (0, 14, 0));
    PROGRAMS
        .iter()
        .filter(|program| all || program.id == "codex")
        .collect()
}

impl Program {
    pub fn find(&self) -> Option<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.places
            .iter()
            .filter_map(|place| match place.strip_prefix("~/") {
                Some(rest) => home.as_ref().map(|home| home.join(rest)),
                None => Some(PathBuf::from(place)),
            })
            .map(|folder| folder.join(self.file))
            .find(|file| file.is_file())
            .or_else(|| lastdb::find_tool(self.file))
    }

    /// Whether the program at `file` has a sign-in.
    pub fn signed_in(&self, file: &Path) -> bool {
        let Ok(out) = lastdb::command(file)
            .args(self.status)
            .stdin(Stdio::null())
            .output()
        else {
            return false;
        };
        match self.signed_in {
            SignedIn::Says(yes, no) => {
                let said = format!(
                    "{} {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
                .to_ascii_lowercase();
                out.status.success() && said.contains(yes) && !said.contains(no)
            }
            SignedIn::Json(key) => serde_json::from_slice::<serde_json::Value>(&out.stdout)
                .is_ok_and(|said| said[key] == true),
            SignedIn::EndsWell => out.status.success(),
        }
    }

    /// Apple's Developer ID chain, and the maker's team.
    fn built_by_its_maker(&self, file: &Path) -> bool {
        let Ok(file) = file.canonicalize() else {
            return false;
        };
        let requirement = format!(
            "=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"{}\"",
            self.team
        );
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(format!("-R{requirement}"))
            .arg(&file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Install the program with its maker's installer and return where it is.
    ///
    /// The installer is the one the maker tells people to run. It gets a PATH that holds
    /// `~/.local/bin`, and no terminal to ask in. Before this program uses the result, it
    /// checks that the file carries the maker's Developer ID signature.
    pub fn install(&self, progress: &dyn Fn(&str)) -> Result<PathBuf, String> {
        let what = format!("{}'s installer for {}", self.maker, self.name);
        progress(&format!("Fetching {what}"));
        let script = installer::fetch(self.installer, &what)?;
        let run = installer::run(script, self.installer_env, lastdb::tool_path(), &|line| {
            progress(line.trim_start_matches("==> "))
        })?;
        if !run.status.success() {
            return Err(format!("{what} failed ({}).\n{}", run.status, run.tail));
        }
        let file = self.find().ok_or(format!(
            "{what} finished, and this Mac still has no {}",
            self.name
        ))?;
        if !self.built_by_its_maker(&file) {
            return Err(format!(
                "{} is not signed by {}, so LastCorp does not use it",
                file.display(),
                self.maker
            ));
        }
        Ok(file)
    }

    /// Start the program's own sign-in. It opens the maker's page in the browser and ends by
    /// itself when the owner has signed in. What it prints goes to `log`.
    pub fn start_login(&self, file: &Path, log: &Path) -> Result<Child, String> {
        let out = File::create(log).map_err(|e| format!("cannot write {}: {e}", log.display()))?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        lastdb::command(file)
            .args(self.login)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .map_err(|e| format!("could not start the sign-in of {}: {e}", self.name))
    }
}

/// Whether one of these programs is on this Mac with a sign-in.
pub fn any_signed_in(programs: &[&'static Program]) -> bool {
    programs
        .iter()
        .any(|program| program.find().is_some_and(|file| program.signed_in(&file)))
}
