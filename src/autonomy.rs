use crate::company::CompanySupervisor;
use crate::lastdb::{LastDbClient, LastDbError};
use crate::probes::{
    count_open_lastcorp_papercuts, probe_github_pr_diff, probe_github_prs_batched,
    probe_open_p2_papercuts, probe_papercut_detail, probe_papercuts, RepoPrItem,
};
use crate::schemas::{
    SCHEMA_AGENT_DOC, SCHEMA_AGENT_STATE, SCHEMA_COMPANY_CONFIG, SCHEMA_WORKER_RUN,
    SCHEMA_WORK_ITEM,
};
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs, today_ymd};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

const AUTONOMY_OWNER: &str = "SYSTEM";
const AUTONOMY_SLUG: &str = "autonomy-state";
/// Finished WorkItems (newest first) whose last-corp titles go into the self-improve prompt.
const SELF_IMPROVE_PRIOR_DONE: usize = 200;
const DIGEST_APPROVAL_ESCALATION_ITEM_LIMIT: usize = 3;

fn default_rsi_interval() -> u32 {
    60
}

/// Build the compact, copy-ready approval escalation shown in the Digest.
/// The overview supplies only current human-gated approvals, so this remains a
/// read-only projection of live state and has a stable empty result.
pub fn digest_approval_escalation(approvals: &[Value]) -> Value {
    let mut items: Vec<Value> = approvals.to_vec();
    items.sort_by(|left, right| {
        let left_requested = left
            .get("requested_at")
            .and_then(Value::as_str)
            .unwrap_or("");
        let right_requested = right
            .get("requested_at")
            .and_then(Value::as_str)
            .unwrap_or("");
        left_requested
            .is_empty()
            .cmp(&right_requested.is_empty())
            .then_with(|| left_requested.cmp(right_requested))
            .then_with(|| {
                left.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(right.get("title").and_then(Value::as_str).unwrap_or(""))
            })
            .then_with(|| {
                left.get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(right.get("item_id").and_then(Value::as_str).unwrap_or(""))
            })
    });

    let highest_priority_items: Vec<Value> = items
        .iter()
        .take(DIGEST_APPROVAL_ESCALATION_ITEM_LIMIT)
        .enumerate()
        .map(|(index, item)| {
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Approval required");
            let owner = item
                .get("owner_agent")
                .and_then(Value::as_str)
                .filter(|owner| !owner.trim().is_empty())
                .unwrap_or("Unassigned");
            let blocker = item
                .get("blocker_reason")
                .and_then(Value::as_str)
                .filter(|blocker| !blocker.trim().is_empty())
                .unwrap_or("Human approval is required before work can proceed.");
            json!({
                "priority_rank": index + 1,
                "item_id": item.get("item_id").cloned().unwrap_or(Value::Null),
                "title": title,
                "owner": owner,
                "blocker": blocker,
                "requested_at": item.get("requested_at").cloned().unwrap_or(Value::Null),
                "action": item.get("action").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    let owners: Vec<String> = highest_priority_items
        .iter()
        .filter_map(|item| item.get("owner").and_then(Value::as_str))
        .fold(Vec::new(), |mut owners, owner| {
            if !owners.iter().any(|existing| existing == owner) {
                owners.push(owner.to_string());
            }
            owners
        });
    let blockers: Vec<String> = highest_priority_items
        .iter()
        .filter_map(|item| item.get("blocker").and_then(Value::as_str))
        .fold(Vec::new(), |mut blockers, blocker| {
            if !blockers.iter().any(|existing| existing == blocker) {
                blockers.push(blocker.to_string());
            }
            blockers
        });

    let mut summary = vec![format!("Human-gated approvals: {}", approvals.len())];
    if highest_priority_items.is_empty() {
        summary.push("No human approval is currently required.".to_string());
    } else {
        summary.push("Highest-priority approvals:".to_string());
        summary.extend(highest_priority_items.iter().map(|item| {
            format!(
                "- P{}: {} | Owner: {} | Blocker: {}",
                item.get("priority_rank")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                item.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Approval required"),
                item.get("owner")
                    .and_then(Value::as_str)
                    .unwrap_or("Unassigned"),
                item.get("blocker")
                    .and_then(Value::as_str)
                    .unwrap_or("Human approval is required before work can proceed."),
            )
        }));
        if approvals.len() > highest_priority_items.len() {
            summary.push(format!(
                "+ {} additional approval(s) pending.",
                approvals.len() - highest_priority_items.len()
            ));
        }
    }

    json!({
        "human_gated_count": approvals.len(),
        "highest_priority_items": highest_priority_items,
        "owners": owners,
        "blockers": blockers,
        "copy_ready_summary": summary.join("\n"),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutonomyState {
    pub autonomy_enabled: bool,
    pub daily_llm_cap: u32,
    pub budget_date: String,
    pub calls_today: u32,
    pub auto_review_prs: bool,
    pub auto_triage_papercuts: bool,
    pub auto_dispatch_workers: bool,
    #[serde(default)]
    pub recursive_self_improve: bool,
    #[serde(default = "default_rsi_interval")]
    pub self_improve_interval_mins: u32,
    #[serde(default)]
    pub last_self_improve_epoch: u64,
    #[serde(default)]
    pub last_self_improve_at: String,
    #[serde(default)]
    pub self_improve_ships: u32,
    #[serde(default)]
    pub last_shipped_commit: String,
    #[serde(default)]
    pub last_shipped_title: String,
    #[serde(default)]
    pub last_external_dispatch_epoch: u64,
    pub reviewed_pr_keys: Vec<String>,
    pub triaged_papercuts: Vec<String>,
}

impl Default for AutonomyState {
    fn default() -> Self {
        Self {
            autonomy_enabled: true,
            daily_llm_cap: 0, // 0 = Unlimited (governed by event dedupe + AgentRouter live credits)
            budget_date: today_ymd(),
            calls_today: 0,
            auto_review_prs: true,
            auto_triage_papercuts: true,
            auto_dispatch_workers: true,
            recursive_self_improve: false,
            self_improve_interval_mins: 60,
            last_self_improve_epoch: 0,
            last_self_improve_at: String::new(),
            self_improve_ships: 0,
            last_shipped_commit: String::new(),
            last_shipped_title: String::new(),
            last_external_dispatch_epoch: 0,
            reviewed_pr_keys: Vec::new(),
            triaged_papercuts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AutonomyUpdateReq {
    pub autonomy_enabled: Option<bool>,
    pub daily_llm_cap: Option<u32>,
    pub auto_review_prs: Option<bool>,
    pub auto_triage_papercuts: Option<bool>,
    pub auto_dispatch_workers: Option<bool>,
    pub recursive_self_improve: Option<bool>,
    pub self_improve_interval_mins: Option<u32>,
    pub reset_today: Option<bool>,
}

fn parse_autonomy_doc(raw: Option<&str>) -> AutonomyState {
    let today = today_ymd();
    let mut st = raw
        .and_then(|s| serde_json::from_str::<AutonomyState>(s).ok())
        .unwrap_or_default();
    if st.budget_date != today {
        st.budget_date = today;
        st.calls_today = 0;
    }
    st
}

pub async fn ensure_autonomy_state(db: &LastDbClient) -> Result<AutonomyState, LastDbError> {
    let now = now_rfc3339();
    let (stored, _) = db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            AUTONOMY_OWNER,
            Some(AUTONOMY_SLUG),
            |existing| {
                let st = parse_autonomy_doc(
                    existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                );
                let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": AUTONOMY_OWNER,
                    "doc_slug": AUTONOMY_SLUG,
                    "title": "Autonomous Guardian Budget & Guardrails",
                    "doc_kind": "config",
                    "body_markdown": body,
                    "updated_by_agent": "COO",
                    "updated_at": now,
                })
            },
        )
        .await?;

    Ok(parse_autonomy_doc(
        stored.record.get("body_markdown").and_then(|v| v.as_str()),
    ))
}

pub async fn read_autonomy_state(db: &LastDbClient) -> AutonomyState {
    let rec = db
        .read_keys(&[(SCHEMA_AGENT_DOC, AUTONOMY_OWNER, Some(AUTONOMY_SLUG))])
        .await
        .ok()
        .and_then(|mut v| v.pop().flatten());
    parse_autonomy_doc(
        rec.as_ref()
            .and_then(|r| r.record.get("body_markdown"))
            .and_then(|v| v.as_str()),
    )
}

pub async fn update_autonomy_state(
    sup: &CompanySupervisor,
    req: AutonomyUpdateReq,
) -> Result<AutonomyState, LastDbError> {
    let now = now_rfc3339();
    let (stored, _) = sup
        .db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            AUTONOMY_OWNER,
            Some(AUTONOMY_SLUG),
            |existing| {
                let mut st = parse_autonomy_doc(
                    existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                );
                if let Some(en) = req.autonomy_enabled {
                    st.autonomy_enabled = en;
                }
                if let Some(cap) = req.daily_llm_cap {
                    st.daily_llm_cap = cap;
                }
                if let Some(pr) = req.auto_review_prs {
                    st.auto_review_prs = pr;
                }
                if let Some(pc) = req.auto_triage_papercuts {
                    st.auto_triage_papercuts = pc;
                }
                if let Some(dw) = req.auto_dispatch_workers {
                    st.auto_dispatch_workers = dw;
                }
                if let Some(rsi) = req.recursive_self_improve {
                    st.recursive_self_improve = rsi;
                }
                if let Some(mins) = req.self_improve_interval_mins {
                    st.self_improve_interval_mins = mins.clamp(2, 1440);
                }
                if req.reset_today == Some(true) {
                    st.calls_today = 0;
                    st.budget_date = today_ymd();
                }
                let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": AUTONOMY_OWNER,
                    "doc_slug": AUTONOMY_SLUG,
                    "title": "Autonomous Guardian Budget & Guardrails",
                    "doc_kind": "config",
                    "body_markdown": body,
                    "updated_by_agent": "FOUNDER",
                    "updated_at": now,
                })
            },
        )
        .await?;

    let st = parse_autonomy_doc(stored.record.get("body_markdown").and_then(|v| v.as_str()));
    let _ = sup
        .log_ledger(
            "FOUNDER",
            "AUTONOMY_CONFIG_UPDATED",
            "autonomy-state",
            "info",
            &format!(
                "Autonomy enabled={}, cap={}/day (used {}), review_prs={}, triage_papercuts={}, auto_dispatch={}",
                st.autonomy_enabled,
                st.daily_llm_cap,
                st.calls_today,
                st.auto_review_prs,
                st.auto_triage_papercuts,
                st.auto_dispatch_workers
            ),
            json!(st),
        )
        .await;
    Ok(st)
}

async fn read_credit_mode(db: &LastDbClient) -> String {
    db.read_one(SCHEMA_COMPANY_CONFIG, "settings", None)
        .await
        .ok()
        .flatten()
        .and_then(|r| {
            r.record
                .get("credit_mode")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "balanced".to_string())
}

/// Atomically claim `calls_needed` from today's autonomous LLM cap AND mark a dedupe key
/// (`pr_key` or `papercut_slug`) so concurrent Tokio Guardians never exceed the daily cap or duplicate work.
async fn try_claim_pr_review_slot(
    db: &LastDbClient,
    credit_mode: &str,
    pr_key: &str,
) -> Result<bool, LastDbError> {
    if credit_mode == "lean" {
        return Ok(false);
    }
    let now = now_rfc3339();
    let mut claimed = false;

    db.upsert_with(
        SCHEMA_AGENT_DOC,
        AUTONOMY_OWNER,
        Some(AUTONOMY_SLUG),
        |existing| {
            claimed = false;
            let mut st = parse_autonomy_doc(
                existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
            );
            if st.autonomy_enabled
                && st.auto_review_prs
                && !st.reviewed_pr_keys.iter().any(|k| k == pr_key)
                && (st.daily_llm_cap == 0 || st.calls_today + 1 <= st.daily_llm_cap)
            {
                st.calls_today += 1;
                st.reviewed_pr_keys.push(pr_key.to_string());
                if st.reviewed_pr_keys.len() > 200 {
                    let drain_n = st.reviewed_pr_keys.len() - 200;
                    st.reviewed_pr_keys.drain(0..drain_n);
                }
                claimed = true;
            }
            let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
            json!({
                "owner_id": AUTONOMY_OWNER,
                "doc_slug": AUTONOMY_SLUG,
                "title": "Autonomous Guardian Budget & Guardrails",
                "doc_kind": "config",
                "body_markdown": body,
                "updated_by_agent": "COO",
                "updated_at": now,
            })
        },
    )
    .await?;

    Ok(claimed)
}

async fn try_claim_papercut_slot(
    db: &LastDbClient,
    credit_mode: &str,
    claim_key: &str,
    allow_reclaim: bool,
    can_dispatch_now: bool,
) -> Result<Option<bool>, LastDbError> {
    if credit_mode == "lean" {
        return Ok(None);
    }
    let now = now_rfc3339();
    let mut dispatch_worker: Option<bool> = None;

    db.upsert_with(
        SCHEMA_AGENT_DOC,
        AUTONOMY_OWNER,
        Some(AUTONOMY_SLUG),
        |existing| {
            dispatch_worker = None;
            let mut st = parse_autonomy_doc(
                existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
            );
            let run_now = st.auto_dispatch_workers && can_dispatch_now;
            let cost = if run_now { 1 } else { 0 };
            let already_claimed = st.triaged_papercuts.iter().any(|s| s == claim_key);
            if st.autonomy_enabled
                && st.auto_triage_papercuts
                && (allow_reclaim || !already_claimed)
                && (st.daily_llm_cap == 0 || st.calls_today + cost <= st.daily_llm_cap)
            {
                st.calls_today += cost;
                if !already_claimed {
                    st.triaged_papercuts.push(claim_key.to_string());
                    if st.triaged_papercuts.len() > 200 {
                        let drain_n = st.triaged_papercuts.len() - 200;
                        st.triaged_papercuts.drain(0..drain_n);
                    }
                }
                dispatch_worker = Some(run_now);
            }
            let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
            json!({
                "owner_id": AUTONOMY_OWNER,
                "doc_slug": AUTONOMY_SLUG,
                "title": "Autonomous Guardian Budget & Guardrails",
                "doc_kind": "config",
                "body_markdown": body,
                "updated_by_agent": "COO",
                "updated_at": now,
            })
        },
    )
    .await?;

    Ok(dispatch_worker)
}

/// Removes a reopened/regressed papercut slug from `triaged_papercuts` so autonomous intake can
/// re-dispatch a fresh remediation pass without getting skipped as already triaged.
pub async fn evict_triaged_papercut(db: &LastDbClient, slug: &str) {
    let trimmed = slug.trim();
    if trimmed.is_empty() {
        return;
    }
    let now = now_rfc3339();
    let _ = db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            AUTONOMY_OWNER,
            Some(AUTONOMY_SLUG),
            |existing| {
                let mut st = parse_autonomy_doc(
                    existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                );
                st.triaged_papercuts.retain(|s| s != trimmed);
                let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": AUTONOMY_OWNER,
                    "doc_slug": AUTONOMY_SLUG,
                    "title": "Autonomous Guardian Budget & Guardrails",
                    "doc_kind": "config",
                    "body_markdown": body,
                    "updated_by_agent": "COO",
                    "updated_at": now,
                })
            },
        )
        .await;
}

fn is_bot_pr(pr: &RepoPrItem) -> bool {
    let b = pr.branch.to_ascii_lowercase();
    b.starts_with("dependabot/") || b.starts_with("renovate/")
}

/// Inspect at most 1 unreviewed non-draft, non-bot open PR across the Guardian's owned repos per cycle.
pub async fn run_guardian_autonomous_pr_review(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repo_prs: &[(String, Vec<RepoPrItem>)],
) -> Option<String> {
    if sup.is_managed_agent(guardian_id).await.unwrap_or(true) {
        return None;
    }
    let credit_mode = read_credit_mode(&sup.db).await;
    if credit_mode == "lean" {
        return None;
    }
    let st = read_autonomy_state(&sup.db).await;
    if !st.autonomy_enabled
        || !st.auto_review_prs
        || (st.daily_llm_cap > 0 && st.calls_today >= st.daily_llm_cap)
    {
        return None;
    }

    for (repo, prs) in repo_prs {
        for pr in prs {
            if pr.is_draft || is_bot_pr(pr) {
                continue;
            }
            let rev_token = if !pr.head_sha.is_empty() && !pr.base_sha.is_empty() {
                format!("{}:{}", pr.head_sha, pr.base_sha)
            } else {
                pr.updated_at.clone()
            };
            let pr_key = format!("{}#{}@{}", repo, pr.number, rev_token);
            if st.reviewed_pr_keys.iter().any(|k| k == &pr_key) {
                continue;
            }

            // Atomically reserve 1 budget slot + mark pr_key
            let Ok(true) = try_claim_pr_review_slot(&sup.db, &credit_mode, &pr_key).await else {
                return None;
            };

            let Some(snap) = probe_github_pr_diff(repo, pr.number).await else {
                return None;
            };
            if snap.head_sha.is_empty() || snap.base_sha.is_empty() {
                continue;
            }
            let pr_key = format!("{}#{}@{}:{}", repo, pr.number, snap.head_sha, snap.base_sha);

            // Deterministic contract pre-scan (0 tokens)
            let mut det_flags: Vec<String> = Vec::new();
            for f in &snap.files {
                let lf = f.to_ascii_lowercase();
                if lf.starts_with("tests/")
                    || lf.ends_with("_test.rs")
                    || lf.contains(".test.")
                    || lf.contains(".spec.")
                {
                    det_flags.push(format!(
                        "prohibited test file `{}` (`contract-proof-by-signal`)",
                        f
                    ));
                }
                if lf.ends_with(".log") {
                    det_flags.push(format!(
                        "raw `.log` artifact `{}` (`contract-ci-and-evidence`)",
                        f
                    ));
                }
            }
            if snap.diff_excerpt.contains("/api/query") || snap.diff_excerpt.contains("/api/list") {
                det_flags
                    .push("diff references retired `/api/query` or `/api/list` route".to_string());
            }
            if snap.diff_excerpt.contains("/v1/x/alternate-keys") {
                det_flags.push("diff references retired `/v1/x/alternate-keys` sidecar route (mark a schema field in `field_keys` instead)".to_string());
            }

            let ci_line = if !snap.failed_checks.is_empty() {
                format!(
                    "FAILED ({}) · {} green · {} pending",
                    snap.failed_checks.join(", "),
                    snap.green_checks,
                    snap.pending_checks
                )
            } else if snap.pending_checks > 0 {
                format!(
                    "PENDING ({} pending · {} green)",
                    snap.pending_checks, snap.green_checks
                )
            } else {
                format!("GREEN ({} checks passed)", snap.green_checks)
            };

            let det_line = if det_flags.is_empty() {
                "None — clean on deterministic contract checks.".to_string()
            } else {
                det_flags.join("; ")
            };

            let prompt = format!(
                "You are `{}` in LastCorp auditing open GitHub PR `{}#{}`.\n\
                 Start your first line with EXACTLY `VERDICT: READY` or `VERDICT: ATTENTION`.\n\
                 When you choose `VERDICT: ATTENTION`, your second line MUST explicitly tag the reason as EXACTLY ONE of:\n\
                 - `ACTIONABLE_DEFECT: <1-2 sentence exact bug or contract violation in file:line>` (ONLY when the diff contains a concrete code, build, or architectural contract defect requiring a code fix)\n\
                 - `WAITING_ON_CI` (when the code/contracts look sound and the PR is merely waiting on pending CI checks)\n\
                 Never emit `ACTIONABLE_DEFECT:` for pending CI or speculative nitpicks.\n\
                 Follow with 3 concise technical bullets: (1) what the PR changes, (2) correctness / edge-case risks, (3) architectural contract & CI status.\n\n\
                 PR: {}#{} — {}\n\
                 BRANCH: {}\n\
                 CI STATUS: {}\n\
                 DETERMINISTIC CONTRACT FLAGS: {}\n\
                 CHANGED FILES ({}): {}\n\
                 PR DESCRIPTION:\n{}\n\n\
                 DIFF EXCERPT:\n{}",
                guardian_id,
                repo,
                pr.number,
                repo,
                pr.number,
                snap.title,
                snap.branch,
                ci_line,
                det_line,
                snap.files.len(),
                snap.files.join(", "),
                snap.body,
                snap.diff_excerpt
            );

            let Ok(route_res) = sup
                .router
                .dispatch(guardian_id, "fast", &prompt, 55_000)
                .await
            else {
                return None;
            };
            let reply = route_res.reply.trim().to_string();
            let route_tag = format!(
                "{}/{}",
                route_res.selected_provider, route_res.selected_model
            );
            let needs_attention = reply.to_ascii_uppercase().starts_with("VERDICT: ATTENTION")
                || !snap.failed_checks.is_empty()
                || !det_flags.is_empty();

            let now = now_rfc3339();
            let entry_md = format!(
                "### `{}#{}` — {} ({})\n- **Route**: `{}` · **CI**: {} · **Branch**: `{}`\n\n{}",
                repo, pr.number, snap.title, now, route_tag, ci_line, snap.branch, reply
            );

            // Prepend to Guardian's `pr-reviews` AgentDoc (retaining top 12 sections)
            let prev_doc = sup
                .db
                .read_one(SCHEMA_AGENT_DOC, guardian_id, Some("pr-reviews"))
                .await
                .ok()
                .flatten()
                .and_then(|r| {
                    r.record
                        .get("body_markdown")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_default();

            let mut sections: Vec<String> = vec![entry_md.clone()];
            for chunk in prev_doc
                .split("\n### `")
                .skip(if prev_doc.starts_with("### `") { 0 } else { 1 })
            {
                let clean = if chunk.starts_with("### `") {
                    chunk.to_string()
                } else {
                    format!("### `{}", chunk)
                };
                if !clean.trim().is_empty() && sections.len() < 12 {
                    sections.push(clean);
                }
            }
            let new_doc_body = sections.join("\n\n---\n\n");
            let _ = sup
                .db
                .upsert_with(SCHEMA_AGENT_DOC, guardian_id, Some("pr-reviews"), |_| {
                    json!({
                        "owner_id": guardian_id,
                        "doc_slug": "pr-reviews",
                        "title": format!("{} — Autonomous PR Reviews", guardian_id),
                        "doc_kind": "review",
                        "body_markdown": new_doc_body,
                        "updated_by_agent": guardian_id,
                        "updated_at": now,
                    })
                })
                .await;

            let verdict = if needs_attention {
                "attention"
            } else {
                "approved"
            };
            let first_line = reply.lines().next().unwrap_or("VERDICT: REVIEWED");
            let summary = format!(
                "Reviewed `{}#{}` ({}) via `{}` -> {} (CI: {})",
                repo, pr.number, snap.title, route_tag, first_line, ci_line
            );

            let Some(current) = probe_github_pr_diff(repo, pr.number).await else {
                return Some(format!(
                    "Review of `{}#{}` was not stamped because the inspected revision could not be re-read",
                    repo, pr.number
                ));
            };
            if current.head_sha != snap.head_sha || current.base_sha != snap.base_sha {
                return Some(format!(
                    "Review of `{}#{}` was not stamped because its inspected head/base changed",
                    repo, pr.number
                ));
            }

            let _ = sup
                .log_ledger(
                    guardian_id,
                    "PR_AUTONOMOUS_REVIEW",
                    &format!("{}#{}", repo, pr.number),
                    verdict,
                    &summary,
                    json!({
                        "repo": repo,
                        "pr_number": pr.number,
                        "title": snap.title,
                        "inspected_head_sha": snap.head_sha,
                        "inspected_base_sha": snap.base_sha,
                        "ci": ci_line,
                        "route": route_tag,
                        "review": reply,
                    }),
                )
                .await;

            if needs_attention {
                let _ = sup
                    .post_message(
                        "CTO",
                        &format!("pr--{}--{}", repo.replace('/', "-"), pr.number),
                        guardian_id,
                        "CTO",
                        "escalation",
                        &format!("PR Attention: {}#{} ({})", repo, pr.number, snap.title),
                        &entry_md,
                        "unread",
                        "",
                    )
                    .await;
                if let Some(follow_note) = crate::review_actions::handle_pr_review_follow_through(
                    sup,
                    guardian_id,
                    repo,
                    pr,
                    &snap,
                    &reply,
                    &route_tag,
                )
                .await
                {
                    return Some(format!("{} · {}", summary, follow_note));
                }
            }

            return Some(summary);
        }
    }
    None
}

pub fn stable_papercut_item_id(slug: &str) -> String {
    let trimmed = slug.strip_prefix("papercut-").unwrap_or(slug);
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("-");
    // Deterministic 6-hex suffix from slug bytes so duplicates are impossible
    let mut hash: u32 = 2166136261;
    for b in slug.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    format!(
        "pc-{}-{:06x}",
        if clean.is_empty() { "defect" } else { &clean },
        hash & 0x00ff_ffff
    )
}

fn guardian_for_papercut(
    repo: &str,
    component: &str,
    states: Option<&[crate::lastdb::StoredRecord]>,
) -> String {
    crate::registry_catalog::resolve_guardian_from_states(repo, component, states)
}

pub fn extract_papercut_slug(
    summary: &str,
    item_id: &str,
    triaged_papercuts: &[String],
) -> Option<String> {
    crate::worker::extract_canonical_papercut_slug("", summary, "", item_id, triaged_papercuts)
}

/// Marker line stored in a papercut WorkItem summary: hash of the evidence the item was last
/// dispatched on. A paused/failed item is re-dispatched only when this key changes.
const EVIDENCE_KEY_PREFIX: &str = "EVIDENCE_KEY: ";
/// Line added to the brief when no failing command/environment can be extracted.
pub const ORIGINAL_SYMPTOM_UNKNOWN_LINE: &str = "ORIGINAL_SYMPTOM: unknown - worker must state the failing command and environment before editing";

fn scan_original_symptom(symptom: &str, sightings: &str) -> (Vec<String>, Vec<String>) {
    let mut commands: Vec<String> = Vec::new();
    let mut envs: Vec<String> = Vec::new();
    for raw in symptom.lines().chain(sightings.lines()) {
        let line = raw.trim().trim_start_matches(['-', '*', '>', ' ']).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        let clip = |t: &str| -> String { t.trim().chars().take(300).collect() };
        if ["env:", "environment:", "runtime:", "version:", "host:"]
            .iter()
            .any(|k| lower.starts_with(k))
        {
            if envs.len() < 2 {
                envs.push(clip(line));
            }
            continue;
        }
        let cmd = if let Some(rest) = line.strip_prefix("$ ") {
            Some(clip(rest))
        } else if let Some(k) = ["command:", "cmd:", "repro:", "run:", "workflow:", "steps:"]
            .iter()
            .find(|k| lower.starts_with(**k))
        {
            Some(clip(&line[k.len()..]))
        } else {
            line.split('`')
                .nth(1)
                .filter(|_| line.matches('`').count() >= 2)
                .map(clip)
        };
        if let Some(c) = cmd.filter(|c| !c.is_empty()) {
            if commands.len() < 3 && !commands.contains(&c) {
                commands.push(c);
            }
        }
    }
    (commands, envs)
}

/// First failing command/workflow found in a papercut's symptom or sightings, if any.
pub fn original_symptom_command(symptom: &str, sightings: &str) -> Option<String> {
    scan_original_symptom(symptom, sightings)
        .0
        .into_iter()
        .next()
}

/// Worker-brief block for a papercut-fix item: the `ORIGINAL SYMPTOM` (command + environment) when
/// extractable, otherwise the explicit `ORIGINAL_SYMPTOM: unknown` line, followed by the
/// requirement to re-run it after the change and report `QUALIFIED: <command> -> <result>`.
pub fn original_symptom_brief(symptom: &str, sightings: &str) -> String {
    let (cmds, envs) = scan_original_symptom(symptom, sightings);
    let mut out = if cmds.is_empty() {
        ORIGINAL_SYMPTOM_UNKNOWN_LINE.to_string()
    } else {
        let env = if envs.is_empty() {
            "not stated - worker must state it".to_string()
        } else {
            envs.join("; ")
        };
        format!(
            "ORIGINAL SYMPTOM:\n- failing command/workflow: {}\n- environment: {}",
            cmds.join(" | "),
            env
        )
    };
    out.push_str(
        "\nAfter the change, run that original command/path in the same environment and report `QUALIFIED: <command> -> <result>`. A merged PR alone leaves the papercut at `fixed`; only a successful re-run qualifies it as `verified`.",
    );
    out
}

/// Coarse failure class used in the evidence key (so a new kind of failure counts as new evidence).
pub fn failure_class(last_error: &str) -> &'static str {
    let l = last_error.to_ascii_lowercase();
    if l.is_empty() {
        "none"
    } else if l.contains("provider")
        || l.contains("rate limit")
        || l.contains("rate_limit")
        || l.contains("credits")
    {
        "provider"
    } else if l.contains("checkout") || l.contains("worktree") || l.contains("git ") {
        "repo"
    } else if l.contains("ci") && (l.contains("fail") || l.contains("check")) {
        "ci"
    } else {
        "other"
    }
}

/// Evidence key: FNV-1a hash of latest-sighting marker + runtime version + failure class.
pub fn papercut_evidence_key(
    latest_sighting: &str,
    runtime_version: &str,
    failure_class: &str,
) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in latest_sighting
        .bytes()
        .chain([0u8])
        .chain(runtime_version.bytes())
        .chain([0u8])
        .chain(failure_class.bytes())
    {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Evidence key for a live papercut detail under the current runtime.
pub fn papercut_detail_evidence_key(
    detail: &crate::probes::PapercutDetail,
    failure_class: &str,
) -> String {
    papercut_evidence_key(
        &format!("{}#{}", detail.updated_at, detail.seen_count),
        env!("CARGO_PKG_VERSION"),
        failure_class,
    )
}

/// Reads the `EVIDENCE_KEY:` marker out of a WorkItem summary.
pub fn evidence_key_from_summary(summary: &str) -> Option<String> {
    summary
        .lines()
        .find_map(|l| l.trim().strip_prefix(EVIDENCE_KEY_PREFIX))
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

/// Returns `summary` with exactly one `EVIDENCE_KEY:` marker line set to `key`.
pub fn with_evidence_key(summary: &str, key: &str) -> String {
    let mut kept: Vec<&str> = summary
        .lines()
        .filter(|l| !l.trim().starts_with(EVIDENCE_KEY_PREFIX))
        .collect();
    let marker = format!("{EVIDENCE_KEY_PREFIX}{key}");
    kept.push(&marker);
    kept.join("\n")
}

/// Status written when a papercut WorkItem is retired because its repo or component is paused.
/// `completed` is finished (`work_index::is_finished`). `retired` is not, so the item would
/// stay on the open index and be rewritten on every reconciliation.
const RETIRED_PAPERCUT_WORK_STATUS: &str = "completed";

/// Worker-run note for a retired papercut, matching `retire_work_items_by_pattern`.
fn papercut_retirement_evidence(actor: &str, reason: &str) -> String {
    format!("[retired by {}] {}", actor, reason)
}

/// Reconciles open/stalled `pc-*` `WorkItem`s against the live `papercut` app so items whose
/// underlying defect was already fixed, verified, duplicated, or marked wontfix upstream
/// automatically transition to `completed` instead of stalling in `needs_attention`.
pub async fn reconcile_papercut_work_items(sup: &CompanySupervisor) -> Vec<String> {
    let mut resolved_ids =
        crate::human_gates::reconcile_human_gates_and_recovered_workflows(sup, false).await;
    let (_, upstream_resolved_ids) =
        crate::worker::reconcile_orphaned_and_upstream_resolved_work_with_report(sup).await;
    for id in upstream_resolved_ids {
        if !resolved_ids.contains(&id) {
            resolved_ids.push(id);
        }
    }
    let Ok(open_items) = crate::work_index::open_items(&sup.db).await else {
        return resolved_ids;
    };
    let st = read_autonomy_state(&sup.db).await;

    for wi in open_items {
        if crate::agent_tools::is_managed_work(&wi.record) {
            continue;
        }
        let item_id = wi
            .record
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or(&wi.key.hash)
            .to_string();
        if !item_id.starts_with("pc-") {
            continue;
        }
        let status = wi
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status == "executing" || sup.workers.is_running(&item_id).await {
            continue;
        }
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
        let Some(slug) = crate::worker::extract_canonical_papercut_slug(
            title,
            summary,
            signal,
            &item_id,
            &st.triaged_papercuts,
        ) else {
            continue;
        };
        let Some(detail) = probe_papercut_detail(&slug).await else {
            continue;
        };
        let wi_domain = wi
            .record
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status != "pr_open"
            && (crate::failure_intake::is_retired_or_paused_repo_or_component(
                wi_domain,
                &detail.component,
            ) || crate::failure_intake::is_retired_or_paused_repo_or_component(
                &detail.repo,
                &detail.component,
            ))
        {
            let now = now_rfc3339();
            let owner = wi
                .record
                .get("owner_agent")
                .and_then(Value::as_str)
                .unwrap_or("AppEcosystemGuardian");
            let reason = "repo or component is retired or paused";
            let evidence = papercut_retirement_evidence(owner, reason);
            let _ = sup
                .db
                .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                    let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                    r["work_status"] = json!(RETIRED_PAPERCUT_WORK_STATUS);
                    r["updated_at"] = json!(now);
                    r
                })
                .await;
            let _ = sup
                .db
                .upsert_with(SCHEMA_WORKER_RUN, &item_id, None, |cur| {
                    let mut r = cur
                        .map(|c| c.record.clone())
                        .unwrap_or_else(|| json!({ "item_id": item_id }));
                    r["exec_stage"] = json!("verified");
                    r["last_error"] = json!("");
                    r["signal_output"] = json!(papercut_retirement_evidence(owner, reason));
                    r["updated_at"] = json!(now);
                    r
                })
                .await;
            let _ = sup
                .log_ledger(
                    owner,
                    "WORK_RETIRED_LOW_ROI",
                    &item_id,
                    "ok",
                    &evidence,
                    json!({
                        "item_id": item_id,
                        "papercut_slug": slug,
                        "reason": reason,
                    }),
                )
                .await;
            resolved_ids.push(item_id);
            continue;
        }
        let pc_state = detail.state.trim().to_ascii_lowercase();
        if status == "pr_open"
            || !matches!(
                pc_state.as_str(),
                "fixed" | "verified" | "duplicate" | "wontfix" | "retired"
            )
        {
            continue;
        }

        let now = now_rfc3339();
        let owner = wi
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .unwrap_or("AppEcosystemGuardian")
            .to_string();
        let credit = if !detail.fixed_by.is_empty() {
            format!(" · fixed_by `{}`", detail.fixed_by)
        } else if !detail.verified_by.is_empty() {
            format!(" · verified_by `{}`", detail.verified_by)
        } else {
            String::new()
        };
        let note = format!(
            "Reconciled with `papercut`: `{}` is already `{}`{}",
            slug, pc_state, credit
        );

        let _ = sup
            .db
            .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("completed");
                r["updated_at"] = json!(now);
                r
            })
            .await;

        let _ = sup
            .db
            .upsert_with(SCHEMA_WORKER_RUN, &item_id, None, |cur| {
                let mut r = cur
                    .map(|c| c.record.clone())
                    .unwrap_or_else(|| json!({ "item_id": item_id }));
                r["exec_stage"] = json!("verified");
                r["last_error"] = json!("");
                r["signal_output"] = json!(note);
                r["updated_at"] = json!(now);
                r
            })
            .await;

        let _ = sup
            .log_ledger(
                &owner,
                "PAPERCUT_RECONCILED_COMPLETE",
                &item_id,
                "approved",
                &note,
                json!({
                    "item_id": item_id,
                    "papercut_slug": slug,
                    "papercut_state": pc_state,
                    "fixed_by": detail.fixed_by,
                }),
            )
            .await;

        resolved_ids.push(item_id);
    }

    // Completed WorkerRun claims are retained as source evidence only. An old
    // "already fixed upstream" string cannot close a current open/reopened
    // papercut: it has no authority over that record's newer sightings/revision.

    resolved_ids
}

/// Guardian & CEO Self-Sufficiency Guard:
/// Detects when timer-driven `recursive_self_improve` is running without any open `lastcorp`
/// papercut or dogfood issue (or has accumulated >= 2 unshipped `rsi-*` items), automatically
/// turns `recursive_self_improve=false`, and retires orphaned synthetic `rsi-*` items so
/// autonomous LLM capacity stays focused on real product defects and open PRs.
pub async fn evaluate_guardian_self_sufficiency(
    sup: &CompanySupervisor,
    actor_id: &str,
) -> Option<String> {
    let st = read_autonomy_state(&sup.db).await;
    let Ok(open_work) = crate::work_index::open_items(&sup.db).await else {
        return None;
    };

    let open_rsi_ids: Vec<String> = open_work
        .iter()
        .filter_map(|w| {
            let iid = crate::work_index::item_id(w);
            let status = w
                .record
                .get("work_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if iid.starts_with("rsi-") && status != "pr_open" && status != "executing" {
                Some(iid.to_string())
            } else {
                None
            }
        })
        .collect();

    if !st.recursive_self_improve && open_rsi_ids.is_empty() {
        return None;
    }

    let open_lastcorp_pcs = count_open_lastcorp_papercuts().await;
    let dogfood_keys = [(SCHEMA_AGENT_STATE, "LastCorpDogfooder", None)];
    let dogfood_healthy = sup
        .db
        .read_keys(&dogfood_keys)
        .await
        .ok()
        .and_then(|mut v| v.pop().flatten())
        .and_then(|r| {
            r.record
                .get("health_signal")
                .and_then(Value::as_str)
                .map(|s| s == "healthy")
        })
        .unwrap_or(true);

    let no_live_defect = open_lastcorp_pcs == 0 && dogfood_healthy;
    let queue_bloated = open_rsi_ids.len() >= 2;
    if !no_live_defect && !queue_bloated {
        return None;
    }

    let mut actions = Vec::new();
    if st.recursive_self_improve {
        let _ = update_autonomy_state(
            sup,
            AutonomyUpdateReq {
                recursive_self_improve: Some(false),
                ..Default::default()
            },
        )
        .await;
        actions.push(
            "paused `recursive_self_improve=false` (0 open lastcorp papercuts, dogfood healthy)"
                .to_string(),
        );
    }

    if !open_rsi_ids.is_empty() {
        let retired = retire_work_items_by_pattern(
            sup,
            "rsi-*",
            "Auto-retired by Guardian self-sufficiency guard: low-ROI synthetic self-improve backlog; signal-driven mode active",
            actor_id,
        )
        .await;
        if !retired.is_empty() {
            actions.push(format!(
                "retired {} synthetic `rsi-*` item(s)",
                retired.len()
            ));
        }
    }

    if actions.is_empty() {
        return None;
    }

    let summary = format!("Self-regulated `{}`: {}", actor_id, actions.join("; "));
    let _ = sup
        .log_ledger(
            actor_id,
            "GUARDIAN_SELF_REGULATED",
            "SYSTEM/autonomy-state",
            "ok",
            &summary,
            json!({
                "actor": actor_id,
                "open_lastcorp_papercuts": open_lastcorp_pcs,
                "dogfood_healthy": dogfood_healthy,
                "retired_rsi_count": open_rsi_ids.len(),
            }),
        )
        .await;
    Some(summary)
}

/// Retires open WorkItems matching an exact `item_id` or `<prefix>*` wildcard (skipping `pr_open`
/// items that already have an open GitHub PR).
pub async fn retire_work_items_by_pattern(
    sup: &CompanySupervisor,
    pattern: &str,
    reason: &str,
    actor: &str,
) -> Vec<String> {
    let Ok(open) = crate::work_index::open_items(&sup.db).await else {
        return Vec::new();
    };
    let pat = pattern.trim();
    let prefix = pat.strip_suffix('*');
    let now_iso = now_rfc3339();
    let mut retired = Vec::new();

    for w in open {
        if crate::agent_tools::is_managed_work(&w.record) {
            continue;
        }
        let iid = crate::work_index::item_id(&w).to_string();
        let status = w
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status == "pr_open" || sup.workers.is_running(&iid).await {
            continue;
        }
        let matches = match prefix {
            Some(pfx) => iid.starts_with(pfx),
            None => iid == pat,
        };
        if !matches {
            continue;
        }

        let _ = sup
            .db
            .upsert_with(SCHEMA_WORK_ITEM, &iid, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("completed");
                r["updated_at"] = json!(now_iso);
                r
            })
            .await;
        let _ = sup
            .db
            .upsert_with(SCHEMA_WORKER_RUN, &iid, None, |cur| {
                let mut r = cur
                    .map(|c| c.record.clone())
                    .unwrap_or_else(|| json!({ "item_id": iid }));
                r["exec_stage"] = json!("verified");
                r["last_error"] = json!("");
                r["signal_output"] = json!(format!("[retired by {}] {}", actor, reason));
                r["updated_at"] = json!(now_iso);
                r
            })
            .await;
        retired.push(iid);
    }

    if !retired.is_empty() {
        let _ = sup
            .log_ledger(
                actor,
                "WORK_RETIRED_LOW_ROI",
                pat,
                "ok",
                &format!(
                    "Retired {} low-ROI/obsolete work item(s) (`{}`): {}",
                    retired.len(),
                    pat,
                    reason
                ),
                json!({ "pattern": pat, "count": retired.len(), "reason": reason }),
            )
            .await;
    }
    retired
}

/// Pure, zero-read summary of Subsystem ROI & Per-Guardian Effectiveness so both CEO and Domain
/// Guardians can see when a loop or queue is spinning without real product yield.
pub fn summarize_subsystem_effectiveness(
    open_items: &[crate::lastdb::StoredRecord],
    aut_state: &AutonomyState,
) -> String {
    let mut by_owner: std::collections::BTreeMap<String, (usize, usize, usize)> =
        std::collections::BTreeMap::new();
    let mut rsi_open = 0usize;
    for w in open_items {
        let iid = crate::work_index::item_id(w);
        if iid.starts_with("rsi-") {
            rsi_open += 1;
        }
        let owner = w
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .unwrap_or("unassigned")
            .to_string();
        let st = w
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let entry = by_owner.entry(owner).or_insert((0, 0, 0));
        entry.0 += 1;
        if st == "pr_open" {
            entry.1 += 1;
        } else if st == "needs_attention" {
            entry.2 += 1;
        }
    }

    let mut lines = vec![format!(
        "- Global Switches: `autonomy_enabled={}` · `auto_dispatch_workers={}` · `auto_triage_papercuts={}` · `auto_review_prs={}` · `recursive_self_improve={}` (interval={}m) · `calls_today={}` (cap={})",
        aut_state.autonomy_enabled,
        aut_state.auto_dispatch_workers,
        aut_state.auto_triage_papercuts,
        aut_state.auto_review_prs,
        aut_state.recursive_self_improve,
        aut_state.self_improve_interval_mins,
        aut_state.calls_today,
        aut_state.daily_llm_cap
    )];
    if aut_state.recursive_self_improve || rsi_open > 0 {
        lines.push(format!(
            "- ⚠️ Self-Improve ROI Check: `recursive_self_improve={}` with `{}` open `rsi-*` item(s). Timer-driven self-improvement should stay `false` unless an actual `lastcorp` defect/papercut is open; use `[[TUNE_AUTONOMY: recursive_self_improve=false | reason=...]]` and `[[RETIRE_WORK: id=rsi-* | reason=...]]` if noisy.",
            aut_state.recursive_self_improve, rsi_open
        ));
    }
    for (owner, (open, prs, stalled)) in by_owner {
        lines.push(format!(
            "- `{}` workload: `{}` open (`{}` open PRs, `{}` needs_attention)",
            owner, open, prs, stalled
        ));
    }
    lines.join("\n")
}

fn is_recoverable_worker_error(last_error: &str, signal_output: &str) -> bool {
    if signal_output.contains("[auto-retry-2]") || signal_output.contains("[transient-retry-2]") {
        return false;
    }
    if crate::worker::is_transient_provider_pause_error(last_error) {
        return false;
    }
    let lower = last_error.to_ascii_lowercase();
    // Permanent repository / local hook / branch-reference errors never heal by re-running the
    // exact same command; keep them parked in `needs_attention` until the repo or hook changes.
    if lower.contains("invalid reference:")
        || lower.contains("not a git repository")
        || lower.contains("no such file or directory")
        || lower.contains("permission denied")
    {
        return false;
    }
    if lower.contains("providers failed")
        || lower.contains("out of credits")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("local repository checkout not found")
        || lower.contains("portal wt start failed")
        || lower.contains("git worktree add failed")
    {
        return true;
    }
    // Allow one fresh retry on `without modifying any files` so the upgraded ALREADY_FIXED-aware
    // worker can inspect `origin/main` cleanly and either close as resolved upstream or apply the fix.
    if lower.contains("without modifying any files") && !signal_output.contains("[auto-retry-1]") {
        return true;
    }
    false
}

async fn untriaged_open_p2_slugs(triaged: &[String]) -> Vec<String> {
    probe_open_p2_papercuts(8)
        .await
        .into_iter()
        .filter(|slug| !triaged.iter().any(|s| s == slug))
        .collect()
}

fn retain_intake_slugs(slugs: &mut Vec<String>) {
    slugs.retain(|slug| !crate::failure_intake::is_retired_or_paused_repo_or_component("", slug));
}

/// `None` is no WorkItem. `Some(None)` is a WorkItem with no status.
/// `completed` and `verified` still need a pass (regression re-dispatch).
/// Every other status is already executing, waiting on a merge, or otherwise in flight.
fn high_sev_slot_is_in_flight(slot: Option<Option<&str>>) -> bool {
    match slot {
        None => false,
        Some(Some("completed" | "verified")) => false,
        Some(_) => true,
    }
}

/// True when every open P0/P1 already has an in-flight WorkItem, so this cycle should
/// intake an untriaged P2 instead of returning without new work.
fn p2_fallback_for_in_flight_high_sev(slots: &[Option<Option<&str>>]) -> bool {
    !slots.is_empty() && slots.iter().copied().all(high_sev_slot_is_in_flight)
}

fn high_sev_intake_slots(
    existing: &[Option<crate::lastdb::StoredRecord>],
) -> Vec<Option<Option<&str>>> {
    existing
        .iter()
        .map(|rec| {
            rec.as_ref()
                .map(|rec| rec.record.get("work_status").and_then(Value::as_str))
        })
        .collect()
}

async fn load_papercut_intake_candidates(
    db: &LastDbClient,
    slug_pool: &[String],
) -> Result<
    (
        Vec<(String, String)>,
        Vec<Option<crate::lastdb::StoredRecord>>,
    ),
    LastDbError,
> {
    let candidates: Vec<(String, String)> = slug_pool
        .iter()
        .map(|slug| (slug.clone(), stable_papercut_item_id(slug)))
        .collect();
    let keys: Vec<(&str, &str, Option<&str>)> = candidates
        .iter()
        .map(|(_, id)| (SCHEMA_WORK_ITEM, id.as_str(), None))
        .collect();
    let existing = db.read_keys(&keys).await?;
    Ok((candidates, existing))
}

/// Autonomous P0/P1 Papercut Intake: pulls 1 untriaged open P0/P1 papercut per cycle within the daily LLM cap,
/// routes it to the accountable Domain Guardian, runs CEO LLM Scope + CTO Contract Gate (and optionally dispatches
/// the worktree coding worker when `auto_dispatch_workers` is enabled).
///
/// `cycle_probe` is the papercuts probe the calling Guardian cycle already ran; `None` probes
/// (through the in-process cache).
pub async fn run_autonomous_papercut_intake(
    sup: &CompanySupervisor,
    cycle_probe: Option<&crate::probes::PapercutSignal>,
) -> Option<String> {
    let _ = reconcile_papercut_work_items(sup).await;
    let credit_mode = read_credit_mode(&sup.db).await;
    if credit_mode == "lean" {
        return None;
    }
    let st = read_autonomy_state(&sup.db).await;
    let min_cost = if st.auto_dispatch_workers { 1 } else { 0 };
    if !st.autonomy_enabled
        || !st.auto_triage_papercuts
        || (st.daily_llm_cap > 0 && st.calls_today + min_cost > st.daily_llm_cap)
    {
        return None;
    }

    let pc_sig = match cycle_probe {
        Some(sig) => sig.clone(),
        None => probe_papercuts().await,
    };
    // Prefer an open P0/P1 that still needs a WorkItem, including a reopened regression
    // whose item already completed or was verified. Sort upstream root-cause repos
    // ahead of downstream consumer repos so shared-cloud root causes always enter first.
    let mut sorted_high_sev: Vec<&str> = pc_sig
        .high_sev_items
        .iter()
        .map(String::as_str)
        .filter(|line| {
            let comp = line.split('\t').nth(3).unwrap_or("");
            !crate::failure_intake::is_retired_or_paused_repo_or_component("", comp)
        })
        .collect();
    sorted_high_sev
        .sort_by_key(|line| crate::incident_cluster::papercut_line_or_slug_triage_rank(line));
    let mut slug_pool: Vec<String> = sorted_high_sev
        .into_iter()
        .filter_map(|line| line.split_whitespace().next())
        .map(String::from)
        .collect();
    let quota_pressure = sup.router.is_under_quota_pressure().await;
    let had_open_p0_p1 = !slug_pool.is_empty();
    if !had_open_p0_p1 && !quota_pressure {
        slug_pool = untriaged_open_p2_slugs(&st.triaged_papercuts).await;
        slug_pool.sort_by_key(|s| crate::incident_cluster::papercut_line_or_slug_triage_rank(s));
    }
    retain_intake_slugs(&mut slug_pool);
    if slug_pool.is_empty() {
        return None;
    }

    let Ok((mut candidates, mut existing)) =
        load_papercut_intake_candidates(&sup.db, &slug_pool).await
    else {
        return None;
    };
    if had_open_p0_p1
        && !quota_pressure
        && p2_fallback_for_in_flight_high_sev(&high_sev_intake_slots(&existing))
    {
        slug_pool = untriaged_open_p2_slugs(&st.triaged_papercuts).await;
        slug_pool.sort_by_key(|s| crate::incident_cluster::papercut_line_or_slug_triage_rank(s));
        retain_intake_slugs(&mut slug_pool);
        if slug_pool.is_empty() {
            return None;
        }
        let Ok((next_candidates, next_existing)) =
            load_papercut_intake_candidates(&sup.db, &slug_pool).await
        else {
            return None;
        };
        candidates = next_candidates;
        existing = next_existing;
    }

    for ((slug, base_item_id), existing) in candidates.iter().zip(existing) {
        let slug = slug.as_str();
        let was_completed_before = existing.as_ref().is_some_and(|rec| {
            matches!(
                rec.record.get("work_status").and_then(Value::as_str),
                Some("completed" | "verified")
            )
        });
        if existing.is_some() && !was_completed_before {
            continue;
        }

        let Some(detail) = probe_papercut_detail(slug).await else {
            continue;
        };
        if !detail.state.trim().eq_ignore_ascii_case("open")
            && !detail.state.trim().eq_ignore_ascii_case("partial")
        {
            continue;
        }
        if crate::failure_intake::is_retired_or_paused_repo_or_component(
            &detail.repo,
            &detail.component,
        ) {
            continue;
        }
        let target_repo = crate::registry_catalog::normalize_repo_ref(&detail.repo)
            .unwrap_or_else(|| detail.repo.trim().to_string());
        if target_repo.is_empty() || !target_repo.contains('/') {
            continue;
        }

        let (item_id, claim_key, allow_reclaim) = if was_completed_before {
            let reg_gen = detail.seen_count.max(2);
            let reg_id = format!("{}-r{}", base_item_id, reg_gen);
            let reg_keys = [(SCHEMA_WORK_ITEM, reg_id.as_str(), None)];
            if sup
                .db
                .read_keys(&reg_keys)
                .await
                .ok()
                .and_then(|mut v| v.pop().flatten())
                .is_some()
            {
                continue;
            }
            (reg_id, format!("{}#r{}", slug, reg_gen), false)
        } else {
            (base_item_id.clone(), slug.to_string(), true)
        };

        let states = sup
            .db
            .read_all_in_schema(crate::schemas::SCHEMA_AGENT_STATE)
            .await
            .ok();
        let owner = guardian_for_papercut(&target_repo, &detail.component, states.as_deref());
        let validation_signal = format!(
            "CI prerequisite: gh run list -R {} --branch main --limit 10; original-symptom qualification for `{}` remains pending until its exact command, environment, installed/source version and actual result are recorded",
            target_repo, slug
        );

        let summary = format!(
            "Auto-ingested `{}` (`{}` · component `{}`). Symptom: {}{}",
            detail.severity.to_uppercase(),
            slug,
            detail.component,
            detail.symptom,
            if detail.sightings.is_empty() {
                String::new()
            } else {
                format!(
                    "\n\nLatest Sighting:\n{}",
                    detail
                        .sightings
                        .lines()
                        .take(6)
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            }
        );
        let summary = format!(
            "{}\n\n{}",
            summary,
            original_symptom_brief(&detail.symptom, &detail.sightings)
        );
        let summary = with_evidence_key(&summary, &papercut_detail_evidence_key(&detail, "intake"));
        let title = format!("[{}] {}", detail.severity.to_uppercase(), detail.title);

        let open_work = crate::work_index::open_items(&sup.db)
            .await
            .unwrap_or_default();
        let now_s = now_epoch_secs();
        let regression_prefix = format!("{}-r", base_item_id);
        if open_work.iter().any(|w| {
            let id = w
                .record
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or(&w.key.hash);
            let st = w
                .record
                .get("work_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            (id == base_item_id.as_str() || id.starts_with(&regression_prefix))
                && !matches!(st, "completed" | "verified" | "retired" | "rejected")
        }) {
            // An open or paused item already exists for this slug: never create a duplicate.
            continue;
        }
        let deferred_upstream = crate::incident_cluster::should_defer_downstream_cloud_symptom(
            &target_repo,
            &title,
            &summary,
            &open_work,
            now_s,
        )
        .or_else(|| {
            crate::incident_cluster::should_defer_for_open_high_sev_papercuts(
                &target_repo,
                &title,
                &summary,
                &pc_sig.high_sev_items,
                now_s,
            )
        });
        let can_dispatch_now = if deferred_upstream.is_some() {
            false
        } else {
            crate::incident_cluster::can_dispatch_domain_now(sup, &target_repo, &open_work, &title)
                .await
        };

        let Ok(Some(run_worker)) = try_claim_papercut_slot(
            &sup.db,
            &credit_mode,
            &claim_key,
            allow_reclaim,
            can_dispatch_now,
        )
        .await
        else {
            return None;
        };

        let now = now_rfc3339();
        let record = json!({
            "item_id": item_id,
            "title": title,
            "work_kind": "papercut_fix",
            "owner_agent": owner,
            "requested_by": "AppEcosystemGuardian",
            "work_status": "cto_review",
            "domain": target_repo,
            "summary": summary,
            "validation_signal": validation_signal,
            "cto_verdict": "pending",
            "cto_notes": "Autonomous P0/P1 papercut intake queued for CEO scope & CTO contract gate.",
            "created_at": now,
            "updated_at": now,
        });

        if sup
            .db
            .create_record(SCHEMA_WORK_ITEM, &item_id, None, record.clone())
            .await
            .is_err()
        {
            return None;
        }

        if let Some((ref upstream_id, ref sig)) = deferred_upstream {
            crate::incident_cluster::log_incident_cluster_deferred_once(
                sup,
                &owner,
                &item_id,
                &target_repo,
                upstream_id,
                sig,
            )
            .await;
        }

        let queue_note = if let Some((ref upstream_id, ref sig)) = deferred_upstream {
            format!(" · deferred behind `{}` (`{}`)", upstream_id, sig)
        } else if !can_dispatch_now {
            " · queued in `active` (repo single-flight / PR cap)".to_string()
        } else {
            String::new()
        };
        let msg = format!(
            "Auto-triaged `{}` ({}) -> `{}` in `{}` (auto_dispatch={}{})",
            slug, detail.severity, owner, target_repo, run_worker, queue_note
        );
        let _ = sup
            .log_ledger(
                "AppEcosystemGuardian",
                "PAPERCUT_AUTO_TRIAGED",
                &item_id,
                "attention",
                &msg,
                json!({
                    "papercut_slug": slug,
                    "item_id": item_id,
                    "owner_agent": owner,
                    "repo": target_repo,
                    "auto_dispatch_workers": run_worker,
                    "can_dispatch_now": can_dispatch_now,
                    "deferred_upstream": deferred_upstream.as_ref().map(|(u, s)| json!({ "upstream_item_id": u, "signature": s })),
                }),
            )
            .await;

        sup.workers
            .kick_off_background(sup.clone(), item_id, run_worker)
            .await;

        return Some(msg);
    }

    None
}

/// Run one immediate bounded autonomous pass (reconcile closed papercuts + 1 P0/P1 papercut intake + up to 1 unreviewed PR review).
pub async fn run_manual_autonomy_pass(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let reconciled = reconcile_papercut_work_items(sup).await;
    let papercut_action = run_autonomous_papercut_intake(sup, None).await;

    let mut pr_action: Option<String> = None;
    let states = sup.db.read_all_in_schema(SCHEMA_AGENT_STATE).await?;
    let mut guardian_repos: Vec<(String, Vec<String>)> = Vec::new();
    let mut all_concrete_repos: Vec<String> = Vec::new();
    for st in &states {
        let aid = st
            .record
            .get("agent_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let tier = st.record.get("tier").and_then(|v| v.as_str()).unwrap_or("");
        if tier != "guardian" {
            continue;
        }
        let repos: Vec<String> = st
            .record
            .get("owned_repos_json")
            .and_then(|v| v.as_str())
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|r| !r.contains('*') && r.contains('/'))
            .collect();
        for r in &repos {
            if !all_concrete_repos.contains(r) {
                all_concrete_repos.push(r.clone());
            }
        }
        guardian_repos.push((aid.to_string(), repos));
    }
    let batched_prs = probe_github_prs_batched(&all_concrete_repos).await;
    for (aid, repos) in guardian_repos {
        let mut pairs = Vec::new();
        for r in repos {
            if let Some(prs) = batched_prs.get(&r).filter(|prs| !prs.is_empty()) {
                pairs.push((r, prs.clone()));
            }
        }
        if !pairs.is_empty() {
            if let Some(rev_msg) = run_guardian_autonomous_pr_review(sup, &aid, &pairs).await {
                pr_action = Some(rev_msg);
                break;
            }
        }
    }

    let updated = read_autonomy_state(&sup.db).await;
    Ok(json!({
        "reconciled_items": reconciled,
        "papercut_action": papercut_action,
        "pr_review_action": pr_action,
        "autonomy": updated,
    }))
}

/// 24/7 Queued Approved Work Dispatcher:
/// When `auto_dispatch_workers` is ON, Guardians automatically pick up approved `active` work items
/// (and bounded-retry transient `needs_attention` failures once provider credits or repo checkouts recover)
/// in their domain and drive Stage 3 (`Worktree Worker`) -> Stage 4 (`gh pr create --auto --squash`) unattended!
pub async fn run_autonomous_approved_work_dispatcher(
    sup: &CompanySupervisor,
    guardian_id: &str,
) -> Option<String> {
    if sup.is_managed_agent(guardian_id).await.unwrap_or(true) {
        return None;
    }
    let _ = crate::worker::reconcile_orphaned_and_upstream_resolved_work(sup).await;
    let credit_mode = read_credit_mode(&sup.db).await;
    if credit_mode == "lean" {
        return None;
    }
    let st = read_autonomy_state(&sup.db).await;
    if !st.autonomy_enabled
        || !st.auto_dispatch_workers
        || (st.daily_llm_cap > 0 && st.calls_today + 1 > st.daily_llm_cap)
    {
        return None;
    }
    let now_s = now_epoch_secs();
    if st.last_external_dispatch_epoch > 0 && now_s < st.last_external_dispatch_epoch + 180 {
        return None;
    }

    let Ok(all_work) = crate::work_index::open_items(&sup.db).await else {
        return None;
    };

    let mut my_candidates: Vec<&crate::lastdb::StoredRecord> = all_work
        .iter()
        .filter(|w| {
            !crate::agent_tools::is_managed_work(&w.record)
                && w.record.get("owner_agent").and_then(Value::as_str) == Some(guardian_id)
        })
        .collect();
    // Sort upstream root-cause repos ahead of downstream consumer repos,
    // fresh `active` items ahead of `needs_attention` retries, and FIFO (`created_at`) within each tier.
    my_candidates.sort_by(|a, b| {
        let dom_a = a.record.get("domain").and_then(Value::as_str).unwrap_or("");
        let dom_b = b.record.get("domain").and_then(Value::as_str).unwrap_or("");
        let st_a = a
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let st_b = b
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let retry_a = u8::from(st_a != "active");
        let retry_b = u8::from(st_b != "active");
        let ca = a
            .record
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cb = b
            .record
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("");
        crate::incident_cluster::repo_triage_priority(dom_a)
            .cmp(&crate::incident_cluster::repo_triage_priority(dom_b))
            .then_with(|| retry_a.cmp(&retry_b))
            .then_with(|| ca.cmp(cb))
    });
    let my_candidate_ids: Vec<&str> = my_candidates
        .iter()
        .copied()
        .map(crate::work_index::item_id)
        .collect();
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &my_candidate_ids)
        .await
        .unwrap_or_default();

    for w in my_candidates {
        let work_status = w
            .record
            .get("work_status")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cto_verdict = w
            .record
            .get("cto_verdict")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if cto_verdict != "approved" && !(work_status == "active" && cto_verdict != "rejected") {
            continue;
        }
        let item_id = w
            .record
            .get("item_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&w.key.hash)
            .to_string();

        let mut retry_stamp: Option<String> = None;
        let mut new_evidence_key: Option<String> = None;
        if work_status == "active" {
            // Ready once cloud incident clustering and per-repo single-flight queue clear
        } else if matches!(work_status, "agent_paused" | "needs_attention") {
            let updated_secs = w
                .record
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_secs)
                .unwrap_or(0);
            if now_s.saturating_sub(updated_secs) < 300 {
                continue;
            }
            let run_rec = runs_by_id.get(&item_id).map(|r| &r.record);
            let last_err = run_rec
                .and_then(|r| r.get("last_error"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let sig_out = run_rec
                .and_then(|r| r.get("signal_output"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !is_recoverable_worker_error(last_err, sig_out) {
                continue;
            }
            if item_id.starts_with("pc-") {
                let item_summary = w
                    .record
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(slug) =
                    extract_papercut_slug(item_summary, &item_id, &st.triaged_papercuts)
                {
                    if let Some(d) = probe_papercut_detail(&slug).await {
                        let key = papercut_detail_evidence_key(&d, failure_class(last_err));
                        if evidence_key_from_summary(item_summary).as_deref() == Some(key.as_str())
                        {
                            // Same evidence as the last dispatch: stay paused.
                            continue;
                        }
                        new_evidence_key = Some(key);
                    }
                }
            }
            let next_tag = if sig_out.contains("[auto-retry-1]") {
                "[auto-retry-2]"
            } else {
                "[auto-retry-1]"
            };
            retry_stamp = Some(format!("{} {}", next_tag, sig_out).trim().to_string());
        } else {
            continue;
        }

        let domain = w
            .record
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if domain.is_empty()
            || (is_last_corp_domain(domain)
                && !item_id.starts_with("pc-")
                && !item_id.starts_with("ns-"))
        {
            continue;
        }
        let title = w.record.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let summary = w
            .record
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if let Some((upstream_id, sig)) =
            crate::incident_cluster::should_defer_downstream_cloud_symptom(
                domain, title, summary, &all_work, now_s,
            )
        {
            crate::incident_cluster::log_incident_cluster_deferred_once(
                sup,
                guardian_id,
                &item_id,
                domain,
                &upstream_id,
                &sig,
            )
            .await;
            continue;
        }

        if crate::rollout_chains::check_item_dependencies_ready(sup, summary, &all_work)
            .await
            .is_err()
        {
            continue;
        }

        if !crate::incident_cluster::can_dispatch_domain_now(sup, domain, &all_work, title).await {
            continue;
        }

        if crate::worker::auto_complete_if_papercut_resolved(sup, &w.record).await {
            continue;
        }

        // Atomically claim the 3-minute external dispatch slot
        let now_iso = now_rfc3339();
        let mut claimed = false;
        let _ = sup
            .db
            .upsert_with(
                SCHEMA_AGENT_DOC,
                AUTONOMY_OWNER,
                Some(AUTONOMY_SLUG),
                |existing| {
                    claimed = false;
                    let mut cur = parse_autonomy_doc(
                        existing
                            .and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                    );
                    let time_ok = cur.last_external_dispatch_epoch == 0
                        || now_s >= cur.last_external_dispatch_epoch + 180;
                    let cap_ok = cur.daily_llm_cap == 0 || cur.calls_today + 1 <= cur.daily_llm_cap;
                    if cur.autonomy_enabled && cur.auto_dispatch_workers && time_ok && cap_ok {
                        cur.last_external_dispatch_epoch = now_s;
                        cur.calls_today += 1;
                        claimed = true;
                    }
                    let body =
                        serde_json::to_string_pretty(&cur).unwrap_or_else(|_| "{}".to_string());
                    json!({
                        "owner_id": AUTONOMY_OWNER,
                        "doc_slug": AUTONOMY_SLUG,
                        "title": "Autonomous Guardian Budget & Guardrails",
                        "doc_kind": "config",
                        "body_markdown": body,
                        "updated_by_agent": guardian_id,
                        "updated_at": now_iso,
                    })
                },
            )
            .await;

        if !claimed {
            return None;
        }

        let _ = sup
            .db
            .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("executing");
                r["updated_at"] = json!(now_iso);
                if let Some(key) = new_evidence_key.as_deref() {
                    let cur_summary = r.get("summary").and_then(Value::as_str).unwrap_or("");
                    r["summary"] = json!(with_evidence_key(cur_summary, key));
                }
                r
            })
            .await;

        if let Some(stamp) = retry_stamp {
            let _ = sup
                .db
                .upsert_with(SCHEMA_WORKER_RUN, &item_id, None, |cur| {
                    let mut r = cur
                        .map(|c| c.record.clone())
                        .unwrap_or_else(|| json!({ "item_id": item_id }));
                    r["exec_stage"] = json!("queued");
                    r["last_error"] = json!("");
                    r["signal_output"] = json!(stamp);
                    r["updated_at"] = json!(now_iso);
                    r
                })
                .await;
        }

        sup.workers
            .kick_off_background(sup.clone(), item_id.clone(), true)
            .await;
        return Some(item_id);
    }

    None
}

pub async fn record_self_improve_ship(db: &LastDbClient, commit_sha: &str, title: &str) {
    let now = now_rfc3339();
    let now_s = now_epoch_secs();
    let _ = db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            AUTONOMY_OWNER,
            Some(AUTONOMY_SLUG),
            |existing| {
                let mut st = parse_autonomy_doc(
                    existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                );
                st.self_improve_ships += 1;
                st.last_self_improve_epoch = now_s;
                st.last_self_improve_at = now.clone();
                st.last_shipped_commit = commit_sha.to_string();
                st.last_shipped_title = title.to_string();
                let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": AUTONOMY_OWNER,
                    "doc_slug": AUTONOMY_SLUG,
                    "title": "Autonomous Guardian Budget & Guardrails",
                    "doc_kind": "config",
                    "body_markdown": body,
                    "updated_by_agent": "LastCorpGuardian",
                    "updated_at": now,
                })
            },
        )
        .await;
}

pub async fn current_repo_head_commit() -> String {
    static HEAD_COMMIT_CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, String)>>,
    > = std::sync::OnceLock::new();
    const HEAD_COMMIT_TTL: Duration = Duration::from_secs(30);

    let cache = HEAD_COMMIT_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_at, ref val)) = *guard {
            if cached_at.elapsed() < HEAD_COMMIT_TTL {
                return val.clone();
            }
        }
    }

    let repo_dir = crate::config_env::app_source_root();
    let mut cmd = Command::new("/usr/bin/git");
    cmd.arg("-C")
        .arg(&repo_dir)
        .args(["log", "-1", "--format=%h · %s"]);
    cmd.kill_on_drop(true);
    if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_millis(2000), cmd.output()).await {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some((std::time::Instant::now(), s.clone()));
            }
            return s;
        }
    }
    String::new()
}

async fn recent_self_git_log() -> String {
    let repo_dir = crate::config_env::app_source_root();
    let mut cmd = Command::new("/usr/bin/git");
    cmd.arg("-C")
        .arg(&repo_dir)
        .args(["log", "-n", "16", "--oneline"]);
    cmd.kill_on_drop(true);
    if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_millis(3000), cmd.output()).await {
        return String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    String::new()
}

fn is_last_corp_domain(domain: &str) -> bool {
    let d = domain.trim().to_ascii_lowercase();
    d == "lastcorp"
        || d == "last-corp"
        || d == "last-corp-rust"
        || d == "lastcorporation"
        || d.ends_with("/lastcorp")
        || d.ends_with("/last-corp")
        || d.ends_with("/last-corp-rust")
}

/// CEO-driven Recursive Self-Improvement Loop:
/// Inspects `last-corp-rust`'s own git log, past work items, Founder goals, and module structure,
/// then scopes one surgical UI or capability upgrade and dispatches `LastCorpGuardian` end-to-end!
pub async fn run_ceo_recursive_self_improvement(
    sup: &CompanySupervisor,
    force_now: bool,
) -> Result<Option<Value>, LastDbError> {
    let credit_mode = read_credit_mode(&sup.db).await;
    if !force_now && credit_mode == "lean" {
        return Ok(None);
    }
    if !force_now
        && evaluate_guardian_self_sufficiency(sup, "LastCorpGuardian")
            .await
            .is_some()
    {
        return Ok(None);
    }

    let st = read_autonomy_state(&sup.db).await;
    if !force_now && (!st.autonomy_enabled || !st.recursive_self_improve) {
        return Ok(None);
    }
    if !force_now && st.daily_llm_cap > 0 && st.calls_today + 4 > st.daily_llm_cap {
        return Ok(None);
    }

    let now_s = now_epoch_secs();
    let interval_secs = (st.self_improve_interval_mins.max(2) as u64) * 60;
    if !force_now
        && st.last_self_improve_epoch > 0
        && now_s < st.last_self_improve_epoch + interval_secs
    {
        return Ok(None);
    }

    // Single-flight check: never run two self-modifications on `last-corp-rust` concurrently!
    // Open items decide the single-flight check; the newest finished items add prior titles
    // for the ideation prompt.
    let _ = crate::worker::reconcile_orphaned_and_upstream_resolved_work(sup).await;
    let open_work = crate::work_index::open_items(&sup.db).await?;
    let mut prior_self_titles: Vec<String> = Vec::new();
    for w in &open_work {
        let dom = w
            .record
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !is_last_corp_domain(dom) {
            continue;
        }
        let wid = w
            .record
            .get("item_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&w.key.hash);
        let status = w
            .record
            .get("work_status")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let title = w.record.get("title").and_then(|v| v.as_str()).unwrap_or("");
        prior_self_titles.push(format!("- [{}] {}", status, title));

        if matches!(status, "proposed" | "cto_review" | "executing" | "pr_open")
            || sup.workers.is_running(wid).await
        {
            return Ok(None);
        }
    }
    for w in crate::work_index::done_items(&sup.db, Some(SELF_IMPROVE_PRIOR_DONE)).await? {
        let dom = w
            .record
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !is_last_corp_domain(dom) {
            continue;
        }
        let status = w
            .record
            .get("work_status")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let title = w.record.get("title").and_then(|v| v.as_str()).unwrap_or("");
        prior_self_titles.push(format!("- [{}] {}", status, title));
    }

    // Atomically claim the RSI window + 4 LLM calls (CEO Ideation + CEO Brief + CTO Gate + LastCorpGuardian Worker)
    let now_iso = now_rfc3339();
    let mut claimed = false;
    sup.db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            AUTONOMY_OWNER,
            Some(AUTONOMY_SLUG),
            |existing| {
                claimed = false;
                let mut cur = parse_autonomy_doc(
                    existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                );
                let time_ok = force_now
                    || cur.last_self_improve_epoch == 0
                    || now_s >= cur.last_self_improve_epoch + interval_secs;
                let cap_ok =
                    force_now || cur.daily_llm_cap == 0 || cur.calls_today + 4 <= cur.daily_llm_cap;
                if time_ok
                    && cap_ok
                    && (force_now || (cur.autonomy_enabled && cur.recursive_self_improve))
                {
                    cur.last_self_improve_epoch = now_s;
                    cur.last_self_improve_at = now_iso.clone();
                    cur.calls_today += 4;
                    claimed = true;
                }
                let body = serde_json::to_string_pretty(&cur).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": AUTONOMY_OWNER,
                    "doc_slug": AUTONOMY_SLUG,
                    "title": "Autonomous Guardian Budget & Guardrails",
                    "doc_kind": "config",
                    "body_markdown": body,
                    "updated_by_agent": "CEO",
                    "updated_at": now_iso,
                })
            },
        )
        .await?;

    if !claimed {
        return Ok(None);
    }

    let git_log = recent_self_git_log().await;
    let ceo_goals = sup
        .db
        .read_one(SCHEMA_AGENT_DOC, "CEO", Some("goals"))
        .await
        .ok()
        .flatten()
        .and_then(|r| {
            r.record
                .get("body_markdown")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_default();
    let lcg_goals = sup
        .db
        .read_one(SCHEMA_AGENT_DOC, "LastCorpGuardian", Some("goals"))
        .await
        .ok()
        .flatten()
        .and_then(|r| {
            r.record
                .get("body_markdown")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_default();
    let latest_dogfood = sup
        .db
        .read_one(SCHEMA_AGENT_DOC, "LastCorpDogfooder", Some("dogfood-log"))
        .await
        .ok()
        .flatten()
        .and_then(|r| {
            r.record
                .get("body_markdown")
                .and_then(|v| v.as_str())
                .map(|s| s.chars().take(1200).collect::<String>())
        })
        .unwrap_or_default();

    let next_track = if st.self_improve_ships % 2 == 0 {
        "Backend Rust intelligence & reliability in `src/*.rs` (e.g. sharper Guardian PR review accuracy, faster papercut root-cause scoping, better CEO/CTO peer consultation context in `src/company.rs`, CLI subcommand polish in `src/main.rs`, or cleaner Diagnostics JSON telemetry in `src/router.rs` / `src/shipped.rs` — WITHOUT touching the primary UI layout)"
    } else {
        "Diagnostics-only or backend operational capability in `src/*.rs` (and ONLY inside `#diagnostics-backdrop` if `src/ui.html` is touched at all — NEVER add buttons, filter bars, chips, badges, or summary strips to `.sidebar`, `.agent-header`, `#stage-agent`, `#stage-shipped`, or `#stage-digest`!)"
    };

    let ideation_prompt = format!(
        "You are the CEO of The Last Corporation (`last-corp-rust`) driving RECURSIVE SELF-IMPROVEMENT.\n\
         Propose ONE high-value, surgical, self-contained improvement for `LastCorpGuardian` to build and ship right now.\n\n\
         RECOMMENDED FOCUS FOR ITERATION #{}: {}\n\n\
         ARCHITECTURE SUMMARY OF `last-corp-rust`:\n\
         - `src/ui.html`: Minimal Grokbot-style Agent-First workspace (~1,200 lines). Left `.sidebar` lists teammates (avatar + name + 3-word live status ONLY); `#stage-agent` shows Conversation, Work, and Docs & Inbox; `#diagnostics-backdrop` (`⌘D`) tucks away Router, ActionLedger, Contracts, and Dogfooder.\n\
         - `src/web.rs`: Axum REST routes (`/`, `/api/overview`, `/api/shipped`, `/api/changes`, `/api/agents/*`, `/api/work/*`, `/api/router/*`, `/api/autonomy/*`).\n\
         - `src/company.rs`, `src/autonomy.rs`, `src/router.rs`, `src/worker.rs`, `src/probes.rs`, `src/main.rs`.\n\n\
         RECENT GIT COMMITS (DO NOT REPEAT THESE):\n{}\n\n\
         PRIOR `last-corp` WORK ITEMS (DO NOT DUPLICATE):\n{}\n\n\
         FOUNDER GOALS (`CEO/goals` & `LastCorpGuardian/goals`):\n{}\n{}\n\n\
         LATEST HEADLESS DOGFOODER UX LOG (`LastCorpDogfooder/dogfood-log`):\n{}\n\n\
         STRICT CONSTRAINTS:\n\
         1. NO TESTS (`cargo test`, `#[test]`, `tests/` are strictly forbidden; Stage 4 verifies via `node --check` on `src/ui.html` + `cargo build`).\n\
         2. LOCKED MINIMAL GROKBOT UI SURFACE: Founder locked the Agent-First UI against feature bloat! NEVER add new buttons, pills, chips, filter bars, matrices, or banners into `.sidebar`, `.teammate-btn`, `.agent-header`, `#stage-agent`, `#stage-shipped`, or `#stage-digest`, and keep `src/ui.html` under 3,800 lines total. Focus improvements on backend Rust intelligence (`src/company.rs`, `src/probes.rs`, `src/worker.rs`, `src/shipped.rs`, `src/main.rs`), or strictly inside `#diagnostics-backdrop` if surfacing operator plumbing.\n\
         3. Keep the scope crisp (~20-90 lines changed) so the coding worker completes cleanly in one pass with zero regressions.\n\
         4. Do NOT modify `src/schemas.rs` field lists on existing LastDB schemas.\n\
         5. LASTDB READS: last-corp keeps no copy of LastDB records and memoizes no LastDB reads (LastDB's warm set is the only cache). Read by key (`read_one`, `read_keys` for several keys in one call) or by range (`read_range`/`read_range_page`, `read_range_pages` for several pages in one call) and filter the result on the client. Never re-read a whole schema per request, poll or loop iteration when a key or range read would do, never read one record per call in a loop, and never add per-tab LastDB polling (the UI learns about changes only from `/api/changes` page versions). WorkItems: read them only through `crate::work_index` (`open_items`, `owner_open_items` for one owner, `done_items` with a limit, newest first; `all_items` only for a page that lists every item) or by key, and WorkerRuns by key with `work_index::worker_runs_for` for the items you hold; never read the whole WorkItem or WorkerRun schema. Do not edit `src/lastdb.rs`, `src/change_watch.rs`, `src/read_gate.rs` or `src/work_index.rs`, and do not raise `lastdb-read-allowlist.txt`. Stage 4 rejects a change that breaks this.\n\
         6. Respond in EXACTLY these 4 labeled lines (no markdown fences):\n\
         FOCUS: <ui_ux or capability>\n\
         TITLE: <imperative title under 70 chars>\n\
         SIGNAL: cargo build + node --check green and <concrete observable UI/API behavior>\n\
         SCOPE: <2-4 sentences naming exact files, functions/DOM elements to add or refine, and preserving input-focus / theme compatibility>",
        st.self_improve_ships + 1,
        next_track,
        git_log,
        if prior_self_titles.is_empty() {
            "- None yet".to_string()
        } else {
            prior_self_titles.join("\n")
        },
        ceo_goals,
        lcg_goals,
        if latest_dogfood.is_empty() {
            "(no dogfood log yet)"
        } else {
            &latest_dogfood
        }
    );

    let route_res = match sup
        .router
        .dispatch("CEO", "normal", &ideation_prompt, 75_000)
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };

    let mut title = String::new();
    let mut signal = String::new();
    let mut scope_lines: Vec<String> = Vec::new();
    let mut in_scope = false;

    for raw_line in route_res.reply.lines() {
        let line = raw_line.trim().trim_start_matches('-').trim();
        if let Some(rest) = line.strip_prefix("TITLE:") {
            title = rest.trim().trim_matches('`').trim_matches('"').to_string();
            in_scope = false;
        } else if let Some(rest) = line.strip_prefix("SIGNAL:") {
            signal = rest.trim().to_string();
            in_scope = false;
        } else if let Some(rest) = line.strip_prefix("SCOPE:") {
            scope_lines.push(rest.trim().to_string());
            in_scope = true;
        } else if line.starts_with("FOCUS:") {
            in_scope = false;
        } else if in_scope && !line.is_empty() {
            scope_lines.push(line.to_string());
        }
    }

    if title.is_empty() {
        title = "Improve Guardian domain probe signal clarity in backend telemetry".to_string();
    }
    if signal.len() < 8 || signal.to_ascii_lowercase().contains("test") {
        signal = "cargo build + node --check green and verified live UI render on /".to_string();
    }
    let summary = if scope_lines.is_empty() {
        route_res.reply.trim().to_string()
    } else {
        scope_lines.join(" ")
    };

    let slug_part: String = title
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("-");
    let short = &Uuid::new_v4().to_string()[..6];
    let item_id = format!(
        "rsi-{}-{}",
        if slug_part.is_empty() {
            "upgrade"
        } else {
            &slug_part
        },
        short
    );
    let now = now_rfc3339();
    let route_tag = format!(
        "{}/{}",
        route_res.selected_provider, route_res.selected_model
    );

    let record = json!({
        "item_id": item_id,
        "title": format!("[Self-Improve #{}] {}", st.self_improve_ships + 1, title),
        "work_kind": "self_improvement",
        "owner_agent": "LastCorpGuardian",
        "requested_by": "CEO",
        "work_status": "cto_review",
        "domain": "last-corp",
        "summary": summary,
        "validation_signal": signal,
        "cto_verdict": "pending",
        "cto_notes": format!("CEO recursive self-improvement proposal via `{}`", route_tag),
        "created_at": now,
        "updated_at": now,
    });

    sup.db
        .create_record(SCHEMA_WORK_ITEM, &item_id, None, record.clone())
        .await?;

    let _ = sup
        .log_ledger(
            "CEO",
            "SELF_IMPROVEMENT_INITIATED",
            &item_id,
            "approved",
            &format!(
                "CEO (`{}`) initiated Recursive Self-Improvement #{}: '{}' -> `LastCorpGuardian`",
                route_tag,
                st.self_improve_ships + 1,
                title
            ),
            json!({
                "item_id": item_id,
                "iteration": st.self_improve_ships + 1,
                "title": title,
                "scope": summary,
                "route": route_tag,
            }),
        )
        .await;

    sup.workers
        .kick_off_background(sup.clone(), item_id, true)
        .await;

    Ok(Some(record))
}
