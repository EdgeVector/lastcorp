use crate::autonomy::read_autonomy_state;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::SCHEMA_ACTION_LEDGER;

/// Finished WorkItems (newest first) the shipped report reads.
const SHIPPED_DONE_LIMIT: usize = 300;
use crate::time_util::{format_rfc3339_secs, now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone)]
struct GitCommitMeta {
    short_sha: String,
    full_sha: String,
    committed_epoch: u64,
    committed_at: String,
    subject: String,
    rsi_num: Option<u32>,
}

fn extract_rsi_num(s: &str) -> Option<u32> {
    let idx = s.find("[Self-Improve #")?;
    let rest = &s[idx + "[Self-Improve #".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

async fn read_recent_repo_commits(limit: usize) -> Vec<GitCommitMeta> {
    let repo_dir = crate::config_env::app_source_root();
    let fmt = "--format=%h%x1f%H%x1f%ct%x1f%s";
    let max_arg = format!("-n{}", limit);
    let fut = Command::new("git")
        .arg("-C")
        .arg(&repo_dir)
        .args(["log", &max_arg, fmt])
        .output();

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(4), fut).await else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.splitn(4, '\x1f').collect();
        if parts.len() == 4 {
            let epoch = parts[2].trim().parse::<u64>().unwrap_or(0);
            let subject = parts[3].trim().to_string();
            let rsi_num = extract_rsi_num(&subject);
            let full_sha = parts[1].trim().to_string();
            let short = if full_sha.len() >= 7 {
                full_sha[..7].to_string()
            } else {
                parts[0].trim().to_string()
            };
            commits.push(GitCommitMeta {
                short_sha: short,
                full_sha,
                committed_epoch: epoch,
                committed_at: if epoch > 0 {
                    format_rfc3339_secs(epoch)
                } else {
                    String::new()
                },
                subject,
                rsi_num,
            });
        }
    }
    commits
}

async fn read_recent_ledger_records(db: &LastDbClient, max_items: usize) -> Vec<StoredRecord> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    while all.len() < max_items {
        let batch = (max_items - all.len()).min(200);
        let Ok(page) = db
            .read_range_page(
                SCHEMA_ACTION_LEDGER,
                "GLOBAL",
                None,
                None,
                cursor.as_deref(),
                batch,
            )
            .await
        else {
            break;
        };
        if page.records.is_empty() {
            break;
        }
        all.extend(page.records);
        if page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }
    all
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn short_sha(sha: &str) -> String {
    let trimmed = sha.trim();
    if trimmed.len() > 7 {
        trimmed[..7].to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_upgrade_title(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix("feat: ").unwrap_or(s);
    let s = s.strip_prefix("fix: ").unwrap_or(s);
    s.trim().to_ascii_lowercase()
}

fn is_delivery_badge(badge: &str) -> bool {
    matches!(
        badge,
        "PR MERGED" | "SELF-UPGRADE MERGED" | "PAPERCUT VERIFIED" | "PR OPEN" | "APP UPGRADED"
    )
}

/// Returns `true` when a completed WorkItem's `signal_output` indicates it resolved WITHOUT
/// merging its PR or landing a new self-upgrade commit (e.g. closed/superseded PR, auto-cleared
/// workflow, upstream-reconciled papercut, or retired item).
fn non_merged_completion(signal: &str) -> bool {
    let trimmed = signal.trim();
    if trimmed.contains("MERGED on ") || trimmed.contains("MERGED in ") {
        return false;
    }
    trimmed.contains("closed (superseded")
        || trimmed.starts_with("[ci-repair-attempted")
        || trimmed.starts_with("[conflict-healer-attempted")
        || trimmed.starts_with("Auto-cleared:")
        || trimmed.starts_with("Reconciled with ")
        || trimmed.starts_with("Verified already fixed upstream")
        || trimmed.starts_with("[retired by")
}

pub async fn collect_shipped_report(db: &LastDbClient) -> Result<Value, LastDbError> {
    // Open WorkItems plus the newest finished ones (`finished_at`), and their WorkerRuns by key.
    let (open_res, done_res, ledger_records, autonomy, commits) = tokio::join!(
        crate::work_index::open_items(db),
        crate::work_index::done_items(db, Some(SHIPPED_DONE_LIMIT)),
        read_recent_ledger_records(db, 600),
        read_autonomy_state(db),
        read_recent_repo_commits(180),
    );
    // The changes-list position of the latest dashboard changes poll.
    let changes_head = db.change_watch().position().await.1;

    let mut work_records = open_res?;
    work_records.extend(done_res?);
    let work_ids: Vec<&str> = work_records
        .iter()
        .map(crate::work_index::item_id)
        .collect();
    let runs_by_id: HashMap<String, Value> = crate::work_index::worker_runs_for(db, &work_ids)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(id, r)| (id, r.record))
        .collect();
    let now_secs = now_epoch_secs();

    let mut deliveries: Vec<Value> = Vec::new();
    let mut matched_full_shas: HashSet<String> = HashSet::new();
    let mut matched_rsi_nums: HashSet<u32> = HashSet::new();
    let mut matched_upgrade_titles: HashSet<String> = HashSet::new();

    // 1. Process WorkItems: External GitHub PRs, Completed Self-Upgrades, and Scoped P0/P1 Papercuts.
    for stored in &work_records {
        let w = &stored.record;
        let item_id = str_field(w, "item_id");
        if item_id.is_empty() {
            continue;
        }
        let work_kind = str_field(w, "work_kind");
        if work_kind == "hiring_proposal" {
            continue;
        }
        let domain = str_field(w, "domain");
        let work_status = str_field(w, "work_status");
        let title = str_field(w, "title");
        let owner = str_field(w, "owner_agent");
        let is_papercut_origin = item_id.starts_with("pc-");
        let run = runs_by_id.get(item_id);

        let pr_url = run.map(|r| str_field(r, "pr_url")).unwrap_or("");
        let pr_number = run.map(|r| str_field(r, "pr_number")).unwrap_or("");
        let run_sha = run.map(|r| str_field(r, "commit_sha").trim()).unwrap_or("");
        let worker_route = run.map(|r| str_field(r, "worker_route")).unwrap_or("");
        let cto_route = run.map(|r| str_field(r, "cto_route")).unwrap_or("");
        let ceo_route = run.map(|r| str_field(r, "ceo_route")).unwrap_or("");
        let diff_stat = run.map(|r| str_field(r, "diff_stat")).unwrap_or("");
        let signal_output = run
            .map(|r| str_field(r, "signal_output"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| str_field(w, "validation_signal"));
        let worker_summary = run
            .map(|r| str_field(r, "worker_summary"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| str_field(w, "summary"));
        let updated_at = run
            .map(|r| str_field(r, "updated_at"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| str_field(w, "updated_at"));

        let primary_route = if !worker_route.is_empty() {
            worker_route
        } else if !cto_route.is_empty() {
            cto_route
        } else {
            ceo_route
        };
        let mut route_legs = Vec::new();
        if !ceo_route.is_empty() {
            route_legs.push(format!("CEO: {}", ceo_route));
        }
        if !cto_route.is_empty() {
            route_legs.push(format!("CTO: {}", cto_route));
        }
        if !worker_route.is_empty() {
            route_legs.push(format!("Worker: {}", worker_route));
        }
        let pipeline_routes = route_legs.join(" · ");

        let is_last_corp = domain.eq_ignore_ascii_case("last-corp")
            || domain.ends_with("last-corp-rust")
            || owner == "LastCorpGuardian";

        let has_github_pr = pr_url.starts_with("https://github.com/") || !pr_number.is_empty();
        let closed_without_merge =
            work_status == "completed" && non_merged_completion(signal_output);
        if !is_last_corp
            && has_github_pr
            && (work_status == "pr_open" || (work_status == "completed" && !closed_without_merge))
        {
            let is_merged = work_status == "completed";
            let kind = if is_merged {
                "external_pr_merged"
            } else {
                "external_pr_open"
            };
            let badge = if is_merged { "PR MERGED" } else { "PR OPEN" };
            let resolved_pr_url = if pr_url.starts_with("https://github.com/") {
                pr_url.to_string()
            } else {
                format!("https://github.com/{}/pull/{}", domain, pr_number)
            };
            let ts_epoch = parse_rfc3339_secs(updated_at).unwrap_or(0);
            deliveries.push(json!({
                "id": item_id,
                "work_item_id": item_id,
                "kind": kind,
                "category": "external_pr",
                "is_papercut": is_papercut_origin,
                "is_delivery": is_delivery_badge(badge),
                "badge": badge,
                "verdict": if is_merged { "merged" } else { "open" },
                "timestamp": updated_at,
                "timestamp_epoch": ts_epoch,
                "actor": if owner.is_empty() { "DomainGuardian" } else { owner },
                "domain": domain,
                "title": title,
                "commit_sha": short_sha(run_sha),
                "pr_url": resolved_pr_url,
                "pr_number": pr_number,
                "route": primary_route,
                "pipeline_routes": pipeline_routes,
                "signal": signal_output,
                "diff_stat": diff_stat,
                "details": worker_summary,
            }));
            continue;
        }

        if is_last_corp && work_status == "completed" && !closed_without_merge {
            let rsi_n = extract_rsi_num(title);
            let norm_title = normalize_upgrade_title(title);
            let git_match = commits.iter().find(|c| {
                (!run_sha.is_empty()
                    && (c.full_sha.starts_with(run_sha) || run_sha.starts_with(&c.short_sha)))
                    || (rsi_n.is_some() && c.rsi_num == rsi_n)
                    || normalize_upgrade_title(&c.subject) == norm_title
            });

            if !run_sha.is_empty() || git_match.is_some() {
                if let Some(gm) = git_match {
                    matched_full_shas.insert(gm.full_sha.clone());
                    if let Some(n) = gm.rsi_num {
                        matched_rsi_nums.insert(n);
                    }
                }
                if let Some(n) = rsi_n {
                    matched_rsi_nums.insert(n);
                }
                matched_upgrade_titles.insert(norm_title);

                let final_sha = if !run_sha.is_empty() {
                    short_sha(run_sha)
                } else {
                    git_match.map(|c| c.short_sha.clone()).unwrap_or_default()
                };
                let (ts, ts_epoch) = if let Some(gm) = git_match.filter(|c| c.committed_epoch > 0) {
                    (gm.committed_at.as_str(), gm.committed_epoch)
                } else {
                    (updated_at, parse_rfc3339_secs(updated_at).unwrap_or(0))
                };

                deliveries.push(json!({
                    "id": item_id,
                    "work_item_id": item_id,
                    "kind": "self_upgrade",
                    "category": "self_upgrade",
                    "is_papercut": false,
                    "is_delivery": is_delivery_badge("SELF-UPGRADE MERGED"),
                    "badge": "SELF-UPGRADE MERGED",
                    "verdict": "merged",
                    "timestamp": ts,
                    "timestamp_epoch": ts_epoch,
                    "actor": if owner.is_empty() { "LastCorpGuardian" } else { owner },
                    "domain": "last-corp-rust",
                    "title": title,
                    "commit_sha": final_sha,
                    "pr_url": "",
                    "pr_number": "",
                    "route": primary_route,
                    "pipeline_routes": pipeline_routes,
                    "signal": signal_output,
                    "diff_stat": diff_stat,
                    "details": worker_summary,
                }));
                continue;
            }
        }

        // Scoped P0/P1 papercuts that went through autonomous intake + CEO/CTO review
        if is_papercut_origin {
            let cto_verdict = str_field(w, "cto_verdict");
            let badge = match work_status {
                "executing" | "active" => "PAPERCUT IN PROGRESS",
                "rejected" => "PAPERCUT GATED",
                _ => "PAPERCUT SCOPED",
            };
            let ts_epoch = parse_rfc3339_secs(updated_at).unwrap_or(0);
            deliveries.push(json!({
                "id": item_id,
                "work_item_id": item_id,
                "kind": "papercut_scoped",
                "category": "papercut",
                "is_papercut": true,
                "is_delivery": is_delivery_badge(badge),
                "badge": badge,
                "verdict": if cto_verdict.is_empty() { work_status } else { cto_verdict },
                "timestamp": updated_at,
                "timestamp_epoch": ts_epoch,
                "actor": if owner.is_empty() { "AppEcosystemGuardian" } else { owner },
                "domain": domain,
                "title": title,
                "commit_sha": short_sha(run_sha),
                "pr_url": "",
                "pr_number": "",
                "route": primary_route,
                "pipeline_routes": pipeline_routes,
                "signal": signal_output,
                "diff_stat": diff_stat,
                "details": str_field(w, "cto_notes"),
            }));
        }
    }

    // 2. Backfill any git commits on `last-corp-rust` `[Self-Improve #N]` that were not already matched above.
    for c in &commits {
        let Some(n) = c.rsi_num else {
            continue;
        };
        let norm = normalize_upgrade_title(&c.subject);
        if matched_full_shas.contains(&c.full_sha)
            || matched_rsi_nums.contains(&n)
            || matched_upgrade_titles.contains(&norm)
        {
            continue;
        }
        let display_title = c
            .subject
            .strip_prefix("feat: ")
            .or_else(|| c.subject.strip_prefix("fix: "))
            .unwrap_or(&c.subject);
        deliveries.push(json!({
            "id": format!("git-{}", c.short_sha),
            "work_item_id": "",
            "kind": "self_upgrade",
            "category": "self_upgrade",
            "is_papercut": false,
            "is_delivery": is_delivery_badge("SELF-UPGRADE MERGED"),
            "badge": "SELF-UPGRADE MERGED",
            "verdict": "merged",
            "timestamp": c.committed_at,
            "timestamp_epoch": c.committed_epoch,
            "actor": "LastCorpGuardian",
            "domain": "last-corp-rust",
            "title": display_title,
            "commit_sha": c.short_sha,
            "full_sha": c.full_sha,
            "pr_url": "",
            "pr_number": "",
            "route": "codex/claude router",
            "pipeline_routes": "CEO -> CTO -> LastCorpGuardian",
            "signal": "node --check + cargo build + merged by pull request (installed only by publish and install)",
            "diff_stat": "",
            "details": format!("On main as {} ({})", c.short_sha, c.subject),
        }));
    }

    // 3. Autonomous GitHub PR Reviews from ActionLedger (`PR_AUTONOMOUS_REVIEW`),
    // deduplicated by `pr_url` so repeated audits of the same PR collapse into the latest row.
    let mut seen_review_entries: HashSet<String> = HashSet::new();
    let mut deduped_reviews: HashMap<String, (usize, Value, u64)> = HashMap::new();
    for rec in &ledger_records {
        let entry = &rec.record;
        if str_field(entry, "action_type") != "PR_AUTONOMOUS_REVIEW" {
            continue;
        }
        let entry_id = str_field(entry, "entry_id");
        if !entry_id.is_empty() && !seen_review_entries.insert(entry_id.to_string()) {
            continue;
        }
        let actor = str_field(entry, "actor_id");
        let verdict = str_field(entry, "verdict");
        let created_at = str_field(entry, "created_at");
        let summary = str_field(entry, "summary");
        let payload: Value =
            serde_json::from_str(str_field(entry, "payload_json")).unwrap_or_else(|_| json!({}));

        let repo = payload
            .get("repo")
            .and_then(Value::as_str)
            .unwrap_or_else(|| str_field(entry, "target_id"));
        let pr_num = match payload.get("pr_number") {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let pr_title = payload
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(summary);
        let ci = payload.get("ci").and_then(Value::as_str).unwrap_or("");
        let route = payload.get("route").and_then(Value::as_str).unwrap_or("");
        let review_body = payload
            .get("review")
            .and_then(Value::as_str)
            .unwrap_or(summary);
        let pr_url = if !repo.is_empty() && !pr_num.is_empty() {
            format!("https://github.com/{}/pull/{}", repo, pr_num)
        } else {
            String::new()
        };
        let is_ready = verdict == "approved" || verdict == "ok";
        let badge = if is_ready {
            "PR AUDIT · READY"
        } else {
            "PR AUDIT · ATTENTION"
        };
        let ts_epoch = parse_rfc3339_secs(created_at).unwrap_or(0);
        let display_title = if !pr_num.is_empty() {
            format!("PR #{}: {}", pr_num, pr_title)
        } else {
            pr_title.to_string()
        };
        let row_id = if entry_id.is_empty() {
            format!("rev-{}-{}", repo, created_at)
        } else {
            entry_id.to_string()
        };

        let item = json!({
            "id": row_id,
            "work_item_id": "",
            "kind": "pr_review",
            "category": "pr_review",
            "is_papercut": false,
            "is_delivery": false,
            "badge": badge,
            "verdict": verdict,
            "timestamp": created_at,
            "timestamp_epoch": ts_epoch,
            "actor": actor,
            "domain": repo,
            "title": display_title,
            "commit_sha": "",
            "pr_url": pr_url,
            "pr_number": pr_num,
            "route": route,
            "pipeline_routes": if route.is_empty() { String::new() } else { format!("Auditor: {}", route) },
            "signal": if ci.is_empty() { String::new() } else { format!("CI: {}", ci) },
            "diff_stat": "",
            "details": review_body,
        });

        let dedup_key = if !pr_url.is_empty() {
            pr_url
        } else if !repo.is_empty() && !display_title.is_empty() {
            format!("{}::{}", repo, display_title)
        } else {
            row_id
        };
        match deduped_reviews.get_mut(&dedup_key) {
            Some((count, existing_item, existing_epoch)) => {
                *count += 1;
                let existing_id = str_field(existing_item, "id");
                let new_id = str_field(&item, "id");
                if ts_epoch > *existing_epoch || (ts_epoch == *existing_epoch && new_id > existing_id) {
                    *existing_item = item;
                    *existing_epoch = ts_epoch;
                }
            }
            None => {
                deduped_reviews.insert(dedup_key, (1, item, ts_epoch));
            }
        }
    }

    for (_, (audit_count, mut item, _)) in deduped_reviews {
        item["audit_count"] = json!(audit_count);
        item["is_delivery"] = json!(false);
        if audit_count > 1 {
            let base = str_field(&item, "badge").to_string();
            let grouped_badge = if let Some(rest) = base.strip_prefix("PR AUDIT · ") {
                format!("PR AUDIT ×{} · {}", audit_count, rest)
            } else {
                format!("{} ×{}", base, audit_count)
            };
            item["badge"] = json!(grouped_badge);
        }
        deliveries.push(item);
    }

    // Sort newest-first
    deliveries.sort_by(|a, b| {
        let ta = a
            .get("timestamp_epoch")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let tb = b
            .get("timestamp_epoch")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        tb.cmp(&ta).then_with(|| {
            let ia = str_field(a, "id");
            let ib = str_field(b, "id");
            ib.cmp(ia)
        })
    });

    let self_upgrades_in_feed = deliveries
        .iter()
        .filter(|d| str_field(d, "category") == "self_upgrade")
        .count();
    let external_prs_merged = deliveries
        .iter()
        .filter(|d| str_field(d, "kind") == "external_pr_merged")
        .count();
    let external_prs_open = deliveries
        .iter()
        .filter(|d| str_field(d, "kind") == "external_pr_open")
        .count();
    let pr_reviews_in_feed = deliveries
        .iter()
        .filter(|d| str_field(d, "category") == "pr_review")
        .count();
    let papercuts_in_feed = deliveries
        .iter()
        .filter(|d| {
            str_field(d, "category") == "papercut"
                || d.get("is_papercut").and_then(Value::as_bool) == Some(true)
        })
        .count();
    let deliveries_in_feed = deliveries
        .iter()
        .filter(|d| d.get("is_delivery").and_then(Value::as_bool) == Some(true))
        .count();
    let in_progress_in_feed = deliveries
        .iter()
        .filter(|d| {
            d.get("is_delivery").and_then(Value::as_bool) != Some(true)
                && str_field(d, "category") != "pr_review"
        })
        .count();
    let deliveries_last_24h = deliveries
        .iter()
        .filter(|d| {
            let ts = d
                .get("timestamp_epoch")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            ts > 0 && now_secs.saturating_sub(ts) <= 86_400
        })
        .count();

    let self_upgrades_merged = self_upgrades_in_feed.max(autonomy.self_improve_ships as usize);
    let pr_revisions_audited = pr_reviews_in_feed.max(autonomy.reviewed_pr_keys.len());
    let papercuts_triaged = papercuts_in_feed.max(autonomy.triaged_papercuts.len());
    let total_shipped_code = self_upgrades_merged + external_prs_merged + external_prs_open;

    Ok(json!({
        "generated_at": now_rfc3339(),
        "changes_head": changes_head,
        "summary": {
            "total_deliveries": deliveries.len(),
            "deliveries_in_feed": deliveries_in_feed,
            "in_progress_in_feed": in_progress_in_feed,
            "total_shipped_code": total_shipped_code,
            "self_upgrades_merged": self_upgrades_merged,
            "external_prs_merged": external_prs_merged,
            "external_prs_open": external_prs_open,
            "pr_revisions_audited": pr_revisions_audited,
            "pr_reviews_in_feed": pr_reviews_in_feed,
            "papercuts_triaged": papercuts_triaged,
            "papercuts_in_feed": papercuts_in_feed,
            "deliveries_last_24h": deliveries_last_24h,
            "calls_today": autonomy.calls_today,
            "last_shipped_commit": autonomy.last_shipped_commit,
            "last_shipped_title": autonomy.last_shipped_title,
            "self_improve_interval_mins": autonomy.self_improve_interval_mins,
            "autonomy_enabled": autonomy.autonomy_enabled,
        },
        "deliveries": deliveries,
    }))
}
