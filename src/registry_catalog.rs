//! Dynamic runtime discovery of `lastcorp` self identity, installed LastDB App Registry
//! receipts, local runtime topology, active workspace repositories, and excluded/retired targets.
//!
//! Zero other LastDB app names or sibling repositories are hardcoded here; all sibling apps and
//! repositories are discovered dynamically at runtime from App Registry receipts (`$LASTDB_APPS_ROOT`),
//! `lastdb-app.json`, optional `$LASTCORP_TOPOLOGY_FILE` / `~/.config/lastcorp/topology.json`,
//! optional `unified-failure-review.toml`, active workspace checkouts, and `AgentState` records.

use crate::lastdb::StoredRecord;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};

const SELF_MANIFEST_FALLBACK: &str = include_str!("../lastdb-app.json");

#[derive(Debug, Clone)]
pub struct InstalledRegistryApp {
    pub app_id: String,
    pub repo: String,
    pub channel: String,
    pub index: String,
    pub inactive: bool,
    pub cli_commands: Vec<String>,
    pub probe_argvs: Vec<Vec<String>>,
    pub schemas: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LocalTopologyConfig {
    pub web_urls: Vec<String>,
    pub upstream_repos: Vec<String>,
    pub downstream_repos: Vec<String>,
    pub monorepo_repos: Vec<String>,
    pub audit_repos: Vec<String>,
    pub deploy_repos: Vec<String>,
    pub registry_repos: Vec<String>,
    pub excluded_apps: Vec<String>,
    pub excluded_repos: Vec<String>,
    pub excluded_components: Vec<String>,
    pub local_service_probes: HashMap<String, String>,
    pub repo_guardian_routes: HashMap<String, String>,
    pub oauth_token_cmd: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UfrRepoEntry {
    pub repo: String,
    pub key_workflows: Vec<String>,
    pub priority: String,
    pub web_urls: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FailureReviewInventory {
    pub present: bool,
    pub excluded_repos: HashSet<String>,
    pub excluded_repo_slugs: HashSet<String>,
    pub retired_system_slugs: HashSet<String>,
    pub excluded_app_ids: HashSet<String>,
    pub command_restricted_apps: HashSet<String>,
    pub active_repos: Vec<UfrRepoEntry>,
    pub local_service_probes: HashMap<String, String>,
    pub web_url_repos: Vec<(String, String)>,
}

pub fn self_app_id() -> &'static str {
    "lastcorp"
}

fn is_valid_gh_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Parses `<owner>/<repo>` from a GitHub HTTPS/SSH URL or canonical `owner/repo` string.
pub fn parse_github_repo_from_source(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let path_part = if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("ssh://git@github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest
    } else if !trimmed.contains("://") && !trimmed.contains(':') {
        trimmed
    } else {
        return None;
    };
    let clean = path_part.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = clean.split_once('/')?;
    let repo = repo.trim_end_matches('/');
    if repo.contains('/') || !is_valid_gh_token(owner) || !is_valid_gh_token(repo) {
        return None;
    }
    Some(format!("{}/{}", owner, repo))
}

fn self_manifest_value() -> Value {
    let candidates = [
        crate::config_env::app_source_root().join("lastdb-app.json"),
        crate::config_env::lastdb_apps_root()
            .join(self_app_id())
            .join("current/source/lastdb-app.json"),
    ];
    for p in candidates {
        if let Ok(raw) = std::fs::read_to_string(&p) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                return val;
            }
        }
    }
    serde_json::from_str::<Value>(SELF_MANIFEST_FALLBACK).unwrap_or(Value::Null)
}

pub fn self_declared_dependencies() -> Vec<String> {
    let val = self_manifest_value();
    let Some(obj) = val.get("dependencies").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut deps: Vec<String> = obj.keys().map(|k| k.trim().to_string()).collect();
    deps.sort();
    deps
}

pub fn is_declared_dependency(app_id: &str) -> bool {
    let needle = app_id.trim();
    if needle.is_empty() {
        return false;
    }
    self_declared_dependencies()
        .iter()
        .any(|dep| dep.eq_ignore_ascii_case(needle))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn default_lastdb_apps_root() -> PathBuf {
    if let Ok(xdg_data) = env::var("XDG_DATA_HOME") {
        let t = xdg_data.trim();
        if !t.is_empty() {
            return PathBuf::from(format!("{}/lastdb-apps", t.trim_end_matches('/')));
        }
    }
    PathBuf::from(format!(
        "{}/.local/share/lastdb-apps",
        crate::config_env::home_dir()
    ))
}

fn same_directory_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn find_executable_on_path(cmd_name: &str, include_user_local_bin: bool) -> Option<String> {
    let trimmed = cmd_name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    let home = crate::config_env::home_dir();
    if include_user_local_bin {
        dirs.push(PathBuf::from(format!("{}/.local/bin", home)));
    }
    dirs.push(PathBuf::from(format!("{}/.bun/bin", home)));
    if let Ok(path_var) = env::var("PATH") {
        dirs.extend(env::split_paths(&path_var));
    }
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        dirs.push(PathBuf::from(extra));
    }
    for dir in dirs {
        let cand = dir.join(trimmed);
        if is_executable_file(&cand) {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    None
}

fn receipt_has_defect_schemas(receipt: &Value, manifest: Option<&Value>) -> bool {
    for ptr in ["/listing/access/read", "/listing/access/write"] {
        if let Some(obj) = receipt.pointer(ptr).and_then(Value::as_object) {
            if obj.keys().any(|k| {
                let lower = k.to_ascii_lowercase();
                lower.ends_with("/defect") || lower.ends_with("/sighting")
            }) {
                return true;
            }
        }
    }
    if let Some(schemas) = manifest
        .and_then(|m| m.get("schemas"))
        .and_then(Value::as_array)
    {
        if schemas.iter().any(|s| {
            s.get("name").and_then(Value::as_str).is_some_and(|n| {
                n.eq_ignore_ascii_case("Defect") || n.eq_ignore_ascii_case("Sighting")
            })
        }) {
            return true;
        }
    }
    false
}

fn receipt_has_project_register_schemas(receipt: &Value, manifest: Option<&Value>) -> bool {
    for ptr in ["/listing/access/read", "/listing/access/write"] {
        if let Some(obj) = receipt.pointer(ptr).and_then(Value::as_object) {
            let has_project = obj
                .keys()
                .any(|k| k.to_ascii_lowercase().ends_with("/project"));
            let has_history = obj
                .keys()
                .any(|k| k.to_ascii_lowercase().ends_with("/historyentry"));
            if has_project && has_history {
                return true;
            }
        }
    }
    if let Some(schemas) = manifest
        .and_then(|m| m.get("schemas"))
        .and_then(Value::as_array)
    {
        let has_project = schemas.iter().any(|s| {
            s.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("Project"))
        });
        let has_history = schemas.iter().any(|s| {
            s.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("HistoryEntry"))
        });
        if has_project && has_history {
            return true;
        }
    }
    false
}

fn extract_manifest_command_and_sources(manifest: &Value) -> (Option<String>, Vec<String>) {
    let mut command: Option<String> = None;
    let mut rel_bins: Vec<String> = Vec::new();
    if let Some(links) = manifest.pointer("/install/links").and_then(Value::as_array) {
        for link in links {
            let cmd = link
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let src = link
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if cmd.ends_with("-mcp") {
                continue;
            }
            if command.is_none() && !cmd.is_empty() {
                command = Some(cmd.to_string());
            }
            if !src.is_empty() && !rel_bins.iter().any(|r| r == src) {
                rel_bins.push(src.to_string());
            }
        }
    }
    if manifest.pointer("/run/runtime").and_then(Value::as_str) == Some("command") {
        if let Some(entry) = manifest
            .pointer("/run/entrypoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !rel_bins.iter().any(|r| r == entry) {
                rel_bins.push(entry.to_string());
            }
        }
    }
    (command, rel_bins)
}

fn resolve_declared_dependency_receipt_bin(
    apps_root: &Path,
    dep_id: &str,
    use_launcher_links: bool,
) -> (bool, bool, bool, Option<String>, Option<String>) {
    let cur_dir = apps_root.join(dep_id).join("current");
    let receipt_path = cur_dir.join("lastdb-app-install.json");
    let Ok(raw_receipt) = std::fs::read_to_string(&receipt_path) else {
        return (false, false, false, None, None);
    };
    let Ok(receipt) = serde_json::from_str::<Value>(&raw_receipt) else {
        return (true, false, false, None, None);
    };
    if receipt
        .get("inactive")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return (true, false, false, None, None);
    };
    if receipt
        .pointer("/listing/status")
        .and_then(Value::as_str)
        .is_some_and(|st| st != "listed")
    {
        return (true, false, false, None, None);
    }

    let source_dir = cur_dir.join("source");
    let manifest = std::fs::read_to_string(source_dir.join("lastdb-app.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let is_defect = receipt_has_defect_schemas(&receipt, manifest.as_ref());
    let is_project_reg = receipt_has_project_register_schemas(&receipt, manifest.as_ref());
    let Some(m) = manifest.as_ref() else {
        return (true, is_defect, is_project_reg, None, None);
    };
    let (cmd_opt, rel_bins) = extract_manifest_command_and_sources(m);
    if use_launcher_links {
        if let Some(cmd_name) = cmd_opt.as_deref() {
            if !cmd_name.contains('/') && !cmd_name.contains('\\') {
                let launcher = PathBuf::from(format!(
                    "{}/.local/bin/{}",
                    crate::config_env::home_dir(),
                    cmd_name
                ));
                if is_executable_file(&launcher) {
                    return (
                        true,
                        is_defect,
                        is_project_reg,
                        cmd_opt,
                        Some(launcher.to_string_lossy().to_string()),
                    );
                }
            }
        }
    }

    if let Ok(canon_src) = std::fs::canonicalize(&source_dir) {
        for rel in &rel_bins {
            let rel_path = Path::new(rel);
            if rel_path.is_absolute() {
                continue;
            }
            let cand = source_dir.join(rel_path);
            if let Ok(canon_cand) = std::fs::canonicalize(&cand) {
                if canon_cand.starts_with(&canon_src) && is_executable_file(&canon_cand) {
                    return (
                        true,
                        is_defect,
                        is_project_reg,
                        cmd_opt,
                        Some(canon_cand.to_string_lossy().to_string()),
                    );
                }
            }
        }
    }

    if let Some(cmd_name) = cmd_opt.as_deref() {
        if let Some(found) = find_executable_on_path(cmd_name, use_launcher_links) {
            return (true, is_defect, is_project_reg, cmd_opt, Some(found));
        }
    }
    (true, is_defect, is_project_reg, cmd_opt, None)
}

/// Resolves the defect-tracker CLI executable dynamically from `lastcorp`'s own declared
/// `dependencies` in `lastdb-app.json` and installed App Registry receipts under
/// `$LASTDB_APPS_ROOT/<dep_app_id>/current/lastdb-app-install.json`.
///
/// Only when `$LASTDB_APPS_ROOT` lacks a receipt (for example in synthetic CI) does it fall back
/// to explicit env overrides or `$PATH` lookup derived from the declared dependency command name.
pub fn resolve_declared_defect_cli() -> Option<String> {
    for var in [
        "LASTCORP_DEFECT_CLI_BIN",
        "LASTCORP_PAPERCUT_BIN",
        "PAPERCUT_BIN",
    ] {
        if let Ok(explicit) = env::var(var) {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() && is_executable_file(Path::new(trimmed)) {
                return Some(trimmed.to_string());
            }
        }
    }

    let deps = self_declared_dependencies();
    if deps.is_empty() {
        return None;
    }

    let apps_root = crate::config_env::lastdb_apps_root();
    let default_root = default_lastdb_apps_root();
    let use_launcher_links = same_directory_path(&apps_root, &default_root);

    let mut saw_any_receipt = false;
    let mut fallback_bin: Option<String> = None;
    for dep_id in &deps {
        let (saw_receipt, is_defect, is_project_reg, _cmd, bin_opt) =
            resolve_declared_dependency_receipt_bin(&apps_root, dep_id, use_launcher_links);
        if saw_receipt {
            saw_any_receipt = true;
        }
        if let Some(bin) = bin_opt {
            if is_defect {
                return Some(bin);
            }
            if !is_project_reg && fallback_bin.is_none() {
                fallback_bin = Some(bin);
            }
        }
    }
    if let Some(bin) = fallback_bin {
        return Some(bin);
    }
    if saw_any_receipt {
        return None;
    }

    for dep_id in &deps {
        if let Some(found) = find_executable_on_path(dep_id, true) {
            return Some(found);
        }
        if let Some(stem) = dep_id.strip_suffix('s').filter(|s| !s.is_empty()) {
            if let Some(found) = find_executable_on_path(stem, true) {
                return Some(found);
            }
        }
    }
    None
}

/// Resolves the short display command name for the declared defect-tracker dependency
/// (for operator guidance strings).
pub fn resolve_declared_defect_cli_name() -> String {
    let deps = self_declared_dependencies();
    let apps_root = crate::config_env::lastdb_apps_root();
    let default_root = default_lastdb_apps_root();
    let use_launcher_links = same_directory_path(&apps_root, &default_root);

    let mut fallback_cmd: Option<String> = None;
    for dep_id in &deps {
        let (_saw, is_defect, is_project_reg, cmd_opt, _bin) =
            resolve_declared_dependency_receipt_bin(&apps_root, dep_id, use_launcher_links);
        if let Some(cmd) = cmd_opt {
            if is_defect {
                return cmd;
            }
            if !is_project_reg && fallback_cmd.is_none() {
                fallback_cmd = Some(cmd);
            }
        }
    }
    if let Some(cmd) = fallback_cmd {
        return cmd;
    }
    if let Some(first) = deps.first() {
        return first
            .strip_suffix('s')
            .filter(|s| !s.is_empty())
            .unwrap_or(first.as_str())
            .to_string();
    }
    "defect-cli".to_string()
}

fn build_isolated_dependency_cli_command(bin: &str, args: &[&str]) -> tokio::process::Command {
    let home = crate::config_env::home_dir();
    let base_path = env::var("PATH").unwrap_or_default();
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args);
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:{}/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
            home, home, base_path
        ),
    );
    cmd.env_remove("LASTDB_APP")
        .env_remove("LASTDB_APP_ID")
        .env_remove("LASTDB_SOCKET_PATH")
        .env_remove("FOLDDB_SOCKET_PATH")
        .env_remove("LASTDB_APP_DATA");
    cmd.kill_on_drop(true);
    cmd
}

/// Builds a `tokio::process::Command` for the resolved declared defect-tracker CLI,
/// isolating `LASTDB_APP` / `LASTDB_SOCKET_PATH` / `LASTDB_APP_DATA` so the dependency
/// uses its own bound capability socket (`LASTDB_BOUND_APP_SOCKETS`) rather than `lastcorp`'s.
pub fn declared_defect_cli_command(args: &[&str]) -> Option<tokio::process::Command> {
    let bin = resolve_declared_defect_cli()?;
    Some(build_isolated_dependency_cli_command(&bin, args))
}

/// Resolves the project-register CLI executable dynamically from `lastcorp`'s declared
/// `dependencies` in `lastdb-app.json` and installed App Registry receipts under
/// `$LASTDB_APPS_ROOT/<dep_app_id>/current/lastdb-app-install.json` (matching `*/Project` +
/// `*/HistoryEntry` schemas without hardcoding sibling app names).
pub fn resolve_declared_project_register_cli() -> Option<String> {
    if let Ok(explicit) = env::var("LASTCORP_PROJECT_REGISTER_CLI_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() && is_executable_file(Path::new(trimmed)) {
            return Some(trimmed.to_string());
        }
    }

    let deps = self_declared_dependencies();
    if deps.is_empty() {
        return None;
    }

    let apps_root = crate::config_env::lastdb_apps_root();
    let default_root = default_lastdb_apps_root();
    let use_launcher_links = same_directory_path(&apps_root, &default_root);

    let mut saw_any_receipt = false;
    for dep_id in &deps {
        let (saw_receipt, _is_defect, is_project_reg, _cmd, bin_opt) =
            resolve_declared_dependency_receipt_bin(&apps_root, dep_id, use_launcher_links);
        if saw_receipt {
            saw_any_receipt = true;
        }
        if is_project_reg {
            if let Some(bin) = bin_opt {
                return Some(bin);
            }
        }
    }
    if saw_any_receipt {
        return None;
    }

    for dep_id in &deps {
        if let Some(found) = find_executable_on_path(dep_id, true) {
            return Some(found);
        }
    }
    None
}

/// Resolves the display command name for the declared project-register dependency.
pub fn resolve_declared_project_register_cli_name() -> Option<String> {
    let deps = self_declared_dependencies();
    let apps_root = crate::config_env::lastdb_apps_root();
    let default_root = default_lastdb_apps_root();
    let use_launcher_links = same_directory_path(&apps_root, &default_root);

    for dep_id in &deps {
        let (_saw, _is_defect, is_project_reg, cmd_opt, _bin) =
            resolve_declared_dependency_receipt_bin(&apps_root, dep_id, use_launcher_links);
        if is_project_reg {
            if let Some(cmd) = cmd_opt {
                return Some(cmd);
            }
            return Some(dep_id.clone());
        }
    }
    None
}

/// Builds a `tokio::process::Command` for the resolved declared project-register CLI,
/// isolating `LASTDB_APP` / `LASTDB_SOCKET_PATH` / `LASTDB_APP_DATA` so the dependency
/// uses its own pre-bound capability socket from `LASTDB_BOUND_APP_SOCKETS`.
pub fn declared_project_register_cli_command(args: &[&str]) -> Option<tokio::process::Command> {
    let bin = resolve_declared_project_register_cli()?;
    Some(build_isolated_dependency_cli_command(&bin, args))
}

/// Resolves `lastcorp`'s canonical GitHub `<owner>/<repo>` at runtime from env, installed receipt,
/// or `lastdb-app.json`.
pub fn self_repo() -> String {
    if let Ok(explicit) = env::var("LASTCORP_SELF_REPO") {
        if let Some(parsed) = parse_github_repo_from_source(&explicit) {
            return parsed;
        }
    }
    let receipt_path = crate::config_env::lastdb_apps_root()
        .join(self_app_id())
        .join("current/lastdb-app-install.json");
    if let Ok(raw) = std::fs::read_to_string(&receipt_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(src) = val.pointer("/listing/source").and_then(Value::as_str) {
                if let Some(repo) = parse_github_repo_from_source(src) {
                    return repo;
                }
            }
        }
    }
    let manifest = self_manifest_value();
    for ptr in ["/source", "/metadata/homepage_url"] {
        if let Some(src) = manifest.pointer(ptr).and_then(Value::as_str) {
            if let Some(repo) = parse_github_repo_from_source(src) {
                return repo;
            }
        }
    }
    if let Ok(org) = env::var("LASTCORP_GITHUB_ORG") {
        let o = org.trim();
        if !o.is_empty() && is_valid_gh_token(o) {
            return format!("{}/{}", o, self_app_id());
        }
    }
    self_app_id().to_string()
}

pub fn self_repo_org() -> String {
    if let Ok(org) = env::var("LASTCORP_GITHUB_ORG") {
        let o = org.trim().to_string();
        if !o.is_empty() && is_valid_gh_token(&o) {
            return o;
        }
    }
    self_repo()
        .split_once('/')
        .map(|(o, _)| o.to_string())
        .unwrap_or_default()
}

pub fn self_repo_slug() -> String {
    self_repo()
        .rsplit('/')
        .next()
        .unwrap_or(self_app_id())
        .to_string()
}

pub fn self_org_wildcard() -> String {
    let org = self_repo_org();
    if org.is_empty() {
        "*".to_string()
    } else {
        format!("{}/*", org)
    }
}

pub fn is_self_domain(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let self_lower = self_repo().to_ascii_lowercase();
    let slug = lower.rsplit('/').next().unwrap_or(lower.as_str());
    lower == self_lower
        || slug == self_app_id()
        || slug == "last-corp"
        || slug == "lastcorporation"
        || slug.starts_with("last-corp-")
}

/// Normalizes `<owner>/<repo>` references (including self aliases) while preserving arbitrary orgs
/// and canonicalizing casing when matching `self_repo_org()`.
pub fn normalize_repo_ref(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('*') || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    if is_self_domain(trimmed) {
        return Some(self_repo());
    }
    if let Some((owner, slug)) = trimmed.split_once('/') {
        if owner.is_empty() || slug.is_empty() || slug.contains('/') {
            return None;
        }
        if !is_valid_gh_token(owner) || !is_valid_gh_token(slug) {
            return None;
        }
        let default_org = self_repo_org();
        let canonical_org = if !default_org.is_empty() && owner.eq_ignore_ascii_case(&default_org) {
            default_org
        } else {
            owner.to_string()
        };
        if slug.eq_ignore_ascii_case("last-corp") || slug.starts_with("last-corp-") {
            return Some(format!("{}/{}", canonical_org, self_app_id()));
        }
        return Some(format!("{}/{}", canonical_org, slug));
    }
    if let Some(app) = find_installed_app_by_alias(trimmed) {
        if !app.repo.is_empty() {
            return Some(app.repo);
        }
    }
    None
}

pub fn normalize_domain_key(domain: &str) -> String {
    let trimmed = domain.trim();
    if is_self_domain(trimmed) {
        return self_repo().to_ascii_lowercase();
    }
    normalize_repo_ref(trimmed)
        .unwrap_or_else(|| trimmed.to_string())
        .to_ascii_lowercase()
}

pub fn is_deprecated_self_alias(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let slug = lower.rsplit('/').next().unwrap_or(lower.as_str());
    slug.starts_with("last-corp-") && slug != "last-corp"
}

pub fn local_topology() -> LocalTopologyConfig {
    let path = env::var("LASTCORP_TOPOLOGY_FILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(format!(
                "{}/.config/lastcorp/topology.json",
                crate::config_env::home_dir()
            ))
        });
    let mut cfg = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<LocalTopologyConfig>(&raw).ok())
        .unwrap_or_default();

    let extend_env_list = |var_name: &str, dest: &mut Vec<String>| {
        if let Ok(val) = env::var(var_name) {
            for tok in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !dest.iter().any(|x| x.eq_ignore_ascii_case(tok)) {
                    dest.push(tok.to_string());
                }
            }
        }
    };
    extend_env_list("LASTCORP_WEB_URLS", &mut cfg.web_urls);
    extend_env_list("LASTCORP_UPSTREAM_REPOS", &mut cfg.upstream_repos);
    extend_env_list("LASTCORP_DOWNSTREAM_REPOS", &mut cfg.downstream_repos);
    extend_env_list("LASTCORP_MONOREPO_REPOS", &mut cfg.monorepo_repos);
    extend_env_list("LASTCORP_AUDIT_REPOS", &mut cfg.audit_repos);
    extend_env_list("LASTCORP_EXCLUDED_APPS", &mut cfg.excluded_apps);
    extend_env_list("LASTCORP_EXCLUDED_REPOS", &mut cfg.excluded_repos);
    extend_env_list("LASTCORP_EXCLUDED_COMPONENTS", &mut cfg.excluded_components);
    cfg
}

pub fn discover_installed_apps() -> Vec<InstalledRegistryApp> {
    let root = crate::config_env::lastdb_apps_root();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut apps = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().to_string();
        let cur_dir = entry.path().join("current");
        let install_path = cur_dir.join("lastdb-app-install.json");
        let Ok(inst_raw) = std::fs::read_to_string(&install_path) else {
            continue;
        };
        let Ok(inst_val) = serde_json::from_str::<Value>(&inst_raw) else {
            continue;
        };

        let app_id = inst_val
            .get("app_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&dir_name)
            .to_string();
        let inactive = inst_val
            .get("inactive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let channel = inst_val
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let index = inst_val
            .get("index")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut repo = inst_val
            .pointer("/listing/source")
            .and_then(Value::as_str)
            .and_then(parse_github_repo_from_source)
            .unwrap_or_default();

        let source_dir = cur_dir.join("source");
        let manifest_val = std::fs::read_to_string(source_dir.join("lastdb-app.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());

        let mut cli_commands = Vec::new();
        let mut probe_argvs = Vec::new();
        let mut schemas = Vec::new();
        let mut description = String::new();

        if let Some(m) = manifest_val.as_ref() {
            if repo.is_empty() {
                repo = m
                    .get("source")
                    .or_else(|| m.pointer("/metadata/homepage_url"))
                    .and_then(Value::as_str)
                    .and_then(parse_github_repo_from_source)
                    .unwrap_or_default();
            }
            if let Some(links) = m.pointer("/install/links").and_then(Value::as_array) {
                for l in links {
                    if let Some(cmd) = l.get("command").and_then(Value::as_str) {
                        let t = cmd.trim();
                        if !t.is_empty() && !cli_commands.iter().any(|c| c == t) {
                            cli_commands.push(t.to_string());
                        }
                    }
                }
            }
            if let Some(probes) = m.pointer("/install/probe").and_then(Value::as_array) {
                for p in probes {
                    if let Some(arr) = p.get("argv").and_then(Value::as_array) {
                        let args: Vec<String> = arr
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        if !args.is_empty() {
                            probe_argvs.push(args);
                        }
                    }
                }
            }
            if let Some(sc) = m.get("schemas").and_then(Value::as_array) {
                for s in sc {
                    if let Some(name) = s.get("name").and_then(Value::as_str) {
                        schemas.push(name.trim().to_string());
                    }
                }
            }
            description = m
                .pointer("/metadata/description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
        }
        if cli_commands.is_empty() {
            cli_commands.push(app_id.clone());
        }

        apps.push(InstalledRegistryApp {
            app_id,
            repo,
            channel,
            index,
            inactive,
            cli_commands,
            probe_argvs,
            schemas,
            description,
        });
    }
    apps.sort_by(|a, b| a.app_id.cmp(&b.app_id));
    apps
}

/// Returns active installed apps (excluding inactive receipts, retired systems, and command-restricted apps).
pub fn discover_active_installed_apps() -> Vec<InstalledRegistryApp> {
    let inv = load_failure_review_inventory();
    let topo = local_topology();
    discover_installed_apps()
        .into_iter()
        .filter(|app| {
            !app.inactive && !is_app_excluded_with(&app.app_id, Some(&app.repo), &inv, &topo, true)
        })
        .collect()
}

pub fn installed_app_by_id(app_id: &str) -> Option<InstalledRegistryApp> {
    let norm = app_id.trim().to_ascii_lowercase();
    discover_installed_apps()
        .into_iter()
        .find(|a| a.app_id.eq_ignore_ascii_case(&norm))
}

pub fn find_installed_app_by_alias(alias: &str) -> Option<InstalledRegistryApp> {
    let raw = alias.trim();
    if raw.is_empty() {
        return None;
    }
    let slug = raw.rsplit('/').next().unwrap_or(raw).trim();
    let apps = discover_installed_apps();
    if let Some(exact) = apps.iter().find(|a| {
        a.app_id.eq_ignore_ascii_case(slug)
            || (!a.repo.is_empty() && a.repo.eq_ignore_ascii_case(raw))
            || a.repo
                .rsplit('/')
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case(slug))
            || a.cli_commands.iter().any(|c| c.eq_ignore_ascii_case(slug))
    }) {
        return Some(exact.clone());
    }
    let base = slug.strip_suffix("-ci").unwrap_or(slug);
    apps.into_iter().find(|a| {
        a.app_id.eq_ignore_ascii_case(base)
            || a.cli_commands.iter().any(|c| c.eq_ignore_ascii_case(base))
            || base
                .to_ascii_lowercase()
                .starts_with(&format!("{}-", a.app_id.to_ascii_lowercase()))
            || a.cli_commands.iter().any(|c| {
                !c.ends_with("-mcp")
                    && base
                        .to_ascii_lowercase()
                        .starts_with(&format!("{}-", c.to_ascii_lowercase()))
            })
    })
}

/// Primary CLI executable name for an installed app (skips stdio `*-mcp` and daemon helpers).
pub fn primary_cli_command(app: &InstalledRegistryApp) -> Option<String> {
    let non_mcp: Vec<&String> = app
        .cli_commands
        .iter()
        .filter(|c| !c.ends_with("-mcp") && !c.ends_with("-telegram") && *c != "rad")
        .collect();
    if let Some(exact) = non_mcp.iter().find(|c| c.eq_ignore_ascii_case(&app.app_id)) {
        return Some((*exact).clone());
    }
    non_mcp
        .first()
        .map(|s| (*s).clone())
        .or_else(|| app.cli_commands.first().cloned())
}

/// Safe clean-room CLI probe args derived from the app's `install.probe` manifest entries.
pub fn probe_args_for_installed_app(app: &InstalledRegistryApp) -> Vec<String> {
    for argv in &app.probe_argvs {
        let Some(first) = argv.first() else {
            continue;
        };
        let args =
            if first.starts_with("./") || first.starts_with("bin/") || first.starts_with("dist/") {
                &argv[1..]
            } else if first.starts_with("python") {
                let script_pos = argv
                    .iter()
                    .position(|tok| tok.starts_with("src/") || tok.ends_with(".py"));
                match script_pos {
                    Some(idx) if idx + 1 < argv.len() => &argv[idx + 1..],
                    _ => continue,
                }
            } else {
                continue;
            };
        if let Some(flag) = args.first() {
            if matches!(
                flag.as_str(),
                "--version" | "--help" | "-h" | "schema-json" | "schemas"
            ) {
                return args.to_vec();
            }
        }
    }
    vec!["--version".to_string()]
}

pub fn discover_secret_provider_cli() -> Option<String> {
    if let Ok(explicit) = env::var("LASTCORP_SECRETS_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() && Path::new(trimmed).exists() {
            return Some(trimmed.to_string());
        }
    }
    let apps = discover_active_installed_apps();
    let secret_app = apps.into_iter().find(|app| {
        app.schemas.iter().any(|s| {
            let l = s.to_ascii_lowercase();
            l == "lastsecret" || l == "secret" || l.ends_with("secret")
        }) || app.description.to_ascii_lowercase().contains("secret")
    })?;
    let cmd = primary_cli_command(&secret_app)?;
    let bin = PathBuf::from(format!(
        "{}/.local/bin/{}",
        crate::config_env::home_dir(),
        cmd
    ));
    if bin.exists() {
        Some(bin.to_string_lossy().to_string())
    } else {
        Some(cmd)
    }
}

pub fn is_installed_app_repo(repo_or_domain: &str) -> bool {
    let trimmed = repo_or_domain.trim();
    if trimmed.is_empty() || is_self_domain(trimmed) {
        return false;
    }
    let slug = trimmed.rsplit('/').next().unwrap_or(trimmed);
    discover_installed_apps().iter().any(|app| {
        (!app.repo.is_empty()
            && (app.repo.eq_ignore_ascii_case(trimmed)
                || app
                    .repo
                    .rsplit('/')
                    .next()
                    .is_some_and(|s| s.eq_ignore_ascii_case(slug))))
            || app.app_id.eq_ignore_ascii_case(slug)
    })
}

pub fn resolve_workspace_dir() -> PathBuf {
    if let Ok(ws) = env::var("LASTCORP_WORKSPACE") {
        let p = PathBuf::from(ws.trim());
        if p.exists() {
            return p;
        }
    }
    let home = crate::config_env::home_dir();
    let org_lower = self_repo_org().to_ascii_lowercase();
    if !org_lower.is_empty() {
        let org_ws = PathBuf::from(format!("{}/code/{}", home, org_lower));
        if org_ws.exists() {
            return org_ws;
        }
    }
    let code_ws = PathBuf::from(format!("{}/code", home));
    if code_ws.exists() {
        return code_ws;
    }
    PathBuf::from(format!("{}/code", home))
}

pub fn resolve_failure_review_config_path() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("LASTCORP_FAILURE_REVIEW_CONFIG") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let ws = resolve_workspace_dir();
    let direct = ws.join("config/unified-failure-review.toml");
    if direct.is_file() {
        return Some(direct);
    }
    let org_lower = self_repo_org().to_ascii_lowercase();
    if !org_lower.is_empty() {
        let nested = PathBuf::from(format!(
            "{}/code/{}/config/unified-failure-review.toml",
            crate::config_env::home_dir(),
            org_lower
        ));
        if nested.is_file() {
            return Some(nested);
        }
    }
    None
}

fn parse_toml_quoted_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(start) = trimmed.find('[') else {
        return Vec::new();
    };
    let Some(end) = trimmed.rfind(']') else {
        return Vec::new();
    };
    if end <= start {
        return Vec::new();
    }
    let inner = &trimmed[start + 1..end];
    let mut items = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut cur = String::new();
    for ch in inner.chars() {
        if in_quotes {
            if escaped {
                cur.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
                let s = cur.trim().to_string();
                if !s.is_empty() {
                    items.push(s);
                }
                cur.clear();
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
            cur.clear();
        }
    }
    items
}

/// Expands single-level `{a,b,c}` brace patterns in repository specs such as `Org/{a,b,c}`.
pub fn expand_braced_repo_spec(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Some((open, close)) = trimmed.find('{').zip(trimmed.find('}')) else {
        return vec![trimmed.to_string()];
    };
    if close <= open {
        return vec![trimmed.to_string()];
    }
    let prefix = &trimmed[..open];
    let suffix = &trimmed[close + 1..];
    trimmed[open + 1..close]
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| format!("{}{}{}", prefix, item, suffix))
        .collect()
}

fn strip_url_punctuation(raw: &str) -> &str {
    raw.trim()
        .trim_start_matches(['(', '[', '<', '"', '\'', '`'])
        .trim_end_matches(['.', ',', ';', ':', ')', ']', '>', '"', '\'', '`'])
}

fn extract_https_urls_from_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let cleaned = strip_url_punctuation(token);
        let Some(rest) = cleaned.strip_prefix("https://") else {
            continue;
        };
        let host = rest.split('/').next().unwrap_or("");
        let lower = cleaned.to_ascii_lowercase();
        if host.is_empty()
            || !host.contains('.')
            || host.contains("github.com")
            || host.contains("amazonaws.com")
        {
            continue;
        }
        if !out.iter().any(|u: &String| u.eq_ignore_ascii_case(&lower)) {
            out.push(cleaned.to_string());
        }
    }
    out
}

#[derive(Default)]
struct RawUfrBlock {
    section: UfrSection,
    id: String,
    kind: String,
    repository: String,
    key_workflows: Vec<String>,
    priority: String,
    service_status: String,
    cadence_source: String,
    deployment_success: String,
    locator: String,
    url: String,
    success_rule: String,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum UfrSection {
    #[default]
    Other,
    GithubExclusions,
    GithubRepositories,
    OperationalChecks,
    Safety,
}

pub fn load_failure_review_inventory() -> FailureReviewInventory {
    let Some(path) = resolve_failure_review_config_path() else {
        return FailureReviewInventory::default();
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return FailureReviewInventory::default();
    };
    parse_failure_review_toml(&content)
}

fn clean_ufr_repo_token(raw: &str) -> Option<String> {
    let first = raw.split_whitespace().next()?.trim();
    if first.is_empty() || first.eq_ignore_ascii_case("none") || !first.contains('/') {
        return None;
    }
    parse_github_repo_from_source(first)
}

pub fn parse_failure_review_toml(content: &str) -> FailureReviewInventory {
    let mut inv = FailureReviewInventory {
        present: true,
        ..Default::default()
    };
    let mut section = UfrSection::Other;
    let mut cur: Option<RawUfrBlock> = None;

    let flush = |blk: Option<RawUfrBlock>, inv: &mut FailureReviewInventory| {
        let Some(blk) = blk else {
            return;
        };
        match blk.section {
            UfrSection::GithubRepositories => {
                let Some(repo) = clean_ufr_repo_token(&blk.repository) else {
                    return;
                };
                let lower = repo.to_ascii_lowercase();
                let slug = lower
                    .rsplit('/')
                    .next()
                    .unwrap_or(lower.as_str())
                    .to_string();
                let st_l = blk.service_status.trim().to_ascii_lowercase();
                let cad_l = blk.cadence_source.trim().to_ascii_lowercase();
                if st_l.starts_with("retired")
                    || st_l.contains("retired by")
                    || cad_l.starts_with("archived")
                {
                    inv.excluded_repos.insert(lower);
                    inv.retired_system_slugs.insert(slug);
                    return;
                }
                let web_urls = if blk.deployment_success.is_empty() {
                    Vec::new()
                } else {
                    extract_https_urls_from_text(&blk.deployment_success)
                };
                for u in &web_urls {
                    inv.web_url_repos.push((u.clone(), repo.clone()));
                }
                if let Some(existing) = inv
                    .active_repos
                    .iter_mut()
                    .find(|r| r.repo.eq_ignore_ascii_case(&repo))
                {
                    for wf in blk.key_workflows {
                        if !existing.key_workflows.iter().any(|w| w == &wf) {
                            existing.key_workflows.push(wf);
                        }
                    }
                    if existing.priority.is_empty() {
                        existing.priority = blk.priority;
                    }
                    for u in web_urls {
                        if !existing.web_urls.contains(&u) {
                            existing.web_urls.push(u);
                        }
                    }
                } else {
                    inv.active_repos.push(UfrRepoEntry {
                        repo,
                        key_workflows: blk.key_workflows,
                        priority: blk.priority,
                        web_urls,
                    });
                }
            }
            UfrSection::OperationalChecks => {
                let kind_l = blk.kind.trim().to_ascii_lowercase();
                let is_whole_retired_app =
                    matches!(
                        kind_l.as_str(),
                        "retired-app-operational-proof"
                            | "retired-local-app"
                            | "retired-local-routine"
                            | "retired-local-launchagent"
                            | "retired-github-reusable-workflow"
                            | "retired-schema-service-surface"
                    ) || blk.repository.to_ascii_lowercase().contains("(archived");
                if is_whole_retired_app {
                    if let Some(repo) = clean_ufr_repo_token(&blk.repository) {
                        let lower = repo.to_ascii_lowercase();
                        let slug = lower
                            .rsplit('/')
                            .next()
                            .unwrap_or(lower.as_str())
                            .to_string();
                        inv.excluded_repos.insert(lower);
                        inv.retired_system_slugs.insert(slug);
                    }
                    return;
                }
                if !kind_l.starts_with("retired") && !blk.id.ends_with("-retired") {
                    if let Some(repo) = clean_ufr_repo_token(&blk.repository) {
                        let hay = format!("{} {} {}", blk.url, blk.locator, blk.success_rule);
                        for tok in hay.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
                        {
                            let clean = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
                            if clean.starts_with("http://127.0.0.1:") {
                                let base = clean.trim_end_matches('/');
                                let probe_url = if base.matches('/').count() >= 3 {
                                    base.to_string()
                                } else if blk.success_rule.contains("/api/health") {
                                    format!("{}/api/health", base)
                                } else {
                                    base.to_string()
                                };
                                inv.local_service_probes
                                    .entry(repo.to_ascii_lowercase())
                                    .or_insert(probe_url);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    };

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            flush(cur.take(), &mut inv);
            section = match trimmed {
                "[[github_exclusions]]" => UfrSection::GithubExclusions,
                "[[github_repositories]]" => {
                    cur = Some(RawUfrBlock {
                        section: UfrSection::GithubRepositories,
                        ..Default::default()
                    });
                    UfrSection::GithubRepositories
                }
                "[[operational_checks]]" => {
                    cur = Some(RawUfrBlock {
                        section: UfrSection::OperationalChecks,
                        ..Default::default()
                    });
                    UfrSection::OperationalChecks
                }
                "[safety]" => UfrSection::Safety,
                _ => UfrSection::Other,
            };
            continue;
        }

        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        match section {
            UfrSection::GithubExclusions => {
                if key == "repository" {
                    if let Some(raw_spec) = parse_toml_quoted_string(v) {
                        for expanded in expand_braced_repo_spec(&raw_spec) {
                            if let Some(repo) = clean_ufr_repo_token(&expanded) {
                                let lower = repo.to_ascii_lowercase();
                                let slug = lower
                                    .rsplit('/')
                                    .next()
                                    .unwrap_or(lower.as_str())
                                    .to_string();
                                inv.excluded_repos.insert(lower);
                                inv.excluded_repo_slugs.insert(slug);
                            }
                        }
                    }
                }
            }
            UfrSection::GithubRepositories | UfrSection::OperationalChecks => {
                if let Some(blk) = cur.as_mut() {
                    match key {
                        "id" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.id = s;
                            }
                        }
                        "kind" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.kind = s;
                            }
                        }
                        "repository" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.repository = s;
                            }
                        }
                        "priority" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.priority = s;
                            }
                        }
                        "service_status" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.service_status = s;
                            }
                        }
                        "cadence_source" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.cadence_source = s;
                            }
                        }
                        "deployment_success" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.deployment_success = s;
                            }
                        }
                        "locator" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.locator = s;
                            }
                        }
                        "url" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.url = s;
                            }
                        }
                        "success_rule" => {
                            if let Some(s) = parse_toml_quoted_string(v) {
                                blk.success_rule = s;
                            }
                        }
                        "key_workflows" => {
                            blk.key_workflows = parse_toml_string_array(v);
                        }
                        _ => {}
                    }
                }
            }
            UfrSection::Safety => {
                let val_bool = v.trim().eq_ignore_ascii_case("true");
                if val_bool {
                    if let Some(prefix) = key.strip_suffix("_stays_off") {
                        if !prefix.is_empty() && !prefix.contains('_') {
                            inv.excluded_app_ids.insert(prefix.to_ascii_lowercase());
                        }
                    } else if let Some(mid) = key.strip_prefix("no_") {
                        if let Some(app) = mid.strip_suffix("_commands_by_review") {
                            if !app.is_empty() && !app.contains('_') {
                                inv.command_restricted_apps.insert(app.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
            UfrSection::Other => {}
        }
    }
    flush(cur.take(), &mut inv);

    inv.active_repos
        .retain(|r| !inv.excluded_repos.contains(&r.repo.to_ascii_lowercase()));
    inv.web_url_repos
        .retain(|(_, r)| !inv.excluded_repos.contains(&r.to_ascii_lowercase()));

    inv
}

fn component_matches_slug(component: &str, slug: &str) -> bool {
    let c = component.trim().to_ascii_lowercase();
    let s = slug.trim().to_ascii_lowercase();
    if c.is_empty() || s.is_empty() {
        return false;
    }
    let c_base = c.strip_suffix("-ci").unwrap_or(c.as_str());
    c == s || c_base == s || c.starts_with(&format!("{}-", s))
}

fn is_app_excluded_with(
    app_id: &str,
    repo_opt: Option<&str>,
    inv: &FailureReviewInventory,
    topo: &LocalTopologyConfig,
    include_command_restricted: bool,
) -> bool {
    let norm = app_id.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    if topo
        .excluded_apps
        .iter()
        .any(|x| x.eq_ignore_ascii_case(&norm))
    {
        return true;
    }
    if inv.excluded_app_ids.contains(&norm)
        || inv.retired_system_slugs.contains(&norm)
        || inv.excluded_repo_slugs.contains(&norm)
    {
        return true;
    }
    if include_command_restricted && inv.command_restricted_apps.contains(&norm) {
        return true;
    }
    if let Some(repo) = repo_opt {
        let rl = repo.trim().to_ascii_lowercase();
        let rslug = rl.rsplit('/').next().unwrap_or(rl.as_str());
        if !rl.is_empty()
            && (inv.excluded_repos.contains(&rl)
                || inv.retired_system_slugs.contains(rslug)
                || topo
                    .excluded_repos
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&rl)))
        {
            return true;
        }
    }
    false
}

/// Checks whether `app_id` should be skipped from autonomous CLI execution/upgrades.
pub fn is_app_excluded(app_id: &str, repo_opt: Option<&str>) -> bool {
    let inv = load_failure_review_inventory();
    let topo = local_topology();
    if installed_app_by_id(app_id).is_some_and(|a| a.inactive) {
        return true;
    }
    is_app_excluded_with(app_id, repo_opt, &inv, &topo, true)
}

/// Checks whether an app should be treated as intentionally retired/inactive in app-status probes.
pub fn is_app_retired(app_id: &str, repo_opt: Option<&str>) -> bool {
    let inv = load_failure_review_inventory();
    let topo = local_topology();
    if installed_app_by_id(app_id).is_some_and(|a| a.inactive) {
        return true;
    }
    is_app_excluded_with(app_id, repo_opt, &inv, &topo, false)
}

pub fn excluded_app_ids_for_upgrade(extra_inactive: &[String]) -> Vec<String> {
    let inv = load_failure_review_inventory();
    let topo = local_topology();
    let mut set: HashSet<String> = HashSet::new();
    for a in extra_inactive {
        let t = a.trim();
        if !t.is_empty() {
            set.insert(t.to_string());
        }
    }
    for id in inv
        .excluded_app_ids
        .iter()
        .chain(inv.command_restricted_apps.iter())
        .chain(inv.retired_system_slugs.iter())
        .chain(topo.excluded_apps.iter())
    {
        set.insert(id.clone());
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

pub fn is_component_excluded(component: &str) -> bool {
    let c = component.trim().to_ascii_lowercase();
    if c.is_empty() {
        return false;
    }
    let topo = local_topology();
    if topo
        .excluded_components
        .iter()
        .any(|x| x.eq_ignore_ascii_case(&c))
    {
        return true;
    }
    is_retired_or_paused_repo_or_component("", &c)
}

/// Returns `true` if `repo` or `component` targets a retired, archived, inactive, or paused target.
pub fn is_retired_or_paused_repo_or_component(repo: &str, component: &str) -> bool {
    let inv = load_failure_review_inventory();
    let topo = local_topology();
    let r = repo.trim().to_ascii_lowercase();
    let r_slug = r.rsplit('/').next().unwrap_or(r.as_str());
    let c = component.trim().to_ascii_lowercase();
    let c_base = c.strip_suffix("-ci").unwrap_or(c.as_str());

    if is_deprecated_self_alias(&r) || is_deprecated_self_alias(&c) {
        return true;
    }

    if topo.excluded_repos.iter().any(|x| {
        let xl = x.to_ascii_lowercase();
        rl_matches(&r, &xl)
    }) || topo
        .excluded_components
        .iter()
        .any(|x| x.eq_ignore_ascii_case(&c))
    {
        return true;
    }

    // Match inactive receipt apps (e.g. inactive=true in lastdb-app-install.json)
    for app in discover_installed_apps() {
        if !app.inactive {
            continue;
        }
        let aid = app.app_id.to_ascii_lowercase();
        let repo_l = app.repo.to_ascii_lowercase();
        let repo_slug = repo_l.rsplit('/').next().unwrap_or(repo_l.as_str());
        if (!r.is_empty()
            && (r == repo_l || r_slug == aid || (!repo_slug.is_empty() && r_slug == repo_slug)))
            || component_matches_slug(&c, &aid)
            || (!repo_slug.is_empty() && component_matches_slug(&c, repo_slug))
        {
            return true;
        }
    }

    if !r.is_empty() {
        if r.contains('/') {
            if inv.excluded_repos.contains(&r) {
                return true;
            }
        } else if inv.retired_system_slugs.contains(r_slug) || inv.excluded_app_ids.contains(r_slug)
        {
            return true;
        }
        if inv.retired_system_slugs.contains(r_slug) || inv.excluded_app_ids.contains(r_slug) {
            return true;
        }
    }

    for slug in inv
        .retired_system_slugs
        .iter()
        .chain(inv.excluded_app_ids.iter())
        .chain(inv.command_restricted_apps.iter())
    {
        if component_matches_slug(&c, slug) {
            return true;
        }
    }

    if !c.is_empty() && c.ends_with("-ci") && inv.excluded_repo_slugs.contains(c_base) {
        return true;
    }

    for slug in &inv.excluded_repo_slugs {
        // Avoid matching domain tags like "lastdb-core" unless explicit `-ci` or full `owner/repo`
        if slug.starts_with("lastdb-") {
            continue;
        }
        if c == *slug || c_base == *slug {
            return true;
        }
        if slug.contains('-') && component_matches_slug(&c, slug) {
            return true;
        }
    }

    false
}

fn rl_matches(candidate: &str, pattern: &str) -> bool {
    if candidate.is_empty() || pattern.is_empty() {
        return false;
    }
    if candidate == pattern {
        return true;
    }
    if !candidate.contains('/') {
        return pattern.rsplit('/').next() == Some(candidate);
    }
    false
}

/// Discovers active GitHub repositories under the local workspace directory by inspecting `.portal/remote`
/// or `.git/config`.
pub fn discover_workspace_repos(workspace_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(workspace_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let dir = entry.path();
        let remote_txt = dir.join(".portal/remote");
        if let Ok(raw) = std::fs::read_to_string(&remote_txt) {
            for line in raw.lines() {
                if let Some(repo) = parse_github_repo_from_source(line) {
                    if !found.iter().any(|r: &String| r.eq_ignore_ascii_case(&repo)) {
                        found.push(repo);
                    }
                    break;
                }
            }
            continue;
        }
        let git_cfg = dir.join(".git/config");
        if let Ok(raw) = std::fs::read_to_string(&git_cfg) {
            for line in raw.lines() {
                let trimmed = line.trim();
                if let Some(url) = trimmed.strip_prefix("url =") {
                    if let Some(repo) = parse_github_repo_from_source(url) {
                        if !found.iter().any(|r: &String| r.eq_ignore_ascii_case(&repo)) {
                            found.push(repo);
                        }
                        break;
                    }
                }
            }
        }
    }
    found.sort();
    found
}

/// Returns the deduplicated list of active, non-retired `<owner>/<repo>` repositories from
/// topology config, active App Registry receipts, `unified-failure-review.toml`, and workspace checkouts.
pub fn discover_active_repo_list() -> Vec<String> {
    let inv = load_failure_review_inventory();
    let topo = local_topology();
    let ws = resolve_workspace_dir();
    let mut repos: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let push_if_active = |candidate: &str, repos: &mut Vec<String>, seen: &mut HashSet<String>| {
        let Some(norm) = normalize_repo_ref(candidate) else {
            return;
        };
        if is_retired_or_paused_repo_or_component(&norm, "") {
            return;
        }
        let lower = norm.to_ascii_lowercase();
        if inv.excluded_repos.contains(&lower) {
            return;
        }
        if seen.insert(lower) {
            repos.push(norm);
        }
    };

    push_if_active(&self_repo(), &mut repos, &mut seen);
    for r in &topo.audit_repos {
        push_if_active(r, &mut repos, &mut seen);
    }
    for r in &inv.active_repos {
        push_if_active(&r.repo, &mut repos, &mut seen);
    }
    for app in discover_active_installed_apps() {
        if !app.repo.is_empty() {
            push_if_active(&app.repo, &mut repos, &mut seen);
        }
    }
    for r in discover_workspace_repos(&ws) {
        push_if_active(&r, &mut repos, &mut seen);
    }
    repos.sort();
    repos
}

pub fn find_repo_by_slug(slug: &str) -> Option<String> {
    let needle = slug.trim();
    if needle.is_empty() {
        return None;
    }
    if is_self_domain(needle) {
        return Some(self_repo());
    }
    discover_active_repo_list().into_iter().find(|r| {
        r.rsplit('/')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case(needle))
    })
}

/// Discovers configured or checklist-declared public website URLs as `(url, owning_repo)` pairs.
pub fn discover_web_urls() -> Vec<(String, String)> {
    let topo = local_topology();
    let inv = load_failure_review_inventory();
    let website_repo = discover_website_repo().unwrap_or_else(self_repo);

    if !topo.web_urls.is_empty() {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for raw in topo.web_urls {
            let u = strip_url_punctuation(&raw).to_string();
            if u.is_empty() || !seen.insert(u.to_ascii_lowercase()) {
                continue;
            }
            let repo = inv
                .web_url_repos
                .iter()
                .find(|(wu, _)| wu.trim_end_matches('/') == u.trim_end_matches('/'))
                .map(|(_, r)| r.clone())
                .unwrap_or_else(|| website_repo.clone());
            out.push((u, repo));
        }
        return out;
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (url, repo) in &inv.web_url_repos {
        let cleaned = strip_url_punctuation(url);
        if cleaned.is_empty() {
            continue;
        }
        if seen.insert(cleaned.to_ascii_lowercase()) {
            out.push((cleaned.to_string(), repo.clone()));
        }
    }
    out
}

pub fn discover_website_repo() -> Option<String> {
    let inv = load_failure_review_inventory();
    if let Some((_, repo)) = inv.web_url_repos.first() {
        return Some(repo.clone());
    }
    discover_active_repo_list().into_iter().find(|r| {
        let lower = r.to_ascii_lowercase();
        lower.contains("website") || lower.contains("docs")
    })
}

pub fn discover_deploy_repos() -> Vec<String> {
    let topo = local_topology();
    if !topo.deploy_repos.is_empty() {
        return topo
            .deploy_repos
            .iter()
            .filter_map(|r| normalize_repo_ref(r))
            .collect();
    }
    let inv = load_failure_review_inventory();
    let mut out = Vec::new();
    for entry in inv.active_repos {
        let has_deploy_wf = entry
            .key_workflows
            .iter()
            .any(|w| w.eq_ignore_ascii_case("deploy.yml") || w.eq_ignore_ascii_case("deploy"));
        if has_deploy_wf
            && (entry.priority.eq_ignore_ascii_case("critical")
                || is_upstream_root_repo(&entry.repo))
        {
            out.push(entry.repo);
        }
    }
    out
}

pub fn discover_registry_repos() -> Vec<String> {
    let topo = local_topology();
    if !topo.registry_repos.is_empty() {
        return topo
            .registry_repos
            .iter()
            .filter_map(|r| normalize_repo_ref(r))
            .collect();
    }
    discover_active_repo_list()
        .into_iter()
        .filter(|r| is_registry_repo(r))
        .collect()
}

pub fn discover_local_service_probes() -> HashMap<String, String> {
    let topo = local_topology();
    let mut map = load_failure_review_inventory().local_service_probes;
    for (k, v) in topo.local_service_probes {
        map.insert(k.trim().to_ascii_lowercase(), v);
    }
    map
}

pub fn is_registry_repo(repo_or_domain: &str) -> bool {
    let norm = normalize_domain_key(repo_or_domain);
    let slug = norm.rsplit('/').next().unwrap_or(norm.as_str());
    slug == "app-registry"
        || slug.ends_with("-app-registry")
        || slug.ends_with("-registry")
        || local_topology()
            .registry_repos
            .iter()
            .any(|r| normalize_domain_key(r) == norm)
}

pub fn is_upstream_root_repo(domain: &str) -> bool {
    let norm = normalize_domain_key(domain);
    if norm.is_empty() {
        return false;
    }
    let topo = local_topology();
    if topo
        .upstream_repos
        .iter()
        .any(|r| normalize_domain_key(r) == norm)
    {
        return true;
    }
    let slug = norm.rsplit('/').next().unwrap_or(norm.as_str());
    if slug == "lastdb" {
        return true;
    }
    if slug.ends_with("-infra") && !is_retired_or_paused_repo_or_component(&norm, "") {
        return true;
    }
    let inv = load_failure_review_inventory();
    inv.active_repos.iter().any(|r| {
        r.repo.eq_ignore_ascii_case(&norm)
            && r.priority.eq_ignore_ascii_case("critical")
            && !is_self_domain(&r.repo)
    })
}

pub fn is_monorepo_domain(domain: &str) -> bool {
    let norm = normalize_domain_key(domain);
    if local_topology()
        .monorepo_repos
        .iter()
        .any(|r| normalize_domain_key(r) == norm)
    {
        return true;
    }
    is_upstream_root_repo(&norm)
}

pub fn is_downstream_consumer_repo(domain: &str) -> bool {
    let norm = normalize_domain_key(domain);
    if norm.is_empty() || is_upstream_root_repo(&norm) || is_self_domain(&norm) {
        return false;
    }
    let topo = local_topology();
    if topo
        .downstream_repos
        .iter()
        .any(|r| normalize_domain_key(r) == norm)
    {
        return true;
    }
    let slug = norm.rsplit('/').next().unwrap_or(norm.as_str());
    slug.starts_with("homebrew-")
        || slug.contains("website")
        || slug.ends_with("-browser")
        || is_registry_repo(&norm)
        || is_installed_app_repo(&norm)
}

/// Returns `0` for tier-0 infra/relay upstream repos, `1` for core `lastdb` engine,
/// `2` for general active repos, `3` for downstream apps/websites/taps.
pub fn repo_triage_priority(domain: &str) -> u8 {
    let norm = normalize_domain_key(domain);
    let slug = norm.rsplit('/').next().unwrap_or(norm.as_str());
    if is_upstream_root_repo(&norm) {
        if slug == "lastdb" {
            1
        } else {
            0
        }
    } else if is_downstream_consumer_repo(&norm) {
        3
    } else {
        2
    }
}

pub fn papercut_line_or_slug_triage_rank(raw: &str) -> u8 {
    let lower = raw.trim().to_ascii_lowercase();
    let cols: Vec<&str> = lower.split('\t').collect();
    if let Some(comp) = cols.get(3).copied() {
        let base = comp.trim().strip_suffix("-ci").unwrap_or(comp.trim());
        if let Some(repo) = find_repo_by_slug(base) {
            return repo_triage_priority(&repo);
        }
    }
    for tok in lower.split_whitespace() {
        if tok.contains('/') && !tok.starts_with("http") {
            if let Some(repo) = normalize_repo_ref(tok) {
                return repo_triage_priority(&repo);
            }
        }
    }
    let slug = lower.split_whitespace().next().unwrap_or("");
    for repo in discover_active_repo_list() {
        let short = repo.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        let dash = short.replace('_', "-");
        if !short.is_empty() && (slug.contains(&short) || slug.contains(&dash)) {
            return repo_triage_priority(&repo);
        }
    }
    2
}

pub fn resolve_upstream_repo_from_line(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    for tok in lower.split_whitespace() {
        if tok.contains('/') && !tok.starts_with("http") {
            if let Some(repo) = normalize_repo_ref(tok) {
                if is_upstream_root_repo(&repo) {
                    return Some(repo);
                }
            }
        }
    }
    for repo in discover_active_repo_list() {
        if !is_upstream_root_repo(&repo) {
            continue;
        }
        let short = repo.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        let dash = short.replace('_', "-");
        if !short.is_empty() && (lower.contains(&short) || lower.contains(&dash)) {
            return Some(repo);
        }
    }
    None
}

fn state_owned_repos(rec: &StoredRecord) -> Vec<String> {
    rec.record
        .get("owned_repos_json")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
}

/// Resolves the best accountable Guardian ID for `repo_or_domain` & `component` using:
/// 1) `topology.json` `repo_guardian_routes`,
/// 2) stored `AgentState` records' `owned_repos_json` (preferring specialist Guardians owning fewer repos),
/// 3) self-repo / `lastdb` / website / active installed App Registry classification.
pub fn resolve_guardian_from_states(
    repo_or_domain: &str,
    component: &str,
    states: Option<&[StoredRecord]>,
) -> String {
    let target = repo_or_domain.trim();
    let target_norm = normalize_domain_key(target);
    let target_slug = target_norm
        .rsplit('/')
        .next()
        .unwrap_or(target_norm.as_str());
    let comp_lower = component.trim().to_ascii_lowercase();

    let topo = local_topology();
    for (k, v) in &topo.repo_guardian_routes {
        let kn = normalize_domain_key(k);
        if kn == target_norm || k.eq_ignore_ascii_case(target_slug) {
            return v.clone();
        }
    }

    if is_self_domain(target) || is_self_domain(&comp_lower) {
        return "LastCorpGuardian".to_string();
    }

    if let Some(list) = states {
        let mut matches: Vec<(usize, String)> = Vec::new();
        for st in list {
            if crate::agent_tools::is_managed_agent(&st.record) {
                continue;
            }
            let aid = st
                .record
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tier = st.record.get("tier").and_then(Value::as_str).unwrap_or("");
            if aid.is_empty() || matches!(aid, "CEO" | "CTO" | "COO") || tier == "executive" {
                continue;
            }
            let owned = state_owned_repos(st);
            let direct = owned.iter().any(|r| {
                let rn = normalize_domain_key(r);
                let rs = rn.rsplit('/').next().unwrap_or(rn.as_str());
                !rn.is_empty()
                    && !rn.contains('*')
                    && (rn == target_norm
                        || (!target_slug.is_empty() && rs == target_slug)
                        || (!comp_lower.is_empty() && component_matches_slug(&comp_lower, rs)))
            });
            if direct {
                matches.push((owned.len(), aid.to_string()));
            }
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if let Some((_, aid)) = matches.into_iter().next() {
            return aid;
        }
    }

    if target_slug == "lastdb"
        || (target_slug.starts_with("homebrew-") && target_slug.contains("lastdb"))
        || (comp_lower.contains("/lastdb")
            && !comp_lower.contains("browser")
            && !comp_lower.contains("app"))
    {
        return "LastDBGuardian".to_string();
    }
    if target_slug.contains("website")
        || target_slug.contains("docs")
        || comp_lower.contains("website")
    {
        return "WebsiteGuardian".to_string();
    }
    if is_installed_app_repo(target)
        || find_installed_app_by_alias(component).is_some()
        || is_registry_repo(target)
    {
        return "AppEcosystemGuardian".to_string();
    }

    if let Some(list) = states {
        let needle = if !target_slug.is_empty() {
            target_slug
        } else {
            comp_lower.as_str()
        };
        if !needle.is_empty() {
            for st in list {
                let aid = st
                    .record
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !matches!(aid, "" | "CEO" | "CTO" | "COO")
                    && aid.to_ascii_lowercase().contains(needle)
                {
                    return aid.to_string();
                }
            }
        }
    }

    "AppEcosystemGuardian".to_string()
}
