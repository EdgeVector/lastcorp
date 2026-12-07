use crate::company::CompanySupervisor;
use crate::config_env::home_dir;
use crate::human_gates::extract_repo_and_workflow;
use crate::probes::{
    extract_pr_head_oid, gh_api_rest_conditional, normalize_graphql_check_contexts, BoundedLru,
};
use crate::time_util::{now_epoch_secs, parse_rfc3339_secs};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::process::Command;

const GH_TIMEOUT_SECS: u64 = 12;
const GH_WORKFLOW_TIMEOUT_SECS: u64 = 8;
const MAX_FAILED_JOBS: usize = 2;
const MAX_LINES_PER_JOB: usize = 45;
const MAX_EXCERPT_CHARS: usize = 4_500;
const SHEPHERD_MEMO_CAPACITY: usize = 256;
const FAILED_JOB_LOG_CACHE_CAPACITY: usize = 128;
const WORKFLOW_ID_CACHE_CAPACITY: usize = 128;

/// Mandatory GitHub API quota guardrail embedded into spawned coding worker and CI-repair prompts.
pub const GITHUB_API_QUOTA_GUARDRAIL: &str =
    "GITHUB API QUOTA GUARDRAIL: NEVER run `gh run watch` or `gh pr checks --watch` without `--interval 30` \
     (default 3s watch burns 2,400 REST calls/hr). Prefer single-shot checks or local validation; \
     the LastCorp supervisor / PR shepherd automatically monitors CI and arms auto-merge after you exit! \
     Use `git fetch` / `git ls-remote` (0 REST cost) for git ref checks, and never loop `gh run view --job` across historical runs.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShepherdMemoKind {
    GreenAutoMergeArmed,
    ConflictHealed,
    RepairAttempted(u8),
    TerminalClosed,
}

type ShepherdMemoCache = Mutex<BoundedLru<(String, String, String), ShepherdMemoKind>>;
type FailedJobLogCache = Mutex<BoundedLru<(String, String), String>>;
type WorkflowIdCache = Mutex<BoundedLru<(String, String), u64>>;

fn shepherd_memo_cache() -> &'static ShepherdMemoCache {
    static CACHE: OnceLock<ShepherdMemoCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedLru::new(SHEPHERD_MEMO_CAPACITY)))
}

fn failed_job_log_cache() -> &'static FailedJobLogCache {
    static CACHE: OnceLock<FailedJobLogCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedLru::new(FAILED_JOB_LOG_CACHE_CAPACITY)))
}

fn workflow_id_cache() -> &'static WorkflowIdCache {
    static CACHE: OnceLock<WorkflowIdCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedLru::new(WORKFLOW_ID_CACHE_CAPACITY)))
}

/// Returns true when `(gh_repo, pr_num, head_oid)` is already in a terminal green or closed state.
pub fn is_pr_head_terminal_or_healed(gh_repo: &str, pr_num: &str, head_oid: &str) -> bool {
    let oid = head_oid.trim();
    if oid.is_empty() {
        return false;
    }
    shepherd_memo_cache()
        .lock()
        .ok()
        .and_then(|mut g| g.get(&(gh_repo.to_string(), pr_num.to_string(), oid.to_string())))
        .is_some_and(|kind| {
            matches!(
                kind,
                ShepherdMemoKind::GreenAutoMergeArmed | ShepherdMemoKind::TerminalClosed
            )
        })
}

/// Returns true when conflict resolution already ran for `(gh_repo, pr_num, head_oid)`.
pub fn is_pr_head_conflict_healed(gh_repo: &str, pr_num: &str, head_oid: &str) -> bool {
    let oid = head_oid.trim();
    if oid.is_empty() {
        return false;
    }
    shepherd_memo_cache()
        .lock()
        .ok()
        .and_then(|mut g| g.get(&(gh_repo.to_string(), pr_num.to_string(), oid.to_string())))
        .is_some_and(|kind| {
            matches!(
                kind,
                ShepherdMemoKind::ConflictHealed | ShepherdMemoKind::TerminalClosed
            )
        })
}

/// Records memoized terminal or healed state for `(gh_repo, pr_num, head_oid)`.
pub fn mark_pr_head_memo(gh_repo: &str, pr_num: &str, head_oid: &str, kind: ShepherdMemoKind) {
    let oid = head_oid.trim();
    if oid.is_empty() {
        return;
    }
    if let Ok(mut guard) = shepherd_memo_cache().lock() {
        guard.insert(
            (gh_repo.to_string(), pr_num.to_string(), oid.to_string()),
            kind,
        );
    }
}

/// Clears all memoized entries for `(gh_repo, pr_num)` after a PR is merged or closed.
pub fn clear_pr_memo(gh_repo: &str, pr_num: &str) {
    if let Ok(mut guard) = shepherd_memo_cache().lock() {
        guard.remove_where(|(r, p, _)| r == gh_repo && p == pr_num);
    }
}

/// Formats a compact single-line-per-check summary directly from GraphQL `statusCheckRollup`
/// contexts so CI-repair prompts never spend an extra `gh pr checks` REST call.
pub fn format_checks_summary(pr_view_json: &Value) -> String {
    let checks = normalize_graphql_check_contexts(pr_view_json);
    if checks.is_empty() {
        return "(no status check contexts recorded)".to_string();
    }
    let mut lines = Vec::with_capacity(checks.len());
    for c in checks {
        let name = check_name(&c);
        if let Some(st) = c.get("status").and_then(Value::as_str) {
            let conc = jstr(&c, "conclusion");
            let url = jstr(&c, "detailsUrl");
            let state = if conc.is_empty() { st } else { conc };
            if url.is_empty() {
                lines.push(format!("- {name}: {state}"));
            } else {
                lines.push(format!("- {name}: {state} ({url})"));
            }
        } else {
            let st = jstr(&c, "state");
            let url = jstr(&c, "targetUrl");
            if url.is_empty() {
                lines.push(format!("- {name}: {st}"));
            } else {
                lines.push(format!("- {name}: {st} ({url})"));
            }
        }
    }
    lines.join("\n")
}

/// Autonomous PR shepherd decision for an open worker pull request.
#[derive(Debug, Clone)]
pub enum ShepherdDecision {
    NoAction,
    ArmAutoMerge,
    CloseObsolete {
        workflow_name: String,
        green_run_url: String,
    },
    CloseExhausted {
        failed_checks: Vec<String>,
        reason: String,
    },
    RepairWithLogs {
        attempt_num: u8,
        failed_checks: Vec<String>,
        log_excerpt: String,
    },
}

fn jstr<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn check_name(c: &Value) -> &str {
    c.get("name")
        .or_else(|| c.get("context"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
}

async fn run_gh(args: &[&str], timeout_secs: u64) -> Option<String> {
    let home = home_dir();
    let path_env = format!(
        "{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new("gh");
    cmd.args(args)
        .env("PATH", path_env)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output())
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).to_string())
}

fn parse_ts(raw: &str) -> Option<u64> {
    let s = raw.trim();
    parse_rfc3339_secs(s).or_else(|| {
        let p = s.get(..19)?;
        (s.len() > 20 && (s.ends_with('Z') || s.ends_with("+00:00")))
            .then(|| parse_rfc3339_secs(&format!("{p}Z")))
            .flatten()
    })
}

fn parse_run_job(details_url: &str) -> Option<(&str, &str)> {
    let (_, tail) = details_url
        .split(['?', '#'])
        .next()?
        .trim()
        .split_once("/actions/runs/")?;
    let mut it = tail.split('/').filter(|s| !s.is_empty());
    let run_id = it
        .next()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))?;
    it.next().filter(|&m| m == "job" || m == "jobs")?;
    let job_id = it
        .next()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))?;
    Some((run_id, job_id))
}

fn is_gh_ts(ts: &str) -> bool {
    (19..=32).contains(&ts.len())
        && ts.as_bytes().get(4) == Some(&b'-')
        && ts.as_bytes().get(10) == Some(&b'T')
        && ts
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b'T' | b'.'))
}

fn clean_log_line(raw: &str) -> String {
    let raw = raw.trim_start_matches('\u{feff}');
    let mut no_ansi = String::with_capacity(raw.len());
    let mut it = raw.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.next() {
                Some('[') => {
                    for k in it.by_ref() {
                        if ('@'..='~').contains(&k) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(k) = it.next() {
                        if k == '\x07'
                            || (k == '\x1b' && it.peek() == Some(&'\\') && it.next().is_some())
                        {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c != '\r' {
            no_ansi.push(c);
        }
    }
    let (step_opt, body) = match no_ansi
        .split_once('\t')
        .and_then(|(_, r)| r.split_once('\t'))
    {
        Some((step, body)) => (Some(step.trim()).filter(|s| !s.is_empty()), body),
        None => (None, no_ansi.as_str()),
    };
    let msg = match body.split_once("Z ") {
        Some((ts, rest)) if is_gh_ts(ts) => rest,
        _ if body.strip_suffix('Z').is_some_and(is_gh_ts) => "",
        _ => body,
    }
    .trim_end();
    if msg.trim().is_empty() || msg.trim() == "##[endgroup]" {
        return String::new();
    }
    let line = step_opt.map_or_else(|| msg.to_string(), |s| format!("[{s}] {msg}"));
    match line.char_indices().nth(320) {
        Some((idx, _)) => format!("{}...", &line[..idx]),
        None => line,
    }
}

fn tail_to_budget(body: &str, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    let len = body.chars().count();
    if len <= budget {
        return body.to_string();
    }
    let byte_idx = body
        .char_indices()
        .nth(len - budget)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let tail = &body[byte_idx..];
    tail.find('\n')
        .map_or_else(|| tail.to_string(), |nl| tail[nl + 1..].to_string())
}

/// Fetches a compact tail excerpt of failed GitHub Actions job logs for up to 2
/// failing or timed-out checks on a PR so a CI-repair worker sees the exact error lines.
/// Uses an immutable `(gh_repo, job_id)` in-memory cache and conditional REST `If-None-Match`
/// headers so repeated polls never burn duplicate `core` REST calls.
pub async fn fetch_failed_checks_log_excerpt(gh_repo: &str, pr_view_json: &Value) -> String {
    let checks = normalize_graphql_check_contexts(pr_view_json);
    if checks.is_empty() {
        return String::new();
    }
    let (mut seen, mut targets) = (HashSet::new(), Vec::new());
    for c in &checks {
        let conc = jstr(c, "conclusion");
        if !conc.eq_ignore_ascii_case("FAILURE") && !conc.eq_ignore_ascii_case("TIMED_OUT") {
            continue;
        }
        let details_url = jstr(c, "detailsUrl");
        let parsed = parse_run_job(details_url).map(|(r, j)| (Some(r.to_string()), j.to_string()));
        let fallback_job = c
            .get("databaseId")
            .and_then(Value::as_u64)
            .filter(|_| details_url.contains("/actions/runs/"))
            .map(|id| (None, id.to_string()));
        let Some((run_id_opt, job_id)) = parsed.or(fallback_job) else {
            continue;
        };
        if seen.insert(job_id.clone()) {
            targets.push((check_name(c).to_string(), run_id_opt, job_id));
            if targets.len() >= MAX_FAILED_JOBS {
                break;
            }
        }
    }
    let mut sections = Vec::new();
    for (name, run_id_opt, job_id) in targets {
        let cache_key = (gh_repo.to_string(), job_id.clone());
        let body = if let Some(cached) = failed_job_log_cache()
            .lock()
            .ok()
            .and_then(|mut g| g.get(&cache_key))
        {
            cached
        } else {
            let endpoint = format!("repos/{gh_repo}/actions/jobs/{job_id}/logs");
            let raw = match gh_api_rest_conditional(&endpoint, GH_TIMEOUT_SECS * 1000).await {
                Some(txt) => Some(txt),
                None => match run_id_opt.as_deref() {
                    Some(run_id) => {
                        let args = [
                            "run",
                            "view",
                            run_id,
                            "-R",
                            gh_repo,
                            "--job",
                            &job_id,
                            "--log-failed",
                        ];
                        run_gh(&args, GH_TIMEOUT_SECS).await
                    }
                    None => None,
                },
            };
            let Some(raw) = raw else {
                continue;
            };
            let mut lines: Vec<String> = raw
                .lines()
                .map(clean_log_line)
                .filter(|l| !l.trim().is_empty())
                .collect();
            let drop_n = lines.len().saturating_sub(MAX_LINES_PER_JOB);
            if drop_n > 0 {
                lines.drain(0..drop_n);
            }
            let joined = lines.join("\n");
            if !joined.is_empty() {
                if let Ok(mut guard) = failed_job_log_cache().lock() {
                    guard.insert(cache_key, joined.clone());
                }
            }
            joined
        };
        if !body.is_empty() {
            let run_label = run_id_opt.as_deref().unwrap_or("?");
            sections.push((
                format!("=== Failed check: {name} (run {run_label}, job {job_id}) ==="),
                body,
            ));
        }
    }
    let total = sections.len();
    let mut out = String::new();
    for (idx, (header, body)) in sections.into_iter().enumerate() {
        let budget = MAX_EXCERPT_CHARS.saturating_sub(out.chars().count()) / (total - idx);
        let tail = tail_to_budget(&body, budget.saturating_sub(header.chars().count() + 4));
        if tail.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&header);
        out.push('\n');
        out.push_str(&tail);
    }
    match out.char_indices().nth(MAX_EXCERPT_CHARS) {
        Some((idx, _)) => format!("{}...", &out[..idx]),
        None => out,
    }
}

async fn resolve_workflow_id_conditional(wf_repo: &str, wf_name: &str) -> Option<u64> {
    let key = (wf_repo.to_string(), wf_name.to_string());
    if let Some(id) = workflow_id_cache()
        .lock()
        .ok()
        .and_then(|mut g| g.get(&key))
    {
        return Some(id);
    }
    let endpoint = format!("repos/{wf_repo}/actions/workflows?per_page=100");
    let body = gh_api_rest_conditional(&endpoint, GH_WORKFLOW_TIMEOUT_SECS * 1000).await?;
    let parsed: Value = serde_json::from_str(&body).ok()?;
    let workflows = parsed.get("workflows").and_then(Value::as_array)?;
    let target_lower = wf_name.trim().to_ascii_lowercase();
    for wf in workflows {
        let name = jstr(wf, "name").trim().to_ascii_lowercase();
        let path = jstr(wf, "path").trim().to_ascii_lowercase();
        let file_name = path.rsplit('/').next().unwrap_or("");
        if name == target_lower || path == target_lower || file_name == target_lower {
            if let Some(id) = wf.get("id").and_then(Value::as_u64) {
                if let Ok(mut guard) = workflow_id_cache().lock() {
                    guard.insert(key, id);
                }
                return Some(id);
            }
        }
    }
    None
}

async fn check_main_workflow_recovered(
    wf_repo: &str,
    wf_name: &str,
    item_updated_secs: Option<u64>,
    age_secs: u64,
) -> Option<String> {
    let runs: Vec<Value> =
        if let Some(wf_id) = resolve_workflow_id_conditional(wf_repo, wf_name).await {
            let endpoint =
                format!("repos/{wf_repo}/actions/workflows/{wf_id}/runs?branch=main&per_page=5");
            let body = gh_api_rest_conditional(&endpoint, GH_WORKFLOW_TIMEOUT_SECS * 1000).await?;
            let parsed: Value = serde_json::from_str(&body).ok()?;
            parsed
                .get("workflow_runs")
                .and_then(Value::as_array)
                .cloned()?
        } else {
            let args = [
                "run",
                "list",
                "-R",
                wf_repo,
                "--workflow",
                wf_name,
                "--branch",
                "main",
                "--limit",
                "5",
                "--json",
                "status,conclusion,url,createdAt",
            ];
            let stdout = run_gh(&args, GH_WORKFLOW_TIMEOUT_SECS).await?;
            serde_json::from_str(&stdout).ok()?
        };
    for run in runs {
        if !jstr(&run, "status").eq_ignore_ascii_case("completed") {
            continue;
        }
        match jstr(&run, "conclusion").to_ascii_lowercase().as_str() {
            "skipped" | "neutral" | "cancelled" => continue,
            "success" => {
                let ts_str = run
                    .get("created_at")
                    .or_else(|| run.get("createdAt"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let run_url = run
                    .get("html_url")
                    .or_else(|| run.get("url"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let newer =
                    matches!((parse_ts(ts_str), item_updated_secs), (Some(r), Some(u)) if r > u);
                return (newer || age_secs > 3_600).then_some(run_url);
            }
            _ => return None,
        }
    }
    None
}

/// Evaluates an open worker PR against status checks, mergeability, and recovered `main`
/// workflows to choose auto-merge, obsolete closure, bounded CI repair, or exhaustion GC.
pub async fn evaluate_open_pr_shepherd(
    gh_repo: &str,
    pr_num: &str,
    domain: &str,
    title: &str,
    summary: &str,
    item_updated_at: &str,
    prev_signal: &str,
    pr_view_json: &Value,
    autonomy_enabled: bool,
    auto_dispatch_workers: bool,
) -> ShepherdDecision {
    if !jstr(pr_view_json, "state").eq_ignore_ascii_case("OPEN") {
        return ShepherdDecision::NoAction;
    }
    let head_oid = extract_pr_head_oid(pr_view_json);
    let memo_snapshot = if !head_oid.is_empty() {
        shepherd_memo_cache()
            .lock()
            .ok()
            .and_then(|mut g| g.get(&(gh_repo.to_string(), pr_num.to_string(), head_oid.clone())))
    } else {
        None
    };
    if matches!(
        memo_snapshot,
        Some(ShepherdMemoKind::GreenAutoMergeArmed | ShepherdMemoKind::TerminalClosed)
    ) {
        return ShepherdDecision::NoAction;
    }
    let is_draft = pr_view_json
        .get("isDraft")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mergeable = jstr(pr_view_json, "mergeable");
    let auto_merge_set = pr_view_json
        .get("autoMergeRequest")
        .is_some_and(|v| !v.is_null());
    let checks = normalize_graphql_check_contexts(pr_view_json);

    let (mut any_pending, mut failed_checks) = (false, Vec::new());
    for c in &checks {
        if let Some(st) = c.get("status").and_then(Value::as_str) {
            if !st.is_empty() && !st.eq_ignore_ascii_case("COMPLETED") {
                any_pending = true;
            }
            if matches!(
                jstr(c, "conclusion").to_ascii_uppercase().as_str(),
                "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED"
            ) {
                failed_checks.push(check_name(c).to_string());
            }
        } else {
            match jstr(c, "state").to_ascii_uppercase().as_str() {
                "PENDING" | "EXPECTED" => any_pending = true,
                "FAILURE" | "ERROR" => failed_checks.push(check_name(c).to_string()),
                _ => {}
            }
        }
    }

    // Memoize terminal green PR heads so subsequent unchanged ticks cost 0 follow-up checks.
    if !is_draft
        && mergeable == "MERGEABLE"
        && !checks.is_empty()
        && !any_pending
        && failed_checks.is_empty()
        && (auto_merge_set || prev_signal.contains("[automerge-armed]"))
    {
        mark_pr_head_memo(
            gh_repo,
            pr_num,
            &head_oid,
            ShepherdMemoKind::GreenAutoMergeArmed,
        );
        return ShepherdDecision::NoAction;
    }

    let item_updated_secs = parse_ts(item_updated_at);
    let age_secs = item_updated_secs
        .map(|ts| now_epoch_secs().saturating_sub(ts))
        .unwrap_or(0);

    // Rule A: Obsolete PR on recovered `main` workflow.
    if let Some((wf_repo, wf_name)) = extract_repo_and_workflow(domain, title, summary) {
        if !failed_checks.is_empty() || mergeable == "CONFLICTING" || age_secs > 7_200 {
            if let Some(green_run_url) =
                check_main_workflow_recovered(&wf_repo, &wf_name, item_updated_secs, age_secs).await
            {
                return ShepherdDecision::CloseObsolete {
                    workflow_name: wf_name,
                    green_run_url,
                };
            }
        }
    }

    // Rule B: Ready green PR -> arm auto-merge.
    if autonomy_enabled
        && !is_draft
        && mergeable == "MERGEABLE"
        && !auto_merge_set
        && !checks.is_empty()
        && !any_pending
        && failed_checks.is_empty()
        && !prev_signal.contains("[automerge-armed]")
    {
        return ShepherdDecision::ArmAutoMerge;
    }

    // Rule C: Bounded 2-pass log-grounded CI repair vs exhausted PR GC.
    if !any_pending && !failed_checks.is_empty() && autonomy_enabled && auto_dispatch_workers {
        let legacy_exhausted = prev_signal.contains("[ci-repair-attempted]")
            && !prev_signal.contains("[ci-repair-attempted-1]")
            && age_secs > 3_600;
        if prev_signal.contains("[ci-repair-attempted-2]") || legacy_exhausted {
            return ShepherdDecision::CloseExhausted {
                failed_checks,
                reason: format!(
                    "CI checks remained red after bounded autonomous repair on {gh_repo}#{pr_num}"
                ),
            };
        }
        let attempt_num = if prev_signal.contains("[ci-repair-attempted-1]")
            || prev_signal.contains("[ci-repair-attempted]")
        {
            2
        } else {
            1
        };
        if memo_snapshot == Some(ShepherdMemoKind::RepairAttempted(attempt_num)) {
            return ShepherdDecision::NoAction;
        }
        mark_pr_head_memo(
            gh_repo,
            pr_num,
            &head_oid,
            ShepherdMemoKind::RepairAttempted(attempt_num),
        );
        let log_excerpt = fetch_failed_checks_log_excerpt(gh_repo, pr_view_json).await;
        return ShepherdDecision::RepairWithLogs {
            attempt_num,
            failed_checks,
            log_excerpt,
        };
    }

    ShepherdDecision::NoAction
}

/// Arms GitHub `--auto --squash` merge on a green worker PR and logs `PR_AUTOMERGE_ARMED`.
pub async fn arm_pr_automerge(
    sup: &CompanySupervisor,
    guardian_id: &str,
    item_id: &str,
    gh_repo: &str,
    pr_num: &str,
) -> bool {
    if run_gh(
        &["pr", "merge", pr_num, "-R", gh_repo, "--auto", "--squash"],
        GH_TIMEOUT_SECS,
    )
    .await
    .is_none()
    {
        return false;
    }
    let _ = sup
        .log_ledger(
            guardian_id,
            "PR_AUTOMERGE_ARMED",
            item_id,
            "approved",
            &format!("Armed GitHub auto-merge (--auto --squash) on `{gh_repo}#{pr_num}`"),
            json!({ "item_id": item_id, "repo": gh_repo, "pr_number": pr_num }),
        )
        .await;
    true
}

/// Closes an obsolete or repair-exhausted worker PR with an explanatory GitHub comment
/// and logs `ledger_action` to `SCHEMA_ACTION_LEDGER`.
pub async fn close_worker_pr_with_comment(
    sup: &CompanySupervisor,
    guardian_id: &str,
    item_id: &str,
    gh_repo: &str,
    pr_num: &str,
    comment: &str,
    ledger_action: &str,
) -> bool {
    if run_gh(
        &["pr", "close", pr_num, "-R", gh_repo, "--comment", comment],
        GH_TIMEOUT_SECS,
    )
    .await
    .is_none()
    {
        return false;
    }
    let verdict = if ledger_action.to_ascii_uppercase().contains("EXHAUSTED") {
        "attention"
    } else {
        "approved"
    };
    let _ = sup.log_ledger(
        guardian_id, ledger_action, item_id, verdict,
        &format!("Closed PR `{gh_repo}#{pr_num}` ({ledger_action}): {comment}"),
        json!({ "item_id": item_id, "repo": gh_repo, "pr_number": pr_num, "ledger_action": ledger_action }),
    ).await;
    true
}
