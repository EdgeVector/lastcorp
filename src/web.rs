use crate::change_watch::{PageSpec, ReadCtx, READ_CTX};
use crate::company::{
    default_guardian_spec_for_domain, guardian_attention_score, guardian_heartbeat_is_overdue,
    guardian_pr_merge_readiness, guardian_pr_review_state_totals, work_attention_reasons,
    work_item_is_active, work_item_is_blocked, work_item_needs_attention, CompanySupervisor,
    HireSpec, NewWorkRequest, GUARDIAN_HEARTBEAT_OVERDUE_CADENCES,
    GUARDIAN_PR_REVIEW_RESPONSE_WINDOW_SECS,
};
use crate::lastdb::{LastDbError, StoredRecord};
use crate::router::{
    provider_health_state, recommend_healthiest_provider, summarize_latency_budget_breaches,
    summarize_provider_aggregates, summarize_provider_dependents,
    summarize_provider_fallback_coverage_gaps, summarize_provider_health,
    summarize_provider_sla_breaches, summarize_provider_telemetry,
    summarize_recent_failover_decisions, summarize_route_callers, summarize_router_availability,
    summarize_router_caller_impact, summarize_router_traffic, summarize_stale_provider_telemetry,
    with_provider_fallback_readiness, ProviderHealthSummary, RouteCallerSummary,
};
use crate::schemas::*;
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs, today_ymd};
use crate::worker::current_stage_duration;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Json},
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const EMBEDDED_UI_HTML: &str = include_str!("ui.html");
const EMBEDDED_UI_FEATURES_CSS: &str = include_str!("ui_features.css");
const EMBEDDED_UI_FEATURES_JS: &str = include_str!("ui_features.js");
/// The overview's version also moves this often (server-computed ages, GitHub PR state).
const OVERVIEW_REFRESH_SECS: u64 = 30;
/// The shipped page's version also moves this often (local git commits).
const SHIPPED_REFRESH_SECS: u64 = 60;

/// Split a two-key `read_keys` result into the two per-key results.
fn split_two(
    res: Result<Vec<Option<StoredRecord>>, LastDbError>,
) -> (
    Result<Option<StoredRecord>, LastDbError>,
    Result<Option<StoredRecord>, LastDbError>,
) {
    match res {
        Ok(mut v) => {
            let second = v.pop().flatten();
            let first = v.pop().flatten();
            (Ok(first), Ok(second))
        }
        Err(e) => (Err(e.clone()), Err(e)),
    }
}

pub fn build_router(sup: CompanySupervisor) -> Router {
    Router::new()
        .route("/", get(serve_ui))
        .route("/ui-features.css", get(serve_ui_features_css))
        .route("/ui-features.js", get(serve_ui_features_js))
        .route("/api/overview", get(api_overview))
        .route("/api/roster", get(api_roster))
        .route("/api/shipped", get(api_shipped))
        .route("/api/changes", get(api_changes))
        .route(
            "/api/diagnostics/work-run-integrity",
            get(api_work_run_integrity),
        )
        .route(
            "/api/work/diagnostics/failure-concentrations",
            get(api_work_failure_concentrations),
        )
        .route("/api/agents/hire", post(api_hire_agent))
        .route("/api/agents/{id}", get(api_agent_detail))
        .route("/api/agents/{id}/chat", post(api_agent_chat))
        .route("/api/agents/{id}/chat/cancel", post(api_agent_chat_cancel))
        .route("/api/agents/{id}/wake", post(api_agent_wake))
        .route("/api/agents/{id}/toggle", post(api_agent_toggle))
        .route("/api/agents/{id}/docs", post(api_agent_upsert_doc))
        .route("/api/agents/{id}/loops", post(api_agent_loops_action))
        .route("/api/projects", get(api_projects))
        .route("/api/projects/{yard}/{slug}", get(api_project))
        .route("/api/projects/{yard}/{slug}/run", post(api_project_run))
        .route(
            "/api/projects/{yard}/{slug}/conflict",
            post(api_project_conflict),
        )
        .route("/api/work", post(api_create_work))
        .route("/api/work/{id}/action", post(api_work_action))
        .route("/api/work/{id}/retry", post(api_work_retry))
        .route("/api/work/{id}/dismiss", post(api_work_dismiss))
        .route("/api/digest/compile", post(api_compile_digest))
        .route("/api/config", post(api_update_config))
        .route("/api/router", get(api_router_state))
        .route("/api/router/probe", post(api_router_probe))
        .route("/api/router/order", post(api_router_order))
        .route(
            "/api/router/provider/{id}",
            post(api_router_provider_update),
        )
        .route("/api/router/dispatch", post(api_router_dispatch))
        .route("/api/kpis", get(api_get_kpis).post(api_update_kpis))
        .route(
            "/api/north-stars",
            get(api_list_north_stars).post(api_upsert_north_star),
        )
        .route("/api/north-stars/drive", post(api_drive_north_star))
        .route("/api/qualifications", get(api_list_qualifications))
        .route("/api/qualifications/run", post(api_run_qualifications))
        .route("/api/alerts", get(api_list_alerts))
        .route("/api/alerts/run", post(api_run_alerts))
        .route("/api/ecosystem-dogfood", get(api_get_ecosystem_dogfood))
        .route(
            "/api/ecosystem-dogfood/run",
            post(api_run_ecosystem_dogfood),
        )
        .route("/api/github-quota", get(api_get_github_quota))
        .route("/api/work/chain", post(api_create_work_chain))
        .route("/api/autonomy", post(api_update_autonomy))
        .route("/api/autonomy/tick", post(api_autonomy_tick))
        .route("/api/autonomy/self-improve", post(api_self_improve_now))
        .route("/api/war-room", get(api_get_war_room))
        .route("/api/war-room/discuss", post(api_war_room_discuss))
        .route(
            "/api/war-room/approve-plan",
            post(api_war_room_approve_plan),
        )
        .route("/api/decision-deck", get(api_get_decision_deck))
        .route("/api/decision-deck/act", post(api_decision_deck_act))
        .route("/api/company-floor", get(api_get_company_floor))
        .route("/api/spectator", get(api_list_spectator))
        .route("/api/spectator/{id}", get(api_inspect_spectator))
        .route("/api/spectator/{id}/nudge", post(api_nudge_spectator))
        .route("/api/project-readiness", get(api_get_project_readiness))
        .route(
            "/api/project-readiness/{slug}/promote",
            post(api_promote_project_readiness),
        )
        .route("/api/bakeoff", get(api_list_bakeoffs))
        .route("/api/bakeoff/start", post(api_start_bakeoff))
        .route("/api/bakeoff/{id}/pick", post(api_pick_bakeoff))
        .route("/api/scorecards", get(api_get_scorecards))
        .route("/api/chaos-dogfood", get(api_get_chaos_dogfood))
        .route("/api/chaos-dogfood/run", post(api_run_chaos_dogfood))
        .layer(axum::middleware::from_fn_with_state(
            sup.clone(),
            dashboard_read_ctx,
        ))
        .with_state(sup)
}

async fn serve_ui() -> Html<String> {
    if let Ok(explicit) = std::env::var("LASTCORP_UI_PATH") {
        if let Ok(disk_html) = tokio::fs::read_to_string(explicit.trim()).await {
            return Html(disk_html);
        }
    }
    let root_ui = crate::config_env::app_source_root().join("src/ui.html");
    if let Ok(disk_html) = tokio::fs::read_to_string(&root_ui).await {
        return Html(disk_html);
    }
    Html(EMBEDDED_UI_HTML.to_string())
}

async fn serve_ui_features_css() -> impl IntoResponse {
    let root_css = crate::config_env::app_source_root().join("src/ui_features.css");
    let body = match tokio::fs::read_to_string(&root_css).await {
        Ok(disk_css) => disk_css,
        Err(_) => EMBEDDED_UI_FEATURES_CSS.to_string(),
    };
    (
        [(axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8")],
        body,
    )
}

async fn serve_ui_features_js() -> impl IntoResponse {
    let root_js = crate::config_env::app_source_root().join("src/ui_features.js");
    let body = match tokio::fs::read_to_string(&root_js).await {
        Ok(disk_js) => disk_js,
        Err(_) => EMBEDDED_UI_FEATURES_JS.to_string(),
    };
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        body,
    )
}

async fn api_shipped(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::shipped::collect_shipped_report(&sup.db).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Serialize)]
struct WorkRunDiagnostic {
    item_id: String,
    owner_agent: String,
    exec_stage: Option<String>,
    cause: String,
    summary: String,
}

#[derive(Serialize)]
struct WorkRunIntegrityResponse {
    open_work_item_count: usize,
    current_worker_run_count: usize,
    missing_current_worker_run_count: usize,
    missing_current_worker_runs_by_owner: BTreeMap<String, Vec<String>>,
    failed_or_incomplete_run_count: usize,
    likely_root_causes: Vec<WorkRunDiagnostic>,
}

/// A recurring root cause across multiple failed or incomplete Work runs.
/// `root_cause` is whitespace- and case-normalized before grouping.
#[derive(Serialize)]
struct WorkFailureConcentration {
    root_cause: String,
    affected_work_ids: Vec<String>,
    run_count: usize,
}

#[derive(Serialize)]
struct WorkFailureConcentrationsResponse {
    failure_concentrations: Vec<WorkFailureConcentration>,
}

/// Read the bounded failed-run diagnostics once from the Work index and keyed
/// WorkerRun batch. Both diagnostics endpoints derive their projections from this.
async fn work_run_integrity_diagnostics(
    sup: &CompanySupervisor,
) -> Result<WorkRunIntegrityResponse, LastDbError> {
    let open_items = crate::work_index::open_items(&sup.db).await?;
    let work_ids: Vec<&str> = open_items.iter().map(crate::work_index::item_id).collect();
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &work_ids).await?;

    let now_secs = now_epoch_secs();
    let mut missing_by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut likely_causes = Vec::new();
    for item in &open_items {
        let item_id = crate::work_index::item_id(item);
        let owner_agent = item
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let run = runs_by_id.get(item_id);
        if run.is_none() {
            missing_by_owner
                .entry(owner_agent.clone())
                .or_default()
                .push(item_id.to_string());
        }
        let exec_stage = run
            .and_then(|r| r.record.get("exec_stage"))
            .and_then(Value::as_str);
        let last_error = run
            .and_then(|r| r.record.get("last_error"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_stalled = run
            .map(|r| {
                current_stage_duration(&item.record, &r.record, now_secs)
                    .get("overdue")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if let Some((cause, summary)) =
            crate::probes::work_run_root_cause(exec_stage, last_error, is_stalled)
        {
            likely_causes.push(WorkRunDiagnostic {
                item_id: item_id.to_string(),
                owner_agent,
                exec_stage: exec_stage.map(str::to_string),
                cause: cause.to_string(),
                summary,
            });
        }
    }

    let missing_current_runs = missing_by_owner.values().map(Vec::len).sum::<usize>();
    Ok(WorkRunIntegrityResponse {
        open_work_item_count: open_items.len(),
        current_worker_run_count: runs_by_id.len(),
        missing_current_worker_run_count: missing_current_runs,
        missing_current_worker_runs_by_owner: missing_by_owner,
        failed_or_incomplete_run_count: likely_causes.len(),
        likely_root_causes: likely_causes,
    })
}

/// Report open WorkItems that do not have their keyed current WorkerRun record.
async fn api_work_run_integrity(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match work_run_integrity_diagnostics(&sup).await {
        Ok(diagnostics) => Json(diagnostics).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

/// Report normalized root causes shared by multiple failed or incomplete Work runs.
async fn api_work_failure_concentrations(
    State(sup): State<CompanySupervisor>,
) -> impl IntoResponse {
    let diagnostics = match work_run_integrity_diagnostics(&sup).await {
        Ok(diagnostics) => diagnostics,
        Err(e) => return err_response(e).into_response(),
    };
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for diagnostic in diagnostics.likely_root_causes {
        let root_cause = normalize_ledger_pattern_part(&diagnostic.summary);
        groups
            .entry(root_cause)
            .or_default()
            .push(diagnostic.item_id);
    }

    let mut failure_concentrations: Vec<WorkFailureConcentration> = groups
        .into_iter()
        .filter_map(|(root_cause, mut affected_work_ids)| {
            if affected_work_ids.len() < 2 {
                return None;
            }
            affected_work_ids.sort();
            Some(WorkFailureConcentration {
                root_cause,
                run_count: affected_work_ids.len(),
                affected_work_ids,
            })
        })
        .collect();
    failure_concentrations.sort_by(|a, b| {
        b.run_count
            .cmp(&a.run_count)
            .then_with(|| a.root_cause.cmp(&b.root_cause))
    });

    Json(WorkFailureConcentrationsResponse {
        failure_concentrations,
    })
    .into_response()
}

fn err_response(err: LastDbError) -> (StatusCode, Json<Value>) {
    let code = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        code,
        Json(json!({
            "error": {
                "code": err.code,
                "message": err.message,
                "reason": err.reason,
            }
        })),
    )
}

async fn api_projects() -> impl IntoResponse {
    crate::project::list().await.map(Json).map_err(err_response)
}

async fn api_project(
    State(sup): State<CompanySupervisor>,
    Path((yard, slug)): Path<(String, String)>,
) -> impl IntoResponse {
    crate::project::show(&sup, &format!("{yard}/{slug}"))
        .await
        .map(Json)
        .map_err(err_response)
}

#[derive(Deserialize)]
struct ProjectRunRequest {
    action: crate::project::ProjectAction,
    #[serde(default)]
    brief: String,
}

async fn api_project_run(
    State(sup): State<CompanySupervisor>,
    Path((yard, slug)): Path<(String, String)>,
    Json(request): Json<ProjectRunRequest>,
) -> impl IntoResponse {
    crate::project::run(
        &sup,
        request.action,
        &format!("{yard}/{slug}"),
        &request.brief,
    )
    .await
    .map(Json)
    .map_err(err_response)
}

#[derive(Deserialize)]
struct ProjectConflictRequest {
    other_project: String,
    detail: String,
}

async fn api_project_conflict(
    State(sup): State<CompanySupervisor>,
    Path((yard, slug)): Path<(String, String)>,
    Json(request): Json<ProjectConflictRequest>,
) -> impl IntoResponse {
    crate::project::escalate(
        &sup,
        &format!("{yard}/{slug}"),
        &request.other_project,
        &request.detail,
    )
    .await
    .map(Json)
    .map_err(err_response)
}

#[derive(Deserialize)]
struct OverviewQuery {
    /// Read-only filter: when set, narrows each returned ledger page to entries
    /// linked to this WorkItem through `target_id` or the stored payload link.
    work_item_id: Option<String>,
    /// The opaque cursor returned as `ledger_next_cursor` by a prior overview page.
    ledger_cursor: Option<String>,
    /// Requested ActionLedger page size. The endpoint constrains this to a safe range.
    ledger_limit: Option<usize>,
}

const DEFAULT_LEDGER_PAGE_SIZE: usize = 45;
const MAX_LEDGER_PAGE_SIZE: usize = 100;
/// Keep the overview's finished Work history useful without turning its regular
/// refresh into an unbounded history read. The Work tabs split this same batch
/// into completed and rejected items locally.
const OVERVIEW_DONE_WORK_ITEM_LIMIT: usize = 45;
/// Keep the Digest useful at a glance while deriving it from the same bounded,
/// newest-first finished WorkItem range as the Work view.
const DIGEST_RECENT_REJECTION_LIMIT: usize = 6;
const MAX_LEDGER_CURSOR_BYTES: usize = 2048;
const MAX_RECURRING_FAILURE_PATTERNS: usize = 6;
/// A Guardian that has not recorded an ActionLedger event during one operating
/// day needs a visible Command follow-up. This is overview-only presentation
/// state; AgentState and ActionLedger remain unchanged.
const GUARDIAN_LEDGER_INACTIVITY_SECS: u64 = 24 * 60 * 60;
/// Founder approval should receive visible escalation after one operating day.
/// This is presentation-only and does not alter persisted autonomy records.
const AUTONOMY_APPROVAL_RESPONSE_WINDOW_SECS: u64 = 24 * 60 * 60;
/// An unowned-work ActionLedger escalation needs visible follow-up after one
/// operating day, matching the cadence already used for Guardian inactivity
/// and autonomy approval staleness above.
const UNOWNED_ESCALATION_OVERDUE_SECS: u64 = 24 * 60 * 60;

/// Keep the Command alert stable when ledger producers vary only by case or
/// surrounding whitespace. These are presentation-only aggregates; ledger
/// records remain untouched.
fn normalize_ledger_pattern_part(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn recurring_failure_patterns(ledger: &[Value]) -> Vec<Value> {
    let mut counts: HashMap<(String, String), u64> = HashMap::new();
    for entry in ledger {
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_default();
        if verdict != "rejected" && verdict != "error" {
            continue;
        }

        let actor = entry
            .get("actor_id")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_default();
        let action = entry
            .get("action_type")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_default();
        if actor.is_empty() || action.is_empty() {
            continue;
        }
        *counts.entry((actor, action)).or_insert(0) += 1;
    }

    let mut patterns: Vec<((String, String), u64)> =
        counts.into_iter().filter(|(_, count)| *count > 1).collect();
    patterns.sort_by(
        |((actor_a, action_a), count_a), ((actor_b, action_b), count_b)| {
            count_b
                .cmp(count_a)
                .then_with(|| actor_a.cmp(actor_b))
                .then_with(|| action_a.cmp(action_b))
        },
    );
    patterns
        .into_iter()
        .take(MAX_RECURRING_FAILURE_PATTERNS)
        .map(|((actor_pattern, action_pattern), count)| {
            json!({
                "actor_pattern": actor_pattern,
                "action_pattern": action_pattern,
                "count": count,
            })
        })
        .collect()
}

/// Attach the existing incident-cluster identity to each repeated failed event.
/// This is presentation-only: the cluster is derived from the bounded ledger
/// page and deliberately matches the Command UI's action/detail grouping.
fn add_ledger_failure_cluster_context(ledger: &mut [Value]) {
    // Keep the cluster's verdict split alongside its total. Both values come
    // from the bounded ledger page that this overview already read.
    let mut verdict_counts: HashMap<(String, String), BTreeMap<String, u64>> = HashMap::new();
    for entry in ledger.iter() {
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_default();
        if verdict != "rejected" && verdict != "error" {
            continue;
        }
        let action = entry
            .get("action_type")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_else(|| "unknown action".to_owned());
        let detail = entry
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| entry.get("target_id").and_then(Value::as_str))
            .map(normalize_ledger_pattern_part)
            .unwrap_or_else(|| "no detail recorded".to_owned());
        *verdict_counts
            .entry((action, detail))
            .or_default()
            .entry(verdict)
            .or_insert(0) += 1;
    }

    for entry in ledger.iter_mut() {
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_default();
        if verdict != "rejected" && verdict != "error" {
            continue;
        }
        let action = entry
            .get("action_type")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_else(|| "unknown action".to_owned());
        let detail = entry
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| entry.get("target_id").and_then(Value::as_str))
            .map(normalize_ledger_pattern_part)
            .unwrap_or_else(|| "no detail recorded".to_owned());
        let cluster_verdict_totals = verdict_counts
            .get(&(action.clone(), detail.clone()))
            .cloned()
            .unwrap_or_default();
        let count: u64 = cluster_verdict_totals.values().sum();
        if count > 1 {
            entry["related_cluster_id"] = json!(format!("{action}\u{0}{detail}"));
            entry["related_cluster_event_count"] = json!(count);
            entry["related_cluster_verdict_totals"] = json!(cluster_verdict_totals);
        }
    }
}

/// Compact, presentation-only ActionLedger counts for the Command matrix.
/// The overview already reads this bounded ledger page, so no schema or extra
/// database read is needed.
fn ledger_actor_verdict_counts(ledger: &[Value]) -> Vec<Value> {
    let mut counts: HashMap<(String, String), u64> = HashMap::new();
    for entry in ledger {
        let actor_id = entry
            .get("actor_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Unknown actor");
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "info".to_string());
        *counts.entry((actor_id.to_string(), verdict)).or_insert(0) += 1;
    }

    let mut rows: Vec<((String, String), u64)> = counts.into_iter().collect();
    rows.sort_by(
        |((actor_a, verdict_a), count_a), ((actor_b, verdict_b), count_b)| {
            actor_a
                .cmp(actor_b)
                .then_with(|| verdict_a.cmp(verdict_b))
                .then_with(|| count_b.cmp(count_a))
        },
    );
    rows.into_iter()
        .map(|((actor_id, verdict), count)| {
            json!({
                "actor_id": actor_id,
                "verdict": verdict,
                "count": count,
            })
        })
        .collect()
}

/// `attention` and `rejected` are the two documented ActionLedger verdicts
/// that signal unfinished follow-up; `ok`, `approved`, and `info` are closed.
fn is_actionable_ledger_verdict(verdict: &str) -> bool {
    matches!(
        normalize_ledger_pattern_part(verdict).as_str(),
        "attention" | "rejected"
    )
}

/// Recent approve/reject/escalate ActionLedger totals per Guardian actor, for
/// the Guardian card's verdict breakdown. `approved` maps to "approve",
/// `rejected` to "reject", and `attention` (the verdict that signals
/// unresolved follow-up) to "escalate". Derived from the same bounded ledger
/// page the overview already read; no extra read.
fn guardian_ledger_verdict_totals_by_actor(ledger: &[Value]) -> HashMap<String, (u64, u64, u64)> {
    let mut totals: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for entry in ledger {
        let Some(actor_id) = entry
            .get("actor_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_default();
        let (approve, reject, escalate) = totals.entry(actor_id.to_string()).or_default();
        match verdict.as_str() {
            "approved" => *approve += 1,
            "rejected" => *reject += 1,
            "attention" => *escalate += 1,
            _ => {}
        }
    }
    totals
}

/// Recent failed and total ActionLedger event counts per Guardian actor. Both
/// values come from the bounded ledger page already read by the overview, so
/// the Command roster gains a failure trend without another database read.
fn guardian_ledger_failure_totals_by_actor(ledger: &[Value]) -> HashMap<String, (u64, u64)> {
    let mut totals: HashMap<String, (u64, u64)> = HashMap::new();
    for entry in ledger {
        let Some(actor_id) = entry
            .get("actor_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .unwrap_or_default();
        let (failure_count, event_count) = totals.entry(actor_id.to_string()).or_default();
        *event_count += 1;
        if matches!(verdict.as_str(), "rejected" | "error") {
            *failure_count += 1;
        }
    }
    totals
}

/// Group actionable ActionLedger events that carry no linked WorkItem by
/// actor, so a Guardian whose follow-up work never got a WorkItem is still
/// visible in Command. Derived from the same bounded, already-filtered ledger
/// page the overview already read; no extra read.
fn unowned_actionable_ledger_counts_by_actor(ledger: &[Value]) -> HashMap<String, u64> {
    let mut counts: HashMap<String, u64> = HashMap::new();
    for entry in ledger {
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_actionable_ledger_verdict(verdict) {
            continue;
        }
        if entry
            .get("related_work_item_id")
            .and_then(Value::as_str)
            .is_some()
        {
            continue;
        }
        let Some(actor_id) = entry
            .get("actor_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        *counts.entry(actor_id.to_string()).or_insert(0) += 1;
    }
    counts
}

/// Count escalation-required ledger events whose linked WorkItem has no owner.
/// Both fields are presentation context already derived for the bounded ledger
/// page, so the Digest can surface this queue without another database read.
fn unowned_escalation_ledger_event_count(ledger: &[Value]) -> usize {
    ledger
        .iter()
        .filter(|entry| is_unowned_escalation_ledger_event(entry))
        .count()
}

/// Return whether this ledger event is an actionable escalation whose linked
/// WorkItem has no owner, the same test `unowned_escalation_ledger_event_count`
/// uses, kept separate so the age-bucket summary below can share it.
fn is_unowned_escalation_ledger_event(entry: &Value) -> bool {
    entry
        .get("verdict")
        .and_then(Value::as_str)
        .is_some_and(is_actionable_ledger_verdict)
        && entry.get("related_work_unowned").and_then(Value::as_bool) == Some(true)
}

/// Bucket unowned-escalation ledger events by age so the Ledger panel can show
/// how stale that queue is without another database read. Derived from the
/// same bounded ledger page `add_ledger_work_context` already annotated with
/// `related_work_unowned`.
fn unowned_escalation_ledger_age_summary(ledger: &[Value], now_secs: u64) -> Value {
    const HOUR_SECS: u64 = 60 * 60;
    let mut under_hour = 0_u64;
    let mut under_day = 0_u64;
    let mut overdue = 0_u64;
    let mut oldest_age_secs: Option<u64> = None;

    for entry in ledger {
        if !is_unowned_escalation_ledger_event(entry) {
            continue;
        }
        let Some(age_secs) = entry
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs)
            .map(|created_secs| now_secs.saturating_sub(created_secs))
        else {
            continue;
        };
        if age_secs >= UNOWNED_ESCALATION_OVERDUE_SECS {
            overdue += 1;
        } else if age_secs >= HOUR_SECS {
            under_day += 1;
        } else {
            under_hour += 1;
        }
        oldest_age_secs =
            Some(oldest_age_secs.map_or(age_secs, |oldest: u64| oldest.max(age_secs)));
    }

    json!({
        "under_hour": under_hour,
        "under_day": under_day,
        "overdue": overdue,
        "total": under_hour + under_day + overdue,
        "overdue_threshold_secs": UNOWNED_ESCALATION_OVERDUE_SECS,
        "oldest_age_secs": oldest_age_secs,
    })
}

/// Add a numeric companion to ActionLedger's RFC 3339 `created_at` field for
/// client-side time-window comparisons. The original timestamp remains intact
/// so existing consumers keep their response shape and display format.
fn add_ledger_event_timestamp(record: &mut Value) {
    let created_at_ms = record
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_secs)
        .map(|seconds| seconds.saturating_mul(1_000));
    record["created_at_ms"] = json!(created_at_ms);
}

/// Return the WorkItem id carried by an ActionLedger event. Older callers use
/// `target_id`; worker paths also retain it in `payload_json`.
fn ledger_linked_work_item_id(entry: &Value) -> Option<String> {
    let target_id = entry
        .get("target_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(target_id) = target_id {
        return Some(target_id.to_string());
    }

    let payload = entry
        .get("payload_json")
        .and_then(Value::as_str)
        .and_then(|payload| serde_json::from_str::<Value>(payload).ok());
    ["item_id", "work_item_id", "related_work_id"]
        .into_iter()
        .filter_map(|field| payload.as_ref()?.get(field)?.as_str())
        .map(str::trim)
        .find(|id| !id.is_empty())
        .map(str::to_string)
}

/// Return the linked WorkItem id only when it is present in the Work records
/// supplied for this overview projection.
fn ledger_work_item_id(entry: &Value, work_items: &HashMap<String, &Value>) -> Option<String> {
    ledger_linked_work_item_id(entry).filter(|id| work_items.contains_key(id))
}

/// Return whether an ActionLedger event carries this WorkItem id. The link can
/// be the historic `target_id` or one of the Work fields retained in payload.
/// This deliberately does not require the WorkItem to be in the bounded
/// overview response: a shared filter must still match a valid older Work id.
fn ledger_links_work_item_id(entry: &Value, work_item_id: &str) -> bool {
    if entry
        .get("target_id")
        .and_then(Value::as_str)
        .map(str::trim)
        == Some(work_item_id)
    {
        return true;
    }

    entry
        .get("payload_json")
        .and_then(Value::as_str)
        .and_then(|payload| serde_json::from_str::<Value>(payload).ok())
        .is_some_and(|payload| {
            ["item_id", "work_item_id", "related_work_id"]
                .into_iter()
                .filter_map(|field| payload.get(field).and_then(Value::as_str))
                .map(str::trim)
                .any(|id| id == work_item_id)
        })
}

/// Return the linked WorkItem owner in the presentation form used by Command.
/// Empty owners remain absent so the ledger can distinguish unowned Work from
/// a named owner without changing either stored schema.
fn ledger_work_owner_agent(work_item: &Value) -> Option<&str> {
    work_item
        .get("owner_agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|owner| !owner.is_empty())
}

/// Return the Work repository in the form used by the Work view. Some older
/// WorkItems store it as `repo` or only carry the repository-shaped domain.
fn ledger_work_repository(work_item: &Value) -> Option<&str> {
    ["repository", "repo", "domain"]
        .into_iter()
        .find_map(|field| {
            work_item
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|repository| !repository.is_empty())
        })
}

/// Add presentation-only WorkItem correlation fields to the bounded ledger
/// page. The source links already exist in ActionLedger; this avoids requiring
/// the browser to infer them from a target or a JSON payload.
fn add_ledger_work_context(ledger: &mut [Value], work_items: &[Value]) {
    let work_by_id: HashMap<String, &Value> = work_items
        .iter()
        .filter_map(|work_item| {
            work_item
                .get("item_id")
                .and_then(Value::as_str)
                .map(|item_id| (item_id.to_string(), work_item))
        })
        .collect();

    for entry in ledger {
        let Some(work_item_id) = ledger_work_item_id(entry, &work_by_id) else {
            continue;
        };
        let Some(work_item) = work_by_id.get(&work_item_id) else {
            continue;
        };
        let work_owner = ledger_work_owner_agent(work_item);
        entry["related_work_item_id"] = json!(work_item_id);
        entry["related_work_owner_agent"] = json!(work_owner);
        entry["related_work_unowned"] = json!(work_owner.is_none());
        entry["related_work_status"] = work_item.get("work_status").cloned().unwrap_or(Value::Null);
        entry["related_work_repository"] = json!(ledger_work_repository(work_item));
        entry["related_work_title"] = work_item.get("title").cloned().unwrap_or(Value::Null);
        entry["related_work_domain"] = work_item.get("domain").cloned().unwrap_or(Value::Null);
    }
}

/// Attach bounded ActionLedger activity totals to every WorkItem. The overview
/// has already read and correlated this ledger page, so this remains a
/// presentation-only projection with no additional database read.
fn add_work_linked_ledger_counts(work_items: &mut [Value], ledger: &[Value]) {
    let mut counts_by_work: HashMap<String, (u64, u64, BTreeMap<String, u64>)> = HashMap::new();
    for entry in ledger {
        let Some(work_item_id) = entry
            .get("related_work_item_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let verdict = entry
            .get("verdict")
            .and_then(Value::as_str)
            .map(normalize_ledger_pattern_part)
            .filter(|verdict| !verdict.is_empty())
            .unwrap_or_else(|| "info".to_string());
        let (event_count, failure_count, verdict_counts) =
            counts_by_work.entry(work_item_id.to_string()).or_default();
        *event_count += 1;
        if matches!(verdict.as_str(), "rejected" | "error") {
            *failure_count += 1;
        }
        *verdict_counts.entry(verdict).or_insert(0) += 1;
    }

    for work_item in work_items {
        let work_item_id = work_item
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (event_count, failure_count, verdict_counts) =
            counts_by_work.remove(work_item_id).unwrap_or_default();
        work_item["linked_ledger_event_count"] = json!(event_count);
        work_item["linked_ledger_failure_count"] = json!(failure_count);
        work_item["linked_ledger_verdict_counts"] = json!(verdict_counts);
    }
}

/// Mark WorkItems that are already stalled in `needs_attention` and have
/// linked rejected or error ActionLedger activity in the bounded overview
/// page. Both signals are already present in the overview projection, so this
/// is presentation-only and adds no LastDB read or persisted field.
fn add_work_stalled_failure_flags(work_items: &mut [Value]) {
    for work_item in work_items {
        let is_stalled =
            work_item.get("work_status").and_then(Value::as_str) == Some("needs_attention");
        let failure_count = work_item
            .get("linked_ledger_failure_count")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        work_item["stalled_failure"] = json!(is_stalled && failure_count > 0);
    }
}

/// Reconcile the digest's approval queue with current WorkItems. The digest also
/// carries operational decisions (for example degraded apps) that have no
/// WorkItem, so preserve those while dropping WorkItems that are no longer
/// waiting on the Founder.
fn pending_autonomy_approvals(work_items: &[Value], digest: Option<&Value>) -> Vec<Value> {
    let mut current_work: HashMap<&str, &Value> = HashMap::new();
    let mut waiting_work: HashMap<&str, &Value> = HashMap::new();
    for work_item in work_items {
        let Some(item_id) = work_item.get("item_id").and_then(Value::as_str) else {
            continue;
        };
        current_work.insert(item_id, work_item);
        if work_item.get("work_status").and_then(Value::as_str) == Some("waiting_on_founder") {
            waiting_work.insert(item_id, work_item);
        }
    }

    let digest_decisions = digest
        .and_then(|record| record.get("waiting_on_founder_json"))
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw).ok())
        .unwrap_or_default();
    let digest_compiled_at = digest
        .and_then(|record| record.get("compiled_at"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut approvals = Vec::new();
    let mut included_work_ids = std::collections::HashSet::new();

    for decision in digest_decisions {
        let item_id = decision
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(work_item) = waiting_work.get(item_id) {
            included_work_ids.insert(item_id.to_string());
            approvals.push(json!({
                "item_id": item_id,
                "title": work_item.get("title").and_then(Value::as_str).unwrap_or("Approval required"),
                "summary": work_item.get("summary").and_then(Value::as_str).unwrap_or(""),
                "owner_agent": work_item.get("owner_agent").and_then(Value::as_str).unwrap_or(""),
                "domain": work_item.get("domain").and_then(Value::as_str).unwrap_or(""),
                "blocker_reason": work_item.get("blocker_reason").and_then(Value::as_str).unwrap_or("Founder approval is required before this work can proceed."),
                // `updated_at` records the transition into the current waiting
                // state. Older records retain a useful creation-time fallback.
                "requested_at": work_item.get("updated_at").or_else(|| work_item.get("created_at")).cloned().unwrap_or(Value::Null),
                "action": "approve_work",
                "source": "work_item",
            }));
        } else if !item_id.is_empty() && !current_work.contains_key(item_id) {
            approvals.push(json!({
                "item_id": item_id,
                "title": decision.get("title").and_then(Value::as_str).unwrap_or("Approval required"),
                "summary": decision.get("summary").and_then(Value::as_str).unwrap_or(""),
                "owner_agent": decision.get("owner_agent").and_then(Value::as_str).unwrap_or(""),
                "domain": decision.get("domain").and_then(Value::as_str).unwrap_or(""),
                "blocker_reason": "Founder review of this Digest decision is required before work can proceed.",
                "requested_at": digest_compiled_at,
                "action": "review_digest",
                "source": "daily_digest",
            }));
        }
    }

    for work_item in waiting_work.values() {
        let item_id = work_item
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if item_id.is_empty() || !included_work_ids.insert(item_id.to_string()) {
            continue;
        }
        approvals.push(json!({
            "item_id": item_id,
            "title": work_item.get("title").and_then(Value::as_str).unwrap_or("Approval required"),
            "summary": work_item.get("summary").and_then(Value::as_str).unwrap_or(""),
            "owner_agent": work_item.get("owner_agent").and_then(Value::as_str).unwrap_or(""),
            "domain": work_item.get("domain").and_then(Value::as_str).unwrap_or(""),
            "blocker_reason": work_item.get("blocker_reason").and_then(Value::as_str).unwrap_or("Founder approval is required before this work can proceed."),
            "requested_at": work_item.get("updated_at").or_else(|| work_item.get("created_at")).cloned().unwrap_or(Value::Null),
            "action": "approve_work",
            "source": "work_item",
        }));
    }

    approvals
}

/// Summarize the pending approval queue from the overview's existing autonomy
/// records. Invalid or legacy timestamps stay in the count, but cannot supply
/// an age or trigger an escalation.
fn autonomy_approval_age_summary(approvals: &[Value], now_secs: u64) -> Value {
    let mut oldest: Option<(u64, String, String)> = None;

    for approval in approvals {
        let Some(requested_at) = approval.get("requested_at").and_then(Value::as_str) else {
            continue;
        };
        let Some(requested_secs) = parse_rfc3339_secs(requested_at) else {
            continue;
        };
        let age_secs = now_secs.saturating_sub(requested_secs);
        if oldest
            .as_ref()
            .is_none_or(|(oldest_age, _, _)| age_secs > *oldest_age)
        {
            oldest = Some((
                age_secs,
                requested_at.to_string(),
                approval
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ));
        }
    }

    let (oldest_pending_age_secs, oldest_pending_at, oldest_approval_item_id) = oldest
        .map(|(age, requested_at, item_id)| (Some(age), Some(requested_at), Some(item_id)))
        .unwrap_or((None, None, None));
    let overdue = oldest_pending_age_secs
        .is_some_and(|age_secs| age_secs >= AUTONOMY_APPROVAL_RESPONSE_WINDOW_SECS);

    json!({
        "pending_count": approvals.len(),
        "oldest_pending_age_secs": oldest_pending_age_secs,
        "oldest_pending_at": oldest_pending_at,
        "oldest_approval_item_id": oldest_approval_item_id,
        "response_window_secs": AUTONOMY_APPROVAL_RESPONSE_WINDOW_SECS,
        "overdue": overdue,
    })
}

/// Return a read-only WorkItem status summary for API consumers. The Work view
/// recomputes the same categories after its local filters are applied.
fn work_status_rollup(work_items: &[Value]) -> Value {
    let mut active = 0_u64;
    let mut completed = 0_u64;
    let mut rejected = 0_u64;

    for work_item in work_items {
        match work_item
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "completed" => completed += 1,
            "rejected" => rejected += 1,
            _ => active += 1,
        }
    }

    let total = work_items.len() as u64;
    let completion_rate = if total == 0 {
        0.0
    } else {
        completed as f64 / total as f64
    };
    json!({
        "active": active,
        "completed": completed,
        "rejected": rejected,
        "total": total,
        "completion_rate": completion_rate,
    })
}

/// Return workload totals for every named WorkItem owner in the overview batch.
/// This remains presentation-only: the Work view uses the same already-loaded
/// items for filtering, and WorkItem ownership and status stay authoritative.
fn work_owner_status_rollups(work_items: &[Value]) -> BTreeMap<String, Value> {
    let mut counts: BTreeMap<String, (u64, u64, u64, u64)> = BTreeMap::new();

    for work_item in work_items {
        let Some(owner) = work_item
            .get("owner_agent")
            .and_then(Value::as_str)
            .filter(|owner| !owner.is_empty())
        else {
            continue;
        };
        let (active, completed, rejected, blocked) = counts.entry(owner.to_string()).or_default();
        if work_item_is_blocked(work_item) {
            *blocked += 1;
        }
        match work_item
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "completed" => *completed += 1,
            "rejected" => *rejected += 1,
            _ => *active += 1,
        }
    }

    counts
        .into_iter()
        .map(|(owner, (active, completed, rejected, blocked))| {
            let total = active + completed + rejected;
            let completion_rate = if total == 0 {
                0.0
            } else {
                completed as f64 / total as f64
            };
            (
                owner,
                json!({
                    "active": active,
                    "blocked": blocked,
                    "completed": completed,
                    "rejected": rejected,
                    "total": total,
                    "completion_rate": completion_rate,
                }),
            )
        })
        .collect()
}

/// Return compact delivery-health totals for each repository represented by
/// the WorkItems already loaded for the overview response. This is a
/// presentation projection only; it does not add reads or persisted fields.
fn work_repository_rollups(work_items: &[Value]) -> BTreeMap<String, Value> {
    let mut counts: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();

    for work_item in work_items {
        let repository = ["repository", "repo", "domain"]
            .into_iter()
            .find_map(|field| {
                work_item
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            });
        let Some(repository) = repository else {
            continue;
        };

        let (active, blocked, completed) = counts.entry(repository.to_string()).or_default();
        if work_item_is_active(work_item) {
            *active += 1;
        }
        if work_item_is_blocked(work_item) {
            *blocked += 1;
        }
        if work_item.get("work_status").and_then(Value::as_str) == Some("completed") {
            *completed += 1;
        }
    }

    counts
        .into_iter()
        .map(|(repository, (active, blocked, completed))| {
            (
                repository,
                json!({
                    "active": active,
                    "blocked": blocked,
                    "completed": completed,
                }),
            )
        })
        .collect()
}

/// Summarize the existing WorkItems owned by each registered Guardian. This is
/// overview-only data: WorkItem ownership and status remain the source of
/// truth, and no schema fields are added.
fn guardian_owned_work_rollups(
    work_items: &[Value],
    guardian_ids: &HashSet<&str>,
) -> HashMap<String, Value> {
    let mut counts: HashMap<String, (u64, u64, u64, u64, u64)> = guardian_ids
        .iter()
        .map(|id| ((*id).to_string(), (0, 0, 0, 0, 0)))
        .collect();

    for work_item in work_items {
        let Some(owner) = work_item.get("owner_agent").and_then(Value::as_str) else {
            continue;
        };
        let Some((active, completed, rejected, blocked, needs_attention)) = counts.get_mut(owner)
        else {
            continue;
        };
        if work_item_is_active(work_item) {
            *active += 1;
        }
        if work_item_is_blocked(work_item) {
            *blocked += 1;
        }
        if work_item_needs_attention(work_item) {
            *needs_attention += 1;
        }
        match work_item
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "completed" => *completed += 1,
            "rejected" => *rejected += 1,
            _ => {}
        }
    }

    counts
        .into_iter()
        .map(
            |(owner, (active, completed, rejected, blocked, needs_attention))| {
                (
                    owner,
                    json!({
                        "active": active,
                        "blocked": blocked,
                        "needs_attention": needs_attention,
                        "completed": completed,
                        "rejected": rejected,
                        "total": active + completed + rejected,
                    }),
                )
            },
        )
        .collect()
}

fn truncate_utf8_chars(s: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return (!s.is_empty()).then(String::new);
    }
    if s.len() <= max_chars {
        return None;
    }
    let mut iter = s.chars();
    let keep = max_chars - 1;
    let mut prefix = String::with_capacity(max_chars);
    for _ in 0..keep {
        let ch = iter.next()?;
        prefix.push(ch);
    }
    let _boundary = iter.next()?;
    if iter.next().is_none() {
        return None;
    }
    prefix.push('…');
    Some(prefix)
}

fn compact_overview_worker_run(mut worker_run: Value, is_finished_item: bool) -> Value {
    let Some(map) = worker_run.as_object_mut() else {
        return worker_run;
    };
    let text_cap = if is_finished_item { 320 } else { 800 };
    let err_cap = if is_finished_item { 500 } else { 800 };
    for field in ["signal_output", "worker_summary", "ceo_brief", "diff_stat"] {
        if let Some(val) = map.get_mut(field) {
            if let Some(s) = val.as_str() {
                if let Some(truncated) = truncate_utf8_chars(s, text_cap) {
                    *val = Value::String(truncated);
                }
            }
        }
    }
    if let Some(val) = map.get_mut("last_error") {
        if let Some(s) = val.as_str() {
            if let Some(truncated) = truncate_utf8_chars(s, err_cap) {
                *val = Value::String(truncated);
            }
        }
    }
    worker_run
}

fn merge_registry_and_state(
    registries: Vec<StoredRecord>,
    states: Vec<StoredRecord>,
) -> Vec<Value> {
    let mut state_map: HashMap<String, Value> = HashMap::new();
    for s in states {
        let id = s
            .record
            .get("agent_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&s.key.hash)
            .to_string();
        state_map.insert(id, s.record);
    }

    let mut merged_agents: Vec<Value> = registries
        .into_iter()
        .map(|r| {
            let id = r
                .record
                .get("AgentID")
                .and_then(|v| v.as_str())
                .unwrap_or(&r.key.hash)
                .to_string();
            let st = state_map.remove(&id).unwrap_or_else(|| json!({}));
            let peers: Vec<String> = st
                .get("peers_json")
                .and_then(|v| v.as_str())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let owned_repos: Vec<String> = st
                .get("owned_repos_json")
                .and_then(|v| v.as_str())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();

            json!({
                "agent_id": id,
                "status": r.record.get("Status").and_then(|v| v.as_str()).unwrap_or("ACTIVE"),
                "role": r.record.get("Role").and_then(|v| v.as_str()).unwrap_or(""),
                "capabilities": r.record.get("Capabilities").cloned().unwrap_or_else(|| json!([])),
                "domains": r.record.get("DomainOwnership").cloned().unwrap_or_else(|| json!([])),
                "created_at": r.record.get("CreatedAt").and_then(|v| v.as_str()).unwrap_or(""),
                "revision": r.revision,
                "tier": st.get("tier").and_then(|v| v.as_str()).unwrap_or("guardian"),
                "manager_id": st.get("manager_id").and_then(|v| v.as_str()).unwrap_or("CEO"),
                "mission": st.get("mission").and_then(|v| v.as_str()).unwrap_or(""),
                "current_focus": st.get("current_focus").and_then(|v| v.as_str()).unwrap_or(""),
                "current_workflow": st.get("current_workflow").and_then(|v| v.as_str()).unwrap_or(""),
                "health_signal": st.get("health_signal").and_then(|v| v.as_str()).unwrap_or("healthy"),
                "last_signal_summary": st.get("last_signal_summary").and_then(|v| v.as_str()).unwrap_or(""),
                "cadence_seconds": st.get("cadence_seconds").and_then(|v| v.as_str()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(60),
                "peers": peers,
                "owned_repos": owned_repos,
                "last_heartbeat_at": st.get("last_heartbeat_at").and_then(|v| v.as_str()).unwrap_or(""),
                "cycle_count": st.get("cycle_count").and_then(|v| v.as_str()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
            })
        })
        .collect();

    merged_agents.sort_by(|a, b| {
        let rank = |v: &Value| -> u8 {
            match v.get("agent_id").and_then(|x| x.as_str()).unwrap_or("") {
                "CEO" => 0,
                "CTO" => 1,
                "COO" => 2,
                _ => 10,
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| {
            let na = a.get("agent_id").and_then(|x| x.as_str()).unwrap_or("");
            let nb = b.get("agent_id").and_then(|x| x.as_str()).unwrap_or("");
            na.cmp(nb)
        })
    });
    merged_agents
}

fn extract_latest_founder_replies(
    messages: Vec<StoredRecord>,
) -> HashMap<String, (String, String, String)> {
    let mut latest_founder_replies: HashMap<String, (String, String, String)> = HashMap::new();
    for msg in messages {
        let sender = msg
            .record
            .get("sender_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if sender.is_empty() || sender == "FOUNDER" || latest_founder_replies.contains_key(sender) {
            continue;
        }
        let mid = msg
            .record
            .get("msg_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cat = msg
            .record
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let body_preview: String = msg
            .record
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("")
            .chars()
            .take(96)
            .collect();
        if !mid.is_empty() {
            latest_founder_replies.insert(sender.to_string(), (mid, cat, body_preview));
        }
    }
    latest_founder_replies
}

async fn api_roster(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let (reg_res, state_res, open_work_res, founder_inbox_res) = tokio::join!(
        sup.db.read_all_in_schema(SCHEMA_AGENT_REGISTRY),
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
        crate::work_index::open_items(&sup.db),
        sup.db
            .read_range(SCHEMA_COMM_MESSAGE, "FOUNDER", None, None, 60),
    );
    let registries = match reg_res {
        Ok(v) => v,
        Err(e) => return err_response(e).into_response(),
    };
    let mut merged_agents = merge_registry_and_state(registries, state_res.unwrap_or_default());
    let now_secs = now_epoch_secs();

    let mut seen_work_ids = HashSet::new();
    let mut open_records = open_work_res.unwrap_or_default();
    open_records.retain(|item| seen_work_ids.insert(item.key.hash.clone()));

    let mut guardian_active_work_counts: HashMap<String, u64> = merged_agents
        .iter()
        .filter(|agent| agent.get("tier").and_then(Value::as_str) == Some("guardian"))
        .filter_map(|agent| {
            agent
                .get("agent_id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), 0_u64))
        })
        .collect();

    let projected_open_work: Vec<Value> = open_records
        .into_iter()
        .map(|w| {
            let mut obj = w.record;
            let mut status = obj
                .get("work_status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !crate::work_index::is_finished(&status) {
                let owner = obj.get("owner_agent").and_then(Value::as_str).unwrap_or("");
                if let Some(count) = guardian_active_work_counts.get_mut(owner) {
                    *count += 1;
                }
            }
            if status == "needs_attention" {
                let (mapped_status, _) = crate::human_gates::classify_work_failure("");
                status = mapped_status.to_string();
                obj["work_status"] = json!(status);
            }
            if status == "waiting_on_founder" {
                obj["blocker_reason"] =
                    json!("Founder approval is required before this work can proceed.");
            }
            obj["attention_reasons"] = json!(work_attention_reasons(&obj, &Value::Null, now_secs));
            obj
        })
        .collect();

    let guardian_id_set: HashSet<&str> = merged_agents
        .iter()
        .filter(|agent| agent.get("tier").and_then(Value::as_str) == Some("guardian"))
        .filter_map(|agent| agent.get("agent_id").and_then(Value::as_str))
        .collect();
    let guardian_owned_work_rollups =
        guardian_owned_work_rollups(&projected_open_work, &guardian_id_set);

    let mut open_pr_counts: HashMap<String, u64> = HashMap::new();
    let mut pending_counts: HashMap<String, u64> = HashMap::new();
    let mut needs_attention_counts: HashMap<String, u64> = HashMap::new();
    for w in &projected_open_work {
        let owner = w.get("owner_agent").and_then(Value::as_str).unwrap_or("");
        if owner.is_empty() {
            continue;
        }
        match w.get("work_status").and_then(Value::as_str).unwrap_or("") {
            "pr_open" => *open_pr_counts.entry(owner.to_string()).or_insert(0) += 1,
            "waiting_on_founder" => {
                *needs_attention_counts.entry(owner.to_string()).or_insert(0) += 1;
                *pending_counts.entry(owner.to_string()).or_insert(0) += 1;
            }
            "proposed" | "cto_review" | "active" | "executing" => {
                *pending_counts.entry(owner.to_string()).or_insert(0) += 1
            }
            _ => {}
        }
    }

    let latest_founder_replies =
        extract_latest_founder_replies(founder_inbox_res.unwrap_or_default());

    for agent in merged_agents.iter_mut() {
        let id = agent
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some((mid, cat, preview)) = latest_founder_replies.get(&id) {
            agent["latest_founder_msg_id"] = json!(mid);
            agent["latest_founder_msg_at"] = json!(cat);
            agent["latest_founder_msg_preview"] = json!(preview);
        }
        let health_signal = agent
            .get("health_signal")
            .and_then(Value::as_str)
            .unwrap_or("healthy")
            .to_string();
        let cadence_seconds = agent
            .get("cadence_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(60);
        let heartbeat_age_secs = agent
            .get("last_heartbeat_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs)
            .map(|t| now_secs.saturating_sub(t));
        let heartbeat_overdue_after_secs = cadence_seconds
            .max(1)
            .saturating_mul(GUARDIAN_HEARTBEAT_OVERDUE_CADENCES);
        let heartbeat_overdue = guardian_heartbeat_is_overdue(heartbeat_age_secs, cadence_seconds);
        let (score, label) = guardian_attention_score(
            &health_signal,
            heartbeat_age_secs,
            cadence_seconds,
            open_pr_counts.get(&id).copied().unwrap_or(0),
            pending_counts.get(&id).copied().unwrap_or(0),
            needs_attention_counts.get(&id).copied().unwrap_or(0),
        );
        agent["attention_score"] = json!(score);
        agent["attention_label"] = json!(label);
        agent["heartbeat_age_secs"] = json!(heartbeat_age_secs);
        agent["heartbeat_overdue"] = json!(heartbeat_overdue);
        agent["heartbeat_overdue_after_secs"] = json!(heartbeat_overdue_after_secs);
        if agent.get("tier").and_then(Value::as_str) == Some("guardian") {
            agent["active_work_item_count"] =
                json!(guardian_active_work_counts.get(&id).copied().unwrap_or(0));
            agent["owned_work_rollup"] = guardian_owned_work_rollups
                .get(&id)
                .cloned()
                .unwrap_or_else(|| {
                    json!({
                        "active": 0,
                        "blocked": 0,
                        "needs_attention": 0,
                        "completed": 0,
                        "rejected": 0,
                        "total": 0,
                    })
                });
            agent["open_pr_count"] = json!(open_pr_counts.get(&id).copied().unwrap_or(0));
        }
    }

    let (changes_stream_id, changes_head) = sup.db.change_watch().position().await;
    Json(json!({
        "roster_only": true,
        "changes_head": changes_head,
        "changes_stream_id": changes_stream_id.unwrap_or_default(),
        "agents": merged_agents,
    }))
    .into_response()
}

async fn api_overview(
    State(sup): State<CompanySupervisor>,
    Query(q): Query<OverviewQuery>,
) -> impl IntoResponse {
    let requested_ledger_limit = q.ledger_limit.unwrap_or(DEFAULT_LEDGER_PAGE_SIZE);
    let ledger_limit = match requested_ledger_limit {
        1..=MAX_LEDGER_PAGE_SIZE => requested_ledger_limit,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "code": "invalid_ledger_limit",
                        "message": format!("ledger_limit must be between 1 and {MAX_LEDGER_PAGE_SIZE}"),
                    }
                })),
            )
                .into_response();
        }
    };
    let ledger_cursor = q
        .ledger_cursor
        .as_deref()
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty());
    if ledger_cursor.is_some_and(|cursor| cursor.len() > MAX_LEDGER_CURSOR_BYTES) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "code": "invalid_ledger_cursor",
                    "message": "ledger_cursor is too long",
                }
            })),
        )
            .into_response();
    }
    let ledger_filter = q
        .work_item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (
        reg_res,
        state_res,
        open_work_res,
        done_work_res,
        ledger_res,
        contracts_res,
        keyed_res,
        providers_res,
        routes_res,
        founder_inbox_res,
        autonomy_state,
        head_commit,
    ) = tokio::join!(
        sup.db.read_all_in_schema(SCHEMA_AGENT_REGISTRY),
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
        // The Work view uses the indexed open range plus a bounded, newest-first
        // finished range. Status tabs filter this one response locally; they do
        // not create more LastDB reads or polling paths.
        crate::work_index::open_items(&sup.db),
        crate::work_index::done_items(&sup.db, Some(OVERVIEW_DONE_WORK_ITEM_LIMIT)),
        sup.db.read_range_page(
            SCHEMA_ACTION_LEDGER,
            "GLOBAL",
            None,
            None,
            ledger_cursor,
            ledger_limit,
        ),
        sup.db
            .read_range(SCHEMA_AGENT_DOC, "GLOBAL", None, None, 20),
        sup.db.read_keys(&[
            (SCHEMA_COMPANY_CONFIG, "settings", None),
            (SCHEMA_DAILY_DIGEST, "LATEST", None),
        ]),
        sup.router.list_providers_detailed(),
        sup.router.list_route_logs(35),
        sup.db
            .read_range(SCHEMA_COMM_MESSAGE, "FOUNDER", None, None, 60),
        crate::autonomy::read_autonomy_state(&sup.db),
        crate::autonomy::current_repo_head_commit(),
    );
    let (cfg_res, digest_res) = split_two(keyed_res);

    let registries = match reg_res {
        Ok(v) => v,
        Err(e) => return err_response(e).into_response(),
    };
    let mut merged_agents = merge_registry_and_state(registries, state_res.unwrap_or_default());

    let mut seen_work_ids = HashSet::new();
    let mut open_work_list = open_work_res.unwrap_or_default();
    open_work_list.retain(|item| seen_work_ids.insert(item.key.hash.clone()));

    let mut guardian_active_work_counts: HashMap<String, u64> = merged_agents
        .iter()
        .filter(|agent| agent.get("tier").and_then(Value::as_str) == Some("guardian"))
        .filter_map(|agent| {
            agent
                .get("agent_id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), 0_u64))
        })
        .collect();
    for item in &open_work_list {
        let status = item
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if crate::work_index::is_finished(status) {
            continue;
        }
        let owner = item
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(count) = guardian_active_work_counts.get_mut(owner) {
            *count += 1;
        }
    }

    // The overview already has each Guardian's owned repositories. Read cached
    // PR telemetry non-blockingly (triggering background refresh when stale) and
    // expose read-only review state and age summaries without adding data to
    // AgentState or any other LastDB schema.
    let now_secs = now_epoch_secs();
    let mut all_guardian_repos: Vec<String> = Vec::new();
    for agent in &merged_agents {
        if agent.get("tier").and_then(Value::as_str) != Some("guardian") {
            continue;
        }
        for repo in agent
            .get("owned_repos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|repo| repo.contains('/') && !repo.contains('*'))
        {
            if !all_guardian_repos.iter().any(|r| r == repo) {
                all_guardian_repos.push(repo.to_string());
            }
        }
    }
    let batched_guardian_prs = crate::probes::probe_github_prs_nonblocking(&all_guardian_repos);

    let mut guardian_review_state_totals = json!({
        "pending": 0_u64,
        "approved": 0_u64,
        "changes_requested": 0_u64,
    });
    let mut guardian_pr_merge_readiness_totals = json!({
        "ready": 0_u64,
        "waiting_review": 0_u64,
        "blocked": 0_u64,
    });
    for agent in &mut merged_agents {
        if agent.get("tier").and_then(Value::as_str) != Some("guardian") {
            continue;
        }
        let repos: Vec<String> = agent
            .get("owned_repos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|repo| repo.contains('/') && !repo.contains('*'))
            .map(str::to_string)
            .collect();
        let mut repo_prs = Vec::new();
        for repo in &repos {
            if let Some(prs) = batched_guardian_prs.get(repo) {
                repo_prs.extend(prs.iter().cloned().map(|pr| (repo.clone(), pr)));
            }
        }
        let prs = repo_prs
            .iter()
            .map(|(_, pr)| pr.clone())
            .collect::<Vec<_>>();
        let totals = guardian_pr_review_state_totals(&prs);
        let merge_readiness = guardian_pr_merge_readiness(&prs);
        let mut review_age_buckets = json!({
            "under_1h": 0_u64,
            "from_1h_to_4h": 0_u64,
            "from_4h_to_24h": 0_u64,
            "over_24h": 0_u64,
            "unknown": 0_u64,
        });
        for (_, pr) in &repo_prs {
            if matches!(
                pr.review_decision.as_str(),
                "APPROVED" | "CHANGES_REQUESTED"
            ) {
                continue;
            }
            let bucket = match parse_rfc3339_secs(&pr.updated_at)
                .map(|updated_at_secs| now_secs.saturating_sub(updated_at_secs))
            {
                Some(age_secs) if age_secs < 60 * 60 => "under_1h",
                Some(age_secs) if age_secs < 4 * 60 * 60 => "from_1h_to_4h",
                Some(age_secs) if age_secs < GUARDIAN_PR_REVIEW_RESPONSE_WINDOW_SECS => {
                    "from_4h_to_24h"
                }
                Some(_) => "over_24h",
                None => "unknown",
            };
            review_age_buckets[bucket] =
                json!(review_age_buckets[bucket].as_u64().unwrap_or(0) + 1);
        }
        let oldest_pending = repo_prs
            .iter()
            .filter(|(_, pr)| {
                !matches!(
                    pr.review_decision.as_str(),
                    "APPROVED" | "CHANGES_REQUESTED"
                )
            })
            .filter_map(|(repo, pr)| {
                parse_rfc3339_secs(&pr.updated_at).map(|updated_at_secs| {
                    (now_secs.saturating_sub(updated_at_secs), repo.as_str(), pr)
                })
            })
            .max_by_key(|(age_secs, _, _)| *age_secs);

        agent["pr_review_states"] = json!({
            "pending": totals.pending,
            "approved": totals.approved,
            "changes_requested": totals.changes_requested,
        });
        agent["pr_merge_readiness"] = json!({
            "ready": merge_readiness.ready,
            "waiting_review": merge_readiness.waiting_review,
            "blocked": merge_readiness.blocked,
        });
        let oldest_pending_age_secs = oldest_pending.as_ref().map(|(age_secs, _, _)| *age_secs);
        let oldest_review = oldest_pending.map(|(age_secs, repo, pr)| {
            json!({
                "age_secs": age_secs,
                "updated_at": &pr.updated_at,
                "repo": repo,
                "pr_number": pr.number,
                "pr_title": &pr.title,
                "pr_url": format!("https://github.com/{repo}/pull/{}", pr.number),
            })
        });
        agent["pending_review_age"] = json!({
            "pending_count": totals.pending,
            "oldest_pending_age_secs": oldest_pending_age_secs,
            "oldest_pending_review": oldest_review,
            "response_window_secs": GUARDIAN_PR_REVIEW_RESPONSE_WINDOW_SECS,
            "age_buckets": review_age_buckets,
            "overdue": oldest_pending_age_secs.is_some_and(|age_secs| {
                age_secs >= GUARDIAN_PR_REVIEW_RESPONSE_WINDOW_SECS
            }),
        });

        guardian_review_state_totals["pending"] = json!(
            guardian_review_state_totals["pending"]
                .as_u64()
                .unwrap_or(0)
                + totals.pending
        );
        guardian_review_state_totals["approved"] = json!(
            guardian_review_state_totals["approved"]
                .as_u64()
                .unwrap_or(0)
                + totals.approved
        );
        guardian_review_state_totals["changes_requested"] = json!(
            guardian_review_state_totals["changes_requested"]
                .as_u64()
                .unwrap_or(0)
                + totals.changes_requested
        );
        guardian_pr_merge_readiness_totals["ready"] = json!(
            guardian_pr_merge_readiness_totals["ready"]
                .as_u64()
                .unwrap_or(0)
                + merge_readiness.ready
        );
        guardian_pr_merge_readiness_totals["waiting_review"] = json!(
            guardian_pr_merge_readiness_totals["waiting_review"]
                .as_u64()
                .unwrap_or(0)
                + merge_readiness.waiting_review
        );
        guardian_pr_merge_readiness_totals["blocked"] = json!(
            guardian_pr_merge_readiness_totals["blocked"]
                .as_u64()
                .unwrap_or(0)
                + merge_readiness.blocked
        );
    }

    // Derive the Command review-load signal from the Guardian review counts
    // collected above. Every Guardian participates, including those with no
    // pending reviews, so the average describes the whole review team.
    let guardian_review_loads: Vec<(&Value, u64)> = merged_agents
        .iter()
        .filter(|agent| agent.get("tier").and_then(Value::as_str) == Some("guardian"))
        .map(|agent| {
            let pending_count = agent
                .get("pending_review_age")
                .and_then(|review_age| review_age.get("pending_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (agent, pending_count)
        })
        .collect();
    let guardian_review_team_size = guardian_review_loads.len() as u64;
    let guardian_review_pending_total: u64 = guardian_review_loads
        .iter()
        .map(|(_, pending_count)| *pending_count)
        .sum();
    let guardian_review_team_average = if guardian_review_team_size == 0 {
        0.0
    } else {
        guardian_review_pending_total as f64 / guardian_review_team_size as f64
    };
    let guardian_review_highest_load =
        guardian_review_loads
            .into_iter()
            .max_by(|(left, left_count), (right, right_count)| {
                left_count.cmp(right_count).then_with(|| {
                    right
                        .get("agent_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .cmp(left.get("agent_id").and_then(Value::as_str).unwrap_or(""))
                })
            });
    let guardian_review_load_imbalance = match guardian_review_highest_load {
        Some((guardian, pending_count)) => json!({
            "guardian_id": guardian.get("agent_id").and_then(Value::as_str).unwrap_or(""),
            "guardian_name": guardian.get("title").and_then(Value::as_str)
                .or_else(|| guardian.get("agent_id").and_then(Value::as_str))
                .unwrap_or("Unknown Guardian"),
            "pending_count": pending_count,
            "team_average_pending_count": guardian_review_team_average,
            "team_pending_count": guardian_review_pending_total,
            "guardian_count": guardian_review_team_size,
        }),
        None => json!(null),
    };

    // A WorkItem can move from open to done while these concurrent indexed reads
    // are in flight. Keep its newest observed copy once, preserving the prior
    // overview payload's one-item-per-id behavior.
    let mut work_list = open_work_list;
    work_list.extend(
        done_work_res
            .unwrap_or_default()
            .into_iter()
            .filter(|item| seen_work_ids.insert(item.key.hash.clone())),
    );
    // WorkerRun by key for exactly the listed items, in one batched read.
    let mut runs_map: HashMap<String, Value> = {
        let work_ids: Vec<&str> = work_list.iter().map(crate::work_index::item_id).collect();
        crate::work_index::worker_runs_for(&sup.db, &work_ids)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(id, r)| (id, r.record))
            .collect()
    };

    let mut dep_blockers_map: HashMap<String, Vec<String>> = work_list
        .iter()
        .filter_map(|w| {
            let sum = w
                .record
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("");
            let blockers = crate::rollout_chains::unresolved_dependencies(sum, &work_list, &[]);
            if blockers.is_empty() {
                None
            } else {
                Some((crate::work_index::item_id(w).to_string(), blockers))
            }
        })
        .collect();

    let mut work_items: Vec<Value> = work_list
        .into_iter()
        .map(|w| {
            let mut obj = w.record;
            let wid = obj
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or(&w.key.hash)
                .to_string();
            obj["revision"] = json!(w.revision);
            if let Some(blockers) = dep_blockers_map.remove(&wid) {
                obj["unresolved_dependencies"] = json!(blockers);
            }
            let worker_run = runs_map.remove(&wid).unwrap_or(Value::Null);
            let mut status = obj
                .get("work_status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // Finished WorkItems are supplied by the bounded, newest-first
            // `done_items` index read above. Preserve their stored shape while
            // adding a presentation timestamp for outcome-window filtering.
            // Older records only have `updated_at`, so use it as the terminal
            // transition time when a more specific timestamp is unavailable.
            if matches!(status.as_str(), "completed" | "rejected") {
                let terminal_at = match status.as_str() {
                    "completed" => ["completed_at", "terminal_at", "updated_at"],
                    "rejected" => ["rejected_at", "terminal_at", "updated_at"],
                    _ => unreachable!(),
                }
                .into_iter()
                .find_map(|field| obj.get(field).and_then(Value::as_str))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(String::from);
                if let Some(terminal_at) = terminal_at {
                    obj["terminal_at"] = json!(terminal_at);
                }
            }
            let cto_notes = obj
                .get("cto_notes")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let worker_error = worker_run
                .get("last_error")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();

            let work_kind = obj
                .get("work_kind")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let title_str = obj
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if status == "needs_attention" {
                let (mapped_status, _) = crate::human_gates::classify_work_failure(worker_error);
                status = mapped_status.to_string();
                obj["work_status"] = json!(status);
            }
            let approval_needed = status == "waiting_on_founder";
            if let Some(founder_action) = crate::human_gates::describe_card_for_founder(
                &status,
                &work_kind,
                &title_str,
                worker_error,
                &cto_notes,
            ) {
                obj["founder_action"] = json!(founder_action);
            }

            // WorkItem has no persisted blocker field. Expose the current reason
            // already recorded by the CTO review or the linked WorkerRun instead.
            let is_finished_item = crate::work_index::is_finished(&status);
            let blocker_reason = match status.as_str() {
                "waiting_on_founder" => obj.get("founder_action").and_then(Value::as_str).or(Some(
                    "Founder approval is required before this work can proceed.",
                )),
                "rejected" if !cto_notes.is_empty() => Some(cto_notes.as_str()),
                "rejected" if !worker_error.is_empty() => Some(worker_error),
                _ => None,
            };
            let blocker_owned = blocker_reason.map(|r| {
                if is_finished_item {
                    truncate_utf8_chars(r, 500).unwrap_or_else(|| r.to_string())
                } else {
                    r.to_string()
                }
            });
            if let Some(reason) = blocker_owned {
                obj["blocker_reason"] = json!(reason);
            }
            if is_finished_item {
                if let Some(summary_val) = obj.get_mut("summary") {
                    if let Some(s) = summary_val.as_str() {
                        if let Some(truncated) = truncate_utf8_chars(s, 600) {
                            *summary_val = Value::String(truncated);
                        }
                    }
                }
            }
            // Approval is an existing WorkItem state, not persisted UI state.
            // Keep the boolean on the response projection so Work can filter it
            // without inferring workflow semantics from display text.
            obj["approval_needed"] = json!(approval_needed);
            // This projection is derived only from the WorkItem and WorkerRun
            // values the overview already read.
            obj["attention_reasons"] = json!(work_attention_reasons(&obj, &worker_run, now_secs));
            obj["current_stage_duration"] = current_stage_duration(&obj, &worker_run, now_secs);
            obj["worker_run"] = compact_overview_worker_run(worker_run, is_finished_item);
            obj
        })
        .collect();

    work_items.sort_by(|a, b| {
        let s_rank = |v: &Value| -> u8 {
            match v.get("work_status").and_then(|x| x.as_str()).unwrap_or("") {
                "executing" => 0,
                "pr_open" => 1,
                "waiting_on_founder" => 2,
                "cto_review" => 3,
                "needs_attention" => 4,
                "active" => 5,
                "proposed" => 6,
                "rejected" => 7,
                "completed" => 8,
                _ => 9,
            }
        };
        s_rank(a).cmp(&s_rank(b)).then_with(|| {
            let ta = a.get("updated_at").and_then(|x| x.as_str()).unwrap_or("");
            let tb = b.get("updated_at").and_then(|x| x.as_str()).unwrap_or("");
            tb.cmp(ta)
        })
    });

    // The finished WorkItems above come from `work_index::done_items` with the
    // overview bound. Keep this compact digest projection read-free: rejection
    // rationale is already attached from the WorkItem or its keyed WorkerRun.
    let recent_rejections: Vec<Value> = work_items
        .iter()
        .filter(|item| item.get("work_status").and_then(Value::as_str) == Some("rejected"))
        .take(DIGEST_RECENT_REJECTION_LIMIT)
        .map(|item| {
            let item_id = item.get("item_id").and_then(Value::as_str).unwrap_or("");
            let rejected_at = item
                .get("terminal_at")
                .or_else(|| item.get("rejected_at"))
                .or_else(|| item.get("updated_at"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let rejection_reason = item
                .get("blocker_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or("No rejection rationale was recorded.");
            json!({
                "item_id": item_id,
                "title": item.get("title").and_then(Value::as_str).unwrap_or("Rejected Work item"),
                "owner_agent": item.get("owner_agent").and_then(Value::as_str).filter(|owner| !owner.is_empty()),
                "rejection_reason": rejection_reason,
                "rejected_at": rejected_at,
                "age_secs": parse_rfc3339_secs(rejected_at).map(|timestamp| now_secs.saturating_sub(timestamp)),
                // These names match the existing Work URL filter parameters;
                // the client uses them to retain the filtered Work-queue link.
                "work_filter": { "search": item_id, "status": "rejected" },
            })
        })
        .collect();

    // Active blockers and their owners, derived from the same work range
    // read (blocker_reason and current_stage_duration are already attached
    // to each work item above; no extra reads).
    let mut blocker_ownership: Vec<Value> = work_items
        .iter()
        .filter(|w| {
            w.get("blocker_reason").and_then(Value::as_str).is_some()
                && matches!(
                    w.get("work_status").and_then(Value::as_str),
                    Some("needs_attention" | "waiting_on_founder")
                )
        })
        .map(|w| {
            let owner_agent = w
                .get("owner_agent")
                .and_then(Value::as_str)
                .filter(|o| !o.is_empty());
            json!({
                "item_id": w.get("item_id").and_then(Value::as_str).unwrap_or(""),
                "title": w.get("title").and_then(Value::as_str).unwrap_or(""),
                "owner_agent": owner_agent,
                "work_status": w.get("work_status").and_then(Value::as_str).unwrap_or(""),
                "blocker_reason": w.get("blocker_reason").and_then(Value::as_str).unwrap_or(""),
                "age_secs": w
                    .get("current_stage_duration")
                    .and_then(|d| d.get("duration_secs"))
                    .and_then(Value::as_u64),
            })
        })
        .collect();
    blocker_ownership
        .sort_by_key(|b| std::cmp::Reverse(b.get("age_secs").and_then(Value::as_u64).unwrap_or(0)));

    // Keep ownership alert data derived from the overview batch. WorkItem does
    // not need new persisted fields for Command to route unowned work to a
    // dedicated queue filter.
    let unowned_work_item_ids: Vec<String> = work_items
        .iter()
        .filter(|work_item| {
            work_item
                .get("owner_agent")
                .and_then(|value| value.as_str())
                .map_or(true, str::is_empty)
        })
        .filter_map(|work_item| {
            work_item
                .get("item_id")
                .and_then(|value| value.as_str())
                .filter(|item_id| !item_id.is_empty())
                .map(str::to_string)
        })
        .collect();

    // This is derived from the overview batch, so the UI can offer a stable
    // Guardian workload summary without adding fields to WorkItem.
    let guardian_id_set: HashSet<&str> = merged_agents
        .iter()
        .filter(|agent| agent.get("tier").and_then(Value::as_str) == Some("guardian"))
        .filter_map(|agent| agent.get("agent_id").and_then(Value::as_str))
        .collect();
    let matching_owner_count = work_items
        .iter()
        .filter(|work_item| {
            work_item
                .get("owner_agent")
                .and_then(Value::as_str)
                .is_some_and(|owner| guardian_id_set.contains(owner))
        })
        .count();
    let work_owner_summary = json!({
        "matching": matching_owner_count,
        "unowned": unowned_work_item_ids.len(),
        "total": work_items.len(),
    });
    let work_status_rollup = work_status_rollup(&work_items);
    let work_owner_status_rollups = work_owner_status_rollups(&work_items);
    let work_repository_rollups = work_repository_rollups(&work_items);
    let guardian_owned_work_rollups = guardian_owned_work_rollups(&work_items, &guardian_id_set);

    // Derive each Guardian's operational attention score from already-tracked
    // health, heartbeat, and work signals (no new persisted fields).
    let mut overdue_guardians = Vec::new();
    let mut open_pr_counts: HashMap<String, u64> = HashMap::new();
    let mut merged_pr_counts: HashMap<String, u64> = HashMap::new();
    let mut pending_counts: HashMap<String, u64> = HashMap::new();
    let mut needs_attention_counts: HashMap<String, u64> = HashMap::new();
    for w in &work_items {
        let owner = w.get("owner_agent").and_then(|v| v.as_str()).unwrap_or("");
        if owner.is_empty() {
            continue;
        }
        match w.get("work_status").and_then(|v| v.as_str()).unwrap_or("") {
            "pr_open" => *open_pr_counts.entry(owner.to_string()).or_insert(0) += 1,
            "completed"
                if w.get("worker_run")
                    .and_then(|run| run.get("pr_number"))
                    .and_then(Value::as_str)
                    .is_some_and(|pr_number| !pr_number.is_empty()) =>
            {
                *merged_pr_counts.entry(owner.to_string()).or_insert(0) += 1
            }
            "waiting_on_founder" => {
                *needs_attention_counts.entry(owner.to_string()).or_insert(0) += 1;
                *pending_counts.entry(owner.to_string()).or_insert(0) += 1;
            }
            "proposed" | "cto_review" | "active" | "executing" => {
                *pending_counts.entry(owner.to_string()).or_insert(0) += 1
            }
            _ => {}
        }
    }
    let latest_founder_replies =
        extract_latest_founder_replies(founder_inbox_res.unwrap_or_default());

    for agent in merged_agents.iter_mut() {
        let id = agent
            .get("agent_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if let Some((mid, cat, preview)) = latest_founder_replies.get(&id) {
            agent["latest_founder_msg_id"] = json!(mid);
            agent["latest_founder_msg_at"] = json!(cat);
            agent["latest_founder_msg_preview"] = json!(preview);
        }
        let health_signal = agent
            .get("health_signal")
            .and_then(|v| v.as_str())
            .unwrap_or("healthy")
            .to_string();
        let cadence_seconds = agent
            .get("cadence_seconds")
            .and_then(|v| v.as_u64())
            .unwrap_or(60);
        let heartbeat_age_secs = agent
            .get("last_heartbeat_at")
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_secs)
            .map(|t| now_secs.saturating_sub(t));
        let heartbeat_overdue_after_secs = cadence_seconds
            .max(1)
            .saturating_mul(GUARDIAN_HEARTBEAT_OVERDUE_CADENCES);
        let heartbeat_overdue = guardian_heartbeat_is_overdue(heartbeat_age_secs, cadence_seconds);
        let (score, label) = guardian_attention_score(
            &health_signal,
            heartbeat_age_secs,
            cadence_seconds,
            open_pr_counts.get(&id).copied().unwrap_or(0),
            pending_counts.get(&id).copied().unwrap_or(0),
            needs_attention_counts.get(&id).copied().unwrap_or(0),
        );
        agent["attention_score"] = json!(score);
        agent["attention_label"] = json!(label);
        agent["heartbeat_age_secs"] = json!(heartbeat_age_secs);
        agent["heartbeat_overdue"] = json!(heartbeat_overdue);
        agent["heartbeat_overdue_after_secs"] = json!(heartbeat_overdue_after_secs);
        if agent.get("tier").and_then(Value::as_str) == Some("guardian") {
            if heartbeat_overdue {
                overdue_guardians.push(json!({
                    "guardian_id": id.clone(),
                    "guardian_name": agent.get("agent_id").and_then(Value::as_str).unwrap_or("Unknown Guardian"),
                    "heartbeat_age_secs": heartbeat_age_secs,
                    "cadence_seconds": cadence_seconds,
                    "overdue_after_secs": heartbeat_overdue_after_secs,
                    "action_ledger_filter": { "actor_id": agent.get("agent_id").and_then(Value::as_str).unwrap_or("") },
                }));
            }
            agent["active_work_item_count"] =
                json!(guardian_active_work_counts.get(&id).copied().unwrap_or(0));
            agent["owned_work_rollup"] = guardian_owned_work_rollups
                .get(&id)
                .cloned()
                .unwrap_or_else(|| json!({ "active": 0, "blocked": 0, "needs_attention": 0, "completed": 0, "rejected": 0, "total": 0 }));
            agent["open_pr_count"] = json!(open_pr_counts.get(&id).copied().unwrap_or(0));
            agent["merged_pr_count"] = json!(merged_pr_counts.get(&id).copied().unwrap_or(0));
        }
    }
    overdue_guardians.sort_by(|left, right| {
        right
            .get("heartbeat_age_secs")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX)
            .cmp(
                &left
                    .get("heartbeat_age_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX),
            )
            .then_with(|| {
                left.get("guardian_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(
                        right
                            .get("guardian_id")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
            })
    });

    let ledger_page = ledger_res.unwrap_or_default();
    let mut ledger: Vec<Value> = ledger_page
        .records
        .into_iter()
        .map(|l| {
            let mut obj = l.record;
            obj["revision"] = json!(l.revision);
            add_ledger_event_timestamp(&mut obj);
            obj
        })
        .collect();
    // ActionLedger pages can reference older completed WorkItems outside the
    // bounded Work history. Resolve those exact IDs in one batched key read so
    // every linked event can expose its repository without a schema-wide read.
    let linked_work_ids: Vec<String> = ledger
        .iter()
        .filter_map(ledger_linked_work_item_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let linked_work_records = if linked_work_ids.is_empty() {
        Vec::new()
    } else {
        let keys: Vec<(&str, &str, Option<&str>)> = linked_work_ids
            .iter()
            .map(|item_id| (SCHEMA_WORK_ITEM, item_id.as_str(), None))
            .collect();
        sup.db
            .read_keys(&keys)
            .await
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(|record| record.record)
            .collect()
    };
    let mut ledger_work_items = work_items.clone();
    let known_work_ids: HashSet<String> = ledger_work_items
        .iter()
        .filter_map(|work_item| work_item.get("item_id").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    ledger_work_items.extend(linked_work_records.into_iter().filter(|work_item| {
        work_item
            .get("item_id")
            .and_then(Value::as_str)
            .is_some_and(|item_id| !known_work_ids.contains(item_id))
    }));
    // Derive Guardian activity exclusively from the bounded ledger page the
    // overview already loaded. This keeps Digest rendering read-free and makes
    // the activity signal consistent with the ActionLedger visible in Command.
    let mut latest_ledger_by_actor: HashMap<String, &Value> = HashMap::new();
    for entry in &ledger {
        let Some(actor_id) = entry
            .get("actor_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let entry_timestamp = entry
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs)
            .unwrap_or(0);
        let replace = latest_ledger_by_actor
            .get(actor_id)
            .and_then(|current| {
                current
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_secs)
            })
            .map_or(true, |current_timestamp| {
                entry_timestamp > current_timestamp
            });
        if replace {
            latest_ledger_by_actor.insert(actor_id.to_string(), entry);
        }
    }
    let mut inactive_guardians = Vec::new();
    for agent in merged_agents.iter_mut() {
        if agent.get("tier").and_then(Value::as_str) != Some("guardian") {
            continue;
        }
        let id = agent
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let latest_ledger = latest_ledger_by_actor.get(&id).copied();
        let ledger_activity_age_secs = latest_ledger
            .and_then(|record| record.get("created_at"))
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs)
            .map(|timestamp| now_secs.saturating_sub(timestamp));
        let ledger_inactive = ledger_activity_age_secs
            .map_or(true, |age_secs| age_secs >= GUARDIAN_LEDGER_INACTIVITY_SECS);
        agent["latest_ledger_event"] = latest_ledger.cloned().unwrap_or(Value::Null);
        agent["ledger_activity_age_secs"] = json!(ledger_activity_age_secs);
        agent["ledger_inactive"] = json!(ledger_inactive);
        agent["ledger_inactivity_window_secs"] = json!(GUARDIAN_LEDGER_INACTIVITY_SECS);
        if ledger_inactive {
            inactive_guardians.push(json!({
                "guardian_id": id,
                "guardian_name": agent.get("agent_id").and_then(Value::as_str).unwrap_or("Unknown Guardian"),
                "last_event_age_secs": ledger_activity_age_secs,
            }));
        }
    }
    inactive_guardians.sort_by(|left, right| {
        right
            .get("last_event_age_secs")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX)
            .cmp(
                &left
                    .get("last_event_age_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX),
            )
            .then_with(|| {
                left.get("guardian_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(
                        right
                            .get("guardian_name")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
            })
    });
    let recurring_failure_patterns = recurring_failure_patterns(&ledger);
    let guardian_ledger_failure_totals = guardian_ledger_failure_totals_by_actor(&ledger);
    if let Some(work_item_id) = ledger_filter {
        ledger.retain(|entry| ledger_links_work_item_id(entry, work_item_id));
    }
    add_ledger_failure_cluster_context(&mut ledger);
    add_ledger_work_context(&mut ledger, &ledger_work_items);
    add_work_linked_ledger_counts(&mut work_items, &ledger);
    add_work_stalled_failure_flags(&mut work_items);
    let unowned_linked_work_event_count = ledger
        .iter()
        .filter(|entry| entry.get("related_work_unowned").and_then(Value::as_bool) == Some(true))
        .count();
    let unowned_escalation_ledger_event_count = unowned_escalation_ledger_event_count(&ledger);
    let unowned_escalation_ledger_age_summary =
        unowned_escalation_ledger_age_summary(&ledger, now_secs);
    let ledger_actor_verdict_counts = ledger_actor_verdict_counts(&ledger);
    let unowned_actionable_ledger_counts = unowned_actionable_ledger_counts_by_actor(&ledger);
    let guardian_ledger_verdict_totals = guardian_ledger_verdict_totals_by_actor(&ledger);
    for agent in merged_agents.iter_mut() {
        if agent.get("tier").and_then(Value::as_str) != Some("guardian") {
            continue;
        }
        let id = agent
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        agent["unowned_actionable_ledger_count"] = json!(unowned_actionable_ledger_counts
            .get(&id)
            .copied()
            .unwrap_or(0));
        let (approve, reject, escalate) = guardian_ledger_verdict_totals
            .get(&id)
            .copied()
            .unwrap_or_default();
        agent["ledger_verdict_totals"] = json!({
            "approve": approve,
            "reject": reject,
            "escalate": escalate,
        });
        let (failure_count, event_count) = guardian_ledger_failure_totals
            .get(&id)
            .copied()
            .unwrap_or_default();
        agent["ledger_failure_trend"] = json!({
            "failure_count": failure_count,
            "event_count": event_count,
        });
    }

    let global_contracts: Vec<Value> = contracts_res
        .unwrap_or_default()
        .into_iter()
        .map(|d| {
            let mut obj = d.record;
            obj["revision"] = json!(d.revision);
            obj
        })
        .collect();

    let mut digest_val = match digest_res.ok().flatten() {
        Some(mut d) => {
            d.record["digest_date"] = json!(today_ymd());
            Some(d.record)
        }
        None => None,
    };
    // Reuse the Guardian PR-review telemetry already collected for this
    // overview. Keeping this projection on the Digest avoids another LastDB
    // read or a separate client-side polling path for the Digest view.
    let mut guardian_pr_reviews: Vec<Value> = merged_agents
        .iter()
        .filter(|agent| agent.get("tier").and_then(Value::as_str) == Some("guardian"))
        .filter_map(|agent| {
            let review_age = agent.get("pending_review_age")?;
            let pending_count = review_age.get("pending_count")?.as_u64()?;
            if pending_count == 0 {
                return None;
            }
            let oldest = review_age.get("oldest_pending_review")?;
            Some(json!({
                "guardian_id": agent.get("agent_id").and_then(Value::as_str).unwrap_or("Unknown Guardian"),
                "guardian_name": agent.get("title").and_then(Value::as_str)
                    .or_else(|| agent.get("agent_id").and_then(Value::as_str))
                    .unwrap_or("Unknown Guardian"),
                "pending_count": pending_count,
                "oldest_pending_age_secs": review_age.get("oldest_pending_age_secs").and_then(Value::as_u64),
                "response_window_secs": review_age.get("response_window_secs").and_then(Value::as_u64),
                "overdue": review_age.get("overdue").and_then(Value::as_bool).unwrap_or(false),
                "repo": oldest.get("repo").and_then(Value::as_str).unwrap_or(""),
                "pr_number": oldest.get("pr_number").and_then(Value::as_u64),
                "pr_title": oldest.get("pr_title").and_then(Value::as_str).unwrap_or(""),
                "pr_url": oldest.get("pr_url").and_then(Value::as_str).unwrap_or(""),
            }))
        })
        .collect();
    guardian_pr_reviews.sort_by(|left, right| {
        right
            .get("oldest_pending_age_secs")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .cmp(
                &left
                    .get("oldest_pending_age_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
            .then_with(|| {
                right
                    .get("pending_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .cmp(
                        &left
                            .get("pending_count")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    )
            })
            .then_with(|| {
                left.get("guardian_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(
                        right
                            .get("guardian_name")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
            })
    });
    let pending_autonomy_approvals = pending_autonomy_approvals(&work_items, digest_val.as_ref());
    let autonomy_approval_summary =
        autonomy_approval_age_summary(&pending_autonomy_approvals, now_secs);
    let digest_approval_escalation =
        crate::autonomy::digest_approval_escalation(&pending_autonomy_approvals);
    // The Digest is already part of this overview response. Attach the approval
    // projection that was derived from the existing bounded Work and Digest
    // reads so Digest clients need no extra LastDB request to render it.
    if let Some(digest) = digest_val.as_mut() {
        digest["pending_autonomy_approvals"] = json!(pending_autonomy_approvals);
        digest["autonomy_approval_summary"] = autonomy_approval_summary.clone();
        digest["digest_approval_escalation"] = digest_approval_escalation.clone();
        digest["guardian_pr_reviews"] = json!(guardian_pr_reviews);
        digest["recent_rejections"] = json!(recent_rejections.clone());
        digest["inactive_guardians"] = json!(inactive_guardians);
        digest["unowned_escalation_ledger"] = json!({
            "count": unowned_escalation_ledger_event_count,
            "verdict": "attention_or_rejected",
            "work_owner": "unowned",
            "age_summary": unowned_escalation_ledger_age_summary.clone(),
        });
    }

    let providers = with_provider_fallback_readiness(&providers_res.unwrap_or_default());
    let route_logs = routes_res.unwrap_or_default();
    let router_latency_budget = summarize_latency_budget_breaches(&route_logs);
    let router_provider_health = summarize_provider_health(&route_logs);
    let router_provider_sla_breaches = summarize_provider_sla_breaches(&route_logs);
    let router_provider_telemetry = summarize_provider_telemetry(&route_logs, now_epoch_secs());
    let providers = with_router_provider_health_state(
        &providers,
        &router_provider_health,
        &router_provider_telemetry,
    );
    let router_provider_aggregates =
        summarize_provider_aggregates(&providers, &router_provider_health);
    let router_traffic_summary =
        summarize_router_traffic(&providers, &router_provider_health, &route_logs);
    let router_caller_summary = router_caller_response(&route_logs, &providers);
    let router_provider_error_budget_impact =
        summarize_provider_error_budget_impact(&router_caller_summary);
    let router_provider_summary = compute_router_provider_summary(
        &providers,
        &route_logs,
        &router_latency_budget,
        &router_provider_telemetry,
        &router_provider_error_budget_impact,
    );
    let router_caller_impact_summary = summarize_router_caller_impact(&route_logs);
    let router_provider_fallback_coverage_gaps =
        summarize_provider_fallback_coverage_gaps(&providers, &route_logs);
    let router_recent_failover_decisions = summarize_recent_failover_decisions(&route_logs);
    let router_availability = summarize_router_availability(&providers);
    let router_recommendation = recommend_healthiest_provider(&providers, &route_logs);
    let router_stale_provider_telemetry =
        summarize_stale_provider_telemetry(&route_logs, now_epoch_secs());
    // Keep the original aggregate list for existing API consumers, and expose
    // status-specific sets so the Work tabs can switch synchronously without
    // asking the server for another view of the same indexed batch. Strip the
    // nested `worker_run` from the secondary convenience arrays because full
    // `work_items` in the same payload already carries `worker_run` per item.
    let strip_secondary_worker_run = |item: &Value| -> Value {
        let mut cloned = item.clone();
        if let Some(map) = cloned.as_object_mut() {
            map.remove("worker_run");
        }
        cloned
    };
    let active_work_items: Vec<Value> = work_items
        .iter()
        .filter(|item| {
            !crate::work_index::is_finished(
                item.get("work_status")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        })
        .map(strip_secondary_worker_run)
        .collect();
    let completed_work_items: Vec<Value> = work_items
        .iter()
        .filter(|item| item.get("work_status").and_then(Value::as_str) == Some("completed"))
        .map(strip_secondary_worker_run)
        .collect();
    let rejected_work_items: Vec<Value> = work_items
        .iter()
        .filter(|item| item.get("work_status").and_then(Value::as_str) == Some("rejected"))
        .map(strip_secondary_worker_run)
        .collect();
    let aging_work_count = active_work_items
        .iter()
        .filter(|item| {
            item.get("current_stage_duration")
                .and_then(|duration| duration.get("is_aging"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    // The changes-list position of the latest dashboard changes poll.
    let (changes_stream_id, changes_head) = sup.db.change_watch().position().await;

    let mut response = json!({
        "socket_path": sup.db.socket_path(),
        "head_commit": head_commit,
        "changes_head": changes_head,
        "changes_stream_id": changes_stream_id.unwrap_or_default(),
        "config": cfg_res.ok().flatten().map(|r| r.record).unwrap_or_else(|| json!({})),
        "autonomy": autonomy_state,
        "agents": merged_agents,
        "work_items": work_items,
        "work_status_rollup": work_status_rollup,
        "work_owner_summary": work_owner_summary,
        "guardian_owned_work_rollups": guardian_owned_work_rollups,
        "guardian_review_state_totals": guardian_review_state_totals,
        "unowned_work_item_count": unowned_work_item_ids.len(),
        "unowned_work_item_ids": unowned_work_item_ids,
        "blocker_ownership": blocker_ownership,
        "ledger": ledger,
        "inactive_guardians": inactive_guardians,
        "unowned_linked_work_event_count": unowned_linked_work_event_count,
        "unowned_escalation_ledger_event_count": unowned_escalation_ledger_event_count,
        "ledger_actor_verdict_counts": ledger_actor_verdict_counts,
        "recurring_failure_patterns": recurring_failure_patterns,
        "ledger_next_cursor": ledger_page.next_cursor,
        "ledger_filter_work_item_id": ledger_filter,
        "global_contracts": global_contracts,
        "latest_digest": digest_val,
        "pending_autonomy_approvals": pending_autonomy_approvals,
        "autonomy_approval_summary": autonomy_approval_summary,
        "digest_approval_escalation": digest_approval_escalation,
        "providers": providers,
        "route_logs": route_logs,
        "router_provider_summary": router_provider_summary,
        "router_provider_aggregates": router_provider_aggregates,
        "router_traffic_summary": router_traffic_summary,
        "router_caller_summary": router_caller_summary,
        "router_provider_fallback_coverage_gaps": router_provider_fallback_coverage_gaps,
        "router_recent_failover_decisions": router_recent_failover_decisions,
        "router_latency_budget": router_latency_budget,
        "router_availability": router_availability,
        "router_recommendation": router_recommendation,
        "router_stale_provider_telemetry": router_stale_provider_telemetry,
        "schemas": ALL_CORP_SCHEMAS,
    });
    // Keep the already-large JSON macro below its expansion limit while adding
    // the review-load projection computed from this overview's existing data.
    response["aging_work_threshold_secs"] = json!(crate::worker::WORK_STALE_AFTER_SECS);
    response["aging_work_count"] = json!(aging_work_count);
    response["guardian_review_load_imbalance"] = guardian_review_load_imbalance;
    response["guardian_pr_merge_readiness_totals"] = guardian_pr_merge_readiness_totals;
    response["overdue_guardians"] = json!(overdue_guardians);
    response["guardian_active_work_counts"] = json!(guardian_active_work_counts);
    response["active_work_items"] = json!(active_work_items);
    response["completed_work_items"] = json!(completed_work_items);
    response["rejected_work_items"] = json!(rejected_work_items);
    response["recent_rejections"] = json!(recent_rejections);
    response["unowned_escalation_ledger_age_summary"] = unowned_escalation_ledger_age_summary;
    // Keep this derived map outside the large json! literal so its macro
    // expansion stays below the crate's existing recursion limit.
    response["work_owner_status_rollups"] = json!(work_owner_status_rollups);
    response["work_repository_rollups"] = json!(work_repository_rollups);
    response["router_provider_telemetry"] = json!(router_provider_telemetry);
    response["router_provider_sla_breaches"] = json!(router_provider_sla_breaches);
    // Keep this read-time Router projection outside the already-large overview
    // JSON macro so the response remains below serde_json's macro recursion limit.
    response["router_caller_impact_summary"] = json!(router_caller_impact_summary);
    Json(response).into_response()
}

/// Attach the current route-risk escalation context to caller error-budget
/// summaries. The failure state, affected request count, and failure rate come
/// from the same route logs, so this response adds no lookup or Router state.
fn with_router_caller_escalation_context(
    mut callers: Vec<RouteCallerSummary>,
) -> Vec<RouteCallerSummary> {
    for caller in &mut callers {
        caller.route_risk = if !caller.healthy_route_available {
            "unroutable"
        } else if caller.single_provider || caller.health != "healthy" {
            "degraded"
        } else {
            "all"
        }
        .to_string();
    }
    callers
}

/// Build the caller portion of each Router API response from the already
/// loaded provider and route telemetry. The summary includes each caller's
/// recommended-provider ID and preferred eligible fallback alongside its
/// route-risk escalation context.
fn router_caller_response(route_logs: &[Value], providers: &[Value]) -> Vec<RouteCallerSummary> {
    with_router_caller_escalation_context(summarize_route_callers(route_logs, providers))
}

/// The callers whose recent failures have put their error budget at risk for
/// each provider they currently depend on. This folds the caller view that is
/// already derived from the loaded route logs into the provider summary; it
/// does not add a Router or LastDB read.
#[derive(Clone, Copy, Serialize)]
struct RouterProviderErrorBudgetImpact {
    affected_caller_count: u64,
    at_risk_request_volume: u64,
}

fn summarize_provider_error_budget_impact(
    callers: &[RouteCallerSummary],
) -> HashMap<String, RouterProviderErrorBudgetImpact> {
    let mut impact = HashMap::new();
    for caller in callers {
        if !matches!(caller.error_budget_state.as_str(), "at_risk" | "exhausted") {
            continue;
        }
        let Some(provider) = caller.current_provider.as_ref() else {
            continue;
        };
        let entry = impact
            .entry(provider.clone())
            .or_insert(RouterProviderErrorBudgetImpact {
                affected_caller_count: 0,
                at_risk_request_volume: 0,
            });
        entry.affected_caller_count += 1;
        entry.at_risk_request_volume += caller.request_count;
    }
    impact
}

/// Aggregate per-provider success-rate and avg-latency chips from already-tracked
/// router call history (`attempts_json` on each route log), without adding any
/// new persisted fields. Single O(n) pass over the batch-read providers/logs.
fn with_router_provider_health_state(
    providers: &[Value],
    provider_health: &[ProviderHealthSummary],
    provider_telemetry: &[crate::router::ProviderTelemetrySummary],
) -> Vec<Value> {
    let health_by_provider: HashMap<&str, &ProviderHealthSummary> = provider_health
        .iter()
        .map(|health| (health.provider.as_str(), health))
        .collect();
    let telemetry_by_provider: HashMap<&str, &crate::router::ProviderTelemetrySummary> =
        provider_telemetry
            .iter()
            .map(|telemetry| (telemetry.provider.as_str(), telemetry))
            .collect();

    providers
        .iter()
        .cloned()
        .map(|mut provider| {
            let telemetry = provider
                .get("provider_id")
                .and_then(Value::as_str)
                .and_then(|provider_id| telemetry_by_provider.get(provider_id).copied());
            let health_state = provider
                .get("provider_id")
                .and_then(Value::as_str)
                .map(|provider_id| {
                    provider_health_state(&provider, health_by_provider.get(provider_id).copied())
                })
                .unwrap_or("unavailable");
            if let Some(fields) = provider.as_object_mut() {
                fields.insert("health_state".to_string(), json!(health_state));
                fields.insert(
                    "sample_count".to_string(),
                    json!(telemetry.map(|value| value.sample_count).unwrap_or(0)),
                );
                fields.insert(
                    "last_observed_age".to_string(),
                    json!(telemetry.and_then(|value| value.last_observed_age)),
                );
                fields.insert(
                    "confidence".to_string(),
                    json!(telemetry
                        .map(|value| value.confidence.as_str())
                        .unwrap_or("no_samples")),
                );
            }
            provider
        })
        .collect()
}

fn compute_router_provider_summary(
    providers: &[Value],
    route_logs: &[Value],
    latency_budget: &crate::router::RouterLatencyBudgetSummary,
    provider_telemetry: &[crate::router::ProviderTelemetrySummary],
    error_budget_impact: &HashMap<String, RouterProviderErrorBudgetImpact>,
) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut display_names: HashMap<String, String> = HashMap::new();
    let mut health_states: HashMap<String, String> = HashMap::new();
    let mut request_totals: HashMap<String, u64> = HashMap::new();

    for p in providers {
        let pid = p
            .get("provider_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if pid.is_empty() {
            continue;
        }
        let display_name = p
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or(&pid)
            .to_string();
        order.push(pid.clone());
        request_totals.insert(pid.clone(), crate::router::provider_request_total(p));
        health_states.insert(
            pid.clone(),
            p.get("health_state")
                .and_then(Value::as_str)
                .unwrap_or("unavailable")
                .to_string(),
        );
        display_names.insert(pid, display_name);
    }

    let provider_health: HashMap<String, crate::router::ProviderHealthSummary> =
        summarize_provider_health(route_logs)
            .into_iter()
            .map(|summary| {
                if !display_names.contains_key(&summary.provider) {
                    order.push(summary.provider.clone());
                }
                (summary.provider.clone(), summary)
            })
            .collect();
    let quality_deltas_vec = crate::router::summarize_provider_quality_deltas(route_logs);
    let error_rate_trends: HashMap<String, crate::router::ProviderErrorRateTrend> =
        crate::router::summarize_provider_error_rate_trends(&quality_deltas_vec)
            .into_iter()
            .map(|trend| (trend.provider.clone(), trend))
            .collect();
    let quality_deltas: HashMap<String, crate::router::ProviderQualityDelta> = quality_deltas_vec
        .into_iter()
        .map(|delta| (delta.provider.clone(), delta))
        .collect();
    let latency_trends: HashMap<String, crate::router::ProviderLatencyTrend> =
        crate::router::summarize_provider_latency_trends(route_logs)
            .into_iter()
            .map(|trend| (trend.provider.clone(), trend))
            .collect();
    let traffic_share_trends: HashMap<String, crate::router::ProviderTrafficShareTrend> =
        crate::router::summarize_provider_traffic_share_trends(route_logs)
            .into_iter()
            .map(|trend| (trend.provider.clone(), trend))
            .collect();
    let caller_tier_traffic: HashMap<String, Vec<crate::router::ProviderCallerTierTraffic>> =
        crate::router::summarize_provider_caller_tier_traffic(route_logs)
            .into_iter()
            .fold(HashMap::new(), |mut by_provider, traffic| {
                by_provider
                    .entry(traffic.provider.clone())
                    .or_default()
                    .push(traffic);
                by_provider
            });
    let latency_breaches: HashMap<&str, &crate::router::ProviderLatencyBudgetBreach> =
        latency_budget
            .affected_providers
            .iter()
            .map(|breach| (breach.provider.as_str(), breach))
            .collect();
    let dependents = summarize_provider_dependents(route_logs);
    let telemetry_by_provider: HashMap<&str, &crate::router::ProviderTelemetrySummary> =
        provider_telemetry
            .iter()
            .map(|telemetry| (telemetry.provider.as_str(), telemetry))
            .collect();

    order
        .into_iter()
        .filter_map(|pid| {
            let health = provider_health.get(&pid);
            if display_names.contains_key(&pid) || health.is_some() {
                let request_count = health.map(|value| value.request_count).unwrap_or(0);
                let success_rate_pct = health.map(|value| value.success_rate_pct).unwrap_or(0.0);
                let avg_latency_ms = health.map(|value| value.avg_latency_ms).unwrap_or(0);
                let last_request_at = health.and_then(|value| value.last_request_at.clone());
                let recent_failure_count = health.map(|value| value.recent_failure_count).unwrap_or(0);
                let recent_failure_reason = health.and_then(|value| value.recent_failure_reason.clone());
                let consecutive_failure_streak = health
                    .map(|value| value.consecutive_failure_streak)
                    .unwrap_or(0);
                let recovery_state = health
                    .map(|value| value.recovery_state.as_str())
                    .unwrap_or("recovered");
                let success_rate_slo_budget_pct = health
                    .map(|value| value.success_rate_slo_budget_pct)
                    .unwrap_or(crate::router::ROUTER_SUCCESS_RATE_BUDGET_PCT);
                let success_rate_headroom_pct_points = health
                    .map(|value| value.success_rate_headroom_pct_points)
                    .unwrap_or(0.0);
                let success_rate_slo_breached =
                    health.map(|value| value.success_rate_slo_breached).unwrap_or(false);
                let latency_slo_budget_ms = health
                    .map(|value| value.latency_slo_budget_ms)
                    .unwrap_or(crate::router::ROUTER_LATENCY_BUDGET_MS);
                let latency_headroom_ms = health
                    .map(|value| value.latency_headroom_ms)
                    .unwrap_or(crate::router::ROUTER_LATENCY_BUDGET_MS as i64);
                let latency_slo_breached =
                    health.map(|value| value.latency_slo_breached).unwrap_or(false);
                let slo_breach_cause = health.and_then(|value| value.slo_breach_cause.clone());
                let quality_regression = quality_deltas.get(&pid);
                let error_rate_trend = error_rate_trends.get(&pid);
                let latency_trend = latency_trends.get(&pid).cloned().unwrap_or(
                    crate::router::ProviderLatencyTrend {
                        provider: pid.clone(),
                        state: "stable",
                        recent_avg_latency_ms: None,
                        baseline_avg_latency_ms: None,
                        latency_delta_ms: None,
                        recent_sample_size: 0,
                        baseline_sample_size: 0,
                    },
                );
                let traffic_share_trend = traffic_share_trends.get(&pid).cloned().unwrap_or(
                    crate::router::ProviderTrafficShareTrend {
                        provider: pid.clone(),
                        current_share_pct: 0.0,
                        baseline_share_pct: 0.0,
                        share_delta_pct_points: 0.0,
                        recent_sample_size: 0,
                        baseline_sample_size: 0,
                        concentration_increasing: false,
                    },
                );
                let latency_breach = latency_breaches.get(pid.as_str());
                let dependent_caller_ids = dependents.get(&pid).cloned().unwrap_or_default();
                let telemetry = telemetry_by_provider.get(pid.as_str()).copied();
                let impact = error_budget_impact.get(&pid).copied().unwrap_or(
                    RouterProviderErrorBudgetImpact {
                        affected_caller_count: 0,
                        at_risk_request_volume: 0,
                    },
                );
                Some(json!({
                    "provider_id": pid,
                    "display_name": display_names.get(&pid).cloned().unwrap_or_else(|| pid.clone()),
                    "health_state": health_states.get(&pid).cloned().unwrap_or_else(|| "degraded".to_string()),
                    "success_rate_pct": success_rate_pct,
                    "avg_latency_ms": avg_latency_ms,
                    "sample_size": request_count,
                    "sample_count": telemetry.map(|value| value.sample_count).unwrap_or(0),
                    "last_observed_age": telemetry.and_then(|value| value.last_observed_age),
                    "confidence": telemetry.map(|value| value.confidence.as_str()).unwrap_or("no_samples"),
                    "request_count": request_count,
                    "total_request_count": request_totals.get(&pid).copied().unwrap_or(0),
                    "last_request_at": last_request_at,
                    "recent_failure_count": recent_failure_count,
                    "recent_failure_reason": recent_failure_reason,
                    "has_recent_failures": recent_failure_count > 0,
                    "consecutive_failure_streak": consecutive_failure_streak,
                    "recovery_state": recovery_state,
                    "quality_regression": quality_regression,
                    "error_rate_trend": error_rate_trend,
                    "latency_trend": latency_trend,
                    "traffic_share_trend": traffic_share_trend,
                    "caller_tier_traffic": caller_tier_traffic.get(&pid).cloned().unwrap_or_default(),
                    "latency_budget_ms": latency_budget.budget_ms,
                    "latency_budget_exceeded": latency_breach.is_some(),
                    "latest_over_budget_latency_ms": latency_breach.map(|breach| breach.observed_latency_ms),
                    "current_dependent_caller_count": dependent_caller_ids.len() as u64,
                    "current_dependent_caller_ids": dependent_caller_ids,
                    "error_budget_impact": impact,
                    "success_rate_slo_budget_pct": success_rate_slo_budget_pct,
                    "success_rate_headroom_pct_points": success_rate_headroom_pct_points,
                    "success_rate_slo_breached": success_rate_slo_breached,
                    "latency_slo_budget_ms": latency_slo_budget_ms,
                    "latency_headroom_ms": latency_headroom_ms,
                    "latency_slo_breached": latency_slo_breached,
                    "slo_breach_cause": slo_breach_cause,
                }))
            } else {
                None
            }
        })
        .collect()
}

#[derive(Deserialize)]
struct ChangesQuery {
    /// The agent whose detail page the tab shows.
    agent: Option<String>,
    /// Sent only by tabs still running the previous page script (before a reload).
    after: Option<u64>,
}

async fn api_changes(
    State(sup): State<CompanySupervisor>,
    Query(q): Query<ChangesQuery>,
) -> impl IntoResponse {
    // Page versions (counters only, see `change_watch.rs`): one upstream changes poll
    // (reused for `POLL_REUSE`) serves every tab, and a page's version moves only when a
    // schema or hash that page read was written. The overview also moves every 30 s so its
    // server-computed ages and GitHub PR state stay current with no writes; AgentState
    // heartbeats (about 10 a minute) reach it through that 30 s step instead of a reload
    // per heartbeat. The selected agent's page still reloads on its own AgentState writes.
    let mut pages = vec![
        PageSpec {
            key: "overview".to_string(),
            bucket_secs: OVERVIEW_REFRESH_SECS,
            ignore_schemas: &[SCHEMA_AGENT_STATE],
        },
        PageSpec {
            key: "roster".to_string(),
            bucket_secs: OVERVIEW_REFRESH_SECS,
            ignore_schemas: &[SCHEMA_AGENT_STATE],
        },
        PageSpec {
            key: "shipped".to_string(),
            bucket_secs: SHIPPED_REFRESH_SECS,
            ignore_schemas: &[],
        },
    ];
    if let Some(agent) = q.agent.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        pages.push(PageSpec {
            key: format!("agent:{}", agent),
            bucket_secs: 0,
            ignore_schemas: &[],
        });
    }
    match sup
        .db
        .change_watch()
        .page_versions(&sup.db, &pages, ALL_CORP_SCHEMAS)
        .await
    {
        Ok((versions, id, head)) => {
            // A tab opened before page versions still sends `after` (the head its overview
            // load saw) and reloads every page when `changed` is true. Answer from the
            // overview + shipped versions instead of "anything was written", so those tabs
            // reload only when their pages moved. See `legacy_changed`.
            let combined = format!(
                "{}|{}",
                versions.get("overview").map(String::as_str).unwrap_or(""),
                versions.get("shipped").map(String::as_str).unwrap_or("")
            );
            let changed = legacy_changed(head, &combined, q.after);
            let mut body = json!({
                "id": id.unwrap_or_default(),
                "head": head,
                "pages": versions,
            });
            if let Some(changed) = changed {
                body["changed"] = json!(changed);
            }
            Json(body).into_response()
        }
        Err(e) => err_response(e).into_response(),
    }
}

/// Overview + shipped versions seen at each changes head (version strings only, no
/// records). Capped; the oldest heads drop first.
const LEGACY_VERSION_HEADS: usize = 1024;

fn legacy_versions() -> &'static std::sync::Mutex<std::collections::BTreeMap<u64, String>> {
    static V: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeMap<u64, String>>> =
        std::sync::OnceLock::new();
    V.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

/// `changed` for an old-script tab that loaded at head `after`: compare the current
/// overview + shipped versions with the versions at the latest recorded head <= `after`.
/// Versions only grow, so a page that moved after `after` always differs; a write between
/// that recorded head and `after` can give one extra reload, never a missed one. With no
/// recorded head <= `after`, fall back to "anything was written".
fn legacy_changed(head: u64, combined: &str, after: Option<u64>) -> Option<bool> {
    let mut map = legacy_versions().lock().unwrap_or_else(|e| e.into_inner());
    map.entry(head).or_insert_with(|| combined.to_string());
    while map.len() > LEGACY_VERSION_HEADS {
        let Some(first) = map.keys().next().copied() else {
            break;
        };
        map.remove(&first);
    }
    let after = after?;
    Some(match map.range(..=after).next_back() {
        Some((_, then)) => then != combined,
        None => head > after,
    })
}

/// Dashboard GET requests run in a read context that records which schemas and hashes the
/// page read, so `/api/changes` can version it (see `change_watch.rs`).
async fn dashboard_read_ctx(
    State(sup): State<CompanySupervisor>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if req.method() != axum::http::Method::GET {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    let page = match path.as_str() {
        "/api/overview" => Some("overview".to_string()),
        "/api/roster" => Some("roster".to_string()),
        "/api/shipped" => Some("shipped".to_string()),
        p => p
            .strip_prefix("/api/agents/")
            .filter(|id| !id.is_empty() && !id.contains('/'))
            .map(|id| {
                let id = percent_decode(id);
                format!("agent:{}", id)
            }),
    };
    let ctx = ReadCtx::default();
    let deps = ctx.deps.clone();
    let resp = READ_CTX.scope(ctx, next.run(req)).await;
    if let Some(page) = page {
        if resp.status().is_success() {
            let deps = deps.lock().map(|d| d.clone()).unwrap_or_default();
            sup.db.change_watch().record_page_deps(&page, deps);
        }
    }
    resp
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn api_agent_detail(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let thread_id = format!("founder--{}", id);
    let agent_keys = [
        (SCHEMA_AGENT_REGISTRY, id.as_str(), None),
        (SCHEMA_AGENT_STATE, id.as_str(), None),
    ];
    let (keyed_res, docs_res, thread_res, inbox_res, ledger_res) = tokio::join!(
        sup.db.read_keys(&agent_keys),
        sup.db.read_range(SCHEMA_AGENT_DOC, &id, None, None, 30),
        sup.db
            .read_range(SCHEMA_COMM_MESSAGE, &thread_id, None, Some("thread_id"), 60),
        sup.db.read_range(SCHEMA_COMM_MESSAGE, &id, None, None, 30),
        sup.db
            .read_range(SCHEMA_ACTION_LEDGER, &id, None, Some("actor_id"), 45),
    );

    let (reg_res, st_res) = split_two(keyed_res);
    let Some(reg) = reg_res.ok().flatten() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": "not_found", "message": format!("agent {} not found", id) } })),
        )
            .into_response();
    };

    let mut thread_chronological: Vec<Value> = thread_res
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.record)
        .collect();
    thread_chronological.reverse();

    let inter_agent_inbox: Vec<Value> = inbox_res
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.record)
        .filter(|m| m.get("sender_id").and_then(|v| v.as_str()) != Some("FOUNDER"))
        .collect();

    let raw_docs = docs_res.unwrap_or_default();
    let self_loops = crate::schedules::extract_loops_from_docs(&raw_docs);
    let docs: Vec<Value> = raw_docs
        .into_iter()
        .map(|d| {
            let mut r = d.record;
            r["revision"] = json!(d.revision);
            r
        })
        .collect();

    let ledger: Vec<Value> = ledger_res
        .unwrap_or_default()
        .into_iter()
        .map(|l| {
            let mut r = l.record;
            r["revision"] = json!(l.revision);
            add_ledger_event_timestamp(&mut r);
            r
        })
        .collect();

    Json(json!({
        "agent_id": id,
        "registry": reg.record,
        "state": st_res.ok().flatten().map(|s| s.record).unwrap_or_else(|| json!({})),
        "self_loops": self_loops,
        "docs": docs,
        "thread": thread_chronological,
        "inter_agent_inbox": inter_agent_inbox,
        "ledger": ledger,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ChatReq {
    message: String,
    #[serde(default)]
    use_llm: bool,
}

async fn api_agent_chat(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
    Json(body): Json<ChatReq>,
) -> impl IntoResponse {
    if body.message.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "code": "empty_message", "message": "message is required" } })),
        )
            .into_response();
    }
    match sup.talk_to_agent(&id, &body.message, body.use_llm).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_agent_chat_cancel(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cancelled = sup.cancel_agent_chat(&id).await;
    Json(json!({ "agent_id": id, "cancelled": cancelled }))
}

async fn api_agent_wake(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match sup.run_single_agent_cycle(&id, true).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_agent_toggle(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match sup.toggle_agent_pause(&id).await {
        Ok(status) => Json(json!({ "agent_id": id, "status": status })).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct AgentLoopActionReq {
    action: String,
    loop_id: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    cadence: Option<String>,
    #[serde(default)]
    self_prompt: Option<String>,
}

async fn api_agent_loops_action(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
    Json(req): Json<AgentLoopActionReq>,
) -> impl IntoResponse {
    match req.action.as_str() {
        "run_now" => {
            let results = crate::schedules::run_due_self_wakeups(&sup, &id, Some(&req.loop_id)).await;
            let loops = crate::schedules::read_agent_loops(&sup.db, &id).await;
            Json(json!({ "ok": true, "results": results, "self_loops": loops })).into_response()
        }
        "toggle" => match crate::schedules::toggle_or_delete_agent_loop(&sup, &id, &req.loop_id, false, "FOUNDER").await {
            Ok(loops) => Json(json!({ "ok": true, "self_loops": loops })).into_response(),
            Err(e) => err_response(e).into_response(),
        },
        "delete" => match crate::schedules::toggle_or_delete_agent_loop(&sup, &id, &req.loop_id, true, "FOUNDER").await {
            Ok(loops) => Json(json!({ "ok": true, "self_loops": loops })).into_response(),
            Err(e) => err_response(e).into_response(),
        },
        "upsert" => {
            let raw_cad = req.cadence.as_deref().unwrap_or("1h");
            let (secs, label) = crate::schedules::parse_duration_secs(raw_cad).unwrap_or((3600, "1h".to_string()));
            let mode = req.mode.as_deref().unwrap_or("recurring");
            let prompt = req.self_prompt.as_deref().unwrap_or("");
            if prompt.trim().is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": { "code": "empty_prompt", "message": "self_prompt is required" } })),
                )
                    .into_response();
            }
            match crate::schedules::upsert_agent_loop(&sup, &id, &req.loop_id, mode, secs, &label, prompt, "FOUNDER").await {
                Ok(_) => {
                    let loops = crate::schedules::read_agent_loops(&sup.db, &id).await;
                    Json(json!({ "ok": true, "self_loops": loops })).into_response()
                }
                Err(e) => err_response(e).into_response(),
            }
        }
        other => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "code": "bad_action", "message": format!("unknown loop action '{}'", other) } })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct UpsertDocReq {
    doc_slug: String,
    title: String,
    doc_kind: Option<String>,
    body_markdown: String,
}

async fn api_agent_upsert_doc(
    State(sup): State<CompanySupervisor>,
    Path(owner_id): Path<String>,
    Json(req): Json<UpsertDocReq>,
) -> impl IntoResponse {
    let kind = req.doc_kind.unwrap_or_else(|| "memory".to_string());
    match sup
        .upsert_doc(
            &owner_id,
            req.doc_slug.trim(),
            req.title.trim(),
            &kind,
            &req.body_markdown,
            "FOUNDER",
        )
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct HireApiReq {
    agent_id: Option<String>,
    title: Option<String>,
    domain: String,
    owned_repos: Option<Vec<String>>,
    mission: Option<String>,
    cadence_seconds: Option<u64>,
}

async fn api_hire_agent(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<HireApiReq>,
) -> impl IntoResponse {
    let mut spec = default_guardian_spec_for_domain(&req.domain);
    if let Some(id) = req.agent_id.filter(|s| !s.trim().is_empty()) {
        spec.agent_id = id.trim().to_string();
    }
    if let Some(t) = req.title.filter(|s| !s.trim().is_empty()) {
        spec.title = t.trim().to_string();
    }
    if let Some(repos) = req.owned_repos.filter(|r| !r.is_empty()) {
        spec.owned_repos = repos;
    }
    if let Some(m) = req.mission.filter(|s| !s.trim().is_empty()) {
        spec.mission = m.trim().to_string();
    }
    if let Some(c) = req.cadence_seconds {
        spec.cadence_seconds = c.max(15);
    }

    let _ = HireSpec { ..spec.clone() };
    match sup.hire_agent(spec, "FOUNDER").await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct RouterFailureContext {
    provider: String,
    endpoint: String,
    error: String,
    timestamp: String,
}

#[derive(Deserialize)]
struct CreateWorkRequest {
    #[serde(flatten)]
    work: NewWorkRequest,
    #[serde(default)]
    router_failure: Option<RouterFailureContext>,
}

fn router_failure_context_block(context: &RouterFailureContext) -> String {
    format!(
        "Router failure context:\n- Provider: {}\n- Endpoint: {}\n- Error: {}\n- Timestamp: {}",
        context.provider.trim(),
        context.endpoint.trim(),
        context.error.trim(),
        context.timestamp.trim(),
    )
}

async fn api_create_work(
    State(sup): State<CompanySupervisor>,
    Json(mut req): Json<CreateWorkRequest>,
) -> impl IntoResponse {
    if let Some(context) = req.router_failure.as_ref() {
        let context_block = router_failure_context_block(context);
        if !req.work.summary.contains(&context_block) {
            if !req.work.summary.trim().is_empty() {
                req.work.summary.push_str("\n\n");
            }
            req.work.summary.push_str(&context_block);
        }
    }

    match sup.create_work_item(req.work).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct WorkActionReq {
    action: String,
    note: Option<String>,
}

async fn api_work_action(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
    Json(req): Json<WorkActionReq>,
) -> impl IntoResponse {
    match sup.act_on_work_item(&id, &req.action, req.note).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize, Default)]
struct DismissWorkReq {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

async fn read_work_and_run(
    sup: &CompanySupervisor,
    item_id: &str,
) -> Result<(Option<StoredRecord>, Option<StoredRecord>), LastDbError> {
    let keys = [
        (SCHEMA_WORK_ITEM, item_id, None),
        (SCHEMA_WORKER_RUN, item_id, None),
    ];
    let (work_res, run_res) = split_two(sup.db.read_keys(&keys).await);
    Ok((work_res?, run_res?))
}

async fn cleanup_worktree_dir_if_safe(wt_raw: &str) -> bool {
    let wt = wt_raw.trim();
    let wt_path = std::path::Path::new(wt);
    if wt.is_empty()
        || wt == "cross-repo-audit"
        || wt.contains("..")
        || !crate::config_env::is_managed_worktree_path(wt_path)
    {
        return false;
    }
    if crate::config_env::refuse_install_tree(wt_path, "dismiss worktree cleanup").is_err() {
        return false;
    }
    if !wt_path.is_dir() {
        return false;
    }
    tokio::fs::remove_dir_all(wt_path).await.is_ok()
}

async fn api_work_retry(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let item_id = id.trim().to_string();
    let (work_opt, run_opt) = match read_work_and_run(&sup, &item_id).await {
        Ok(pair) => pair,
        Err(e) => return err_response(e).into_response(),
    };
    let Some(work_rec) = work_opt else {
        return err_response(LastDbError {
            status: 404,
            code: "not_found".to_string(),
            message: format!("work item {} not found", item_id),
            index: None,
            reason: None,
        })
        .into_response();
    };
    if crate::agent_tools::is_managed_work(&work_rec.record) {
        return err_response(LastDbError {
            status: 409,
            code: "agent_runtime_owned".into(),
            message: "Use the owning agent's scoped management tools for this work".into(),
            index: None,
            reason: None,
        })
        .into_response();
    }
    let owner_agent = work_rec
        .record
        .get("owner_agent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let prev_status = work_rec
        .record
        .get("work_status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let now = now_rfc3339();

    let updated_work = match sup
        .db
        .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |existing| {
            let mut r = existing
                .map(|e| e.record.clone())
                .unwrap_or_else(|| json!({ "item_id": item_id }));
            r["work_status"] = json!("active");
            r["finished"] = json!(false);
            r["finished_at"] = Value::Null;
            r["updated_at"] = json!(now);
            r
        })
        .await
    {
        Ok((stored, _)) => stored.record,
        Err(e) => return err_response(e).into_response(),
    };

    let updated_run = if run_opt.is_some() {
        match sup
            .db
            .upsert_with(SCHEMA_WORKER_RUN, &item_id, None, |existing| {
                let mut r = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({ "item_id": item_id }));
                r["exec_stage"] = json!("queued");
                r["last_error"] = json!("");
                r["updated_at"] = json!(now);
                r
            })
            .await
        {
            Ok((stored, _)) => Some(stored.record),
            Err(e) => return err_response(e).into_response(),
        }
    } else {
        None
    };

    if let Err(e) = sup
        .log_ledger(
            "FOUNDER",
            "WORK_RETRY_TRIGGERED",
            &item_id,
            "info",
            &format!("Founder triggered UI retry for {}", item_id),
            json!({
                "item_id": item_id,
                "owner_agent": owner_agent,
                "previous_status": prev_status,
            }),
        )
        .await
    {
        return err_response(e).into_response();
    }

    let bg_sup = sup.clone();
    let bg_owner = owner_agent.clone();
    tokio::spawn(async move {
        if !bg_owner.is_empty() {
            bg_sup.wake_agent(&bg_owner).await;
        } else {
            bg_sup.wake_agent("CEO").await;
        }
        let _ = crate::autonomy::run_manual_autonomy_pass(&bg_sup).await;
    });

    Json(json!({
        "ok": true,
        "item_id": item_id,
        "work_item": updated_work,
        "worker_run": updated_run,
    }))
    .into_response()
}

async fn api_work_dismiss(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
    body: Option<Json<DismissWorkReq>>,
) -> impl IntoResponse {
    let item_id = id.trim().to_string();
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let (work_opt, run_opt) = match read_work_and_run(&sup, &item_id).await {
        Ok(pair) => pair,
        Err(e) => return err_response(e).into_response(),
    };
    let Some(work_rec) = work_opt else {
        return err_response(LastDbError {
            status: 404,
            code: "not_found".to_string(),
            message: format!("work item {} not found", item_id),
            index: None,
            reason: None,
        })
        .into_response();
    };

    if crate::agent_tools::is_managed_work(&work_rec.record) {
        return err_response(LastDbError {
            status: 409,
            code: "agent_runtime_owned".into(),
            message: "Use the owning agent's scoped management tools for this work".into(),
            index: None,
            reason: None,
        })
        .into_response();
    }

    let reason = req
        .reason
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let note = req.note.as_deref().map(str::trim).unwrap_or("").to_string();
    let next_status = if reason == "resolved_upstream" {
        "completed"
    } else {
        "rejected"
    };
    let summary = work_rec
        .record
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let now = now_rfc3339();

    if next_status == "rejected" {
        crate::human_gates::close_dismissed_work_item_papercut(&sup, &item_id, &summary).await;
    }

    let wt_removed = match run_opt
        .as_ref()
        .and_then(|r| r.record.get("worktree_path"))
        .and_then(Value::as_str)
    {
        Some(wt) => cleanup_worktree_dir_if_safe(wt).await,
        None => false,
    };

    let updated_work = match sup
        .db
        .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |existing| {
            let mut r = existing
                .map(|e| e.record.clone())
                .unwrap_or_else(|| json!({ "item_id": item_id }));
            r["work_status"] = json!(next_status);
            r["finished"] = json!(true);
            r["finished_at"] = json!(now);
            r["updated_at"] = json!(now);
            let extra_note = if !note.is_empty() {
                note.clone()
            } else if reason == "resolved_upstream" {
                "Dismissed from UI (resolved_upstream)".to_string()
            } else {
                String::new()
            };
            if !extra_note.is_empty() {
                let prev = r
                    .get("cto_notes")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                r["cto_notes"] = json!(if prev.is_empty() {
                    extra_note
                } else {
                    format!("{} · {}", prev, extra_note)
                });
            }
            r
        })
        .await
    {
        Ok((stored, _)) => stored.record,
        Err(e) => return err_response(e).into_response(),
    };

    let updated_run = if run_opt.is_some() {
        match sup
            .db
            .upsert_with(SCHEMA_WORKER_RUN, &item_id, None, |existing| {
                let mut r = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({ "item_id": item_id }));
                r["exec_stage"] = json!("cancelled");
                r["worktree_path"] = json!("");
                r["updated_at"] = json!(now);
                if next_status == "completed"
                    && r.get("signal_output")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty())
                {
                    r["signal_output"] = json!("Resolved upstream (dismissed from UI)");
                }
                r
            })
            .await
        {
            Ok((stored, _)) => Some(stored.record),
            Err(e) => return err_response(e).into_response(),
        }
    } else {
        None
    };

    if let Err(e) = sup
        .log_ledger(
            "FOUNDER",
            "WORK_DISMISSED",
            &item_id,
            "info",
            &format!("Founder dismissed {} from UI", item_id),
            json!({
                "item_id": item_id,
                "reason": reason,
                "work_status": next_status,
                "worktree_removed": wt_removed,
            }),
        )
        .await
    {
        return err_response(e).into_response();
    }

    Json(json!({
        "ok": true,
        "item_id": item_id,
        "work_item": updated_work,
        "worker_run": updated_run,
        "worktree_removed": wt_removed,
    }))
    .into_response()
}

async fn api_compile_digest(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match sup.compile_daily_digest("FOUNDER").await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct ConfigUpdateReq {
    credit_mode: Option<String>,
    auto_hire_guardians: Option<bool>,
}

async fn api_update_config(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<ConfigUpdateReq>,
) -> impl IntoResponse {
    match sup
        .update_config(req.credit_mode, req.auto_hire_guardians)
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_router_state(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let (p_res, r_res) = tokio::join!(
        sup.router.list_providers_detailed(),
        sup.router.list_route_logs(40),
    );
    match p_res {
        Ok(providers) => {
            let providers = with_provider_fallback_readiness(&providers);
            let route_logs = r_res.unwrap_or_default();
            let router_latency_budget = summarize_latency_budget_breaches(&route_logs);
            let router_provider_health = summarize_provider_health(&route_logs);
            let router_provider_sla_breaches = summarize_provider_sla_breaches(&route_logs);
            let router_provider_telemetry =
                summarize_provider_telemetry(&route_logs, now_epoch_secs());
            let providers = with_router_provider_health_state(
                &providers,
                &router_provider_health,
                &router_provider_telemetry,
            );
            let router_provider_aggregates =
                summarize_provider_aggregates(&providers, &router_provider_health);
            let router_traffic_summary =
                summarize_router_traffic(&providers, &router_provider_health, &route_logs);
            let router_caller_summary = router_caller_response(&route_logs, &providers);
            let router_provider_error_budget_impact =
                summarize_provider_error_budget_impact(&router_caller_summary);
            let router_provider_summary = compute_router_provider_summary(
                &providers,
                &route_logs,
                &router_latency_budget,
                &router_provider_telemetry,
                &router_provider_error_budget_impact,
            );
            let router_caller_impact_summary = summarize_router_caller_impact(&route_logs);
            let router_provider_fallback_coverage_gaps =
                summarize_provider_fallback_coverage_gaps(&providers, &route_logs);
            let router_recent_failover_decisions = summarize_recent_failover_decisions(&route_logs);
            let router_availability = summarize_router_availability(&providers);
            let router_recommendation = recommend_healthiest_provider(&providers, &route_logs);
            let router_stale_provider_telemetry =
                summarize_stale_provider_telemetry(&route_logs, now_epoch_secs());
            Json(json!({
                "providers": providers,
                "route_logs": route_logs,
                "router_provider_summary": router_provider_summary,
                "router_provider_sla_breaches": router_provider_sla_breaches,
                "router_provider_telemetry": router_provider_telemetry,
                "router_provider_aggregates": router_provider_aggregates,
                "router_traffic_summary": router_traffic_summary,
                "router_caller_summary": router_caller_summary,
                "router_caller_impact_summary": router_caller_impact_summary,
                "router_provider_fallback_coverage_gaps": router_provider_fallback_coverage_gaps,
                "router_recent_failover_decisions": router_recent_failover_decisions,
                "router_latency_budget": router_latency_budget,
                "router_availability": router_availability,
                "router_recommendation": router_recommendation,
                "router_stale_provider_telemetry": router_stale_provider_telemetry,
            }))
            .into_response()
        }
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct ProbeReq {
    provider_id: Option<String>,
}

async fn api_router_probe(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<ProbeReq>,
) -> impl IntoResponse {
    let target = req.provider_id.unwrap_or_else(|| "all".to_string());
    if target == "all" || target.trim().is_empty() {
        match sup.router.probe_all().await {
            Ok(providers) => Json(json!({ "providers": providers })).into_response(),
            Err(e) => err_response(e).into_response(),
        }
    } else {
        match sup.router.probe_provider(target.trim()).await {
            Ok(provider) => Json(json!({ "provider": provider })).into_response(),
            Err(e) => err_response(e).into_response(),
        }
    }
}

#[derive(Deserialize)]
struct OrderReq {
    order: Vec<String>,
}

async fn api_router_order(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<OrderReq>,
) -> impl IntoResponse {
    match sup.router.reorder(&req.order).await {
        Ok(providers) => Json(json!({ "providers": providers })).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct ProviderUpdateReq {
    action: String,
    note: Option<String>,
    fast_model: Option<String>,
    normal_model: Option<String>,
    hard_model: Option<String>,
}

async fn api_router_provider_update(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
    Json(req): Json<ProviderUpdateReq>,
) -> impl IntoResponse {
    match sup
        .router
        .update_provider(
            &id,
            &req.action,
            req.note,
            req.fast_model,
            req.normal_model,
            req.hard_model,
        )
        .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

#[derive(Deserialize)]
struct DispatchTestReq {
    tier: Option<String>,
    prompt: String,
}

async fn api_router_dispatch(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<DispatchTestReq>,
) -> impl IntoResponse {
    let tier = req.tier.unwrap_or_else(|| "normal".to_string());
    match sup
        .router
        .dispatch("FOUNDER_TEST", &tier, req.prompt.trim(), 55_000)
        .await
    {
        Ok(res) => Json(json!(res)).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_update_autonomy(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<crate::autonomy::AutonomyUpdateReq>,
) -> impl IntoResponse {
    match crate::autonomy::update_autonomy_state(&sup, req).await {
        Ok(st) => Json(json!({ "autonomy": st })).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_autonomy_tick(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::autonomy::run_manual_autonomy_pass(&sup).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_get_kpis(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::kpi_targets::compute_kpi_scorecard(&sup.db).await {
        Ok(scorecard) => Json(json!(scorecard)).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_update_kpis(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<crate::kpi_targets::KpiTargetsUpdateReq>,
) -> impl IntoResponse {
    match crate::kpi_targets::update_kpi_targets(&sup, req).await {
        Ok(scorecard) => Json(json!(scorecard)).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_self_improve_now(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::autonomy::run_ceo_recursive_self_improvement(&sup, true).await {
        Ok(Some(work)) => Json(json!({ "started": true, "work_item": work })).into_response(),
        Ok(None) => Json(json!({
            "started": false,
            "reason": "A last-corp self-improvement cycle is already running in flight (single-flight guard active)."
        }))
        .into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_list_north_stars(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let goals = crate::north_star::list_north_stars(&sup.db).await;
    Json(json!({ "north_stars": goals })).into_response()
}

async fn api_upsert_north_star(
    State(sup): State<CompanySupervisor>,
    Json(goal): Json<crate::north_star::NorthStarGoal>,
) -> impl IntoResponse {
    match crate::north_star::upsert_north_star(&sup, goal, "FOUNDER").await {
        Ok(goals) => Json(json!({ "ok": true, "north_stars": goals })).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_drive_north_star(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::north_star::run_proactive_north_star_driver(&sup, true).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_list_qualifications(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let dossiers = crate::qualification_runner::list_qualification_dossiers(&sup.db).await;
    Json(json!({ "count": dossiers.len(), "dossiers": dossiers })).into_response()
}

#[derive(Deserialize, Default)]
struct RunQualificationReq {
    slug: Option<String>,
}

async fn api_run_qualifications(
    State(sup): State<CompanySupervisor>,
    body: Option<Json<RunQualificationReq>>,
) -> impl IntoResponse {
    let slug = body.and_then(|Json(r)| r.slug);
    let res = crate::qualification_runner::run_isolated_qualification_pass(
        &sup,
        slug.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    )
    .await;
    Json(res).into_response()
}

async fn api_list_alerts(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let surfaces = crate::rollout_chains::read_live_alert_matrix(&sup.db).await;
    Json(json!({ "surfaces": surfaces })).into_response()
}

async fn api_run_alerts(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let surfaces = crate::rollout_chains::run_live_production_signal_intake(&sup, true).await;
    Json(json!({ "surfaces": surfaces })).into_response()
}

async fn api_get_ecosystem_dogfood(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let report = crate::ecosystem_dogfood::read_latest_ecosystem_dogfood(&sup.db).await;
    Json(json!({ "report": report })).into_response()
}

async fn api_run_ecosystem_dogfood(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    let report = crate::ecosystem_dogfood::run_ecosystem_journey_dogfood(&sup, true).await;
    Json(json!({ "report": report })).into_response()
}

async fn api_get_github_quota() -> impl IntoResponse {
    let quota = crate::github_budget::get_rate_limit_snapshot().await;
    Json(quota).into_response()
}

#[derive(Deserialize)]
struct CreateWorkChainReq {
    steps: Vec<crate::rollout_chains::ChainStepSpec>,
    requested_by: Option<String>,
}

async fn api_create_work_chain(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<CreateWorkChainReq>,
) -> impl IntoResponse {
    let actor = req
        .requested_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("FOUNDER");
    match crate::rollout_chains::create_rollout_chain(&sup, req.steps, actor).await {
        Ok(items) => Json(json!({ "ok": true, "items": items })).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_get_war_room(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::war_room::get_war_room_state(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_war_room_discuss(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<crate::war_room::WarRoomDiscussReq>,
) -> impl IntoResponse {
    match crate::war_room::run_war_room_discuss(&sup, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_war_room_approve_plan(
    State(sup): State<CompanySupervisor>,
    body: Option<Json<crate::war_room::WarRoomApproveReq>>,
) -> impl IntoResponse {
    let req = body
        .map(|Json(r)| r)
        .unwrap_or(crate::war_room::WarRoomApproveReq {
            plan_id: None,
            task_indices: None,
        });
    match crate::war_room::approve_war_room_plan(&sup, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_get_decision_deck(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::decision_deck::build_decision_deck(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_decision_deck_act(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<crate::decision_deck::DecisionActReq>,
) -> impl IntoResponse {
    match crate::decision_deck::act_on_decision_card(&sup, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_get_company_floor(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::decision_deck::build_company_floor(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_list_spectator(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::spectator::list_spectator_sessions(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_inspect_spectator(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match crate::spectator::inspect_spectator_item(&sup, &id).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_nudge_spectator(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
    Json(req): Json<crate::spectator::SpectatorNudgeReq>,
) -> impl IntoResponse {
    match crate::spectator::nudge_spectator_item(&sup, &id, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_get_project_readiness(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::launch_pipeline::compute_project_readiness(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_promote_project_readiness(
    State(sup): State<CompanySupervisor>,
    Path(slug): Path<String>,
    body: Option<Json<crate::launch_pipeline::PromoteProjectReq>>,
) -> impl IntoResponse {
    let req = body
        .map(|Json(r)| r)
        .unwrap_or(crate::launch_pipeline::PromoteProjectReq {
            target_status: None,
            reason: None,
            public_text: None,
        });
    match crate::launch_pipeline::promote_project_with_pipeline(&sup, &slug, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_list_bakeoffs(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::arena::list_bakeoffs(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_start_bakeoff(
    State(sup): State<CompanySupervisor>,
    Json(req): Json<crate::arena::StartBakeoffReq>,
) -> impl IntoResponse {
    match crate::arena::start_bakeoff(&sup, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_pick_bakeoff(
    State(sup): State<CompanySupervisor>,
    Path(id): Path<String>,
    Json(req): Json<crate::arena::PickBakeoffReq>,
) -> impl IntoResponse {
    match crate::arena::pick_bakeoff_winner(&sup, &id, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_get_scorecards(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::arena::compute_guardian_scorecards(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_get_chaos_dogfood(State(sup): State<CompanySupervisor>) -> impl IntoResponse {
    match crate::arena::get_latest_chaos_sprint(&sup).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}

async fn api_run_chaos_dogfood(
    State(sup): State<CompanySupervisor>,
    body: Option<Json<crate::arena::ChaosSprintReq>>,
) -> impl IntoResponse {
    let req = body
        .map(|Json(r)| r)
        .unwrap_or(crate::arena::ChaosSprintReq {
            target: None,
            auto_dispatch_fixes: None,
        });
    match crate::arena::run_chaos_dogfood_sprint(&sup, req).await {
        Ok(val) => Json(val).into_response(),
        Err(e) => err_response(e).into_response(),
    }
}
