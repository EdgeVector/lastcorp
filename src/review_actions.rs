use crate::company::CompanySupervisor;
use crate::probes::RepoPrItem;
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::shell::run_shell_cmd;
use crate::time_util::now_rfc3339;
use serde::{Deserialize, Serialize};
use serde_json::json;

const FOLLOWUPS_DOC_SLUG: &str = "review-followups";
const MAX_TRACKED_ENTRIES: usize = 200;
const MAX_COMMENTS_PER_PR: u32 = 2;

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
    external_pr_comments: Vec<ExternalPrCommentRecord>,
}

fn parse_followup_state(raw: Option<&str>) -> ReviewFollowupState {
    raw.and_then(|s| serde_json::from_str::<ReviewFollowupState>(s).ok())
        .unwrap_or_default()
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
/// `ACTIONABLE_DEFECT:` on an open GitHub PR: posts at most 1 concise comment per `head_sha`
/// (capped at 2 total per PR).
pub async fn handle_pr_review_follow_through(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repo: &str,
    pr: &RepoPrItem,
    reply: &str,
    route_tag: &str,
) -> Option<String> {
    let defect_summary = extract_actionable_defect(reply)?;
    let followup_raw = sup
        .db
        .read_keys(&[(SCHEMA_AGENT_DOC, guardian_id, Some(FOLLOWUPS_DOC_SLUG))])
        .await
        .ok()?
        .pop()
        .flatten();
    let followup_state = parse_followup_state(
        followup_raw
            .as_ref()
            .and_then(|r| r.record.get("body_markdown"))
            .and_then(|v| v.as_str()),
    );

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
