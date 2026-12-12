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
