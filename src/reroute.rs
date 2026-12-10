use crate::company::CompanySupervisor;
use crate::schemas::SCHEMA_WORK_ITEM;
use crate::time_util::now_rfc3339;
use crate::worker::{run_shell_cmd, upsert_worker_run};
use serde_json::json;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

const REROUTED_MARKER_PREFIX: &str = "[rerouted-from:";
const MIN_EXPLANATION_CHARS: usize = 12;

pub struct RerouteContext<'a> {
    pub item_id: &'a str,
    pub title: &'a str,
    pub old_domain: &'a str,
    pub old_owner: &'a str,
    pub summary: &'a str,
    pub validation_signal: &'a str,
    pub local_dir: &'a Path,
    pub wt_path: &'a Path,
    pub branch_name: &'a str,
    pub worker_route_label: &'a str,
    pub worker_reply: &'a str,
}

fn strip_wrong_repo_prefix(line: &str) -> Option<&str> {
    let mut cleaned = line.trim();
    cleaned = cleaned.trim_start_matches(['-', '*', '>']).trim();
    cleaned = cleaned.trim_matches('`').trim();
    if let Some(bold) = cleaned.strip_prefix("**") {
        cleaned = bold.trim_start();
    }
    let upper = cleaned.to_ascii_uppercase();
    if !upper.starts_with("WRONG_REPO") {
        return None;
    }
    let after_kw = cleaned["WRONG_REPO".len()..]
        .trim_start_matches('*')
        .trim_start();
    after_kw.strip_prefix(':')
}

fn has_wrong_repo_directive_line(worker_reply: &str) -> bool {
    worker_reply
        .lines()
        .any(|line| strip_wrong_repo_prefix(line).is_some())
}

fn canonical_slug(domain_or_repo: &str) -> String {
    let raw = domain_or_repo
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(domain_or_repo)
        .trim()
        .to_ascii_lowercase();
    if matches!(
        raw.as_str(),
        "lastcorp" | "last-corp" | "last-corp-rust" | "lastcorporation"
    ) {
        "lastcorp".to_string()
    } else {
        raw
    }
}

fn is_valid_repo_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug != "."
        && slug != ".."
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Parses a standalone `WRONG_REPO: <owner>/<slug> — <explanation>` directive from a Stage 3
/// coding worker reply, returning `(canonical_repo, explanation)`.
///
/// Validates `<owner>/<slug>` format (matching our default org or valid slug), normalizes casing,
/// rejects retired or paused targets, and requires an explanation of at least 12 characters.
pub fn parse_wrong_repo_directive(worker_reply: &str) -> Option<(String, String)> {
    let default_org = crate::registry_catalog::self_repo_org();
    for line in worker_reply.lines() {
        let Some(after_colon) = strip_wrong_repo_prefix(line) else {
            continue;
        };
        let rest = after_colon.trim().trim_start_matches('`');
        let repo_len = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
            .map(char::len_utf8)
            .sum::<usize>();
        if repo_len == 0 {
            continue;
        }
        let raw_repo = &rest[..repo_len];
        let Some((owner, slug)) = raw_repo.split_once('/') else {
            continue;
        };
        if (!default_org.is_empty() && !owner.eq_ignore_ascii_case(&default_org))
            || slug.contains('/')
            || !is_valid_repo_slug(slug)
        {
            continue;
        }

        let canonical_repo = crate::registry_catalog::normalize_repo_ref(&format!(
            "{}/{}",
            if default_org.is_empty() {
                owner
            } else {
                default_org.as_str()
            },
            slug.to_ascii_lowercase()
        ))?;
        if crate::failure_intake::is_retired_or_paused_repo_or_component(&canonical_repo, "") {
            continue;
        }

        let raw_explanation = rest[repo_len..]
            .trim()
            .trim_start_matches('`')
            .trim()
            .trim_start_matches(['—', '–', '-', '|', ':'])
            .trim()
            .trim_end_matches('`')
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let explanation: String = raw_explanation.chars().take(600).collect();
        if explanation.chars().count() < MIN_EXPLANATION_CHARS {
            continue;
        }

        return Some((canonical_repo, explanation));
    }
    None
}

fn validate_reroute_for_item(
    worker_reply: &str,
    current_domain: &str,
    summary: &str,
) -> Option<(String, String)> {
    if summary.contains(REROUTED_MARKER_PREFIX) {
        return None;
    }
    let (new_repo, explanation) = parse_wrong_repo_directive(worker_reply)?;
    let dom = current_domain.trim();
    if new_repo.eq_ignore_ascii_case(dom) || canonical_slug(&new_repo) == canonical_slug(dom) {
        return None;
    }
    Some((new_repo, explanation))
}

/// Phrases in a note that introduce where a failure lives ("the failure is in <place>").
const FAILURE_LOCATION_MARKERS: [&str; 10] = [
    "failure is in",
    "fails in",
    "failing in",
    "root cause is in",
    "root cause:",
    "broken in",
    "regression in",
    "defect is in",
    "bug is in",
    "originates in",
];

/// Evidence guard: when the item's own note (summary / latest sighting) says the failure lives
/// in some place and that place never names the reroute target, the evidence contradicts the
/// reroute. Returns the quoted location phrase so the caller can pause with a clear reason.
/// Notes with no failure-location phrase never block a reroute.
fn evidence_contradicts_target(summary: &str, target_repo: &str) -> Option<String> {
    let target = canonical_slug(target_repo);
    let mut first_phrase: Option<String> = None;
    for line in summary.lines() {
        if line.contains(REROUTED_MARKER_PREFIX) {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        for marker in FAILURE_LOCATION_MARKERS {
            let Some(idx) = lower.find(marker) else {
                continue;
            };
            let phrase: String = lower[idx + marker.len()..].chars().take(120).collect();
            let phrase = phrase.trim();
            if phrase.chars().count() < 8 {
                continue;
            }
            let names_target = phrase
                .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
                .any(|tok| !tok.is_empty() && canonical_slug(tok) == target);
            if names_target {
                return None;
            }
            first_phrase.get_or_insert_with(|| phrase.to_string());
        }
    }
    first_phrase
}

async fn guardian_for_repo(sup: &CompanySupervisor, new_repo: &str) -> String {
    let states = sup
        .db
        .read_all_in_schema(crate::schemas::SCHEMA_AGENT_STATE)
        .await
        .ok();
    crate::registry_catalog::resolve_guardian_from_states(new_repo, "", states.as_deref())
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let n_trim = needle.trim();
    if n_trim.is_empty() {
        return haystack.to_string();
    }
    let lower_h = haystack.to_ascii_lowercase();
    let lower_n = n_trim.to_ascii_lowercase();
    if lower_h.len() != haystack.len() || lower_n.len() != n_trim.len() {
        return haystack.replace(n_trim, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0usize;
    while let Some(rel_idx) = lower_h[cursor..].find(&lower_n) {
        let abs_idx = cursor + rel_idx;
        out.push_str(&haystack[cursor..abs_idx]);
        out.push_str(replacement);
        cursor = abs_idx + lower_n.len();
    }
    out.push_str(&haystack[cursor..]);
    out
}

fn rewrite_validation_signal(old_signal: &str, old_domain: &str, new_repo: &str) -> String {
    let mut updated = replace_case_insensitive(old_signal, old_domain, new_repo);
    if new_repo
        .rsplit('/')
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("lastdb"))
    {
        updated =
            replace_case_insensitive(&updated, "local cargo build", "GitHub Actions CI build");
        updated =
            replace_case_insensitive(&updated, "local benchmark", "GitHub Actions CI benchmark");
    }
    updated
}

async fn cleanup_unused_worktree(local_dir: &Path, wt_path: &Path, branch_name: &str) {
    let wt_str = wt_path.to_string_lossy().to_string();
    if !crate::config_env::is_managed_worktree_path(wt_path) {
        return;
    }
    if crate::config_env::refuse_install_tree(wt_path, "cleanup unused worktree").is_err() {
        return;
    }

    if local_dir.join(".git").exists() {
        let _ = run_shell_cmd(
            "/usr/bin/git",
            &["worktree", "remove", "--force", &wt_str],
            Some(local_dir),
            false,
            10_000,
        )
        .await;
        let _ = run_shell_cmd(
            "/usr/bin/git",
            &["branch", "-D", branch_name],
            Some(local_dir),
            false,
            5_000,
        )
        .await;
        let _ = run_shell_cmd(
            "/usr/bin/git",
            &["worktree", "prune"],
            Some(local_dir),
            false,
            5_000,
        )
        .await;
    } else {
        for sub in [".portal/git", ".portal/repo.git", ".portal/bare"] {
            let bare = local_dir.join(sub);
            if bare.exists() {
                let _ = run_shell_cmd(
                    "/usr/bin/git",
                    &["worktree", "remove", "--force", &wt_str],
                    Some(&bare),
                    false,
                    10_000,
                )
                .await;
                let _ = run_shell_cmd(
                    "/usr/bin/git",
                    &["worktree", "prune"],
                    Some(&bare),
                    false,
                    5_000,
                )
                .await;
                break;
            }
        }
    }

    if wt_path.exists() {
        let _ = tokio::fs::remove_dir_all(wt_path).await;
    }
}

async fn sync_papercut_repo_handoff(
    sup: &CompanySupervisor,
    item_id: &str,
    summary: &str,
    old_domain: &str,
    new_repo: &str,
    explanation: &str,
) -> (Option<String>, bool) {
    let slug = match crate::autonomy::extract_papercut_slug(summary, item_id, &[]) {
        Some(found) => Some(found),
        None if item_id.starts_with("pc-") => {
            let aut_st = crate::autonomy::read_autonomy_state(&sup.db).await;
            crate::autonomy::extract_papercut_slug(summary, item_id, &aut_st.triaged_papercuts)
        }
        None => None,
    };
    let Some(pc_slug) = slug else {
        return (None, false);
    };

    let note = format!("Rerouted from {}: {}", old_domain, explanation);
    let Some(mut cmd) = crate::registry_catalog::declared_defect_cli_command(&[
        "set", &pc_slug, "--repo", new_repo, "--note", &note,
    ]) else {
        return (Some(pc_slug), false);
    };

    let updated = matches!(
        tokio::time::timeout(Duration::from_secs(6), cmd.output()).await,
        Ok(Ok(out)) if out.status.success()
    );
    crate::probes::invalidate_papercut_probe_cache();
    (Some(pc_slug), updated)
}

pub type BoxRerouteFuture<'a> = Pin<
    Box<dyn Future<Output = Result<bool, Box<dyn std::error::Error + Send + Sync>>> + Send + 'a>,
>;

/// Handles a clean-worktree `WRONG_REPO:` root-cause handoff emitted by the Stage 3 coding worker.
///
/// Enforces at most 1 cross-repo reroute per work item (`[rerouted-from:<old_domain>]`), cleans up
/// the unused worktree, updates any linked `papercut` record's `--repo`, reassigns the `WorkItem`
/// and `WorkerRun` to the target repository's accountable Guardian, logs `WORK_REROUTED_CROSS_REPO`,
/// and immediately dispatches background execution in the target repository.
pub fn try_reroute_wrong_repo<'a>(
    sup: &'a CompanySupervisor,
    ctx: RerouteContext<'a>,
) -> BoxRerouteFuture<'a> {
    Box::pin(async move {
        if ctx.summary.contains(REROUTED_MARKER_PREFIX)
            && has_wrong_repo_directive_line(ctx.worker_reply)
        {
            return Err(
                "Cross-repo reroute refused by anti-ping-pong guard: item was already rerouted once"
                    .into(),
            );
        }

        let Some((new_repo, explanation)) =
            validate_reroute_for_item(ctx.worker_reply, ctx.old_domain, ctx.summary)
        else {
            return Ok(false);
        };

        // Never reroute into a repo that does not exist or cannot be verified.
        if let Err(e) = crate::repo_preflight::preflight_repo(&new_repo).await {
            return Err(format!("Cross-repo reroute to {new_repo} refused: {e}").into());
        }
        // Keep the original repo and pause for the owner rather than reroute into a repo that
        // the item's own evidence contradicts (e.g. note blames a different runtime path).
        if let Some(phrase) = evidence_contradicts_target(ctx.summary, &new_repo) {
            return Err(format!(
                "needs_owner_decision: WRONG_REPO suggested {new_repo}, but the item note places the failure in \"{phrase}\"; kept {} and did not reroute",
                ctx.old_domain
            )
            .into());
        }

        let new_guardian = guardian_for_repo(sup, &new_repo).await;
        cleanup_unused_worktree(ctx.local_dir, ctx.wt_path, ctx.branch_name).await;

        let (pc_slug, pc_updated) = sync_papercut_repo_handoff(
            sup,
            ctx.item_id,
            ctx.summary,
            ctx.old_domain,
            &new_repo,
            &explanation,
        )
        .await;

        let handoff_block = format!(
            "\n\n[rerouted-from:{}] Cross-repo root-cause handoff: {}",
            ctx.old_domain, explanation
        );
        let updated_signal =
            rewrite_validation_signal(ctx.validation_signal, ctx.old_domain, &new_repo);
        let now = now_rfc3339();
        let mut aborted_duplicate = false;

        sup.db
            .upsert_with(SCHEMA_WORK_ITEM, ctx.item_id, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                let cur_summary = r
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or(ctx.summary)
                    .to_string();
                if cur_summary.contains(REROUTED_MARKER_PREFIX) {
                    aborted_duplicate = true;
                    return r;
                }
                aborted_duplicate = false;
                r["domain"] = json!(new_repo);
                r["owner_agent"] = json!(new_guardian);
                r["work_status"] = json!("active");
                r["summary"] = json!(format!("{}{}", cur_summary, handoff_block));
                r["validation_signal"] = json!(updated_signal);
                r["updated_at"] = json!(now);
                r
            })
            .await?;

        if aborted_duplicate {
            return Err(
                "Cross-repo reroute refused by anti-ping-pong guard: item was already rerouted once"
                    .into(),
            );
        }

        let signal_note = format!("Rerouted from {} -> {}", ctx.old_domain, new_repo);
        upsert_worker_run(
            sup,
            ctx.item_id,
            json!({
                "exec_stage": "queued",
                "ceo_brief": "",
                "ceo_route": "",
                "cto_route": "",
                "worker_route": "",
                "worktree_path": "",
                "branch_name": "",
                "commit_sha": "",
                "diff_stat": "",
                "last_error": "",
                "signal_output": signal_note,
                "worker_summary": ctx.worker_reply,
            }),
        )
        .await?;

        sup.log_ledger(
            ctx.old_owner,
            "WORK_REROUTED_CROSS_REPO",
            ctx.item_id,
            "attention",
            &format!(
                "Rerouted '{}' from `{}` -> `{}` (owner `{}` via `{}`): {}",
                ctx.title,
                ctx.old_domain,
                new_repo,
                new_guardian,
                ctx.worker_route_label,
                explanation
            ),
            json!({
                "item_id": ctx.item_id,
                "from_repo": ctx.old_domain,
                "to_repo": new_repo,
                "new_owner": new_guardian,
                "previous_owner": ctx.old_owner,
                "papercut_slug": pc_slug,
                "papercut_updated": pc_updated,
                "route": ctx.worker_route_label,
                "reason": explanation,
            }),
        )
        .await?;

        sup.wake_agent(&new_guardian).await;

        // Wait for the current `drive_work_item_pipeline` call to finish releasing its `in_flight`
        // slot before kicking off background execution under the newly assigned Guardian.
        let sup_next = sup.clone();
        let item_id_next = ctx.item_id.to_string();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            for _ in 0..80 {
                if !sup_next.workers.is_running(&item_id_next).await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            sup_next
                .workers
                .kick_off_background(sup_next.clone(), item_id_next, true)
                .await;
        });

        Ok(true)
    })
}
