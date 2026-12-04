use crate::company::CompanySupervisor;
use crate::lastdb::LastDbError;
use crate::probes::{probe_lastdb_apps, probe_lastdb_node};
use crate::schedules::{execute_agent_directives, parse_agent_directives, AgentDirective};
use crate::schemas::SCHEMA_WORK_ITEM;
use crate::time_util::now_rfc3339;
use serde_json::json;
use std::env;
use std::path::{Path, PathBuf};

const ACTIVE_EDGEVECTOR_REPOS: [&str; 7] = [
    "lastdb",
    "exemem-infra",
    "schema-infra",
    "lastcorp",
    "people",
    "fold_db_website",
    "edgevectorlabs-website",
];

const TELEMETRY_GREP_PATTERN: &str = "sentry|OBS_SENTRY_DSN|cloudwatch|alarm|sns|alert";

pub fn is_cross_repo_or_audit_domain(domain: &str, work_kind: &str) -> bool {
    if work_kind.trim().eq_ignore_ascii_case("audit") {
        return true;
    }
    let trimmed = domain.trim();
    if trimmed.contains('*') {
        return true;
    }
    let normalized = trimmed.trim_end_matches('/').to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "company-wide" | "all" | "workspace" | "observability" | "edgevector"
    )
}

fn resolve_edgevector_workspace_dir() -> PathBuf {
    if let Ok(ws) = env::var("LASTCORP_WORKSPACE") {
        let p = PathBuf::from(ws.trim());
        if p.exists() {
            return p;
        }
    }
    let home_ws = PathBuf::from(format!("{}/code/edgevector", crate::config_env::home_dir()));
    if home_ws.exists() {
        return home_ws;
    }
    PathBuf::from("/Users/tomtang/code/edgevector")
}

async fn read_ufr_checklist_snippet(workspace_dir: &Path) -> String {
    let mut candidates = Vec::new();
    if let Ok(explicit) = env::var("LASTCORP_FAILURE_REVIEW_CONFIG") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(workspace_dir.join("config/unified-failure-review.toml"));
    candidates.push(PathBuf::from(
        "/Users/tomtang/code/edgevector/config/unified-failure-review.toml",
    ));

    for path in candidates {
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            let snippet: String = raw.chars().take(3500).collect();
            let truncated_note = if raw.chars().count() > 3500 {
                "\n... [truncated at 3500 chars]"
            } else {
                ""
            };
            return format!(
                "Source: `{}`\n```toml\n{}{}\n```",
                path.display(),
                snippet.trim_end(),
                truncated_note
            );
        }
    }
    "Unified failure review checklist (`config/unified-failure-review.toml`) not found on disk."
        .to_string()
}

async fn inspect_single_active_repo(workspace_dir: &Path, slug: &str) -> Option<String> {
    let direct = workspace_dir.join(slug);
    let repo_dir = if direct.exists() {
        direct
    } else {
        crate::config_env::find_local_repo_checkout(Some("EdgeVector"), slug)?
    };

    let mut workflows: Vec<String> = Vec::new();
    let mut telemetry_files: Vec<String> = Vec::new();

    if repo_dir.join(".git").exists() {
        let wf_dir = repo_dir.join(".github/workflows");
        if let Ok(mut rd) = tokio::fs::read_dir(&wf_dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".yml") || name.ends_with(".yaml") {
                    workflows.push(name);
                }
            }
        }
        if let Ok((_, stdout, _)) = crate::worker::run_shell_cmd(
            "rg",
            &[
                "-l",
                "-i",
                "--glob",
                "!.git/**",
                "--glob",
                "!node_modules/**",
                "--glob",
                "!target/**",
                TELEMETRY_GREP_PATTERN,
            ],
            Some(&repo_dir),
            false,
            5_000,
        )
        .await
        {
            for line in stdout.lines() {
                let cleaned = line.trim().trim_start_matches("./");
                if !cleaned.is_empty() {
                    telemetry_files.push(cleaned.to_string());
                }
            }
        }
    } else if repo_dir.join(".portal").exists() {
        let cache_ptr = repo_dir.join(".portal/cache");
        let bare_dir = if let Ok(txt) = tokio::fs::read_to_string(&cache_ptr).await {
            PathBuf::from(txt.trim())
        } else {
            PathBuf::from(format!(
                "{}/.cache/edgevector-git/{}.git",
                crate::config_env::home_dir(),
                slug
            ))
        };
        if bare_dir.exists() {
            if let Ok((true, wf_out, _)) = crate::worker::run_shell_cmd(
                "/usr/bin/git",
                &["ls-tree", "--name-only", "HEAD", ".github/workflows/"],
                Some(&bare_dir),
                false,
                5_000,
            )
            .await
            {
                for line in wf_out.lines() {
                    let name = line.trim().rsplit('/').next().unwrap_or("").to_string();
                    if name.ends_with(".yml") || name.ends_with(".yaml") {
                        workflows.push(name);
                    }
                }
            }
            if let Ok((_, grep_out, _)) = crate::worker::run_shell_cmd(
                "/usr/bin/git",
                &["grep", "-l", "-i", "-E", TELEMETRY_GREP_PATTERN, "HEAD"],
                Some(&bare_dir),
                false,
                5_000,
            )
            .await
            {
                for line in grep_out.lines() {
                    let cleaned = line.trim().strip_prefix("HEAD:").unwrap_or(line.trim());
                    if !cleaned.is_empty()
                        && !cleaned.starts_with("node_modules/")
                        && !cleaned.starts_with("target/")
                    {
                        telemetry_files.push(cleaned.to_string());
                    }
                }
            }
        }
    } else {
        return None;
    }

    workflows.sort();
    workflows.dedup();
    telemetry_files.sort();
    telemetry_files.dedup();

    let total_matches = telemetry_files.len();
    let sample_matches: Vec<String> = telemetry_files.into_iter().take(24).collect();
    let wf_summary = if workflows.is_empty() {
        "none".to_string()
    } else {
        workflows.join(", ")
    };
    let match_summary = if sample_matches.is_empty() {
        "0 matching files (no Sentry/CloudWatch/SNS/alert hits)".to_string()
    } else if total_matches > sample_matches.len() {
        format!(
            "{} files (showing {}): {}",
            total_matches,
            sample_matches.len(),
            sample_matches.join(", ")
        )
    } else {
        format!("{} file(s): {}", total_matches, sample_matches.join(", "))
    };

    Some(format!(
        "- `EdgeVector/{}` (`{}`):\n  - `.github/workflows/*.yml`: {}\n  - Observability/alerting file matches (`sentry|OBS_SENTRY_DSN|cloudwatch|alarm|sns|alert`): {}",
        slug,
        repo_dir.display(),
        wf_summary,
        match_summary
    ))
}

pub async fn gather_cross_repo_context_snippet() -> String {
    let workspace_dir = resolve_edgevector_workspace_dir();
    let (node, apps, ufr_snippet) = tokio::join!(
        probe_lastdb_node(),
        probe_lastdb_apps(),
        read_ufr_checklist_snippet(&workspace_dir),
    );

    let mut repo_lines = Vec::new();
    for slug in ACTIVE_EDGEVECTOR_REPOS {
        if let Some(line) = inspect_single_active_repo(&workspace_dir, slug).await {
            repo_lines.push(line);
        } else {
            repo_lines.push(format!(
                "- `EdgeVector/{}`: checkout not present under `{}`",
                slug,
                workspace_dir.display()
            ));
        }
    }

    let active_apps = if apps.active_healthy.is_empty() {
        "none reported".to_string()
    } else {
        apps.active_healthy.join(", ")
    };
    let degraded_apps = if apps.degraded.is_empty() {
        "none".to_string()
    } else {
        apps.degraded.join(", ")
    };
    let inactive_apps = if apps.intentionally_inactive.is_empty() {
        "kanban (inactive), situations (inactive)".to_string()
    } else {
        apps.intentionally_inactive.join(", ")
    };
    let retired_hits = if node.retired_route_hits.is_empty() {
        "none".to_string()
    } else {
        node.retired_route_hits.join("; ")
    };

    format!(
        "=== LIVE ACTIVE-SYSTEMS TELEMETRY (READ-ONLY SNAPSHOT) ===\n\
         NOTE ON RETIRED / INACTIVE SYSTEMS: `kanban`, `situations`, `routines`, and `last-stack` are intentionally retired/off per Founder policy. Exclude them from active operational requirements and never propose repairing or enabling them.\n\n\
         1. PRIMARY LASTDB NODE (`lastdb status` / `lastdb ops`):\n\
         - Serving: `{}` · Build: `{}` · Uptime: `{}s` · Cloud Sync: `{}` · {}\n\
         - Completed Socket Ops: `{}` · Refused: `{}` · Slowest: `{:.1}ms` · Retired Route Hits: `{}`\n\n\
         2. INSTALLED LASTDB APPS (`lastdb app status`):\n\
         - Active & Healthy (`current`): {}\n\
         - Degraded Active Apps: {}\n\
         - Intentionally Inactive / Deprecated (skip): {}\n\n\
         3. UNIFIED FAILURE REVIEW CHECKLIST:\n\
         {}\n\n\
         4. ACTIVE REPOSITORY WORKFLOW & ALERTING SCAN:\n\
         {}",
        node.serving,
        if node.build.is_empty() { "unknown" } else { node.build.as_str() },
        node.uptime_secs,
        if node.cloud_sync.is_empty() { "unknown" } else { node.cloud_sync.as_str() },
        if node.databases.is_empty() { "0 database(s) open" } else { node.databases.as_str() },
        node.total_requests,
        node.refused_requests,
        node.slowest_ms,
        retired_hits,
        active_apps,
        degraded_apps,
        inactive_apps,
        ufr_snippet,
        repo_lines.join("\n")
    )
}

fn derive_audit_doc_slug(item_id: &str, title: &str) -> String {
    let lower = title.to_ascii_lowercase();
    if lower.contains("observability")
        || lower.contains("error reporting")
        || lower.contains("error-reporting")
        || lower.contains("alert")
        || lower.contains("sentry")
    {
        return "active-system-observability-coverage".to_string();
    }
    let sanitized: String = item_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    if sanitized.is_empty() {
        "audit-cross-repo".to_string()
    } else if sanitized.starts_with("audit-") {
        sanitized
    } else {
        format!("audit-{}", sanitized)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_cross_repo_audit_work(
    sup: &CompanySupervisor,
    item_id: &str,
    owner_agent: &str,
    title: &str,
    summary: &str,
    signal: &str,
    ceo_brief: &str,
    cto_notes: &str,
) -> Result<(), LastDbError> {
    crate::worker::upsert_worker_run(
        sup,
        item_id,
        json!({
            "exec_stage": "worktree_coding",
            "worktree_path": "cross-repo-audit",
            "branch_name": "agent-doc/inventory",
        }),
    )
    .await?;

    let live_evidence = gather_cross_repo_context_snippet().await;

    let audit_prompt = format!(
        "You are `{}` in LastCorp executing a governed cross-repository audit & living inventory.\n\
         Ground every single claim strictly in the real live telemetry and repository scan below — never hallucinate files, workflows, or alerts.\n\n\
         INITIATIVE TITLE: {}\n\
         SCOPE SUMMARY: {}\n\
         REQUIRED VALIDATION SIGNAL: {}\n\n\
         CEO IMPLEMENTATION BRIEF:\n{}\n\n\
         CTO CONTRACT GUIDANCE:\n{}\n\n\
         {}\n\n\
         DELIVERABLE INSTRUCTIONS:\n\
         1. Produce a comprehensive, evidence-backed Markdown report covering ONLY active systems (explicitly exclude retired `kanban`, `situations`, `routines`, and `last-stack`).\n\
         2. Include concrete Markdown tables and sections for:\n\
            - **Current Error Capture** (Sentry DSNs, crash/error logging, and repo-by-repo files)\n\
            - **Metrics, Probes & Dashboards** (LastDB socket ops, app status probes, CI workflow monitors)\n\
            - **Alert Routes & Alarms** (CloudWatch alarms, SNS topics, canary/checkout alert workflows)\n\
            - **Severity Tiers & Guardian Ownership** (owner Guardian per active repo/system)\n\
            - **Confirmed Gaps** (exact active repos/services lacking error capture or alerting, grounded in the 0-match / file-match scan above)\n\
            - **Safe Read-Only Verification Commands** (concrete CLI/HTTP commands to re-verify live health without generating load on AWS or running retired tests)\n\
         3. STRICT RULES: Never propose unit/integration tests (`cargo test`, `npm test`, `pytest` are retired), never touch inactive `kanban`/`situations`, and keep raw logs outside Git.\n\
         4. OPTIONAL FOLLOW-THROUGH DIRECTIVES (place ONLY at the very end of your response on standalone lines; raw tags will be stripped before saving your Markdown doc):\n\
            - To maintain continuous ownership on a recurring cadence:\n\
              `[[SELF_LOOP: id=<slug> | every=12h | prompt=<ongoing audit & verification instructions>]]`\n\
            - Up to 2 concrete single-repository gap fixes ONLY where a real code gap is confirmed in the scan above (NEVER use `EdgeVector/*` or wildcard domains — name an exact single repo such as `EdgeVector/lastcorp`, `EdgeVector/exemem-infra`, `EdgeVector/people`, `EdgeVector/fold_db_website`, `EdgeVector/edgevectorlabs-website`):\n\
              `[[DISPATCH_WORK: domain=EdgeVector/<concrete-repo> | owner=<Guardian> | title=<surgical gap fix> | signal=<exact CLI/CI proof> | summary=<scope>]]`",
        owner_agent, title, summary, signal, ceo_brief, cto_notes, live_evidence
    );

    let res = sup
        .router
        .dispatch(owner_agent, "normal", &audit_prompt, 95_000)
        .await
        .map_err(|e| LastDbError {
            status: 502,
            code: "router_error".to_string(),
            message: format!("{}: {}", e.code, e.message),
            index: None,
            reason: None,
        })?;

    let (parsed_markdown, directives) = parse_agent_directives(&res.reply);
    let clean_markdown = if parsed_markdown.trim().is_empty() {
        res.reply.trim().to_string()
    } else {
        parsed_markdown
    };

    let mut dispatch_count = 0usize;
    let filtered_directives: Vec<AgentDirective> = directives
        .into_iter()
        .filter(|d| match d {
            AgentDirective::DispatchWork {
                domain, work_kind, ..
            } => {
                if domain.contains('*') || is_cross_repo_or_audit_domain(domain, work_kind) {
                    return false;
                }
                if dispatch_count >= 2 {
                    return false;
                }
                dispatch_count += 1;
                true
            }
            _ => true,
        })
        .collect();

    let receipts = execute_agent_directives(sup, owner_agent, &filtered_directives, true).await;

    let doc_slug = derive_audit_doc_slug(item_id, title);
    let doc_title = format!("{} — Live Coverage & Audit", title);
    sup.upsert_doc(
        owner_agent,
        &doc_slug,
        &doc_title,
        "audit_report",
        &clean_markdown,
        owner_agent,
    )
    .await?;

    let node = probe_lastdb_node().await;
    let directives_summary = if receipts.is_empty() {
        "none".to_string()
    } else {
        receipts.join(", ")
    };
    let signal_output = format!(
        "Saved living inventory doc `{}/{}` ({} chars) · LastDB healthy={} · directives: {}",
        owner_agent,
        doc_slug,
        clean_markdown.len(),
        node.serving,
        directives_summary
    );

    let worker_route = format!("{}/{}", res.selected_provider, res.selected_model);
    let worker_summary = if receipts.is_empty() {
        format!(
            "Published evidence-backed report `{}/{}` ({} chars)",
            owner_agent,
            doc_slug,
            clean_markdown.len()
        )
    } else {
        format!(
            "Published evidence-backed report `{}/{}` ({})",
            owner_agent,
            doc_slug,
            receipts.join("; ")
        )
    };

    crate::worker::upsert_worker_run(
        sup,
        item_id,
        json!({
            "exec_stage": "completed",
            "worker_route": worker_route,
            "worktree_path": "cross-repo-audit",
            "branch_name": "agent-doc/inventory",
            "pr_url": format!("AgentDoc {}/{}", owner_agent, doc_slug),
            "signal_output": signal_output,
            "worker_summary": worker_summary,
            "last_error": "",
        }),
    )
    .await?;

    let now = now_rfc3339();
    sup.db
        .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |cur| {
            let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
            r["work_status"] = json!("completed");
            r["updated_at"] = json!(now);
            r
        })
        .await?;

    sup.log_ledger(
        owner_agent,
        "CROSS_REPO_AUDIT_COMPLETED",
        item_id,
        "approved",
        &format!(
            "Published cross-repo audit `{}/{}` via `{}` (directives: {})",
            owner_agent, doc_slug, worker_route, directives_summary
        ),
        json!({
            "item_id": item_id,
            "owner_agent": owner_agent,
            "doc_slug": doc_slug,
            "route": worker_route,
            "directives": receipts,
        }),
    )
    .await?;

    let completion_body = format!(
        "Completed cross-repo active-systems audit **{}** (`{}`) and saved the living inventory to **`{}/{}`** ({} chars).\n\
         - **Live Proof**: `{}`\n\
         - **Follow-Through Actions**: {}",
        title,
        item_id,
        owner_agent,
        doc_slug,
        clean_markdown.len(),
        signal_output,
        if receipts.is_empty() {
            "None needed (inventory & verification commands published).".to_string()
        } else {
            receipts.join(" · ")
        }
    );

    let owner_thread = format!("founder--{}", owner_agent);
    let _ = sup
        .post_message(
            "FOUNDER",
            &owner_thread,
            owner_agent,
            "FOUNDER",
            "reply",
            &format!("Audit Completed: {}", title),
            &completion_body,
            "unread",
            item_id,
        )
        .await;

    if owner_agent != "CEO" {
        let _ = sup
            .post_message(
                "FOUNDER",
                "founder--CEO",
                owner_agent,
                "FOUNDER",
                "handoff",
                &format!("Audit Delivered ({}): {}", owner_agent, title),
                &completion_body,
                "unread",
                item_id,
            )
            .await;
    }

    sup.wake_agent(owner_agent).await;
    sup.wake_agent("COO").await;

    Ok(())
}
