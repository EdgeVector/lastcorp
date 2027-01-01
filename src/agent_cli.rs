//! Acting turns on the AI programs other than Codex: Claude Code, Antigravity and Grok Build.
//!
//! Codex stays in `router.rs`. This module builds the same kind of launch for the others:
//! one turn with no person, the owner's own sign-in, the company tool as the only MCP server
//! of the turn, and the program's own OS sandbox around what the model runs.
//! Each program differs from Codex in ways that matter; they are written where they apply.
//!
//! A limit that cannot be confirmed before the model starts stops the turn. Grok Build
//! cannot keep its sign-in file from the model, so it runs only when the owner gave the
//! agents full access to the computer.
use crate::agent_role::AgentRole;
use crate::live::Step;
use crate::router::OperationalFailure;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use uuid::Uuid;

/// The programs that can take an acting turn, by provider id.
const RUNNERS: &[&str] = &["codex", "claude", "agy", "grok"];

/// How long a program may take to confirm its limits before a turn. The answer normally takes
/// under a second; a busy Mac needs much longer to start a program.
const CONFIRM_LIMIT: Duration = Duration::from_secs(120);

/// The binary that last passed a check whose answer is about the program, not the turn. A
/// changed binary, such as an update, is checked again.
struct Checked(std::sync::Mutex<Option<(PathBuf, std::time::SystemTime)>>);

impl Checked {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    /// The program's file and when it changed. None when that cannot be read, so it is checked.
    fn stamp(bin: &str) -> Option<(PathBuf, std::time::SystemTime)> {
        let file = std::fs::canonicalize(bin).ok()?;
        let changed = std::fs::metadata(&file).and_then(|m| m.modified()).ok()?;
        Some((file, changed))
    }

    fn passed(&self, stamp: &Option<(PathBuf, std::time::SystemTime)>) -> bool {
        stamp.is_some() && *self.0.lock().unwrap_or_else(|e| e.into_inner()) == *stamp
    }

    fn keep(&self, stamp: Option<(PathBuf, std::time::SystemTime)>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = stamp;
    }
}

pub(crate) fn runs_turns(provider: &str) -> bool {
    RUNNERS.contains(&provider)
}

/// Why this program cannot take a turn at the access the owner chose, if it cannot.
pub(crate) fn refuses(provider: &str, full: bool) -> Option<&'static str> {
    (provider == "grok" && !full).then_some(
        "Grok Build cannot keep an agent inside its limits. It runs only when the agents \
have full access to this computer (`lastcorp access full`)",
    )
}

/// The program's name in a message to the owner.
pub(crate) fn name(provider: &str) -> &'static str {
    match provider {
        "claude" => "Claude Code",
        "agy" => "Antigravity",
        "grok" => "Grok Build",
        _ => "Codex",
    }
}

/// Folders of one turn, removed when the turn ends.
pub(crate) struct Scratch(Vec<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        for directory in &self.0 {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

pub(crate) struct Launch {
    pub command: Command,
    /// What the program reads on stdin: the prompt, in the form the program takes.
    pub stdin: Vec<u8>,
    pub _scratch: Scratch,
}

fn failed(message: impl Into<String>) -> OperationalFailure {
    OperationalFailure::runtime("operational_turn_failed", message)
}

fn private_dir(path: &Path) -> Result<(), OperationalFailure> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|_| failed("Cannot create a private folder for the turn"))
}

fn private_file(path: &Path, bytes: &[u8]) -> Result<(), OperationalFailure> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options
        .open(path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|_| failed("Cannot write a private file for the turn"))
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

struct Scope<'a> {
    model: &'a str,
    prompt: &'a str,
    cwd: &'a str,
    /// The owner gave the agents full access to the computer.
    full: bool,
    git_dirs: Vec<String>,
    /// The company tool, when the turn has one: this binary, the run token and the socket.
    bridge: Option<(PathBuf, String, String)>,
    /// LastCorp's own data, which no agent reads.
    data: Option<&'static Path>,
}

const GIT_PROTECTED: &[&str] = &[
    "config",
    "config.worktree",
    "commondir",
    "gitdir",
    "hooks",
    "info",
    "objects/info",
];

impl Scope<'_> {
    /// Git paths the model reads and never writes, as for Codex: the pointer of the workspace
    /// and the parts of a Git directory that decide what Git runs.
    fn git_read_only(&self) -> Vec<String> {
        let mut paths = Vec::new();
        for git_dir in &self.git_dirs {
            for part in GIT_PROTECTED {
                paths.push(text(&Path::new(git_dir).join(part)));
            }
        }
        let pointer = Path::new(self.cwd).join(".git");
        if pointer.is_file() {
            paths.push(text(&pointer));
        } else if pointer.is_dir() {
            for part in GIT_PROTECTED {
                paths.push(text(&pointer.join(part)));
            }
        }
        paths
    }
}

fn value<'a>(extra_env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    extra_env
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

/// The environment of the program itself: the owner's identity and nothing of LastCorp.
fn base(bin: &str, cwd: &str) -> Command {
    let mut command = Command::new(bin);
    command
        .env_clear()
        .current_dir(cwd)
        .env("PATH", crate::router::standard_path_env())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in ["HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

/// Build the launch of one acting turn on `provider`.
pub(crate) async fn launch(
    provider: &str,
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
) -> Result<Launch, OperationalFailure> {
    if execution_role.is_orchestrator() {
        return Err(failed(format!("{} runs worker turns only", name(provider))));
    }
    let bin = crate::router::resolve_binary_path(provider)
        .ok_or_else(|| failed(format!("{} is not installed", name(provider))))?;
    let token = value(extra_env, "LASTCORP_RUN_TOKEN").unwrap_or("");
    let secretary = token.starts_with("secretary-");
    let data = crate::provider_host::private_app_data();
    let owner_full =
        data.is_some_and(|data| crate::access::read(data) == crate::access::Access::Full);
    if let Some(why) = refuses(provider, owner_full) {
        return Err(OperationalFailure::runtime(
            "provider_limits_unconfirmed",
            why,
        ));
    }
    let full = !secretary && owner_full;
    let git_dirs: Vec<String> = value(extra_env, "LASTCORP_GIT_DIRS_JSON")
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| {
            OperationalFailure::runtime("provider_git_scope", "Invalid native Git directory scope")
        })?
        .unwrap_or_default();
    if git_dirs.len() > 8 || git_dirs.iter().any(|dir| !Path::new(dir).is_absolute()) {
        return Err(OperationalFailure::runtime(
            "provider_git_scope",
            "Native Git paths must be absolute, and at most eight",
        ));
    }
    let bridge = if secretary {
        None
    } else {
        let tool = crate::provider_host::scoped_mcp_executable(extra_env)
            .map_err(|message| OperationalFailure::runtime("provider_bridge_tool", message))?;
        let socket = value(extra_env, "LASTCORP_CONTROL_SOCKET").unwrap_or("");
        Some((tool.to_path_buf(), token.to_string(), socket.to_string()))
    };
    let scope = Scope {
        model,
        prompt,
        cwd,
        full,
        git_dirs,
        bridge,
        data,
    };
    match provider {
        "claude" => claude(&bin, &scope).await,
        "agy" => antigravity(&bin, &scope).await,
        "grok" => grok(&bin, &scope).await,
        _ => Err(failed("This program cannot run an acting turn")),
    }
}

// ---------------------------------------------------------------------------------------
// Claude Code
//
// Differences from Codex that decide this launch:
// - Its OS sandbox covers shell commands only. Its file and fetch tools run in the Claude
//   process and are held by permission rules alone. So a limited turn gets the shell, web
//   search and the company tool, and no file or fetch tool: every file and every connection
//   of the model goes through the sandbox.
// - Settings that it cannot read are dropped without an error, the sandbox with them. So a
//   limited turn first asks Claude Code what sandbox it would apply, and starts only when the
//   answer is the one written here.
// - A new shell would read the owner's zsh files and bring their variables in, so the shell
//   is bash.
// ---------------------------------------------------------------------------------------

/// Hosts a limited turn may reach if Claude Code asks for a list. Local addresses are denied
/// in every case.
const CLAUDE_HOSTS: &[&str] = &[
    "github.com",
    "*.github.com",
    "*.githubusercontent.com",
    "crates.io",
    "*.crates.io",
    "registry.npmjs.org",
    "pypi.org",
    "files.pythonhosted.org",
];
const LOCAL_HOSTS: &[&str] = &["localhost", "127.0.0.1", "[::1]", "*.local"];

fn claude_settings(scope: &Scope, temp: &Path) -> Value {
    let mut settings = json!({
        "autoMemoryEnabled": false,
        "disableAllHooks": true,
        "enabledPlugins": {},
        "crossSessionInbound": "refuse",
        "disableClaudeAiConnectors": true,
    });
    if scope.full {
        return settings;
    }
    let mut read = vec![
        "/bin",
        "/sbin",
        "/usr",
        "/System",
        "/Library/Developer/CommandLineTools",
        "/opt/homebrew",
        "/dev",
        "/etc",
        "/var",
        "/private/etc",
        "/private/var/db",
        "/private/var/select",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    read.push(text(temp));
    read.push(scope.cwd.to_string());
    read.extend(scope.git_dirs.iter().cloned());
    let mut deny_read = vec!["/".to_string()];
    let mut deny_write = scope.git_read_only();
    if let Some(data) = scope.data {
        deny_read.push(text(data));
        deny_write.push(text(data));
    }
    settings["permissions"] = json!({
        "defaultMode": "bypassPermissions",
        "blockReadsOutsideWorkingDirectories": true,
    });
    settings["sandbox"] = json!({
        "enabled": true,
        "failIfUnavailable": true,
        "autoAllowBashIfSandboxed": true,
        "allowUnsandboxedCommands": false,
        "excludedCommands": [],
        "filesystem": {
            "denyRead": deny_read,
            "allowRead": read,
            "allowWrite": scope.git_dirs,
            "denyWrite": deny_write,
        },
        "network": {
            "allowedDomains": CLAUDE_HOSTS,
            "deniedDomains": LOCAL_HOSTS,
            "allowLocalBinding": false,
        },
        "credentials": {"envVars": [{"name": "CLAUDE_CODE_OAUTH_TOKEN", "mode": "deny"}]},
    });
    settings
}

async fn claude_base(bin: &str, scope: &Scope<'_>, temp: &Path, settings: &Path) -> Command {
    let mut command = base(bin, scope.cwd);
    command
        .env("CLAUDE_CODE_SHELL", "/bin/bash")
        .env("CLAUDE_CODE_TMPDIR", temp)
        .env("DISABLE_AUTOUPDATER", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
    // The same sign-in that the readiness check found: the owner's own, or the token of
    // the secret provider the owner configured.
    if let Some(token) = crate::router::resolve_claude_oauth_token().await {
        command.env("CLAUDE_CODE_OAUTH_TOKEN", token);
    }
    command
        .args(["-p", "--output-format", "stream-json", "--verbose"])
        .args(["--setting-sources", "", "--settings"])
        .arg(settings)
        .args(["--strict-mcp-config", "--disable-slash-commands"])
        .args(["--no-chrome", "--no-session-persistence"])
        .args(["--permission-mode", "bypassPermissions"]);
    command
}

/// Ask Claude Code which sandbox it would apply with these settings, without a model call.
async fn claude_sandbox_confirmed(mut command: Command) -> Result<(), OperationalFailure> {
    let refuse = |why: &str| {
        OperationalFailure::runtime(
            "provider_limits_unconfirmed",
            format!("Claude Code did not confirm its sandbox ({why}); the turn was not started"),
        )
    };
    command.args(["--input-format", "stream-json", "--tools", ""]);
    let mut child = command.spawn().map_err(|_| refuse("it did not start"))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(refuse("it has no pipes"));
    };
    let ask = json!({"type": "control_request", "request_id": "lastcorp-sandbox",
        "request": {"subtype": "get_sandbox_dialog"}});
    stdin
        .write_all(format!("{ask}\n").as_bytes())
        .await
        .map_err(|_| refuse("it took no question"))?;
    let answer = tokio::time::timeout(CONFIRM_LIMIT, async {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if event["type"] == "control_response"
                && event["response"]["request_id"] == "lastcorp-sandbox"
            {
                return Some(event["response"]["response"].clone());
            }
        }
        None
    })
    .await;
    drop(stdin);
    let _ = child.start_kill();
    let _ = child.wait().await;
    let Ok(Some(answer)) = answer else {
        return Err(refuse("it gave no answer"));
    };
    let lists = |key: &str, wanted: &str| {
        answer["restrictions"][key]
            .as_array()
            .is_some_and(|all| all.iter().any(|entry| entry == wanted))
    };
    if answer["enabled"] != true || answer["unsandboxed_fallback"] != false {
        return Err(refuse("the sandbox is off or can be left"));
    }
    if answer["mode"] != "auto-allow" {
        return Err(refuse("its commands would wait for a person"));
    }
    if !lists("fs_deny_read", "/") || !lists("network_denied_domains", "localhost") {
        return Err(refuse("the limits it reports are not the ones given"));
    }
    Ok(())
}

async fn claude(bin: &str, scope: &Scope<'_>) -> Result<Launch, OperationalFailure> {
    // Claude Code needs a short path here, and the sandboxed shell writes in it.
    let temp = PathBuf::from(format!(
        "/private/tmp/lc-{}",
        &Uuid::new_v4().simple().to_string()[..12]
    ));
    let files = match scope.data {
        Some(data) => data.join("turns").join(Uuid::new_v4().to_string()),
        None => std::env::temp_dir().join(format!("lastcorp-claude-{}", Uuid::new_v4())),
    };
    private_dir(&temp)?;
    let scratch = Scratch(vec![temp.clone(), files.clone()]);
    private_dir(&files)?;
    let settings = files.join("settings.json");
    private_file(
        &settings,
        claude_settings(scope, &temp).to_string().as_bytes(),
    )?;
    if !scope.full {
        claude_sandbox_confirmed(claude_base(bin, scope, &temp, &settings).await).await?;
    }
    let mut command = claude_base(bin, scope, &temp, &settings).await;
    command.args(["--input-format", "text", "--model", scope.model]);
    command.args([
        "--tools",
        if scope.full {
            "Bash,Read,Edit,Write,Glob,Grep,WebSearch,WebFetch"
        } else {
            "Bash,WebSearch"
        },
    ]);
    if let Some((tool, token, socket)) = &scope.bridge {
        let servers = files.join("mcp.json");
        private_file(
            &servers,
            json!({"mcpServers": {"lastcorp": {
                "type": "stdio", "command": tool, "args": ["tool-mcp"],
                "env": {"LASTCORP_RUN_TOKEN": token, "LASTCORP_CONTROL_SOCKET": socket},
            }}})
            .to_string()
            .as_bytes(),
        )?;
        command.arg("--mcp-config").arg(&servers);
    }
    Ok(Launch {
        command,
        stdin: scope.prompt.as_bytes().to_vec(),
        _scratch: scratch,
    })
}

// ---------------------------------------------------------------------------------------
// Antigravity
//
// Differences from Codex that decide this launch:
// - Nothing documented makes it ignore the owner's rules, skills and MCP servers. A private
//   `--gemini_dir` for the turn does, and the sign-in still works because it is in the
//   login keychain. That flag is not documented, so the launch first checks that it holds.
// - Its sandbox opens the temp folder it is given, so the turn gets one of its own.
// - Its shell reaches the network through its own proxy: web addresses only, no local ones.
// - Its file tools are held by rules, not by the sandbox. A read outside the workspace has
//   no rule, and a command can ask to leave the sandbox. Nobody can approve either, so
//   Antigravity ends the turn there and still reports success. No rule turns the request to
//   leave the sandbox into an ordinary refusal, so the agent is told not to make it.
// - Full access is not built for it: the turn is limited whatever the owner chose.
// ---------------------------------------------------------------------------------------

const AGY_AGENT: &str = "---
name: lastcorp-worker
description: An employee of the company. Shell and file tools in its workspace, and the company tool.
tools:
  - run_command
  - read_file
  - write_file
  - edit_file
excludeDefaultComponents: true
mainAgent: true
subagent: false
inheritMcp: true
commandExecutionPolicy: sandbox
---

# System Prompt
You work only inside your workspace. Read and change files there with your tools or with shell commands.
Every command runs in the sandbox. Never set BypassSandbox, and never read or write a file outside your workspace with a file tool: nobody can approve it, and asking ends your turn at once. When something cannot work in the sandbox, leave it out, say so, and do the rest.
";

async fn antigravity(bin: &str, scope: &Scope<'_>) -> Result<Launch, OperationalFailure> {
    // The folder must be outside every place the sandbox opens, so it is in LastCorp's data.
    let data = scope
        .data
        .ok_or_else(|| failed("Antigravity needs LastCorp's private data folder for its turn"))?;
    let run = data.join("turns").join(Uuid::new_v4().to_string());
    let temp = std::env::temp_dir().join(format!("lastcorp-agy-{}", Uuid::new_v4()));
    private_dir(&temp)?;
    let scratch = Scratch(vec![temp.clone(), run.clone()]);
    let config = run.join("config");
    private_dir(&config.join("agents"))?;
    let isolated = || {
        let mut command = base(bin, scope.cwd);
        command
            .env("TMPDIR", &temp)
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1")
            .arg("--use_host_auth")
            .arg(format!("--gemini_dir={}", run.display()));
        command
    };
    // One check for each Antigravity binary: whether it honors the flag is about the program.
    static CHECKED: Checked = Checked::new();
    let stamp = Checked::stamp(bin);
    if !CHECKED.passed(&stamp) {
        // With the private folder honored, Antigravity knows no MCP server yet.
        let mut list = isolated();
        list.args(["mcp", "list"]).stdin(Stdio::null());
        let refuse = |why: &str| OperationalFailure::runtime("provider_limits_unconfirmed", why);
        let Ok(listed) = tokio::time::timeout(CONFIRM_LIMIT, list.output()).await else {
            return Err(refuse(
                "Antigravity did not answer within two minutes; this Mac may be too busy. The turn was not started",
            ));
        };
        let alone = listed.is_ok_and(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("No MCP servers configured")
        });
        if !alone {
            return Err(refuse(
                "Antigravity did not confirm a private configuration for the turn; the turn was not started",
            ));
        }
        CHECKED.keep(stamp);
    }
    private_file(
        &config.join("config.json"),
        br#"{"plugins":{"swarm":{"enabled":false}}}"#,
    )?;
    private_file(
        &config.join("agents/lastcorp-worker.md"),
        AGY_AGENT.as_bytes(),
    )?;
    let mut allow = vec!["read_url(*)".to_string()];
    if let Some((tool, token, socket)) = &scope.bridge {
        private_file(
            &config.join("mcp_config.json"),
            json!({"mcpServers": {"lastcorp": {
                "command": tool, "args": ["tool-mcp"],
                "env": {"LASTCORP_RUN_TOKEN": token, "LASTCORP_CONTROL_SOCKET": socket},
                "enabledTools": ["manage"], "tools": {"manage": {"eager": true}},
            }}})
            .to_string()
            .as_bytes(),
        )?;
        allow.push("mcp(lastcorp/manage)".to_string());
    }
    let mut deny: Vec<String> = ["localhost", "127.0.0.1", "::1", "local"]
        .iter()
        .map(|host| format!("read_url({host})"))
        .collect();
    deny.push("execute_url(*)".to_string());
    deny.push(format!("read_file({})", data.display()));
    deny.extend(
        scope
            .git_read_only()
            .iter()
            .map(|path| format!("write_file({path})")),
    );
    let settings = run.join("settings.json");
    private_file(
        &settings,
        json!({
            "agentMode": "accept-edits",
            "toolPermission": "proceed-in-sandbox",
            "enableTerminalSandbox": true,
            "allowNonWorkspaceAccess": false,
            "artifactReviewPolicy": "always-proceed",
            "permissions": {"allow": allow, "deny": deny},
        })
        .to_string()
        .as_bytes(),
    )?;
    let mut command = isolated();
    command
        .args(["--no-server", "--sandbox", "--mode", "accept-edits"])
        .args(["--agent", "lastcorp-worker", "--settings"])
        .arg(&settings)
        .args(["--disable-slash-commands", "--model", scope.model])
        .args([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ]);
    for git_dir in &scope.git_dirs {
        command.arg("--add-dir").arg(git_dir);
    }
    let line = json!({"event": "user", "message": {"content": scope.prompt}});
    Ok(Launch {
        command,
        stdin: format!("{line}\n").into_bytes(),
        _scratch: scratch,
    })
}

// ---------------------------------------------------------------------------------------
// Grok Build
//
// Differences from Codex that decide this launch:
// - Its sandbox covers the whole program, so the sign-in file must stay readable inside it,
//   and the model's commands can read it. It also cannot hide variables from the model's
//   shell. So an employee runs on it only with full access, where no limit is promised.
// - The secretary only reads and answers: read tools in a sandbox, no shell, no web, no MCP
//   tool. It could read the sign-in file and has no way to send it anywhere.
// - The owner's account can carry hosted connectors (mail, payments). One undocumented switch
//   removes them. The launch asks Grok Build for its list of servers and refuses to start if
//   any is not a local one.
// - Its own folder is private to the turn, so the owner's Grok settings do not load. With
//   the owner's home, plugins and skills that the owner installed for other programs can
//   still load; only an employee with full access meets them.
// ---------------------------------------------------------------------------------------

fn grok_base(bin: &str, scope: &Scope, home: &Path, own: &Path) -> Command {
    let mut command = base(bin, scope.cwd);
    command
        .env("GROK_HOME", own)
        .env("GROK_AUTH_PATH", home.join(".grok/auth.json"))
        .env("GROK_AGENT_HOST_HOSTED_MCP", "0")
        .env("GROK_DISABLE_AUTOUPDATER", "1")
        .env("GROK_MEMORY", "0")
        .env("GROK_SUBAGENTS", "0");
    for program in ["CLAUDE", "CURSOR", "CODEX"] {
        for part in ["SKILLS", "RULES", "AGENTS", "MCPS", "HOOKS", "SESSIONS"] {
            command.env(format!("GROK_{program}_{part}_ENABLED"), "0");
        }
    }
    if scope.full {
        for key in ["SHELL", "SSH_AUTH_SOCK"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    command
}

async fn rpc(
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    id: u64,
    method: &str,
    params: Value,
) -> Option<Value> {
    let ask = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    stdin.write_all(format!("{ask}\n").as_bytes()).await.ok()?;
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(answer) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if answer["id"] == id {
            return answer.get("result").cloned();
        }
    }
    None
}

/// Ask Grok Build which MCP servers a session of this launch would have. No model call.
async fn grok_has_local_servers_only(mut command: Command, cwd: &str) -> bool {
    command.args(["agent", "stdio"]);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return false;
    };
    let mut lines = BufReader::new(stdout).lines();
    let listed = tokio::time::timeout(CONFIRM_LIMIT, async {
        let capabilities = json!({"protocolVersion": 1, "clientCapabilities":
            {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}});
        rpc(&mut stdin, &mut lines, 1, "initialize", capabilities).await?;
        let session = json!({"cwd": cwd, "mcpServers": []});
        let opened = rpc(&mut stdin, &mut lines, 2, "session/new", session).await?;
        let session = opened["sessionId"].as_str()?.to_string();
        // Connectors of the account arrive a few seconds after the session opens.
        tokio::time::sleep(Duration::from_secs(12)).await;
        let list = json!({"sessionId": session});
        rpc(&mut stdin, &mut lines, 3, "_x.ai/mcp/list", list).await
    })
    .await;
    drop(stdin);
    let _ = child.start_kill();
    let _ = child.wait().await;
    let Ok(Some(listed)) = listed else {
        return false;
    };
    listed["result"]["servers"]
        .as_array()
        .is_some_and(|servers| servers.iter().all(|server| server["source"] == "local"))
}

fn toml_text(value: &str) -> String {
    // A JSON string is a valid TOML basic string.
    Value::String(value.to_string()).to_string()
}

async fn grok(bin: &str, scope: &Scope<'_>) -> Result<Launch, OperationalFailure> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| failed("Grok Build needs the owner's home folder for its sign-in"))?;
    // Grok Build puts a socket in this folder, so the path must be short.
    let own = PathBuf::from(format!(
        "/private/tmp/lc-{}",
        &Uuid::new_v4().simple().to_string()[..12]
    ));
    private_dir(&own)?;
    let scratch = Scratch(vec![own.clone()]);
    // One check for each Grok Build binary: the answer is about the program, not the turn.
    static CHECKED: Checked = Checked::new();
    let stamp = Checked::stamp(bin);
    if !CHECKED.passed(&stamp) {
        if !grok_has_local_servers_only(grok_base(bin, scope, &home, &own), scope.cwd).await {
            return Err(OperationalFailure::runtime(
                "provider_limits_unconfirmed",
                "Grok Build did not confirm that the account's hosted connectors are off; the turn was not started",
            ));
        }
        CHECKED.keep(stamp);
    }
    let mut command = grok_base(bin, scope, &home, &own);
    command
        .args(["--output-format", "stream-json", "-m", scope.model])
        .args(["--cwd", scope.cwd, "--always-approve"])
        .args(["--no-subagents", "--no-memory", "--no-plan"]);
    if scope.full {
        if let Some((tool, token, socket)) = &scope.bridge {
            private_file(
                &own.join("config.toml"),
                format!(
                    "[mcp_servers.lastcorp]\ncommand = {}\nargs = [\"tool-mcp\"]\n\
env = {{ LASTCORP_RUN_TOKEN = {}, LASTCORP_CONTROL_SOCKET = {} }}\nstartup_timeout_sec = 20\n",
                    toml_text(&text(tool)),
                    toml_text(token),
                    toml_text(socket)
                )
                .as_bytes(),
            )?;
        }
        command.args(["--sandbox", "off"]);
    } else {
        let grok_home = home.join(".grok");
        let mut deny: Vec<String> = [
            "sessions",
            "memory",
            "mcp_credentials.json",
            "config.toml",
            "logs",
            "auth-xai-subscription-token.json",
        ]
        .iter()
        .map(|part| toml_text(&text(&grok_home.join(part))))
        .collect();
        if let Some(data) = scope.data {
            deny.push(toml_text(&text(data)));
        }
        let read: Vec<String> = [
            "/bin",
            "/usr",
            "/System",
            "/Library/Developer/CommandLineTools",
            "/opt/homebrew",
            "/private/var/select",
        ]
        .iter()
        .map(|path| toml_text(path))
        .chain([toml_text(&text(&grok_home))])
        .collect();
        private_file(
            &own.join("sandbox.toml"),
            format!(
                "[profiles.lastcorp]\nextends = \"minimal\"\nrestrict_network = false\n\
read_only = [{}]\nread_write = [{}, {}]\ndeny = [{}]\n",
                read.join(", "),
                toml_text(&text(&own.join("logs"))),
                toml_text(&text(&home.join(".cursor"))),
                deny.join(", ")
            )
            .as_bytes(),
        )?;
        command
            .args(["--sandbox", "lastcorp", "--tools", "Read,Grep,Glob"])
            .arg("--disable-web-search");
    }
    command.arg("-p");
    Ok(Launch {
        command,
        stdin: scope.prompt.as_bytes().to_vec(),
        _scratch: scratch,
    })
}

// ---------------------------------------------------------------------------------------
// What the programs report while they work
// ---------------------------------------------------------------------------------------

/// Reads one program's event stream: the steps for the owner's page, the final reply, and
/// what the program said about a failure of its own.
pub(crate) struct Reader {
    provider: String,
    /// Steps that have started, so that their end can carry the same words.
    open: HashMap<String, (String, String)>,
    said: HashMap<String, String>,
    pub reply: Option<String>,
    /// Grok Build ends with all its words joined; its reply is the last whole message.
    last: Option<String>,
    pub failure: String,
    /// The program ended the turn at an action it would have to ask a person about. Words
    /// that the agent said before it are in `reply`.
    pub refused: Option<String>,
}

const CUT_SHORT: &str =
    "(The model program stopped this turn here, at an action that nobody can approve: ";

/// The reply of a turn that the program ended at such an action: the agent's words so far,
/// and what happened. Without it, half a sentence looks like a finished turn.
pub(crate) fn cut_short(said: &str, action: &str) -> String {
    format!("{}\n\n{CUT_SHORT}{action}.)", said.trim())
}

/// Whether a reply comes from `cut_short`.
pub(crate) fn was_cut_short(reply: &str) -> bool {
    reply
        .trim_end()
        .rsplit_once("\n\n")
        .is_some_and(|(_, last)| last.starts_with(CUT_SHORT))
}

fn step(id: &str, kind: &str, text: &str, state: &str) -> Step {
    Step {
        id: id.to_string(),
        kind: kind.to_string(),
        text: crate::live::short(text),
        state: state.to_string(),
        at: 0,
    }
}

fn file_name(path: &Value) -> &str {
    path.as_str()
        .and_then(|path| path.rsplit('/').next())
        .unwrap_or("a file")
}

impl Reader {
    pub fn new(provider: &str) -> Self {
        Self {
            provider: provider.to_string(),
            open: HashMap::new(),
            said: HashMap::new(),
            reply: None,
            last: None,
            failure: String::new(),
            refused: None,
        }
    }

    fn fail(&mut self, said: &str) {
        self.failure.extend(said.chars().take(2000));
        self.failure.push('\n');
    }

    fn start(&mut self, id: &str, kind: &str, text: String) -> Option<Step> {
        if text.is_empty() {
            return None;
        }
        self.open
            .insert(id.to_string(), (kind.to_string(), text.clone()));
        Some(step(id, kind, &text, "running"))
    }

    fn end(&mut self, id: &str, failed: bool) -> Option<Step> {
        let (kind, text) = self.open.remove(id)?;
        Some(step(
            id,
            &kind,
            &text,
            if failed { "failed" } else { "done" },
        ))
    }

    pub fn event(&mut self, event: &Value) -> Vec<Step> {
        match self.provider.as_str() {
            "claude" => self.claude(event),
            "agy" => self.antigravity(event).into_iter().collect(),
            "grok" => self.grok(event).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    fn claude(&mut self, event: &Value) -> Vec<Step> {
        let mut steps = Vec::new();
        match event["type"].as_str().unwrap_or("") {
            "assistant" => {
                if let Some(error) = event["error"].as_str() {
                    self.fail(&error.replace('_', " "));
                }
                let message = &event["message"];
                let turn = message["id"].as_str().unwrap_or("");
                for (index, part) in message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    match part["type"].as_str().unwrap_or("") {
                        "text" => {
                            let words = part["text"].as_str().unwrap_or("").trim();
                            if event["error"].is_string() {
                                self.fail(words);
                            } else if !words.is_empty() {
                                steps.push(step(&format!("{turn}-{index}"), "says", words, "done"));
                            }
                        }
                        "tool_use" => {
                            let Some(id) = part["id"].as_str() else {
                                continue;
                            };
                            let input = &part["input"];
                            let tool = part["name"].as_str().unwrap_or("");
                            let (kind, words) = match tool {
                                "Bash" => (
                                    "runs",
                                    crate::live::command(input["command"].as_str().unwrap_or("")),
                                ),
                                "WebSearch" => (
                                    "does",
                                    format!(
                                        "Searches the web: {}",
                                        input["query"].as_str().unwrap_or("")
                                    ),
                                ),
                                "Edit" | "Write" => {
                                    ("does", format!("Edits {}", file_name(&input["file_path"])))
                                }
                                tool if tool.starts_with("mcp__lastcorp__") => {
                                    ("does", crate::live::company_tool(input))
                                }
                                _ => continue,
                            };
                            steps.extend(self.start(id, kind, words));
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                for part in event["message"]["content"].as_array().into_iter().flatten() {
                    if part["type"] == "tool_result" {
                        let id = part["tool_use_id"].as_str().unwrap_or("");
                        steps.extend(self.end(id, part["is_error"] == true));
                    }
                }
            }
            "result" => {
                let said = event["result"].as_str().unwrap_or("").trim();
                if event["is_error"] == false && event["subtype"] == "success" {
                    self.reply = Some(said.to_string());
                } else {
                    self.fail(said);
                    for error in event["errors"].as_array().into_iter().flatten() {
                        self.fail(error.as_str().unwrap_or(""));
                    }
                    if said.is_empty() {
                        self.fail(event["subtype"].as_str().unwrap_or("no result"));
                    }
                }
            }
            _ => {}
        }
        steps
    }

    fn grok(&mut self, event: &Value) -> Option<Step> {
        match event["type"].as_str()? {
            "assistant" => {
                let words: Vec<&str> = event["message"]["content"]
                    .as_array()?
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect();
                let words = words.join("").trim().to_string();
                if words.is_empty() {
                    return None;
                }
                self.last = Some(words.clone());
                let id = format!("a{}", self.said.len());
                self.said.insert(id.clone(), String::new());
                Some(step(&id, "says", &words, "done"))
            }
            "tool_call" => {
                let id = event["call_id"].as_str()?.to_string();
                let call = &event["tool_call"];
                if event["subtype"] != "started" {
                    let result = call
                        .as_object()?
                        .values()
                        .find_map(|tool| tool.get("result"))?;
                    let ok = result.get("success").is_some();
                    return self.end(&id, !ok);
                }
                let (kind, words) = if let Some(shell) = call.get("shellToolCall") {
                    (
                        "runs",
                        crate::live::command(shell["args"]["command"].as_str().unwrap_or("")),
                    )
                } else if call["function"]["name"] == "use_tool" {
                    let arguments: Value =
                        serde_json::from_str(call["function"]["arguments"].as_str()?).ok()?;
                    if arguments["tool_name"] != "lastcorp__manage" {
                        return None;
                    }
                    ("does", crate::live::company_tool(&arguments["tool_input"]))
                } else {
                    return None;
                };
                self.start(&id, kind, words)
            }
            "result" => {
                if event["is_error"] == false && event["subtype"] == "success" {
                    self.reply = Some(self.last.take().unwrap_or_default());
                } else {
                    self.fail(event["result"].as_str().unwrap_or(""));
                    self.fail(event["subtype"].as_str().unwrap_or("no result"));
                }
                None
            }
            _ => None,
        }
    }

    fn antigravity(&mut self, event: &Value) -> Option<Step> {
        match event["event"].as_str()? {
            "step_update" => {
                let update = &event["step_update"];
                let id = format!("s{}", update["step_index"].as_u64()?);
                let state = update["state"].as_str().unwrap_or("");
                match update["step_type"].as_str()? {
                    "agent_response" => {
                        let words = self.said.entry(id.clone()).or_default();
                        words.push_str(update["text_delta"].as_str().unwrap_or(""));
                        let words = words.trim().to_string();
                        if words.is_empty() {
                            return None;
                        }
                        let state = if state == "ACTIVE" { "running" } else { "done" };
                        Some(step(&id, "says", &words, state))
                    }
                    "tool" => {
                        if state != "ACTIVE" {
                            return self.end(&id, state == "ERROR");
                        }
                        let input = &update["tool_info"]["parameters"];
                        let (kind, words) = match update["tool_name"].as_str()? {
                            "run_command" => (
                                "runs",
                                crate::live::command(input["CommandLine"].as_str().unwrap_or("")),
                            ),
                            "write_file" | "edit_file" => {
                                ("does", format!("Edits {}", file_name(&input["Path"])))
                            }
                            "mcp_lastcorp_manage" => ("does", crate::live::company_tool(input)),
                            _ => return None,
                        };
                        self.start(&id, kind, words)
                    }
                    _ => None,
                }
            }
            "result" => {
                let result = &event["result"];
                let said = result["response"].as_str().unwrap_or("").trim();
                let done = result["status"] == "SUCCESS";
                // Antigravity cancelled the turn at an action it would have to ask about. An
                // action that a rule refuses is not listed here, and the turn goes on after it.
                self.refused = result["denied_actions"][0]["action"]
                    .as_str()
                    .map(|action| action.chars().take(80).collect());
                if said.is_empty() && self.refused.is_some() {
                    // No reply: the caller reports the action.
                } else if done {
                    self.reply = Some(said.to_string());
                } else {
                    // The program's own failure says more about it than the action.
                    self.refused = None;
                    self.fail(result["error"].as_str().unwrap_or("no reply"));
                    self.fail(result["status"].as_str().unwrap_or(""));
                }
                None
            }
            _ => None,
        }
    }
}
