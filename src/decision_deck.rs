//! Founder "Morning Coffee" 30-Second Decision Deck and Live "Company Floor" Pulse Map.
//!
//! All state is queried directly from LastDB warm-set indexes (`work_index`, `AgentState`,
//! `ActionLedger`) and dynamic App Registry probes (`probe_project_register`, `shipped`)
//! without holding in-memory copies of LastDB records.

use crate::company::CompanySupervisor;
use crate::lastdb::{LastDbError, StoredRecord};
use crate::probes::ProjectRegisterItem;
use crate::schemas::{SCHEMA_ACTION_LEDGER, SCHEMA_AGENT_STATE};
use crate::time_util::{now_epoch_secs, parse_rfc3339_secs};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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

fn project_has_open_blocker(project: &ProjectRegisterItem, open_items: &[StoredRecord]) -> bool {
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
        let is_blocker_status = matches!(
            status,
            "waiting_on_founder" | "needs_attention" | "agent_paused"
        ) || kind == "papercut_fix"
            || iid.starts_with("pc-");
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

fn build_highlight_reel(
    shipped_report: &Value,
    done_items: &[StoredRecord],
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
                "url": "",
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
/// up to 25 ready-to-promote project cards, paired with a 24-hour shipped highlight reel.
pub async fn build_decision_deck(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let (open_res, done_res, project_reg, shipped_res) = tokio::join!(
        crate::work_index::open_items(&sup.db),
        crate::work_index::done_items(&sup.db, Some(DONE_ITEMS_DECK_LIMIT)),
        crate::probes::probe_project_register(),
        crate::shipped::collect_shipped_report(&sup.db),
    );

    let open_items = open_res?;
    let done_items = done_res?;
    let shipped_report = shipped_res.unwrap_or_else(|_| json!({}));

    let now_secs = now_epoch_secs();

    let mut ranked_cards: Vec<(u8, u64, String, Value)> = Vec::new();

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
            if project_has_open_blocker(p, &open_items) {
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

    let highlight_reel = build_highlight_reel(&shipped_report, &done_items, now_secs);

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

/// Executes a single-keystroke Founder Decision Deck action (`approve`, `reject`, or
/// `redirect`) on a `project:<slug>` card.
pub async fn act_on_decision_card(
    sup: &CompanySupervisor,
    req: DecisionActReq,
) -> Result<Value, LastDbError> {
    let card_id = req.card_id.trim().to_string();
    let Some((prefix, raw_target)) = card_id.split_once(':') else {
        return Err(bad_request("card_id must be shaped as project:<slug>"));
    };
    let target = raw_target.trim();
    if target.is_empty() {
        return Err(bad_request("card_id target identifier cannot be empty"));
    }

    let action_norm = match req.action.trim().to_ascii_lowercase().as_str() {
        "approve" | "y" | "yes" => "approve",
        "reject" | "n" | "no" | "dismiss" => "reject",
        "redirect" | "r" => "redirect",
        other => {
            return Err(bad_request(format!(
                "unsupported decision deck action `{}`",
                other
            )));
        }
    };
    let note = req.note.as_deref().map(str::trim).unwrap_or("").to_string();

    match prefix {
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

fn item_floor_priority(status: &str) -> u8 {
    if status == "executing" {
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

        let owned = items_by_owner.get(agent_id).map_or(&[][..], Vec::as_slice);

        let primary_item = owned.iter().copied().min_by(|x, y| {
            let x_pri = item_floor_priority(str_field(&x.record, "work_status"));
            let y_pri = item_floor_priority(str_field(&y.record, "work_status"));
            let x_ts = parse_any_rfc3339_secs(str_field(&x.record, "updated_at")).unwrap_or(0);
            let y_ts = parse_any_rfc3339_secs(str_field(&y.record, "updated_at")).unwrap_or(0);
            x_pri.cmp(&y_pri).then_with(|| y_ts.cmp(&x_ts))
        });

        let owns_coding = owned
            .iter()
            .any(|w| str_field(&w.record, "work_status") == "executing");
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

        let (work_item_id, live_target, ref_updated_at) = if let Some(w_rec) = primary_item {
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
            (iid.to_string(), target_label, str_field(w, "updated_at"))
        } else {
            let fallback_focus = if !current_focus.is_empty() {
                truncate_clean(current_focus, 84)
            } else {
                truncate_clean(str_field(a, "last_signal_summary"), 84)
            };
            (String::new(), fallback_focus, last_heartbeat_at)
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
