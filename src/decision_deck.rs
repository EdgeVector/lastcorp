//! Founder "Morning Coffee" 30-Second Decision Deck and Live "Company Floor" Pulse Map.
//!
//! All state is queried directly from LastDB warm-set indexes (`work_index`, `AgentState`,
//! `ActionLedger`) and dynamic App Registry probes (`probe_project_register`, `shipped`)
//! without holding in-memory copies of LastDB records.

use crate::company::CompanySupervisor;
use crate::lastdb::{LastDbError, StoredRecord};
use crate::probes::ProjectRegisterItem;
use crate::schemas::{
    SCHEMA_ACTION_LEDGER, SCHEMA_AGENT_STATE, SCHEMA_WORKER_RUN, SCHEMA_WORK_ITEM,
};
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

const MAX_DECISION_CARDS: usize = 25;
const DONE_ITEMS_DECK_LIMIT: usize = 80;
const HIGHLIGHT_REEL_LIMIT: usize = 8;
const FLOOR_LEDGER_LIMIT: usize = 60;
const MAX_FLOOR_ARCS: usize = 16;

#[derive(Debug, Clone, Deserialize)]
pub struct DecisionActReq {
    pub card_id: String,
    pub action: String,
    #[serde(default)]
    pub note: Option<String>,
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn parse_any_rfc3339_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Some(ts) = parse_rfc3339_secs(trimmed) {
        return Some(ts);
    }
    if trimmed.len() > 20 && trimmed.ends_with('Z') && trimmed.as_bytes().get(19) == Some(&b'.') {
        let fixed = format!("{}Z", &trimmed[..19]);
        return parse_rfc3339_secs(&fixed);
    }
    None
}

fn truncate_clean(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let kept: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    format!("{}…", kept.trim_end())
}

fn resolve_pr_url(domain: &str, run: Option<&Value>) -> String {
    let raw_url = run.map(|r| str_field(r, "pr_url").trim()).unwrap_or("");
    if raw_url.starts_with("https://github.com/") {
        return raw_url.to_string();
    }
    let pr_num = run.map(|r| str_field(r, "pr_number").trim()).unwrap_or("");
    if !pr_num.is_empty() {
        return crate::registry_catalog::parse_github_repo_from_source(domain)
            .map(|repo| format!("https://github.com/{}/pull/{}", repo, pr_num))
            .unwrap_or_default();
    }
    String::new()
}

fn extract_repo_and_pr_number(domain: &str, run: Option<&Value>) -> (String, String) {
    let mut pr_num = run
        .map(|r| str_field(r, "pr_number").trim().to_string())
        .unwrap_or_default();
    let raw_url = run.map(|r| str_field(r, "pr_url").trim()).unwrap_or("");
    let mut gh_repo =
        crate::registry_catalog::parse_github_repo_from_source(domain).unwrap_or_default();

    if let Some(rest) = raw_url.strip_prefix("https://github.com/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() >= 4 && parts[2] == "pull" {
            if gh_repo.is_empty() {
                let candidate = format!("{}/{}", parts[0], parts[1]);
                if let Some(parsed) =
                    crate::registry_catalog::parse_github_repo_from_source(&candidate)
                {
                    gh_repo = parsed;
                }
            }
            if pr_num.is_empty() {
                let digits: String = parts[3]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if !digits.is_empty() {
                    pr_num = digits;
                }
            }
        }
    }

    (gh_repo, pr_num)
}

fn next_project_status(status: &str) -> Option<&'static str> {
    match status.trim().to_ascii_lowercase().as_str() {
        "brainstorm" => Some("spike"),
        "spike" => Some("building"),
        "building" => Some("alpha"),
        "alpha" => Some("beta"),
        "beta" => Some("public"),
        _ => None,
    }
}

fn project_has_open_blocker(
    project: &ProjectRegisterItem,
    open_items: &[StoredRecord],
    runs_by_id: &HashMap<String, StoredRecord>,
) -> bool {
    let slug_lower = project.slug.trim().to_ascii_lowercase();
    if slug_lower.is_empty() {
        return false;
    }
    let mut linked_repos: HashSet<String> = HashSet::new();
    let mut linked_basenames: HashSet<String> = HashSet::new();
    linked_basenames.insert(slug_lower.clone());

    for link in &project.links {
        if let Some(repo) = crate::registry_catalog::parse_github_repo_from_source(link) {
            let lower_repo = repo.to_ascii_lowercase();
            if let Some((_, base)) = lower_repo.split_once('/') {
                linked_basenames.insert(base.to_string());
            }
            linked_repos.insert(lower_repo);
        }
    }

    for item in open_items {
        let w = &item.record;
        let status = str_field(w, "work_status").trim();
        let kind = str_field(w, "work_kind").trim();
        let iid = crate::work_index::item_id(item);
        let has_run_err = runs_by_id
            .get(iid)
            .is_some_and(|r| !str_field(&r.record, "last_error").trim().is_empty());
        let is_blocker_status = matches!(
            status,
            "waiting_on_founder" | "needs_attention" | "agent_paused"
        ) || kind == "papercut_fix"
            || iid.starts_with("pc-")
            || has_run_err;
        if !is_blocker_status {
            continue;
        }

        let dom_raw = str_field(w, "domain").trim();
        let dom_lower = dom_raw.to_ascii_lowercase();
        let dom_base = dom_lower
            .rsplit_once('/')
            .map(|(_, b)| b)
            .unwrap_or(dom_lower.as_str());
        let domain_matches = (!dom_lower.is_empty() && linked_repos.contains(&dom_lower))
            || (!dom_base.is_empty() && linked_basenames.contains(dom_base));

        let text_matches = if dom_lower.is_empty() || dom_lower.ends_with("/*") {
            let title_l = str_field(w, "title").to_ascii_lowercase();
            title_l.contains(&slug_lower)
        } else {
            false
        };

        if domain_matches || text_matches {
            return true;
        }
    }
    false
}

fn summarize_blocker_reason(work: &Value, run: Option<&Value>) -> String {
    if let Some(r) = run {
        let err = str_field(r, "last_error").trim();
        if !err.is_empty() {
            return truncate_clean(err, 220);
        }
    }
    let notes = str_field(work, "cto_notes").trim();
    if !notes.is_empty() {
        return truncate_clean(notes, 220);
    }
    if let Some(r) = run {
        let sig = str_field(r, "signal_output").trim();
        if !sig.is_empty() {
            return truncate_clean(sig, 220);
        }
    }
    let st = str_field(work, "work_status").trim();
    match st {
        "waiting_on_founder" => {
            "Waiting on Founder credentials, policy sign-off, or gate decision".to_string()
        }
        "needs_attention" => {
            "Execution flagged needs_attention and requires Founder triage".to_string()
        }
        "agent_paused" => "Autonomous worker paused after bounded retry attempts".to_string(),
        other => format!("Paused in status `{}`", other),
    }
}

fn summarize_pr_decision_reason(work: &Value, run: Option<&Value>) -> (u8, String) {
    if let Some(r) = run {
        let err = str_field(r, "last_error").trim();
        if !err.is_empty() {
            return (3, truncate_clean(err, 220));
        }
        let sig = str_field(r, "signal_output").trim();
        if !sig.is_empty() {
            let lower = sig.to_ascii_lowercase();
            let urgent = lower.contains("conflict")
                || lower.contains("failed")
                || lower.contains("blocked")
                || lower.contains("changes_requested");
            return (if urgent { 3 } else { 4 }, truncate_clean(sig, 220));
        }
    }
    let notes = str_field(work, "cto_notes").trim();
    if !notes.is_empty() {
        return (4, truncate_clean(notes, 220));
    }
    (
        4,
        "Open PR watching CI checks and merge readiness".to_string(),
    )
}

fn build_highlight_reel(
    shipped_report: &Value,
    done_items: &[StoredRecord],
    done_runs: &HashMap<String, StoredRecord>,
    now_secs: u64,
) -> Value {
    let deliveries_last_24h = shipped_report
        .pointer("/summary/deliveries_last_24h")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut merged_24h_count = 0u64;
    let mut items: Vec<Value> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    if let Some(deliveries) = shipped_report.get("deliveries").and_then(Value::as_array) {
        for d in deliveries {
            let verdict = str_field(d, "verdict");
            let badge = str_field(d, "badge");
            let is_merged_or_verified = verdict == "merged"
                || matches!(
                    badge,
                    "PR MERGED" | "SELF-UPGRADE MERGED" | "PAPERCUT VERIFIED" | "APP UPGRADED"
                );
            if !is_merged_or_verified {
                continue;
            }
            let ts_epoch = d
                .get("timestamp_epoch")
                .and_then(Value::as_u64)
                .or_else(|| parse_any_rfc3339_secs(str_field(d, "timestamp")))
                .unwrap_or(0);
            if ts_epoch > 0 && now_secs.saturating_sub(ts_epoch) <= 86_400 {
                merged_24h_count += 1;
            }
            if items.len() < HIGHLIGHT_REEL_LIMIT {
                let title = str_field(d, "title").trim();
                if title.is_empty() {
                    continue;
                }
                let wid = str_field(d, "work_item_id").trim();
                let dedup = if !wid.is_empty() {
                    wid.to_string()
                } else {
                    title.to_ascii_lowercase()
                };
                if seen_keys.insert(dedup) {
                    items.push(json!({
                        "title": title,
                        "owner_agent": str_field(d, "actor"),
                        "domain": str_field(d, "domain"),
                        "url": str_field(d, "pr_url"),
                        "delivered_at": str_field(d, "timestamp"),
                    }));
                }
            }
        }
    }

    if items.len() < HIGHLIGHT_REEL_LIMIT {
        for done in done_items {
            if items.len() >= HIGHLIGHT_REEL_LIMIT {
                break;
            }
            let w = &done.record;
            if str_field(w, "work_status") != "completed" {
                continue;
            }
            let iid = crate::work_index::item_id(done);
            let title = str_field(w, "title").trim();
            if title.is_empty() || !seen_keys.insert(iid.to_string()) {
                continue;
            }
            let domain = str_field(w, "domain");
            let run_val = done_runs.get(iid).map(|r| &r.record);
            let url = resolve_pr_url(domain, run_val);
            let delivered_at = str_field(w, "finished_at");
            let delivered_at = if delivered_at.is_empty() {
                str_field(w, "updated_at")
            } else {
                delivered_at
            };
            items.push(json!({
                "title": title,
                "owner_agent": str_field(w, "owner_agent"),
                "domain": domain,
                "url": url,
                "delivered_at": delivered_at,
            }));
        }
    }

    let summary_merged = shipped_report
        .pointer("/summary/external_prs_merged")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + shipped_report
            .pointer("/summary/self_upgrades_merged")
            .and_then(Value::as_u64)
            .unwrap_or(0);
    let merged_count = if merged_24h_count > 0 {
        merged_24h_count
    } else {
        summary_merged
    };

    json!({
        "deliveries_last_24h": deliveries_last_24h,
        "merged_count": merged_count,
        "merged_last_24h": merged_24h_count,
        "items": items,
    })
}

/// Builds the Founder "Morning Coffee" 30-Second Decision Deck:
/// up to 25 urgency-ranked actionable cards across work blockers, open PR decisions,
/// and ready-to-promote projects, paired with a 24-hour shipped highlight reel.
pub async fn build_decision_deck(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let (open_res, done_res, agents_res, project_reg, shipped_res) = tokio::join!(
        crate::work_index::open_items(&sup.db),
        crate::work_index::done_items(&sup.db, Some(DONE_ITEMS_DECK_LIMIT)),
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
        crate::probes::probe_project_register(),
        crate::shipped::collect_shipped_report(&sup.db),
    );

    let open_items = open_res?;
    let done_items = done_res?;
    let agent_records = agents_res?;
    let shipped_report = shipped_res.unwrap_or_else(|_| json!({}));

    let mut agent_health_by_id: HashMap<String, String> = HashMap::new();
    for rec in &agent_records {
        let aid = str_field(&rec.record, "agent_id").trim();
        let id = if aid.is_empty() {
            rec.key.hash.as_str()
        } else {
            aid
        };
        agent_health_by_id.insert(
            id.to_string(),
            str_field(&rec.record, "health_signal").to_string(),
        );
    }

    let mut run_lookup_ids: Vec<&str> = open_items.iter().map(crate::work_index::item_id).collect();
    for d in done_items.iter().take(HIGHLIGHT_REEL_LIMIT * 2) {
        run_lookup_ids.push(crate::work_index::item_id(d));
    }
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &run_lookup_ids).await?;
    let now_secs = now_epoch_secs();

    let mut ranked_cards: Vec<(u8, u64, String, Value)> = Vec::new();

    for stored in &open_items {
        let w = &stored.record;
        let item_id = crate::work_index::item_id(stored);
        if item_id.is_empty() {
            continue;
        }
        let status = str_field(w, "work_status").trim();
        let owner_raw = str_field(w, "owner_agent").trim();
        let agent_id = if owner_raw.is_empty() {
            "CEO"
        } else {
            owner_raw
        };
        let title = str_field(w, "title").trim();
        let domain = str_field(w, "domain").trim();
        let run = runs_by_id.get(item_id).map(|r| &r.record);
        let pr_url = resolve_pr_url(domain, run);
        let updated_str = run
            .map(|r| str_field(r, "updated_at"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| str_field(w, "updated_at"));
        let ts_secs = parse_any_rfc3339_secs(updated_str)
            .or_else(|| parse_any_rfc3339_secs(str_field(w, "created_at")))
            .unwrap_or(now_secs);
        let age_secs = now_secs.saturating_sub(ts_secs);
        let agent_degraded = agent_health_by_id
            .get(agent_id)
            .is_some_and(|h| h == "degraded");

        match status {
            "waiting_on_founder" | "needs_attention" | "agent_paused" => {
                let base_rank: u8 = match status {
                    "waiting_on_founder" => 0,
                    "needs_attention" => 1,
                    _ => {
                        if agent_degraded {
                            1
                        } else {
                            2
                        }
                    }
                };
                let why_stuck = summarize_blocker_reason(w, run);
                let card_id = format!("work:{}", item_id);
                let card = json!({
                    "card_id": card_id,
                    "kind": "work_blocker",
                    "target_id": item_id,
                    "agent_id": agent_id,
                    "title": title,
                    "why_stuck": why_stuck,
                    "recommended_action": "Retry worker (Y), Redirect with guidance (R), or Dismiss (N)",
                    "domain": domain,
                    "pr_url": pr_url,
                    "age_secs": age_secs,
                    "target_status": "",
                    "work_status": status,
                });
                ranked_cards.push((base_rank, age_secs, card_id, card));
            }
            "pr_open" => {
                let (rank, why_stuck) = summarize_pr_decision_reason(w, run);
                let card_id = format!("pr:{}", item_id);
                let card = json!({
                    "card_id": card_id,
                    "kind": "pr_decision",
                    "target_id": item_id,
                    "agent_id": agent_id,
                    "title": title,
                    "why_stuck": why_stuck,
                    "recommended_action": "Wake PR Shepherd / Merge (M), Retry/Rebase (Y), or Dismiss (N)",
                    "domain": domain,
                    "pr_url": pr_url,
                    "age_secs": age_secs,
                    "target_status": "",
                    "work_status": status,
                });
                ranked_cards.push((rank, age_secs, card_id, card));
            }
            _ => {}
        }
    }

    if project_reg.available {
        for p in &project_reg.projects {
            let status_lc = p.status.trim().to_ascii_lowercase();
            if !matches!(status_lc.as_str(), "building" | "alpha" | "beta")
                || p.north_star.trim().is_empty()
            {
                continue;
            }
            let Some(next_status) = next_project_status(&status_lc) else {
                continue;
            };
            if project_has_open_blocker(p, &open_items, &runs_by_id) {
                continue;
            }
            let agent_id = if p.owner.trim().is_empty() {
                "CEO"
            } else {
                p.owner.trim()
            };
            let display_name = if p.name.trim().is_empty() {
                p.slug.trim()
            } else {
                p.name.trim()
            };
            let age_secs = parse_any_rfc3339_secs(&p.status_since)
                .or_else(|| parse_any_rfc3339_secs(&p.updated_at))
                .map(|ts| now_secs.saturating_sub(ts))
                .unwrap_or(0);
            let card_id = format!("project:{}", p.slug);
            let card = json!({
                "card_id": card_id,
                "kind": "project_promotion",
                "target_id": p.slug,
                "agent_id": agent_id,
                "title": format!("Promote '{}' from {} -> {}", display_name, p.status, next_status),
                "why_stuck": format!("0 open LastCorp blockers; North Star: {}", truncate_clean(&p.north_star, 180)),
                "recommended_action": format!("Promote to {} (Y)", next_status),
                "domain": p.areas.join(", "),
                "pr_url": "",
                "age_secs": age_secs,
                "target_status": next_status,
            });
            ranked_cards.push((5, age_secs, card_id, card));
        }
    }

    ranked_cards.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    ranked_cards.truncate(MAX_DECISION_CARDS);
    let cards: Vec<Value> = ranked_cards.into_iter().map(|(_, _, _, c)| c).collect();

    let highlight_reel = build_highlight_reel(&shipped_report, &done_items, &runs_by_id, now_secs);

    Ok(json!({
        "total_pending": cards.len(),
        "inbox_zero": cards.is_empty(),
        "cards": cards,
        "highlight_reel_24h": highlight_reel,
    }))
}

fn bad_request(msg: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 400,
        code: "bad_request".to_string(),
        message: msg.into(),
        index: None,
        reason: None,
    }
}

fn not_found(msg: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 404,
        code: "not_found".to_string(),
        message: msg.into(),
        index: None,
        reason: None,
    }
}

async fn read_work_and_run_batched(
    sup: &CompanySupervisor,
    item_id: &str,
) -> Result<(Option<StoredRecord>, Option<StoredRecord>), LastDbError> {
    let keys = [
        (SCHEMA_WORK_ITEM, item_id, None),
        (SCHEMA_WORKER_RUN, item_id, None),
    ];
    let mut rows = sup.db.read_keys(&keys).await?.into_iter();
    let work = rows.next().flatten();
    let run = rows.next().flatten();
    Ok((work, run))
}

async fn cleanup_worktree_dir_if_safe(wt_raw: &str) -> bool {
    let wt = wt_raw.trim();
    let wt_path = Path::new(wt);
    if wt.is_empty()
        || wt == "cross-repo-audit"
        || wt.contains("..")
        || !crate::config_env::is_managed_worktree_path(wt_path)
    {
        return false;
    }
    if crate::config_env::refuse_install_tree(wt_path, "decision deck dismiss cleanup").is_err() {
        return false;
    }
    if !wt_path.is_dir() {
        return false;
    }
    tokio::fs::remove_dir_all(wt_path).await.is_ok()
}

fn spawn_autonomy_wake(sup: &CompanySupervisor, owner_agent: &str) {
    let bg_sup = sup.clone();
    let bg_owner = owner_agent.trim().to_string();
    tokio::spawn(async move {
        if !bg_owner.is_empty() {
            bg_sup.wake_agent(&bg_owner).await;
        } else {
            bg_sup.wake_agent("CEO").await;
        }
        let _ = crate::autonomy::run_manual_autonomy_pass(&bg_sup).await;
    });
}

/// Executes a single-keystroke Founder Decision Deck action (`approve`, `reject`, `redirect`,
/// or `merge`) on a `work:<id>`, `pr:<id>`, or `project:<slug>` card.
pub async fn act_on_decision_card(
    sup: &CompanySupervisor,
    req: DecisionActReq,
) -> Result<Value, LastDbError> {
    let card_id = req.card_id.trim().to_string();
    let Some((prefix, raw_target)) = card_id.split_once(':') else {
        return Err(bad_request(
            "card_id must be shaped as work:<id>, pr:<id>, or project:<slug>",
        ));
    };
    let target = raw_target.trim();
    if target.is_empty() {
        return Err(bad_request("card_id target identifier cannot be empty"));
    }

    let action_norm = match req.action.trim().to_ascii_lowercase().as_str() {
        "approve" | "y" | "yes" | "retry" => "approve",
        "reject" | "n" | "no" | "dismiss" => "reject",
        "redirect" | "r" => "redirect",
        "merge" | "m" => "merge",
        other => {
            return Err(bad_request(format!(
                "unsupported decision deck action `{}`",
                other
            )));
        }
    };
    let note = req.note.as_deref().map(str::trim).unwrap_or("").to_string();

    match prefix {
        "work" | "pr" => {
            let (work_opt, run_opt) = read_work_and_run_batched(sup, target).await?;
            let Some(work_rec) = work_opt else {
                return Err(not_found(format!("work item {} not found", target)));
            };
            if crate::agent_tools::is_managed_work(&work_rec.record) {
                return Err(bad_request("managed work uses agent runtime controls"));
            }
            let owner_agent = str_field(&work_rec.record, "owner_agent")
                .trim()
                .to_string();
            let wake_target = if owner_agent.is_empty() {
                "CEO".to_string()
            } else {
                owner_agent.clone()
            };
            let prev_status = str_field(&work_rec.record, "work_status").to_string();
            let prev_summary = str_field(&work_rec.record, "summary").to_string();
            let work_title = str_field(&work_rec.record, "title").to_string();
            let domain = str_field(&work_rec.record, "domain").to_string();
            let now = now_rfc3339();

            match action_norm {
                "approve" => {
                    sup.db
                        .upsert_with(SCHEMA_WORK_ITEM, target, None, |existing| {
                            let mut r = existing
                                .map(|e| e.record.clone())
                                .unwrap_or_else(|| json!({ "item_id": target }));
                            if !note.is_empty() {
                                let cur_sum = str_field(&r, "summary").trim().to_string();
                                r["summary"] = json!(if cur_sum.is_empty() {
                                    format!("Founder Guidance: {}", note)
                                } else {
                                    format!("{}\n\nFounder Guidance: {}", cur_sum, note)
                                });
                            }
                            r["work_status"] = json!("active");
                            r["finished"] = json!(false);
                            r["finished_at"] = Value::Null;
                            r["updated_at"] = json!(now);
                            r
                        })
                        .await?;

                    if run_opt.is_some() {
                        sup.db
                            .upsert_with(SCHEMA_WORKER_RUN, target, None, |existing| {
                                let mut r = existing
                                    .map(|e| e.record.clone())
                                    .unwrap_or_else(|| json!({ "item_id": target }));
                                r["exec_stage"] = json!("queued");
                                r["last_error"] = json!("");
                                r["updated_at"] = json!(now);
                                r
                            })
                            .await?;
                    }

                    let summary = format!(
                        "Re-queued `{}` for {} from Founder Decision Deck",
                        target, wake_target
                    );
                    sup.log_ledger(
                        "FOUNDER",
                        "WORK_RETRY_TRIGGERED",
                        target,
                        "approved",
                        &summary,
                        json!({
                            "card_id": card_id,
                            "item_id": target,
                            "owner_agent": owner_agent,
                            "previous_status": prev_status,
                            "note": note,
                        }),
                    )
                    .await?;

                    sup.wake_agent(&wake_target).await;
                    spawn_autonomy_wake(sup, &wake_target);

                    Ok(json!({
                        "ok": true,
                        "card_id": req.card_id,
                        "action": req.action,
                        "summary": summary,
                    }))
                }
                "redirect" => {
                    let redirect_note = if note.is_empty() {
                        "Re-evaluate approach and retry with fresh operational proof".to_string()
                    } else {
                        note.clone()
                    };

                    sup.db
                        .upsert_with(SCHEMA_WORK_ITEM, target, None, |existing| {
                            let mut r = existing
                                .map(|e| e.record.clone())
                                .unwrap_or_else(|| json!({ "item_id": target }));
                            let cur_sum = str_field(&r, "summary").trim().to_string();
                            r["summary"] = json!(if cur_sum.is_empty() {
                                format!("Founder Redirect Note: {}", redirect_note)
                            } else {
                                format!("{}\n\nFounder Redirect Note: {}", cur_sum, redirect_note)
                            });
                            r["work_status"] = json!("active");
                            r["finished"] = json!(false);
                            r["finished_at"] = Value::Null;
                            r["updated_at"] = json!(now);
                            r
                        })
                        .await?;

                    if run_opt.is_some() {
                        sup.db
                            .upsert_with(SCHEMA_WORKER_RUN, target, None, |existing| {
                                let mut r = existing
                                    .map(|e| e.record.clone())
                                    .unwrap_or_else(|| json!({ "item_id": target }));
                                r["exec_stage"] = json!("queued");
                                r["last_error"] = json!("");
                                r["updated_at"] = json!(now);
                                r
                            })
                            .await?;
                    }

                    let subject = format!(
                        "Founder Redirect on {}: {}",
                        target,
                        truncate_clean(&work_title, 72)
                    );
                    let body = format!(
                        "Founder Redirect Note for `{}`:\n\n{}",
                        target, redirect_note
                    );
                    sup.post_message(
                        &wake_target,
                        &format!("work-{}", target),
                        "FOUNDER",
                        &wake_target,
                        "directive",
                        &subject,
                        &body,
                        "unread",
                        target,
                    )
                    .await?;

                    let summary = format!(
                        "Redirected `{}` to {} with Founder guidance and re-queued worker",
                        target, wake_target
                    );
                    sup.log_ledger(
                        "FOUNDER",
                        "DECISION_DECK_REDIRECTED",
                        target,
                        "approved",
                        &summary,
                        json!({
                            "card_id": card_id,
                            "item_id": target,
                            "owner_agent": wake_target,
                            "note": redirect_note,
                        }),
                    )
                    .await?;

                    sup.wake_agent(&wake_target).await;
                    spawn_autonomy_wake(sup, &wake_target);

                    Ok(json!({
                        "ok": true,
                        "card_id": req.card_id,
                        "action": req.action,
                        "summary": summary,
                    }))
                }
                "reject" => {
                    crate::human_gates::close_dismissed_work_item_papercut(
                        sup,
                        target,
                        &prev_summary,
                    )
                    .await;

                    let wt_removed = match run_opt
                        .as_ref()
                        .and_then(|r| r.record.get("worktree_path"))
                        .and_then(Value::as_str)
                    {
                        Some(wt) => cleanup_worktree_dir_if_safe(wt).await,
                        None => false,
                    };

                    let dismiss_note = if note.is_empty() {
                        "Dismissed from Founder Decision Deck".to_string()
                    } else {
                        format!("Founder Decision Deck Dismiss: {}", note)
                    };

                    sup.db
                        .upsert_with(SCHEMA_WORK_ITEM, target, None, |existing| {
                            let mut r = existing
                                .map(|e| e.record.clone())
                                .unwrap_or_else(|| json!({ "item_id": target }));
                            r["work_status"] = json!("rejected");
                            r["finished"] = json!(true);
                            r["finished_at"] = json!(now);
                            r["updated_at"] = json!(now);
                            let prev_notes = str_field(&r, "cto_notes").trim().to_string();
                            r["cto_notes"] = json!(if prev_notes.is_empty() {
                                dismiss_note.clone()
                            } else {
                                format!("{} · {}", prev_notes, dismiss_note)
                            });
                            r
                        })
                        .await?;

                    if run_opt.is_some() {
                        sup.db
                            .upsert_with(SCHEMA_WORKER_RUN, target, None, |existing| {
                                let mut r = existing
                                    .map(|e| e.record.clone())
                                    .unwrap_or_else(|| json!({ "item_id": target }));
                                r["exec_stage"] = json!("cancelled");
                                r["worktree_path"] = json!("");
                                r["updated_at"] = json!(now);
                                r
                            })
                            .await?;
                    }

                    let summary = format!("Dismissed work item `{}` from Decision Deck", target);
                    sup.log_ledger(
                        "FOUNDER",
                        "WORK_DISMISSED",
                        target,
                        "rejected",
                        &summary,
                        json!({
                            "card_id": card_id,
                            "item_id": target,
                            "previous_status": prev_status,
                            "note": note,
                            "worktree_removed": wt_removed,
                        }),
                    )
                    .await?;

                    Ok(json!({
                        "ok": true,
                        "card_id": req.card_id,
                        "action": req.action,
                        "summary": summary,
                    }))
                }
                "merge" => {
                    sup.wake_agent(&wake_target).await;
                    let (gh_repo, pr_num) =
                        extract_repo_and_pr_number(&domain, run_opt.as_ref().map(|r| &r.record));

                    let summary = if !gh_repo.is_empty() && !pr_num.is_empty() {
                        let armed = crate::pr_shepherd::arm_pr_automerge(
                            sup,
                            &wake_target,
                            target,
                            &gh_repo,
                            &pr_num,
                        )
                        .await;
                        if armed {
                            format!(
                                "Armed GitHub auto-merge (--auto --squash) on `{}#{}` and woke {}",
                                gh_repo, pr_num, wake_target
                            )
                        } else {
                            let msg = format!(
                                "Triggered PR Shepherd merge check on `{}#{}` and woke {}",
                                gh_repo, pr_num, wake_target
                            );
                            let _ = sup
                                .log_ledger(
                                    "FOUNDER",
                                    "DECISION_DECK_MERGE_TRIGGERED",
                                    target,
                                    "info",
                                    &msg,
                                    json!({
                                        "card_id": card_id,
                                        "item_id": target,
                                        "repo": gh_repo,
                                        "pr_number": pr_num,
                                        "owner_agent": wake_target,
                                    }),
                                )
                                .await;
                            msg
                        }
                    } else {
                        let msg = format!(
                            "Woke {} to evaluate merge readiness for `{}`",
                            wake_target, target
                        );
                        sup.log_ledger(
                            "FOUNDER",
                            "DECISION_DECK_MERGE_TRIGGERED",
                            target,
                            "info",
                            &msg,
                            json!({
                                "card_id": card_id,
                                "item_id": target,
                                "owner_agent": wake_target,
                            }),
                        )
                        .await?;
                        msg
                    };

                    spawn_autonomy_wake(sup, &wake_target);

                    Ok(json!({
                        "ok": true,
                        "card_id": req.card_id,
                        "action": req.action,
                        "summary": summary,
                    }))
                }
                _ => Err(bad_request("unsupported action for work/pr card")),
            }
        }
        "project" => {
            let reg = crate::probes::probe_project_register().await;
            let found = reg.projects.iter().find(|p| p.slug == target);
            let cur_status = found
                .map(|p| p.status.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "building".to_string());
            let owner_agent = found
                .map(|p| p.owner.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("CEO")
                .to_string();

            match action_norm {
                "approve" => {
                    let Some(next_st) = next_project_status(&cur_status) else {
                        return Err(bad_request(format!(
                            "project `{}` at status `{}` has no further promotion step",
                            target, cur_status
                        )));
                    };
                    let reason = if note.is_empty() {
                        format!(
                            "Promoted {} -> {} via Founder Decision Deck",
                            cur_status, next_st
                        )
                    } else {
                        format!(
                            "Promoted {} -> {} via Founder Decision Deck: {}",
                            cur_status, next_st, note
                        )
                    };
                    let Some(mut cmd) =
                        crate::registry_catalog::declared_project_register_cli_command(&[
                            "--by", "FOUNDER", "set", target, next_st, "--reason", &reason,
                        ])
                    else {
                        return Err(LastDbError {
                            status: 503,
                            code: "project_register_unavailable".to_string(),
                            message: "Declared project-register CLI is not installed or active"
                                .to_string(),
                            index: None,
                            reason: None,
                        });
                    };

                    let out = tokio::time::timeout(
                        Duration::from_secs(8),
                        cmd.kill_on_drop(true).output(),
                    )
                    .await
                    .map_err(|_| LastDbError {
                        status: 504,
                        code: "project_register_timeout".to_string(),
                        message: "project-register CLI timed out after 8s".to_string(),
                        index: None,
                        reason: None,
                    })?
                    .map_err(|e| LastDbError {
                        status: 502,
                        code: "project_register_spawn_failed".to_string(),
                        message: format!("failed to execute project-register CLI: {}", e),
                        index: None,
                        reason: None,
                    })?;

                    if !out.status.success() {
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        return Err(LastDbError {
                            status: 502,
                            code: "project_register_error".to_string(),
                            message: if stderr.is_empty() {
                                format!("project-register CLI exited with {}", out.status)
                            } else {
                                stderr
                            },
                            index: None,
                            reason: None,
                        });
                    }

                    crate::probes::invalidate_project_register_probe_cache();

                    let summary = format!(
                        "Promoted project `{}` from `{}` to `{}`",
                        target, cur_status, next_st
                    );
                    sup.log_ledger(
                        "FOUNDER",
                        "DECISION_DECK_PROMOTED",
                        target,
                        "approved",
                        &summary,
                        json!({
                            "card_id": card_id,
                            "slug": target,
                            "previous_status": cur_status,
                            "next_status": next_st,
                            "reason": reason,
                        }),
                    )
                    .await?;

                    Ok(json!({
                        "ok": true,
                        "card_id": req.card_id,
                        "action": req.action,
                        "summary": summary,
                    }))
                }
                "reject" => {
                    let summary = format!(
                        "Skipped promotion for project `{}` (remains `{}`)",
                        target, cur_status
                    );
                    sup.log_ledger(
                        "FOUNDER",
                        "DECISION_DECK_PROJECT_SNOOZED",
                        target,
                        "info",
                        &summary,
                        json!({
                            "card_id": card_id,
                            "slug": target,
                            "status": cur_status,
                            "note": note,
                        }),
                    )
                    .await?;

                    Ok(json!({
                        "ok": true,
                        "card_id": req.card_id,
                        "action": req.action,
                        "summary": summary,
                    }))
                }
                "redirect" => {
                    let guidance = if note.is_empty() {
                        format!(
                            "Review promotion readiness criteria for project `{}`",
                            target
                        )
                    } else {
                        note.clone()
                    };
                    sup.post_message(
                        &owner_agent,
                        &format!("project-{}", target),
                        "FOUNDER",
                        &owner_agent,
                        "directive",
                        &format!("Founder Project Guidance: {}", target),
                        &guidance,
                        "unread",
                        target,
                    )
                    .await?;
                    sup.wake_agent(&owner_agent).await;

                    let summary = format!(
                        "Sent Founder guidance for project `{}` to {}",
                        target, owner_agent
                    );
                    sup.log_ledger(
                        "FOUNDER",
                        "DECISION_DECK_REDIRECTED",
                        target,
                        "info",
                        &summary,
                        json!({
                            "card_id": card_id,
                            "slug": target,
                            "owner_agent": owner_agent,
                            "note": guidance,
                        }),
                    )
                    .await?;

                    Ok(json!({
                        "ok": true,
                        "card_id": req.card_id,
                        "action": req.action,
                        "summary": summary,
                    }))
                }
                _ => Err(bad_request(
                    "project promotion cards support approve, reject, or redirect",
                )),
            }
        }
        other => Err(bad_request(format!("unknown card_id prefix `{}`", other))),
    }
}

fn compact_diff_stat(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let last_line = trimmed
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(trimmed);

    if last_line.contains("changed")
        && (last_line.contains("insertion") || last_line.contains("deletion"))
    {
        let mut files: Option<u64> = None;
        let mut add: u64 = 0;
        let mut del: u64 = 0;
        for part in last_line.split(',') {
            let p = part.trim();
            let num = p
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok());
            if p.contains("file") {
                files = num;
            } else if p.contains("insertion") || p.contains("(+) ") || p.ends_with("(+)") {
                add = num.unwrap_or(0);
            } else if p.contains("deletion") || p.ends_with("(-)") {
                del = num.unwrap_or(0);
            }
        }
        return match files {
            Some(f) => format!("+{} / -{} ({}f)", add, del, f),
            None => format!("+{} / -{}", add, del),
        };
    }

    truncate_clean(last_line, 48)
}

fn item_floor_priority(status: &str, is_running: bool) -> u8 {
    if status == "executing" || is_running {
        0
    } else if matches!(status, "waiting_on_founder" | "needs_attention") {
        1
    } else if status == "pr_open" {
        2
    } else if status == "agent_paused" {
        3
    } else if matches!(status, "active" | "proposed" | "cto_review") {
        4
    } else {
        5
    }
}

fn tier_sort_rank(tier: &str, agent_id: &str) -> (u8, u8) {
    let exec_order = match agent_id {
        "CEO" => 0,
        "CTO" => 1,
        "COO" => 2,
        _ => 9,
    };
    let t = match tier.trim().to_ascii_lowercase().as_str() {
        "executive" => 0,
        "guardian" => 1,
        "worker" => 2,
        _ => 3,
    };
    (t, exec_order)
}

fn classify_ledger_arc_kind(action_type: &str, actor_id: &str) -> &'static str {
    let upper = action_type.to_ascii_uppercase();
    if upper.contains("WAR_ROOM") {
        "war_room"
    } else if upper.contains("CONTRACT") {
        "contract_approval"
    } else if upper.contains("CONSULT") || upper.contains("PEER") {
        "consultation"
    } else if upper.contains("REROUTE") || upper.contains("DELEGAT") || upper.contains("DISPATCH") {
        "delegation"
    } else if upper.contains("PR_") || upper.contains("SHEPHERD") {
        "pr_shepherd"
    } else if actor_id == "FOUNDER" {
        "founder_directive"
    } else {
        "coordination"
    }
}

/// Builds the Live "Company Floor" Pulse Map:
/// real-time station cards for every registered teammate (`coding`, `watching_ci`,
/// `needs_founder`, `queued_work`, or `monitoring`) plus up to 16 live inter-agent arcs.
pub async fn build_company_floor(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let (agents_res, open_res, ledger_res) = tokio::join!(
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
        crate::work_index::open_items(&sup.db),
        sup.db.read_range(
            SCHEMA_ACTION_LEDGER,
            "GLOBAL",
            None,
            None,
            FLOOR_LEDGER_LIMIT
        ),
    );

    let agent_records = agents_res?;
    let open_items = open_res?;
    let ledger_records = ledger_res?;

    let open_ids: Vec<&str> = open_items.iter().map(crate::work_index::item_id).collect();
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &open_ids).await?;

    let mut running_ids: HashSet<String> = HashSet::new();
    for iid in &open_ids {
        if sup.workers.is_running(iid).await {
            running_ids.insert((*iid).to_string());
        }
    }

    let mut known_participants: HashSet<String> = HashSet::from([
        "FOUNDER".to_string(),
        "CEO".to_string(),
        "CTO".to_string(),
        "COO".to_string(),
    ]);
    for rec in &agent_records {
        let aid = str_field(&rec.record, "agent_id").trim();
        let id = if aid.is_empty() {
            rec.key.hash.as_str()
        } else {
            aid
        };
        if !id.is_empty() {
            known_participants.insert(id.to_string());
        }
    }

    let mut items_by_owner: HashMap<String, Vec<&StoredRecord>> = HashMap::new();
    let mut owner_by_item_id: HashMap<String, String> = HashMap::new();
    for item in &open_items {
        let iid = crate::work_index::item_id(item);
        let owner = str_field(&item.record, "owner_agent").trim();
        if !owner.is_empty() {
            items_by_owner
                .entry(owner.to_string())
                .or_default()
                .push(item);
            if !iid.is_empty() {
                owner_by_item_id.insert(iid.to_string(), owner.to_string());
            }
        }
    }

    let now_secs = now_epoch_secs();
    let mut active_coders = 0usize;
    let mut watching_ci = 0usize;
    let mut needs_founder = 0usize;
    let mut sortable_stations: Vec<((u8, u8), String, Value)> =
        Vec::with_capacity(agent_records.len());

    for stored in &agent_records {
        let a = &stored.record;
        let aid_raw = str_field(a, "agent_id").trim();
        let agent_id = if aid_raw.is_empty() {
            stored.key.hash.as_str()
        } else {
            aid_raw
        };
        if agent_id.is_empty() {
            continue;
        }
        let title = str_field(a, "title");
        let tier = str_field(a, "tier");
        let health_signal = str_field(a, "health_signal");
        let current_focus = str_field(a, "current_focus").trim();
        let last_heartbeat_at = str_field(a, "last_heartbeat_at");
        let cycle_count = a
            .get("cycle_count")
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .or_else(|| v.as_u64())
            })
            .unwrap_or(0);

        let agent_running_direct = sup.workers.is_running(agent_id).await;
        let owned = items_by_owner.get(agent_id).map_or(&[][..], Vec::as_slice);

        let primary_item = owned.iter().copied().min_by(|x, y| {
            let x_id = crate::work_index::item_id(x);
            let y_id = crate::work_index::item_id(y);
            let x_pri = item_floor_priority(
                str_field(&x.record, "work_status"),
                running_ids.contains(x_id),
            );
            let y_pri = item_floor_priority(
                str_field(&y.record, "work_status"),
                running_ids.contains(y_id),
            );
            let x_ts = parse_any_rfc3339_secs(str_field(&x.record, "updated_at")).unwrap_or(0);
            let y_ts = parse_any_rfc3339_secs(str_field(&y.record, "updated_at")).unwrap_or(0);
            x_pri.cmp(&y_pri).then_with(|| y_ts.cmp(&x_ts))
        });

        let owns_coding = agent_running_direct
            || owned.iter().any(|w| {
                let iid = crate::work_index::item_id(w);
                str_field(&w.record, "work_status") == "executing" || running_ids.contains(iid)
            });
        let owns_pr_open = owned
            .iter()
            .any(|w| str_field(&w.record, "work_status") == "pr_open");
        let owns_founder_blocker = owned.iter().any(|w| {
            matches!(
                str_field(&w.record, "work_status"),
                "waiting_on_founder" | "needs_attention" | "agent_paused"
            )
        });
        let owns_queued = owned.iter().any(|w| {
            matches!(
                str_field(&w.record, "work_status"),
                "active" | "proposed" | "cto_review"
            )
        });

        let activity_state = if owns_coding {
            active_coders += 1;
            "coding"
        } else if owns_founder_blocker || (health_signal == "degraded" && !owns_pr_open) {
            needs_founder += 1;
            "needs_founder"
        } else if owns_pr_open {
            watching_ci += 1;
            "watching_ci"
        } else if health_signal == "degraded" {
            needs_founder += 1;
            "needs_founder"
        } else if owns_queued {
            "queued_work"
        } else {
            "monitoring"
        };

        let (work_item_id, live_target, diff_stat, pr_url, ref_updated_at) =
            if let Some(w_rec) = primary_item {
                let iid = crate::work_index::item_id(w_rec);
                let w = &w_rec.record;
                let dom = str_field(w, "domain").trim();
                let w_title = str_field(w, "title").trim();
                let target_label = if !dom.is_empty() && !w_title.is_empty() {
                    format!("{}: {}", dom, truncate_clean(w_title, 72))
                } else if !w_title.is_empty() {
                    truncate_clean(w_title, 84)
                } else if !current_focus.is_empty() {
                    truncate_clean(current_focus, 84)
                } else {
                    truncate_clean(str_field(a, "last_signal_summary"), 84)
                };
                let run = runs_by_id.get(iid).map(|r| &r.record);
                let dstat = run
                    .map(|r| compact_diff_stat(str_field(r, "diff_stat")))
                    .unwrap_or_default();
                let purl = resolve_pr_url(dom, run);
                let upd = run
                    .map(|r| str_field(r, "updated_at"))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| str_field(w, "updated_at"));
                (iid.to_string(), target_label, dstat, purl, upd)
            } else {
                let fallback_focus = if !current_focus.is_empty() {
                    truncate_clean(current_focus, 84)
                } else {
                    truncate_clean(str_field(a, "last_signal_summary"), 84)
                };
                (
                    String::new(),
                    fallback_focus,
                    String::new(),
                    String::new(),
                    last_heartbeat_at,
                )
            };

        let elapsed_secs = parse_any_rfc3339_secs(ref_updated_at)
            .or_else(|| parse_any_rfc3339_secs(last_heartbeat_at))
            .map(|ts| now_secs.saturating_sub(ts))
            .unwrap_or(0);

        let station = json!({
            "agent_id": agent_id,
            "title": title,
            "tier": tier,
            "health_signal": health_signal,
            "activity_state": activity_state,
            "live_target": live_target,
            "work_item_id": work_item_id,
            "diff_stat": diff_stat,
            "pr_url": pr_url,
            "elapsed_secs": elapsed_secs,
            "cycle_count": cycle_count,
            "last_heartbeat_at": last_heartbeat_at,
        });
        sortable_stations.push((
            tier_sort_rank(tier, agent_id),
            agent_id.to_string(),
            station,
        ));
    }

    sortable_stations.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let stations: Vec<Value> = sortable_stations.into_iter().map(|(_, _, s)| s).collect();

    let mut raw_arcs: Vec<(u64, String, String, String, Value)> = Vec::new();

    for item in &open_items {
        let w = &item.record;
        let owner = str_field(w, "owner_agent").trim();
        let req_by = str_field(w, "requested_by").trim();
        let title = str_field(w, "title").trim();
        let updated_at = str_field(w, "updated_at");
        let ts = parse_any_rfc3339_secs(updated_at).unwrap_or(0);

        if !req_by.is_empty()
            && !owner.is_empty()
            && req_by != owner
            && known_participants.contains(req_by)
            && known_participants.contains(owner)
        {
            raw_arcs.push((
                ts,
                req_by.to_string(),
                owner.to_string(),
                "delegation".to_string(),
                json!({
                    "from_agent": req_by,
                    "to_agent": owner,
                    "kind": "delegation",
                    "label": truncate_clean(title, 64),
                    "created_at": updated_at,
                }),
            ));
        }

        if str_field(w, "cto_verdict") == "approved"
            && !owner.is_empty()
            && owner != "CTO"
            && known_participants.contains(owner)
        {
            raw_arcs.push((
                ts,
                "CTO".to_string(),
                owner.to_string(),
                "contract_approval".to_string(),
                json!({
                    "from_agent": "CTO",
                    "to_agent": owner,
                    "kind": "contract_approval",
                    "label": format!("Contract approved: {}", truncate_clean(title, 48)),
                    "created_at": updated_at,
                }),
            ));
        }
    }

    for entry in &ledger_records {
        let rec = &entry.record;
        let from_agent = str_field(rec, "actor_id").trim();
        if from_agent.is_empty() || !known_participants.contains(from_agent) {
            continue;
        }
        let action_type = str_field(rec, "action_type").trim();
        let target_id = str_field(rec, "target_id").trim();
        let summary = str_field(rec, "summary").trim();
        let created_at = str_field(rec, "created_at");
        let ts = parse_any_rfc3339_secs(created_at).unwrap_or(0);

        let mut to_agent = if known_participants.contains(target_id) && target_id != from_agent {
            target_id.to_string()
        } else if let Some(owner) = owner_by_item_id.get(target_id) {
            if owner != from_agent {
                owner.clone()
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        if to_agent.is_empty() {
            let payload_raw = str_field(rec, "payload_json");
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(payload_raw) {
                for key in [
                    "to_agent",
                    "target_agent",
                    "recipient_id",
                    "peer_agent",
                    "owner_agent",
                    "guardian_id",
                    "agent_id",
                ] {
                    if let Some(cand) =
                        map.get(key)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|c| {
                                !c.is_empty() && *c != from_agent && known_participants.contains(*c)
                            })
                    {
                        to_agent = cand.to_string();
                        break;
                    }
                }
            }
        }

        if to_agent.is_empty() {
            continue;
        }

        let kind = classify_ledger_arc_kind(action_type, from_agent);
        let label = if !summary.is_empty() {
            truncate_clean(summary, 68)
        } else {
            action_type.to_string()
        };
        raw_arcs.push((
            ts,
            from_agent.to_string(),
            to_agent.clone(),
            kind.to_string(),
            json!({
                "from_agent": from_agent,
                "to_agent": to_agent,
                "kind": kind,
                "label": label,
                "created_at": created_at,
            }),
        ));
    }

    raw_arcs.sort_by(|a, b| b.0.cmp(&a.0));
    let mut seen_arc_pairs: HashSet<(String, String, String)> = HashSet::new();
    let mut arcs: Vec<Value> = Vec::new();
    for (_, from_a, to_a, kind, arc_val) in raw_arcs {
        if seen_arc_pairs.insert((from_a, to_a, kind)) {
            arcs.push(arc_val);
            if arcs.len() >= MAX_FLOOR_ARCS {
                break;
            }
        }
    }

    Ok(json!({
        "active_coders": active_coders,
        "watching_ci": watching_ci,
        "needs_founder": needs_founder,
        "stations": stations,
        "arcs": arcs,
    }))
}
