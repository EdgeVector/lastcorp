use crate::autonomy::{read_autonomy_state, stable_papercut_item_id, AutonomyState};
use crate::company::{
    default_guardian_spec_for_domain, evaluate_cto_contracts, CompanySupervisor, NewWorkRequest,
};
use crate::failure_intake::is_retired_or_paused_repo_or_component;
use crate::incident_cluster::can_dispatch_domain_now;
use crate::lastdb::{LastDbClient, LastDbError};
use crate::probes::{probe_open_p2_papercuts, probe_papercut_detail, probe_papercuts};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_WORK_ITEM};
use crate::time_util::{now_epoch_secs, now_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const NORTH_STARS_OWNER: &str = "CEO";
pub const NORTH_STARS_DOC_SLUG: &str = "north-stars";
const AUTONOMY_OWNER: &str = "SYSTEM";
const AUTONOMY_SLUG: &str = "autonomy-state";
const NORTH_STAR_COOLDOWN: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NorthStarGoal {
    pub id: String,
    pub title: String,
    pub target_domain: String,
    pub owner_agent: String,
    pub target_metric: String,
    pub enabled: bool,
    #[serde(default)]
    pub last_driven_epoch: u64,
    #[serde(default)]
    pub last_driven_at: String,
    #[serde(default)]
    pub shipped_count: u64,
    #[serde(default)]
    pub last_slice_item_id: String,
    #[serde(default)]
    pub last_metric_summary: String,
}

fn north_star_cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST_RUN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST_RUN.get_or_init(|| Mutex::new(None))
}

fn str_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn default_north_stars() -> Vec<NorthStarGoal> {
    let mk = |id: &str, title: &str, domain: &str, owner: &str, metric: &str| NorthStarGoal {
        id: id.into(),
        title: title.into(),
        target_domain: domain.into(),
        owner_agent: owner.into(),
        target_metric: metric.into(),
        enabled: true,
        last_driven_epoch: 0,
        last_driven_at: String::new(),
        shipped_count: 0,
        last_slice_item_id: String::new(),
        last_metric_summary: String::new(),
    };
    vec![
        mk("ns-p2-reliability-burn-down", "Burn down high-signal open P2 correctness and security papercuts across active apps", "EdgeVector/*", "AppEcosystemGuardian", "0 open high-seen P2 defects across active apps"),
        mk("ns-active-observability-coverage", "Maintain live operational health & alert verification across active cloud and app surfaces", "EdgeVector/lastcorp", "ObservabilityGuardian", "100% active production surfaces verified green"),
        mk("ns-public-docs-install-alignment", "Keep public LastDB Cloud docs, app catalog, and install flows aligned with v2 manifests", "EdgeVector/fold_db_website", "WebsiteGuardian", "0 stale v1 manifest or retired naming gaps on public web"),
    ]
}

fn parse_north_stars_doc(raw: Option<&str>) -> Vec<NorthStarGoal> {
    let Some(t) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    if let Ok(goals) = serde_json::from_str::<Vec<NorthStarGoal>>(t) {
        return goals;
    }
    t.find('[')
        .zip(t.rfind(']'))
        .filter(|(s, e)| e >= s)
        .and_then(|(s, e)| serde_json::from_str::<Vec<NorthStarGoal>>(&t[s..=e]).ok())
        .unwrap_or_default()
}

async fn mutate_north_stars<F>(
    db: &LastDbClient,
    actor: &str,
    mut edit: F,
) -> Result<Vec<NorthStarGoal>, LastDbError>
where
    F: FnMut(&mut Vec<NorthStarGoal>),
{
    let now = now_rfc3339();
    let mut out = Vec::new();
    db.upsert_with(SCHEMA_AGENT_DOC, NORTH_STARS_OWNER, Some(NORTH_STARS_DOC_SLUG), |existing| {
        let mut goals = parse_north_stars_doc(existing.map(|e| str_field(&e.record, "body_markdown")));
        if goals.is_empty() {
            goals = default_north_stars();
        }
        edit(&mut goals);
        out = goals.clone();
        let body = serde_json::to_string_pretty(&goals).unwrap_or_else(|_| "[]".to_string());
        json!({"owner_id": NORTH_STARS_OWNER, "doc_slug": NORTH_STARS_DOC_SLUG, "title": "CEO — Company North Star Goals", "doc_kind": "goals", "body_markdown": body, "updated_by_agent": actor, "updated_at": now})
    })
    .await?;
    Ok(out)
}

pub async fn ensure_default_north_stars(
    db: &LastDbClient,
) -> Result<Vec<NorthStarGoal>, LastDbError> {
    mutate_north_stars(db, "CEO", |_| {}).await
}

pub async fn list_north_stars(db: &LastDbClient) -> Vec<NorthStarGoal> {
    let raw = db
        .read_keys(&[(
            SCHEMA_AGENT_DOC,
            NORTH_STARS_OWNER,
            Some(NORTH_STARS_DOC_SLUG),
        )])
        .await
        .ok()
        .and_then(|mut v| v.pop().flatten())
        .map(|r| str_field(&r.record, "body_markdown").to_string());
    let parsed = parse_north_stars_doc(raw.as_deref());
    if !parsed.is_empty() {
        return parsed;
    }
    ensure_default_north_stars(db)
        .await
        .unwrap_or_else(|_| default_north_stars())
}

pub async fn upsert_north_star(
    sup: &CompanySupervisor,
    goal: NorthStarGoal,
    actor: &str,
) -> Result<Vec<NorthStarGoal>, LastDbError> {
    let actor_clean = if actor.trim().is_empty() {
        "FOUNDER"
    } else {
        actor.trim()
    };
    let goals = mutate_north_stars(&sup.db, actor_clean, |list| {
        if let Some(slot) = list.iter_mut().find(|g| g.id == goal.id) {
            *slot = goal.clone();
        } else {
            list.push(goal.clone());
        }
    })
    .await?;
    let _ = sup
        .log_ledger(
            actor_clean,
            "NORTH_STAR_UPDATED",
            &goal.id,
            "ok",
            &format!(
                "Updated North Star `{}` ({}, enabled={})",
                goal.id, goal.target_domain, goal.enabled
            ),
            json!(&goal),
        )
        .await;
    Ok(goals)
}

async fn record_triaged_papercut(db: &LastDbClient, slug: &str) {
    let trimmed = slug.trim();
    if trimmed.is_empty() {
        return;
    }
    let now = now_rfc3339();
    let _ = db
        .upsert_with(SCHEMA_AGENT_DOC, AUTONOMY_OWNER, Some(AUTONOMY_SLUG), |existing| {
            let mut st = existing
                .and_then(|e| serde_json::from_str::<AutonomyState>(str_field(&e.record, "body_markdown")).ok())
                .unwrap_or_default();
            if !st.triaged_papercuts.iter().any(|s| s == trimmed) {
                st.triaged_papercuts.push(trimmed.to_string());
                if st.triaged_papercuts.len() > 200 {
                    st.triaged_papercuts.drain(0..(st.triaged_papercuts.len() - 200));
                }
            }
            let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
            json!({"owner_id": AUTONOMY_OWNER, "doc_slug": AUTONOMY_SLUG, "title": "Autonomous Guardian Budget & Guardrails", "doc_kind": "config", "body_markdown": body, "updated_by_agent": "CEO", "updated_at": now})
        })
        .await;
}

async fn record_slice_dispatch(
    sup: &CompanySupervisor,
    goal_id: &str,
    item_id: &str,
    metric_note: &str,
    ledger_msg: &str,
    payload: Value,
) -> Value {
    let (now_s, now_iso) = (now_epoch_secs(), now_rfc3339());
    let _ = mutate_north_stars(&sup.db, "CEO", |goals| {
        if let Some(g) = goals.iter_mut().find(|g| g.id == goal_id) {
            g.last_driven_epoch = now_s;
            g.last_driven_at = now_iso.clone();
            g.last_slice_item_id = item_id.to_string();
            g.last_metric_summary = metric_note.to_string();
        }
    })
    .await;
    let _ = sup
        .log_ledger(
            "CEO",
            "NORTH_STAR_SLICE_DISPATCHED",
            item_id,
            "ok",
            ledger_msg,
            payload.clone(),
        )
        .await;
    let mut out = payload;
    out["dispatched"] = json!(true);
    out
}

fn normalize_edgevector_repo(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.contains('*') || t.chars().any(char::is_whitespace) {
        return None;
    }
    let (org, repo) = t.split_once('/')?;
    if !org.eq_ignore_ascii_case("EdgeVector") || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(if repo.eq_ignore_ascii_case("last-corp-rust") {
        "EdgeVector/lastcorp".to_string()
    } else {
        format!("EdgeVector/{}", repo)
    })
}

fn guardian_for_domain(domain: &str) -> String {
    let lower = domain.trim().to_ascii_lowercase();
    match lower.rsplit('/').next().unwrap_or(lower.as_str()) {
        "lastcorp" | "last-corp" => "LastCorpGuardian".to_string(),
        "people" => "PeopleGuardian".to_string(),
        "lastdb" | "homebrew-lastdb" => "LastDBGuardian".to_string(),
        s if s.contains("exemem") || s.contains("relay") => "ExememInfraGuardian".to_string(),
        s if s.contains("website") => "WebsiteGuardian".to_string(),
        s if s.contains("browser") || s.contains("app-registry") || s.contains("papercut") => {
            "AppEcosystemGuardian".to_string()
        }
        _ => default_guardian_spec_for_domain(domain).agent_id,
    }
}

fn parse_p2_candidate(entry: &str) -> Option<(String, String, u64)> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('\t') {
        let cols: Vec<&str> = trimmed.split('\t').collect();
        let slug = cols.first()?.split_whitespace().next()?.trim();
        let state = cols.get(1).copied().unwrap_or("open").trim();
        let comp = cols.get(3).copied().unwrap_or("").trim();
        let seen = cols
            .get(4)
            .copied()
            .unwrap_or("")
            .trim()
            .strip_prefix("seen=")
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        if !state.is_empty()
            && !state.eq_ignore_ascii_case("open")
            && !state.eq_ignore_ascii_case("partial")
        {
            return None;
        }
        return Some((slug.to_string(), comp.to_string(), seen));
    }
    Some((
        trimmed.split_whitespace().next()?.trim().to_string(),
        String::new(),
        0,
    ))
}

fn parse_ceo_proposal(reply: &str) -> (String, String, String) {
    let (mut title, mut signal, mut scope, mut in_scope) =
        (String::new(), String::new(), Vec::new(), false);
    for raw in reply.lines() {
        let line = raw.trim().trim_start_matches('-').trim();
        if let Some(rest) = line.strip_prefix("TITLE:") {
            title = rest.trim().trim_matches('`').trim_matches('"').to_string();
            in_scope = false;
        } else if let Some(rest) = line.strip_prefix("SIGNAL:") {
            signal = rest.trim().to_string();
            in_scope = false;
        } else if let Some(rest) = line.strip_prefix("SCOPE:") {
            scope.push(rest.trim().to_string());
            in_scope = true;
        } else if in_scope && !line.is_empty() {
            scope.push(line.to_string());
        }
    }
    (title, signal, scope.join(" ").trim().to_string())
}

fn slug_fragment(text: &str) -> String {
    let clean: String = text
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("-");
    if clean.is_empty() {
        "slice".to_string()
    } else {
        clean
    }
}

pub async fn run_proactive_north_star_driver(
    sup: &CompanySupervisor,
    force_now: bool,
) -> Result<Value, LastDbError> {
    if let Ok(mut guard) = north_star_cooldown().lock() {
        if !force_now && guard.is_some_and(|at| at.elapsed() < NORTH_STAR_COOLDOWN) {
            return Ok(json!({"dispatched": false, "reason": "cooldown_active"}));
        }
        *guard = Some(Instant::now());
    }
    let aut_st = read_autonomy_state(&sup.db).await;
    if !force_now && (!aut_st.autonomy_enabled || !aut_st.auto_dispatch_workers) {
        return Ok(json!({"dispatched": false, "reason": "autonomy_disabled"}));
    }
    if !force_now && sup.router.is_under_quota_pressure().await {
        return Ok(json!({"dispatched": false, "reason": "quota_pressure"}));
    }
    let pc = probe_papercuts().await;
    if !force_now && !pc.high_sev_items.is_empty() {
        return Ok(
            json!({"dispatched": false, "reason": "p0_p1_priority_active", "open_p0_p1": pc.high_sev_items.len()}),
        );
    }

    let goals = list_north_stars(&sup.db).await;
    let open_work = crate::work_index::open_items(&sup.db).await?;
    let active_slices: Vec<&str> = goals
        .iter()
        .map(|g| g.last_slice_item_id.as_str())
        .filter(|s| !s.is_empty())
        .collect();

    for w in &open_work {
        let wid = crate::work_index::item_id(w);
        let st = str_field(&w.record, "work_status");
        if wid.starts_with("ns-") || active_slices.contains(&wid) {
            if matches!(st, "executing" | "pr_open") || sup.workers.is_running(wid).await {
                return Ok(
                    json!({"dispatched": false, "reason": "north_star_in_flight", "blocking_item_id": wid, "blocking_status": st}),
                );
            }
            if !force_now {
                return Ok(
                    json!({"dispatched": false, "reason": "north_star_open", "blocking_item_id": wid, "blocking_status": st}),
                );
            }
        } else if !force_now
            && wid.starts_with("pc-")
            && matches!(
                st,
                "proposed" | "cto_review" | "active" | "executing" | "pr_open"
            )
        {
            return Ok(
                json!({"dispatched": false, "reason": "papercut_in_flight", "blocking_item_id": wid, "blocking_status": st}),
            );
        }
    }

    // Strategy A: Concrete P2 burn-down across active EdgeVector repos.
    if goals
        .iter()
        .any(|g| g.id == "ns-p2-reliability-burn-down" && g.enabled)
    {
        let mut candidates: Vec<(String, String, u64)> = probe_open_p2_papercuts(30)
            .await
            .iter()
            .filter_map(|e| parse_p2_candidate(e))
            .collect();
        candidates.sort_by_key(|c| std::cmp::Reverse(c.2));
        for (slug, _, _) in candidates
            .into_iter()
            .filter(|(slug, comp, _)| {
                !is_retired_or_paused_repo_or_component("", comp)
                    && !is_retired_or_paused_repo_or_component("", slug)
                    && !aut_st
                        .triaged_papercuts
                        .iter()
                        .any(|t| t.split('#').next() == Some(slug.as_str()))
                    && !open_work.iter().any(|w| {
                        crate::work_index::item_id(w) == stable_papercut_item_id(slug)
                            || ["summary", "title", "validation_signal"]
                                .iter()
                                .any(|k| str_field(&w.record, k).contains(slug.as_str()))
                    })
            })
            .take(8)
        {
            let Some(detail) = probe_papercut_detail(&slug).await else {
                continue;
            };
            let st_l = detail.state.trim().to_ascii_lowercase();
            if (st_l != "open" && st_l != "partial")
                || is_retired_or_paused_repo_or_component(&detail.repo, &detail.component)
            {
                continue;
            }
            let Some(repo) = normalize_edgevector_repo(&detail.repo) else {
                continue;
            };
            let cand_title = format!("[P2] {}", detail.title.trim());
            if !can_dispatch_domain_now(sup, &repo, &open_work, &cand_title).await {
                continue;
            }
            let summary = format!("North Star P2 burn-down slice for `{}` (`{}` · component `{}` · seen={}). Symptom: {}", slug, repo, detail.component, detail.seen_count.max(1), detail.symptom);
            let signal = format!(
                "GitHub Actions ci-required green on PR + live CLI/app verification for `{}`",
                slug
            );
            if !evaluate_cto_contracts(&cand_title, &summary, &signal, &repo).0 {
                continue;
            }
            let owner = guardian_for_domain(&repo);
            let created = sup
                .create_work_item(NewWorkRequest {
                    title: cand_title,
                    work_kind: "papercut_fix".to_string(),
                    domain: repo.clone(),
                    summary,
                    validation_signal: signal,
                    requested_by: "CEO".to_string(),
                    owner_agent: Some(owner.clone()),
                    auto_execute: true,
                })
                .await?;
            if str_field(&created, "work_status") == "rejected" {
                continue;
            }
            let item_id = str_field(&created, "item_id").to_string();
            record_triaged_papercut(&sup.db, &slug).await;
            return Ok(record_slice_dispatch(
                sup, "ns-p2-reliability-burn-down", &item_id,
                &format!("Dispatched {} (`{}`) in {}", item_id, slug, repo),
                &format!("North Star P2 burn-down dispatched `{}` ({}) -> `{}` in `{}`", slug, item_id, owner, repo),
                json!({"mode": "p2_burndown", "goal_id": "ns-p2-reliability-burn-down", "item_id": item_id, "papercut_slug": slug, "domain": repo, "owner_agent": owner}),
            ).await);
        }
    }

    // Strategy B: CEO Goal Ideation Slice for an enabled concrete EdgeVector/<repo> goal.
    let mut eligible: Vec<(&NorthStarGoal, String)> = goals
        .iter()
        .filter(|g| g.enabled && !is_retired_or_paused_repo_or_component(&g.target_domain, ""))
        .filter_map(|g| normalize_edgevector_repo(&g.target_domain).map(|r| (g, r)))
        .collect();
    eligible.sort_by_key(|(g, _)| g.last_driven_epoch);
    let mut chosen = None;
    for (g, repo) in eligible {
        if can_dispatch_domain_now(sup, &repo, &open_work, &g.title).await {
            chosen = Some((g, repo));
            break;
        }
    }
    let Some((goal, repo)) = chosen else {
        return Ok(json!({"dispatched": false, "reason": "no_dispatchable_goal_or_p2"}));
    };

    let done_work = crate::work_index::done_items(&sup.db, Some(20))
        .await
        .unwrap_or_default();
    let recent: Vec<String> = open_work
        .iter()
        .chain(done_work.iter())
        .filter(|w| str_field(&w.record, "domain").eq_ignore_ascii_case(&repo))
        .take(12)
        .filter_map(|w| {
            let t = str_field(&w.record, "title");
            (!t.is_empty()).then(|| format!("- [{}] {}", str_field(&w.record, "work_status"), t))
        })
        .collect();

    let prompt = format!(
        "You are the CEO of LastCorp advancing a North Star goal.\n\
         Propose ONE surgical, contract-compliant PR slice for `{}`.\n\
         GOAL (`{}`): {}\nMETRIC: {}\nOWNER: {}\nRECENT WORK ON `{}`:\n{}\n\
         RULES: Strictly NO TESTS (test suites and coverage gates are forbidden); no retired LastDB routes (`/api/query`, `/api/list`, `record_keys.alternates`); no hardcoded home paths or personal names; keep scope to one clean PR.\n\
         Reply in EXACTLY 3 lines (no fences):\nTITLE: <under 72 chars>\nSIGNAL: <live command, endpoint, or ci-required check>\nSCOPE: <2-3 sentences naming concrete files>",
        repo, goal.id, goal.title, goal.target_metric, goal.owner_agent, repo,
        if recent.is_empty() { "- None yet".to_string() } else { recent.join("\n") }
    );
    let route_res = match sup.router.dispatch("CEO", "normal", &prompt, 60_000).await {
        Ok(r) => r,
        Err(e) => {
            return Ok(
                json!({"dispatched": false, "reason": "ceo_dispatch_failed", "goal_id": goal.id, "error": e.to_string()}),
            )
        }
    };
    let (title, mut signal, summary) = parse_ceo_proposal(&route_res.reply);
    if title.is_empty() || summary.is_empty() {
        return Ok(
            json!({"dispatched": false, "reason": "invalid_ceo_proposal", "goal_id": goal.id}),
        );
    }
    if signal.len() < 8 {
        signal = format!(
            "GitHub Actions ci-required green on PR in `{}` + live operational verification",
            repo
        );
    }
    let (det_ok, det_notes) = evaluate_cto_contracts(&title, &summary, &signal, &repo);
    if !det_ok {
        return Ok(
            json!({"dispatched": false, "reason": "cto_contract_rejected", "goal_id": goal.id, "details": det_notes}),
        );
    }

    let item_id = format!(
        "ns-{}-{}",
        slug_fragment(&title),
        &Uuid::new_v4().to_string()[..6]
    );
    let owner = if !goal.owner_agent.trim().is_empty() {
        goal.owner_agent.trim().to_string()
    } else {
        guardian_for_domain(&repo)
    };
    let now = now_rfc3339();
    let route_tag = format!(
        "{}/{}",
        route_res.selected_provider, route_res.selected_model
    );
    sup.db.create_record(SCHEMA_WORK_ITEM, &item_id, None, json!({
        "item_id": item_id, "title": title, "work_kind": "feature", "owner_agent": owner,
        "requested_by": "CEO", "work_status": "cto_review", "domain": repo, "summary": summary,
        "validation_signal": signal, "cto_verdict": "pending",
        "cto_notes": format!("North Star `{}` slice proposed by CEO via `{}`", goal.id, route_tag),
        "created_at": now, "updated_at": now,
    })).await?;
    let res = record_slice_dispatch(
        sup, &goal.id, &item_id,
        &format!("Dispatched {} (`{}`) via {}", item_id, title, route_tag),
        &format!("North Star `{}` dispatched `{}` ({}) -> `{}` in `{}`", goal.id, item_id, title, owner, repo),
        json!({"mode": "goal_slice", "goal_id": goal.id, "item_id": item_id, "title": title, "domain": repo, "owner_agent": owner, "route": route_tag}),
    ).await;
    sup.workers
        .kick_off_background(sup.clone(), item_id, true)
        .await;
    Ok(res)
}
