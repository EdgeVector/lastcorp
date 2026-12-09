use std::env;
use std::path::{Path, PathBuf};

pub fn home_dir() -> String {
    env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string())
}

/// Resolves the installed or checkout source root of `lastcorp` at runtime
/// without baking build-machine paths into the binary.
pub fn app_source_root() -> PathBuf {
    if let Ok(explicit) = env::var("LASTCORP_ROOT") {
        let p = PathBuf::from(explicit.trim());
        if p.exists() {
            return p;
        }
    }
    if let Ok(exe) = env::current_exe() {
        let mut cur: Option<&Path> = exe.parent();
        for _ in 0..4 {
            let Some(dir) = cur else { break };
            if dir.join("lastdb-app.json").exists()
                || dir.join("scripts/dogfood_probe.mjs").exists()
                || dir.join("Cargo.toml").exists()
            {
                return dir.to_path_buf();
            }
            cur = dir.parent();
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn safe_repo_dir_name(slug: &str) -> String {
    if let Some(rest) = slug.strip_prefix('.') {
        format!("dot-{}", rest)
    } else {
        slug.to_string()
    }
}

fn is_git_or_portal_checkout(path: &Path) -> bool {
    path.exists() && (path.join(".git").exists() || path.join("bin/wt").exists())
}

/// Canonical destination for auto-cloning `<org>/<slug>` when no local checkout exists yet.
pub fn auto_clone_dest(org: &str, slug: &str) -> PathBuf {
    PathBuf::from(format!(
        "{}/.cache/lastcorp-repos/{}/{}",
        home_dir(),
        org.trim().to_ascii_lowercase(),
        safe_repo_dir_name(slug.trim())
    ))
}

/// Resolves a local git checkout directory for `<org>/<slug>` or `<slug>`.
pub fn find_local_repo_checkout(org: Option<&str>, slug: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(ws) = env::var("LASTCORP_WORKSPACE") {
        let ws_path = PathBuf::from(ws.trim());
        candidates.push(ws_path.join(slug));
        candidates.push(ws_path.join(safe_repo_dir_name(slug)));
        if let Some(o) = org {
            candidates.push(ws_path.join(o.to_ascii_lowercase()).join(slug));
        }
    }
    if let Ok(cwd) = env::current_dir() {
        if cwd.file_name().and_then(|n| n.to_str()) == Some(slug) {
            candidates.push(cwd.clone());
        }
        candidates.push(cwd.join(slug));
    }
    let code_root = PathBuf::from(format!("{}/code", home_dir()));
    if let Some(o) = org {
        candidates.push(code_root.join(o.to_ascii_lowercase()).join(slug));
        candidates.push(code_root.join(o).join(slug));
        candidates.push(auto_clone_dest(o, slug));
    }
    candidates.push(code_root.join(slug));

    candidates
        .into_iter()
        .find(|p| is_git_or_portal_checkout(p))
}

/// Where the LastDB app registry keeps installed app versions. Installed source is published,
/// verified code: nothing may run `git` writes or a build there.
pub fn lastdb_apps_root() -> PathBuf {
    if let Ok(explicit) = env::var("LASTDB_APPS_ROOT") {
        let p = PathBuf::from(explicit.trim());
        if !explicit.trim().is_empty() {
            return p;
        }
    }
    if let Ok(xdg_data) = env::var("XDG_DATA_HOME") {
        let t = xdg_data.trim();
        if !t.is_empty() {
            return PathBuf::from(format!("{}/lastdb-apps", t.trim_end_matches('/')));
        }
    }
    PathBuf::from(format!("{}/.local/share/lastdb-apps", home_dir()))
}

/// Directory holding temporary isolated worktrees created during autonomous coding or PR repair.
pub fn worktree_root() -> PathBuf {
    if let Ok(explicit) = env::var("LASTCORP_WORKTREE_ROOT") {
        let t = explicit.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    if let Ok(xdg_state) = env::var("XDG_STATE_HOME") {
        let t = xdg_state.trim();
        if !t.is_empty() {
            return PathBuf::from(format!("{}/lastcorp/worktrees", t.trim_end_matches('/')));
        }
    }
    PathBuf::from(format!("{}/.local/state/lastcorp/worktrees", home_dir()))
}

/// Directory for out-of-Git generated logs, receipts, and runtime artifacts.
pub fn artifacts_root() -> PathBuf {
    if let Ok(explicit) =
        env::var("LASTCORP_ARTIFACTS_ROOT").or_else(|_| env::var("LAST_STACK_EVIDENCE_ROOT"))
    {
        let t = explicit.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    if let Ok(xdg_state) = env::var("XDG_STATE_HOME") {
        let t = xdg_state.trim();
        if !t.is_empty() {
            return PathBuf::from(format!("{}/lastcorp/artifacts", t.trim_end_matches('/')));
        }
    }
    PathBuf::from(format!("{}/.local/state/lastcorp/artifacts", home_dir()))
}

/// Returns `true` if `path` lies inside our configured worktree root or is a valid isolated git
/// worktree directory (linked `.git` file under a `worktrees/` parent) outside any install tree.
pub fn is_managed_worktree_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains("..") || install_tree_containing(path).is_some() {
        return false;
    }
    let wt_dir = resolved_path(&worktree_root());
    let candidate = resolved_path(path);
    if candidate.starts_with(&wt_dir) && candidate != wt_dir {
        return true;
    }
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("worktrees")
        && path.join(".git").is_file()
}

/// Resolve `path` even when it does not exist yet: canonicalize the nearest existing ancestor
/// and append the rest, so `/var` vs `/private/var` and symlinks cannot hide an install path.
fn resolved_path(path: &Path) -> PathBuf {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.file_name().map(|n| n.to_os_string()), cur.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                cur = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Install root of the running executable: the nearest ancestor (at most 4 levels) holding
/// `lastdb-app.json`. For the registry install this is `.../versions/<commit>-<n>/source`.
fn running_install_root() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?.canonicalize().ok()?;
    let mut cur = exe.parent();
    for _ in 0..4 {
        let dir = cur?;
        if dir.join("lastdb-app.json").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

/// The install tree `path` lies in (the registry apps directory, or the running executable's
/// own install root), if any.
pub fn install_tree_containing(path: &Path) -> Option<PathBuf> {
    let p = resolved_path(path);
    let apps = resolved_path(&lastdb_apps_root());
    if p.starts_with(&apps) {
        return Some(apps);
    }
    if let Some(root) = running_install_root() {
        if p.starts_with(&root) {
            return Some(root);
        }
    }
    None
}

/// Hard refusal: `action` would write to (git write command or build in) an installed copy of
/// the app. Self-improvement ships only as a pull request from a separate checkout.
pub fn refuse_install_tree(path: &Path, action: &str) -> Result<(), String> {
    match install_tree_containing(path) {
        None => Ok(()),
        Some(root) => Err(format!(
            "refused: `{}` in `{}` is inside the installed app tree `{}`. The installed copy is published, verified code; \
             lastcorp never runs git writes or builds there. Self-improvement works only in a separate checkout under \
             `{}` and ships as a pull request; a new version reaches this machine only by publish and install.",
            action,
            path.display(),
            root.display(),
            worktree_root().display()
        )),
    }
}

/// `app_source_root()` is the installed source. Self-improvement must never use it as an edit
/// target; the checkout it edits is `self_repo_clone_dir()`.
pub fn self_repo_org() -> String {
    crate::registry_catalog::self_repo_org()
}

/// Base clone of this repository that self-improvement worktrees hang off. Never the
/// installed tree and never the owner's portal checkout.
pub fn self_repo_clone_dir() -> PathBuf {
    auto_clone_dest(&self_repo_org(), &crate::registry_catalog::self_repo_slug())
}

/// Returns a writable `XDG_STATE_HOME` directory for `lastdb` CLI subprocesses so registry
/// cache writes stay inside the Seatbelt-allowed app data directory (or temp fallback).
pub fn lastdb_cli_xdg_state_home() -> PathBuf {
    let dir = env::var("LASTDB_APP_DATA_DIR")
        .or_else(|_| env::var("LASTDB_APP_DATA"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(s).join("xdg-state"))
        .unwrap_or_else(|| env::temp_dir().join("lastcorp-xdg-state"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Configures environment variables for spawning a `lastdb` CLI subprocess.
/// Clears socket/capability overrides when `clear_sock` is true and points `XDG_STATE_HOME`
/// to a Seatbelt-writable directory so `lastdb app list` can write its registry cache.
pub fn configure_lastdb_subprocess_env(cmd: &mut tokio::process::Command, clear_sock: bool) {
    if clear_sock {
        cmd.env_remove("LASTDB_SOCKET_PATH")
            .env_remove("FOLDDB_SOCKET_PATH")
            .env_remove("LASTDB_SOCKET")
            .env_remove("LASTDB_APP_CAPABILITY_ID");
    }
    cmd.env("XDG_STATE_HOME", lastdb_cli_xdg_state_home());
}

/// True when `lastcorp` is executing inside LastDB's per-app macOS Seatbelt sandbox.
pub fn in_app_sandbox() -> bool {
    env::var("LASTDB_IN_APP_SANDBOX").ok().as_deref() == Some("1")
}

/// Configures GitHub CLI and Git smart HTTP credentials for subprocesses.
///
/// Outside `LASTDB_IN_APP_SANDBOX=1`, `scrub_when_unsandboxed` clears ambient `GH_TOKEN` /
/// `GITHUB_TOKEN` so `gh` and `git` read the operator's macOS Keychain directly.
/// Inside `LASTDB_IN_APP_SANDBOX=1`, `~/Library/Keychains` and `~/.ssh` are denied by Seatbelt,
/// so supervisor-injected `GH_TOKEN` / `GITHUB_TOKEN` MUST be preserved and wired into
/// Keychain-free `gh auth git-credential` for Git smart HTTP.
pub fn configure_github_subprocess_env(
    cmd: &mut tokio::process::Command,
    scrub_when_unsandboxed: bool,
) {
    if in_app_sandbox() {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        let has_token = env::var("GH_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                env::var("GITHUB_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .is_some();
        if has_token {
            cmd.env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "credential.helper")
                .env("GIT_CONFIG_VALUE_0", "")
                .env("GIT_CONFIG_KEY_1", "credential.https://github.com.helper")
                .env("GIT_CONFIG_VALUE_1", "!gh auth git-credential");
        }
    } else if scrub_when_unsandboxed {
        cmd.env_remove("GH_TOKEN");
        cmd.env_remove("GITHUB_TOKEN");
    }
}
