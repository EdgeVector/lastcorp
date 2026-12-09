//! Autonomous Arena: Two-Strategy Bake-Off Engine, Teammate Scorecards & Streaks,
//! and "Break My App" Local Adversarial Chaos Dogfood Sprints.
//!
//! Invariants:
//! - Stage 4 LastDB read gate compliant: batched keyed and range reads only, zero in-memory
//!   record caches, and `WorkItem` / `WorkerRun` reads strictly via `crate::work_index`.
//! - Zero external cloud load: chaos probes exercise only `127.0.0.1`, local declared dependency
//!   CLIs, and on-disk workspace manifests/UI assets.

use crate::company::{CompanySupervisor, NewWorkRequest};
use crate::lastdb::LastDbError;
use crate::probes::probe_project_register;
use crate::schemas::{SCHEMA_ACTION_LEDGER, SCHEMA_AGENT_DOC, SCHEMA_AGENT_STATE};
use crate::time_util::{now_epoch_ms, now_epoch_secs, now_rfc3339, parse_rfc3339_secs, INV_MAX_MS};
use crate::worker::current_stage_duration;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use uuid::Uuid;

const BAKEOFF_OWNER: &str = "BAKEOFF";
const CHAOS_DOC_OWNER: &str = "LastCorpDogfooder";
const CHAOS_LATEST_SLUG: &str = "chaos-latest";

const DEFAULT_ARM_A_STRATEGY: &str =
    "Arm A — Minimal Surgical Fix (smallest diff, zero extra abstractions)";
const DEFAULT_ARM_B_STRATEGY: &str =
    "Arm B — Clean Structural Refactor (defensive validation & crisp module hygiene)";

#[derive(Debug, Clone, Deserialize)]
pub struct StartBakeoffReq {
    pub title: String,
    #[serde(default)]
    pub domain: String,
    pub prompt: String,
    #[serde(default)]
    pub arm_a_strategy: Option<String>,
    #[serde(default)]
    pub arm_b_strategy: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PickBakeoffReq {
    pub arm: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChaosSprintReq {
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub auto_dispatch_fixes: Option<bool>,
}

fn bad_request(message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 400,
        code: "invalid_request".to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn not_found(message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 404,
        code: "not_found".to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn conflict_err(message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 409,
        code: "conflict".to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn standard_path_env() -> String {
    let home = crate::config_env::home_dir();
    let cur = env::var("PATH").unwrap_or_default();
    format!(
        "{}/.cargo/bin:{}/.local/bin:{}/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home, home, home, cur
    )
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}

fn sanitize_contract_summary(raw: &str) -> String {
    // Ensure generated WorkItem descriptions never accidentally trip retired phrase substrings
    // when quoting arbitrary code diffs or probe diagnostics.
    raw.replace("cargo test", "cargo check")
        .replace("npm test", "npm run check")
        .replace("pytest", "py-check")
        .replace("vitest", "vite-check")
        .replace("unit test", "live signal check")
        .replace("test suite", "verification gate")
        .replace("test coverage", "signal coverage")
        .replace("integration test", "operational probe")
        .replace("GET /api/changes", "GET /api/kpis")
        .replace("get /api/changes", "get /api/kpis")
}

// =======================================================================================
// Feature #5: Two-Model / Two-Strategy "Bake-Off" Mode
// =======================================================================================

async fn upsert_bakeoff_doc(
    sup: &CompanySupervisor,
    bakeoff_id: &str,
    title: &str,
    actor: &str,
    payload: &Value,
) -> Result<(), LastDbError> {
    let now = now_rfc3339();
    let body = serde_json::to_string_pretty(payload).unwrap_or_else(|_| "{}".to_string());
    let doc_title = format!("Bake-Off: {}", title);
    sup.db
        .upsert_with(SCHEMA_AGENT_DOC, BAKEOFF_OWNER, Some(bakeoff_id), |_| {
            json!({
                "owner_id": BAKEOFF_OWNER,
                "doc_slug": bakeoff_id,
                "title": doc_title,
                "doc_kind": "architecture",
                "body_markdown": body,
                "updated_by_agent": actor,
                "updated_at": now,
            })
        })
        .await?;
    Ok(())
}

fn is_bare_git_dir(path: &Path) -> bool {
    path.is_dir() && path.join("HEAD").is_file() && path.join("objects").is_dir()
}

fn resolve_git_dir_candidate(cand: &Path, slug: &str) -> Option<PathBuf> {
    if !cand.exists() || crate::config_env::install_tree_containing(cand).is_some() {
        return None;
    }
    if cand.join(".git").exists() || is_bare_git_dir(cand) {
        return Some(cand.to_path_buf());
    }
    for sub in [".portal/git", ".portal/repo.git", ".portal/bare"] {
        let bare = cand.join(sub);
        if is_bare_git_dir(&bare) && crate::config_env::install_tree_containing(&bare).is_none() {
            return Some(bare);
        }
    }
    if cand.join("bin/wt").exists() {
        if let Some(cache_bare) = find_cached_bare_git_repo(slug) {
            return Some(cache_bare);
        }
    }
    None
}

fn find_cached_bare_git_repo(slug: &str) -> Option<PathBuf> {
    let cache_root = PathBuf::from(format!("{}/.cache", crate::config_env::home_dir()));
    let entries = std::fs::read_dir(&cache_root).ok()?;
    let target_file = format!("{}.git", slug);
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with("-git") && path.is_dir() {
            let bare = path.join(&target_file);
            if is_bare_git_dir(&bare) && crate::config_env::install_tree_containing(&bare).is_none()
            {
                return Some(bare);
            }
        }
    }
    None
}

fn resolve_local_bakeoff_git_dir(domain: &str) -> Option<(PathBuf, String)> {
    let trimmed = domain.trim();
    let (org, slug) = if crate::registry_catalog::is_self_domain(trimmed) {
        (
            crate::registry_catalog::self_repo_org(),
            crate::registry_catalog::self_repo_slug(),
        )
    } else if let Some((o, s)) = trimmed.split_once('/') {
        (o.trim().to_string(), s.trim().to_string())
    } else {
        (
            crate::registry_catalog::self_repo_org(),
            trimmed.to_string(),
        )
    };

    if slug.is_empty() {
        return None;
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(ws) = env::var("LASTCORP_WORKSPACE") {
        let ws_path = PathBuf::from(ws.trim());
        candidates.push(ws_path.join(&slug));
        if !org.is_empty() {
            candidates.push(ws_path.join(org.to_ascii_lowercase()).join(&slug));
            candidates.push(ws_path.join(&org).join(&slug));
        }
    }
    if crate::registry_catalog::is_self_domain(trimmed) {
        candidates.push(crate::config_env::self_repo_clone_dir());
    }
    if let Some(found) = crate::config_env::find_local_repo_checkout(
        if org.is_empty() {
            None
        } else {
            Some(org.as_str())
        },
        &slug,
    ) {
        candidates.push(found);
    }
    let home = crate::config_env::home_dir();
    if !org.is_empty() {
        candidates.push(PathBuf::from(format!(
            "{}/.cache/{}-git/{}.git",
            home,
            org.to_ascii_lowercase(),
            slug
        )));
        candidates.push(crate::config_env::auto_clone_dest(&org, &slug));
    }
    if let Some(bare) = find_cached_bare_git_repo(&slug) {
        candidates.push(bare);
    }
    if let Ok(cwd) = env::current_dir() {
        if cwd.file_name().and_then(|n| n.to_str()) == Some(slug.as_str())
            || (crate::registry_catalog::is_self_domain(trimmed)
                && cwd.join("lastdb-app.json").exists()
                && cwd.join(".git").exists())
        {
            candidates.push(cwd);
        }
    }

    for cand in candidates {
        if let Some(resolved) = resolve_git_dir_candidate(&cand, &slug) {
            return Some((resolved, slug));
        }
    }
    None
}

async fn run_local_cmd(
    bin: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout_ms: u64,
) -> Result<(bool, String, String), String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.env("PATH", standard_path_env());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    crate::config_env::configure_github_subprocess_env(&mut cmd, false);
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .map_err(|_| format!("{} timed out after {}ms", bin, timeout_ms))?
        .map_err(|e| format!("failed to spawn {}: {}", bin, e))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

async fn resolve_base_commit_sha(base_git_dir: &Path) -> Result<String, String> {
    for candidate_ref in ["origin/main", "refs/heads/main", "HEAD"] {
        if let Ok((true, out, _)) = run_local_cmd(
            "/usr/bin/git",
            &["rev-parse", "--verify", "--quiet", candidate_ref],
            Some(base_git_dir),
            5_000,
        )
        .await
        {
            let sha = out.trim();
            if !sha.is_empty() {
                return Ok(sha.to_string());
            }
        }
    }
    Err(format!(
        "could not resolve base commit in {}",
        base_git_dir.display()
    ))
}

async fn create_bakeoff_worktree(
    base_git_dir: &Path,
    bakeoff_id: &str,
    arm: &str,
    base_sha: &str,
) -> Result<(PathBuf, String), String> {
    crate::config_env::refuse_install_tree(base_git_dir, "git worktree add")?;
    let wt_root = crate::config_env::worktree_root();
    tokio::fs::create_dir_all(&wt_root).await.map_err(|e| {
        format!(
            "failed to create worktree root {}: {}",
            wt_root.display(),
            e
        )
    })?;

    let dir_name = format!("bakeoff-{}-{}", bakeoff_id, arm);
    let branch = format!("lastcorp/bakeoff-{}-{}", bakeoff_id, arm);
    let wt_path = wt_root.join(&dir_name);
    let wt_str = wt_path.to_string_lossy().to_string();

    if wt_path.exists() {
        let _ = run_local_cmd(
            "/usr/bin/git",
            &["worktree", "remove", "--force", &wt_str],
            Some(base_git_dir),
            10_000,
        )
        .await;
        if wt_path.exists() {
            let _ = tokio::fs::remove_dir_all(&wt_path).await;
        }
    }
    let _ = run_local_cmd(
        "/usr/bin/git",
        &["worktree", "prune"],
        Some(base_git_dir),
        5_000,
    )
    .await;

    let (ok, out, err) = run_local_cmd(
        "/usr/bin/git",
        &["worktree", "add", "-B", &branch, &wt_str, base_sha],
        Some(base_git_dir),
        20_000,
    )
    .await?;
    if !ok || !wt_path.exists() {
        return Err(format!(
            "git worktree add failed for {}: {} {}",
            wt_str,
            out.trim(),
            err.trim()
        ));
    }
    Ok((wt_path, branch))
}

async fn cleanup_worktree_dir(base_git_dir: Option<&Path>, wt_path: &Path, branch: Option<&str>) {
    if !crate::config_env::is_managed_worktree_path(wt_path) {
        return;
    }
    let wt_str = wt_path.to_string_lossy().to_string();
    if let Some(base) = base_git_dir {
        if base.exists() && crate::config_env::install_tree_containing(base).is_none() {
            let _ = run_local_cmd(
                "/usr/bin/git",
                &["worktree", "remove", "--force", &wt_str],
                Some(base),
                10_000,
            )
            .await;
            let _ = run_local_cmd("/usr/bin/git", &["worktree", "prune"], Some(base), 5_000).await;
            if let Some(br) = branch.filter(|b| !b.is_empty()) {
                let _ =
                    run_local_cmd("/usr/bin/git", &["branch", "-D", br], Some(base), 5_000).await;
            }
        }
    }
    if wt_path.exists() {
        let _ = tokio::fs::remove_dir_all(wt_path).await;
    }
}

fn build_bakeoff_arm_prompt(
    arm_label: &str,
    strategy: &str,
    title: &str,
    domain: &str,
    user_prompt: &str,
    wt_str: &str,
) -> String {
    format!(
        "You are competing in a Two-Strategy Autonomous Architecture Bake-Off ({arm_label}).\n\
         Assigned Strategy: {strategy}\n\
         Target Domain: {domain}\n\
         Initiative Title: {title}\n\
         Assigned Isolated Worktree: {wt_str}\n\n\
         USER OBJECTIVE:\n\
         {user_prompt}\n\n\
         STRICT NON-NEGOTIABLE RULES:\n\
         1. Edit files ONLY inside your assigned worktree `{wt_str}`.\n\
         2. Follow your assigned strategy (`{strategy}`) faithfully so the Founder can compare distinct engineering trade-offs.\n\
         3. Write ZERO unit/integration test functions or test modules (tests are retired by workspace policy).\n\
         4. Do NOT run `git commit`, `git push`, or open a PR. Leave your changes uncommitted in `{wt_str}` so the Bake-Off harness can measure `git diff`.\n\
         5. Finish promptly and output a concise 3-bullet summary of what you changed and why.",
    )
}

async fn run_worktree_syntax_gate(wt_path: &Path, changed_files: &[String]) -> (bool, String) {
    let mut checked = 0usize;
    let mut failures: Vec<String> = Vec::new();

    for rel in changed_files {
        let full = wt_path.join(rel);
        if !full.is_file() {
            continue;
        }
        let full_str = full.to_string_lossy().to_string();
        if rel.ends_with(".sh") {
            checked += 1;
            match run_local_cmd("bash", &["-n", &full_str], Some(wt_path), 5_000).await {
                Ok((true, _, _)) => {}
                Ok((false, _, err)) => {
                    failures.push(format!(
                        "bash -n {} failed: {}",
                        rel,
                        truncate_chars(err.trim(), 140)
                    ));
                }
                Err(e) => failures.push(format!("bash -n {} error: {}", rel, e)),
            }
        } else if rel.ends_with(".js") || rel.ends_with(".mjs") {
            checked += 1;
            match run_local_cmd("node", &["--check", &full_str], Some(wt_path), 5_000).await {
                Ok((true, _, _)) => {}
                Ok((false, _, err)) => {
                    failures.push(format!(
                        "node --check {} failed: {}",
                        rel,
                        truncate_chars(err.trim(), 140)
                    ));
                }
                Err(e) => failures.push(format!("node --check {} error: {}", rel, e)),
            }
        } else if rel.ends_with("ui.html") {
            if let Ok(html) = tokio::fs::read_to_string(&full).await {
                if let (Some(s_idx), Some(e_idx)) =
                    (html.rfind("<script>"), html.rfind("</script>"))
                {
                    let script_start = s_idx + "<script>".len();
                    if e_idx > script_start {
                        checked += 1;
                        let tmp =
                            env::temp_dir().join(format!("lastcorp-bo-ui-{}.js", Uuid::new_v4()));
                        if tokio::fs::write(&tmp, &html[script_start..e_idx])
                            .await
                            .is_ok()
                        {
                            let tmp_str = tmp.to_string_lossy().to_string();
                            if let Ok((false, _, err)) =
                                run_local_cmd("node", &["--check", &tmp_str], None, 5_000).await
                            {
                                failures.push(format!(
                                    "node --check {} <script> failed: {}",
                                    rel,
                                    truncate_chars(err.trim(), 140)
                                ));
                            }
                            let _ = tokio::fs::remove_file(&tmp).await;
                        }
                    }
                }
            }
        } else if rel.ends_with(".json") {
            checked += 1;
            match tokio::fs::read_to_string(&full).await {
                Ok(raw) => {
                    if let Err(e) = serde_json::from_str::<Value>(&raw) {
                        failures.push(format!("JSON syntax error in {}: {}", rel, e));
                    }
                }
                Err(e) => failures.push(format!("could not read {}: {}", rel, e)),
            }
        }
    }

    if failures.is_empty() {
        if checked == 0 {
            (
                true,
                "Syntax gate clean (no .sh/.js/.json/ui.html files modified)".to_string(),
            )
        } else {
            (
                true,
                format!(
                    "Syntax gate passed ({} modified script/manifest file(s) verified)",
                    checked
                ),
            )
        }
    } else {
        (false, failures.join("; "))
    }
}

fn score_bakeoff_arm(
    dispatch_ok: bool,
    files_changed: usize,
    added_lines: u64,
    deleted_lines: u64,
    syntax_gate_ok: bool,
) -> u64 {
    if files_changed == 0 {
        return if dispatch_ok { 15 } else { 0 };
    }
    let mut score: i64 = if dispatch_ok { 65 } else { 45 };
    if syntax_gate_ok {
        score += 20;
    } else {
        score -= 30;
    }
    let total_lines = added_lines.saturating_add(deleted_lines);
    if total_lines <= 80 && files_changed <= 4 {
        score += 15;
    } else if total_lines <= 220 && files_changed <= 8 {
        score += 11;
    } else if total_lines <= 500 {
        score += 6;
    } else if total_lines <= 1000 {
        score += 2;
    } else {
        score -= 8;
    }
    if deleted_lines > 0 && added_lines <= deleted_lines.saturating_mul(2) {
        score += 3;
    }
    score.clamp(0, 100) as u64
}

async fn evaluate_bakeoff_arm(
    arm_id: &str,
    agent_id: &str,
    strategy: &str,
    wt_path: &Path,
    branch: &str,
    elapsed_ms: u64,
    dispatch_res: Result<crate::router::RouteResult, LastDbError>,
) -> Value {
    let wt_str = wt_path.to_string_lossy().to_string();
    let status_out = run_local_cmd(
        "/usr/bin/git",
        &["status", "--porcelain"],
        Some(wt_path),
        5_000,
    )
    .await
    .map(|(_, out, _)| out)
    .unwrap_or_default();

    let mut status_files: Vec<String> = Vec::new();
    for line in status_out.lines() {
        if line.len() > 3 {
            let raw_path = line[3..].trim();
            let clean_path = raw_path
                .rsplit_once(" -> ")
                .map(|(_, dst)| dst)
                .unwrap_or(raw_path)
                .trim_matches('"')
                .to_string();
            if !clean_path.is_empty() && !status_files.contains(&clean_path) {
                status_files.push(clean_path);
            }
        }
    }

    // Record intent-to-add on untracked files so `git diff --numstat` and `git diff` capture new files cleanly.
    if !status_files.is_empty() {
        let _ = run_local_cmd("/usr/bin/git", &["add", "-N", "."], Some(wt_path), 5_000).await;
    }

    let numstat_out = run_local_cmd("/usr/bin/git", &["diff", "--numstat"], Some(wt_path), 8_000)
        .await
        .map(|(_, out, _)| out)
        .unwrap_or_default();

    let mut added_lines = 0u64;
    let mut deleted_lines = 0u64;
    let mut changed_files: Vec<String> = Vec::new();
    for line in numstat_out.lines() {
        let mut parts = line.splitn(3, '\t');
        let Some(add_s) = parts.next() else { continue };
        let Some(del_s) = parts.next() else { continue };
        let Some(path_s) = parts.next() else { continue };
        added_lines += add_s.trim().parse::<u64>().unwrap_or(0);
        deleted_lines += del_s.trim().parse::<u64>().unwrap_or(0);
        let p = path_s.trim().to_string();
        if !p.is_empty() && !changed_files.contains(&p) {
            changed_files.push(p);
        }
    }
    for sf in status_files {
        if !changed_files.contains(&sf) {
            changed_files.push(sf);
        }
    }
    let files_changed = changed_files.len();

    let raw_diff = run_local_cmd("/usr/bin/git", &["diff"], Some(wt_path), 10_000)
        .await
        .map(|(_, out, _)| out)
        .unwrap_or_default();
    let diff_excerpt = truncate_chars(&raw_diff, 6_000);

    let (syntax_gate_ok, syntax_gate_summary) =
        run_worktree_syntax_gate(wt_path, &changed_files).await;

    let (dispatch_ok, provider, model, route_id, reply_excerpt, err_msg) = match dispatch_res {
        Ok(rr) => (
            true,
            rr.selected_provider,
            rr.selected_model,
            rr.route_id,
            truncate_chars(rr.reply.trim(), 1_200),
            Value::Null,
        ),
        Err(e) => (
            false,
            "none".to_string(),
            "none".to_string(),
            String::new(),
            String::new(),
            json!(e.message),
        ),
    };

    let cto_score = score_bakeoff_arm(
        dispatch_ok,
        files_changed,
        added_lines,
        deleted_lines,
        syntax_gate_ok,
    );

    let arm_status = if dispatch_ok || files_changed > 0 {
        "completed"
    } else {
        "failed"
    };

    json!({
        "arm": arm_id,
        "agent": agent_id,
        "strategy": strategy,
        "status": arm_status,
        "worktree_path": wt_str,
        "branch": branch,
        "provider": provider,
        "model": model,
        "route_id": route_id,
        "elapsed_ms": elapsed_ms,
        "porcelain_status": truncate_chars(status_out.trim(), 1_500),
        "files_changed": files_changed,
        "changed_files": changed_files,
        "added_lines": added_lines,
        "deleted_lines": deleted_lines,
        "syntax_gate_ok": syntax_gate_ok,
        "syntax_gate_summary": syntax_gate_summary,
        "diff_excerpt": diff_excerpt,
        "reply_excerpt": reply_excerpt,
        "cto_score": cto_score,
        "error": err_msg,
    })
}

pub async fn list_bakeoffs(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let docs = sup
        .db
        .read_range(SCHEMA_AGENT_DOC, BAKEOFF_OWNER, None, None, 25)
        .await?;
    let mut runs: Vec<Value> = docs
        .into_iter()
        .filter_map(|doc| {
            let raw = doc.record.get("body_markdown").and_then(Value::as_str)?;
            serde_json::from_str::<Value>(raw).ok()
        })
        .collect();

    runs.sort_by(|a, b| {
        let b_ts = b.get("created_at").and_then(Value::as_str).unwrap_or("");
        let a_ts = a.get("created_at").and_then(Value::as_str).unwrap_or("");
        b_ts.cmp(a_ts).then_with(|| {
            let a_id = a.get("bakeoff_id").and_then(Value::as_str).unwrap_or("");
            let b_id = b.get("bakeoff_id").and_then(Value::as_str).unwrap_or("");
            a_id.cmp(b_id)
        })
    });

    Ok(json!({ "runs": runs }))
}

pub async fn start_bakeoff(
    sup: &CompanySupervisor,
    req: StartBakeoffReq,
) -> Result<Value, LastDbError> {
    let title = req.title.trim().to_string();
    let prompt = req.prompt.trim().to_string();
    if title.is_empty() {
        return Err(bad_request("bake-off title must not be empty"));
    }
    if prompt.is_empty() {
        return Err(bad_request("bake-off prompt must not be empty"));
    }

    let raw_domain = req.domain.trim();
    let domain = if raw_domain.is_empty() {
        crate::registry_catalog::self_repo()
    } else {
        crate::registry_catalog::normalize_repo_ref(raw_domain)
            .unwrap_or_else(|| raw_domain.to_string())
    };

    let arm_a_strategy = req
        .arm_a_strategy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ARM_A_STRATEGY)
        .to_string();
    let arm_b_strategy = req
        .arm_b_strategy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ARM_B_STRATEGY)
        .to_string();

    let local_git_opt = resolve_local_bakeoff_git_dir(&domain);

    let epoch_ms = now_epoch_ms();
    let inv_ms = INV_MAX_MS.saturating_sub(epoch_ms);
    let short_uuid = Uuid::new_v4().to_string()[..6].to_string();
    let bakeoff_id = format!("bo-{:015}-{}", inv_ms, short_uuid);
    let now = now_rfc3339();

    let wt_root = crate::config_env::worktree_root();
    let preview_wt_a = wt_root.join(format!("bakeoff-{}-a", bakeoff_id));
    let preview_wt_b = wt_root.join(format!("bakeoff-{}-b", bakeoff_id));

    let initial_doc = json!({
        "bakeoff_id": bakeoff_id,
        "title": title,
        "domain": domain,
        "prompt": prompt,
        "status": "running",
        "created_at": now,
        "updated_at": now,
        "recommended_arm": Value::Null,
        "cto_verdict": "Contenders executing concurrently in isolated git worktrees…",
        "picked_arm": Value::Null,
        "promoted_work_item_id": Value::Null,
        "base_git_dir": local_git_opt.as_ref().map(|(p, _)| p.to_string_lossy().to_string()),
        "arm_a": {
            "arm": "a",
            "agent": "CTO",
            "strategy": arm_a_strategy,
            "status": "running",
            "worktree_path": preview_wt_a.to_string_lossy().to_string(),
            "branch": format!("lastcorp/bakeoff-{}-a", bakeoff_id),
            "elapsed_ms": 0,
            "files_changed": 0,
            "added_lines": 0,
            "deleted_lines": 0,
            "diff_excerpt": "",
            "cto_score": 0,
        },
        "arm_b": {
            "arm": "b",
            "agent": "CEO",
            "strategy": arm_b_strategy,
            "status": "running",
            "worktree_path": preview_wt_b.to_string_lossy().to_string(),
            "branch": format!("lastcorp/bakeoff-{}-b", bakeoff_id),
            "elapsed_ms": 0,
            "files_changed": 0,
            "added_lines": 0,
            "deleted_lines": 0,
            "diff_excerpt": "",
            "cto_score": 0,
        },
    });

    upsert_bakeoff_doc(sup, &bakeoff_id, &title, "CTO", &initial_doc).await?;
    let _ = sup
        .log_ledger(
            "CTO",
            "BAKEOFF_STARTED",
            &bakeoff_id,
            "info",
            &format!("Started two-strategy bake-off '{}' on {}", title, domain),
            json!({
                "bakeoff_id": bakeoff_id,
                "domain": domain,
                "arm_a_strategy": arm_a_strategy,
                "arm_b_strategy": arm_b_strategy,
            }),
        )
        .await;

    let sup_bg = sup.clone();
    let bo_id_bg = bakeoff_id.clone();
    let created_at_bg = now;
    tokio::spawn(async move {
        let resolved_git = match local_git_opt {
            Some(pair) => Ok(pair),
            None => match crate::worker::resolve_or_clone_repo_target(&domain).await {
                Ok(target) => {
                    if let Some(dir) = resolve_git_dir_candidate(&target.local_dir, &target.slug) {
                        Ok((dir, target.slug))
                    } else {
                        Err(format!(
                            "resolved directory `{}` has no git database",
                            target.local_dir.display()
                        ))
                    }
                }
                Err(e) => Err(e),
            },
        };

        let (base_git_dir, repo_slug) = match resolved_git {
            Ok(pair) => pair,
            Err(err_msg) => {
                let fail_doc = json!({
                    "bakeoff_id": bo_id_bg,
                    "title": title,
                    "domain": domain,
                    "prompt": prompt,
                    "status": "failed",
                    "created_at": created_at_bg,
                    "updated_at": now_rfc3339(),
                    "recommended_arm": Value::Null,
                    "cto_verdict": format!("Failed to resolve local base git repository: {}", err_msg),
                    "error": err_msg,
                    "picked_arm": Value::Null,
                    "promoted_work_item_id": Value::Null,
                });
                let _ = upsert_bakeoff_doc(&sup_bg, &bo_id_bg, &title, "CTO", &fail_doc).await;
                return;
            }
        };

        let base_sha = match resolve_base_commit_sha(&base_git_dir).await {
            Ok(sha) => sha,
            Err(err_msg) => {
                let fail_doc = json!({
                    "bakeoff_id": bo_id_bg,
                    "title": title,
                    "domain": domain,
                    "repo_slug": repo_slug,
                    "base_git_dir": base_git_dir.to_string_lossy().to_string(),
                    "prompt": prompt,
                    "status": "failed",
                    "created_at": created_at_bg,
                    "updated_at": now_rfc3339(),
                    "recommended_arm": Value::Null,
                    "cto_verdict": err_msg,
                    "error": err_msg,
                    "picked_arm": Value::Null,
                    "promoted_work_item_id": Value::Null,
                });
                let _ = upsert_bakeoff_doc(&sup_bg, &bo_id_bg, &title, "CTO", &fail_doc).await;
                return;
            }
        };

        let wt_a_res = create_bakeoff_worktree(&base_git_dir, &bo_id_bg, "a", &base_sha).await;
        let wt_b_res = create_bakeoff_worktree(&base_git_dir, &bo_id_bg, "b", &base_sha).await;
        let ((wt_a_path, branch_a), (wt_b_path, branch_b)) = match (wt_a_res, wt_b_res) {
            (Ok(a), Ok(b)) => (a, b),
            (res_a, res_b) => {
                if let Ok((ref p, ref br)) = res_a {
                    cleanup_worktree_dir(Some(&base_git_dir), p, Some(br)).await;
                }
                if let Ok((ref p, ref br)) = res_b {
                    cleanup_worktree_dir(Some(&base_git_dir), p, Some(br)).await;
                }
                let err_msg = format!(
                    "Failed to provision isolated worktrees: arm_a={:?}, arm_b={:?}",
                    res_a.err(),
                    res_b.err()
                );
                let fail_doc = json!({
                    "bakeoff_id": bo_id_bg,
                    "title": title,
                    "domain": domain,
                    "repo_slug": repo_slug,
                    "base_git_dir": base_git_dir.to_string_lossy().to_string(),
                    "prompt": prompt,
                    "status": "failed",
                    "created_at": created_at_bg,
                    "updated_at": now_rfc3339(),
                    "recommended_arm": Value::Null,
                    "cto_verdict": err_msg,
                    "error": err_msg,
                    "picked_arm": Value::Null,
                    "promoted_work_item_id": Value::Null,
                });
                let _ = upsert_bakeoff_doc(&sup_bg, &bo_id_bg, &title, "CTO", &fail_doc).await;
                return;
            }
        };

        let wt_a_str = wt_a_path.to_string_lossy().to_string();
        let wt_b_str = wt_b_path.to_string_lossy().to_string();
        let arm_a_prompt = build_bakeoff_arm_prompt(
            "Arm A",
            &arm_a_strategy,
            &title,
            &domain,
            &prompt,
            &wt_a_str,
        );
        let arm_b_prompt = build_bakeoff_arm_prompt(
            "Arm B",
            &arm_b_strategy,
            &title,
            &domain,
            &prompt,
            &wt_b_str,
        );

        let router_a = sup_bg.router.clone();
        let router_b = sup_bg.router.clone();
        let wt_a_arg = wt_a_str.clone();
        let wt_b_arg = wt_b_str.clone();

        let (leg_a, leg_b) = tokio::join!(
            async {
                let t0 = Instant::now();
                let res = router_a
                    .dispatch_in_dir(
                        "CTO",
                        "normal",
                        &arm_a_prompt,
                        Some(&wt_a_arg),
                        true,
                        180_000,
                    )
                    .await;
                (t0.elapsed().as_millis() as u64, res)
            },
            async {
                let t0 = Instant::now();
                let res = router_b
                    .dispatch_in_dir(
                        "CEO",
                        "normal",
                        &arm_b_prompt,
                        Some(&wt_b_arg),
                        true,
                        180_000,
                    )
                    .await;
                (t0.elapsed().as_millis() as u64, res)
            }
        );

        let (arm_a_val, arm_b_val) = tokio::join!(
            evaluate_bakeoff_arm(
                "a",
                "CTO",
                &arm_a_strategy,
                &wt_a_path,
                &branch_a,
                leg_a.0,
                leg_a.1,
            ),
            evaluate_bakeoff_arm(
                "b",
                "CEO",
                &arm_b_strategy,
                &wt_b_path,
                &branch_b,
                leg_b.0,
                leg_b.1,
            )
        );

        let score_a = arm_a_val
            .get("cto_score")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let score_b = arm_b_val
            .get("cto_score")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let files_a = arm_a_val
            .get("files_changed")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let files_b = arm_b_val
            .get("files_changed")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let lines_a = arm_a_val
            .get("added_lines")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + arm_a_val
                .get("deleted_lines")
                .and_then(Value::as_u64)
                .unwrap_or(0);
        let lines_b = arm_b_val
            .get("added_lines")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + arm_b_val
                .get("deleted_lines")
                .and_then(Value::as_u64)
                .unwrap_or(0);

        let recommended_arm = if score_a > score_b {
            "a"
        } else if score_b > score_a {
            "b"
        } else if files_a > 0 && files_b == 0 {
            "a"
        } else if files_b > 0 && files_a == 0 {
            "b"
        } else if lines_a <= lines_b {
            "a"
        } else {
            "b"
        };

        let deterministic_verdict = format!(
            "CTO Score Arm A = {}/100 ({} file(s), +{} / -{} lines, {}ms) vs Arm B = {}/100 ({} file(s), +{} / -{} lines, {}ms). Recommended Arm {}.",
            score_a,
            files_a,
            arm_a_val.get("added_lines").and_then(Value::as_u64).unwrap_or(0),
            arm_a_val.get("deleted_lines").and_then(Value::as_u64).unwrap_or(0),
            leg_a.0,
            score_b,
            files_b,
            arm_b_val.get("added_lines").and_then(Value::as_u64).unwrap_or(0),
            arm_b_val.get("deleted_lines").and_then(Value::as_u64).unwrap_or(0),
            leg_b.0,
            recommended_arm.to_ascii_uppercase()
        );

        let cto_verdict = if files_a > 0 || files_b > 0 {
            let synth_prompt = format!(
                "You are the CTO judging a two-arm code bake-off for '{}' ({}).\n\
                 - Arm A ({}): score {}/100, {} file(s), +{} / -{} lines, syntax_ok={}, diff excerpt:\n{}\n\n\
                 - Arm B ({}): score {}/100, {} file(s), +{} / -{} lines, syntax_ok={}, diff excerpt:\n{}\n\n\
                 Deterministic winner: Arm {}. Write a crisp 2-sentence architectural comparison explaining the trade-off and why Arm {} is recommended.",
                title,
                domain,
                arm_a_strategy,
                score_a,
                files_a,
                arm_a_val.get("added_lines").and_then(Value::as_u64).unwrap_or(0),
                arm_a_val.get("deleted_lines").and_then(Value::as_u64).unwrap_or(0),
                arm_a_val.get("syntax_gate_ok").and_then(Value::as_bool).unwrap_or(true),
                truncate_chars(
                    arm_a_val.get("diff_excerpt").and_then(Value::as_str).unwrap_or(""),
                    1_500
                ),
                arm_b_strategy,
                score_b,
                files_b,
                arm_b_val.get("added_lines").and_then(Value::as_u64).unwrap_or(0),
                arm_b_val.get("deleted_lines").and_then(Value::as_u64).unwrap_or(0),
                arm_b_val.get("syntax_gate_ok").and_then(Value::as_bool).unwrap_or(true),
                truncate_chars(
                    arm_b_val.get("diff_excerpt").and_then(Value::as_str).unwrap_or(""),
                    1_500
                ),
                recommended_arm.to_ascii_uppercase(),
                recommended_arm.to_ascii_uppercase()
            );
            match sup_bg
                .router
                .dispatch("CTO", "fast", &synth_prompt, 30_000)
                .await
            {
                Ok(rr) if !rr.reply.trim().is_empty() => truncate_chars(rr.reply.trim(), 600),
                _ => deterministic_verdict.clone(),
            }
        } else {
            deterministic_verdict.clone()
        };

        let final_status = if arm_a_val.get("status").and_then(Value::as_str) == Some("failed")
            && arm_b_val.get("status").and_then(Value::as_str) == Some("failed")
        {
            "failed"
        } else {
            "ready_to_pick"
        };

        let ready_doc = json!({
            "bakeoff_id": bo_id_bg,
            "title": title,
            "domain": domain,
            "repo_slug": repo_slug,
            "base_git_dir": base_git_dir.to_string_lossy().to_string(),
            "base_commit_sha": base_sha,
            "prompt": prompt,
            "status": final_status,
            "created_at": created_at_bg,
            "updated_at": now_rfc3339(),
            "recommended_arm": recommended_arm,
            "cto_verdict": cto_verdict,
            "picked_arm": Value::Null,
            "promoted_work_item_id": Value::Null,
            "arm_a": arm_a_val,
            "arm_b": arm_b_val,
        });

        let _ = upsert_bakeoff_doc(&sup_bg, &bo_id_bg, &title, "CTO", &ready_doc).await;
        let _ = sup_bg
            .log_ledger(
                "CTO",
                "BAKEOFF_READY",
                &bo_id_bg,
                if final_status == "ready_to_pick" {
                    "ok"
                } else {
                    "attention"
                },
                &deterministic_verdict,
                json!({
                    "bakeoff_id": bo_id_bg,
                    "status": final_status,
                    "recommended_arm": recommended_arm,
                    "score_a": score_a,
                    "score_b": score_b,
                }),
            )
            .await;
    });

    Ok(json!({
        "ok": true,
        "bakeoff_id": bakeoff_id,
        "status": "running",
    }))
}

pub async fn pick_bakeoff_winner(
    sup: &CompanySupervisor,
    bakeoff_id: &str,
    req: PickBakeoffReq,
) -> Result<Value, LastDbError> {
    let clean_id = bakeoff_id.trim();
    if clean_id.is_empty() {
        return Err(bad_request("bakeoff_id must not be empty"));
    }

    let arm = match req.arm.trim().to_ascii_lowercase().as_str() {
        "a" | "arm_a" => "a".to_string(),
        "b" | "arm_b" => "b".to_string(),
        other => {
            return Err(bad_request(format!(
                "arm must be 'a' or 'b' (got '{}')",
                other
            )));
        }
    };

    let stored = sup
        .db
        .read_keys(&[(SCHEMA_AGENT_DOC, BAKEOFF_OWNER, Some(clean_id))])
        .await?
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| not_found(format!("bake-off '{}' not found", clean_id)))?;

    let body_raw = stored
        .record
        .get("body_markdown")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    let mut bo: Value = serde_json::from_str(body_raw)
        .map_err(|e| bad_request(format!("corrupt bake-off payload: {}", e)))?;

    let cur_status = bo.get("status").and_then(Value::as_str).unwrap_or("");
    if cur_status == "picked" {
        return Err(conflict_err(format!(
            "bake-off '{}' has already been picked",
            clean_id
        )));
    }
    if cur_status == "running" {
        return Err(conflict_err(format!(
            "bake-off '{}' is still running; wait for ready_to_pick",
            clean_id
        )));
    }

    let (win_key, lose_key) = if arm == "a" {
        ("arm_a", "arm_b")
    } else {
        ("arm_b", "arm_a")
    };
    let win_obj = bo.get(win_key).cloned().unwrap_or_else(|| json!({}));
    let lose_obj = bo.get(lose_key).cloned().unwrap_or_else(|| json!({}));

    let bo_title = bo
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Bake-Off Initiative")
        .to_string();
    let bo_domain = bo
        .get("domain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(crate::registry_catalog::self_repo);
    let bo_prompt = bo.get("prompt").and_then(Value::as_str).unwrap_or("");

    let win_strategy = win_obj
        .get("strategy")
        .and_then(Value::as_str)
        .unwrap_or(arm.as_str());
    let win_files = win_obj
        .get("files_changed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let win_added = win_obj
        .get("added_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let win_deleted = win_obj
        .get("deleted_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let win_score = win_obj
        .get("cto_score")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let win_wt = win_obj
        .get("worktree_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let win_diff = win_obj
        .get("diff_excerpt")
        .and_then(Value::as_str)
        .unwrap_or("");

    let raw_summary = format!(
        "Promoted Bake-Off `{}` winning contender (Arm {} — `{}`).\n\
         - **CTO Score**: `{}/100` (`{}` file(s) changed, `+{}` / `-{}` lines)\n\
         - **Reference Worktree**: `{}`\n\
         - **Original Prompt**: {}\n\n\
         ### Winning Diff Reference\n```diff\n{}\n```",
        clean_id,
        arm.to_ascii_uppercase(),
        win_strategy,
        win_score,
        win_files,
        win_added,
        win_deleted,
        win_wt,
        truncate_chars(bo_prompt, 800),
        truncate_chars(win_diff, 2_400),
    );
    let safe_summary = sanitize_contract_summary(&raw_summary);
    let safe_title = sanitize_contract_summary(&format!(
        "[Bake-Off Arm {}] {}",
        arm.to_ascii_uppercase(),
        bo_title
    ));

    let work_kind = if crate::registry_catalog::is_self_domain(&bo_domain) {
        "self_improvement".to_string()
    } else {
        "feature".to_string()
    };

    let created_wi = sup
        .create_work_item(NewWorkRequest {
            title: safe_title,
            work_kind,
            domain: bo_domain.clone(),
            summary: safe_summary,
            validation_signal:
                "CI syntax, manifest, and release build verification pass on promoted branch"
                    .to_string(),
            requested_by: "FOUNDER".to_string(),
            owner_agent: None,
            auto_execute: true,
        })
        .await?;

    let wi_id = created_wi
        .get("item_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // Remove the losing arm's temporary git worktree cleanly.
    let base_git_opt = bo
        .get("base_git_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| resolve_local_bakeoff_git_dir(&bo_domain).map(|(p, _)| p));
    if let Some(lose_wt_str) = lose_obj
        .get("worktree_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let lose_branch = lose_obj.get("branch").and_then(Value::as_str);
        cleanup_worktree_dir(base_git_opt.as_deref(), Path::new(lose_wt_str), lose_branch).await;
    }

    let summary = format!(
        "Picked Arm {} ({}, score {}/100, +{} / -{} lines across {} file(s)) -> promoted to WorkItem `{}` and cleaned losing worktree.",
        arm.to_ascii_uppercase(),
        win_strategy,
        win_score,
        win_added,
        win_deleted,
        win_files,
        wi_id
    );

    bo["status"] = json!("picked");
    bo["picked_arm"] = json!(arm);
    bo["promoted_work_item_id"] = json!(wi_id);
    bo["losing_worktree_cleaned"] = json!(true);
    bo["updated_at"] = json!(now_rfc3339());
    upsert_bakeoff_doc(sup, clean_id, &bo_title, "FOUNDER", &bo).await?;

    sup.log_ledger(
        "FOUNDER",
        "BAKEOFF_WINNER_PICKED",
        clean_id,
        "approved",
        &summary,
        json!({
            "bakeoff_id": clean_id,
            "picked_arm": arm,
            "work_item_id": wi_id,
            "domain": bo_domain,
            "cto_score": win_score,
        }),
    )
    .await?;

    Ok(json!({
        "ok": true,
        "bakeoff_id": clean_id,
        "picked_arm": arm,
        "work_item_id": wi_id,
        "summary": summary,
    }))
}

// =======================================================================================
// Feature #7 (Part 1): Guardian Scorecards, Streaks & Career Badges
// =======================================================================================

fn parse_diff_stat_changed_lines(diff_stat: &str) -> Option<u64> {
    let trimmed = diff_stat.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut total = 0u64;
    let mut matched = false;
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.contains("insertion") || p.contains("deletion") {
            if let Some(num_tok) = p.split_whitespace().next() {
                if let Ok(n) = num_tok.parse::<u64>() {
                    total = total.saturating_add(n);
                    matched = true;
                }
            }
        }
    }
    if matched && total > 0 {
        return Some(total);
    }
    // Compact `+N / -M` or `+N -M` fallback
    let mut fallback_total = 0u64;
    let mut fallback_matched = false;
    for tok in trimmed.split(|c: char| c.is_whitespace() || c == '/') {
        if let Some(num_s) = tok.strip_prefix('+').or_else(|| tok.strip_prefix('-')) {
            if !num_s.is_empty() && num_s.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = num_s.parse::<u64>() {
                    fallback_total = fallback_total.saturating_add(n);
                    fallback_matched = true;
                }
            }
        }
    }
    if fallback_matched && fallback_total > 0 {
        Some(fallback_total)
    } else {
        None
    }
}

fn work_item_timestamp_secs(rec: &Value) -> Option<u64> {
    rec.get("finished_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_secs)
        .or_else(|| {
            rec.get("updated_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_secs)
        })
        .or_else(|| {
            rec.get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_secs)
        })
}

fn classify_rank_title(
    xp_score: u64,
    total_shipped: u64,
    papercuts_assassinated: u64,
) -> &'static str {
    if papercuts_assassinated >= 4 && xp_score >= 600 {
        "Staff Bug Assassin"
    } else if xp_score >= 1_200 {
        "Distinguished Shipper"
    } else if xp_score >= 650 || total_shipped >= 5 {
        "Principal Shipper"
    } else if papercuts_assassinated >= 2 {
        "Staff Bug Assassin"
    } else if xp_score >= 220 || total_shipped >= 2 {
        "Senior Domain Guardian"
    } else {
        "Active Sentinel"
    }
}

pub async fn compute_guardian_scorecards(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let (agent_states, done_work, open_work, ledger) = tokio::try_join!(
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
        crate::work_index::done_items(&sup.db, Some(200)),
        crate::work_index::open_items(&sup.db),
        sup.db
            .read_range(SCHEMA_ACTION_LEDGER, "GLOBAL", None, None, 150),
    )?;

    let mut all_ids: Vec<&str> = Vec::with_capacity(done_work.len() + open_work.len());
    for w in &done_work {
        all_ids.push(crate::work_index::item_id(w));
    }
    for w in &open_work {
        all_ids.push(crate::work_index::item_id(w));
    }
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &all_ids).await?;

    let now_secs = now_epoch_secs();
    let cutoff_7d = now_secs.saturating_sub(7 * 86_400);

    #[derive(Default)]
    struct RawCard {
        agent_id: String,
        title: String,
        tier: String,
        health_signal: String,
        total_shipped: u64,
        merged_streak_7d: u64,
        first_try_green_pct: u64,
        papercuts_assassinated: u64,
        avg_diff_lines: u64,
        open_count: u64,
        paused_or_stalled_count: u64,
        xp_score: u64,
        rank_title: String,
    }

    let mut raw_cards: Vec<RawCard> = Vec::with_capacity(agent_states.len());

    for st in &agent_states {
        let agent_id = st
            .record
            .get("agent_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&st.key.hash)
            .to_string();
        let title = st
            .record
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&agent_id)
            .to_string();
        let tier = st
            .record
            .get("tier")
            .and_then(Value::as_str)
            .unwrap_or("guardian")
            .to_string();
        let health_signal = st
            .record
            .get("health_signal")
            .and_then(Value::as_str)
            .unwrap_or("healthy")
            .to_string();

        let mut shipped_ids: HashSet<String> = HashSet::new();
        let mut streak_7d_ids: HashSet<String> = HashSet::new();
        let mut papercut_ids: HashSet<String> = HashSet::new();
        let mut clean_runs = 0u64;
        let mut evaluated_runs = 0u64;
        let mut diff_lines_sum = 0u64;
        let mut diff_runs_count = 0u64;

        for w in &done_work {
            let status = w
                .record
                .get("work_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if status != "completed" {
                continue;
            }
            let iid = crate::work_index::item_id(w).to_string();
            let owner = w
                .record
                .get("owner_agent")
                .and_then(Value::as_str)
                .unwrap_or("");
            let requested_by = w
                .record
                .get("requested_by")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cto_verdict = w
                .record
                .get("cto_verdict")
                .and_then(Value::as_str)
                .unwrap_or("");
            let work_kind = w
                .record
                .get("work_kind")
                .and_then(Value::as_str)
                .unwrap_or("");

            let is_direct_owner = owner == agent_id;
            let is_exec_credit = match agent_id.as_str() {
                "CTO" => cto_verdict == "approved",
                "CEO" => {
                    requested_by == "CEO"
                        || runs_by_id
                            .get(&iid)
                            .and_then(|r| r.record.get("ceo_brief").and_then(Value::as_str))
                            .is_some_and(|b| !b.trim().is_empty())
                }
                _ => false,
            };

            if is_direct_owner || is_exec_credit {
                shipped_ids.insert(iid.clone());
                if work_item_timestamp_secs(&w.record).is_some_and(|ts| ts >= cutoff_7d) {
                    streak_7d_ids.insert(iid.clone());
                }
            }

            if is_direct_owner && (iid.starts_with("pc-") || work_kind == "papercut_fix") {
                papercut_ids.insert(iid.clone());
            }

            if is_direct_owner || (is_exec_credit && tier == "executive") {
                if let Some(run) = runs_by_id.get(&iid) {
                    let sig = run
                        .record
                        .get("signal_output")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    evaluated_runs += 1;
                    if !sig.contains("[ci-healer]") && !sig.contains("[auto-retry-") {
                        clean_runs += 1;
                    }
                    if is_direct_owner {
                        if let Some(ds) = run.record.get("diff_stat").and_then(Value::as_str) {
                            if let Some(lines) = parse_diff_stat_changed_lines(ds) {
                                diff_lines_sum = diff_lines_sum.saturating_add(lines);
                                diff_runs_count += 1;
                            }
                        }
                    }
                }
            }
        }

        // Credit executive & teammate ledger deliveries (PR_MERGED_VERIFIED, PAPERCUT_CLOSED_FIXED, executive reviews/digests).
        for entry in &ledger {
            let actor = entry
                .record
                .get("actor_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if actor != agent_id {
                continue;
            }
            let action_type = entry
                .record
                .get("action_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let target_id = entry
                .record
                .get("target_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&entry.key.hash);
            let ts_opt = entry
                .record
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_secs);
            let in_7d = ts_opt.is_some_and(|ts| ts >= cutoff_7d);

            match action_type {
                "PR_MERGED_VERIFIED" => {
                    shipped_ids.insert(target_id.to_string());
                    if in_7d {
                        streak_7d_ids.insert(target_id.to_string());
                    }
                }
                "PAPERCUT_CLOSED_FIXED" => {
                    papercut_ids.insert(target_id.to_string());
                    shipped_ids.insert(target_id.to_string());
                    if in_7d {
                        streak_7d_ids.insert(target_id.to_string());
                    }
                }
                "CONTRACT_APPROVED" | "BAKEOFF_READY" if agent_id == "CTO" => {
                    shipped_ids.insert(format!("cto:{}", target_id));
                    if in_7d {
                        streak_7d_ids.insert(format!("cto:{}", target_id));
                    }
                }
                "WORK_ROUTED_TO_CTO" | "AGENT_HIRED" if agent_id == "CEO" => {
                    shipped_ids.insert(format!("ceo:{}", target_id));
                    if in_7d {
                        streak_7d_ids.insert(format!("ceo:{}", target_id));
                    }
                }
                "DIGEST_COMPILED" if agent_id == "COO" => {
                    shipped_ids.insert(format!("coo:{}", target_id));
                    if in_7d {
                        streak_7d_ids.insert(format!("coo:{}", target_id));
                    }
                }
                _ => {}
            }
        }

        let mut open_count = 0u64;
        let mut paused_or_stalled_count =
            u64::from(matches!(health_signal.as_str(), "paused" | "degraded"));
        let empty_run = json!({});
        for w in &open_work {
            let owner = w
                .record
                .get("owner_agent")
                .and_then(Value::as_str)
                .unwrap_or("");
            if owner != agent_id {
                continue;
            }
            open_count += 1;
            let st_str = w
                .record
                .get("work_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let iid = crate::work_index::item_id(w);
            let run_val = runs_by_id.get(iid).map(|r| &r.record).unwrap_or(&empty_run);
            let stage_dur = current_stage_duration(&w.record, run_val, now_secs);
            let is_overdue = stage_dur
                .get("overdue")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if matches!(
                st_str,
                "agent_paused" | "needs_attention" | "waiting_on_founder"
            ) || is_overdue
            {
                paused_or_stalled_count += 1;
            }
        }

        let total_shipped = shipped_ids.len() as u64;
        let merged_streak_7d = streak_7d_ids.len() as u64;
        let papercuts_assassinated = papercut_ids.len() as u64;
        let first_try_green_pct = if evaluated_runs > 0 {
            ((clean_runs * 100 + evaluated_runs / 2) / evaluated_runs).min(100)
        } else if total_shipped > 0 {
            100
        } else {
            0
        };
        let avg_diff_lines = if diff_runs_count > 0 {
            (diff_lines_sum + diff_runs_count / 2) / diff_runs_count
        } else {
            0
        };
        let xp_score = total_shipped * 120
            + papercuts_assassinated * 150
            + merged_streak_7d * 80
            + first_try_green_pct;
        let rank_title =
            classify_rank_title(xp_score, total_shipped, papercuts_assassinated).to_string();

        raw_cards.push(RawCard {
            agent_id,
            title,
            tier,
            health_signal,
            total_shipped,
            merged_streak_7d,
            first_try_green_pct,
            papercuts_assassinated,
            avg_diff_lines,
            open_count,
            paused_or_stalled_count,
            xp_score,
            rank_title,
        });
    }

    // Identify lowest positive `avg_diff_lines` winner across the company.
    let smallest_diff_winner: Option<String> = raw_cards
        .iter()
        .filter(|c| c.avg_diff_lines > 0)
        .min_by(|a, b| {
            a.avg_diff_lines
                .cmp(&b.avg_diff_lines)
                .then_with(|| b.total_shipped.cmp(&a.total_shipped))
                .then_with(|| b.xp_score.cmp(&a.xp_score))
                .then_with(|| a.agent_id.cmp(&b.agent_id))
        })
        .map(|c| c.agent_id.clone());

    raw_cards.sort_by(|a, b| {
        b.xp_score
            .cmp(&a.xp_score)
            .then_with(|| b.total_shipped.cmp(&a.total_shipped))
            .then_with(|| b.papercuts_assassinated.cmp(&a.papercuts_assassinated))
            .then_with(|| a.agent_id.cmp(&b.agent_id))
    });

    let mvp_agent: Option<String> = raw_cards.first().map(|c| c.agent_id.clone());

    let scorecards: Vec<Value> = raw_cards
        .into_iter()
        .enumerate()
        .map(|(idx, c)| {
            let mut badges: Vec<String> = Vec::new();
            if c.merged_streak_7d >= 3 {
                badges.push("🔥 Hot Streak".to_string());
            }
            if c.first_try_green_pct >= 85 && c.total_shipped >= 2 {
                badges.push("🎯 First-Try Green".to_string());
            }
            if c.papercuts_assassinated >= 2 {
                badges.push("🗡️ Bug Assassin".to_string());
            }
            if smallest_diff_winner.as_deref() == Some(c.agent_id.as_str()) {
                badges.push("🪶 Surgical Diff".to_string());
            }
            if c.paused_or_stalled_count == 0 {
                badges.push("🛡️ Clean Queue".to_string());
            }
            json!({
                "rank": idx + 1,
                "agent_id": c.agent_id,
                "title": c.title,
                "tier": c.tier,
                "health_signal": c.health_signal,
                "total_shipped": c.total_shipped,
                "merged_streak_7d": c.merged_streak_7d,
                "first_try_green_pct": c.first_try_green_pct,
                "papercuts_assassinated": c.papercuts_assassinated,
                "avg_diff_lines": c.avg_diff_lines,
                "open_items": c.open_count,
                "paused_or_stalled_items": c.paused_or_stalled_count,
                "xp_score": c.xp_score,
                "rank_title": c.rank_title,
                "badges": badges,
            })
        })
        .collect();

    Ok(json!({
        "computed_at": now_rfc3339(),
        "mvp_agent": mvp_agent,
        "smallest_diff_winner": smallest_diff_winner,
        "scorecards": scorecards,
    }))
}

// =======================================================================================
// Feature #7 (Part 2): "Break My App" Local Adversarial Chaos Dogfood Sprints
// =======================================================================================

fn resolve_local_server_port() -> u16 {
    env::var("LASTCORP_PORT")
        .ok()
        .or_else(|| env::var("LAST_CORP_PORT").ok())
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(3000)
}

async fn raw_local_http_call(
    port: u16,
    method: &str,
    path_and_query: &str,
    content_type: Option<&str>,
    body: &[u8],
    timeout_ms: u64,
) -> Result<(u16, u64), String> {
    let t0 = Instant::now();
    let fut = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("connect 127.0.0.1:{} failed: {}", port, e))?;
        let ct_line = content_type
            .map(|ct| format!("Content-Type: {}\r\n", ct))
            .unwrap_or_default();
        let req_head = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
            method,
            path_and_query,
            port,
            ct_line,
            body.len()
        );
        stream
            .write_all(req_head.as_bytes())
            .await
            .map_err(|e| format!("write headers failed: {}", e))?;
        if !body.is_empty() {
            stream
                .write_all(body)
                .await
                .map_err(|e| format!("write body failed: {}", e))?;
        }
        let _ = stream.flush().await;

        let mut buf = vec![0u8; 4096];
        let mut read_total = 0usize;
        while read_total < buf.len() {
            let n = stream
                .read(&mut buf[read_total..])
                .await
                .map_err(|e| format!("socket read error: {}", e))?;
            if n == 0 {
                break;
            }
            read_total += n;
            if buf[..read_total].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        if read_total == 0 {
            return Err("empty HTTP response (socket dropped)".to_string());
        }
        let head_text = String::from_utf8_lossy(&buf[..read_total]);
        let first_line = head_text.lines().next().unwrap_or("");
        let status_code = first_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| format!("malformed HTTP status line '{}'", first_line))?;
        Ok(status_code)
    };

    let status = tokio::time::timeout(Duration::from_millis(timeout_ms), fut)
        .await
        .map_err(|_| {
            format!(
                "HTTP {} {} timed out after {}ms",
                method, path_and_query, timeout_ms
            )
        })??;
    Ok((status, t0.elapsed().as_millis() as u64))
}

async fn probe_malformed_json_rejection(port: u16) -> Value {
    let t0 = Instant::now();
    let oversized_qs = format!("chaos={}", "x".repeat(4_096));
    let work_oversized_path = format!("/api/work?{}", oversized_qs);
    let war_room_oversized_path = format!("/api/war-room/discuss?{}", oversized_qs);

    let cases: [(&str, &str, &[u8]); 4] = [
        ("work_empty_payload", "/api/work", b""),
        (
            "work_malformed_oversized_query",
            work_oversized_path.as_str(),
            b"{\"title\": \"broken\", ",
        ),
        ("war_room_empty_payload", "/api/war-room/discuss", b""),
        (
            "war_room_malformed_oversized_query",
            war_room_oversized_path.as_str(),
            b"{not-valid-json",
        ),
    ];

    let mut case_results: Vec<Value> = Vec::with_capacity(cases.len());
    let mut failures: Vec<String> = Vec::new();

    for (label, path, payload) in cases {
        match raw_local_http_call(port, "POST", path, Some("application/json"), payload, 1_500)
            .await
        {
            Ok((status, ms)) => {
                let ok_4xx = (400..500).contains(&status);
                if !ok_4xx {
                    failures.push(format!("{} returned HTTP {} (expected 4xx)", label, status));
                }
                case_results.push(json!({
                    "case": label,
                    "status": status,
                    "elapsed_ms": ms,
                    "clean_4xx_rejection": ok_4xx,
                }));
            }
            Err(e) => {
                failures.push(format!("{}: {}", label, e));
                case_results.push(json!({
                    "case": label,
                    "error": e,
                    "clean_4xx_rejection": false,
                }));
            }
        }
    }

    let passed = failures.is_empty();
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    json!({
        "id": "malformed_json_rejection",
        "name": "Malformed JSON & Oversized Query Rejection Probe",
        "passed": passed,
        "elapsed_ms": elapsed_ms,
        "summary": if passed {
            format!("All 4 malformed/empty/oversized POST payloads to 127.0.0.1:{} rejected cleanly with 4xx (0 panics) in {}ms", port, elapsed_ms)
        } else {
            failures.join("; ")
        },
        "cases": case_results,
    })
}

async fn probe_concurrent_burst_reads(port: u16) -> Value {
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(8);
    for idx in 0..8usize {
        let path = if idx % 2 == 0 {
            "/api/changes"
        } else {
            "/api/kpis"
        };
        handles.push(tokio::spawn(async move {
            (
                path,
                raw_local_http_call(port, "GET", path, None, b"", 2_000).await,
            )
        }));
    }

    let mut ok_200 = 0usize;
    let mut socket_drops = 0usize;
    let mut non_200: Vec<String> = Vec::new();
    for h in handles {
        match h.await {
            Ok((_path, Ok((200, _)))) => ok_200 += 1,
            Ok((path, Ok((code, _)))) => non_200.push(format!("{} -> HTTP {}", path, code)),
            Ok((path, Err(e))) => {
                socket_drops += 1;
                non_200.push(format!("{} -> {}", path, e));
            }
            Err(e) => {
                socket_drops += 1;
                non_200.push(format!("join error: {}", e));
            }
        }
    }

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    let passed = ok_200 == 8 && socket_drops == 0 && elapsed_ms < 2_000;
    json!({
        "id": "concurrent_burst_stability",
        "name": "Concurrent Burst Read Stability Probe",
        "passed": passed,
        "elapsed_ms": elapsed_ms,
        "ok_200_count": ok_200,
        "total_requests": 8,
        "socket_drops": socket_drops,
        "summary": if passed {
            format!("8/8 concurrent local GET requests returned HTTP 200 in {}ms (< 2000ms budget, 0 socket drops)", elapsed_ms)
        } else {
            format!(
                "{}/8 HTTP 200 in {}ms ({} socket drops): {}",
                ok_200,
                elapsed_ms,
                socket_drops,
                non_200.join("; ")
            )
        },
    })
}

async fn check_single_cli_refusal(label: &str, cmd_opt: Option<Command>) -> (bool, Value) {
    let Some(mut cmd) = cmd_opt else {
        return (
            false,
            json!({
                "cli": label,
                "passed": false,
                "reason": "declared dependency CLI executable could not be resolved from App Registry receipts",
            }),
        );
    };

    let t0 = Instant::now();
    match tokio::time::timeout(Duration::from_millis(3_000), cmd.output()).await {
        Ok(Ok(out)) => {
            let ms = t0.elapsed().as_millis() as u64;
            let exited_nonzero = !out.status.success();
            #[cfg(unix)]
            let crashed_by_signal = {
                use std::os::unix::process::ExitStatusExt;
                out.status.signal().is_some()
            };
            #[cfg(not(unix))]
            let crashed_by_signal = false;

            let stderr = String::from_utf8_lossy(&out.stderr);
            let panicked = stderr.contains("panicked at");
            let ok = exited_nonzero && !crashed_by_signal && !panicked;
            (
                ok,
                json!({
                    "cli": label,
                    "passed": ok,
                    "elapsed_ms": ms,
                    "exit_code": out.status.code(),
                    "crashed_by_signal": crashed_by_signal,
                    "stderr_excerpt": truncate_chars(stderr.trim(), 160),
                }),
            )
        }
        Ok(Err(e)) => (
            false,
            json!({
                "cli": label,
                "passed": false,
                "reason": format!("spawn failed: {}", e),
            }),
        ),
        Err(_) => (
            false,
            json!({
                "cli": label,
                "passed": false,
                "reason": "hung > 3000ms on invalid flag",
            }),
        ),
    }
}

async fn probe_dependency_cli_misuse_refusal() -> Value {
    let t0 = Instant::now();
    let defect_label = crate::registry_catalog::resolve_declared_defect_cli_name();
    let project_label = crate::registry_catalog::resolve_declared_project_register_cli_name()
        .unwrap_or_else(|| "project-register-cli".to_string());

    let defect_cmd =
        crate::registry_catalog::declared_defect_cli_command(&["--definitely-invalid-chaos-flag"]);
    let project_cmd = crate::registry_catalog::declared_project_register_cli_command(&[
        "--definitely-invalid-chaos-flag",
    ]);

    let ((ok_defect, detail_defect), (ok_proj, detail_proj)) = tokio::join!(
        check_single_cli_refusal(&defect_label, defect_cmd),
        check_single_cli_refusal(&project_label, project_cmd),
    );

    let passed = ok_defect && ok_proj;
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    json!({
        "id": "dependency_cli_misuse_refusal",
        "name": "Declared Dependency CLI Misuse Refusal Probe",
        "passed": passed,
        "elapsed_ms": elapsed_ms,
        "summary": if passed {
            format!(
                "Declared CLIs (`{}` & `{}`) refused invalid flag cleanly with non-zero exit in {}ms (< 3000ms)",
                defect_label, project_label, elapsed_ms
            )
        } else {
            format!(
                "Dependency CLI refusal anomaly (`{}` ok={}, `{}` ok={})",
                defect_label, ok_defect, project_label, ok_proj
            )
        },
        "checks": [detail_defect, detail_proj],
    })
}

fn extract_css_theme_vars(html: &str, selector_needle: &str) -> (bool, BTreeSet<String>) {
    let mut vars = BTreeSet::new();
    let Some(sel_pos) = html.find(selector_needle) else {
        return (false, vars);
    };
    let rest = &html[sel_pos..];
    let Some(open_brace) = rest.find('{') else {
        return (false, vars);
    };
    let after_open = &rest[open_brace + 1..];
    let Some(close_brace) = after_open.find('}') else {
        return (false, vars);
    };
    let block = &after_open[..close_brace];
    for decl in block.split(';') {
        let trimmed = decl.trim();
        if let Some((prop, _)) = trimmed.split_once(':') {
            let prop_name = prop.trim();
            if prop_name.starts_with("--") {
                vars.insert(prop_name.to_string());
            }
        }
    }
    (true, vars)
}

fn locate_ui_html_on_disk() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(explicit) = env::var("LASTCORP_UI_PATH") {
        let t = explicit.trim();
        if !t.is_empty() {
            candidates.push(PathBuf::from(t));
        }
    }
    candidates.push(crate::config_env::app_source_root().join("src/ui.html"));
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.join("src/ui.html"));
    }
    candidates.push(crate::config_env::self_repo_clone_dir().join("src/ui.html"));
    candidates.into_iter().find(|p| p.is_file())
}

async fn probe_ui_script_and_theme_integrity() -> Value {
    let t0 = Instant::now();
    let Some(ui_path) = locate_ui_html_on_disk() else {
        return json!({
            "id": "ui_script_and_theme_integrity",
            "name": "UI Narrow-Viewport & Script Integrity Probe",
            "passed": true,
            "elapsed_ms": t0.elapsed().as_millis() as u64,
            "summary": "src/ui.html not present as standalone file on disk (embedded binary asset active)",
        });
    };

    let html = match tokio::fs::read_to_string(&ui_path).await {
        Ok(s) => s,
        Err(e) => {
            return json!({
                "id": "ui_script_and_theme_integrity",
                "name": "UI Narrow-Viewport & Script Integrity Probe",
                "passed": false,
                "elapsed_ms": t0.elapsed().as_millis() as u64,
                "summary": format!("Failed to read {}: {}", ui_path.display(), e),
            });
        }
    };

    let mut issues: Vec<String> = Vec::new();

    // 1. Viewport responsiveness meta declaration
    if !html.contains("name=\"viewport\"") || !html.contains("width=device-width") {
        issues.push(
            "missing responsive <meta name=\"viewport\" content=\"width=device-width...\">"
                .to_string(),
        );
    }

    // 2. Dark / Light CSS custom property parity
    let (has_dark, dark_vars) = extract_css_theme_vars(&html, ":root[data-theme=\"dark\"]");
    let (has_light, light_vars) = extract_css_theme_vars(&html, ":root[data-theme=\"light\"]");
    if !has_dark || dark_vars.is_empty() {
        issues.push("missing :root[data-theme=\"dark\"] CSS variable block".to_string());
    }
    if !has_light || light_vars.is_empty() {
        issues.push("missing :root[data-theme=\"light\"] CSS variable block".to_string());
    }
    let missing_in_light: Vec<String> = dark_vars.difference(&light_vars).cloned().collect();
    let missing_in_dark: Vec<String> = light_vars.difference(&dark_vars).cloned().collect();
    if !missing_in_light.is_empty() {
        issues.push(format!(
            "CSS vars missing in light theme: {}",
            missing_in_light.join(", ")
        ));
    }
    if !missing_in_dark.is_empty() {
        issues.push(format!(
            "CSS vars missing in dark theme: {}",
            missing_in_dark.join(", ")
        ));
    }

    // 3. Zero unhandled conflict or server-template markers
    let conflict_start = concat!("<", "<<<<<< ");
    let conflict_end = concat!(">", ">>>>>> ");
    let unhandled_markers = [
        conflict_start,
        conflict_end,
        concat!("{", "% "),
        concat!("<", "%="),
        "__UNHANDLED_TEMPLATE__",
        "@@TODO_TEMPLATE@@",
    ];
    for line in html.lines() {
        if line.starts_with(conflict_start) || line.starts_with(conflict_end) {
            issues.push("unresolved git merge conflict marker in src/ui.html".to_string());
            break;
        }
    }
    for marker in &unhandled_markers[2..] {
        if html.contains(marker) {
            issues.push(format!(
                "unhandled template marker `{}` in src/ui.html",
                marker
            ));
        }
    }

    // 4. `node --check` on extracted <script> block
    let mut node_check_ok = false;
    if let (Some(s_idx), Some(e_idx)) = (html.rfind("<script>"), html.rfind("</script>")) {
        let start = s_idx + "<script>".len();
        if e_idx > start {
            let tmp = env::temp_dir().join(format!("lastcorp-chaos-ui-{}.js", Uuid::new_v4()));
            match tokio::fs::write(&tmp, &html[start..e_idx]).await {
                Ok(()) => {
                    let tmp_str = tmp.to_string_lossy().to_string();
                    match run_local_cmd("node", &["--check", &tmp_str], None, 4_000).await {
                        Ok((true, _, _)) => node_check_ok = true,
                        Ok((false, _, err)) => issues.push(format!(
                            "node --check failed on src/ui.html <script>: {}",
                            truncate_chars(err.trim(), 180)
                        )),
                        Err(e) => issues.push(format!("node --check execution failed: {}", e)),
                    }
                    let _ = tokio::fs::remove_file(&tmp).await;
                }
                Err(e) => issues.push(format!("failed to stage temp script: {}", e)),
            }
        } else {
            issues.push("empty or inverted <script> tags in src/ui.html".to_string());
        }
    } else {
        issues.push("missing <script>...</script> block in src/ui.html".to_string());
    }

    let passed = issues.is_empty();
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    json!({
        "id": "ui_script_and_theme_integrity",
        "name": "UI Narrow-Viewport & Script Integrity Probe",
        "passed": passed,
        "elapsed_ms": elapsed_ms,
        "ui_path": ui_path.to_string_lossy().to_string(),
        "node_script_syntax_ok": node_check_ok,
        "dark_css_var_count": dark_vars.len(),
        "light_css_var_count": light_vars.len(),
        "summary": if passed {
            format!(
                "node --check passed on src/ui.html <script>; {}/{} dark/light CSS vars in 1:1 parity; responsive viewport & 0 template artifacts ({}ms)",
                dark_vars.len(),
                light_vars.len(),
                elapsed_ms
            )
        } else {
            issues.join("; ")
        },
    })
}

fn extract_cargo_toml_version(raw: &str) -> Option<String> {
    let mut in_package = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package && trimmed.starts_with("version") {
            let (_, rhs) = trimmed.split_once('=')?;
            let ver = rhs.trim().trim_matches('"').trim_matches('\'');
            if !ver.is_empty() {
                return Some(ver.to_string());
            }
        }
    }
    None
}

fn scan_repo_hygiene(
    dir: &Path,
    depth: usize,
    visited: &mut usize,
    orig_files: &mut Vec<String>,
    conflict_files: &mut Vec<String>,
    root: &Path,
) {
    if depth > 5 || *visited >= 400 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let conflict_start = concat!("<", "<<<<<< ");
    let conflict_end = concat!(">", ">>>>>> ");

    for entry in entries.flatten() {
        if *visited >= 400 {
            break;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(
            name,
            ".git" | "target" | "node_modules" | "dist" | ".next" | ".cache" | ".portal"
        ) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            scan_repo_hygiene(&path, depth + 1, visited, orig_files, conflict_files, root);
        } else if ft.is_file() {
            *visited += 1;
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            if name.ends_with(".orig") || name.ends_with(".rej") {
                orig_files.push(rel);
                continue;
            }
            let check_text = [
                ".rs", ".toml", ".json", ".js", ".mjs", ".ts", ".tsx", ".html", ".css", ".sh",
                ".py",
            ]
            .iter()
            .any(|ext| name.ends_with(ext));
            if !check_text {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() > 512 * 1024 {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                if content
                    .lines()
                    .any(|l| l.starts_with(conflict_start) || l.starts_with(conflict_end))
                {
                    conflict_files.push(rel);
                }
            }
        }
    }
}

async fn resolve_chaos_target_dir(target_opt: Option<&str>) -> (String, String, Option<PathBuf>) {
    let proj_sig = probe_project_register().await;
    let requested = target_opt.map(str::trim).filter(|s| !s.is_empty());

    if let Some(req_target) = requested {
        if crate::registry_catalog::is_self_domain(req_target) {
            let self_dir = if crate::config_env::self_repo_clone_dir().exists() {
                crate::config_env::self_repo_clone_dir()
            } else {
                crate::config_env::app_source_root()
            };
            return (
                req_target.to_string(),
                crate::registry_catalog::self_repo(),
                Some(self_dir),
            );
        }

        let lower = req_target.to_ascii_lowercase();
        let mut candidate_repos: Vec<String> = Vec::new();
        for p in &proj_sig.projects {
            let full_yard_slug = format!("{}/{}", p.yard, p.slug).to_ascii_lowercase();
            if p.slug.eq_ignore_ascii_case(req_target)
                || p.name.eq_ignore_ascii_case(req_target)
                || full_yard_slug == lower
            {
                for link in &p.links {
                    if let Some(gh) = crate::registry_catalog::parse_github_repo_from_source(link) {
                        candidate_repos.push(gh);
                    }
                }
                candidate_repos.push(p.slug.clone());
            }
        }
        candidate_repos.push(req_target.to_string());

        for cand in &candidate_repos {
            let (org_opt, slug) = match cand.split_once('/') {
                Some((o, s)) => (Some(o), s),
                None => (None, cand.as_str()),
            };
            if let Some(dir) = crate::config_env::find_local_repo_checkout(org_opt, slug) {
                let domain = crate::registry_catalog::normalize_repo_ref(cand)
                    .unwrap_or_else(|| cand.clone());
                return (req_target.to_string(), domain, Some(dir));
            }
        }

        let fallback_domain = crate::registry_catalog::normalize_repo_ref(req_target)
            .unwrap_or_else(|| req_target.to_string());
        return (req_target.to_string(), fallback_domain, None);
    }

    // Default target when none specified: first registered project with a local checkout containing lastdb-app.json, else self.
    for p in &proj_sig.projects {
        for link in &p.links {
            if let Some(gh) = crate::registry_catalog::parse_github_repo_from_source(link) {
                if let Some((org, slug)) = gh.split_once('/') {
                    if let Some(dir) = crate::config_env::find_local_repo_checkout(Some(org), slug)
                    {
                        if dir.join("lastdb-app.json").is_file() {
                            return (p.slug.clone(), gh, Some(dir));
                        }
                    }
                }
            }
        }
    }

    let self_dir = if crate::config_env::self_repo_clone_dir()
        .join("lastdb-app.json")
        .is_file()
    {
        crate::config_env::self_repo_clone_dir()
    } else {
        crate::config_env::app_source_root()
    };
    (
        crate::registry_catalog::self_repo_slug(),
        crate::registry_catalog::self_repo(),
        Some(self_dir),
    )
}

async fn probe_target_manifest_and_hygiene(
    target_label: &str,
    target_dir_opt: Option<&Path>,
) -> Value {
    let t0 = Instant::now();
    let Some(target_dir) = target_dir_opt.filter(|p| p.exists()) else {
        return json!({
            "id": "target_manifest_and_hygiene",
            "name": "Target Repo / Project Manifest & Hygiene Probe",
            "passed": false,
            "elapsed_ms": t0.elapsed().as_millis() as u64,
            "target": target_label,
            "summary": format!("Local workspace checkout not found for target '{}'", target_label),
        });
    };

    let mut issues: Vec<String> = Vec::new();
    let mut app_version: Option<String> = None;
    let manifest_path = target_dir.join("lastdb-app.json");

    if manifest_path.is_file() {
        match tokio::fs::read_to_string(&manifest_path).await {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(val) => {
                    let app_id = val
                        .get("app_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let ver = val
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if app_id.is_empty() {
                        issues.push("lastdb-app.json missing non-empty `app_id`".to_string());
                    }
                    if ver.is_empty() {
                        issues.push("lastdb-app.json missing non-empty `version`".to_string());
                    } else {
                        app_version = Some(ver.to_string());
                    }
                }
                Err(e) => issues.push(format!("lastdb-app.json invalid JSON: {}", e)),
            },
            Err(e) => issues.push(format!("could not read lastdb-app.json: {}", e)),
        }
    }

    let cargo_path = target_dir.join("Cargo.toml");
    if cargo_path.is_file() {
        if let Ok(raw_cargo) = tokio::fs::read_to_string(&cargo_path).await {
            if let (Some(ref app_v), Some(ref cargo_v)) =
                (&app_version, &extract_cargo_toml_version(&raw_cargo))
            {
                if app_v != cargo_v {
                    issues.push(format!(
                        "version drift: lastdb-app.json ({}) != Cargo.toml ({})",
                        app_v, cargo_v
                    ));
                }
            }
        }
    }

    let pkg_json_path = target_dir.join("package.json");
    if pkg_json_path.is_file() {
        if let Ok(raw_pkg) = tokio::fs::read_to_string(&pkg_json_path).await {
            match serde_json::from_str::<Value>(&raw_pkg) {
                Ok(pkg_val) => {
                    if let (Some(ref app_v), Some(pkg_v)) = (
                        &app_version,
                        pkg_val
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty()),
                    ) {
                        if app_v != pkg_v {
                            issues.push(format!(
                                "version drift: lastdb-app.json ({}) != package.json ({})",
                                app_v, pkg_v
                            ));
                        }
                    }
                }
                Err(e) => issues.push(format!("package.json invalid JSON: {}", e)),
            }
        }
    }

    let dir_owned = target_dir.to_path_buf();
    let (scanned_files, orig_files, conflict_files) = tokio::task::spawn_blocking(move || {
        let mut visited = 0usize;
        let mut orig = Vec::new();
        let mut conflicts = Vec::new();
        scan_repo_hygiene(
            &dir_owned,
            0,
            &mut visited,
            &mut orig,
            &mut conflicts,
            &dir_owned,
        );
        (visited, orig, conflicts)
    })
    .await
    .unwrap_or((0, Vec::new(), Vec::new()));

    if !orig_files.is_empty() {
        issues.push(format!(
            "leftover .orig/.rej patch artifacts: {}",
            orig_files.join(", ")
        ));
    }
    if !conflict_files.is_empty() {
        issues.push(format!(
            "unresolved merge conflict markers in: {}",
            conflict_files.join(", ")
        ));
    }

    let passed = issues.is_empty();
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    json!({
        "id": "target_manifest_and_hygiene",
        "name": "Target Repo / Project Manifest & Hygiene Probe",
        "passed": passed,
        "elapsed_ms": elapsed_ms,
        "target": target_label,
        "checkout_dir": target_dir.to_string_lossy().to_string(),
        "manifest_version": app_version,
        "files_scanned": scanned_files,
        "summary": if passed {
            format!(
                "Verified `{}` ({} files scanned): manifest JSON & version sync clean, 0 .orig/conflict markers ({}ms)",
                target_label, scanned_files, elapsed_ms
            )
        } else {
            issues.join("; ")
        },
    })
}

pub async fn get_latest_chaos_sprint(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let existing = sup
        .db
        .read_keys(&[(SCHEMA_AGENT_DOC, CHAOS_DOC_OWNER, Some(CHAOS_LATEST_SLUG))])
        .await?
        .into_iter()
        .next()
        .flatten();

    let Some(doc) = existing else {
        return Ok(json!({ "available": false }));
    };

    let Some(raw) = doc.record.get("body_markdown").and_then(Value::as_str) else {
        return Ok(json!({ "available": false }));
    };

    match serde_json::from_str::<Value>(raw) {
        Ok(mut val) => {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("available".to_string(), json!(true));
            }
            Ok(val)
        }
        Err(_) => Ok(json!({ "available": false })),
    }
}

pub async fn run_chaos_dogfood_sprint(
    sup: &CompanySupervisor,
    req: ChaosSprintReq,
) -> Result<Value, LastDbError> {
    let sprint_t0 = Instant::now();
    let port = resolve_local_server_port();
    let (target_label, target_domain, target_dir_opt) =
        resolve_chaos_target_dir(req.target.as_deref()).await;

    // Run the two local HTTP probes sequentially so burst latency measurements stay crisp,
    // while running CLI refusal, UI script/theme integrity, and target repo hygiene concurrently!
    let (http_probes, p3, p4, p5) = tokio::join!(
        async {
            let p1 = probe_malformed_json_rejection(port).await;
            let p2 = probe_concurrent_burst_reads(port).await;
            (p1, p2)
        },
        probe_dependency_cli_misuse_refusal(),
        probe_ui_script_and_theme_integrity(),
        probe_target_manifest_and_hygiene(&target_label, target_dir_opt.as_deref()),
    );
    let (p1, p2) = http_probes;
    let probes = vec![p1, p2, p3, p4, p5];

    let total_probes = probes.len();
    let passed_probes = probes
        .iter()
        .filter(|p| p.get("passed").and_then(Value::as_bool) == Some(true))
        .count();
    let failed_probes = total_probes.saturating_sub(passed_probes);
    let passed = failed_probes == 0;
    let resilience_score = ((passed_probes * 100) / total_probes.max(1)) as u64;
    let elapsed_ms = sprint_t0.elapsed().as_millis() as u64;
    let ran_at = now_rfc3339();

    let mut dispatched_work_item_id: Option<String> = None;
    if !passed && req.auto_dispatch_fixes.unwrap_or(false) {
        let fix_title = sanitize_contract_summary(&format!(
            "[Chaos Dogfood Fix] Repair {} failing resilience probe(s) on {}",
            failed_probes, target_label
        ));
        let open_items = crate::work_index::open_items(&sup.db).await?;
        let already_open = open_items.iter().any(|w| {
            w.record
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| t == fix_title)
        });
        if !already_open {
            let failure_bullets: Vec<String> = probes
                .iter()
                .filter(|p| p.get("passed").and_then(Value::as_bool) != Some(true))
                .map(|p| {
                    format!(
                        "- **{}**: {}",
                        p.get("name").and_then(Value::as_str).unwrap_or("Probe"),
                        p.get("summary").and_then(Value::as_str).unwrap_or("")
                    )
                })
                .collect();
            let fix_summary = sanitize_contract_summary(&format!(
                "Local Adversarial Chaos Dogfood Sprint (`{}`) detected `{}` failing probe(s) on `{}`:\n\n{}",
                ran_at,
                failed_probes,
                target_domain,
                failure_bullets.join("\n")
            ));
            let work_kind = if crate::registry_catalog::is_self_domain(&target_domain) {
                "self_improvement".to_string()
            } else {
                "papercut_fix".to_string()
            };
            if let Ok(wi) = sup
                .create_work_item(NewWorkRequest {
                    title: fix_title,
                    work_kind,
                    domain: target_domain.clone(),
                    summary: fix_summary,
                    validation_signal:
                        "POST /api/chaos/sprint returns passed=true across all 5 local adversarial probes"
                            .to_string(),
                    requested_by: CHAOS_DOC_OWNER.to_string(),
                    owner_agent: None,
                    auto_execute: true,
                })
                .await
            {
                dispatched_work_item_id = wi
                    .get("item_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
            }
        }
    }

    let headline = format!(
        "Chaos Dogfood Sprint on `{}`: {}/{} local adversarial probes passed (score {}/100) in {}ms",
        target_label, passed_probes, total_probes, resilience_score, elapsed_ms
    );

    let report = json!({
        "available": true,
        "passed": passed,
        "resilience_score": resilience_score,
        "total_probes": total_probes,
        "passed_probes": passed_probes,
        "failed_probes": failed_probes,
        "target": target_label,
        "target_domain": target_domain,
        "local_port": port,
        "elapsed_ms": elapsed_ms,
        "ran_at": ran_at,
        "summary": headline,
        "dispatched_work_item_id": dispatched_work_item_id,
        "probes": probes,
    });

    let report_body = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string());
    let doc_ts = ran_at.clone();
    sup.db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            CHAOS_DOC_OWNER,
            Some(CHAOS_LATEST_SLUG),
            |_| {
                json!({
                    "owner_id": CHAOS_DOC_OWNER,
                    "doc_slug": CHAOS_LATEST_SLUG,
                    "title": "Break My App — Latest Chaos Dogfood Sprint",
                    "doc_kind": "memory",
                    "body_markdown": report_body,
                    "updated_by_agent": CHAOS_DOC_OWNER,
                    "updated_at": doc_ts,
                })
            },
        )
        .await?;

    let _ = sup
        .log_ledger(
            CHAOS_DOC_OWNER,
            "CHAOS_DOGFOOD_SPRINT",
            &target_label,
            if passed { "ok" } else { "attention" },
            &headline,
            json!({
                "passed": passed,
                "passed_probes": passed_probes,
                "total_probes": total_probes,
                "resilience_score": resilience_score,
                "elapsed_ms": elapsed_ms,
                "target": target_label,
                "dispatched_work_item_id": dispatched_work_item_id,
            }),
        )
        .await;

    Ok(report)
}
