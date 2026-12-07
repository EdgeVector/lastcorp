use crate::company::CompanySupervisor;
use crate::lastdb::StoredRecord;
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_AGENT_STATE};
use crate::time_util::now_rfc3339;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const REPO_CI_POLL_COOLDOWN: Duration = Duration::from_secs(600);
const MAX_REPOS_POLLED_PER_CYCLE: usize = 4;
const MAX_FILINGS_PER_CYCLE: usize = 2;
const MAX_TRIAGED_CI_RUNS: usize = 60;
const TRIAGED_CI_RUNS_SLUG: &str = "triaged-ci-runs";

type RepoPollCooldownMap = HashMap<String, Instant>;

fn repo_poll_cooldowns() -> &'static Mutex<RepoPollCooldownMap> {
    static COOLDOWNS: OnceLock<Mutex<RepoPollCooldownMap>> = OnceLock::new();
    COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone)]
pub struct MonitoredRepoScope {
    pub repo: String,
    pub key_workflows: Vec<String>,
}

#[derive(Debug, Clone)]
struct WorkflowRunItem {
    database_id: u64,
    workflow_name: String,
    event: String,
    head_branch: String,
    status: String,
    conclusion: String,
    created_at: String,
    url: String,
}

/// Returns `true` if `repo` or `component` refers to a retired, archived, inactive, or
/// intentionally paused repository or subsystem (resolved dynamically from app receipts,
/// `unified-failure-review.toml`, and runtime topology config).
pub fn is_retired_or_paused_repo_or_component(repo: &str, component: &str) -> bool {
    crate::registry_catalog::is_retired_or_paused_repo_or_component(repo, component)
}

fn canonicalize_owned_repo(raw: &str, checklist_present: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('*') || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    if crate::registry_catalog::is_self_domain(trimmed) {
        if checklist_present || std::env::var("LASTCORP_GITHUB_ORG").is_ok_and(|v| !v.trim().is_empty()) {
            return Some(crate::registry_catalog::self_repo());
        }
        return if trimmed.contains('/') {
            crate::registry_catalog::normalize_repo_ref(trimmed)
        } else {
            None
        };
    }
    if trimmed.contains('/') {
        crate::registry_catalog::normalize_repo_ref(trimmed).or_else(|| Some(trimmed.to_string()))
    } else {
        None
    }
}

/// Resolves the active, non-retired GitHub repository scopes owned by `guardian_id`, combining
/// `unified-failure-review.toml` (when present) and stored `AgentState` ownership metadata with
/// the Guardian's `owned_repos` list.
pub fn load_monitored_repo_scopes_with_states(
    guardian_id: &str,
    owned_repos: &[String],
    states: Option<&[StoredRecord]>,
) -> Vec<MonitoredRepoScope> {
    if guardian_id == "LastCorpDogfooder" {
        return Vec::new();
    }

    let inv = crate::registry_catalog::load_failure_review_inventory();
    let checklist_present = inv.present;

    let mut checklist_workflows: HashMap<String, Vec<String>> = HashMap::new();
    for item in &inv.active_repos {
        checklist_workflows.insert(item.repo.to_ascii_lowercase(), item.key_workflows.clone());
    }

    let mut scopes: Vec<MonitoredRepoScope> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for raw in owned_repos {
        let Some(repo) = canonicalize_owned_repo(raw, checklist_present) else {
            continue;
        };
        let lower = repo.to_ascii_lowercase();
        if inv.excluded_repos.contains(&lower)
            || is_retired_or_paused_repo_or_component(&repo, "")
            || !seen.insert(lower.clone())
        {
            continue;
        }
        let key_workflows = checklist_workflows.get(&lower).cloned().unwrap_or_default();
        scopes.push(MonitoredRepoScope {
            repo,
            key_workflows,
        });
    }

    for item in inv.active_repos {
        let lower = item.repo.to_ascii_lowercase();
        if inv.excluded_repos.contains(&lower)
            || is_retired_or_paused_repo_or_component(&item.repo, "")
            || seen.contains(&lower)
        {
            continue;
        }
        let owner = crate::registry_catalog::resolve_guardian_from_states(&item.repo, "", states);
        if owner == guardian_id {
            seen.insert(lower);
            scopes.push(MonitoredRepoScope {
                repo: item.repo,
                key_workflows: item.key_workflows,
            });
        }
    }

    scopes
}

fn workflow_tokens(s: &str) -> Vec<String> {
    let base = s
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(s)
        .trim_end_matches(".yml")
        .trim_end_matches(".yaml");
    base.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

fn is_operational_workflow(scope: &MonitoredRepoScope, workflow_name: &str, event: &str) -> bool {
    let ev = event.trim().to_ascii_lowercase();
    if ev == "pull_request" || ev == "pull_request_target" {
        return false;
    }
    let wf_lower = workflow_name.trim().to_ascii_lowercase();
    if wf_lower.is_empty()
        || wf_lower.contains("codeql")
        || wf_lower.contains("pages-build-deployment")
        || wf_lower.contains("dependabot")
    {
        return false;
    }

    let run_tokens = workflow_tokens(workflow_name);
    for kw in &scope.key_workflows {
        if kw.to_ascii_lowercase().contains("codeql") {
            continue;
        }
        let kw_tokens = workflow_tokens(kw);
        if !kw_tokens.is_empty() && kw_tokens.iter().all(|t| run_tokens.contains(t)) {
            return true;
        }
    }

    // All enabled CI, generated-evidence, packaging, release, deployment, and scheduled
    // operational workflows on main/schedule are in scope unless advisory above.
    true
}

async fn fetch_repo_runs_etag_cached(repo: &str) -> Vec<Value> {
    let endpoint = format!("repos/{}/actions/runs?per_page=6", repo);
    let Some(resp) = crate::github_budget::gh_rest_get_etag_cached(&endpoint, 10_000).await else {
        return Vec::new();
    };
    resp.get("workflow_runs")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| resp.as_array().cloned())
        .unwrap_or_default()
}

async fn poll_unrecovered_repo_failures(
    scope: &MonitoredRepoScope,
    pulse_opt: Option<&crate::github_budget::RepoMainPulse>,
) -> Vec<WorkflowRunItem> {
    let low_budget = crate::github_budget::rest_budget_low().await;
    let items: Vec<Value> = match pulse_opt {
        Some(pulse)
            if pulse.all_terminal_and_green && (pulse.check_suites_count < 10 || low_budget) =>
        {
            return Vec::new();
        }
        Some(pulse) if low_budget => pulse
            .workflow_runs
            .iter()
            .map(|r| {
                json!({
                    "databaseId": r.database_id,
                    "workflowName": r.workflow_name,
                    "event": r.event,
                    "headBranch": pulse.default_branch,
                    "status": r.status,
                    "conclusion": r.conclusion,
                    "createdAt": r.created_at,
                    "url": r.url,
                })
            })
            .collect(),
        None if low_budget => return Vec::new(),
        _ => fetch_repo_runs_etag_cached(&scope.repo).await,
    };

    let mut completed_ops: Vec<WorkflowRunItem> = items
        .into_iter()
        .filter_map(|v| {
            let database_id = v.get("id").or_else(|| v.get("databaseId"))?.as_u64()?;
            let workflow_name = v
                .get("name")
                .or_else(|| v.get("workflowName"))?
                .as_str()?
                .trim()
                .to_string();
            let event = v
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let head_branch = v
                .get("head_branch")
                .or_else(|| v.get("headBranch"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let status = v
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let conclusion = v
                .get("conclusion")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let created_at = v
                .get("created_at")
                .or_else(|| v.get("createdAt"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let url = v
                .get("html_url")
                .or_else(|| v.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();

            if !status.eq_ignore_ascii_case("completed") {
                return None;
            }
            if head_branch != "main" && !event.eq_ignore_ascii_case("schedule") {
                return None;
            }
            if !is_operational_workflow(scope, &workflow_name, &event) {
                return None;
            }

            Some(WorkflowRunItem {
                database_id,
                workflow_name,
                event,
                head_branch,
                status,
                conclusion,
                created_at,
                url,
            })
        })
        .collect();

    completed_ops.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.database_id.cmp(&a.database_id))
    });

    // Recovery check: group by `workflowName` and ONLY treat a workflow as failing if its
    // most recent completed `main`/`schedule` run has `conclusion == "failure"`.
    let mut seen_workflows: HashSet<String> = HashSet::new();
    let mut active_failures: Vec<WorkflowRunItem> = Vec::new();
    for run in completed_ops {
        let wf_key = run.workflow_name.to_ascii_lowercase();
        if !seen_workflows.insert(wf_key) {
            continue;
        }
        if run.conclusion.eq_ignore_ascii_case("failure") {
            let _ = &run.status;
            active_failures.push(run);
        }
    }

    active_failures
}

fn sanitize_one_line(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

fn is_aggregator_job_name(job_name: &str, workflow_name: &str) -> bool {
    let j = job_name.trim().to_ascii_lowercase();
    j == "ci-required"
        || j == "benchmark-complete"
        || j == workflow_name.trim().to_ascii_lowercase()
}

async fn fetch_failed_job_and_step(
    repo: &str,
    run_id: u64,
    workflow_name: &str,
) -> (String, String, String) {
    if crate::github_budget::rest_budget_low().await {
        return (
            "workflow-run".to_string(),
            "failed-step".to_string(),
            String::new(),
        );
    }
    let endpoint = format!("repos/{}/actions/runs/{}/jobs?per_page=30", repo, run_id);
    let Some(view_json) = crate::github_budget::gh_rest_get_etag_cached(&endpoint, 10_000).await
    else {
        return (
            "workflow-run".to_string(),
            "failed-step".to_string(),
            String::new(),
        );
    };

    let Some(jobs) = view_json.get("jobs").and_then(Value::as_array) else {
        return (
            "workflow-run".to_string(),
            "failed-step".to_string(),
            String::new(),
        );
    };

    let failed_jobs: Vec<&Value> = jobs
        .iter()
        .filter(|j| {
            let c = j
                .get("conclusion")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            matches!(c.as_str(), "failure" | "timed_out" | "startup_failure")
        })
        .collect();

    let chosen_job = failed_jobs
        .iter()
        .copied()
        .find(|j| {
            let name = j.get("name").and_then(Value::as_str).unwrap_or("");
            !name.is_empty() && !is_aggregator_job_name(name, workflow_name)
        })
        .or_else(|| failed_jobs.first().copied());

    let Some(job) = chosen_job else {
        return (
            "workflow-run".to_string(),
            "workflow-level failure".to_string(),
            String::new(),
        );
    };

    let job_name = sanitize_one_line(
        job.get("name")
            .and_then(Value::as_str)
            .unwrap_or("failed-job"),
        80,
    );
    let job_url = job
        .get("html_url")
        .or_else(|| job.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let step_name = job
        .get("steps")
        .and_then(Value::as_array)
        .and_then(|steps| {
            steps.iter().find(|s| {
                let c = s
                    .get("conclusion")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                matches!(c.as_str(), "failure" | "timed_out")
            })
        })
        .and_then(|s| s.get("name").and_then(Value::as_str))
        .map(|s| sanitize_one_line(s, 100))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "job-level failure".to_string());

    (
        if job_name.is_empty() {
            "failed-job".to_string()
        } else {
            job_name
        },
        step_name,
        job_url,
    )
}

fn parse_triaged_run_ids(raw: &str) -> Vec<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(ids) = serde_json::from_str::<Vec<u64>>(trimmed) {
        return ids;
    }
    if let Ok(strs) = serde_json::from_str::<Vec<String>>(trimmed) {
        return strs
            .into_iter()
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .collect();
    }
    trimmed
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|tok| {
            if tok.is_empty() {
                None
            } else {
                tok.parse::<u64>().ok()
            }
        })
        .collect()
}

async fn record_triaged_run_id(sup: &CompanySupervisor, guardian_id: &str, run_id: u64) {
    let now = now_rfc3339();
    let _ = sup
        .db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            guardian_id,
            Some(TRIAGED_CI_RUNS_SLUG),
            |existing| {
                let mut ids = existing
                    .and_then(|e| e.record.get("body_markdown").and_then(Value::as_str))
                    .map(parse_triaged_run_ids)
                    .unwrap_or_default();
                ids.retain(|id| *id != run_id);
                ids.push(run_id);
                if ids.len() > MAX_TRIAGED_CI_RUNS {
                    let drain_n = ids.len() - MAX_TRIAGED_CI_RUNS;
                    ids.drain(0..drain_n);
                }
                let body = serde_json::to_string_pretty(&ids).unwrap_or_else(|_| "[]".to_string());
                json!({
                    "owner_id": guardian_id,
                    "doc_slug": TRIAGED_CI_RUNS_SLUG,
                    "title": format!("{} — Triaged CI Failure Runs", guardian_id),
                    "doc_kind": "memory",
                    "body_markdown": body,
                    "updated_by_agent": guardian_id,
                    "updated_at": now,
                })
            },
        )
        .await;
}

async fn file_proactive_ci_papercut(
    guardian_id: &str,
    repo: &str,
    run: &WorkflowRunItem,
    failed_job: &str,
    failed_step: &str,
    job_url: &str,
) -> Option<String> {
    let repo_slug = repo
        .rsplit('/')
        .next()
        .unwrap_or(repo)
        .trim_start_matches('.');
    let component = format!(
        "{}-ci",
        if repo_slug.is_empty() {
            "repo"
        } else {
            repo_slug
        }
    );
    let title = format!(
        "{} {} failed on main: {}",
        repo, run.workflow_name, failed_job
    );
    let symptom = format!(
        "{} {} failed: {} / {}",
        repo, run.workflow_name, failed_job, failed_step
    );

    let mut detail_lines = vec![
        format!("Proactive CI/deploy failure detected by `{}`.", guardian_id),
        format!("- Repository: `{}`", repo),
        format!(
            "- Workflow: `{}` (event: `{}`, branch: `{}`)",
            run.workflow_name, run.event, run.head_branch
        ),
        format!("- Run ID: `{}`", run.database_id),
        format!("- Timestamp: `{}`", run.created_at),
        format!("- Failed Job: `{}`", failed_job),
        format!("- Failed Step: `{}`", failed_step),
    ];
    if !run.url.is_empty() {
        detail_lines.push(format!("- Run URL: {}", run.url));
    }
    if !job_url.is_empty() && job_url != run.url {
        detail_lines.push(format!("- Job URL: {}", job_url));
    }
    let stdin_payload = detail_lines.join("\n");

    let home = crate::config_env::home_dir();
    let base_path = env::var("PATH").unwrap_or_default();
    let mut cmd = Command::new("papercut");
    cmd.args([
        "file",
        "--title",
        &title,
        "--symptom",
        &symptom,
        "--component",
        &component,
        "--repo",
        repo,
        "--severity",
        "p1",
        "--text",
        "-",
    ]);
    if !run.url.is_empty() {
        cmd.args(["--ref", &run.url]);
    }
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
            home, base_path
        ),
    );
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_payload.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }

    let stdout_line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("filed")
        .trim()
        .to_string();
    Some(if stdout_line.is_empty() {
        "filed".to_string()
    } else {
        stdout_line
    })
}

fn claim_due_repo_scopes(scopes: Vec<MonitoredRepoScope>) -> Vec<MonitoredRepoScope> {
    let Ok(mut guard) = repo_poll_cooldowns().lock() else {
        return Vec::new();
    };
    let now = Instant::now();
    let mut due = Vec::new();
    for scope in scopes {
        if due.len() >= MAX_REPOS_POLLED_PER_CYCLE {
            break;
        }
        let key = scope.repo.to_ascii_lowercase();
        let is_due = match guard.get(&key) {
            Some(last) => now.duration_since(*last) >= REPO_CI_POLL_COOLDOWN,
            None => true,
        };
        if is_due {
            guard.insert(key, now);
            due.push(scope);
        }
    }
    due
}

/// Polls active `main` and `schedule` GitHub Actions runs across non-retired repositories owned
/// by `guardian_id` (at most once per 10 minutes per repo), verifies the workflow has not already
/// recovered on a newer run, files a deduped `p1` papercut with job/step provenance, and triggers
/// autonomous papercut intake so the fix pipeline starts immediately.
pub async fn run_proactive_ci_failure_intake(
    sup: &CompanySupervisor,
    guardian_id: &str,
    owned_repos: &[String],
) -> Option<String> {
    let st = crate::autonomy::read_autonomy_state(&sup.db).await;
    if !st.autonomy_enabled || !st.auto_triage_papercuts {
        return None;
    }

    let states = if crate::registry_catalog::resolve_failure_review_config_path().is_some() {
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE).await.ok()
    } else {
        None
    };
    let mut scopes =
        load_monitored_repo_scopes_with_states(guardian_id, owned_repos, states.as_deref());
    if scopes.is_empty() {
        return None;
    }
    scopes.sort_by_key(|s| crate::incident_cluster::repo_triage_priority(&s.repo));

    let due_scopes = claim_due_repo_scopes(scopes);
    if due_scopes.is_empty() {
        return None;
    }

    let due_repo_names: Vec<String> = due_scopes.iter().map(|s| s.repo.clone()).collect();
    let pulses = crate::github_budget::fetch_repos_main_pulse_batched(&due_repo_names).await;

    let mut detected: Vec<(String, WorkflowRunItem)> = Vec::new();
    for scope in &due_scopes {
        let failures = poll_unrecovered_repo_failures(scope, pulses.get(&scope.repo)).await;
        for run in failures {
            detected.push((scope.repo.clone(), run));
        }
    }
    if detected.is_empty() {
        return None;
    }
    detected.sort_by_key(|(repo, _)| crate::incident_cluster::repo_triage_priority(repo));

    let doc_keys = [(SCHEMA_AGENT_DOC, guardian_id, Some(TRIAGED_CI_RUNS_SLUG))];
    let mut triaged_ids: HashSet<u64> = sup
        .db
        .read_keys(&doc_keys)
        .await
        .ok()
        .and_then(|mut rows| rows.pop().flatten())
        .and_then(|rec| {
            rec.record
                .get("body_markdown")
                .and_then(Value::as_str)
                .map(parse_triaged_run_ids)
        })
        .unwrap_or_default()
        .into_iter()
        .collect();

    let mut filed_summaries: Vec<String> = Vec::new();
    for (repo, run) in detected {
        if filed_summaries.len() >= MAX_FILINGS_PER_CYCLE {
            break;
        }
        if triaged_ids.contains(&run.database_id) {
            continue;
        }

        let (failed_job, failed_step, job_url) =
            fetch_failed_job_and_step(&repo, run.database_id, &run.workflow_name).await;

        let Some(papercut_ans) = file_proactive_ci_papercut(
            guardian_id,
            &repo,
            &run,
            &failed_job,
            &failed_step,
            &job_url,
        )
        .await
        else {
            continue;
        };

        triaged_ids.insert(run.database_id);
        record_triaged_run_id(sup, guardian_id, run.database_id).await;
        if papercut_ans.starts_with("regression:") || papercut_ans.starts_with("reopened:") {
            if let Some(reopened_slug) = papercut_ans
                .split_whitespace()
                .find(|t| t.starts_with("papercut-"))
            {
                crate::autonomy::evict_triaged_papercut(&sup.db, reopened_slug).await;
            }
        }
        crate::probes::invalidate_papercut_probe_cache();

        let summary = format!(
            "Proactively filed P1 CI papercut for `{}` `{}` (run `{}`: `{}` / `{}`) -> `{}`",
            repo, run.workflow_name, run.database_id, failed_job, failed_step, papercut_ans
        );
        let _ = sup
            .log_ledger(
                guardian_id,
                "PROACTIVE_CI_PAPERCUT_FILED",
                &format!("{}#run-{}", repo, run.database_id),
                "attention",
                &summary,
                json!({
                    "repo": repo,
                    "workflow": run.workflow_name,
                    "run_id": run.database_id,
                    "event": run.event,
                    "head_branch": run.head_branch,
                    "created_at": run.created_at,
                    "url": run.url,
                    "failed_job": failed_job,
                    "failed_step": failed_step,
                    "papercut_answer": papercut_ans,
                }),
            )
            .await;

        filed_summaries.push(summary);
    }

    if filed_summaries.is_empty() {
        return None;
    }

    let _ = crate::autonomy::run_autonomous_papercut_intake(sup, None).await;
    Some(filed_summaries.join("; "))
}
