use crate::company::CompanySupervisor;
use crate::probes::{PrDiffSnapshot, RepoPrItem};
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::time_util::now_rfc3339;
use crate::worker::{
    resolve_or_clone_repo_target, run_shell_cmd, stage4_self_gates, upsert_worker_run, RepoTarget,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};

const FOLLOWUPS_DOC_SLUG: &str = "review-followups";
const AUTONOMY_OWNER: &str = "SYSTEM";
const AUTONOMY_SLUG: &str = "autonomy-state";
const MAX_TRACKED_ENTRIES: usize = 200;
const MAX_COMMENTS_PER_PR: u32 = 2;
const MAX_REVISIONS_PER_PR: usize = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ExternalPrCommentRecord {
    pr_id: String,
    last_head_sha: String,
    comment_count: u32,
    updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ReviewFollowupState {
    #[serde(default)]
    revised_pr_revs: Vec<String>,
    #[serde(default)]
    external_pr_comments: Vec<ExternalPrCommentRecord>,
}

fn parse_followup_state(raw: Option<&str>) -> ReviewFollowupState {
    raw.and_then(|s| serde_json::from_str::<ReviewFollowupState>(s).ok())
        .unwrap_or_default()
}

/// Deterministic fast-track eligibility check for bounded papercut bugfixes (`pc-*` / `papercut_fix`).
/// When eligible, synthesizes crisp CEO scope bullets and CTO contract notes in 0 LLM calls so
/// `drive_work_item_pipeline` jumps straight from Stage 0 (`evaluate_cto_contracts`) to Stage 3.
pub fn can_fast_track_bugfix(
    item_id: &str,
    work_kind: &str,
    domain: &str,
    summary: &str,
) -> Option<(String, String)> {
    let is_papercut = item_id.starts_with("pc-") || work_kind.trim() == "papercut_fix";
    let dom = domain.trim();
    let sum = summary.trim();
    let has_owner_repo = match dom.split_once('/') {
        Some((org, repo)) => !org.trim().is_empty() && !repo.trim().is_empty(),
        None => false,
    };
    if !is_papercut || !has_owner_repo || sum.is_empty() {
        return None;
    }

    let first_line: String = sum
        .lines()
        .next()
        .unwrap_or(sum)
        .chars()
        .take(220)
        .collect();
    let synthesized_ceo_brief = format!(
        "- Target `{}`: trace and resolve the reported papercut symptom (`{}`).\n\
         - Inspect `origin/main` first; if already fixed upstream, leave the worktree clean and reply with `ALREADY_FIXED: <PR/commit> | <proof>`.\n\
         - Apply the minimal surgical root-cause fix directly in product source files with zero speculative churn.\n\
         - Enforce strict NO-TESTS and no-raw-evidence rules; keep build, lints, and live CLI/UI signals clean.",
        dom, first_line
    );
    let synthesized_cto_notes = format!(
        "APPROVED: Stage 0 deterministic contract check passed for bounded `{}` papercut bugfix; enforce strict no-tests, no raw `.log` artifacts, and minimal diff discipline.",
        dom
    );

    Some((synthesized_ceo_brief, synthesized_cto_notes))
}

/// Extracts the concrete `ACTIONABLE_DEFECT:` summary from a Guardian PR review reply.
/// Explicitly rejects `"VERDICT: READY"` and `"WAITING_ON_CI"` replies so non-defect reviews
/// never trigger code revisions or external PR comments.
pub fn extract_actionable_defect(reply: &str) -> Option<String> {
    let trimmed = reply.trim();
    if trimmed.to_ascii_uppercase().starts_with("VERDICT: READY")
        || trimmed.contains("WAITING_ON_CI")
    {
        return None;
    }
    if !trimmed.contains("ACTIONABLE_DEFECT:") {
        return None;
    }
    let (_, after) = trimmed.split_once("ACTIONABLE_DEFECT:")?;
    let summary = after
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('*')
        .trim();
    if summary.is_empty()
        || summary.eq_ignore_ascii_case("none")
        || summary.eq_ignore_ascii_case("n/a")
    {
        return None;
    }
    Some(summary.to_string())
}

/// Executes bounded follow-through when a Guardian flags `VERDICT: ATTENTION` with a concrete
/// `ACTIONABLE_DEFECT:` on an open GitHub PR:
/// - Case A (`lastcorp/<item_id>`): checks out `<worktree_root>/<slug>-reviewfix-<num>`,
///   dispatches one bounded coding worker pass to fix the defect, verifies no-tests/gates,
///   commits, and pushes `origin HEAD:<branch>`.
/// - Case B (external PR): posts at most 1 concise comment per `head_sha` (capped at 2 total per PR).
pub async fn handle_pr_review_follow_through(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repo: &str,
    pr: &RepoPrItem,
    snap: &PrDiffSnapshot,
    reply: &str,
    route_tag: &str,
) -> Option<String> {
    let defect_summary = extract_actionable_defect(reply)?;

    // Batch-read `<guardian_id>/review-followups` and `SYSTEM/autonomy-state` in one `read_keys` call.
    let doc_keys = [
        (SCHEMA_AGENT_DOC, guardian_id, Some(FOLLOWUPS_DOC_SLUG)),
        (SCHEMA_AGENT_DOC, AUTONOMY_OWNER, Some(AUTONOMY_SLUG)),
    ];
    let fetched = sup.db.read_keys(&doc_keys).await.ok()?;
    let followup_raw = fetched
        .first()
        .and_then(|r| r.as_ref())
        .and_then(|r| r.record.get("body_markdown"))
        .and_then(|v| v.as_str());
    let followup_state = parse_followup_state(followup_raw);

    let autonomy_json = fetched
        .get(1)
        .and_then(|r| r.as_ref())
        .and_then(|r| r.record.get("body_markdown"))
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());

    let branch = snap.branch.trim();
    if let Some(raw_item_id) = branch.strip_prefix("lastcorp/") {
        let item_id = raw_item_id.trim();
        if item_id.is_empty() || item_id.contains("..") || item_id.contains('/') {
            return None;
        }
        return run_self_pr_revision(
            sup,
            guardian_id,
            repo,
            pr,
            snap,
            branch,
            item_id,
            &defect_summary,
            reply,
            &followup_state,
            autonomy_json.as_ref(),
        )
        .await;
    }

    run_external_pr_comment(
        sup,
        guardian_id,
        repo,
        pr,
        &defect_summary,
        route_tag,
        &followup_state,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_self_pr_revision(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repo: &str,
    pr: &RepoPrItem,
    snap: &PrDiffSnapshot,
    branch: &str,
    item_id: &str,
    defect_summary: &str,
    full_review: &str,
    initial_followups: &ReviewFollowupState,
    autonomy_json: Option<&serde_json::Value>,
) -> Option<String> {
    // Future coding revisions require the common runner. Do not provision,
    // reset or clean a retained legacy worktree before discovering that fence.
    if crate::router::legacy_acting_admission().is_err() {
        return None;
    }
    if let Some(aut) = autonomy_json {
        let enabled = aut
            .get("autonomy_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let dispatch_ok = aut
            .get("auto_dispatch_workers")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !enabled || !dispatch_ok {
            return None;
        }
    }

    if sup.workers.is_running(item_id).await {
        return None;
    }

    let rev_token = if !pr.head_sha.is_empty() {
        pr.head_sha.as_str()
    } else {
        pr.updated_at.as_str()
    };
    let pr_prefix = format!("{}#{}@", repo, pr.number);
    let rev_key = format!("{}{}", pr_prefix, rev_token);

    if initial_followups
        .revised_pr_revs
        .iter()
        .any(|k| k == &rev_key)
    {
        return None;
    }
    let prior_revs_for_pr = initial_followups
        .revised_pr_revs
        .iter()
        .filter(|k| k.starts_with(&pr_prefix))
        .count();
    if prior_revs_for_pr >= MAX_REVISIONS_PER_PR {
        return None;
    }

    // Atomically claim `repo#num@head_sha` in `<guardian_id>/review-followups` so it runs at most once!
    let now = now_rfc3339();
    let mut claimed = false;
    sup.db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            guardian_id,
            Some(FOLLOWUPS_DOC_SLUG),
            |existing| {
                claimed = false;
                let mut st = parse_followup_state(
                    existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                );
                let count_for_pr = st
                    .revised_pr_revs
                    .iter()
                    .filter(|k| k.starts_with(&pr_prefix))
                    .count();
                if !st.revised_pr_revs.iter().any(|k| k == &rev_key)
                    && count_for_pr < MAX_REVISIONS_PER_PR
                {
                    st.revised_pr_revs.push(rev_key.clone());
                    if st.revised_pr_revs.len() > MAX_TRACKED_ENTRIES {
                        let drain_n = st.revised_pr_revs.len() - MAX_TRACKED_ENTRIES;
                        st.revised_pr_revs.drain(0..drain_n);
                    }
                    claimed = true;
                }
                let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": guardian_id,
                    "doc_slug": FOLLOWUPS_DOC_SLUG,
                    "title": format!("{} — PR Review Follow-Through State", guardian_id),
                    "doc_kind": "memory",
                    "body_markdown": body,
                    "updated_by_agent": guardian_id,
                    "updated_at": now,
                })
            },
        )
        .await
        .ok()?;

    if !claimed {
        return None;
    }

    let target = resolve_or_clone_repo_target(repo).await.ok()?;
    let wt_path = provision_reviewfix_worktree(&target, pr.number, branch, item_id)
        .await
        .ok()?;
    let result = execute_reviewfix_in_worktree(
        sup,
        guardian_id,
        repo,
        pr,
        snap,
        branch,
        item_id,
        defect_summary,
        full_review,
        &target,
        &wt_path,
    )
    .await;
    cleanup_reviewfix_worktree(&target, &wt_path).await;
    result.ok().flatten()
}

async fn provision_reviewfix_worktree(
    target: &RepoTarget,
    pr_number: u64,
    branch: &str,
    item_id: &str,
) -> Result<PathBuf, String> {
    crate::config_env::refuse_install_tree(&target.local_dir, "git worktree add")?;
    let wt_root = crate::config_env::worktree_root();
    let _ = tokio::fs::create_dir_all(&wt_root).await;

    let wt_path = wt_root.join(format!("{}-reviewfix-{}", target.slug, pr_number));
    let wt_str = wt_path.to_string_lossy().to_string();

    if !wt_path.exists() {
        if target.is_portal {
            let mut created = false;
            for sub in [".portal/git", ".portal/repo.git", ".portal/bare"] {
                let bare = target.local_dir.join(sub);
                if bare.exists() {
                    let _ = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "prune"],
                        Some(&bare),
                        false,
                        5_000,
                    )
                    .await;
                    let (bok, _, _) = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "add", "--detach", &wt_str, "HEAD"],
                        Some(&bare),
                        true,
                        20_000,
                    )
                    .await?;
                    if bok && wt_path.exists() {
                        created = true;
                        break;
                    }
                }
            }
            if !created {
                let sibling = wt_root.join(format!("{}-lastcorp-{}", target.slug, item_id));
                if sibling.exists() {
                    let _ = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "prune"],
                        Some(&sibling),
                        false,
                        5_000,
                    )
                    .await;
                    let (sok, _, _) = run_shell_cmd(
                        "/usr/bin/git",
                        &["worktree", "add", "--detach", &wt_str, "HEAD"],
                        Some(&sibling),
                        true,
                        20_000,
                    )
                    .await?;
                    created = sok && wt_path.exists();
                }
            }
            if !created {
                return Err(format!(
                    "unable to provision reviewfix worktree at {}",
                    wt_path.display()
                ));
            }
        } else {
            let _ = run_shell_cmd(
                "/usr/bin/git",
                &["worktree", "prune"],
                Some(&target.local_dir),
                false,
                5_000,
            )
            .await;
            let (ok, out, err) = run_shell_cmd(
                "/usr/bin/git",
                &["worktree", "add", "--detach", &wt_str, "HEAD"],
                Some(&target.local_dir),
                true,
                20_000,
            )
            .await?;
            if !ok || !wt_path.exists() {
                return Err(format!("git worktree add failed: {} {}", out, err));
            }
        }
    }

    let (fok, fout, ferr) = run_shell_cmd(
        "/usr/bin/git",
        &["fetch", "origin", branch],
        Some(&wt_path),
        true,
        30_000,
    )
    .await?;
    if !fok {
        return Err(format!(
            "git fetch origin {} failed: {} {}",
            branch, fout, ferr
        ));
    }

    let (cok, cout, cerr) = run_shell_cmd(
        "/usr/bin/git",
        &["checkout", "--detach", "FETCH_HEAD"],
        Some(&wt_path),
        false,
        10_000,
    )
    .await?;
    if !cok {
        return Err(format!("git checkout FETCH_HEAD failed: {} {}", cout, cerr));
    }
    let _ = run_shell_cmd(
        "/usr/bin/git",
        &["reset", "--hard", "FETCH_HEAD"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await;
    let _ = run_shell_cmd(
        "/usr/bin/git",
        &["clean", "-fd"],
        Some(&wt_path),
        false,
        5_000,
    )
    .await;

    Ok(wt_path)
}

async fn cleanup_reviewfix_worktree(target: &RepoTarget, wt_path: &Path) {
    let wt_str = wt_path.to_string_lossy().to_string();
    if !target.is_portal && target.local_dir.join(".git").exists() {
        let _ = run_shell_cmd(
            "/usr/bin/git",
            &["worktree", "remove", "--force", &wt_str],
            Some(&target.local_dir),
            false,
            10_000,
        )
        .await;
    }
    if wt_path.exists() && crate::config_env::is_managed_worktree_path(wt_path) {
        let _ = tokio::fs::remove_dir_all(wt_path).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_reviewfix_in_worktree(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repo: &str,
    pr: &RepoPrItem,
    snap: &PrDiffSnapshot,
    branch: &str,
    item_id: &str,
    defect_summary: &str,
    full_review: &str,
    target: &RepoTarget,
    wt_path: &Path,
) -> Result<Option<String>, String> {
    let wt_str = wt_path.to_string_lossy().to_string();
    let (_, base_sha, _) = run_shell_cmd(
        "/usr/bin/git",
        &["rev-parse", "HEAD"],
        Some(wt_path),
        false,
        5_000,
    )
    .await?;

    // Guard against clobbering if another healer already advanced the remote branch past `pr.head_sha`.
    if pr.head_sha.len() >= 7
        && !base_sha.starts_with(&pr.head_sha)
        && !pr.head_sha.starts_with(&base_sha)
    {
        return Ok(None);
    }

    let build_rule = if target.slug == "lastdb" {
        "CRITICAL: Never run `cargo build`, `cargo check`, or `cargo clippy` locally in the core LastDB repository; edit source files cleanly and rely on CI."
    } else if target.slug == "lastcorp" {
        "CRITICAL: Do NOT edit `src/lastdb.rs`, `src/change_watch.rs`, `src/read_gate.rs`, `src/work_index.rs`, `lastdb-read-allowlist.txt`, or `src/ui.html`, and always batch keyed reads via `db.read_keys(&[...])`."
    } else {
        "Keep edits surgical and verify syntax/formatting cleanly."
    };

    let worker_prompt = format!(
        "You are an autonomous PR-revision coding worker dispatched by Guardian `{}` inside isolated git worktree `{}`.\n\
         Open LastCorp PR `{}#{}` (`{}` on branch `{}`) received `VERDICT: ATTENTION` during autonomous review.\n\n\
         ACTIONABLE DEFECT TO FIX:\n{}\n\n\
         FULL GUARDIAN REVIEW:\n{}\n\n\
         MANDATORY RULES:\n\
         1. Fix ONLY the concrete `ACTIONABLE_DEFECT` above with minimal surgical edits.\n\
         2. NO TESTS: Never add, restore, or run tests (`#[test]`, `tests/`, `*_test.rs`, `*.test.*`, `*.spec.*`, `cargo test` are strictly prohibited).\n\
         3. NO RAW EVIDENCE: Never write `.log` files or generated receipts into Git.\n\
         4. {}\n\
         5. Edit files directly inside `{}` and leave them uncommitted (do NOT run `git commit`, `git push`, or `gh`; the supervisor validates, commits, and pushes).\n\
         6. {}",
        guardian_id,
        wt_str,
        repo,
        pr.number,
        snap.title,
        branch,
        defect_summary,
        full_review,
        build_rule,
        wt_str,
        crate::pr_shepherd::GITHUB_API_QUOTA_GUARDRAIL
    );

    let route_res = sup
        .router
        .dispatch_in_dir(
            guardian_id,
            "normal",
            &worker_prompt,
            Some(&wt_str),
            true,
            240_000,
        )
        .await
        .map_err(|e| e.to_string())?;
    let worker_route = format!(
        "{}/{}",
        route_res.selected_provider, route_res.selected_model
    );

    let (_, status_porcelain, _) = run_shell_cmd(
        "/usr/bin/git",
        &["status", "--porcelain"],
        Some(wt_path),
        false,
        5_000,
    )
    .await?;
    let (_, cur_head, _) = run_shell_cmd(
        "/usr/bin/git",
        &["rev-parse", "HEAD"],
        Some(wt_path),
        false,
        5_000,
    )
    .await?;

    if status_porcelain.is_empty() && cur_head == base_sha {
        return Ok(None);
    }

    if !status_porcelain.is_empty() {
        let _ = run_shell_cmd("/usr/bin/git", &["add", "-A"], Some(wt_path), false, 5_000).await?;
    }

    // Post-edit no-tests & generated-evidence check on changed paths + added Rust lines
    let (_, changed_files, _) = run_shell_cmd(
        "/usr/bin/git",
        &["diff", "--cached", "--name-only", &base_sha],
        Some(wt_path),
        false,
        5_000,
    )
    .await?;
    for path_line in changed_files.lines() {
        let lower_p = path_line.trim().to_ascii_lowercase();
        if lower_p.starts_with("tests/")
            || lower_p.starts_with("test/")
            || lower_p.ends_with("_test.rs")
            || lower_p.contains(".test.")
            || lower_p.contains(".spec.")
            || lower_p.ends_with(".log")
        {
            return Err(format!(
                "Review-fix diff guard blocked prohibited path `{}`",
                path_line
            ));
        }
    }

    let (_, unified_diff, _) = run_shell_cmd(
        "/usr/bin/git",
        &["diff", "--cached", "-U0", &base_sha],
        Some(wt_path),
        false,
        5_000,
    )
    .await?;
    let attr_test = concat!("#[", "test]");
    let attr_tokio_test = concat!("#[tokio::", "test]");
    for dline in unified_diff.lines() {
        if dline.starts_with('+')
            && !dline.starts_with("+++")
            && (dline.contains(attr_test) || dline.contains(attr_tokio_test))
        {
            return Err(
                "Review-fix diff guard blocked prohibited test attribute in diff".to_string(),
            );
        }
    }

    let (_, staged_check, _) = run_shell_cmd(
        "/usr/bin/git",
        &["status", "--porcelain"],
        Some(wt_path),
        false,
        5_000,
    )
    .await?;
    if !staged_check.is_empty() {
        let commit_msg = format!(
            "fix: address Guardian review finding on PR #{}\n\nWorkItem: {}\nReviewed-By: {}\nRouted-Via: {}",
            pr.number, item_id, guardian_id, worker_route
        );
        let (cok, cout, cerr) = run_shell_cmd(
            "/usr/bin/git",
            &["commit", "-m", &commit_msg],
            Some(wt_path),
            false,
            10_000,
        )
        .await?;
        if !cok {
            return Err(format!("git commit failed: {} {}", cout, cerr));
        }
    }

    let (_, new_sha, _) = run_shell_cmd(
        "/usr/bin/git",
        &["rev-parse", "--short", "HEAD"],
        Some(wt_path),
        false,
        5_000,
    )
    .await?;

    if target.slug == "lastcorp" {
        stage4_self_gates(wt_path, item_id, &new_sha).await?;
    }

    let push_refspec = format!("HEAD:{}", branch);
    let (pok, pout, perr) = run_shell_cmd(
        "/usr/bin/git",
        &["push", "origin", &push_refspec],
        Some(wt_path),
        true,
        45_000,
    )
    .await?;
    if !pok {
        return Err(format!("git push failed: {} {}", pout, perr));
    }

    let note = format!(
        "Auto-revised `{}#{}` (`{}`) via `{}` for defect: {}",
        repo, pr.number, new_sha, worker_route, defect_summary
    );
    let _ = upsert_worker_run(
        sup,
        item_id,
        json!({
            "commit_sha": new_sha,
            "signal_output": format!(
                "[review-auto-revised] Pushed `{}` to {}#{} via `{}`",
                new_sha, repo, pr.number, worker_route
            ),
        }),
    )
    .await;

    let _ = sup
        .log_ledger(
            guardian_id,
            "PR_REVIEW_AUTO_REVISED",
            item_id,
            "approved",
            &note,
            json!({
                "item_id": item_id,
                "repo": repo,
                "pr_number": pr.number,
                "branch": branch,
                "prior_head_sha": pr.head_sha,
                "new_commit_sha": new_sha,
                "defect": defect_summary,
                "worker_route": worker_route,
            }),
        )
        .await;

    Ok(Some(format!("auto-revised -> `{}`", new_sha)))
}

async fn run_external_pr_comment(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repo: &str,
    pr: &RepoPrItem,
    defect_summary: &str,
    route_tag: &str,
    initial_followups: &ReviewFollowupState,
) -> Option<String> {
    let pr_id = format!("{}#{}", repo, pr.number);

    if let Some(prev) = initial_followups
        .external_pr_comments
        .iter()
        .find(|c| c.pr_id == pr_id)
    {
        if prev.comment_count >= MAX_COMMENTS_PER_PR {
            return None;
        }
        if pr.head_sha.is_empty() || prev.last_head_sha == pr.head_sha {
            return None;
        }
    }

    let now = now_rfc3339();
    let mut allowed_count: Option<u32> = None;
    sup.db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            guardian_id,
            Some(FOLLOWUPS_DOC_SLUG),
            |existing| {
                allowed_count = None;
                let mut st = parse_followup_state(
                    existing.and_then(|e| e.record.get("body_markdown").and_then(|v| v.as_str())),
                );
                if let Some(rec) = st
                    .external_pr_comments
                    .iter_mut()
                    .find(|c| c.pr_id == pr_id)
                {
                    if rec.comment_count < MAX_COMMENTS_PER_PR
                        && !pr.head_sha.is_empty()
                        && rec.last_head_sha != pr.head_sha
                    {
                        rec.comment_count += 1;
                        rec.last_head_sha = pr.head_sha.clone();
                        rec.updated_at = now.clone();
                        allowed_count = Some(rec.comment_count);
                    }
                } else {
                    st.external_pr_comments.push(ExternalPrCommentRecord {
                        pr_id: pr_id.clone(),
                        last_head_sha: pr.head_sha.clone(),
                        comment_count: 1,
                        updated_at: now.clone(),
                    });
                    if st.external_pr_comments.len() > MAX_TRACKED_ENTRIES {
                        let drain_n = st.external_pr_comments.len() - MAX_TRACKED_ENTRIES;
                        st.external_pr_comments.drain(0..drain_n);
                    }
                    allowed_count = Some(1);
                }
                let body = serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string());
                json!({
                    "owner_id": guardian_id,
                    "doc_slug": FOLLOWUPS_DOC_SLUG,
                    "title": format!("{} — PR Review Follow-Through State", guardian_id),
                    "doc_kind": "memory",
                    "body_markdown": body,
                    "updated_by_agent": guardian_id,
                    "updated_at": now,
                })
            },
        )
        .await
        .ok()?;

    let comment_num = allowed_count?;
    let comment_body = format!(
        "{}\n\n*(Automated review by LastCorp `{}`)*",
        defect_summary, guardian_id
    );
    let pr_num_str = pr.number.to_string();
    let (ok, out, _) = run_shell_cmd(
        "gh",
        &[
            "pr",
            "comment",
            &pr_num_str,
            "-R",
            repo,
            "--body",
            &comment_body,
        ],
        None,
        true,
        20_000,
    )
    .await
    .ok()?;

    if !ok {
        return None;
    }

    let short_sha: String = pr.head_sha.chars().take(7).collect();
    let summary = format!(
        "Posted review comment #{} on `{}` (`{}`): {}",
        comment_num, pr_id, short_sha, defect_summary
    );
    let _ = sup
        .log_ledger(
            guardian_id,
            "PR_REVIEW_COMMENT_POSTED",
            &pr_id,
            "attention",
            &summary,
            json!({
                "repo": repo,
                "pr_number": pr.number,
                "head_sha": pr.head_sha,
                "comment_count": comment_num,
                "defect": defect_summary,
                "route": route_tag,
                "comment_url": out,
            }),
        )
        .await;

    Some(format!("posted review comment #{}", comment_num))
}
