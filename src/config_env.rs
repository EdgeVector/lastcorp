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

/// Resolves a local git checkout directory for `<org>/<slug>` or `<slug>`.
pub fn find_local_repo_checkout(org: Option<&str>, slug: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(ws) = env::var("LASTCORP_WORKSPACE") {
        let ws_path = PathBuf::from(ws.trim());
        candidates.push(ws_path.join(slug));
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
    }
    candidates.push(code_root.join(slug));

    candidates.into_iter().find(|p| p.exists())
}
