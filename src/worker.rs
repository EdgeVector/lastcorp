use crate::company::CompanySupervisor;
use crate::lastdb::LastDbError;
use crate::schemas::{SCHEMA_WORKER_RUN, SCHEMA_WORK_ITEM};
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Mutex;

/// The existing Work view treats seven days without activity as stale. Keep the
/// pipeline duration signal on that same threshold so the API and UI agree on
/// when an active stage needs attention.
pub const WORK_STALE_AFTER_SECS: u64 = 7 * 24 * 60 * 60;
/// Coding workers in `worktree_coding` should complete or fail well under 40 minutes;
/// surface aging/stalled stage alerts after 2,400 seconds instead of waiting 7 days.
pub const WORKTREE_CODING_STALE_AFTER_SECS: u64 = 2_400;
const ORPHAN_EXECUTING_MIN_AGE_SECS: u64 = 45;
const TRANSIENT_PAUSE_REQUEUE_MIN_AGE_SECS: u64 = 600;

static ACTIVE_IN_PROCESS_WORKERS: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();

fn active_in_process_workers() -> &'static StdMutex<HashSet<String>> {
    ACTIVE_IN_PROCESS_WORKERS.get_or_init(|| StdMutex::new(HashSet::new()))
}

/// Returns true when `item_id` is currently executing `drive_work_item_pipeline`
/// inside this running `lastcorp serve` process.
pub fn is_worker_active_in_process(item_id: &str) -> bool {
    active_in_process_workers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(item_id)
}

/// Returns true when any coding worker is currently executing inside this `lastcorp serve` process.
pub fn any_worker_active_in_process() -> bool {
    !active_in_process_workers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
}

struct ActiveWorkerGuard {
    item_id: String,
    owns_entry: bool,
}

impl ActiveWorkerGuard {
    fn enter(item_id: &str) -> Self {
        let mut guard = active_in_process_workers()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let owns_entry = guard.insert(item_id.to_string());
        Self {
            item_id: item_id.to_string(),
            owns_entry,
        }
    }
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        if self.owns_entry {
            let mut guard = active_in_process_workers()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.remove(&self.item_id);
        }
    }
}

struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    item_id: String,
    active: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut guard) = self.in_flight.try_lock() {
            guard.remove(&self.item_id);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let in_flight = self.in_flight.clone();
            let item_id = self.item_id.clone();
            handle.spawn(async move {
                let mut guard = in_flight.lock().await;
                guard.remove(&item_id);
            });
        }
    }
}

/// Derive the current status/pipeline-stage age without adding a persisted
/// field.
///
/// The reported `started_at` must match whichever clock produced `stage`:
/// when a WorkerRun exec stage is active, `WorkerRun.updated_at` is the best
/// start time for it, but once there is no exec stage to report, `stage`
/// falls back to the WorkItem's own `work_status`, so the age must come from
/// the WorkItem's own status timestamp (`updated_at`, bumped on every status
/// transition, or `created_at` for a never-updated item) rather than a stale
/// WorkerRun timestamp that may predate the current status.
pub fn current_stage_duration(work_item: &Value, worker_run: &Value, now_secs: u64) -> Value {
    let exec_stage = worker_run
        .get("exec_stage")
        .and_then(Value::as_str)
        .filter(|stage| !stage.is_empty());
    let stage = exec_stage
        .or_else(|| work_item.get("work_status").and_then(Value::as_str))
        .unwrap_or("untracked");
    let started_at = exec_stage
        .and_then(|_| {
            worker_run
                .get("updated_at")
                .and_then(Value::as_str)
                .filter(|timestamp| !timestamp.is_empty())
        })
        .or_else(|| {
            work_item
                .get("updated_at")
                .and_then(Value::as_str)
                .filter(|timestamp| !timestamp.is_empty())
        })
        .or_else(|| work_item.get("created_at").and_then(Value::as_str));
    let duration_secs = started_at
        .and_then(parse_rfc3339_secs)
        .map(|started_secs| now_secs.saturating_sub(started_secs));
    let active = !matches!(
        work_item.get("work_status").and_then(Value::as_str),
        Some("completed" | "rejected")
    );
    let threshold_secs = if stage == "worktree_coding" {
        WORKTREE_CODING_STALE_AFTER_SECS
    } else {
        WORK_STALE_AFTER_SECS
    };
    let overdue = active
        && duration_secs.is_some_and(|age| {
            if stage == "worktree_coding" {
                age > threshold_secs
            } else {
                age >= threshold_secs
            }
        });

    json!({
        "stage": stage,
        "started_at": started_at,
        "duration_secs": duration_secs,
        "aging_threshold_secs": threshold_secs,
        "is_aging": overdue,
        "overdue": overdue,
    })
}

#[derive(Clone, Default)]
pub struct WorkerCoordinator {
    in_flight: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug, Clone)]
pub(crate) struct RepoTarget {
    pub(crate) slug: String,
    pub(crate) local_dir: PathBuf,
    pub(crate) github_repo: Option<String>,
    pub(crate) is_portal: bool,
}

impl WorkerCoordinator {
    pub fn new() -> Self {
        Self {
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub async fn is_running(&self, item_id: &str) -> bool {
        if is_worker_active_in_process(item_id) {
            return true;
        }
        let guard = self.in_flight.lock().await;
        guard.contains(item_id)
    }

    /// Spawn the event-driven LLM pipeline in the background so HTTP callers get immediate feedback
    /// while watching real-time stage transitions via `/v1/x/changes`.
    pub fn kick_off_background(
        &self,
        sup: CompanySupervisor,
        item_id: String,
        run_coding_worker: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            let Ok(rows) = sup
                .db
                .read_keys(&[(SCHEMA_WORK_ITEM, item_id.as_str(), None)])
                .await
            else {
                return false;
            };
            let Some(work) = rows.into_iter().next().flatten() else {
                return false;
            };
            if crate::agent_tools::is_managed_work(&work.record) {
                return false;
            }
            if let Some(owner) = work.record.get("owner_agent").and_then(Value::as_str) {
                if sup.is_managed_agent(owner).await.unwrap_or(true) {
                    return false;
                }
            }
            {
                let mut guard = self.in_flight.lock().await;
                if guard.contains(&item_id) {
                    return false;
                }
                guard.insert(item_id.clone());
            }

            let active_guard = ActiveWorkerGuard::enter(&item_id);
            let in_flight_guard = InFlightGuard {
                in_flight: self.in_flight.clone(),
                item_id: item_id.clone(),
                active: true,
            };
            tokio::spawn(async move {
                let _active_guard = active_guard;
                let _in_flight_guard = in_flight_guard;
                // The pipeline owns its cross-process lock through failure
                // cleanup. A refused admission must not mutate another owner.
                let _ = drive_work_item_pipeline(&sup, &item_id, run_coding_worker).await;
            });
            true
        })
    }
}

fn standard_path_env() -> String {
    let home = crate::config_env::home_dir();
    let cur = env::var("PATH").unwrap_or_default();
    format!(
        "{}/.cargo/bin:{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home, home, cur
    )
}

fn resolve_tool_bin(bin: &str, home: &str) -> String {
    if bin == "cargo" {
        let cargo_home_bin = format!("{}/.cargo/bin/cargo", home);
        if Path::new(&cargo_home_bin).exists() {
            return cargo_home_bin;
        }
    }
    bin.to_string()
}

/// Read-only `git` subcommands: allowed even against an installed tree (status panels).
const GIT_READ_ONLY: [&str; 11] = [
    "log",
    "rev-parse",
    "diff",
    "status",
    "show",
    "ls-files",
    "ls-tree",
    "grep",
    "cat-file",
    "describe",
    "rev-list",
];

/// Split `git [-C dir] [-c k=v] <sub> ...` into the directories named by `-C` and the subcommand.
fn git_dirs_and_subcommand<'a>(args: &'a [&'a str]) -> (Vec<&'a str>, Option<&'a str>) {
    let mut dirs = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-C" if i + 1 < args.len() => {
                dirs.push(args[i + 1]);
                i += 2;
            }
            "-c" if i + 1 < args.len() => i += 2,
            a if a.starts_with('-') => i += 1,
            a => return (dirs, Some(a)),
        }
    }
    (dirs, None)
}

/// Hard refusal: a git write command or a cargo build whose directory is an installed app tree.
fn guard_install_tree(bin: &str, args: &[&str], cwd: Option<&Path>) -> Result<(), String> {
    let name = Path::new(bin)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(bin);
    let mut dirs: Vec<PathBuf> = cwd.map(|d| vec![d.to_path_buf()]).unwrap_or_default();
    match name {
        "git" => {
            let (c_dirs, sub) = git_dirs_and_subcommand(args);
            if let Some(sub) = sub {
                if GIT_READ_ONLY.contains(&sub) {
                    return Ok(());
                }
            }
            dirs.extend(c_dirs.into_iter().map(PathBuf::from));
            for d in dirs {
                crate::config_env::refuse_install_tree(&d, &format!("git {}", args.join(" ")))?;
            }
            Ok(())
        }
        "cargo" | "rustc" | "make" | "npm" => {
            for d in dirs {
                crate::config_env::refuse_install_tree(
                    &d,
                    &format!("{} {}", name, args.join(" ")),
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Owner identity for commits: `LASTCORP_GIT_NAME`/`LASTCORP_GIT_EMAIL`, else the author of the
/// newest merged commit on `origin/main` that is not the retired `ci <ci@example.invalid>`.
async fn owner_commit_identity(cwd: &Path) -> Option<(String, String)> {
    if let (Ok(n), Ok(e)) = (
        env::var("LASTCORP_GIT_NAME"),
        env::var("LASTCORP_GIT_EMAIL"),
    ) {
        if !n.trim().is_empty() && !e.trim().is_empty() {
            return Some((n.trim().to_string(), e.trim().to_string()));
        }
    }
    let mut cmd = Command::new("/usr/bin/git");
    cmd.arg("-C").arg(cwd).args([
        "log",
        "origin/main",
        "-n",
        "80",
        "--no-merges",
        "--format=%an%x1f%ae",
    ]);
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
        let (n, e) = l.split_once('\x1f')?;
        let (n, e) = (n.trim(), e.trim());
        let bad = e.is_empty()
            || e.ends_with(".invalid")
            || e.starts_with("ci@")
            || n == "ci"
            || n.eq_ignore_ascii_case("github-actions[bot]");
        if bad {
            None
        } else {
            Some((n.to_string(), e.to_string()))
        }
    })
}

pub(crate) async fn run_shell_cmd(
    bin: &str,
    args: &[&str],
    cwd: Option<&Path>,
    scrub_gh_tokens: bool,
    timeout_ms: u64,
) -> Result<(bool, String, String), String> {
    guard_install_tree(bin, args, cwd)?;
    let home = crate::config_env::home_dir();
    let resolved_bin = resolve_tool_bin(bin, &home);
    let mut cmd = Command::new(&resolved_bin);
    cmd.args(args);
    cmd.env("PATH", standard_path_env());
    if Path::new(bin).file_name().and_then(|n| n.to_str()) == Some("wt") {
        cmd.env("WORKTREES_DIR", crate::config_env::worktree_root());
    }
    if let Some(d) = cwd {
        cmd.current_dir(d);
        let ds = d.to_string_lossy();
        if bin == "cargo" && !ds.contains("/lastdb-lastcorp-") && !ds.ends_with("/lastdb") {
            cmd.env(
                "CARGO_TARGET_DIR",
                format!("{}/.cache/lastcorp-cargo-target", home),
            );
        }
        // Commits carry the owner's identity for this repo, never `ci <ci@example.invalid>`.
        let is_commit = Path::new(bin).file_name().and_then(|n| n.to_str()) == Some("git")
            && git_dirs_and_subcommand(args).1 == Some("commit");
        if is_commit {
            match owner_commit_identity(d).await {
                Some((n, e)) => {
                    cmd.env("GIT_AUTHOR_NAME", &n)
                        .env("GIT_AUTHOR_EMAIL", &e)
                        .env("GIT_COMMITTER_NAME", &n)
                        .env("GIT_COMMITTER_EMAIL", &e);
                }
                None => {
                    let mut chk = Command::new("/usr/bin/git");
                    chk.arg("-C").arg(d).args(["config", "user.email"]);
                    let cur = chk
                        .output()
                        .await
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    if cur.is_empty() || cur.ends_with(".invalid") {
                        return Err(format!(
                            "refused: no owner identity for commits in `{}` (set LASTCORP_GIT_NAME and LASTCORP_GIT_EMAIL); never commit as `ci`",
                            d.display()
                        ));
                    }
                }
            }
        }
    }
    crate::config_env::configure_github_subprocess_env(&mut cmd, scrub_gh_tokens);
    cmd.kill_on_drop(true);

    let out = tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .map_err(|_| format!("{} timed out after {}ms", bin, timeout_ms))?
        .map_err(|e| format!("failed to spawn {}: {}", bin, e))?;

    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

fn is_self_domain(lower: &str) -> bool {
    crate::registry_catalog::is_self_domain(lower)
}

fn resolve_repo_target(domain: &str) -> Result<RepoTarget, String> {
    let trimmed = domain.trim();
    let lower = trimmed.to_ascii_lowercase();

    if is_self_domain(&lower) {
        // Self-improvement edits a separate clone of our own repo and ships a PR. It
        // never resolves to the installed source (`app_source_root`).
        let dir = crate::config_env::self_repo_clone_dir();
        if !dir.join(".git").exists() {
            return Err(format!(
                "self-improvement clone `{}` does not exist yet",
                dir.display()
            ));
        }
        return Ok(RepoTarget {
            slug: crate::registry_catalog::self_repo_slug(),
            local_dir: dir,
            github_repo: Some(crate::registry_catalog::self_repo()),
            is_portal: false,
        });
    }

    let (org, slug, gh_repo) = if let Some((o, s)) = trimmed.split_once('/') {
        (
            Some(o.trim().to_string()),
            s.trim().to_string(),
            Some(format!("{}/{}", o.trim(), s.trim())),
        )
    } else if let Ok(default_org) = env::var("LASTCORP_GITHUB_ORG") {
        let o = default_org.trim().to_string();
        if o.is_empty() {
            (None, trimmed.to_string(), None)
        } else {
            (
                Some(o.clone()),
                trimmed.to_string(),
                Some(format!("{}/{}", o, trimmed)),
            )
        }
    } else {
        (None, trimmed.to_string(), None)
    };

    let Some(local_dir) = crate::config_env::find_local_repo_checkout(org.as_deref(), &slug) else {
        return Err(format!(
            "repo_missing: no local checkout found for domain '{}' (set LASTCORP_WORKSPACE or pass owner/repo)",
            domain
        ));
    };

    let is_portal = local_dir.join("bin/wt").exists() && !local_dir.join(".git").exists();
    Ok(RepoTarget {
        slug,
        local_dir,
        github_repo: gh_repo,
        is_portal,
    })
}

/// Maps a failed `gh repo clone` to a stable error prefix: `repo_auth`, `repo_missing`,
/// `repo_unreachable` or (fallback) `checkout_failed`.
fn classify_clone_failure(domain: &str, gh_repo: &str, out: &str, err: &str) -> String {
    let detail = format!("{} {}", out.trim(), err.trim());
    let lower = detail.to_ascii_lowercase();
    let prefix = if lower.contains("authentication failed")
        || lower.contains("gh auth login")
        || lower.contains("bad credentials")
        || lower.contains("permission denied")
        || lower.contains("http 401")
        || lower.contains("http 403")
    {
        "repo_auth"
    } else if lower.contains("not found")
        || lower.contains("could not resolve to a repository")
        || lower.contains("does not exist")
        || lower.contains("http 404")
    {
        "repo_missing"
    } else if lower.contains("could not resolve host")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("network")
    {
        "repo_unreachable"
    } else {
        "checkout_failed"
    };
    format!(
        "{}: clone of '{}' for domain '{}' failed: {}",
        prefix,
        gh_repo,
        domain,
        detail.trim()
    )
}

pub(crate) async fn resolve_or_clone_repo_target(domain: &str) -> Result<RepoTarget, String> {
    if let Ok(found) = resolve_repo_target(domain) {
        return Ok(found);
    }

    let trimmed = domain.trim();
    let (org, slug) = if is_self_domain(&trimmed.to_ascii_lowercase()) {
        (crate::config_env::self_repo_org(), "lastcorp".to_string())
    } else if let Some((o, s)) = trimmed.split_once('/') {
        (o.trim().to_string(), s.trim().to_string())
    } else if let Ok(default_org) = env::var("LASTCORP_GITHUB_ORG") {
        let o = default_org.trim().to_string();
        if o.is_empty() {
            return resolve_repo_target(domain);
        }
        (o, trimmed.to_string())
    } else {
        return resolve_repo_target(domain);
    };

    if org.is_empty() || slug.is_empty() || slug.contains(char::is_whitespace) {
        return resolve_repo_target(domain);
    }

    let dest = crate::config_env::auto_clone_dest(&org, &slug);
    // The clone destination is a cache path; it must never be an installed app tree.
    crate::config_env::refuse_install_tree(&dest, "gh repo clone")?;
    if let Some(parent) = dest.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let gh_repo = format!("{}/{}", org, slug);
    let dest_str = dest.to_string_lossy().to_string();
    let (ok, out, err) = run_shell_cmd(
        "gh",
        &["repo", "clone", &gh_repo, &dest_str, "--", "--quiet"],
        None,
        true,
        90_000,
    )
    .await?;
    if !ok || !dest.exists() {
        // Stable prefix so a missing/unreachable/unauthorised repo is never mistaken for a code
        // failure and is not auto-retried as one.
        return Err(classify_clone_failure(domain, &gh_repo, &out, &err));
    }

    Ok(RepoTarget {
        slug,
        local_dir: dest,
        github_repo: Some(gh_repo),
        is_portal: false,
    })
}

async fn provision_isolated_worktree(
    target: &RepoTarget,
    item_id: &str,
) -> Result<(PathBuf, String), String> {
    crate::config_env::refuse_install_tree(&target.local_dir, "git worktree add")?;
    let wt_root = crate::config_env::worktree_root();
    let _ = tokio::fs::create_dir_all(&wt_root).await;

    let branch = format!("lastcorp/{}", item_id);
    let wt_dir_name = format!("{}-lastcorp-{}", target.slug, item_id);
    let wt_path = wt_root.join(&wt_dir_name);

    if target.is_portal {
        if wt_path.exists() {
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["fetch", "origin", "main", "--quiet"],
                Some(&wt_path),
                true,
                30_000,
            )
            .await;
            let (cok, _, _) = run_shell_cmd(
                "/usr/bin/git",
                &["checkout", "-B", &branch, "origin/main"],
                Some(&wt_path),
                false,
                10_000,
            )
            .await
            .unwrap_or((false, String::new(), String::new()));
            if !cok {
                let _ = run_shell_cmd(
                    "/usr/bin/git",
                    &["reset", "--hard", "HEAD"],
                    Some(&wt_path),
                    false,
                    5_000,
                )
                .await;
            }
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["clean", "-fd"],
                Some(&wt_path),
                false,
                5_000,
            )
            .await;
            return Ok((wt_path, branch));
        }
        let wt_bin = target.local_dir.join("bin/wt");
        let (mut ok, mut out, mut err) = run_shell_cmd(
            wt_bin.to_str().unwrap_or("./bin/wt"),
            &["start", &branch],
            Some(&target.local_dir),
            true,
            45_000,
        )
        .await?;
        if !ok {
            // Retry once after brief pause (handles transient FETCH_HEAD lock contention across concurrent workers)
            tokio::time::sleep(Duration::from_millis(1800)).await;
            let retry = run_shell_cmd(
                wt_bin.to_str().unwrap_or("./bin/wt"),
                &["start", &branch],
                Some(&target.local_dir),
                true,
                45_000,
            )
            .await?;
            ok = retry.0;
            out = retry.1;
            err = retry.2;
        }
        if !ok {
            // Fallback: provision worktree directly from portal's backing bare git dir if present
            let wt_str = wt_path.to_string_lossy().to_string();
            for sub in [".portal/git", ".portal/repo.git", ".portal/bare"] {
                let bare = target.local_dir.join(sub);
                if bare.exists() {
                    let _ = tokio::fs::remove_file(bare.join("FETCH_HEAD")).await;
                    let _ = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "prune"],
                        Some(&bare),
                        false,
                        5_000,
                    )
                    .await;
                    let (bok, _, _) = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "add", "-B", &branch, &wt_str, "HEAD"],
                        Some(&bare),
                        true,
                        20_000,
                    )
                    .await?;
                    if bok && wt_path.exists() {
                        return Ok((wt_path, branch));
                    }
                }
            }
            return Err(format!(
                "checkout_failed: portal wt start failed: {} {}",
                out, err
            ));
        }
        if wt_path.exists() {
            return Ok((wt_path, branch));
        }
        // Fallback: parse reported worktree path line if any
        for line in out.lines().chain(err.lines()) {
            if let Some(idx) = line.find("/worktrees/") {
                let candidate: String = line[..idx]
                    .rsplit_once(' ')
                    .map(|(_, a)| a)
                    .unwrap_or(&line[..idx])
                    .to_string()
                    + &line[idx..];
                let clean = candidate.trim().trim_matches(|c| c == '\'' || c == '"');
                if Path::new(clean).exists() {
                    return Ok((PathBuf::from(clean), branch));
                }
            }
        }
        return Err(format!(
            "checkout_failed: portal wt start succeeded but worktree not found at {}",
            wt_path.display()
        ));
    }

    // Standard git repo (either GitHub-backed or local-only)
    let _ = run_shell_cmd(
        "/usr/bin/git",
        &["worktree", "prune"],
        Some(&target.local_dir),
        false,
        5_000,
    )
    .await;

    let base_ref: String = if target.github_repo.is_some() {
        let _ = run_shell_cmd(
            "/usr/bin/git",
            &["fetch", "origin", "main", "--quiet"],
            Some(&target.local_dir),
            true,
            30_000,
        )
        .await;
        // Best-effort fast-forward of local `main` when `local_dir` is cleanly checked out on `main`.
        if let Ok((true, cur_branch, _)) = run_shell_cmd(
            "/usr/bin/git",
            &["symbolic-ref", "--short", "HEAD"],
            Some(&target.local_dir),
            false,
            3_000,
        )
        .await
        {
            if cur_branch.trim() == "main" {
                if let Ok((true, dirty, _)) = run_shell_cmd(
                    "/usr/bin/git",
                    &["status", "--porcelain"],
                    Some(&target.local_dir),
                    false,
                    3_000,
                )
                .await
                {
                    if dirty.trim().is_empty() {
                        let _ = run_shell_cmd(
                            "/usr/bin/git",
                            &["merge", "--ff-only", "origin/main"],
                            Some(&target.local_dir),
                            false,
                            5_000,
                        )
                        .await;
                    }
                }
            }
        }
        "origin/main".to_string()
    } else {
        let (_, head_sha, _) = run_shell_cmd(
            "/usr/bin/git",
            &["rev-parse", "HEAD"],
            Some(&target.local_dir),
            false,
            5_000,
        )
        .await?;
        if head_sha.is_empty() {
            "HEAD".to_string()
        } else {
            head_sha
        }
    };

    if wt_path.exists() {
        let _ = run_shell_cmd(
            "/usr/bin/git",
            &["checkout", "-B", &branch, &base_ref],
            Some(&wt_path),
            false,
            10_000,
        )
        .await;
        let _ = run_shell_cmd(
            "/usr/bin/git",
            &["clean", "-fd"],
            Some(&wt_path),
            false,
            10_000,
        )
        .await;
        return Ok((wt_path, branch));
    }

    let wt_str = wt_path.to_string_lossy().to_string();
    let (mut ok, mut out, mut err) = run_shell_cmd(
        "/usr/bin/git",
        &["worktree", "add", "-B", &branch, &wt_str, &base_ref],
        Some(&target.local_dir),
        true,
        20_000,
    )
    .await?;
    if !ok {
        let combined = format!("{} {}", out, err);
        if let Some((_, after)) = combined.split_once("is already used by worktree at '") {
            if let Some((existing_wt, _)) = after.split_once('\'') {
                let existing_path = PathBuf::from(existing_wt.trim());
                if existing_path.starts_with(&wt_root) {
                    let _ = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "remove", "--force", existing_wt.trim()],
                        Some(&target.local_dir),
                        false,
                        10_000,
                    )
                    .await;
                    let _ = tokio::fs::remove_dir_all(&existing_path).await;
                    let _ = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "prune"],
                        Some(&target.local_dir),
                        false,
                        5_000,
                    )
                    .await;
                    let retry = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "add", "-B", &branch, &wt_str, &base_ref],
                        Some(&target.local_dir),
                        true,
                        20_000,
                    )
                    .await?;
                    ok = retry.0;
                    out = retry.1;
                    err = retry.2;
                }
            }
        }
    }
    if !ok {
        return Err(format!(
            "checkout_failed: git worktree add failed: {} {}",
            out, err
        ));
    }

    Ok((wt_path, branch))
}

async fn read_repo_context_snippet(target: &RepoTarget) -> String {
    let mut parts = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&target.local_dir).await {
        let mut names = Vec::new();
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') && name != "target" && name != "node_modules" {
                names.push(name);
            }
        }
        names.sort();
        parts.push(format!("Top-level entries: {}", names.join(", ")));
    }
    let readme = target.local_dir.join("README.md");
    if let Ok(txt) = tokio::fs::read_to_string(readme).await {
        let snippet: String = txt.chars().take(1200).collect();
        parts.push(format!("README.md:\n{}", snippet));
    }
    parts.join("\n\n")
}

pub(crate) async fn upsert_worker_run(
    sup: &CompanySupervisor,
    item_id: &str,
    patch: Value,
) -> Result<(), LastDbError> {
    let now = now_rfc3339();
    sup.db
        .upsert_with(SCHEMA_WORKER_RUN, item_id, None, |existing| {
            let mut rec = existing.map(|e| e.record.clone()).unwrap_or_else(|| {
                json!({
                    "item_id": item_id,
                    "exec_stage": "queued",
                    "ceo_brief": "",
                    "ceo_route": "",
                    "cto_route": "",
                    "worker_route": "",
                    "worktree_path": "",
                    "branch_name": "",
                    "commit_sha": "",
                    "diff_stat": "",
                    "pr_url": "",
                    "pr_number": "",
                    "signal_output": "",
                    "worker_summary": "",
                    "last_error": "",
                    "updated_at": now,
                })
            });
            if let Some(obj) = patch.as_object() {
                for (k, v) in obj {
                    rec[k] = v.clone();
                }
            }
            rec["updated_at"] = json!(now);
            rec
        })
        .await?;
    Ok(())
}

async fn record_worker_failure(
    sup: &CompanySupervisor,
    item_id: &str,
    err_msg: &str,
) -> Result<(), LastDbError> {
    let rows = sup
        .db
        .read_keys(&[
            (SCHEMA_WORK_ITEM, item_id, None),
            (SCHEMA_WORKER_RUN, item_id, None),
        ])
        .await?;
    if rows
        .first()
        .and_then(Option::as_ref)
        .is_some_and(|work| crate::agent_tools::is_managed_work(&work.record))
    {
        return Ok(());
    }
    // Clean up only the legacy pipeline's temporary worktree on failure.
    if let Some(prev) = rows.get(1).and_then(Option::as_ref) {
        let wt = prev
            .record
            .get("worktree_path")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if crate::config_env::is_managed_worktree_path(Path::new(wt)) && Path::new(wt).exists() {
            let _ = tokio::fs::remove_dir_all(wt).await;
        }
    }

    let now = now_rfc3339();
    upsert_worker_run(
        sup,
        item_id,
        json!({
            "exec_stage": "failed",
            "worktree_path": "",
            "last_error": err_msg,
        }),
    )
    .await?;

    let (target_status, human_note) = crate::human_gates::classify_work_failure(err_msg);
    sup.db
        .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |existing| {
            let mut r = existing
                .map(|e| e.record.clone())
                .unwrap_or_else(|| json!({}));
            if r.get("work_status").and_then(|v| v.as_str()) != Some("rejected") {
                r["work_status"] = json!(target_status);
            }
            r["updated_at"] = json!(now);
            r
        })
        .await?;

    let ledger_status = if target_status == "waiting_on_founder" {
        "attention"
    } else {
        "info"
    };
    let _ = sup
        .log_ledger(
            "COO",
            "WORKER_EXECUTION_FAILED",
            item_id,
            ledger_status,
            &format!(
                "Execution halted on `{}` ({}): {}",
                item_id, target_status, err_msg
            ),
            json!({
                "item_id": item_id,
                "target_status": target_status,
                "guidance": human_note,
                "error": err_msg,
            }),
        )
        .await;
    Ok(())
}

pub async fn drive_work_item_pipeline(
    sup: &CompanySupervisor,
    item_id: &str,
    run_coding_worker: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if run_coding_worker {
        // Refuse before provisioning/resetting a retained legacy worktree or
        // entering failure cleanup. Already-running processes are unchanged.
        crate::router::legacy_acting_admission()?;
    }
    let _ownership = crate::work_ownership::try_lock(&sup.db, item_id)?;
    let result = drive_legacy_work_item_pipeline(sup, item_id, run_coding_worker).await;
    if let Err(ref error) = result {
        let _ = record_worker_failure(sup, item_id, &error.to_string()).await;
    }
    result
}

async fn drive_legacy_work_item_pipeline(
    sup: &CompanySupervisor,
    item_id: &str,
    run_coding_worker: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _active_worker_guard = ActiveWorkerGuard::enter(item_id);
    let Some(wi) = sup.db.read_one(SCHEMA_WORK_ITEM, item_id, None).await? else {
        return Ok(());
    };
    if crate::agent_tools::is_managed_work(&wi.record) {
        return Ok(());
    }
    if let Some(owner) = wi.record.get("owner_agent").and_then(Value::as_str) {
        if sup.is_managed_agent(owner).await? {
            return Ok(());
        }
    }
    if auto_complete_if_papercut_resolved(sup, &wi.record).await {
        return Ok(());
    }

    let title = wi
        .record
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let work_kind = wi
        .record
        .get("work_kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let domain = wi
        .record
        .get("domain")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let summary = wi
        .record
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut signal = wi
        .record
        .get("validation_signal")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let owner_agent = wi
        .record
        .get("owner_agent")
        .and_then(|v| v.as_str())
        .unwrap_or("AppEcosystemGuardian")
        .to_string();
    let requested_by = wi
        .record
        .get("requested_by")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // ---------------------------------------------------------
    // STAGE 0: Fast deterministic pre-filter (saves tokens on clear contract violations!)
    // ---------------------------------------------------------
    let (det_ok, det_notes) =
        crate::company::evaluate_cto_contracts(&title, &summary, &signal, &domain);
    if !det_ok {
        let now = now_rfc3339();
        sup.db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("rejected");
                r["cto_verdict"] = json!("rejected");
                r["cto_notes"] = json!(det_notes);
                r["updated_at"] = json!(now);
                r
            })
            .await?;
        upsert_worker_run(
            sup,
            item_id,
            json!({
                "exec_stage": "failed",
                "cto_route": "deterministic-guard",
                "last_error": det_notes,
            }),
        )
        .await?;
        sup.log_ledger(
            "CTO",
            "CONTRACT_REJECTED",
            item_id,
            "rejected",
            &format!("Blocked '{}': {}", title, det_notes),
            json!({ "item_id": item_id, "reason": det_notes }),
        )
        .await?;
        return Ok(());
    }

    let mut run_coding_worker = run_coding_worker;
    if run_coding_worker && !crate::rollout_chains::parse_work_dependencies(&summary).is_empty() {
        let open_snap = crate::work_index::open_items(&sup.db)
            .await
            .unwrap_or_default();
        if crate::rollout_chains::check_item_dependencies_ready(sup, &summary, &open_snap)
            .await
            .is_err()
        {
            run_coding_worker = false;
        }
    }

    let existing_run = sup.db.read_one(SCHEMA_WORKER_RUN, item_id, None).await?;
    let prev_ceo_brief = existing_run
        .as_ref()
        .and_then(|r| r.record.get("ceo_brief"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let prev_ceo_route = existing_run
        .as_ref()
        .and_then(|r| r.record.get("ceo_route"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let prev_cto_route = existing_run
        .as_ref()
        .and_then(|r| r.record.get("cto_route"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let preserved_retry_tag = existing_run
        .as_ref()
        .and_then(|r| r.record.get("signal_output"))
        .and_then(|v| v.as_str())
        .map(extract_retry_tags)
        .unwrap_or_default();
    let already_cto_approved = wi.record.get("cto_verdict").and_then(|v| v.as_str())
        == Some("approved")
        && !prev_ceo_brief.is_empty()
        && !prev_cto_route.is_empty();

    let (ceo_brief, ceo_route_label, cto_reply, cto_route_label) = if already_cto_approved
        && run_coding_worker
    {
        // Resume directly at Stage 3 (`Worktree Worker`) when Stage 1 & Stage 2 already approved this item!
        let prev_cto_notes = wi
            .record
            .get("cto_notes")
            .and_then(|v| v.as_str())
            .unwrap_or("APPROVED")
            .to_string();
        upsert_worker_run(
            sup,
            item_id,
            json!({
                "worker_route": "",
                "commit_sha": "",
                "diff_stat": "",
                "pr_url": "",
                "signal_output": preserved_retry_tag,
                "last_error": "",
            }),
        )
        .await?;
        (
            prev_ceo_brief,
            prev_ceo_route,
            prev_cto_notes,
            prev_cto_route,
        )
    } else if let Some((fast_brief, fast_cto)) =
        crate::review_actions::can_fast_track_bugfix(item_id, &work_kind, &domain, &summary)
    {
        // ---------------------------------------------------------
        // FAST-TRACK BUGFIX GATE: 0-LLM Stage 1/2 bypass for `pc-*` / `papercut_fix`
        // ---------------------------------------------------------
        let fast_ceo_route = "papercut-fast-track".to_string();
        let fast_cto_route = "deterministic-fast-track".to_string();
        let now = now_rfc3339();
        sup.db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!(if run_coding_worker {
                    "executing"
                } else {
                    "active"
                });
                r["cto_verdict"] = json!("approved");
                r["cto_notes"] = json!(format!("[deterministic-fast-track] {}", fast_cto));
                r["updated_at"] = json!(now);
                r
            })
            .await?;

        upsert_worker_run(
            sup,
            item_id,
            json!({
                "exec_stage": if run_coding_worker { "worktree_coding" } else { "queued" },
                "ceo_brief": fast_brief,
                "ceo_route": fast_ceo_route,
                "cto_route": fast_cto_route,
                "worker_route": "",
                "commit_sha": "",
                "diff_stat": "",
                "pr_url": "",
                "signal_output": preserved_retry_tag,
                "last_error": "",
            }),
        )
        .await?;

        sup.log_ledger(
            "CTO",
            "FAST_TRACK_APPROVED",
            item_id,
            "approved",
            &format!(
                "Fast-tracked bugfix '{}' for `{}` (0-LLM Stage 1/2 bypass; run_worker={})",
                title, owner_agent, run_coding_worker
            ),
            json!({
                "item_id": item_id,
                "domain": domain,
                "owner_agent": owner_agent,
                "ceo_route": fast_ceo_route,
                "cto_route": fast_cto_route,
                "run_coding_worker": run_coding_worker,
            }),
        )
        .await?;

        if !run_coding_worker {
            return Ok(());
        }

        (fast_brief, fast_ceo_route, fast_cto, fast_cto_route)
    } else {
        let (repo_ctx, venue_desc) = if crate::cross_repo_audit::is_cross_repo_or_audit_domain(
            &domain, &work_kind,
        ) {
            (
                    crate::cross_repo_audit::gather_cross_repo_context_snippet().await,
                    "Cross-repository active-systems audit & living AgentDoc inventory in Guardian Docs & Inbox + concrete per-repo PR fan-out (no single git worktree clone)".to_string(),
                )
        } else {
            let repo_target = resolve_or_clone_repo_target(&domain).await.ok();
            let ctx = match &repo_target {
                Some(t) => read_repo_context_snippet(t).await,
                None => format!("Domain: {}", domain),
            };
            let vdesc = match &repo_target {
                    Some(t) if t.slug == "lastdb" => {
                        "Core LastDB database engine repository (CI-only builds; NEVER run local cargo check/build)".to_string()
                    }
                    Some(t) if t.github_repo.is_some() => format!(
                        "GitHub repository `{}` (opens PR + GitHub Actions CI)",
                        t.github_repo.as_deref().unwrap_or("")
                    ),
                    Some(t) => format!(
                        "Local standalone Rust crate `{}` ({}) — validated via fast local `cargo check` + live UI/CLI signal",
                        t.slug,
                        t.local_dir.display()
                    ),
                    None => format!("Domain `{}`", domain),
                };
            (ctx, vdesc)
        };
        // ---------------------------------------------------------
        // STAGE 1: CEO Event-Driven LLM Scoping
        // ---------------------------------------------------------
        upsert_worker_run(
            sup,
            item_id,
            json!({
                "exec_stage": "ceo_scoping",
                "ceo_route": "",
                "cto_route": "",
                "worker_route": "",
                "commit_sha": "",
                "diff_stat": "",
                "pr_url": "",
                "signal_output": preserved_retry_tag,
                "last_error": "",
            }),
        )
        .await?;

        let ceo_prompt = format!(
            "You are the CEO of LastCorp (an autonomous multi-agent software company on LastDB).\n\
             Produce a concise 4-bullet implementation brief for Domain Guardian `{}`.\n\
             Keep scope surgical, zero bloat, and strictly NO TESTS (tests are retired workspace-wide; verify via live signal).\n\n\
             INITIATIVE: {}\n\
             DOMAIN: {}\n\
             REPO VENUE: {}\n\
             SCOPE: {}\n\
             REQUIRED SIGNAL: {}\n\n\
             REPO CONTEXT:\n{}",
            owner_agent, title, domain, venue_desc, summary, signal, repo_ctx
        );

        let ceo_res = sup
            .router
            .dispatch("CEO", "fast", &ceo_prompt, 60_000)
            .await?;
        let mut ceo_route_label =
            format!("{}/{}", ceo_res.selected_provider, ceo_res.selected_model);
        let mut ceo_brief = ceo_res.reply.trim().to_string();

        upsert_worker_run(
            sup,
            item_id,
            json!({
                "exec_stage": "cto_reviewing",
                "ceo_brief": ceo_brief,
                "ceo_route": ceo_route_label,
            }),
        )
        .await?;

        sup.log_ledger(
            "CEO",
            "CEO_LLM_SCOPED",
            item_id,
            "ok",
            &format!(
                "Scoped '{}' via `{}` for `{}`",
                title, ceo_route_label, owner_agent
            ),
            json!({ "item_id": item_id, "route": ceo_route_label, "brief": ceo_brief }),
        )
        .await?;

        // ---------------------------------------------------------
        // STAGE 2: CTO Event-Driven LLM Architectural Contract Gate
        // ---------------------------------------------------------
        let global_contracts = sup
            .db
            .read_range(crate::schemas::SCHEMA_AGENT_DOC, "GLOBAL", None, None, 10)
            .await?;
        let contracts_text = global_contracts
            .iter()
            .map(|d| {
                format!(
                    "### {}\n{}",
                    d.record
                        .get("doc_slug")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    d.record
                        .get("body_markdown")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        let cto_prompt = format!(
            "You are the CTO of LastCorp enforcing global architectural contracts.\n\
             Review this proposed initiative and CEO brief against the GLOBAL contracts below.\n\
             Start your first line with EXACTLY `APPROVED:` or `REJECTED:` followed by 1-2 sentences of technical guidance.\n\n\
             INITIATIVE: {}\n\
             DOMAIN: {}\n\
             REPO VENUE: {}\n\
             VALIDATION SIGNAL: {}\n\
             CEO BRIEF:\n{}\n\n\
             GLOBAL CONTRACTS:\n{}",
            title, domain, venue_desc, signal, ceo_brief, contracts_text
        );

        let cto_res = sup
            .router
            .dispatch("CTO", "fast", &cto_prompt, 60_000)
            .await?;
        let mut cto_route_label =
            format!("{}/{}", cto_res.selected_provider, cto_res.selected_model);
        let mut cto_reply = cto_res.reply.trim().to_string();
        let mut is_rejected = cto_reply.to_ascii_uppercase().starts_with("REJECTED");

        if is_rejected {
            // 1-pass automatic CEO + CTO self-healing revision
            upsert_worker_run(
                sup,
                item_id,
                json!({
                    "exec_stage": "ceo_revising",
                    "cto_route": cto_route_label,
                }),
            )
            .await?;

            let revision_prompt = format!(
                "You are the CEO of LastCorp. The CTO rejected your initial brief for Guardian `{}`.\n\
                 Revise this initiative so it strictly satisfies every point in the CTO's feedback and GLOBAL contracts (active systems only — explicitly exclude inactive and retired systems; zero tests; raw output outside Git; concrete executable live CLI/HTTP/CI validation signal).\n\
                 Output line 1 as `REVISED_SIGNAL: <exact runnable CLI command, HTTP endpoint check, or gh run list command>`.\n\
                 Then output the revised concise 4-bullet implementation brief.\n\n\
                 INITIATIVE: {}\n\
                 DOMAIN: {}\n\
                 REPO VENUE: {}\n\
                 VALIDATION SIGNAL: {}\n\
                 CEO BRIEF:\n{}\n\n\
                 CTO REJECTION FEEDBACK:\n{}\n\n\
                 GLOBAL CONTRACTS:\n{}",
                owner_agent, title, domain, venue_desc, signal, ceo_brief, cto_reply, contracts_text
            );

            let rev_ceo_res = sup
                .router
                .dispatch("CEO", "fast", &revision_prompt, 60_000)
                .await?;
            let rev_ceo_route = format!(
                "{}/{}",
                rev_ceo_res.selected_provider, rev_ceo_res.selected_model
            );

            let rev_trimmed = rev_ceo_res.reply.trim();
            let mut rev_lines = rev_trimmed.lines();
            let first_line = rev_lines.next().unwrap_or("").trim();
            let clean_first = first_line.trim_matches('*').trim_matches('`').trim();
            let prefix_len = "REVISED_SIGNAL:".len();
            let parsed_sig = clean_first
                .get(..prefix_len)
                .filter(|p| p.eq_ignore_ascii_case("REVISED_SIGNAL:"))
                .and_then(|_| clean_first.get(prefix_len..))
                .map(|rest| rest.trim().trim_matches('`').trim().to_string());

            let revised_brief = if let Some(new_sig) = parsed_sig {
                if !new_sig.is_empty() {
                    signal = new_sig.clone();
                    let now_sig = now_rfc3339();
                    sup.db
                        .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                            let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                            r["validation_signal"] = json!(new_sig);
                            r["updated_at"] = json!(now_sig);
                            r
                        })
                        .await?;
                }
                let remaining = rev_lines.collect::<Vec<_>>().join("\n").trim().to_string();
                if remaining.is_empty() {
                    ceo_brief.clone()
                } else {
                    remaining
                }
            } else {
                rev_trimmed.to_string()
            };

            ceo_brief = revised_brief;
            ceo_route_label = rev_ceo_route;

            sup.log_ledger(
                "CEO",
                "CEO_BRIEF_REVISED",
                item_id,
                "info",
                &format!(
                    "Auto-revised '{}' brief & validation signal via `{}` after CTO feedback",
                    title, ceo_route_label
                ),
                json!({
                    "item_id": item_id,
                    "route": ceo_route_label,
                    "validation_signal": signal,
                    "brief": ceo_brief,
                    "prior_cto_feedback": cto_reply,
                }),
            )
            .await?;

            upsert_worker_run(
                sup,
                item_id,
                json!({
                    "exec_stage": "cto_reviewing",
                    "ceo_brief": ceo_brief,
                    "ceo_route": ceo_route_label,
                }),
            )
            .await?;

            let revised_cto_prompt = format!(
                "You are the CTO of LastCorp enforcing global architectural contracts.\n\
                 The CEO revised this initiative and validation signal to address your prior contract feedback.\n\
                 Review the revised initiative and CEO brief against the GLOBAL contracts below.\n\
                 Start your first line with EXACTLY `APPROVED:` or `REJECTED:` followed by 1-2 sentences of technical guidance.\n\n\
                 INITIATIVE: {}\n\
                 DOMAIN: {}\n\
                 REPO VENUE: {}\n\
                 VALIDATION SIGNAL: {}\n\
                 CEO BRIEF:\n{}\n\n\
                 GLOBAL CONTRACTS:\n{}",
                title, domain, venue_desc, signal, ceo_brief, contracts_text
            );

            let cto_res_2 = sup
                .router
                .dispatch("CTO", "fast", &revised_cto_prompt, 60_000)
                .await?;
            cto_route_label = format!(
                "{}/{}",
                cto_res_2.selected_provider, cto_res_2.selected_model
            );
            cto_reply = cto_res_2.reply.trim().to_string();
            is_rejected = cto_reply.to_ascii_uppercase().starts_with("REJECTED");
        }

        let now = now_rfc3339();
        if is_rejected {
            sup.db
                .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                    let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                    r["work_status"] = json!("rejected");
                    r["cto_verdict"] = json!("rejected");
                    r["cto_notes"] = json!(format!("[{}] {}", cto_route_label, cto_reply));
                    r["updated_at"] = json!(now);
                    r
                })
                .await?;
            upsert_worker_run(
                sup,
                item_id,
                json!({
                    "exec_stage": "failed",
                    "cto_route": cto_route_label,
                    "last_error": cto_reply,
                }),
            )
            .await?;
            sup.log_ledger(
                "CTO",
                "CONTRACT_REJECTED",
                item_id,
                "rejected",
                &format!(
                    "CTO (`{}`) rejected '{}' after CEO revision pass",
                    cto_route_label, title
                ),
                json!({ "item_id": item_id, "route": cto_route_label, "notes": cto_reply }),
            )
            .await?;
            if requested_by.eq_ignore_ascii_case("CEO")
                || requested_by.eq_ignore_ascii_case("FOUNDER")
            {
                let _ = sup
                    .post_message(
                        "FOUNDER",
                        "founder--CEO",
                        "CTO",
                        "FOUNDER",
                        "review_notice",
                        &format!("CTO Contract Gate Blocked: {}", title),
                        &format!(
                            "Initiative **{}** (`{}` · domain `{}`) could not be auto-revised past GLOBAL contracts:\n\n> {}",
                            title, item_id, domain, cto_reply
                        ),
                        "unread",
                        item_id,
                    )
                    .await;
            }
            return Ok(());
        }

        sup.db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!(if run_coding_worker {
                    "executing"
                } else {
                    "active"
                });
                r["cto_verdict"] = json!("approved");
                r["cto_notes"] = json!(format!("[{}] {}", cto_route_label, cto_reply));
                r["updated_at"] = json!(now);
                r
            })
            .await?;

        sup.log_ledger(
            "CTO",
            "CONTRACT_APPROVED",
            item_id,
            "approved",
            &format!("CTO (`{}`) approved '{}'", cto_route_label, title),
            json!({ "item_id": item_id, "route": cto_route_label, "notes": cto_reply }),
        )
        .await?;

        if !run_coding_worker {
            upsert_worker_run(
                sup,
                item_id,
                json!({
                    "exec_stage": "queued",
                    "cto_route": cto_route_label,
                }),
            )
            .await?;
            return Ok(());
        }

        (ceo_brief, ceo_route_label, cto_reply, cto_route_label)
    };

    if crate::cross_repo_audit::is_cross_repo_or_audit_domain(&domain, &work_kind) {
        crate::cross_repo_audit::execute_cross_repo_audit_work(
            sup,
            item_id,
            &owner_agent,
            &title,
            &summary,
            &signal,
            &ceo_brief,
            &cto_reply,
        )
        .await
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
        return Ok(());
    }

    // ---------------------------------------------------------
    // STAGE 3: Isolated Git Worktree Provisioning + LLM Coding Worker
    // ---------------------------------------------------------
    if auto_complete_if_papercut_resolved(sup, &wi.record).await {
        return Ok(());
    }
    // Repo preflight BEFORE any checkout/worktree/provider spend: a missing or unreachable repo
    // pauses the item with a precise, stable-prefixed error and never starts a worker.
    if let Err(pre) = crate::repo_preflight::preflight_repo(&domain).await {
        let trimmed = pre.trim();
        let stable = crate::repo_preflight::is_preflight_failure(trimmed)
            || trimmed.starts_with("checkout_failed");
        return Err(if stable {
            trimmed.to_string()
        } else {
            format!("repo_unreachable: {}", trimmed)
        }
        .into());
    }
    let target = resolve_or_clone_repo_target(&domain).await?;
    let (wt_path, branch_name) = provision_isolated_worktree(&target, item_id).await?;
    let wt_str = wt_path.to_string_lossy().to_string();

    upsert_worker_run(
        sup,
        item_id,
        json!({
            "exec_stage": "worktree_coding",
            "cto_route": cto_route_label,
            "worktree_path": wt_str,
            "branch_name": branch_name,
        }),
    )
    .await?;

    let (_, base_sha, _) = run_shell_cmd(
        "/usr/bin/git",
        &["rev-parse", "HEAD"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;

    let is_lastdb_core = target.slug == "lastdb";
    let build_constraint = if is_lastdb_core {
        "CRITICAL: For the core LastDB repository, NEVER run `cargo build`, `cargo check`, `cargo clippy`, or benchmarks locally. Only edit source files; GitHub Actions CI runs builds."
    } else {
        "Keep edits fast and surgical. Note: the Stage 4 supervisor automatically runs `cargo build` with a warm target cache right after you exit, so if you only edited HTML/JS/CSS/docs you do not need to run `cargo build` yourself."
    };
    let repo_map = crate::verify_and_map::ensure_and_format_repo_map(
        &sup.db,
        &owner_agent,
        &target.slug,
        &wt_path,
    )
    .await;

    let worker_prompt = format!(
        "You are an autonomous coding worker dispatched by Guardian `{}` inside isolated git worktree `{}`.\n\
         Implement the requested change directly in the files of this repository.\n\n\
         TASK TITLE: {}\n\
         TASK SUMMARY: {}\n\
         VALIDATION SIGNAL: {}\n\n\
         CEO ENGINEERING BRIEF:\n{}\n\n\
         CTO ARCHITECTURAL CONTRACT GUIDANCE:\n{}\n\n\
         REPO CODEBASE & PITFALL MAP:\n{}\n\n\
         MANDATORY RULES:\n\
         1. NO TESTS: Do NOT add, restore, or run any tests (`#[test]`, `tests/`, `*.test.*`, `cargo test`, `npm test` are strictly forbidden).\n\
         2. NO RAW EVIDENCE IN GIT: Do not commit `.log` dumps or generated receipts.\n\
         3. {}\n\
         4. NEVER start background servers or daemons (NEVER run `last-corp serve` or `cargo run`). Your change ships as a pull request to the GitHub repository; it reaches the running app only after the owner publishes and installs a new version, so never touch `~/.local/share/lastdb-apps` or any installed copy.\n\
         5. Edit only files inside `{}`.\n\
         6. FILESYSTEM & MACOS TCC PRIVACY BOUNDS: NEVER walk or search `/`, `/Users`, or `$HOME` (commands such as `find / ...`, `bfs / ...`, `find ~ ...`, `fd ... /`, or `rg ... /` are strictly forbidden and trigger macOS TCC privacy prompts on `~/Documents`, `~/Desktop`, and `~/Downloads`). Scope all searches to this worktree (`{}`), the workspace (`{}`), or Cargo package caches (`~/.cargo/registry/src` and `~/.cargo/git/checkouts` with `-maxdepth 4`).\n\
         7. SUPERVISOR OWNS GIT PUSH & CLOSE-OUT: Leave your edits uncommitted/unpushed inside `{}` (do NOT run `git push` or `gh pr create`, and do not touch inactive or retired system tooling). If a session Stop hook reminds you about uncommitted changes or `/close-out`, ignore it and stop immediately — the LastCorp supervisor commits, pushes, and opens the PR after you exit.\n\
         8. LASTDB READS (`lastcorp`): lastcorp keeps no copy of LastDB records and memoizes no LastDB reads; LastDB's warm set is the only cache. Read by key (`read_one`, or `read_keys` for several keys in one call) or by range (`read_range`/`read_range_page`, `read_range_pages` for several pages in one call). Do not re-read a whole schema (`read_all_in_schema`) per request, poll or loop iteration when a key or range read would do, never read one record per call in a loop, and never add per-tab LastDB polling (the UI learns about changes only from `/api/changes` page versions). WorkItems: read them only through `crate::work_index` (`open_items`, `owner_open_items` for one owner, `done_items` with a limit, newest first; `all_items` only for a page that lists every item) or by key, and WorkerRuns by key with `work_index::worker_runs_for` for the items you hold; never read the whole WorkItem or WorkerRun schema. Do not edit `src/lastdb.rs`, `src/change_watch.rs`, `src/read_gate.rs` or `src/work_index.rs`, do not raise `lastdb-read-allowlist.txt`, and do not call `read_batch`, the changes list or raw `/v1/read` outside `src/lastdb.rs`. Stage 4 rejects a change that breaks this.\n\
         9. ALREADY-RESOLVED UPSTREAM CHECK: Before making edits, inspect the relevant files and `git log -n 10 --oneline` on `HEAD` (`origin/main`). If the reported defect, workflow bug, or fold-bump adaptation is ALREADY fixed on `origin/main`, do NOT make artificial edits — leave the worktree clean and begin your response with `ALREADY_FIXED: <owner/repo #PR or commit SHA> | <1-2 sentence proof citing exact file/line or commit on main>`.\n\
         10. CROSS-REPO ROOT-CAUSE CHECK: If after inspecting the repository and failure symptom you determine with concrete technical evidence that NO files in this repository are defective because the actual root-cause defect lives in a different active `<org>/<repo>` repository, do NOT make dummy edits and do NOT exit silently: output a standalone line `WRONG_REPO: <org>/<repo> — <concise root-cause diagnosis & file/endpoint evidence>` and exit cleanly without modifying files.\n\
         11. {}\n\
         12. Otherwise finish with a concise summary of what files you changed and why.",
        owner_agent, wt_str, title, summary, signal, ceo_brief, cto_reply, repo_map, build_constraint, wt_str, wt_str, crate::registry_catalog::resolve_workspace_dir().display(), wt_str, crate::pr_shepherd::GITHUB_API_QUOTA_GUARDRAIL
    );

    sup.log_ledger(
        &owner_agent,
        "WORKER_DISPATCHED",
        item_id,
        "info",
        &format!(
            "Dispatched coding worker in `{}` on branch `{}`",
            wt_str, branch_name
        ),
        json!({ "worktree": wt_str, "branch": branch_name }),
    )
    .await?;

    let worker_res = sup
        .router
        .dispatch_in_dir(
            &owner_agent,
            "normal",
            &worker_prompt,
            Some(&wt_str),
            true,
            300_000,
        )
        .await
        .map_err(|e| {
            // Router-level failure: the worker never produced output. Classify, never "clean exit".
            let msg = e.to_string();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("all_providers_exhausted")
                || lower.contains("providers failed")
                || lower.contains("out of credits")
                || lower.contains("rate_limit")
                || lower.contains("rate limit")
                || lower.contains("unauthorized")
                || lower.contains("authentication")
                || lower.contains("api key")
                || lower.contains("401")
                || lower.contains("403")
            {
                format!("provider_unavailable: {}", msg)
            } else {
                format!(
                    "worker_infra_failure: no worker output (route=none) router error: {}",
                    msg
                )
            }
        })?;
    let worker_route_label = format!(
        "{}/{}",
        worker_res.selected_provider, worker_res.selected_model
    );
    // Infra classification: the worker "ran" only if it produced a reply or selected a route.
    // Computed here, consumed only on the no-file-change path below (real edits always win).
    let worker_infra_error: Option<String> = {
        let reply_empty = worker_res.reply.trim().is_empty();
        let route_empty = worker_res.selected_provider.trim().is_empty()
            && worker_res.selected_model.trim().is_empty();
        let attempts_text = worker_res
            .attempts
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        let attempts_short: String = attempts_text.chars().take(600).collect();
        let lower = format!("{} {}", worker_res.outcome, attempts_text).to_ascii_lowercase();
        let provider_problem = lower.contains("all_providers_exhausted")
            || lower.contains("providers failed")
            || lower.contains("out of credits")
            || lower.contains("rate_limit")
            || lower.contains("rate limit")
            || lower.contains("unauthorized")
            || lower.contains("authentication")
            || lower.contains("api key")
            || lower.contains("invalid_api_key");
        if reply_empty && provider_problem {
            Some(format!(
                "provider_unavailable: no worker output (route={}) outcome={} {}",
                if route_empty {
                    "none"
                } else {
                    worker_route_label.as_str()
                },
                worker_res.outcome,
                attempts_short
            ))
        } else if reply_empty && route_empty {
            Some(format!(
                "worker_infra_failure: no worker output (route=none) outcome={} {}",
                worker_res.outcome, attempts_short
            ))
        } else if reply_empty {
            Some(format!(
                "worker_infra_failure: no worker output (route={}) outcome={} {}",
                worker_route_label, worker_res.outcome, attempts_short
            ))
        } else {
            None
        }
    };

    // ---------------------------------------------------------
    // STAGE 4: Post-Edit CTO Diff Guard, Commit, and PR / Local Merge
    // ---------------------------------------------------------
    let (_, status_porcelain, _) = run_shell_cmd(
        "/usr/bin/git",
        &["status", "--porcelain"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;
    let (_, cur_head, _) = run_shell_cmd(
        "/usr/bin/git",
        &["rev-parse", "HEAD"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;

    if status_porcelain.is_empty() && cur_head == base_sha {
        if let Some(idx) = worker_res.reply.find("ALREADY_FIXED:") {
            let evidence = worker_res.reply[idx + "ALREADY_FIXED:".len()..]
                .trim()
                .to_string();
            let now_fin = now_rfc3339();
            sup.db
                .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                    let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                    r["work_status"] = json!("completed");
                    r["updated_at"] = json!(now_fin);
                    r
                })
                .await?;

            let mut closed_pc_suffix = String::new();
            if item_id.starts_with("pc-") {
                let aut_st = crate::autonomy::read_autonomy_state(&sup.db).await;
                if let Some(pc_slug) = crate::autonomy::extract_papercut_slug(
                    &summary,
                    item_id,
                    &aut_st.triaged_papercuts,
                ) {
                    let short_head: String = base_sha.chars().take(9).collect();
                    let (fixed_by, clean_ev) = if let Some((fb, ev)) = evidence.split_once('|') {
                        let fb_trim = fb.trim();
                        (
                            if fb_trim.is_empty() {
                                format!("{} {}", domain, short_head)
                            } else {
                                fb_trim.to_string()
                            },
                            ev.trim().to_string(),
                        )
                    } else {
                        (format!("{} {}", domain, short_head), evidence.clone())
                    };
                    let close_ev = format!(
                        "Verified fixed on `{}` main (`{}`) by `{}` (`{}`): {}",
                        domain, short_head, owner_agent, worker_route_label, clean_ev
                    );
                    if let Ok((pc_ok, _, _)) = run_declared_defect_cli(
                        &[
                            "close",
                            &pc_slug,
                            "--state",
                            "fixed",
                            "--evidence",
                            &close_ev,
                            "--fixed-by",
                            &fixed_by,
                        ],
                        8_000,
                    )
                    .await
                    {
                        crate::probes::invalidate_papercut_probe_cache();
                        if pc_ok {
                            closed_pc_suffix =
                                format!(" · closed `{}` as fixed (`{}`)", pc_slug, fixed_by);
                        }
                    }
                }
            }

            let sig_note = format!(
                "Verified already fixed upstream on `{}` (`HEAD` `{}`){}: {}",
                domain,
                base_sha.chars().take(9).collect::<String>(),
                closed_pc_suffix,
                evidence
            );
            upsert_worker_run(
                sup,
                item_id,
                json!({
                    "exec_stage": "verified",
                    "worker_route": worker_route_label,
                    "commit_sha": base_sha.chars().take(9).collect::<String>(),
                    "signal_output": sig_note,
                    "worker_summary": worker_res.reply,
                    "last_error": "",
                }),
            )
            .await?;

            sup.log_ledger(
                &owner_agent,
                "WORK_VERIFIED_UPSTREAM",
                item_id,
                "approved",
                &format!(
                    "Verified '{}' already fixed on `{}` main via `{}`",
                    title, domain, worker_route_label
                ),
                json!({
                    "item_id": item_id,
                    "domain": domain,
                    "evidence": evidence,
                    "route": worker_route_label,
                }),
            )
            .await?;

            let _ = sup.compile_daily_digest("COO").await;
            return Ok(());
        }
        if crate::reroute::try_reroute_wrong_repo(
            sup,
            crate::reroute::RerouteContext {
                item_id,
                title: &title,
                old_domain: &domain,
                old_owner: &owner_agent,
                summary: &summary,
                validation_signal: &signal,
                local_dir: &target.local_dir,
                wt_path: &wt_path,
                branch_name: &branch_name,
                worker_route_label: &worker_route_label,
                worker_reply: &worker_res.reply,
            },
        )
        .await?
        {
            return Ok(());
        }
        let _ = upsert_worker_run(
            sup,
            item_id,
            json!({
                "worker_route": worker_route_label,
                "worker_summary": worker_res.reply,
            }),
        )
        .await;
        // Infra/provider failures are NOT a clean exit: they keep their own stable prefix so
        // retry policy does not treat them as "worker found nothing".
        if let Some(infra) = worker_infra_error {
            let _ = upsert_worker_run(
                sup,
                item_id,
                json!({ "exec_stage": "failed", "last_error": infra }),
            )
            .await;
            return Err(infra.into());
        }
        let excerpt: String = worker_res
            .reply
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect();
        // Keep the legacy phrase "without modifying any files" so the existing single
        // auto-retry for real no-change results continues to apply to this variant only.
        return Err(format!(
            "worker_no_change: coding worker replied but exited without modifying any files in the worktree (route={}): {}",
            worker_route_label, excerpt
        )
        .into());
    }

    if !status_porcelain.is_empty() {
        let _ = run_shell_cmd("/usr/bin/git", &["add", "-A"], Some(&wt_path), false, 5_000).await?;
    }

    // Inspect changed file paths against base_sha for prohibited test files or raw logs!
    let (_, changed_files, _) = run_shell_cmd(
        "/usr/bin/git",
        &["diff", "--name-only", &base_sha],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;

    for path_line in changed_files.lines() {
        let lower_p = path_line.to_ascii_lowercase();
        if lower_p.starts_with("tests/")
            || lower_p.starts_with("test/")
            || lower_p.ends_with("_test.rs")
            || lower_p.contains(".test.")
            || lower_p.contains(".spec.")
            || lower_p.ends_with(".log")
        {
            return Err(format!(
                "CTO Post-Edit Diff Guard blocked prohibited file `{}` (violates no-tests / generated-evidence policy)",
                path_line
            )
            .into());
        }
    }

    // Commit if staged changes exist
    let (_, staged_check, _) = run_shell_cmd(
        "/usr/bin/git",
        &["status", "--porcelain"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;
    if !staged_check.is_empty() {
        let commit_msg = format!(
            "feat: {}\n\nWorkItem: {}\nRouted-Via: {}",
            title, item_id, worker_route_label
        );
        let (cok, cout, cerr) = run_shell_cmd(
            "/usr/bin/git",
            &["commit", "-m", &commit_msg],
            Some(&wt_path),
            false,
            10_000,
        )
        .await?;
        if !cok {
            return Err(format!("git commit failed: {} {}", cout, cerr).into());
        }
    }

    let (_, commit_sha, _) = run_shell_cmd(
        "/usr/bin/git",
        &["rev-parse", "--short", "HEAD"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;
    let (_, diff_stat, _) = run_shell_cmd(
        "/usr/bin/git",
        &["diff", "--stat", &base_sha, "HEAD"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;

    if let Some(gh_repo) = &target.github_repo {
        // lastcorp's own source passes the Stage 4 gates in the worktree before anything is pushed.
        if target.slug == "lastcorp" {
            let gates = stage4_self_gates(&wt_path, item_id, &commit_sha)
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
            signal = format!("{} (Stage 4 gates: {})", signal, gates);
        }
        // Push branch & create Ready-for-Review GitHub PR + arm auto-merge!
        let (pok, pout, perr) = run_shell_cmd(
            "/usr/bin/git",
            &["push", "-u", "origin", &branch_name],
            Some(&wt_path),
            true,
            45_000,
        )
        .await?;
        if !pok {
            return Err(format!("git push failed: {} {}", pout, perr).into());
        }

        let pr_body = format!(
            "## Summary\n{}\n\n## Changes\n```\n{}\n```\n\n## Worker & Contract Audit\n- **WorkItem**: `{}`\n- **Owner Guardian**: `{}`\n- **CEO Scope (`{}`)**:\n{}\n- **CTO Verdict (`{}`)**: {}\n- **Worker Route**: `{}`\n- **Validation Signal**: `{}`",
            summary, diff_stat, item_id, owner_agent, ceo_route_label, ceo_brief, cto_route_label, cto_reply, worker_route_label, signal
        );

        let (prok, prout, prerr) = run_shell_cmd(
            "gh",
            &[
                "pr",
                "create",
                "-R",
                gh_repo,
                "--base",
                "main",
                "--head",
                &branch_name,
                "--title",
                &title,
                "--body",
                &pr_body,
            ],
            Some(&wt_path),
            true,
            30_000,
        )
        .await?;
        if !prok {
            return Err(format!("gh pr create failed: {} {}", prout, prerr).into());
        }

        let pr_url = prout.lines().last().unwrap_or(&prout).trim().to_string();
        let pr_num = pr_url.rsplit('/').next().unwrap_or("").trim().to_string();

        // Arm auto-merge (non-fatal if branch protection doesn't require queue)
        if !pr_num.is_empty() {
            let _ = run_shell_cmd(
                "gh",
                &[
                    "pr",
                    "merge",
                    &pr_num,
                    "-R",
                    gh_repo,
                    "--auto",
                    "--squash",
                    "--delete-branch",
                ],
                Some(&wt_path),
                true,
                15_000,
            )
            .await;
        }

        let now_fin = now_rfc3339();
        sup.db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("pr_open");
                r["updated_at"] = json!(now_fin);
                r
            })
            .await?;

        upsert_worker_run(
            sup,
            item_id,
            json!({
                "exec_stage": "pr_watching",
                "worker_route": worker_route_label,
                "commit_sha": commit_sha,
                "diff_stat": diff_stat,
                "pr_url": pr_url,
                "pr_number": pr_num,
                "worker_summary": worker_res.reply,
            }),
        )
        .await?;

        sup.log_ledger(
            &owner_agent,
            "PR_OPENED",
            item_id,
            "approved",
            &format!(
                "Opened PR {} via `{}` (commit `{}`)",
                pr_url, worker_route_label, commit_sha
            ),
            json!({ "pr_url": pr_url, "commit": commit_sha, "route": worker_route_label }),
        )
        .await?;
    } else {
        // Local-only repository (`last-corp-rust` self-modification):
        let signal_out = stage4_self_gates(&wt_path, item_id, &commit_sha)
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;

        // Self-heal local `main` checkout if any stray unstaged file appeared, then fast-forward merge cleanly!
        let (_, main_dirty, _) = run_shell_cmd(
            "/usr/bin/git",
            &["status", "--porcelain"],
            Some(&target.local_dir),
            false,
            5_000,
        )
        .await?;
        if !main_dirty.is_empty() {
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["reset", "--hard", "HEAD"],
                Some(&target.local_dir),
                false,
                5_000,
            )
            .await;
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["clean", "-fd"],
                Some(&target.local_dir),
                false,
                5_000,
            )
            .await;
        }

        let mut landed_where = format!("branch `{}` ({})", branch_name, commit_sha);
        let (mok, _, _) = run_shell_cmd(
            "/usr/bin/git",
            &["merge", "--ff-only", &branch_name],
            Some(&target.local_dir),
            false,
            10_000,
        )
        .await?;
        if mok {
            landed_where = format!("merged to local `main` (`{}`)", commit_sha);
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["worktree", "remove", "--force", &wt_str],
                Some(&target.local_dir),
                false,
                10_000,
            )
            .await;
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["branch", "-D", &branch_name],
                Some(&target.local_dir),
                false,
                5_000,
            )
            .await;
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["worktree", "prune"],
                Some(&target.local_dir),
                false,
                5_000,
            )
            .await;
        }

        let now_fin = now_rfc3339();
        sup.db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("completed");
                r["updated_at"] = json!(now_fin);
                r
            })
            .await?;

        upsert_worker_run(
            sup,
            item_id,
            json!({
                "exec_stage": "verified",
                "worker_route": worker_route_label,
                "commit_sha": commit_sha,
                "diff_stat": diff_stat,
                "pr_url": landed_where,
                "signal_output": signal_out,
                "worker_summary": worker_res.reply,
            }),
        )
        .await?;

        sup.log_ledger(
            &owner_agent,
            "WORK_DELIVERED",
            item_id,
            "approved",
            &format!(
                "Delivered '{}' via `{}` ({}; {})",
                title, worker_route_label, landed_where, signal_out
            ),
            json!({
                "commit": commit_sha,
                "diff_stat": diff_stat,
                "route": worker_route_label,
            }),
        )
        .await?;
    }

    let _ = sup.compile_daily_digest("COO").await;
    Ok(())
}

/// Stage 4 gates for lastcorp's own source (UI JS syntax, UI size cap, LastDB read rules, full
/// `cargo build`). Runs in the worktree before anything leaves the machine.
pub(crate) async fn stage4_self_gates(
    wt_path: &Path,
    item_id: &str,
    commit_sha: &str,
) -> Result<String, String> {
    let wt_str = wt_path.to_string_lossy().to_string();
    // Gate 1: Verify `<script>` JS syntax in `src/ui.html` via `node --check` so broken UI JS can never merge!
    let ui_file = wt_path.join("src/ui.html");
    if ui_file.exists() {
        if let Ok(ui_html) = tokio::fs::read_to_string(&ui_file).await {
            let ui_line_count = ui_html.lines().count();
            if ui_line_count > 3800 {
                return Err(format!(
                    "Stage 4 Minimal-UI Anti-Bloat gate rejected `src/ui.html` ({} lines > 3800 line cap): keep the Grokbot Agent-First UI minimal and implement capabilities in Rust backend or inside `#diagnostics-backdrop` without bloating `src/ui.html`.",
                    ui_line_count
                )
                );
            }
            if let (Some(s_open), Some(s_close)) =
                (ui_html.rfind("<script>"), ui_html.rfind("</script>"))
            {
                if s_close > s_open + 8 {
                    let js_code = &ui_html[s_open + 8..s_close];
                    let tmp_js =
                        std::env::temp_dir().join(format!("lastcorp-ui-gate-{}.js", item_id));
                    if tokio::fs::write(&tmp_js, js_code).await.is_ok() {
                        let tmp_str = tmp_js.to_string_lossy().to_string();
                        let (js_ok, js_out, js_err) =
                            run_shell_cmd("node", &["--check", &tmp_str], None, false, 8_000)
                                .await?;
                        let _ = tokio::fs::remove_file(&tmp_js).await;
                        if !js_ok {
                            return Err(format!(
                                "Stage 4 UI JavaScript syntax gate (`node --check`) blocked broken script in `src/ui.html`: {} {}",
                                js_out, js_err
                            )
                            );
                        }
                    }
                }
            }
        }
    }

    // Gate 1b: LastDB read rules (no record copies, batched key/range reads, no per-tab
    // polling); see `src/read_gate.rs`.
    if let Err(msg) = crate::read_gate::lastdb_read_gate(wt_path).await {
        return Err(msg);
    }

    // Gate 2: Full `cargo build` (reusing warm target cache) so both Rust compilation and `~/.local/bin/last-corp` binary stay green!
    let mut signal_out = format!("Committed {} in worktree {}", commit_sha, wt_str);
    if wt_path.join("Cargo.toml").exists() {
        let (bld_ok, bld_out, bld_err) =
            run_shell_cmd("cargo", &["build"], Some(wt_path), false, 90_000).await?;
        if !bld_ok {
            return Err(format!(
                "Stage 4 `cargo build` gate failed in worktree: {} {}",
                bld_out, bld_err
            ));
        }
        signal_out = format!(
            "cargo build + node --check green on commit `{}`",
            commit_sha
        );
    }

    Ok(signal_out)
}

fn extract_retry_tags(signal_output: &str) -> String {
    let mut tags = Vec::new();
    if signal_output.contains("[auto-retry-2]") {
        tags.push("[auto-retry-2]");
    } else if signal_output.contains("[auto-retry-1]") {
        tags.push("[auto-retry-1]");
    }
    if signal_output.contains("[transient-retry-2]") {
        tags.push("[transient-retry-2]");
    } else if signal_output.contains("[transient-retry-1]") {
        tags.push("[transient-retry-1]");
    }
    tags.join(" ")
}

fn parse_timestamp_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ts) = parse_rfc3339_secs(trimmed) {
        return Some(ts);
    }
    if let (Some(dot), true) = (trimmed.find('.'), trimmed.ends_with('Z')) {
        let normalized = format!("{}Z", &trimmed[..dot]);
        return parse_rfc3339_secs(&normalized);
    }
    None
}

fn latest_activity_secs(work_item: &Value, worker_run: Option<&Value>) -> Option<u64> {
    let wi_updated = work_item
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(parse_timestamp_secs);
    let run_updated = worker_run
        .and_then(|r| r.get("updated_at"))
        .and_then(Value::as_str)
        .and_then(parse_timestamp_secs);
    match (wi_updated, run_updated) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => work_item
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_secs),
    }
}

fn infer_github_repo_for_domain(domain: &str) -> Option<String> {
    let trimmed = domain.trim();
    if trimmed.is_empty() || trimmed.contains('*') || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_self_domain(&lower) {
        return Some(format!("{}/lastcorp", crate::config_env::self_repo_org()));
    }
    if let Some((org, slug)) = trimmed.split_once('/') {
        let (o, s) = (org.trim(), slug.trim());
        if !o.is_empty() && !s.is_empty() && !s.contains('/') {
            return Some(format!("{}/{}", o, s));
        }
    } else if let Ok(default_org) = env::var("LASTCORP_GITHUB_ORG") {
        let o = default_org.trim();
        if !o.is_empty() {
            return Some(format!("{}/{}", o, trimmed));
        }
    }
    resolve_repo_target(trimmed)
        .ok()
        .and_then(|t| t.github_repo)
}

pub(crate) fn strip_pc_regression_suffix(item_id: &str) -> &str {
    if let Some((prefix, suffix)) = item_id.rsplit_once("-r") {
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return prefix;
        }
    }
    item_id
}

pub(crate) fn extract_canonical_papercut_slug(
    title: &str,
    summary: &str,
    validation_signal: &str,
    item_id: &str,
    triaged_papercuts: &[String],
) -> Option<String> {
    let mut found: Vec<String> = Vec::new();
    for field in [summary, title, validation_signal] {
        for raw in field.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '`' | '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>'
                )
        }) {
            let trimmed = raw.trim_end_matches(['.', ':', '!', '?']);
            let bare = trimmed.split('#').next().unwrap_or(trimmed);
            if bare.starts_with("papercut-")
                && bare.len() > 12
                && bare
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                && !found.iter().any(|existing| existing == bare)
            {
                found.push(bare.to_string());
            }
        }
    }

    if item_id.starts_with("pc-") {
        let base_id = strip_pc_regression_suffix(item_id);
        if let Some(exact) = found.iter().find(|slug| {
            let sid = crate::autonomy::stable_papercut_item_id(slug);
            sid == item_id || sid == base_id
        }) {
            return Some(exact.clone());
        }
    }

    if let Some(first) = found.into_iter().next() {
        return Some(first);
    }

    if item_id.starts_with("pc-") {
        let base_id = strip_pc_regression_suffix(item_id);
        return triaged_papercuts.iter().find_map(|entry| {
            let bare = entry.split('#').next().unwrap_or(entry.as_str()).trim();
            let sid = crate::autonomy::stable_papercut_item_id(bare);
            (sid == item_id || sid == base_id).then(|| bare.to_string())
        });
    }
    None
}

async fn run_declared_defect_cli(
    args: &[&str],
    timeout_ms: u64,
) -> Result<(bool, String, String), String> {
    let mut cmd = crate::registry_catalog::declared_defect_cli_command(args)
        .ok_or_else(|| "declared defect tracker CLI is unavailable".to_string())?;
    let out = tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .map_err(|_| format!("defect CLI timed out after {}ms", timeout_ms))?
        .map_err(|e| format!("failed to spawn defect CLI: {}", e))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

#[derive(Debug, Clone)]
struct PapercutShowStatus {
    state: String,
    fixed_by: String,
    verified_by: String,
}

async fn query_papercut_show_status(slug: &str) -> Option<PapercutShowStatus> {
    let (ok, stdout, _) = run_declared_defect_cli(&["show", slug], 4_000).await.ok()?;
    if !ok || stdout.trim().is_empty() {
        return None;
    }
    let mut state = String::new();
    let mut fixed_by = String::new();
    let mut verified_by = String::new();
    for line in stdout.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let val = v.trim();
        match k.trim() {
            "state" => state = val.to_ascii_lowercase(),
            "fixed_by" => fixed_by = val.to_string(),
            "verified_by" => verified_by = val.to_string(),
            _ => {}
        }
    }
    if state.is_empty() {
        return None;
    }
    Some(PapercutShowStatus {
        state,
        fixed_by,
        verified_by,
    })
}

fn is_resolved_papercut_state(state: &str) -> bool {
    matches!(
        state,
        "fixed" | "verified" | "wontfix" | "retired" | "duplicate"
    )
}

/// Qualification work represents a required re-run of the original symptom. A source fix is
/// only a prerequisite, so this work can complete automatically only after explicit verification.
fn can_auto_complete_for_resolved_papercut(work_item_record: &Value, state: &str) -> bool {
    if work_item_record.get("work_kind").and_then(Value::as_str) == Some("papercut_qualification") {
        return state == "verified";
    }
    is_resolved_papercut_state(state)
}

pub(crate) async fn prune_item_worktrees(
    item_id: &str,
    domain: &str,
    recorded_worktree_path: &str,
) {
    let wt_root = crate::config_env::worktree_root();
    let target = resolve_repo_target(domain).ok();
    let mut candidates: Vec<PathBuf> = Vec::new();

    if !recorded_worktree_path.is_empty()
        && crate::config_env::is_managed_worktree_path(Path::new(recorded_worktree_path))
    {
        candidates.push(PathBuf::from(recorded_worktree_path));
    }
    if let Some(ref t) = target {
        let std_wt = wt_root.join(format!("{}-lastcorp-{}", t.slug, item_id));
        if !candidates.contains(&std_wt) {
            candidates.push(std_wt);
        }
        if t.is_portal {
            let portal_wt = wt_root.join(format!("lastcorp-{}", item_id));
            if !candidates.contains(&portal_wt) {
                candidates.push(portal_wt);
            }
        }
    }
    if item_id.len() >= 4 {
        let suffix = format!("-lastcorp-{}", item_id);
        let exact_portal = format!("lastcorp-{}", item_id);
        if let Ok(mut rd) = tokio::fs::read_dir(&wt_root).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(&suffix) || name == exact_portal {
                    let p = entry.path();
                    if !candidates.contains(&p) {
                        candidates.push(p);
                    }
                }
            }
        }
    }

    let branch = format!("lastcorp/{}", item_id);
    for wt in candidates {
        if !(wt.starts_with(&wt_root) || crate::config_env::is_managed_worktree_path(&wt))
            || !wt.exists()
        {
            continue;
        }
        let wt_str = wt.to_string_lossy().to_string();
        if let Some(ref t) = target {
            if !t.is_portal {
                let _ = run_shell_cmd(
                    "/usr/bin/git",
                    &["worktree", "remove", "--force", &wt_str],
                    Some(&t.local_dir),
                    false,
                    10_000,
                )
                .await;
            }
        }
        if wt.exists() {
            let _ = tokio::fs::remove_dir_all(&wt).await;
        }
    }

    if let Some(ref t) = target {
        if t.is_portal {
            for sub in [".portal/git", ".portal/repo.git", ".portal/bare"] {
                let bare = t.local_dir.join(sub);
                if bare.exists() {
                    let _ = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "prune"],
                        Some(&bare),
                        false,
                        5_000,
                    )
                    .await;
                    let _ = run_shell_cmd(
                        "/usr/bin/git",
                        &["branch", "-D", &branch],
                        Some(&bare),
                        false,
                        5_000,
                    )
                    .await;
                }
            }
        } else {
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["worktree", "prune"],
                Some(&t.local_dir),
                false,
                5_000,
            )
            .await;
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["branch", "-D", &branch],
                Some(&t.local_dir),
                false,
                5_000,
            )
            .await;
        }
    }
}

async fn complete_work_item_resolved_upstream(
    sup: &CompanySupervisor,
    item_id: &str,
    owner_agent: &str,
    domain: &str,
    recorded_wt: &str,
    slug: &str,
    info: &PapercutShowStatus,
    open_items_for_wake: Option<&[crate::lastdb::StoredRecord]>,
) -> bool {
    let now = now_rfc3339();
    let actor = if owner_agent.is_empty() {
        "AppEcosystemGuardian"
    } else {
        owner_agent
    };
    let worker_summary = format!(
        "Auto-completed: linked papercut {} already resolved upstream (state={})",
        slug, info.state
    );
    let credit = if !info.fixed_by.is_empty() {
        format!(" · fixed_by `{}`", info.fixed_by)
    } else if !info.verified_by.is_empty() {
        format!(" · verified_by `{}`", info.verified_by)
    } else {
        String::new()
    };
    let signal_note = format!("{}{}", worker_summary, credit);

    if sup
        .db
        .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
            let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
            r["work_status"] = json!("completed");
            r["finished"] = json!(true);
            r["updated_at"] = json!(now);
            r
        })
        .await
        .is_err()
    {
        return false;
    }

    let _ = upsert_worker_run(
        sup,
        item_id,
        json!({
            "exec_stage": "completed",
            "worker_summary": worker_summary,
            "signal_output": signal_note,
            "last_error": "",
            "worktree_path": "",
        }),
    )
    .await;

    prune_item_worktrees(item_id, domain, recorded_wt).await;

    let _ = sup
        .log_ledger(
            actor,
            "PAPERCUT_RECONCILED_COMPLETE",
            item_id,
            "approved",
            &signal_note,
            json!({
                "item_id": item_id,
                "papercut_slug": slug,
                "papercut_state": info.state,
                "fixed_by": info.fixed_by,
                "verified_by": info.verified_by,
            }),
        )
        .await;

    if let Some(items) = open_items_for_wake {
        wake_downstream_dependents(sup, item_id, items).await;
    }
    true
}

/// Checks whether a `WorkItem` references a resolved `papercut-...` slug. Qualification work
/// requires explicit `verified` state; other work can complete for any resolved state. If so (and
/// the item does not own an open PR), marks it completed, prunes local worktrees, and logs an
/// `ActionLedger` entry.
pub async fn auto_complete_if_papercut_resolved(
    sup: &CompanySupervisor,
    work_item_record: &Value,
) -> bool {
    if crate::agent_tools::is_managed_work(work_item_record) {
        return false;
    }
    let work_status = work_item_record
        .get("work_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if work_status == "pr_open" || crate::work_index::is_finished(work_status) {
        return false;
    }
    let item_id = work_item_record
        .get("item_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if item_id.is_empty() {
        return false;
    }
    let title = work_item_record
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let summary = work_item_record
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("");
    let signal = work_item_record
        .get("validation_signal")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut slug = extract_canonical_papercut_slug(title, summary, signal, item_id, &[]);
    if slug.is_none() && item_id.starts_with("pc-") {
        let aut_st = crate::autonomy::read_autonomy_state(&sup.db).await;
        slug = extract_canonical_papercut_slug(
            title,
            summary,
            signal,
            item_id,
            &aut_st.triaged_papercuts,
        );
    }
    let Some(slug) = slug else {
        return false;
    };
    let Some(info) = query_papercut_show_status(&slug).await else {
        return false;
    };
    if !can_auto_complete_for_resolved_papercut(work_item_record, &info.state) {
        return false;
    }

    let recorded_wt = crate::work_index::worker_runs_for(&sup.db, &[item_id])
        .await
        .ok()
        .and_then(|map| {
            map.get(item_id).and_then(|r| {
                r.record
                    .get("worktree_path")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
        })
        .unwrap_or_default();
    let owner_agent = work_item_record
        .get("owner_agent")
        .and_then(Value::as_str)
        .unwrap_or("AppEcosystemGuardian");
    let domain = work_item_record
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or("");

    complete_work_item_resolved_upstream(
        sup,
        item_id,
        owner_agent,
        domain,
        &recorded_wt,
        &slug,
        &info,
        None,
    )
    .await
}

pub(crate) fn is_transient_provider_pause_error(last_error: &str) -> bool {
    let lower = last_error.to_ascii_lowercase();
    if lower.contains("exhausted ci repair")
        || lower.contains("remained red after bounded autonomous repair")
    {
        return false;
    }
    // `provider_unavailable:` is transient (bounded by `[transient-retry-N]`); `repo_missing`,
    // `repo_auth` and `worker_infra_failure` are deliberately not.
    lower.contains("provider_unavailable:")
        || lower.contains("all_providers_exhausted")
        || lower.contains("timed out")
        || lower.contains("503")
}

fn any_router_provider_healthy(providers: &[Value], now_iso: &str) -> bool {
    providers.iter().any(|p| {
        let enabled = p.get("enabled").and_then(Value::as_str).unwrap_or("true") == "true";
        let credit_ok = matches!(
            p.get("credit_status")
                .and_then(Value::as_str)
                .unwrap_or("auth_ready"),
            "has_credits" | "auth_ready"
        );
        let in_cooldown = p
            .get("cooldown_until")
            .and_then(Value::as_str)
            .is_some_and(|cd| !cd.is_empty() && cd > now_iso);
        enabled && credit_ok && !in_cooldown
    })
}

fn reconcile_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Reconciles daemon-restart orphaned `executing`/`worktree_coding`/`verifying` runs, transient
/// provider-exhaustion `agent_paused` items (>10m old once a router provider is healthy), and
/// open items whose linked `papercut-...` slug is already resolved upstream.
///
/// Returns `(total_reconciled_count, upstream_resolved_papercut_item_ids)`.
pub(crate) async fn reconcile_orphaned_and_upstream_resolved_work_with_report(
    sup: &CompanySupervisor,
) -> (usize, Vec<String>) {
    let _guard = reconcile_mutex().lock().await;
    let Ok(open_items) = crate::work_index::open_items(&sup.db).await else {
        return (0, Vec::new());
    };
    let open_items: Vec<_> = open_items
        .into_iter()
        .filter(|item| !crate::agent_tools::is_managed_work(&item.record))
        .collect();
    if open_items.is_empty() {
        return (0, Vec::new());
    }

    let item_ids: Vec<&str> = open_items
        .iter()
        .map(crate::work_index::item_id)
        .filter(|id| !id.is_empty())
        .collect();
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &item_ids)
        .await
        .unwrap_or_default();

    let mut orphaned_ids: HashSet<String> = HashSet::new();
    let mut repos_to_probe: Vec<String> = Vec::new();
    let mut item_gh_repo: HashMap<String, String> = HashMap::new();

    for wi in &open_items {
        let item_id = crate::work_index::item_id(wi);
        if item_id.is_empty() || is_worker_active_in_process(item_id) {
            continue;
        }
        let work_status = wi
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if crate::work_index::is_finished(work_status) {
            continue;
        }
        let exec_stage = runs_by_id
            .get(item_id)
            .and_then(|r| r.record.get("exec_stage"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_orphaned_exec = work_status == "executing"
            || (work_status != "pr_open" && matches!(exec_stage, "worktree_coding" | "verifying"));
        if !is_orphaned_exec {
            continue;
        }

        orphaned_ids.insert(item_id.to_string());
        let domain = wi
            .record
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(gh_repo) = infer_github_repo_for_domain(domain) {
            if !repos_to_probe.contains(&gh_repo) {
                repos_to_probe.push(gh_repo.clone());
            }
            item_gh_repo.insert(item_id.to_string(), gh_repo);
        }
    }

    let batched_prs = if repos_to_probe.is_empty() {
        HashMap::new()
    } else {
        crate::probes::probe_github_prs_batched(&repos_to_probe).await
    };

    let mut reconciled_count = 0usize;
    let mut resolved_papercut_ids: Vec<String> = Vec::new();
    let mut handled_ids: HashSet<String> = HashSet::new();

    // Step 1: Recover orphaned executing runs whose PR already exists on GitHub branch `lastcorp/<item_id>`.
    for wi in &open_items {
        let item_id = crate::work_index::item_id(wi);
        if !orphaned_ids.contains(item_id) {
            continue;
        }
        let Some(gh_repo) = item_gh_repo.get(item_id) else {
            continue;
        };
        let expected_branch = format!("lastcorp/{}", item_id);
        let Some(open_pr) = batched_prs
            .get(gh_repo)
            .and_then(|prs| prs.iter().find(|pr| pr.branch == expected_branch))
        else {
            continue;
        };

        let now = now_rfc3339();
        let pr_num_str = open_pr.number.to_string();
        let pr_url = format!("https://github.com/{}/pull/{}", gh_repo, open_pr.number);
        let owner_agent = wi
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("COO");

        if sup
            .db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("pr_open");
                r["updated_at"] = json!(now);
                r
            })
            .await
            .is_ok()
        {
            let _ = upsert_worker_run(
                sup,
                item_id,
                json!({
                    "exec_stage": "pr_watching",
                    "pr_url": pr_url,
                    "pr_number": pr_num_str,
                    "branch_name": expected_branch,
                    "last_error": "",
                }),
            )
            .await;
            let _ = sup
                .log_ledger(
                    owner_agent,
                    "ORPHAN_PR_RECOVERED",
                    item_id,
                    "approved",
                    &format!(
                        "Recovered daemon-restart orphaned executing run `{}` onto open PR {}#{}",
                        item_id, gh_repo, open_pr.number
                    ),
                    json!({
                        "item_id": item_id,
                        "repo": gh_repo,
                        "pr_number": pr_num_str,
                        "pr_url": pr_url,
                    }),
                )
                .await;
            handled_ids.insert(item_id.to_string());
            reconciled_count += 1;
        }
    }

    let mut triaged_cache: Option<Vec<String>> = None;
    let mut papercut_cache: HashMap<String, Option<PapercutShowStatus>> = HashMap::new();
    let mut router_healthy_cache: Option<bool> = None;
    let now_secs = now_epoch_secs();
    let now_iso = now_rfc3339();

    for wi in &open_items {
        let item_id = crate::work_index::item_id(wi);
        if item_id.is_empty()
            || handled_ids.contains(item_id)
            || is_worker_active_in_process(item_id)
        {
            continue;
        }
        let work_status = wi
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if crate::work_index::is_finished(work_status) {
            continue;
        }

        let owner_agent = wi
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("AppEcosystemGuardian");
        let domain = wi
            .record
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("");
        let title = wi.record.get("title").and_then(Value::as_str).unwrap_or("");
        let summary = wi
            .record
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("");
        let signal = wi
            .record
            .get("validation_signal")
            .and_then(Value::as_str)
            .unwrap_or("");
        let run_rec = runs_by_id.get(item_id).map(|r| &r.record);
        let recorded_wt = run_rec
            .and_then(|r| r.get("worktree_path"))
            .and_then(Value::as_str)
            .unwrap_or("");

        // Step 2 (Gap #2): Auto-complete non-pr_open items whose linked papercut is already resolved upstream.
        if work_status != "pr_open" {
            let mut slug_opt =
                extract_canonical_papercut_slug(title, summary, signal, item_id, &[]);
            if slug_opt.is_none() && item_id.starts_with("pc-") {
                let triaged = match triaged_cache.as_ref() {
                    Some(list) => list,
                    None => {
                        let st = crate::autonomy::read_autonomy_state(&sup.db).await;
                        triaged_cache.insert(st.triaged_papercuts)
                    }
                };
                slug_opt =
                    extract_canonical_papercut_slug(title, summary, signal, item_id, triaged);
            }
            if let Some(slug) = slug_opt {
                let show_res = if let Some(cached) = papercut_cache.get(&slug) {
                    cached.clone()
                } else {
                    let fetched = query_papercut_show_status(&slug).await;
                    papercut_cache.insert(slug.clone(), fetched.clone());
                    fetched
                };
                if let Some(info) = show_res {
                    if can_auto_complete_for_resolved_papercut(&wi.record, &info.state)
                        && complete_work_item_resolved_upstream(
                            sup,
                            item_id,
                            owner_agent,
                            domain,
                            recorded_wt,
                            &slug,
                            &info,
                            Some(&open_items),
                        )
                        .await
                    {
                        resolved_papercut_ids.push(item_id.to_string());
                        reconciled_count += 1;
                        continue;
                    }
                }
            }
        }

        // Step 3 (Gap #1): Reset daemon-restart orphaned executing runs back to active / queued.
        if orphaned_ids.contains(item_id) {
            let latest_ts = latest_activity_secs(&wi.record, run_rec).unwrap_or(0);
            if latest_ts > 0 && now_secs.saturating_sub(latest_ts) > ORPHAN_EXECUTING_MIN_AGE_SECS {
                let exec_stage = run_rec
                    .and_then(|r| r.get("exec_stage"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if sup
                    .db
                    .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                        let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                        r["work_status"] = json!("active");
                        r["updated_at"] = json!(now_iso);
                        r
                    })
                    .await
                    .is_ok()
                {
                    let _ = upsert_worker_run(
                        sup,
                        item_id,
                        json!({
                            "exec_stage": "queued",
                            "last_error": "",
                            "worktree_path": "",
                        }),
                    )
                    .await;
                    let _ = sup
                        .log_ledger(
                            owner_agent,
                            "ORPHAN_EXECUTION_RECOVERED",
                            item_id,
                            "info",
                            "Recovered daemon-restart orphaned executing run back to queued",
                            json!({
                                "item_id": item_id,
                                "prev_status": work_status,
                                "prev_stage": exec_stage,
                            }),
                        )
                        .await;
                    sup.wake_agent(owner_agent).await;
                    reconciled_count += 1;
                }
            }
            continue;
        }

        // Step 4 (Gap #1): Auto-recover transient provider-exhaustion `agent_paused` items (>10m old)
        // when at least one router provider is healthy (max 2 retries via `[transient-retry-N]`).
        if work_status == "agent_paused" {
            let Some(run) = run_rec else {
                continue;
            };
            let last_err = run.get("last_error").and_then(Value::as_str).unwrap_or("");
            let sig_out = run
                .get("signal_output")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sig_out.contains("[ci-repair-attempted-2]")
                || sig_out.contains("[transient-retry-2]")
                || !is_transient_provider_pause_error(last_err)
            {
                continue;
            }
            let latest_ts = latest_activity_secs(&wi.record, Some(run)).unwrap_or(0);
            if latest_ts == 0
                || now_secs.saturating_sub(latest_ts) <= TRANSIENT_PAUSE_REQUEUE_MIN_AGE_SECS
            {
                continue;
            }

            let router_healthy = match router_healthy_cache {
                Some(h) => h,
                None => {
                    let healthy = sup
                        .router
                        .list_providers()
                        .await
                        .map(|providers| any_router_provider_healthy(&providers, &now_iso))
                        .unwrap_or(false);
                    router_healthy_cache = Some(healthy);
                    healthy
                }
            };
            if !router_healthy {
                continue;
            }

            let next_tag = if sig_out.contains("[transient-retry-1]") {
                "[transient-retry-2]"
            } else {
                "[transient-retry-1]"
            };
            let cleaned_sig = sig_out
                .replace("[transient-retry-1]", "")
                .trim()
                .to_string();
            let next_sig = if cleaned_sig.is_empty() {
                next_tag.to_string()
            } else {
                format!("{} {}", next_tag, cleaned_sig)
            };

            if sup
                .db
                .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                    let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                    r["work_status"] = json!("active");
                    r["updated_at"] = json!(now_iso);
                    r
                })
                .await
                .is_ok()
            {
                let _ = upsert_worker_run(
                    sup,
                    item_id,
                    json!({
                        "exec_stage": "queued",
                        "last_error": "",
                        "signal_output": next_sig,
                        "worktree_path": "",
                    }),
                )
                .await;
                let _ = sup
                    .log_ledger(
                        owner_agent,
                        "TRANSIENT_PAUSE_RECOVERED",
                        item_id,
                        "info",
                        &format!(
                            "Auto-requeued transient provider-exhaustion pause on `{}` ({})",
                            item_id, next_tag
                        ),
                        json!({
                            "item_id": item_id,
                            "retry_tag": next_tag,
                            "prev_error": last_err,
                        }),
                    )
                    .await;
                sup.wake_agent(owner_agent).await;
                reconciled_count += 1;
            }
        }
    }

    (reconciled_count, resolved_papercut_ids)
}

/// Reconciles daemon-restart orphaned `executing` / `worktree_coding` / `verifying` runs,
/// transient provider-exhaustion `agent_paused` items (>10m old when a healthy provider is
/// available), and open `WorkItem`s whose linked papercut is already resolved upstream.
pub async fn reconcile_orphaned_and_upstream_resolved_work(sup: &CompanySupervisor) -> usize {
    reconcile_orphaned_and_upstream_resolved_work_with_report(sup)
        .await
        .0
}

/// Requeue coding work interrupted by a LastCorp daemon restart.
///
/// The coding provider is a child of the task that owns its `worktree_coding`
/// stage and is configured with `kill_on_drop`. Once that daemon has exited,
/// that task and its provider process are gone. Other `executing` stages are
/// reconciled on the next autonomy tick via `reconcile_orphaned_and_upstream_resolved_work`.
pub async fn recover_interrupted_worktree_coding_runs(db: &crate::lastdb::LastDbClient) {
    let items = match crate::work_index::open_items(db).await {
        Ok(items) => items,
        Err(_) => {
            eprintln!(
                "Interrupted coding work could not be inspected at startup; no automatic recovery was performed."
            );
            return;
        }
    };
    let items: Vec<_> = items
        .into_iter()
        .filter(|item| !crate::agent_tools::is_managed_work(&item.record))
        .collect();
    let item_ids: Vec<&str> = items
        .iter()
        .filter(|wi| wi.record.get("work_status").and_then(Value::as_str) == Some("executing"))
        .map(crate::work_index::item_id)
        .collect();
    let runs = match crate::work_index::worker_runs_for(db, &item_ids).await {
        Ok(runs) => runs,
        Err(_) => {
            eprintln!(
                "Interrupted coding work could not be inspected at startup; no automatic recovery was performed."
            );
            return;
        }
    };

    let now = now_rfc3339();
    let mut count = 0usize;
    for wi in items {
        if wi.record.get("work_status").and_then(Value::as_str) != Some("executing") {
            continue;
        }
        let item_id = crate::work_index::item_id(&wi);
        let is_interrupted_coding = runs
            .get(item_id)
            .and_then(|run| run.record.get("exec_stage"))
            .and_then(Value::as_str)
            == Some("worktree_coding");
        if !is_interrupted_coding {
            continue;
        }
        if db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut record = cur.map(|r| r.record.clone()).unwrap_or_else(|| json!({}));
                if record.get("work_status").and_then(Value::as_str) == Some("executing") {
                    record["work_status"] = json!("active");
                    record["updated_at"] = json!(now);
                }
                record
            })
            .await
            .is_err()
        {
            continue;
        }
        let _ = db
            .upsert_with(SCHEMA_WORKER_RUN, item_id, None, |cur| {
                let mut record = cur.map(|r| r.record.clone()).unwrap_or_else(|| {
                    json!({
                        "item_id": item_id,
                    })
                });
                record["exec_stage"] = json!("queued");
                record["worktree_path"] = json!("");
                record["updated_at"] = json!(now);
                record
            })
            .await;
        count += 1;
    }
    if count > 0 {
        eprintln!(
            "Requeued {count} interrupted worktree coding item(s) after the prior daemon exited."
        );
    }
}

/// Zero-LLM CI/Merge watcher + Bounded Red-CI Healer called during Domain Guardian ticks:
/// 1. Advances `pr_watching` runs to `verified` / `completed` once GitHub reports `MERGED`,
///    and automatically closes the corresponding `papercut` record (`--state fixed`) for `pc-*` items!
/// 2. If an open worker PR's CI checks finish with `FAILURE`, dispatches one bounded autonomous CI repair pass.
///
/// `work_items` is the caller's WorkItem read for this cycle; the watcher does not
/// read the whole schema again. WorkerRun records for the open PRs come in one
/// batched keyed read.
async fn wake_downstream_dependents(
    sup: &CompanySupervisor,
    completed_item_id: &str,
    work_items: &[crate::lastdb::StoredRecord],
) {
    for w in work_items {
        if crate::agent_tools::is_managed_work(&w.record) {
            continue;
        }
        let sum = w
            .record
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("");
        if crate::rollout_chains::parse_work_dependencies(sum)
            .iter()
            .any(|d| d == completed_item_id)
        {
            if let Some(owner) = w
                .record
                .get("owner_agent")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                sup.wake_agent(owner).await;
            }
        }
    }
}

struct OpenPrPollEntry {
    item_id: String,
    title: String,
    summary: String,
    domain: String,
    item_updated_at: String,
    target: RepoTarget,
    gh_repo: String,
    pr_num: String,
    pr_num_u64: u64,
    prev_signal: String,
}

pub async fn poll_open_worker_prs(
    sup: &CompanySupervisor,
    guardian_id: &str,
    work_items: &[crate::lastdb::StoredRecord],
) {
    crate::verify_and_map::observe_post_merge_workflows(sup, guardian_id, &[]).await;
    let open: Vec<&crate::lastdb::StoredRecord> = work_items
        .iter()
        .filter(|wi| {
            !crate::agent_tools::is_managed_work(&wi.record)
                && wi.record.get("owner_agent").and_then(|v| v.as_str()) == Some(guardian_id)
                && wi.record.get("work_status").and_then(|v| v.as_str()) == Some("pr_open")
        })
        .collect();
    if open.is_empty() {
        return;
    }
    let run_ids: Vec<String> = open
        .iter()
        .map(|wi| {
            wi.record
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or(&wi.key.hash)
                .to_string()
        })
        .collect();
    let run_keys: Vec<(&str, &str, Option<&str>)> = run_ids
        .iter()
        .map(|id| (SCHEMA_WORKER_RUN, id.as_str(), None))
        .collect();
    let Ok(runs) = sup.db.read_keys(&run_keys).await else {
        return;
    };
    let autonomy_st = crate::autonomy::read_autonomy_state(&sup.db).await;

    let mut entries: Vec<OpenPrPollEntry> = Vec::new();
    let mut batch_targets: Vec<(String, u64)> = Vec::new();
    for (wi, run) in open.into_iter().zip(runs) {
        let domain = wi
            .record
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let Ok(target) = resolve_or_clone_repo_target(&domain).await else {
            continue;
        };
        let Some(gh_repo) = target.github_repo.clone() else {
            continue;
        };
        let Some(run) = run else {
            continue;
        };
        let pr_num = run
            .record
            .get("pr_number")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let Ok(pr_num_u64) = pr_num.parse::<u64>() else {
            continue;
        };
        if pr_num_u64 == 0 {
            continue;
        }
        batch_targets.push((gh_repo.clone(), pr_num_u64));
        entries.push(OpenPrPollEntry {
            item_id: wi
                .record
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or(&wi.key.hash)
                .to_string(),
            title: wi
                .record
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            summary: wi
                .record
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            domain,
            item_updated_at: wi
                .record
                .get("updated_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            target,
            gh_repo,
            pr_num,
            pr_num_u64,
            prev_signal: run
                .record
                .get("signal_output")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
    if entries.is_empty() {
        return;
    }

    // Batch all open PR checks/mergeability reads into GraphQL (0 `core` REST calls),
    // falling back only per-PR to conditional ETag `If-None-Match` REST on misses.
    let pr_map = crate::probes::probe_github_prs_status_batched(&batch_targets).await;

    for entry in entries {
        let OpenPrPollEntry {
            item_id,
            title,
            summary,
            domain,
            item_updated_at,
            target,
            gh_repo,
            pr_num,
            pr_num_u64,
            prev_signal,
        } = entry;

        // PR observation can progress into merge/cleanup. It shares the same
        // ownership lock as direct execution and managed import, and rechecks
        // the current record after taking the lock rather than trusting the
        // Guardian's earlier snapshot.
        let Ok(_ownership) = crate::work_ownership::try_lock(&sup.db, &item_id) else {
            continue;
        };
        let Ok(Some(current)) = sup.db.read_one(SCHEMA_WORK_ITEM, &item_id, None).await else {
            continue;
        };
        if crate::agent_tools::is_managed_work(&current.record)
            || current.record["work_status"] != "pr_open"
            || current.record["owner_agent"].as_str() != Some(guardian_id)
        {
            continue;
        }

        let v = match pr_map.get(&(gh_repo.clone(), pr_num_u64)).cloned() {
            Some(val) => val,
            None => {
                match crate::probes::probe_github_pr_rest_conditional(&gh_repo, pr_num_u64).await {
                    Some(val) => val,
                    None => continue,
                }
            }
        };

        let state = v.get("state").and_then(|x| x.as_str()).unwrap_or("");
        let mergeable = v.get("mergeable").and_then(|x| x.as_str()).unwrap_or("");
        let head_oid = crate::probes::extract_pr_head_oid(&v);

        if state == "CLOSED" {
            crate::pr_shepherd::clear_pr_memo(&gh_repo, &pr_num);
            let now = now_rfc3339();
            let _ = sup
                .db
                .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                    let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                    r["work_status"] = json!("completed");
                    r["updated_at"] = json!(now);
                    r
                })
                .await;
            let _ = upsert_worker_run(
                sup,
                &item_id,
                json!({
                    "exec_stage": "verified",
                    "last_error": "",
                    "signal_output": format!("GitHub PR #{} on {} closed (superseded or handled upstream)", pr_num, gh_repo),
                }),
            )
            .await;
            wake_downstream_dependents(sup, &item_id, work_items).await;
        } else if state == "MERGED" {
            crate::pr_shepherd::clear_pr_memo(&gh_repo, &pr_num);
            // lastcorp's own change landed on `main` by pull request. It reaches the
            // running app only when the owner publishes and installs a new version.
            if target.slug == "lastcorp" {
                let merge_sha: String = v
                    .get("mergeCommit")
                    .and_then(|m| m.get("oid"))
                    .and_then(|o| o.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(7)
                    .collect();
                crate::autonomy::record_self_improve_ship(&sup.db, &merge_sha, &title).await;
            }
            let now = now_rfc3339();
            let _ = sup
                .db
                .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                    let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                    r["work_status"] = json!("completed");
                    r["updated_at"] = json!(now);
                    r
                })
                .await;

            let mut closed_pc_note = String::new();
            if item_id.starts_with("pc-") {
                if let Some(pc_slug) = crate::autonomy::extract_papercut_slug(
                    &summary,
                    &item_id,
                    &autonomy_st.triaged_papercuts,
                ) {
                    let fixed_by = format!("{} #{}", gh_repo, pr_num);
                    let evidence = format!(
                        "Autonomous PR https://github.com/{}/pull/{} merged to main",
                        gh_repo, pr_num
                    );
                    if let Ok((pc_ok, _, _)) = run_declared_defect_cli(
                        &[
                            "close",
                            &pc_slug,
                            "--state",
                            "fixed",
                            "--evidence",
                            &evidence,
                            "--fixed-by",
                            &fixed_by,
                        ],
                        8_000,
                    )
                    .await
                    {
                        crate::probes::invalidate_papercut_probe_cache();
                        if pc_ok {
                            closed_pc_note = format!(" · closed `{}` as fixed", pc_slug);
                            let _ = sup
                                .log_ledger(
                                    guardian_id,
                                    "PAPERCUT_CLOSED_FIXED",
                                    &pc_slug,
                                    "approved",
                                    &format!(
                                        "Closed papercut `{}` (`--state fixed`) after `{}` merged",
                                        pc_slug, fixed_by
                                    ),
                                    json!({
                                        "papercut_slug": pc_slug,
                                        "item_id": item_id,
                                        "fixed_by": fixed_by,
                                    }),
                                )
                                .await;
                            crate::verify_and_map::schedule_post_merge_verification(
                                sup,
                                guardian_id,
                                &item_id,
                                &pc_slug,
                                &gh_repo,
                                &pr_num,
                            )
                            .await;
                        }
                    }
                }
            }
            crate::verify_and_map::append_repo_map_lesson(
                &sup.db,
                guardian_id,
                &format!(
                    "Merged PR {}#{} ({}){}",
                    gh_repo, pr_num, title, closed_pc_note
                ),
            )
            .await;

            let _ = upsert_worker_run(
                sup,
                &item_id,
                json!({
                    "exec_stage": "verified",
                    "signal_output": format!(
                        "GitHub PR #{} MERGED on {}{}",
                        pr_num, gh_repo, closed_pc_note
                    ),
                }),
            )
            .await;
            let _ = sup
                .log_ledger(
                    guardian_id,
                    "PR_MERGED_VERIFIED",
                    &item_id,
                    "approved",
                    &format!(
                        "Verified PR #{} merged in `{}`{}",
                        pr_num, gh_repo, closed_pc_note
                    ),
                    json!({ "item_id": item_id, "pr_number": pr_num, "repo": gh_repo }),
                )
                .await;
            wake_downstream_dependents(sup, &item_id, work_items).await;
        } else if state == "OPEN" {
            if crate::pr_shepherd::is_pr_head_terminal_or_healed(&gh_repo, &pr_num, &head_oid)
                && mergeable != "CONFLICTING"
            {
                continue;
            }
            let conflict_done_tag = format!("[conflict-healer-done:{}]", head_oid);
            if mergeable == "CONFLICTING"
                && autonomy_st.autonomy_enabled
                && autonomy_st.auto_dispatch_workers
                && !prev_signal.contains(&conflict_done_tag)
                && !crate::pr_shepherd::is_pr_head_conflict_healed(&gh_repo, &pr_num, &head_oid)
                && !sup.workers.is_running(&item_id).await
            {
                crate::pr_shepherd::mark_pr_head_memo(
                    &gh_repo,
                    &pr_num,
                    &head_oid,
                    crate::pr_shepherd::ShepherdMemoKind::ConflictHealed,
                );
                let sup_cl = sup.clone();
                let gid = guardian_id.to_string();
                let pc_slug = crate::autonomy::extract_papercut_slug(
                    &summary,
                    &item_id,
                    &autonomy_st.triaged_papercuts,
                );
                tokio::spawn(async move {
                    let _ownership = _ownership;
                    let _ = heal_conflicting_worker_pr(
                        &sup_cl,
                        &gid,
                        &item_id,
                        &title,
                        &summary,
                        pc_slug.as_deref(),
                        &target,
                        &gh_repo,
                        &pr_num,
                        &head_oid,
                    )
                    .await;
                });
            } else if !sup.workers.is_running(&item_id).await {
                match crate::pr_shepherd::evaluate_open_pr_shepherd(
                    &gh_repo,
                    &pr_num,
                    &domain,
                    &title,
                    &summary,
                    &item_updated_at,
                    &prev_signal,
                    &v,
                    autonomy_st.autonomy_enabled,
                    autonomy_st.auto_dispatch_workers,
                )
                .await
                {
                    crate::pr_shepherd::ShepherdDecision::ArmAutoMerge => {
                        if crate::pr_shepherd::arm_pr_automerge(
                            sup,
                            guardian_id,
                            &item_id,
                            &gh_repo,
                            &pr_num,
                        )
                        .await
                        {
                            crate::pr_shepherd::mark_pr_head_memo(
                                &gh_repo,
                                &pr_num,
                                &head_oid,
                                crate::pr_shepherd::ShepherdMemoKind::GreenAutoMergeArmed,
                            );
                            let next_sig = if prev_signal.is_empty() {
                                format!(
                                    "[automerge-armed] Armed squash auto-merge on {}#{}",
                                    gh_repo, pr_num
                                )
                            } else {
                                format!("[automerge-armed] {}", prev_signal)
                            };
                            let _ = upsert_worker_run(
                                sup,
                                &item_id,
                                json!({ "signal_output": next_sig }),
                            )
                            .await;
                        }
                    }
                    crate::pr_shepherd::ShepherdDecision::CloseObsolete {
                        workflow_name,
                        green_run_url,
                    } => {
                        let comment = format!(
                            "Closing automatically: target workflow `{}` recovered on `main` ({}), superseding this pull request.",
                            workflow_name, green_run_url
                        );
                        if crate::pr_shepherd::close_worker_pr_with_comment(
                            sup,
                            guardian_id,
                            &item_id,
                            &gh_repo,
                            &pr_num,
                            &comment,
                            "PR_CLOSED_OBSOLETE",
                        )
                        .await
                        {
                            crate::pr_shepherd::mark_pr_head_memo(
                                &gh_repo,
                                &pr_num,
                                &head_oid,
                                crate::pr_shepherd::ShepherdMemoKind::TerminalClosed,
                            );
                            let now = now_rfc3339();
                            let _ = sup
                                .db
                                .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                                    let mut r =
                                        cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                                    r["work_status"] = json!("completed");
                                    r["updated_at"] = json!(now);
                                    r
                                })
                                .await;
                            let _ = upsert_worker_run(
                                sup,
                                &item_id,
                                json!({
                                    "exec_stage": "verified",
                                    "last_error": "",
                                    "signal_output": format!(
                                        "GitHub PR #{} on {} closed (superseded: `{}` green on main: {})",
                                        pr_num, gh_repo, workflow_name, green_run_url
                                    ),
                                }),
                            )
                            .await;
                            wake_downstream_dependents(sup, &item_id, work_items).await;
                        }
                    }
                    crate::pr_shepherd::ShepherdDecision::CloseExhausted {
                        failed_checks,
                        reason,
                    } => {
                        let comment = format!(
                            "Closing automatically to free the repository single-flight queue: required checks remained failing after bounded autonomous CI repair ({}).",
                            failed_checks.join(", ")
                        );
                        if crate::pr_shepherd::close_worker_pr_with_comment(
                            sup,
                            guardian_id,
                            &item_id,
                            &gh_repo,
                            &pr_num,
                            &comment,
                            "PR_CLOSED_REPAIR_EXHAUSTED",
                        )
                        .await
                        {
                            crate::pr_shepherd::mark_pr_head_memo(
                                &gh_repo,
                                &pr_num,
                                &head_oid,
                                crate::pr_shepherd::ShepherdMemoKind::TerminalClosed,
                            );
                            let now = now_rfc3339();
                            let _ = sup
                                .db
                                .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                                    let mut r =
                                        cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                                    r["work_status"] = json!("agent_paused");
                                    r["updated_at"] = json!(now);
                                    r
                                })
                                .await;
                            let _ = upsert_worker_run(
                                sup,
                                &item_id,
                                json!({
                                    "exec_stage": "failed",
                                    "pr_url": "",
                                    "pr_number": "",
                                    "last_error": reason,
                                    "signal_output": format!(
                                        "[ci-repair-attempted-2] Closed {}#{} after exhausted CI repair ({})",
                                        gh_repo,
                                        pr_num,
                                        failed_checks.join(", ")
                                    ),
                                }),
                            )
                            .await;
                        }
                    }
                    crate::pr_shepherd::ShepherdDecision::RepairWithLogs {
                        attempt_num,
                        failed_checks,
                        log_excerpt,
                    } => {
                        let checks_summary = crate::pr_shepherd::format_checks_summary(&v);
                        let sup_cl = sup.clone();
                        let gid = guardian_id.to_string();
                        tokio::spawn(async move {
                            let _ownership = _ownership;
                            let _ = repair_red_worker_pr(
                                &sup_cl,
                                &gid,
                                &item_id,
                                &title,
                                &target,
                                &gh_repo,
                                &pr_num,
                                &failed_checks,
                                attempt_num,
                                &checks_summary,
                                &log_excerpt,
                            )
                            .await;
                        });
                    }
                    crate::pr_shepherd::ShepherdDecision::NoAction => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn repair_red_worker_pr(
    sup: &CompanySupervisor,
    guardian_id: &str,
    item_id: &str,
    title: &str,
    target: &RepoTarget,
    gh_repo: &str,
    pr_num: &str,
    failed_names: &[String],
    attempt_num: u8,
    checks_summary: &str,
    log_excerpt: &str,
) -> Result<(), String> {
    crate::router::legacy_acting_admission().map_err(|error| error.to_string())?;
    let repair_tag = format!("[ci-repair-attempted-{}]", attempt_num);
    // Mark immediately so duplicate ticks never spawn overlapping repairs
    let _ = upsert_worker_run(
        sup,
        item_id,
        json!({
            "signal_output": format!(
                "{} Repairing failing checks on {}#{}: {}",
                repair_tag,
                gh_repo,
                pr_num,
                failed_names.join(", ")
            ),
        }),
    )
    .await;
    crate::verify_and_map::append_repo_map_lesson(
        &sup.db,
        guardian_id,
        &format!(
            "CI failed on {}#{} ({}): checks [{}] — ensure changes satisfy these checks before exit",
            gh_repo,
            pr_num,
            title,
            failed_names.join(", ")
        ),
    )
    .await;

    let (wt_path, branch_name) = provision_isolated_worktree(target, item_id).await?;
    let wt_str = wt_path.to_string_lossy().to_string();
    let _ = run_shell_cmd(
        "/usr/bin/git",
        &["fetch", "origin", &branch_name],
        Some(&wt_path),
        true,
        25_000,
    )
    .await;
    let _ = run_shell_cmd(
        "/usr/bin/git",
        &[
            "checkout",
            "-B",
            &branch_name,
            &format!("origin/{}", branch_name),
        ],
        Some(&wt_path),
        false,
        10_000,
    )
    .await;

    let is_lastdb_core = target.slug == "lastdb";
    let build_rule = if is_lastdb_core {
        "CRITICAL: Never run `cargo build` or `cargo check` locally in the core LastDB repository; you MAY run `rustfmt --edition 2021` on touched `.rs` files and inspect source lints."
    } else {
        "Keep edits surgical and verify syntax/formatting cleanly."
    };

    let log_section = if log_excerpt.trim().is_empty() {
        String::new()
    } else {
        format!("\nFAILED JOB LOG EXCERPTS:\n{}\n", log_excerpt)
    };

    let prompt = format!(
        "You are an autonomous CI-repair coding worker (pass #{}/2) for Guardian `{}` in worktree `{}` on branch `{}`.\n\
         Open PR `https://github.com/{}/pull/{}` ({}) failed CI checks: {}.\n\n\
         GH PR CHECKS SUMMARY (GraphQL rollup):\n{}\n{}\n\
         Inspect `git diff origin/main...HEAD` and the touched files, fix the exact failure shown in the failed job logs cleanly without adding any tests, and leave your fixes in `{}` (do NOT push; the supervisor commits and pushes).\n\
         {}\n\
         {}",
        attempt_num,
        guardian_id,
        wt_str,
        branch_name,
        gh_repo,
        pr_num,
        title,
        failed_names.join(", "),
        checks_summary,
        log_section,
        wt_str,
        build_rule,
        crate::pr_shepherd::GITHUB_API_QUOTA_GUARDRAIL
    );

    let route_res = sup
        .router
        .dispatch_in_dir(guardian_id, "normal", &prompt, Some(&wt_str), true, 240_000)
        .await
        .map_err(|e| e.to_string())?;

    let (_, dirty, _) = run_shell_cmd(
        "/usr/bin/git",
        &["status", "--porcelain"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;
    if dirty.is_empty() {
        return Ok(());
    }
    let _ = run_shell_cmd("/usr/bin/git", &["add", "-A"], Some(&wt_path), false, 5_000).await?;
    let msg = format!(
        "fix: address CI checks ({}) on PR #{}\n\nWorkItem: {}",
        failed_names.join(", "),
        pr_num,
        item_id
    );
    let (cok, _, _) = run_shell_cmd(
        "/usr/bin/git",
        &["commit", "-m", &msg],
        Some(&wt_path),
        false,
        10_000,
    )
    .await?;
    if !cok {
        return Ok(());
    }
    let (pok, _, _) = run_shell_cmd(
        "/usr/bin/git",
        &["push", "origin", &branch_name],
        Some(&wt_path),
        true,
        35_000,
    )
    .await?;
    if pok {
        let (_, sha, _) = run_shell_cmd(
            "/usr/bin/git",
            &["rev-parse", "--short", "HEAD"],
            Some(&wt_path),
            false,
            5_000,
        )
        .await?;
        let route_lbl = format!(
            "{}/{}",
            route_res.selected_provider, route_res.selected_model
        );
        let _ = upsert_worker_run(
            sup,
            item_id,
            json!({
                "commit_sha": sha,
                "signal_output": format!(
                    "{} Pushed CI repair commit `{}` to {}#{} via `{}`",
                    repair_tag, sha, gh_repo, pr_num, route_lbl
                ),
            }),
        )
        .await;
        let _ = sup
            .log_ledger(
                guardian_id,
                "PR_CI_REPAIR_PUSHED",
                item_id,
                "info",
                &format!(
                    "Pushed CI repair commit `{}` to `{}#{}` via `{}` (for failed checks: {})",
                    sha,
                    gh_repo,
                    pr_num,
                    route_lbl,
                    failed_names.join(", ")
                ),
                json!({ "pr_number": pr_num, "repo": gh_repo, "commit": sha, "failed_checks": failed_names }),
            )
            .await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn heal_conflicting_worker_pr(
    sup: &CompanySupervisor,
    guardian_id: &str,
    item_id: &str,
    title: &str,
    summary: &str,
    pc_slug: Option<&str>,
    target: &RepoTarget,
    gh_repo: &str,
    pr_num: &str,
    head_oid: &str,
) -> Result<(), String> {
    crate::router::legacy_acting_admission().map_err(|error| error.to_string())?;
    let _ = upsert_worker_run(
        sup,
        item_id,
        json!({
            "signal_output": format!(
                "[conflict-healer-attempted] Inspecting merge conflict on {}#{} against origin/main",
                gh_repo, pr_num
            ),
        }),
    )
    .await;

    let (wt_path, branch_name) = provision_isolated_worktree(target, item_id).await?;
    let wt_str = wt_path.to_string_lossy().to_string();
    let _ = run_shell_cmd(
        "/usr/bin/git",
        &["fetch", "origin", "main", "--quiet"],
        Some(&wt_path),
        true,
        30_000,
    )
    .await;
    let _ = run_shell_cmd(
        "/usr/bin/git",
        &["checkout", "-B", &branch_name, "origin/main"],
        Some(&wt_path),
        false,
        10_000,
    )
    .await;

    let pr_diff = if let Ok(pr_num_u64) = pr_num.parse::<u64>() {
        crate::probes::fetch_pr_diff_cached(gh_repo, pr_num_u64, head_oid).await
    } else {
        String::new()
    };

    let (_, base_sha, _) = run_shell_cmd(
        "/usr/bin/git",
        &["rev-parse", "HEAD"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;

    let is_lastdb_core = target.slug == "lastdb";
    let build_rule = if is_lastdb_core {
        "CRITICAL: Never run `cargo build` or `cargo check` locally in core LastDB."
    } else {
        "Keep edits surgical and clean."
    };

    let prompt = format!(
        "You are an autonomous conflict-resolution worker for Guardian `{}` in `{}` (checked out cleanly at fresh `origin/main` `{}`).\n\
         Open PR `https://github.com/{}/pull/{}` (`{}`) now conflicts with `origin/main`.\n\n\
         TASK SUMMARY:\n{}\n\n\
         PRIOR PR DIFF (now conflicting):\n{}\n\n\
         INSTRUCTIONS:\n\
         1. Inspect the current files on `origin/main` and `git log -n 8 --oneline` on the touched path(s).\n\
         2. If another merged PR/commit on `origin/main` ALREADY fixed this exact defect, do NOT modify any files — start your reply with `SUPERSEDED_ON_MAIN: <fixed_by PR/commit, e.g. owner/repo #1234> | <1-sentence explanation>`.\n\
         3. Otherwise, re-apply the minimal clean fix directly onto current `origin/main` in `{}` (do NOT push; the supervisor commits and force-pushes with lease).\n\
         4. {}\n\
         {}",
        guardian_id,
        wt_str,
        base_sha.chars().take(9).collect::<String>(),
        gh_repo,
        pr_num,
        title,
        summary,
        pr_diff.chars().take(6000).collect::<String>(),
        wt_str,
        build_rule,
        crate::pr_shepherd::GITHUB_API_QUOTA_GUARDRAIL
    );

    let route_res = sup
        .router
        .dispatch_in_dir(guardian_id, "normal", &prompt, Some(&wt_str), true, 240_000)
        .await
        .map_err(|e| e.to_string())?;
    let route_lbl = format!(
        "{}/{}",
        route_res.selected_provider, route_res.selected_model
    );

    let (_, dirty, _) = run_shell_cmd(
        "/usr/bin/git",
        &["status", "--porcelain"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await?;

    if dirty.is_empty() && route_res.reply.contains("SUPERSEDED_ON_MAIN:") {
        let after = route_res
            .reply
            .split_once("SUPERSEDED_ON_MAIN:")
            .map(|(_, r)| r.trim())
            .unwrap_or("Already resolved on main");
        let (fixed_by, reason) = after
            .split_once('|')
            .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
            .unwrap_or_else(|| (format!("{} main", gh_repo), after.to_string()));

        let close_comment = format!(
            "Closing as superseded on `main` (verified by `{}` via `{}`): {} (`{}`).",
            guardian_id, route_lbl, reason, fixed_by
        );
        let _ = run_shell_cmd(
            "gh",
            &["pr", "close", pr_num, "-R", gh_repo, "-c", &close_comment],
            None,
            true,
            15_000,
        )
        .await;

        if let Some(slug) = pc_slug {
            let _ = run_declared_defect_cli(
                &[
                    "close",
                    slug,
                    "--state",
                    "fixed",
                    "--evidence",
                    &reason,
                    "--fixed-by",
                    &fixed_by,
                ],
                8_000,
            )
            .await;
            crate::probes::invalidate_papercut_probe_cache();
        }

        let now = now_rfc3339();
        let _ = sup
            .db
            .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("completed");
                r["updated_at"] = json!(now);
                r
            })
            .await;
        let _ = upsert_worker_run(
            sup,
            item_id,
            json!({
                "exec_stage": "verified",
                "last_error": "",
                "signal_output": format!(
                    "Closed superseded conflicting PR {}#{} (already fixed on main: {})",
                    gh_repo, pr_num, fixed_by
                ),
                "worker_summary": route_res.reply,
            }),
        )
        .await;
        let _ = sup
            .log_ledger(
                guardian_id,
                "PR_SUPERSEDED_CLOSED",
                item_id,
                "approved",
                &format!(
                    "Closed conflicting PR `{}#{}` after verifying fix already landed on `main` (`{}`)",
                    gh_repo, pr_num, fixed_by
                ),
                json!({ "item_id": item_id, "pr_number": pr_num, "repo": gh_repo, "fixed_by": fixed_by }),
            )
            .await;
        return Ok(());
    }

    if dirty.is_empty() {
        return Ok(());
    }

    let _ = run_shell_cmd("/usr/bin/git", &["add", "-A"], Some(&wt_path), false, 5_000).await?;
    let msg = format!(
        "fix: rebase onto main for {}\n\nWorkItem: {}\nRouted-Via: {}",
        title, item_id, route_lbl
    );
    let (cok, _, _) = run_shell_cmd(
        "/usr/bin/git",
        &["commit", "-m", &msg],
        Some(&wt_path),
        false,
        10_000,
    )
    .await?;
    if !cok {
        return Ok(());
    }
    let (pok, _, _) = run_shell_cmd(
        "/usr/bin/git",
        &["push", "--force-with-lease", "origin", &branch_name],
        Some(&wt_path),
        true,
        45_000,
    )
    .await?;
    if pok {
        let (_, sha, _) = run_shell_cmd(
            "/usr/bin/git",
            &["rev-parse", "--short", "HEAD"],
            Some(&wt_path),
            false,
            5_000,
        )
        .await?;
        let _ = upsert_worker_run(
            sup,
            item_id,
            json!({
                "commit_sha": sha,
                "signal_output": format!(
                    "[conflict-healer-done:{}] Rebased {}#{} onto origin/main (`{}`) via `{}`",
                    head_oid, gh_repo, pr_num, sha, route_lbl
                ),
            }),
        )
        .await;
    } else {
        let _ = upsert_worker_run(
            sup,
            item_id,
            json!({
                "signal_output": format!(
                    "[conflict-healer-done:{}] Conflict rebase push failed on {}#{}",
                    head_oid, gh_repo, pr_num
                ),
            }),
        )
        .await;
    }
    Ok(())
}
