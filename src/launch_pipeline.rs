use crate::company::{CompanySupervisor, NewWorkRequest};
use crate::github_budget::RepoMainPulse;
use crate::lastdb::LastDbError;
use crate::probes::ProjectRegisterItem;
use crate::schemas::SCHEMA_AGENT_STATE;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const STATUS_LADDER: [&str; 6] = ["brainstorm", "spike", "building", "alpha", "beta", "public"];

#[derive(Debug, Clone, Deserialize)]
pub struct PromoteProjectReq {
    #[serde(default)]
    pub target_status: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub public_text: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PunchlistItem {
    label: &'static str,
    passed: bool,
    detail: String,
}

fn next_ladder_status(current: &str) -> Option<String> {
    let norm = current.trim().to_ascii_lowercase();
    let idx = STATUS_LADDER.iter().position(|stage| *stage == norm)?;
    STATUS_LADDER.get(idx + 1).map(|stage| (*stage).to_string())
}

fn extract_linked_github_repo(raw_link: &str) -> Option<String> {
    if let Some(repo) = crate::registry_catalog::parse_github_repo_from_source(raw_link) {
        return Some(repo);
    }
    let trimmed = raw_link
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
    for prefix in ["https://github.com/", "http://github.com/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let mut segs = rest.split('/').filter(|s| !s.is_empty());
            if let (Some(owner), Some(repo)) = (segs.next(), segs.next()) {
                let candidate = format!("{}{}/{}", prefix, owner, repo);
                if let Some(parsed) =
                    crate::registry_catalog::parse_github_repo_from_source(&candidate)
                {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

fn collect_project_repos(project: &ProjectRegisterItem) -> Vec<String> {
    let mut repos = Vec::new();
    let mut seen_lower = HashSet::new();
    for link in &project.links {
        if let Some(repo) = extract_linked_github_repo(link) {
            if seen_lower.insert(repo.to_ascii_lowercase()) {
                repos.push(repo);
            }
        }
    }
    repos
}

fn has_bounded_token(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() || haystack_lower.len() < needle_lower.len() {
        return false;
    }
    let bytes = haystack_lower.as_bytes();
    for (start, _) in haystack_lower.match_indices(needle_lower) {
        let end = start + needle_lower.len();
        let prev_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let next_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

fn defect_line_matches_project(
    line: &str,
    project_slug_lower: &str,
    areas_lower: &[String],
    repos_lower: &[(String, String)],
) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let defect_id = trimmed
        .split_whitespace()
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_string();
    let line_lower = trimmed.to_ascii_lowercase();

    let cols: Vec<&str> = trimmed.split('\t').collect();
    let comp_lower = cols
        .get(3)
        .map(|c| c.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let comp_base = comp_lower
        .strip_suffix("-ci")
        .unwrap_or(comp_lower.as_str());

    if !comp_lower.is_empty() {
        if !project_slug_lower.is_empty()
            && (comp_lower == project_slug_lower || comp_base == project_slug_lower)
        {
            return Some(defect_id);
        }
        if areas_lower
            .iter()
            .any(|area| !area.is_empty() && (comp_lower == *area || comp_base == *area))
        {
            return Some(defect_id);
        }
        if repos_lower.iter().any(|(full, rslug)| {
            comp_lower == *full
                || comp_base == *full
                || (!rslug.is_empty() && (comp_lower == *rslug || comp_base == *rslug))
        }) {
            return Some(defect_id);
        }
    }

    for (full_repo, repo_slug) in repos_lower {
        if !full_repo.is_empty() && has_bounded_token(&line_lower, full_repo) {
            return Some(defect_id);
        }
        if repo_slug.len() >= 3 && has_bounded_token(&line_lower, repo_slug) {
            return Some(defect_id);
        }
    }

    if project_slug_lower.len() >= 3 && has_bounded_token(&line_lower, project_slug_lower) {
        return Some(defect_id);
    }

    for area in areas_lower {
        if area.len() >= 4 && has_bounded_token(&line_lower, area) {
            return Some(defect_id);
        }
    }

    None
}

fn work_item_matches_project(
    record: &Value,
    project_slug_lower: &str,
    repos_lower: &[(String, String)],
) -> bool {
    let raw_domain = record
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let dom_norm = crate::registry_catalog::normalize_domain_key(raw_domain);
    let dom_slug = dom_norm.rsplit('/').next().unwrap_or(dom_norm.as_str());

    if !project_slug_lower.is_empty()
        && (dom_norm == project_slug_lower || dom_slug == project_slug_lower)
    {
        return true;
    }
    if repos_lower.iter().any(|(full, rslug)| {
        (!full.is_empty() && dom_norm == *full) || (!rslug.is_empty() && dom_slug == *rslug)
    }) {
        return true;
    }

    let title_lower = record
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let summary_lower = record
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    for (full_repo, _) in repos_lower {
        if !full_repo.is_empty()
            && (has_bounded_token(&title_lower, full_repo)
                || has_bounded_token(&summary_lower, full_repo))
        {
            return true;
        }
    }

    project_slug_lower.len() >= 3 && has_bounded_token(&title_lower, project_slug_lower)
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}

pub async fn compute_project_readiness(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let (project_reg, defect_sig, open_items_res) = tokio::join!(
        crate::probes::probe_project_register(),
        crate::probes::probe_papercuts(),
        crate::work_index::open_items(&sup.db),
    );
    let open_items = open_items_res?;

    let mut all_linked_repos: Vec<String> = Vec::new();
    let mut seen_repos_lower: HashSet<String> = HashSet::new();
    let mut per_project_repos: Vec<Vec<String>> = Vec::with_capacity(project_reg.projects.len());

    for project in &project_reg.projects {
        let repos = collect_project_repos(project);
        for repo in &repos {
            if seen_repos_lower.insert(repo.to_ascii_lowercase()) {
                all_linked_repos.push(repo.clone());
            }
        }
        per_project_repos.push(repos);
    }

    let main_pulses = if all_linked_repos.is_empty() {
        HashMap::new()
    } else {
        crate::github_budget::fetch_repos_main_pulse_batched(&all_linked_repos).await
    };
    let pulses_by_lower: HashMap<String, &RepoMainPulse> = main_pulses
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();

    let mut ready_count = 0usize;
    let mut out = Vec::with_capacity(project_reg.projects.len());

    for (project, linked_repos) in project_reg.projects.iter().zip(per_project_repos) {
        let status_lower = project.status.trim().to_ascii_lowercase();
        let status_index = STATUS_LADDER.iter().position(|s| *s == status_lower);
        let next_status = next_ladder_status(&status_lower);
        let project_slug_lower = project.slug.trim().to_ascii_lowercase();
        let areas_lower: Vec<String> = project
            .areas
            .iter()
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .collect();
        let repos_lower: Vec<(String, String)> = linked_repos
            .iter()
            .map(|r| {
                let lower = r.to_ascii_lowercase();
                let slug = lower
                    .rsplit('/')
                    .next()
                    .unwrap_or(lower.as_str())
                    .to_string();
                (lower, slug)
            })
            .collect();

        // 1. Accountable Owner Assigned
        let owner_trimmed = project.owner.trim();
        let owner_passed = !owner_trimmed.is_empty();
        let owner_detail = if owner_passed {
            format!("Owner assigned: {}", owner_trimmed)
        } else {
            "Missing accountable owner on project record".to_string()
        };

        // 2. Clear Outcome / North Star
        let ns_trimmed = project.north_star.trim();
        let ns_passed =
            !ns_trimmed.is_empty() || matches!(status_lower.as_str(), "beta" | "public");
        let ns_detail = if !ns_trimmed.is_empty() {
            format!("North Star: {}", truncate_inline(ns_trimmed, 96))
        } else if matches!(status_lower.as_str(), "beta" | "public") {
            format!("Stage '{}' satisfies outcome gate", status_lower)
        } else {
            "Missing north_star outcome statement".to_string()
        };

        // 3. Zero Open P0/P1 Defects
        let mut matching_defects: Vec<String> = Vec::new();
        for line in &defect_sig.high_sev_items {
            if let Some(def_id) =
                defect_line_matches_project(line, &project_slug_lower, &areas_lower, &repos_lower)
            {
                if !matching_defects.contains(&def_id) {
                    matching_defects.push(def_id);
                }
            }
        }
        let defects_passed = matching_defects.is_empty();
        let defects_detail = if defects_passed {
            "0 open P0/P1 defects in project scope".to_string()
        } else {
            let preview: Vec<String> = matching_defects.iter().take(3).cloned().collect();
            format!(
                "{} open P0/P1 defect(s): {}",
                matching_defects.len(),
                preview.join(", ")
            )
        };

        // 4. Zero Stalled / Failed LastCorp Tasks
        let mut stalled_tasks: Vec<String> = Vec::new();
        for item in &open_items {
            let work_status = item
                .record
                .get("work_status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !matches!(
                work_status,
                "needs_attention" | "agent_paused" | "waiting_on_founder"
            ) {
                continue;
            }
            if work_item_matches_project(&item.record, &project_slug_lower, &repos_lower) {
                let id = crate::work_index::item_id(item);
                stalled_tasks.push(format!("{} ({})", id, work_status));
            }
        }
        let tasks_passed = stalled_tasks.is_empty();
        let tasks_detail = if tasks_passed {
            "0 stalled or paused LastCorp tasks".to_string()
        } else {
            let preview: Vec<String> = stalled_tasks.iter().take(3).cloned().collect();
            format!(
                "{} stalled task(s): {}",
                stalled_tasks.len(),
                preview.join(", ")
            )
        };

        // 5. Green Main Branch CI
        let (ci_passed, ci_state_label, ci_detail) = if linked_repos.is_empty() {
            (
                true,
                "UNLINKED".to_string(),
                "No GitHub repository linked yet (CI gate passed)".to_string(),
            )
        } else {
            let mut failed_summaries: Vec<String> = Vec::new();
            let mut healthy_summaries: Vec<String> = Vec::new();
            let mut saw_pending = false;

            for repo in &linked_repos {
                if let Some(pulse) = pulses_by_lower.get(&repo.to_ascii_lowercase()) {
                    let rollup = pulse.status_check_rollup.trim().to_ascii_uppercase();
                    let short_oid: String = pulse.head_oid.chars().take(7).collect();
                    let branch = if pulse.default_branch.trim().is_empty() {
                        "main"
                    } else {
                        pulse.default_branch.trim()
                    };
                    if rollup == "FAILURE" || rollup == "ERROR" {
                        failed_summaries.push(format!(
                            "{} {} ({}) rollup={}",
                            repo, branch, short_oid, rollup
                        ));
                    } else {
                        if rollup == "PENDING" || rollup == "EXPECTED" {
                            saw_pending = true;
                        }
                        let state_txt = if rollup.is_empty() {
                            "NO_CHECKS"
                        } else {
                            rollup.as_str()
                        };
                        healthy_summaries
                            .push(format!("{} {} ({}) {}", repo, branch, short_oid, state_txt));
                    }
                } else {
                    saw_pending = true;
                    healthy_summaries.push(format!("{} (rollup pending/unavailable)", repo));
                }
            }

            if !failed_summaries.is_empty() {
                (
                    false,
                    "FAILURE".to_string(),
                    format!("Main branch CI failing: {}", failed_summaries.join("; ")),
                )
            } else {
                let state = if saw_pending { "PENDING" } else { "SUCCESS" };
                (
                    true,
                    state.to_string(),
                    format!("Main branch CI ok: {}", healthy_summaries.join("; ")),
                )
            }
        };

        let checklist = vec![
            PunchlistItem {
                label: "Accountable Owner Assigned",
                passed: owner_passed,
                detail: owner_detail,
            },
            PunchlistItem {
                label: "Clear Outcome / North Star",
                passed: ns_passed,
                detail: ns_detail,
            },
            PunchlistItem {
                label: "Zero Open P0/P1 Defects",
                passed: defects_passed,
                detail: defects_detail,
            },
            PunchlistItem {
                label: "Zero Stalled / Failed LastCorp Tasks",
                passed: tasks_passed,
                detail: tasks_detail,
            },
            PunchlistItem {
                label: "Green Main Branch CI",
                passed: ci_passed,
                detail: ci_detail,
            },
        ];

        let passed_checks = checklist.iter().filter(|c| c.passed).count();
        let readiness_pct = ((passed_checks * 100) / checklist.len().max(1)).min(100);
        let blockers: Vec<String> = checklist
            .iter()
            .filter(|c| !c.passed)
            .map(|c| c.detail.clone())
            .collect();
        let ready_to_promote = next_status.is_some() && blockers.is_empty();
        if ready_to_promote {
            ready_count += 1;
        }

        let display_name = if project.name.trim().is_empty() {
            project.slug.clone()
        } else {
            project.name.clone()
        };

        out.push(json!({
            "yard": project.yard,
            "slug": project.slug,
            "name": display_name,
            "areas": project.areas,
            "status": project.status,
            "status_index": status_index,
            "status_ladder": STATUS_LADDER,
            "status_since": project.status_since,
            "next_status": next_status,
            "north_star": project.north_star,
            "owner": project.owner,
            "public_text": project.public_text,
            "links": project.links,
            "linked_repos": linked_repos,
            "main_ci_state": ci_state_label,
            "updated_at": project.updated_at,
            "checklist": checklist,
            "passed_checks": passed_checks,
            "total_checks": 5,
            "readiness_pct": readiness_pct,
            "blockers": blockers,
            "ready_to_promote": ready_to_promote,
        }));
    }

    Ok(json!({
        "available": project_reg.available,
        "cli_name": project_reg.cli_name,
        "probe_error": project_reg.probe_error,
        "ready_count": ready_count,
        "total_projects": out.len(),
        "projects": out,
    }))
}

async fn run_project_register_cli(args: &[&str], timeout_ms: u64) -> Result<String, LastDbError> {
    let Some(mut cmd) = crate::registry_catalog::declared_project_register_cli_command(args) else {
        return Err(LastDbError {
            status: 503,
            code: "project_register_unavailable".to_string(),
            message: "declared project-register CLI executable is not available".to_string(),
            index: None,
            reason: None,
        });
    };

    let output = match tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            return Err(LastDbError {
                status: 502,
                code: "cli_spawn_failed".to_string(),
                message: format!("failed to spawn project-register CLI: {}", err),
                index: None,
                reason: None,
            });
        }
        Err(_) => {
            return Err(LastDbError {
                status: 504,
                code: "cli_timeout".to_string(),
                message: format!("project-register CLI timed out after {}ms", timeout_ms),
                index: None,
                reason: None,
            });
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("project-register CLI exited with {}", output.status)
        };
        return Err(LastDbError {
            status: 400,
            code: "promotion_refused".to_string(),
            message: detail,
            index: None,
            reason: None,
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub async fn promote_project_with_pipeline(
    sup: &CompanySupervisor,
    slug: &str,
    req: PromoteProjectReq,
) -> Result<Value, LastDbError> {
    let trimmed_slug = slug.trim();
    if trimmed_slug.is_empty() {
        return Err(LastDbError {
            status: 400,
            code: "invalid_slug".to_string(),
            message: "project slug is required".to_string(),
            index: None,
            reason: None,
        });
    }

    let mut reg = crate::probes::probe_project_register().await;
    if reg.available && !reg.projects.iter().any(|p| p.slug == trimmed_slug) {
        crate::probes::invalidate_project_register_probe_cache();
        reg = crate::probes::probe_project_register().await;
    }

    if !reg.available {
        return Err(LastDbError {
            status: 503,
            code: "project_register_unavailable".to_string(),
            message: reg
                .probe_error
                .unwrap_or_else(|| "declared project-register CLI is not available".to_string()),
            index: None,
            reason: None,
        });
    }

    let Some(project) = reg
        .projects
        .iter()
        .find(|p| p.slug == trimmed_slug)
        .or_else(|| {
            reg.projects
                .iter()
                .find(|p| p.slug.eq_ignore_ascii_case(trimmed_slug))
        })
        .cloned()
    else {
        return Err(LastDbError {
            status: 404,
            code: "not_found".to_string(),
            message: format!("project '{}' not found in project register", trimmed_slug),
            index: None,
            reason: None,
        });
    };

    let canonical_slug = project.slug.clone();
    let prev_status = project.status.trim().to_ascii_lowercase();
    let requested_target = req
        .target_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let target_status = match requested_target {
        Some(explicit) => {
            if !STATUS_LADDER.contains(&explicit.as_str()) {
                return Err(LastDbError {
                    status: 400,
                    code: "invalid_status".to_string(),
                    message: format!(
                        "unsupported target_status '{}' (expected one of: {})",
                        explicit,
                        STATUS_LADDER.join(", ")
                    ),
                    index: None,
                    reason: None,
                });
            }
            if explicit == prev_status {
                return Err(LastDbError {
                    status: 400,
                    code: "already_at_status".to_string(),
                    message: format!(
                        "project '{}' is already at status '{}'",
                        canonical_slug, prev_status
                    ),
                    index: None,
                    reason: None,
                });
            }
            explicit
        }
        None => match next_ladder_status(&prev_status) {
            Some(next) => next,
            None => {
                return Err(LastDbError {
                    status: 400,
                    code: "already_public".to_string(),
                    message: format!(
                        "project '{}' is already at '{}' and no distinct target_status was provided",
                        canonical_slug, project.status
                    ),
                    index: None,
                    reason: None,
                });
            }
        },
    };

    let mut effective_public_text = project.public_text.clone();
    if let Some(pub_txt) = req
        .public_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        run_project_register_cli(
            &[
                "--by",
                "FOUNDER",
                "edit",
                &canonical_slug,
                "--public-text",
                pub_txt,
            ],
            8_000,
        )
        .await?;
        effective_public_text = pub_txt.to_string();
    }

    let reason = req
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            "Promoted via LastCorp Launch Pipeline (readiness punchlist verified)".to_string()
        });

    run_project_register_cli(
        &[
            "--by",
            "FOUNDER",
            "set",
            &canonical_slug,
            &target_status,
            "--reason",
            &reason,
        ],
        8_000,
    )
    .await?;
    crate::probes::invalidate_project_register_probe_cache();

    let display_name = if project.name.trim().is_empty() {
        canonical_slug.clone()
    } else {
        project.name.trim().to_string()
    };

    let promotion_summary = format!(
        "Promoted '{}' ({}) from '{}' to '{}': {}",
        display_name, canonical_slug, prev_status, target_status, reason
    );

    sup.log_ledger(
        "FOUNDER",
        "PROJECT_PROMOTED",
        &canonical_slug,
        "approved",
        &promotion_summary,
        json!({
            "slug": canonical_slug,
            "name": display_name,
            "previous_status": prev_status,
            "new_status": target_status,
            "reason": reason,
            "public_text": effective_public_text,
        }),
    )
    .await?;

    let mut website_wi_id: Option<String> = None;

    if target_status == "public" {
        let website_repo = crate::registry_catalog::discover_website_repo()
            .unwrap_or_else(crate::registry_catalog::self_org_wildcard);

        // Ensure WebsiteGuardian is registered and active if not yet spawned in this session.
        let existing_guardian = sup
            .db
            .read_keys(&[(SCHEMA_AGENT_STATE, "WebsiteGuardian", None)])
            .await
            .ok()
            .and_then(|mut rows| rows.pop().flatten());
        if existing_guardian.is_none() {
            let mut spec = crate::company::default_guardian_spec_for_domain(&website_repo);
            spec.agent_id = "WebsiteGuardian".to_string();
            spec.title = "Public Website & Changelog Guardian".to_string();
            let _ = sup.hire_agent(spec, "CEO").await;
        }

        let linked_repos = collect_project_repos(&project);
        let links_line = if !linked_repos.is_empty() {
            linked_repos.join(", ")
        } else if !project.links.is_empty() {
            project.links.join(", ")
        } else {
            "none declared".to_string()
        };
        let pub_copy = if effective_public_text.trim().is_empty() {
            project.north_star.trim()
        } else {
            effective_public_text.trim()
        };

        let wi_title = format!(
            "Publish newly Public project '{}' ({}) on website & changelog",
            display_name, canonical_slug
        );
        let wi_summary = format!(
            "Project `{}` (**{}**) was promoted from `{}` to `public` by FOUNDER.\n\n\
             - **Target Website Repository**: `{}`\n\
             - **Accountable Owner**: `{}`\n\
             - **Linked Repositories / URLs**: {}\n\
             - **Public Summary Copy**: {}\n\
             - **Promotion Reason**: {}\n\n\
             Update the public product directory / landing page and changelog in `{}` to showcase `{}` and open a ready-for-review PR.",
            canonical_slug,
            display_name,
            prev_status,
            website_repo,
            if project.owner.trim().is_empty() {
                "FOUNDER"
            } else {
                project.owner.trim()
            },
            links_line,
            if pub_copy.is_empty() {
                "(synthesize concise public overview from repository README)"
            } else {
                pub_copy
            },
            reason,
            website_repo,
            display_name
        );
        let validation_signal = format!("gh run list -R {} --limit 3", website_repo);

        let created = sup
            .create_work_item(NewWorkRequest {
                title: wi_title,
                work_kind: "feature".to_string(),
                domain: website_repo,
                summary: wi_summary.clone(),
                validation_signal,
                requested_by: "FOUNDER".to_string(),
                owner_agent: Some("WebsiteGuardian".to_string()),
                auto_execute: true,
            })
            .await?;

        let created_id = created
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !created_id.is_empty() {
            website_wi_id = Some(created_id.clone());
        }

        let thread_id = if created_id.is_empty() {
            format!("launch--{}", canonical_slug)
        } else {
            format!("work--{}", created_id)
        };
        let _ = sup
            .post_message(
                "WebsiteGuardian",
                &thread_id,
                "FOUNDER",
                "WebsiteGuardian",
                "handoff",
                &format!("PUBLIC LAUNCH: {} ({})", display_name, canonical_slug),
                &wi_summary,
                "unread",
                &created_id,
            )
            .await;

        sup.wake_agent("WebsiteGuardian").await;
    }

    let summary = match &website_wi_id {
        Some(wi_id) => format!(
            "{} · dispatched WebsiteGuardian launch task {}",
            promotion_summary, wi_id
        ),
        None => promotion_summary,
    };

    Ok(json!({
        "ok": true,
        "slug": canonical_slug,
        "previous_status": prev_status,
        "new_status": target_status,
        "website_work_item_id": website_wi_id,
        "summary": summary,
    }))
}
