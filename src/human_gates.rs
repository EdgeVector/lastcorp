use crate::company::CompanySupervisor;
use crate::schemas::SCHEMA_WORK_ITEM;
use crate::time_util::parse_rfc3339_secs;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

const RECOVERY_SWEEP_COOLDOWN: Duration = Duration::from_secs(10 * 60);

fn recovery_cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

/// True ONLY when an error requires a real human credential, account agreement, billing action,
/// or permission consent that LastCorp is not authorized to perform on its own.
pub fn human_gate_action_for_error(err_msg: &str) -> Option<String> {
    let lower = err_msg.to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    // Internal provider quota / rate-limit cooldowns heal automatically — NOT a Founder gate!
    if lower.contains("all_providers_exhausted")
        || lower.contains("out of credits")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
    {
        return None;
    }

    if lower.contains("agreement missing or expired")
        || lower.contains("apple notary")
        || lower.contains("notary keychain")
        || lower.contains("notarization") && (lower.contains("403") || lower.contains("expired"))
    {
        return Some(
            "Accept the updated Apple Developer agreement or refresh your notarization login, then click 'I Fixed It — Resume'."
                .to_string(),
        );
    }

    if lower.contains("requires install consent") || lower.contains("consent_required") {
        return Some(
            "Review and approve the requested LastDB app permission change on your machine, then click 'I Fixed It — Resume'."
                .to_string(),
        );
    }

    if lower.contains("payment_required")
        || lower.contains("payment required")
        || (lower.contains("billing") && lower.contains("expired"))
    {
        return Some(
            "Complete the required billing or account step in your browser, then click 'I Fixed It — Resume'."
                .to_string(),
        );
    }

    if lower.contains("401 unauthorized")
        || lower.contains("authentication expired")
        || lower.contains("re-authenticate")
        || lower.contains("gh auth login")
        || lower.contains("claude login")
    {
        return Some(
            "Sign back into the expired local CLI or GitHub session, then click 'I Fixed It — Resume'."
                .to_string(),
        );
    }

    None
}

/// Classifies a worker failure into either:
/// - `("waiting_on_founder", plain_english_action)` for true human gates, or
/// - `("agent_paused", calm_watching_summary)` for internal engineering/provider stalls.
pub fn classify_work_failure(err_msg: &str) -> (&'static str, String) {
    if let Some(human_action) = human_gate_action_for_error(err_msg) {
        return ("waiting_on_founder", human_action);
    }
    ("agent_paused", describe_paused_reason(err_msg))
}

pub fn describe_paused_reason(err_msg: &str) -> String {
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("without modifying any files") {
        "No action needed from you — the worker found no broken files in this project folder, so the Guardian paused it and is watching live checks automatically.".to_string()
    } else if lower.contains("all_providers_exhausted")
        || lower.contains("out of credits")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
    {
        "No action needed from you — paused briefly while AI model usage limits refresh; the Guardian will resume automatically.".to_string()
    } else if lower.contains("timed out") {
        "No action needed from you — the previous run timed out; the Guardian will retry or clear this automatically.".to_string()
    } else if lower.contains("git worktree")
        || lower.contains("git commit")
        || lower.contains("portal wt")
    {
        "No action needed from you — paused on a local repository checkout or hook issue; held quietly out of your inbox.".to_string()
    } else {
        "No action needed from you — paused for Guardian background monitoring; clears automatically once live checks recover.".to_string()
    }
}

/// Produces the single plain-English callout shown on a card in the UI.
pub fn describe_card_for_founder(
    status: &str,
    work_kind: &str,
    title: &str,
    worker_error: &str,
    cto_notes: &str,
) -> Option<String> {
    match status {
        "waiting_on_founder" => {
            if let Some(action) = human_gate_action_for_error(worker_error) {
                Some(action)
            } else if work_kind == "hiring_proposal" {
                Some(format!(
                    "Approve to add a dedicated Guardian for '{}', or Dismiss to skip.",
                    title
                ))
            } else {
                Some(
                    "Approve to let LastCorp proceed with this item, or Dismiss to skip it."
                        .to_string(),
                )
            }
        }
        "agent_paused" => Some(describe_paused_reason(worker_error)),
        "needs_attention" => {
            if let Some(action) = human_gate_action_for_error(worker_error) {
                Some(action)
            } else if !worker_error.is_empty() {
                Some(describe_paused_reason(worker_error))
            } else if !cto_notes.is_empty() {
                Some("No action needed from you — held by CTO contract check.".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Extracts `(owner/repo, workflow_name)` from a proactive CI failure title or summary such as:
/// `[P1] EdgeVector/lastdb Daily cloud recovery check failed on main: Log sync proofs`
pub fn extract_repo_and_workflow(
    domain: &str,
    title: &str,
    summary: &str,
) -> Option<(String, String)> {
    let stripped = title
        .trim()
        .strip_prefix("[P0] ")
        .or_else(|| title.trim().strip_prefix("[P1] "))
        .or_else(|| title.trim().strip_prefix("[P2] "))
        .unwrap_or(title.trim());

    if let Some((before_failed, _)) = stripped.split_once(" failed on main:") {
        let mut parts = before_failed.trim().splitn(2, ' ');
        let repo_tok = parts.next().unwrap_or("").trim();
        let wf_tok = parts.next().unwrap_or("").trim();
        if repo_tok.contains('/') && !wf_tok.is_empty() {
            return Some((repo_tok.to_string(), wf_tok.to_string()));
        }
    }

    if domain.contains('/') {
        for marker in ["Symptom: ", "symptom: "] {
            if let Some((_, after)) = summary.split_once(marker) {
                let first_line = after.lines().next().unwrap_or("").trim();
                if let Some((before_failed, _)) = first_line.split_once(" failed:") {
                    let wf = before_failed
                        .strip_prefix(domain)
                        .unwrap_or(before_failed)
                        .trim();
                    if !wf.is_empty() && !wf.contains('/') {
                        return Some((domain.to_string(), wf.to_string()));
                    }
                }
            }
        }
    }

    None
}

#[derive(Clone)]
struct WorkflowCheck {
    green: bool,
    run_url: String,
    created_secs: u64,
}

async fn latest_completed_workflow_green(
    gh_repo: &str,
    workflow_name: &str,
    pulse_opt: Option<&crate::github_budget::RepoMainPulse>,
) -> Option<WorkflowCheck> {
    if let Some(pulse) = pulse_opt {
        for run in &pulse.workflow_runs {
            if !run.workflow_name.eq_ignore_ascii_case(workflow_name) {
                continue;
            }
            if !run.status.eq_ignore_ascii_case("completed") {
                continue;
            }
            let conc = run.conclusion.as_str();
            if conc.eq_ignore_ascii_case("skipped")
                || conc.eq_ignore_ascii_case("neutral")
                || conc.eq_ignore_ascii_case("cancelled")
                || conc.is_empty()
            {
                continue;
            }
            return Some(WorkflowCheck {
                green: conc.eq_ignore_ascii_case("success"),
                run_url: run.url.clone(),
                created_secs: parse_rfc3339_secs(&run.created_at).unwrap_or(0),
            });
        }
    }

    if crate::github_budget::rest_budget_low().await {
        return None;
    }

    let endpoint = format!("repos/{}/actions/runs?branch=main&per_page=10", gh_repo);
    let resp = crate::github_budget::gh_rest_get_etag_cached(&endpoint, 10_000).await?;
    let runs = resp
        .get("workflow_runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .or_else(|| resp.as_array().map(Vec::as_slice))?;
    for run in runs {
        let name = run
            .get("name")
            .or_else(|| run.get("workflowName"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !name.eq_ignore_ascii_case(workflow_name) {
            continue;
        }
        let st = run.get("status").and_then(Value::as_str).unwrap_or("");
        if !st.eq_ignore_ascii_case("completed") {
            continue;
        }
        let conc = run.get("conclusion").and_then(Value::as_str).unwrap_or("");
        if conc.eq_ignore_ascii_case("skipped")
            || conc.eq_ignore_ascii_case("neutral")
            || conc.eq_ignore_ascii_case("cancelled")
        {
            continue;
        }
        let url = run
            .get("html_url")
            .or_else(|| run.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let created_secs = run
            .get("created_at")
            .or_else(|| run.get("createdAt"))
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs)
            .unwrap_or(0);
        return Some(WorkflowCheck {
            green: conc.eq_ignore_ascii_case("success"),
            run_url: url,
            created_secs,
        });
    }
    None
}

async fn retire_dismissed_papercut(slug: &str, evidence: &str) -> bool {
    let home = crate::config_env::home_dir();
    let mut cmd = Command::new("papercut");
    cmd.arg("close")
        .arg(slug)
        .arg("--state")
        .arg("retired")
        .arg("--evidence")
        .arg(evidence);
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            home
        ),
    );
    cmd.kill_on_drop(true);

    matches!(
        tokio::time::timeout(Duration::from_secs(8), cmd.output()).await,
        Ok(Ok(out)) if out.status.success()
    )
}

pub async fn close_dismissed_work_item_papercut(
    sup: &CompanySupervisor,
    item_id: &str,
    summary: &str,
) {
    if !item_id.starts_with("pc-") {
        return;
    }
    let st = crate::autonomy::read_autonomy_state(&sup.db).await;
    if let Some(slug) =
        crate::autonomy::extract_papercut_slug(summary, item_id, &st.triaged_papercuts)
    {
        if retire_dismissed_papercut(&slug, "Dismissed by Founder in LastCorp workspace").await {
            crate::probes::invalidate_papercut_probe_cache();
        }
    }
}

/// Every 10 minutes (or immediately when `force_now` is true):
/// 1. Demotes legacy `needs_attention` items that are NOT real human gates into `agent_paused`
///    (or promotes true human-credential gates into `waiting_on_founder`) so internal stalls never
///    shout red `ATTENTION` at the Founder.
/// 2. Checks paused CI/workflow items against the live GitHub Actions workflow on `main`: as soon
///    as a newer completed run on `main` succeeds, records workflow recovery as a source
///    fact. Original-symptom qualification remains pending; no item or papercut is closed.
pub async fn reconcile_human_gates_and_recovered_workflows(
    sup: &CompanySupervisor,
    force_now: bool,
) -> Vec<String> {
    let Ok(open_items) = crate::work_index::open_items(&sup.db).await else {
        return Vec::new();
    };
    let paused_items: Vec<&crate::lastdb::StoredRecord> = open_items
        .iter()
        .filter(|w| {
            matches!(
                w.record.get("work_status").and_then(Value::as_str),
                Some("needs_attention" | "agent_paused")
            )
        })
        .collect();
    if paused_items.is_empty() {
        return Vec::new();
    }

    let ids: Vec<&str> = paused_items
        .iter()
        .copied()
        .map(crate::work_index::item_id)
        .collect();
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &ids)
        .await
        .unwrap_or_default();

    // Step 1: Always migrate any remaining legacy `needs_attention` records immediately into either
    // `waiting_on_founder` (true human gate) or `agent_paused` (quiet Guardian-managed state).
    for wi in &paused_items {
        if wi.record.get("work_status").and_then(Value::as_str) != Some("needs_attention") {
            continue;
        }
        let iid = crate::work_index::item_id(wi);
        let last_err = runs_by_id
            .get(iid)
            .and_then(|r| r.record.get("last_error"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let (target_status, _) = classify_work_failure(last_err);
        let _ = sup
            .db
            .upsert_with(SCHEMA_WORK_ITEM, iid, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                if r.get("work_status").and_then(Value::as_str) == Some("needs_attention") {
                    r["work_status"] = json!(target_status);
                }
                r
            })
            .await;
    }

    // Step 2: Check live GitHub Actions workflow recovery on `main` (10m cooldown unless forced).
    if !force_now {
        let Ok(mut guard) = recovery_cooldown().lock() else {
            return Vec::new();
        };
        if let Some(prev) = *guard {
            if prev.elapsed() < RECOVERY_SWEEP_COOLDOWN {
                return Vec::new();
            }
        }
        *guard = Some(Instant::now());
    }

    let aut_st = crate::autonomy::read_autonomy_state(&sup.db).await;
    let mut wf_cache: HashMap<(String, String), Option<WorkflowCheck>> = HashMap::new();

    let mut repos_to_probe: Vec<String> = Vec::new();
    for wi in &paused_items {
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
        if let Some((gh_repo, _)) = extract_repo_and_workflow(domain, title, summary) {
            if !repos_to_probe.iter().any(|r| r == &gh_repo) {
                repos_to_probe.push(gh_repo);
            }
        }
    }
    let pulses = crate::github_budget::fetch_repos_main_pulse_batched(&repos_to_probe).await;

    for wi in paused_items {
        let iid = crate::work_index::item_id(wi).to_string();
        if sup.workers.is_running(&iid).await {
            continue;
        }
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
        let owner = wi
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .unwrap_or("AppEcosystemGuardian")
            .to_string();
        let item_created_secs = wi
            .record
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs)
            .unwrap_or(0);

        let Some((gh_repo, wf_name)) = extract_repo_and_workflow(domain, title, summary) else {
            continue;
        };

        let key = (gh_repo.clone(), wf_name.clone());
        let wf_res = if let Some(cached) = wf_cache.get(&key) {
            cached.clone()
        } else {
            let checked =
                latest_completed_workflow_green(&gh_repo, &wf_name, pulses.get(&gh_repo)).await;
            wf_cache.insert(key, checked.clone());
            checked
        };

        let Some(WorkflowCheck {
            green: true,
            run_url,
            created_secs: run_created_secs,
        }) = wf_res
        else {
            continue;
        };
        // Ensure the green workflow run started AFTER (or within 60s of) the alert's creation.
        if item_created_secs > 0 && run_created_secs + 60 < item_created_secs {
            continue;
        }

        let papercut_slug =
            crate::autonomy::extract_papercut_slug(summary, &iid, &aut_st.triaged_papercuts);
        let _ = sup
            .log_ledger(
                &owner,
                "WORKFLOW_RECOVERY_OBSERVED",
                &iid,
                "info",
                &format!(
                    "Observed green workflow `{wf_name}` on `{gh_repo}`; original-symptom qualification is not established by this CI observation; current work/papercut state is unchanged"
                ),
                json!({
                    "item_id": iid,
                    "papercut_slug": papercut_slug,
                    "repo": gh_repo,
                    "workflow": wf_name,
                    "workflow_url": run_url,
                    "qualification": "not_established_by_ci_observation",
                    "state_changed": false,
                }),
            )
            .await;
    }

    Vec::new()
}
