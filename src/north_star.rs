use crate::autonomy::{read_autonomy_state, stable_papercut_item_id, AutonomyState};
use crate::company::{
    default_guardian_spec_for_domain, evaluate_cto_contracts, CompanySupervisor, NewWorkRequest,
};
use crate::failure_intake::is_retired_or_paused_repo_or_component;
use crate::incident_cluster::can_dispatch_domain_now;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::probes::{
    probe_open_p2_papercuts, probe_papercut_detail, probe_papercuts, PapercutDetail, PapercutSignal,
};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_WORK_ITEM};
use crate::time_util::{now_epoch_secs, now_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;
use uuid::Uuid;

pub const NORTH_STARS_OWNER: &str = "CEO";
pub const NORTH_STARS_DOC_SLUG: &str = "north-stars";
const AUTONOMY_OWNER: &str = "SYSTEM";
const AUTONOMY_SLUG: &str = "autonomy-state";
const NORTH_STAR_COOLDOWN: Duration = Duration::from_secs(10 * 60);
const PER_GOAL_COOLDOWN_SECS: u64 = 50 * 60;
const MAX_GLOBAL_EXECUTING_ITEMS: usize = 3;
const DONE_SCAN_LIMIT: usize = 500;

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

#[derive(Debug, Clone)]
struct P2Candidate {
    slug: String,
    component: String,
    seen_count: u64,
    title: String,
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
        mk(
            "ns-p2-reliability-burn-down",
            "Burn down high-signal open P2 correctness and security papercuts across active apps",
            "EdgeVector/*",
            "AppEcosystemGuardian",
            "0 open high-seen P2 defects across active apps",
        ),
        mk(
            "ns-active-observability-coverage",
            "Maintain live operational health & alert verification across active cloud and app surfaces",
            "EdgeVector/lastcorp",
            "ObservabilityGuardian",
            "100% active production surfaces verified green",
        ),
        mk(
            "ns-public-docs-install-alignment",
            "Keep public LastDB Cloud docs, app catalog, and install flows aligned with v2 manifests",
            "EdgeVector/fold_db_website",
            "WebsiteGuardian",
            "0 stale v1 manifest or retired naming gaps on public web",
        ),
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
    db.upsert_with(
        SCHEMA_AGENT_DOC,
        NORTH_STARS_OWNER,
        Some(NORTH_STARS_DOC_SLUG),
        |existing| {
            let mut goals =
                parse_north_stars_doc(existing.map(|e| str_field(&e.record, "body_markdown")));
            if goals.is_empty() {
                goals = default_north_stars();
            }
            edit(&mut goals);
            out = goals.clone();
            let body = serde_json::to_string_pretty(&goals).unwrap_or_else(|_| "[]".to_string());
            json!({
                "owner_id": NORTH_STARS_OWNER,
                "doc_slug": NORTH_STARS_DOC_SLUG,
                "title": "CEO — Company North Star Goals",
                "doc_kind": "goals",
                "body_markdown": body,
                "updated_by_agent": actor,
                "updated_at": now
            })
        },
    )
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
        .upsert_with(
            SCHEMA_AGENT_DOC,
            AUTONOMY_OWNER,
            Some(AUTONOMY_SLUG),
            |existing| {
                let mut st = existing
                    .and_then(|e| {
                        serde_json::from_str::<AutonomyState>(str_field(&e.record, "body_markdown"))
                            .ok()
                    })
                    .unwrap_or_default();
                if !st.triaged_papercuts.iter().any(|s| s == trimmed) {
                    st.triaged_papercuts.push(trimmed.to_string());
                    if st.triaged_papercuts.len() > 200 {
                        st.triaged_papercuts
                            .drain(0..(st.triaged_papercuts.len() - 200));
                    }
                }
                let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": AUTONOMY_OWNER,
                    "doc_slug": AUTONOMY_SLUG,
                    "title": "Autonomous Guardian Budget & Guardrails",
                    "doc_kind": "config",
                    "body_markdown": body,
                    "updated_by_agent": "CEO",
                    "updated_at": now
                })
            },
        )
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
    Some(if repo.eq_ignore_ascii_case("last-corp-rust") || repo.eq_ignore_ascii_case("last-corp") {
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

fn effective_goal_owner(goal: &NorthStarGoal) -> String {
    let explicit = goal.owner_agent.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    if let Some(repo) = normalize_edgevector_repo(&goal.target_domain) {
        return guardian_for_domain(&repo);
    }
    "AppEcosystemGuardian".to_string()
}

fn is_unfinished_status(st: &str) -> bool {
    matches!(
        st,
        "proposed" | "cto_review" | "active" | "executing" | "pr_open"
    )
}

async fn count_global_executing(sup: &CompanySupervisor, open_work: &[StoredRecord]) -> usize {
    let mut count = 0usize;
    for w in open_work {
        let wid = crate::work_index::item_id(w);
        let st = str_field(&w.record, "work_status");
        if st == "executing" || sup.workers.is_running(wid).await {
            count += 1;
        }
    }
    count
}

async fn owner_has_unfinished_work(
    sup: &CompanySupervisor,
    owner: &str,
    open_work: &[StoredRecord],
) -> bool {
    for w in open_work {
        if !str_field(&w.record, "owner_agent").eq_ignore_ascii_case(owner) {
            continue;
        }
        let wid = crate::work_index::item_id(w);
        let st = str_field(&w.record, "work_status");
        if is_unfinished_status(st) || sup.workers.is_running(wid).await {
            return true;
        }
    }
    false
}

fn work_item_matches_goal(
    w: &StoredRecord,
    goal: &NorthStarGoal,
    all_goal_ids: &[&str],
) -> bool {
    let wid = crate::work_index::item_id(w);
    if !goal.last_slice_item_id.is_empty() && wid == goal.last_slice_item_id {
        return true;
    }
    let summary = str_field(&w.record, "summary");
    let cto_notes = str_field(&w.record, "cto_notes");
    if summary.contains(&goal.id) || cto_notes.contains(&goal.id) {
        return true;
    }
    if all_goal_ids
        .iter()
        .any(|other| *other != goal.id && (summary.contains(other) || cto_notes.contains(other)))
    {
        return false;
    }
    if goal.id == "ns-p2-reliability-burn-down"
        && (wid.starts_with("wi-p2-") || summary.contains("North Star P2 burn-down"))
    {
        return true;
    }
    if wid.starts_with("ns-") {
        let w_owner = str_field(&w.record, "owner_agent");
        if !goal.owner_agent.trim().is_empty()
            && w_owner.eq_ignore_ascii_case(goal.owner_agent.trim())
        {
            return true;
        }
        if let (Some(goal_repo), Some(item_repo)) = (
            normalize_edgevector_repo(&goal.target_domain),
            normalize_edgevector_repo(str_field(&w.record, "domain")),
        ) {
            if goal_repo.eq_ignore_ascii_case(&item_repo) {
                return true;
            }
        }
    }
    false
}

async fn goal_has_unfinished_slice(
    sup: &CompanySupervisor,
    goal: &NorthStarGoal,
    open_work: &[StoredRecord],
    all_goal_ids: &[&str],
) -> bool {
    for w in open_work {
        if !work_item_matches_goal(w, goal, all_goal_ids) {
            continue;
        }
        let wid = crate::work_index::item_id(w);
        let st = str_field(&w.record, "work_status");
        if is_unfinished_status(st) || sup.workers.is_running(wid).await {
            return true;
        }
    }
    false
}

async fn sync_north_star_shipped_counts(
    db: &LastDbClient,
    goals: &mut Vec<NorthStarGoal>,
    done_work: &[StoredRecord],
) {
    let all_goal_ids: Vec<String> = goals.iter().map(|g| g.id.clone()).collect();
    let goal_id_refs: Vec<&str> = all_goal_ids.iter().map(String::as_str).collect();
    let completed_items: Vec<&StoredRecord> = done_work
        .iter()
        .filter(|w| str_field(&w.record, "work_status") == "completed")
        .collect();
    let truncated = done_work.len() >= DONE_SCAN_LIMIT;

    let mut updates: HashMap<String, u64> = HashMap::new();
    for g in goals.iter() {
        let counted = completed_items
            .iter()
            .filter(|w| work_item_matches_goal(w, g, &goal_id_refs))
            .count() as u64;
        let next = if truncated {
            counted.max(g.shipped_count)
        } else {
            counted
        };
        if next != g.shipped_count {
            updates.insert(g.id.clone(), next);
        }
    }

    if updates.is_empty() {
        return;
    }

    if let Ok(updated) = mutate_north_stars(db, "CEO", |list| {
        for g in list.iter_mut() {
            if let Some(&count) = updates.get(&g.id) {
                g.shipped_count = count;
            }
        }
    })
    .await
    {
        *goals = updated;
    } else {
        for g in goals.iter_mut() {
            if let Some(&count) = updates.get(&g.id) {
                g.shipped_count = count;
            }
        }
    }
}

async fn cached_papercut_detail(
    slug: &str,
    cache: &mut HashMap<String, Option<PapercutDetail>>,
) -> Option<PapercutDetail> {
    if let Some(hit) = cache.get(slug) {
        return hit.clone();
    }
    let det = probe_papercut_detail(slug).await;
    cache.insert(slug.to_string(), det.clone());
    det
}

fn text_mentions_repo(text: &str, target_repo: &str) -> bool {
    let low = text.to_ascii_lowercase();
    let repo_low = target_repo.to_ascii_lowercase();
    if low.contains(&repo_low) {
        return true;
    }
    let short = repo_low.rsplit('/').next().unwrap_or(repo_low.as_str());
    let hyphenated = short.replace('_', "-");
    if short == "lastcorp" {
        return low.contains("lastcorp") || low.contains("last-corp");
    }
    low.contains(short) || low.contains(&hyphenated)
}

async fn has_open_p0_p1_for_repo(
    pc: &PapercutSignal,
    target_repo: &str,
    detail_cache: &mut HashMap<String, Option<PapercutDetail>>,
) -> bool {
    for line in &pc.high_sev_items {
        let cols: Vec<&str> = line.split('\t').collect();
        let Some(slug) = cols
            .first()
            .copied()
            .unwrap_or("")
            .split_whitespace()
            .next()
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let comp = cols.get(3).copied().unwrap_or("");
        if is_retired_or_paused_repo_or_component("", comp)
            || is_retired_or_paused_repo_or_component("", slug)
        {
            continue;
        }
        if let Some(detail) = cached_papercut_detail(slug, detail_cache).await {
            if let Some(det_repo) = normalize_edgevector_repo(&detail.repo) {
                if det_repo.eq_ignore_ascii_case(target_repo) {
                    return true;
                }
                continue;
            }
        }
        if text_mentions_repo(line, target_repo) {
            return true;
        }
    }
    false
}

async fn fetch_open_p2_candidates() -> Vec<P2Candidate> {
    let home = crate::config_env::home_dir();
    let base_path = std::env::var("PATH").unwrap_or_default();
    let mut cmd = Command::new("papercut");
    cmd.args([
        "list",
        "--state",
        "open",
        "--severity",
        "p2",
        "--limit",
        "100",
        "--json",
    ])
    .env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
            home, base_path
        ),
    )
    .stdin(Stdio::null())
    .kill_on_drop(true);

    if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(6), cmd.output()).await {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Ok(val) = serde_json::from_str::<Value>(stdout.trim()) {
                if let Some(items) = val.get("papercuts").and_then(Value::as_array) {
                    let mut parsed: Vec<P2Candidate> = items
                        .iter()
                        .filter_map(|row| {
                            let state = row.get("state").and_then(Value::as_str).unwrap_or("open");
                            if !state.eq_ignore_ascii_case("open")
                                && !state.eq_ignore_ascii_case("partial")
                            {
                                return None;
                            }
                            let slug = row
                                .get("slug")
                                .and_then(Value::as_str)?
                                .trim()
                                .to_string();
                            if slug.is_empty() {
                                return None;
                            }
                            let component = row
                                .get("component")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let title = row
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let seen_count = row
                                .get("seen_count")
                                .and_then(|v| {
                                    v.as_u64()
                                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                                })
                                .unwrap_or(1);
                            Some(P2Candidate {
                                slug,
                                component,
                                seen_count,
                                title,
                            })
                        })
                        .collect();
                    parsed.sort_by(|a, b| {
                        b.seen_count
                            .cmp(&a.seen_count)
                            .then_with(|| a.slug.cmp(&b.slug))
                    });
                    return parsed;
                }
            }
        }
    }

    probe_open_p2_papercuts(30)
        .await
        .into_iter()
        .map(|slug| P2Candidate {
            slug,
            component: String::new(),
            seen_count: 1,
            title: String::new(),
        })
        .collect()
}

fn papercut_tracked_by_work(
    slug: &str,
    open_work: &[StoredRecord],
    done_work: &[StoredRecord],
    triaged: &[String],
) -> bool {
    if triaged
        .iter()
        .any(|t| t.split('#').next() == Some(slug))
    {
        return true;
    }
    let expected_id = stable_papercut_item_id(slug);
    open_work
        .iter()
        .chain(
            done_work
                .iter()
                .filter(|w| str_field(&w.record, "work_status") != "rejected"),
        )
        .any(|w| {
            crate::work_index::item_id(w) == expected_id
                || ["summary", "title", "validation_signal"]
                    .iter()
                    .any(|k| str_field(&w.record, k).contains(slug))
        })
}

fn candidate_likely_belongs_to_other_repo(cand: &P2Candidate, target_repo: &str) -> bool {
    let combined = format!("{} {} {}", cand.slug, cand.component, cand.title).to_ascii_lowercase();
    if text_mentions_repo(&combined, target_repo) {
        return false;
    }
    const KNOWN_REPOS: &[&str] = &[
        "EdgeVector/brain",
        "EdgeVector/configurations",
        "EdgeVector/exemem-infra",
        "EdgeVector/fold_db_website",
        "EdgeVector/homebrew-lastdb",
        "EdgeVector/lastcorp",
        "EdgeVector/lastdb",
        "EdgeVector/lastdb-app-registry",
        "EdgeVector/lastdb-browser",
        "EdgeVector/lastsecrets",
        "EdgeVector/lastseek",
        "EdgeVector/ops-terminal",
        "EdgeVector/papercuts",
        "EdgeVector/people",
        "EdgeVector/reconciler",
        "EdgeVector/vectorplace",
    ];
    KNOWN_REPOS.iter().any(|other| {
        !other.eq_ignore_ascii_case(target_repo) && text_mentions_repo(&combined, other)
    })
}

#[allow(clippy::too_many_arguments)]
async fn try_dispatch_p2_papercut(
    sup: &CompanySupervisor,
    goal_id: &str,
    mode: &str,
    slug: &str,
    detail: &PapercutDetail,
    repo: &str,
    owner: &str,
    open_work: &[StoredRecord],
) -> Result<Option<Value>, LastDbError> {
    let cand_title = format!("[P2] {}", detail.title.trim());
    if !can_dispatch_domain_now(sup, repo, open_work, &cand_title).await {
        return Ok(None);
    }
    let summary = format!(
        "North Star `{}` P2 burn-down slice for `{}` (`{}` · component `{}` · seen={}). Symptom: {}",
        goal_id,
        slug,
        repo,
        detail.component,
        detail.seen_count.max(1),
        detail.symptom
    );
    let signal = format!(
        "GitHub Actions ci-required green on PR + live CLI/app verification for `{}`",
        slug
    );
    if !evaluate_cto_contracts(&cand_title, &summary, &signal, repo).0 {
        return Ok(None);
    }
    let created = sup
        .create_work_item(NewWorkRequest {
            title: cand_title,
            work_kind: "papercut_fix".to_string(),
            domain: repo.to_string(),
            summary,
            validation_signal: signal,
            requested_by: "CEO".to_string(),
            owner_agent: Some(owner.to_string()),
            auto_execute: true,
        })
        .await?;
    if str_field(&created, "work_status") == "rejected" {
        return Ok(None);
    }
    let item_id = str_field(&created, "item_id").to_string();
    record_triaged_papercut(&sup.db, slug).await;
    Ok(Some(
        record_slice_dispatch(
            sup,
            goal_id,
            &item_id,
            &format!("Dispatched {} (`{}`) in {}", item_id, slug, repo),
            &format!(
                "North Star `{}` P2 burn-down dispatched `{}` ({}) -> `{}` in `{}`",
                goal_id, slug, item_id, owner, repo
            ),
            json!({
                "mode": mode,
                "goal_id": goal_id,
                "item_id": item_id,
                "papercut_slug": slug,
                "domain": repo,
                "owner_agent": owner,
            }),
        )
        .await,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn try_dispatch_first_p2_for_goal(
    sup: &CompanySupervisor,
    goal_id: &str,
    mode: &str,
    scope_repo: Option<&str>,
    fixed_owner: Option<&str>,
    max_inspected: usize,
    p2_candidates: &[P2Candidate],
    pc: &PapercutSignal,
    open_work: &[StoredRecord],
    done_work: &[StoredRecord],
    triaged: &[String],
    detail_cache: &mut HashMap<String, Option<PapercutDetail>>,
) -> Result<Option<Value>, LastDbError> {
    let mut inspected = 0usize;
    for cand in p2_candidates {
        if inspected >= max_inspected {
            break;
        }
        if is_retired_or_paused_repo_or_component("", &cand.component)
            || is_retired_or_paused_repo_or_component("", &cand.slug)
            || papercut_tracked_by_work(&cand.slug, open_work, done_work, triaged)
        {
            continue;
        }
        if let Some(target_repo) = scope_repo {
            if candidate_likely_belongs_to_other_repo(cand, target_repo) {
                continue;
            }
        }
        inspected += 1;
        let Some(detail) = cached_papercut_detail(&cand.slug, detail_cache).await else {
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
        if let Some(target_repo) = scope_repo {
            if !repo.eq_ignore_ascii_case(target_repo) {
                continue;
            }
        } else if has_open_p0_p1_for_repo(pc, &repo, detail_cache).await {
            continue;
        }
        let owner = match fixed_owner {
            Some(o) => o.to_string(),
            None => {
                let target_owner = guardian_for_domain(&repo);
                if owner_has_unfinished_work(sup, &target_owner, open_work).await {
                    continue;
                }
                target_owner
            }
        };
        if let Some(res) = try_dispatch_p2_papercut(
            sup,
            goal_id,
            mode,
            &cand.slug,
            &detail,
            &repo,
            &owner,
            open_work,
        )
        .await?
        {
            return Ok(Some(res));
        }
    }
    Ok(None)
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

async fn dispatch_goal_ideation_slice(
    sup: &CompanySupervisor,
    goal: &NorthStarGoal,
    repo: &str,
    owner: &str,
    open_work: &[StoredRecord],
    done_work: &[StoredRecord],
) -> Result<Result<Value, String>, LastDbError> {
    let recent: Vec<String> = open_work
        .iter()
        .chain(done_work.iter())
        .filter(|w| str_field(&w.record, "domain").eq_ignore_ascii_case(repo))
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
        repo,
        goal.id,
        goal.title,
        goal.target_metric,
        owner,
        repo,
        if recent.is_empty() {
            "- None yet".to_string()
        } else {
            recent.join("\n")
        }
    );
    let route_res = match sup.router.dispatch("CEO", "normal", &prompt, 60_000).await {
        Ok(r) => r,
        Err(e) => return Ok(Err(format!("ceo_dispatch_failed: {}", e))),
    };
    let (title, mut signal, raw_summary) = parse_ceo_proposal(&route_res.reply);
    if title.is_empty() || raw_summary.is_empty() {
        return Ok(Err("invalid_ceo_proposal".to_string()));
    }
    if signal.len() < 8 {
        signal = format!(
            "GitHub Actions ci-required green on PR in `{}` + live operational verification",
            repo
        );
    }
    let summary = format!("{}\n\nNorth Star: `{}`", raw_summary, goal.id);
    let (det_ok, det_notes) = evaluate_cto_contracts(&title, &summary, &signal, repo);
    if !det_ok {
        return Ok(Err(format!("cto_contract_rejected: {}", det_notes)));
    }

    let item_id = format!(
        "ns-{}-{}",
        slug_fragment(&title),
        &Uuid::new_v4().to_string()[..6]
    );
    let now = now_rfc3339();
    let route_tag = format!(
        "{}/{}",
        route_res.selected_provider, route_res.selected_model
    );
    sup.db
        .create_record(
            SCHEMA_WORK_ITEM,
            &item_id,
            None,
            json!({
                "item_id": item_id,
                "title": title,
                "work_kind": "feature",
                "owner_agent": owner,
                "requested_by": "CEO",
                "work_status": "cto_review",
                "domain": repo,
                "summary": summary,
                "validation_signal": signal,
                "cto_verdict": "pending",
                "cto_notes": format!("North Star `{}` slice proposed by CEO via `{}`", goal.id, route_tag),
                "created_at": now,
                "updated_at": now,
            }),
        )
        .await?;
    let res = record_slice_dispatch(
        sup,
        &goal.id,
        &item_id,
        &format!("Dispatched {} (`{}`) via {}", item_id, title, route_tag),
        &format!(
            "North Star `{}` dispatched `{}` ({}) -> `{}` in `{}`",
            goal.id, item_id, title, owner, repo
        ),
        json!({
            "mode": "goal_slice",
            "goal_id": goal.id,
            "item_id": item_id,
            "title": title,
            "domain": repo,
            "owner_agent": owner,
            "route": route_tag,
        }),
    )
    .await;
    sup.workers
        .kick_off_background(sup.clone(), item_id, true)
        .await;
    Ok(Ok(res))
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

    let mut goals = list_north_stars(&sup.db).await;
    let open_work = crate::work_index::open_items(&sup.db).await?;
    let done_work = crate::work_index::done_items(&sup.db, Some(DONE_SCAN_LIMIT))
        .await
        .unwrap_or_default();
    sync_north_star_shipped_counts(&sup.db, &mut goals, &done_work).await;

    let executing_count = count_global_executing(sup, &open_work).await;
    if !force_now && executing_count >= MAX_GLOBAL_EXECUTING_ITEMS {
        return Ok(json!({
            "dispatched": false,
            "reason": "global_executing_budget_full",
            "executing_count": executing_count,
            "limit": MAX_GLOBAL_EXECUTING_ITEMS,
        }));
    }

    let pc = probe_papercuts().await;
    let p2_candidates = fetch_open_p2_candidates().await;
    let mut detail_cache: HashMap<String, Option<PapercutDetail>> = HashMap::new();
    let all_goal_ids: Vec<String> = goals.iter().map(|g| g.id.clone()).collect();
    let goal_id_refs: Vec<&str> = all_goal_ids.iter().map(String::as_str).collect();
    let now_s = now_epoch_secs();

    let mut ordered_goals: Vec<NorthStarGoal> = goals
        .iter()
        .filter(|g| g.enabled && !is_retired_or_paused_repo_or_component(&g.target_domain, ""))
        .cloned()
        .collect();
    ordered_goals.sort_by(|a, b| {
        a.last_driven_epoch
            .cmp(&b.last_driven_epoch)
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut skip_reasons: Vec<Value> = Vec::new();

    for goal in ordered_goals {
        if !force_now
            && goal.last_driven_epoch > 0
            && now_s.saturating_sub(goal.last_driven_epoch) < PER_GOAL_COOLDOWN_SECS
        {
            skip_reasons.push(json!({"goal_id": goal.id, "reason": "per_goal_cooldown"}));
            continue;
        }
        if goal_has_unfinished_slice(sup, &goal, &open_work, &goal_id_refs).await {
            skip_reasons.push(json!({"goal_id": goal.id, "reason": "goal_slice_in_flight"}));
            continue;
        }
        let owner = effective_goal_owner(&goal);
        if owner_has_unfinished_work(sup, &owner, &open_work).await {
            skip_reasons.push(
                json!({"goal_id": goal.id, "owner_agent": owner, "reason": "owner_has_unfinished_work"}),
            );
            continue;
        }

        if let Some(repo) = normalize_edgevector_repo(&goal.target_domain) {
            if has_open_p0_p1_for_repo(&pc, &repo, &mut detail_cache).await {
                skip_reasons.push(
                    json!({"goal_id": goal.id, "domain": repo, "reason": "domain_p0_p1_open"}),
                );
                continue;
            }
            if !can_dispatch_domain_now(sup, &repo, &open_work, &goal.title).await {
                skip_reasons.push(
                    json!({"goal_id": goal.id, "domain": repo, "reason": "domain_dispatch_capped"}),
                );
                continue;
            }

            if let Some(res) = try_dispatch_first_p2_for_goal(
                sup,
                &goal.id,
                "domain_p2_burndown",
                Some(&repo),
                Some(&owner),
                15,
                &p2_candidates,
                &pc,
                &open_work,
                &done_work,
                &aut_st.triaged_papercuts,
                &mut detail_cache,
            )
            .await?
            {
                return Ok(res);
            }

            match dispatch_goal_ideation_slice(sup, &goal, &repo, &owner, &open_work, &done_work)
                .await?
            {
                Ok(res) => return Ok(res),
                Err(why) => {
                    skip_reasons.push(json!({"goal_id": goal.id, "domain": repo, "reason": why}));
                }
            }
        } else if goal.target_domain.trim().contains('*')
            || goal.id == "ns-p2-reliability-burn-down"
        {
            if let Some(res) = try_dispatch_first_p2_for_goal(
                sup,
                &goal.id,
                "p2_burndown",
                None,
                None,
                16,
                &p2_candidates,
                &pc,
                &open_work,
                &done_work,
                &aut_st.triaged_papercuts,
                &mut detail_cache,
            )
            .await?
            {
                return Ok(res);
            }
            skip_reasons.push(
                json!({"goal_id": goal.id, "domain": goal.target_domain, "reason": "no_unblocked_p2_candidate"}),
            );
        } else {
            skip_reasons.push(
                json!({"goal_id": goal.id, "domain": goal.target_domain, "reason": "unsupported_target_domain"}),
            );
        }
    }

    Ok(json!({
        "dispatched": false,
        "reason": "no_dispatchable_goal_or_p2",
        "executing_count": executing_count,
        "skipped": skip_reasons,
    }))
}
