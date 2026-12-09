use crate::company::{evaluate_cto_contracts, CompanySupervisor, NewWorkRequest};
use crate::lastdb::{LastDbError, StoredRecord};
use crate::probes::{probe_project_register, ProjectRegisterSignal};
use crate::registry_catalog::{
    discover_active_repo_list, is_retired_or_paused_repo_or_component, is_self_domain,
    normalize_repo_ref, resolve_guardian_from_states, self_repo,
};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_AGENT_STATE, SCHEMA_COMM_MESSAGE};
use crate::time_util::{now_epoch_ms, now_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

const WAR_ROOM_INBOX: &str = "WAR_ROOM";
const WAR_ROOM_THREAD: &str = "war-room-main";
const WAR_ROOM_PLAN_OWNER: &str = "GLOBAL";
const WAR_ROOM_PLAN_SLUG: &str = "war-room-plan";
const WAR_ROOM_PLAN_TITLE: &str = "War Room Proposed Action Plan";

#[derive(Debug, Clone, Deserialize)]
pub struct WarRoomDiscussReq {
    pub message: String,
    #[serde(default)]
    pub participants: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WarRoomApproveReq {
    #[serde(default)]
    pub plan_id: Option<String>,
    #[serde(default)]
    pub task_indices: Option<Vec<usize>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WarRoomPlanTask {
    idx: usize,
    title: String,
    owner_agent: String,
    domain: String,
    work_kind: String,
    validation_signal: String,
    summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatched_work_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WarRoomActionPlan {
    plan_id: String,
    topic: String,
    participants: Vec<String>,
    created_at: String,
    approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approved_at: Option<String>,
    #[serde(default)]
    dispatched_work_ids: Vec<String>,
    tasks: Vec<WarRoomPlanTask>,
}

#[derive(Debug, Deserialize)]
struct RawLlmPlanEnvelope {
    #[serde(default)]
    tasks: Vec<RawLlmPlanTask>,
}

#[derive(Debug, Deserialize)]
struct RawLlmPlanTask {
    #[serde(default)]
    title: String,
    #[serde(default)]
    owner_agent: String,
    #[serde(default)]
    domain: String,
    #[serde(default)]
    work_kind: String,
    #[serde(default)]
    validation_signal: String,
    #[serde(default)]
    summary: String,
}

fn bad_request_err(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 400,
        code: code.to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn not_found_err(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 404,
        code: code.to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn conflict_err(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 409,
        code: code.to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn internal_err(code: &str, err: impl std::fmt::Display) -> LastDbError {
    LastDbError {
        status: 500,
        code: code.to_string(),
        message: err.to_string(),
        index: None,
        reason: None,
    }
}

fn str_field<'a>(val: &'a Value, key: &str) -> &'a str {
    val.get(key).and_then(Value::as_str).unwrap_or("")
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}

/// Normalizes ISO-8601 UTC timestamps (`YYYY-MM-DDTHH:MM:SSZ` vs `YYYY-MM-DDTHH:MM:SS.mmmZ`)
/// to fixed-width millisecond representation so lexicographic sort is strictly chronological.
fn canonical_timestamp_sort_key(record: &Value) -> String {
    let raw = record
        .get("sent_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            record
                .get("created_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    if raw.len() == 20 && raw.ends_with('Z') {
        format!("{}.000Z", &raw[..19])
    } else {
        raw.to_string()
    }
}

fn agent_sort_rank(agent_id: &str, tier: &str) -> (u8, String) {
    match agent_id {
        "CEO" => (0, agent_id.to_string()),
        "CTO" => (1, agent_id.to_string()),
        "COO" => (2, agent_id.to_string()),
        _ if tier.eq_ignore_ascii_case("executive") => (3, agent_id.to_string()),
        _ => (4, agent_id.to_string()),
    }
}

fn parse_owned_repos(state_rec: &Value) -> Vec<String> {
    state_rec
        .get("owned_repos_json")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
}

pub async fn get_war_room_state(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let (raw_msgs_res, plan_docs_res, state_records_res) = tokio::join!(
        sup.db
            .read_range(SCHEMA_COMM_MESSAGE, WAR_ROOM_INBOX, None, None, 80),
        sup.db.read_keys(&[(
            SCHEMA_AGENT_DOC,
            WAR_ROOM_PLAN_OWNER,
            Some(WAR_ROOM_PLAN_SLUG)
        )]),
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
    );

    let mut raw_msgs = raw_msgs_res?;
    // Inverted millisecond range keys arrive newest-first; reverse first and apply a stable
    // chronological sort so chat bubbles always read oldest-first top-to-bottom.
    raw_msgs.reverse();
    raw_msgs.sort_by_key(|rec| canonical_timestamp_sort_key(&rec.record));
    let messages: Vec<Value> = raw_msgs.into_iter().map(|r| r.record).collect();

    let plan_docs = plan_docs_res?;
    let active_plan = plan_docs
        .into_iter()
        .next()
        .flatten()
        .and_then(|doc| {
            doc.record
                .get("body_markdown")
                .and_then(Value::as_str)
                .and_then(|body| serde_json::from_str::<Value>(body).ok())
        })
        .unwrap_or(Value::Null);

    let mut state_records = state_records_res.unwrap_or_default();
    state_records.sort_by(|a, b| {
        let a_id = str_field(&a.record, "agent_id");
        let b_id = str_field(&b.record, "agent_id");
        let a_tier = str_field(&a.record, "tier");
        let b_tier = str_field(&b.record, "tier");
        agent_sort_rank(a_id, a_tier).cmp(&agent_sort_rank(b_id, b_tier))
    });

    let available_agents: Vec<Value> = state_records
        .into_iter()
        .filter_map(|st| {
            let aid = str_field(&st.record, "agent_id").trim();
            if aid.is_empty() {
                return None;
            }
            let title = {
                let t = str_field(&st.record, "title").trim();
                if t.is_empty() {
                    aid
                } else {
                    t
                }
            };
            let tier = {
                let tr = str_field(&st.record, "tier").trim();
                if tr.is_empty() {
                    if matches!(aid, "CEO" | "CTO" | "COO") {
                        "executive"
                    } else {
                        "guardian"
                    }
                } else {
                    tr
                }
            };
            Some(json!({
                "agent_id": aid,
                "title": title,
                "tier": tier,
            }))
        })
        .collect();

    Ok(json!({
        "messages": messages,
        "active_plan": active_plan,
        "available_agents": available_agents,
    }))
}

fn select_roundtable_participants(
    requested: &[String],
    message: &str,
    agent_states: &[StoredRecord],
    project_register: &ProjectRegisterSignal,
) -> Result<Vec<String>, LastDbError> {
    let registered_ids: Vec<String> = agent_states
        .iter()
        .filter_map(|st| {
            let id = str_field(&st.record, "agent_id").trim();
            if id.is_empty() {
                None
            } else {
                Some(id.to_string())
            }
        })
        .collect();

    let non_empty_requested: Vec<&str> = requested
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if !non_empty_requested.is_empty() {
        let mut out: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for req_id in non_empty_requested {
            let resolved = if registered_ids.is_empty() {
                Some(req_id.to_string())
            } else {
                registered_ids
                    .iter()
                    .find(|cand| cand.eq_ignore_ascii_case(req_id))
                    .cloned()
            };
            if let Some(canonical) = resolved.filter(|c| seen.insert(c.to_ascii_lowercase())) {
                out.push(canonical);
            }
        }
        if out.is_empty() {
            return Err(bad_request_err(
                "invalid_participants",
                format!(
                    "None of the requested participants are registered. Available agents: {}",
                    registered_ids.join(", ")
                ),
            ));
        }
        out.truncate(6);
        return Ok(out);
    }

    let mut chosen: Vec<String> = Vec::new();
    let push_unique = |chosen: &mut Vec<String>, id: &str| {
        let canonical = if registered_ids.is_empty() {
            Some(id.to_string())
        } else {
            registered_ids
                .iter()
                .find(|c| c.eq_ignore_ascii_case(id))
                .cloned()
        };
        if let Some(c) = canonical.filter(|c| !chosen.iter().any(|x| x.eq_ignore_ascii_case(c))) {
            chosen.push(c);
        }
    };

    push_unique(&mut chosen, "CEO");
    push_unique(&mut chosen, "CTO");

    let msg_lower = message.to_ascii_lowercase();
    let keywords: Vec<String> = msg_lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '/' && c != '_')
        .map(|s| s.trim_matches(|c: char| c == '-' || c == '/' || c == '_'))
        .filter(|s| s.len() >= 3)
        .map(String::from)
        .collect();

    // Boost Guardians resolved directly from repo tokens or matching live project-register entries.
    let mut boosted_guardians: Vec<(String, i32)> = Vec::new();
    for kw in &keywords {
        if kw.contains('/') {
            let g = resolve_guardian_from_states(kw, "", Some(agent_states));
            boosted_guardians.push((g, 14));
        } else if is_self_domain(kw) {
            boosted_guardians.push(("LastCorpGuardian".to_string(), 10));
        }
    }
    if msg_lower.contains("war room")
        || msg_lower.contains("dashboard")
        || msg_lower.contains("autonomy")
        || msg_lower.contains("router")
    {
        boosted_guardians.push(("LastCorpGuardian".to_string(), 8));
    }

    for proj in &project_register.projects {
        let slug_l = proj.slug.to_ascii_lowercase();
        let name_l = proj.name.to_ascii_lowercase();
        let yard_l = proj.yard.to_ascii_lowercase();
        let proj_hit = (!slug_l.is_empty() && msg_lower.contains(&slug_l))
            || (!name_l.is_empty() && name_l.len() >= 4 && msg_lower.contains(&name_l))
            || (!yard_l.is_empty() && yard_l.len() >= 4 && msg_lower.contains(&yard_l))
            || proj.areas.iter().any(|area| {
                let al = area.to_ascii_lowercase();
                al.len() >= 4 && msg_lower.contains(&al)
            });
        if proj_hit {
            let link_repo = proj
                .links
                .iter()
                .find_map(|lnk| crate::registry_catalog::parse_github_repo_from_source(lnk))
                .unwrap_or_else(|| proj.slug.clone());
            let g = resolve_guardian_from_states(&link_repo, &proj.slug, Some(agent_states));
            boosted_guardians.push((g, 10));
        }
    }

    let mut guardian_scores: Vec<(i32, String)> = Vec::new();
    for st in agent_states {
        let aid = str_field(&st.record, "agent_id").trim();
        let tier = str_field(&st.record, "tier").trim();
        if aid.is_empty()
            || matches!(aid, "CEO" | "CTO" | "COO")
            || tier.eq_ignore_ascii_case("executive")
        {
            continue;
        }

        let mut score: i32 = 0;
        for (bg, pts) in &boosted_guardians {
            if bg.eq_ignore_ascii_case(aid) {
                score += *pts;
            }
        }

        let aid_lower = aid.to_ascii_lowercase();
        let stem = aid_lower.trim_end_matches("guardian");
        if !stem.is_empty() && stem.len() >= 3 && msg_lower.contains(stem) {
            score += 7;
        }
        if msg_lower.contains(&aid_lower) {
            score += 10;
        }

        for repo in parse_owned_repos(&st.record) {
            if repo.contains('*') {
                continue;
            }
            let repo_l = repo.to_ascii_lowercase();
            let short = repo_l.rsplit('/').next().unwrap_or(repo_l.as_str());
            if !repo_l.is_empty() && msg_lower.contains(&repo_l) {
                score += 12;
            } else if short.len() >= 3 && msg_lower.contains(short) {
                score += 8;
            }
        }

        let mission_l = str_field(&st.record, "mission").to_ascii_lowercase();
        let title_l = str_field(&st.record, "title").to_ascii_lowercase();
        for kw in &keywords {
            if kw.len() >= 4 && (mission_l.contains(kw) || title_l.contains(kw)) {
                score += 2;
            }
        }

        guardian_scores.push((score, aid.to_string()));
    }

    guardian_scores.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let matched: Vec<String> = guardian_scores
        .iter()
        .filter(|(sc, _)| *sc > 0)
        .take(2)
        .map(|(_, id)| id.clone())
        .collect();

    if !matched.is_empty() {
        for g in matched {
            push_unique(&mut chosen, &g);
        }
        // Ensure at least 3 participants total when only 1 executive + 1 guardian existed,
        // or add a complementary default guardian if only 3 and general ecosystem applies.
        if chosen.len() < 3 {
            push_unique(&mut chosen, "AppEcosystemGuardian");
            push_unique(&mut chosen, "LastDBGuardian");
        }
    } else {
        push_unique(&mut chosen, "AppEcosystemGuardian");
        push_unique(&mut chosen, "LastDBGuardian");
        if chosen.len() < 3 {
            for (_, gid) in &guardian_scores {
                push_unique(&mut chosen, gid);
                if chosen.len() >= 4 {
                    break;
                }
            }
        }
    }

    chosen.truncate(4);
    Ok(chosen)
}

fn build_compact_company_context(
    agent_states: &[StoredRecord],
    open_items: &[StoredRecord],
    project_register: &ProjectRegisterSignal,
) -> String {
    let mut roster_lines = Vec::new();
    for st in agent_states.iter().take(12) {
        let aid = str_field(&st.record, "agent_id");
        if aid.is_empty() {
            continue;
        }
        let title = str_field(&st.record, "title");
        let health = str_field(&st.record, "health_signal");
        let focus = truncate_chars(str_field(&st.record, "current_focus"), 110);
        let repos = parse_owned_repos(&st.record);
        let repo_note = if repos.is_empty() {
            "company-wide".to_string()
        } else {
            repos.join(", ")
        };
        roster_lines.push(format!(
            "- `{}` ({}, health `{}`): repos=[{}] · focus: {}",
            aid, title, health, repo_note, focus
        ));
    }

    let mut work_lines = Vec::new();
    for item in open_items.iter().take(10) {
        let id = crate::work_index::item_id(item);
        let status = str_field(&item.record, "work_status");
        let owner = str_field(&item.record, "owner_agent");
        let domain = str_field(&item.record, "domain");
        let title = truncate_chars(str_field(&item.record, "title"), 95);
        work_lines.push(format!(
            "- `{}` [{} · owner `{}` · domain `{}`]: {}",
            id, status, owner, domain, title
        ));
    }

    let mut project_lines = Vec::new();
    for proj in project_register.projects.iter().take(10) {
        let ns = if proj.north_star.is_empty() {
            String::new()
        } else {
            format!(" · north_star `{}`", proj.north_star)
        };
        project_lines.push(format!(
            "- `{}` ({}, status `{}`{}): {}",
            proj.slug,
            if proj.yard.is_empty() {
                "active"
            } else {
                &proj.yard
            },
            proj.status,
            ns,
            truncate_chars(&proj.public_text, 95)
        ));
    }

    format!(
        "### Active Agent Roster & Signals ({} total)\n{}\n\n\
         ### Open Work Items in Flight ({} total open)\n{}\n\n\
         ### Live Project Register ({} tracked)\n{}",
        agent_states.len(),
        if roster_lines.is_empty() {
            "- Roster initializing.".to_string()
        } else {
            roster_lines.join("\n")
        },
        open_items.len(),
        if work_lines.is_empty() {
            "- Zero open work items queued.".to_string()
        } else {
            work_lines.join("\n")
        },
        project_register.projects.len(),
        if project_lines.is_empty() {
            "- Project register probe empty or offline.".to_string()
        } else {
            project_lines.join("\n")
        }
    )
}

fn strip_internal_directives(raw: &str) -> String {
    raw.lines()
        .filter(|line| {
            let t = line.trim();
            !(t.starts_with("[[") && t.contains("]]"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn build_speaker_roundtable_prompt(
    speaker: &str,
    speaker_state: Option<&Value>,
    founder_message: &str,
    company_context: &str,
    prior_turns: &[(String, String)],
    participants: &[String],
) -> String {
    let title = speaker_state
        .map(|s| str_field(s, "title"))
        .filter(|s| !s.is_empty())
        .unwrap_or(speaker);
    let mission = speaker_state
        .map(|s| str_field(s, "mission"))
        .filter(|s| !s.is_empty())
        .unwrap_or("Drive concrete engineering execution and operational health.");
    let signal = speaker_state
        .map(|s| str_field(s, "last_signal_summary"))
        .filter(|s| !s.is_empty())
        .unwrap_or("Telemetry nominal.");
    let repos = speaker_state.map(parse_owned_repos).unwrap_or_default();

    let transcript_block = if prior_turns.is_empty() {
        "No colleague has spoken yet — you are opening this All-Hands War Room roundtable. Frame the highest-leverage priorities and execution sequence.".to_string()
    } else {
        prior_turns
            .iter()
            .map(|(who, text)| format!("**{}**:\n{}", who, text))
            .collect::<Vec<_>>()
            .join("\n\n")
    };

    let role_guidance = match speaker {
        "CEO" => "Focus on company prioritization, Domain Guardian ownership, sequencing, and clear deliverable outcomes.",
        "CTO" => "Focus on architectural invariants, the 4 GLOBAL contracts (App API v1 keyed/range reads, zero held copies of LastDB records, live operational Proof-by-Signal with zero unit/integration tests, CI-only core engine builds), and technical risks.",
        "COO" => "Focus on operational readiness, live app health, defect backlog impact, and measurable rollout verification.",
        _ => "Focus on your specific owned repositories, in-flight PRs/work items, concrete implementation steps, and exact live Proof-by-Signal commands.",
    };

    format!(
        "You are `{}` (`{}`) speaking live in The Last Corporation's **All-Hands War Room Roundtable**.\n\
         Roundtable panel: `{}`.\n\
         Your mission: {}\n\
         Your owned repositories: `{}`\n\
         Your latest live signal: {}\n\
         Role lens: {}\n\n\
         ROUNDTABLE RULES:\n\
         1. Speak in first-person character (`I ...`) directly to the Founder and your fellow panelists.\n\
         2. Keep your turn crisp and high-signal: **2–4 concise bullet points OR 1 tight paragraph** (at most 130 words).\n\
         3. Build on, sharpen, or challenge what previous speakers in the transcript just said — cite real repositories, active projects, or GLOBAL contracts rather than generic platitudes.\n\
         4. Never propose unit/integration test suites (retired by policy); always ground verification in live operational Proof-by-Signal.\n\
         5. Do NOT emit `[[...]]` bracket directives or speaker name headers.\n\n\
         LIVE COMPANY CONTEXT:\n{}\n\n\
         FOUNDER PROMPT:\n{}\n\n\
         ROUNDTABLE TRANSCRIPT SO FAR:\n{}\n\n\
         Now deliver `{}`'s roundtable turn:",
        speaker,
        title,
        participants.join(", "),
        mission,
        if repos.is_empty() {
            "company-wide".to_string()
        } else {
            repos.join(", ")
        },
        signal,
        role_guidance,
        company_context,
        founder_message,
        transcript_block,
        speaker
    )
}

fn deterministic_roundtable_turn(
    speaker: &str,
    speaker_state: Option<&Value>,
    founder_message: &str,
    open_items: &[StoredRecord],
    project_register: &ProjectRegisterSignal,
    prior_turns: &[(String, String)],
) -> String {
    let title = speaker_state
        .map(|s| str_field(s, "title"))
        .filter(|s| !s.is_empty())
        .unwrap_or(speaker);
    let focus = speaker_state
        .map(|s| str_field(s, "current_focus"))
        .filter(|s| !s.is_empty())
        .unwrap_or("active operational monitoring");
    let signal = speaker_state
        .map(|s| str_field(s, "last_signal_summary"))
        .filter(|s| !s.is_empty())
        .unwrap_or("live telemetry nominal");
    let owned_repos: Vec<String> = speaker_state
        .map(parse_owned_repos)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| !r.contains('*'))
        .collect();

    let my_open_count = open_items
        .iter()
        .filter(|w| str_field(&w.record, "owner_agent").eq_ignore_ascii_case(speaker))
        .count();

    let prior_ref = prior_turns
        .last()
        .map(|(prev_speaker, _)| format!("Building on `{}`'s point, ", prev_speaker))
        .unwrap_or_default();

    let target_repo = owned_repos.first().cloned().unwrap_or_else(self_repo);

    match speaker {
        "CEO" => {
            let proj_note = project_register
                .projects
                .first()
                .map(|p| format!(" (aligning with tracked project `{}` [`{}`])", p.slug, p.status))
                .unwrap_or_default();
            format!(
                "- {}I recommend breaking *\"{}\"* into concrete, Guardian-owned deliverables{} while keeping our `{}` currently open company initiatives unblocked.\n\
                 - Current executive posture: {} — `{}`.\n\
                 - Once the panel weighs in on contract boundaries and repository scope, I will synthesize a 2–4 task Action Plan ready for one-click dispatch.",
                prior_ref,
                truncate_chars(founder_message, 90),
                proj_note,
                open_items.len(),
                focus,
                signal
            )
        }
        "CTO" => format!(
            "- {}From an architectural governance standpoint, every task we dispatch for *\"{}\"* must honor our 4 GLOBAL contracts: batched keyed/range App API v1 reads (`read_keys` / `read_range`), zero in-process record copies, and explicit live operational Proof-by-Signal.\n\
             - Current socket & contract audit signal: `{}`.\n\
             - I will gate each proposed `WorkItem` on a concrete live CLI, HTTP endpoint, or CI verification signal before isolated worktree execution begins.",
            prior_ref,
            truncate_chars(founder_message, 80),
            signal
        ),
        _ => format!(
            "- {}Speaking as **{}**, I own `{}` (`{}` active item(s) currently in flight; latest signal: `{}`).\n\
             - For *\"{}\"*, I can execute an isolated worktree change in `{}` with zero cross-repo hardcoding and clean Stage 4 read-gate compliance.\n\
             - Recommended Proof-by-Signal: verify live build/lint health and endpoint/CLI behavior directly against `{}` before arming auto-merge.",
            prior_ref,
            title,
            target_repo,
            my_open_count,
            truncate_chars(signal, 110),
            truncate_chars(founder_message, 75),
            target_repo,
            target_repo
        ),
    }
}

fn default_domain_for_guardian(guardian_id: &str, agent_states: &[StoredRecord]) -> String {
    if guardian_id.eq_ignore_ascii_case("LastCorpGuardian") {
        return self_repo();
    }
    if let Some(st) = agent_states
        .iter()
        .find(|s| str_field(&s.record, "agent_id").eq_ignore_ascii_case(guardian_id))
    {
        for repo in parse_owned_repos(&st.record) {
            if !repo.contains('*')
                && repo.contains('/')
                && !is_retired_or_paused_repo_or_component(&repo, "")
            {
                return repo;
            }
        }
    }
    let active = discover_active_repo_list();
    for repo in &active {
        let resolved = resolve_guardian_from_states(repo, "", Some(agent_states));
        if resolved.eq_ignore_ascii_case(guardian_id) {
            return repo.clone();
        }
    }
    self_repo()
}

fn default_signal_for_domain(domain: &str) -> String {
    let slug = domain
        .rsplit('/')
        .next()
        .unwrap_or(domain)
        .to_ascii_lowercase();
    if slug == "lastdb" {
        format!(
            "GitHub Actions ci-required green on {} PR and live lastdb status socket check",
            domain
        )
    } else if is_self_domain(domain) {
        format!(
            "scripts/ci.sh passes cleanly and live HTTP /api/overview + /api/war-room respond 200 OK in {}",
            domain
        )
    } else {
        format!(
            "Required GitHub Actions CI checks pass and live operational probe succeeds for {}",
            domain
        )
    }
}

fn sanitize_banned_test_terms(raw: &str) -> String {
    let replacements = [
        ("cargo test", "cargo clippy --locked --bins -- -D warnings"),
        ("npm test", "live operational verification"),
        ("pytest", "live CLI verification"),
        ("vitest", "node --check syntax verification"),
        ("jest ", "syntax check "),
        ("unit tests", "live operational signals"),
        ("unit test", "live operational signal"),
        ("integration tests", "live end-to-end signal checks"),
        ("integration test", "live end-to-end signal check"),
        ("test suite", "operational signal check"),
        ("test coverage", "operational signal verification"),
    ];
    let mut out = raw.to_string();
    for (bad, good) in replacements {
        let lower = out.to_ascii_lowercase();
        if lower.contains(bad) {
            // Case-insensitive span replacement preserving surrounding text.
            let mut rebuilt = String::with_capacity(out.len());
            let mut cursor = 0usize;
            while let Some(rel_idx) = out[cursor..].to_ascii_lowercase().find(bad) {
                let abs_idx = cursor + rel_idx;
                rebuilt.push_str(&out[cursor..abs_idx]);
                rebuilt.push_str(good);
                cursor = abs_idx + bad.len();
            }
            rebuilt.push_str(&out[cursor..]);
            out = rebuilt;
        }
    }
    out
}

fn extract_json_tasks(raw: &str) -> Vec<RawLlmPlanTask> {
    let trimmed = raw.trim();
    let stripped = if let Some(start_fence) = trimmed.find("```") {
        let after_ticks = &trimmed[start_fence + 3..];
        let after_lang = after_ticks
            .strip_prefix("json")
            .or_else(|| after_ticks.strip_prefix("JSON"))
            .unwrap_or(after_ticks)
            .trim_start();
        if let Some(end_fence) = after_lang.find("```") {
            after_lang[..end_fence].trim()
        } else {
            after_lang.trim()
        }
    } else {
        trimmed
    };

    let parse_slice = |s: &str| -> Option<Vec<RawLlmPlanTask>> {
        serde_json::from_str::<RawLlmPlanEnvelope>(s)
            .ok()
            .map(|e| e.tasks)
            .filter(|t| !t.is_empty())
            .or_else(|| {
                serde_json::from_str::<Vec<RawLlmPlanTask>>(s)
                    .ok()
                    .filter(|t| !t.is_empty())
            })
    };

    if let Some(tasks) = parse_slice(stripped) {
        return tasks;
    }
    if let Some(tasks) = stripped
        .find('{')
        .zip(stripped.rfind('}'))
        .filter(|(s, e)| e > s)
        .and_then(|(s, e)| parse_slice(&stripped[s..=e]))
    {
        return tasks;
    }
    if let Some(tasks) = stripped
        .find('[')
        .zip(stripped.rfind(']'))
        .filter(|(s, e)| e > s)
        .and_then(|(s, e)| parse_slice(&stripped[s..=e]))
    {
        return tasks;
    }
    Vec::new()
}

fn normalize_and_validate_tasks(
    raw_tasks: Vec<RawLlmPlanTask>,
    agent_states: &[StoredRecord],
) -> Vec<WarRoomPlanTask> {
    let registered_guardians: Vec<String> = agent_states
        .iter()
        .filter_map(|st| {
            let aid = str_field(&st.record, "agent_id").trim();
            let tier = str_field(&st.record, "tier").trim();
            if aid.is_empty()
                || matches!(aid, "CEO" | "CTO" | "COO")
                || tier.eq_ignore_ascii_case("executive")
            {
                None
            } else {
                Some(aid.to_string())
            }
        })
        .collect();

    let mut out = Vec::new();
    let mut seen_titles = HashSet::new();

    for raw in raw_tasks {
        let clean_title = sanitize_banned_test_terms(raw.title.trim());
        if clean_title.len() < 4 {
            continue;
        }
        let title_key = clean_title.to_ascii_lowercase();
        if !seen_titles.insert(title_key) {
            continue;
        }

        // Normalize domain to an active repository where possible.
        let candidate_domain = raw.domain.trim();
        let mut domain = normalize_repo_ref(candidate_domain)
            .filter(|r| !is_retired_or_paused_repo_or_component(r, ""))
            .unwrap_or_default();

        // Resolve accountable Domain Guardian (never assign execution tasks to CEO/CTO/COO).
        let req_owner = raw.owner_agent.trim();
        let owner_agent = registered_guardians
            .iter()
            .find(|g| g.eq_ignore_ascii_case(req_owner))
            .cloned()
            .unwrap_or_else(|| {
                if !domain.is_empty() {
                    resolve_guardian_from_states(&domain, "", Some(agent_states))
                } else {
                    resolve_guardian_from_states(candidate_domain, &clean_title, Some(agent_states))
                }
            });

        if domain.is_empty() {
            domain = default_domain_for_guardian(&owner_agent, agent_states);
        }

        let work_kind = match raw.work_kind.trim().to_ascii_lowercase().as_str() {
            "feature" | "papercut" | "ops" | "audit" | "refactor" => {
                raw.work_kind.trim().to_ascii_lowercase()
            }
            _ => "feature".to_string(),
        };

        let mut summary = sanitize_banned_test_terms(raw.summary.trim());
        if summary.is_empty() {
            summary = format!(
                "War Room roundtable deliverable owned by `{}` in `{}`: {}",
                owner_agent, domain, clean_title
            );
        }

        let mut validation_signal = sanitize_banned_test_terms(raw.validation_signal.trim());
        if validation_signal.len() < 8 {
            validation_signal = default_signal_for_domain(&domain);
        }

        // Verify task passes CTO deterministic contract check; repair signal if needed.
        let (ok, _) = evaluate_cto_contracts(&clean_title, &summary, &validation_signal, &domain);
        if !ok {
            validation_signal = default_signal_for_domain(&domain);
        }
        let (ok_after, _) =
            evaluate_cto_contracts(&clean_title, &summary, &validation_signal, &domain);
        if !ok_after {
            continue;
        }

        out.push(WarRoomPlanTask {
            idx: out.len(),
            title: clean_title,
            owner_agent,
            domain,
            work_kind,
            validation_signal,
            summary,
            dispatched_work_id: None,
        });

        if out.len() >= 4 {
            break;
        }
    }

    out
}

fn deterministic_action_plan_tasks(
    founder_message: &str,
    participants: &[String],
    agent_states: &[StoredRecord],
    project_register: &ProjectRegisterSignal,
) -> Vec<WarRoomPlanTask> {
    let mut guardians: Vec<String> = participants
        .iter()
        .filter(|p| !matches!(p.as_str(), "CEO" | "CTO" | "COO"))
        .cloned()
        .collect();

    if guardians.is_empty() {
        let inferred = resolve_guardian_from_states(founder_message, "", Some(agent_states));
        guardians.push(inferred);
    }
    if guardians.len() < 2 {
        let fallback_g = if guardians
            .iter()
            .any(|g| g.eq_ignore_ascii_case("LastCorpGuardian"))
        {
            "AppEcosystemGuardian".to_string()
        } else {
            "LastCorpGuardian".to_string()
        };
        if !guardians
            .iter()
            .any(|g| g.eq_ignore_ascii_case(&fallback_g))
        {
            guardians.push(fallback_g);
        }
    }

    let topic_brief = sanitize_banned_test_terms(&truncate_chars(founder_message.trim(), 76));
    let project_context = project_register
        .projects
        .first()
        .map(|p| format!(" (aligned with active project `{}`)", p.slug))
        .unwrap_or_default();

    let mut tasks = Vec::new();
    for (idx, guardian) in guardians.into_iter().take(3).enumerate() {
        let domain = default_domain_for_guardian(&guardian, agent_states);
        let title = if idx == 0 {
            format!("Deliver War Room priority in {}: {}", domain, topic_brief)
        } else {
            format!(
                "Verify cross-domain integration & live signals in {} for: {}",
                domain,
                truncate_chars(&topic_brief, 56)
            )
        };
        let summary = format!(
            "Synthesized from All-Hands War Room roundtable{}: execute concrete changes in `{}` under `{}` adhering to App API v1 batched keyed/range reads and Proof-by-Signal governance. Founder directive: {}",
            project_context,
            domain,
            guardian,
            sanitize_banned_test_terms(&truncate_chars(founder_message.trim(), 180))
        );
        let validation_signal = default_signal_for_domain(&domain);

        tasks.push(WarRoomPlanTask {
            idx,
            title,
            owner_agent: guardian,
            domain,
            work_kind: "feature".to_string(),
            validation_signal,
            summary,
            dispatched_work_id: None,
        });
    }

    tasks
}

async fn synthesize_war_room_action_plan(
    sup: &CompanySupervisor,
    founder_message: &str,
    participants: &[String],
    transcript: &[(String, String)],
    agent_states: &[StoredRecord],
    project_register: &ProjectRegisterSignal,
) -> WarRoomActionPlan {
    let mut guardian_domains = Vec::new();
    for st in agent_states {
        let aid = str_field(&st.record, "agent_id").trim();
        let tier = str_field(&st.record, "tier").trim();
        if aid.is_empty()
            || matches!(aid, "CEO" | "CTO" | "COO")
            || tier.eq_ignore_ascii_case("executive")
        {
            continue;
        }
        let dom = default_domain_for_guardian(aid, agent_states);
        guardian_domains.push(format!("- `{}` -> default repo/domain `{}`", aid, dom));
    }

    let transcript_text = transcript
        .iter()
        .map(|(who, text)| format!("[{}]:\n{}", who, text))
        .collect::<Vec<_>>()
        .join("\n\n");

    let synth_prompt = format!(
        "You are `CEO` of The Last Corporation concluding an **All-Hands War Room Roundtable**.\n\
         Synthesize the team's discussion into a concrete **2 to 4 task Action Plan** ready for immediate execution by Domain Guardians.\n\n\
         STRICT GOVERNANCE RULES:\n\
         1. Return **ONLY valid JSON** matching `{{\"tasks\": [ ... ]}}` with 2 to 4 tasks (no markdown prose outside JSON).\n\
         2. Every `owner_agent` MUST be a Domain Guardian (never `CEO`, `CTO`, or `COO`).\n\
         3. Every `domain` MUST be a concrete active `<owner>/<repo>` from the Guardian directory below (never retired/paused targets).\n\
         4. `work_kind` must be one of `\"feature\"`, `\"papercut\"`, `\"ops\"`, or `\"audit\"`.\n\
         5. `validation_signal` MUST be a concrete live operational Proof-by-Signal (CLI probe, HTTP endpoint check, or GitHub Actions CI check) — NEVER unit/integration test suites.\n\n\
         AVAILABLE DOMAIN GUARDIANS & DEFAULT REPOSITORIES:\n{}\n\n\
         FOUNDER PROMPT:\n{}\n\n\
         ROUNDTABLE TRANSCRIPT:\n{}\n\n\
         Output JSON now (`{{\"tasks\": [{{\"title\": \"...\", \"owner_agent\": \"...\", \"domain\": \"...\", \"work_kind\": \"feature\", \"validation_signal\": \"...\", \"summary\": \"...\"}}]}}`):",
        if guardian_domains.is_empty() {
            format!("- `LastCorpGuardian` -> `{}`", self_repo())
        } else {
            guardian_domains.join("\n")
        },
        founder_message,
        transcript_text
    );

    let mut tasks = match sup
        .router
        .dispatch("CEO", "fast", &synth_prompt, 45_000)
        .await
    {
        Ok(route_res) => {
            let raw_tasks = extract_json_tasks(&route_res.reply);
            normalize_and_validate_tasks(raw_tasks, agent_states)
        }
        Err(_) => Vec::new(),
    };

    if tasks.len() < 2 {
        let fallback = deterministic_action_plan_tasks(
            founder_message,
            participants,
            agent_states,
            project_register,
        );
        for fb in fallback {
            if tasks.len() >= 4 {
                break;
            }
            if !tasks
                .iter()
                .any(|t| t.title.eq_ignore_ascii_case(&fb.title))
            {
                let mut next = fb;
                next.idx = tasks.len();
                tasks.push(next);
            }
        }
    }

    for (i, t) in tasks.iter_mut().enumerate() {
        t.idx = i;
    }

    let short = &Uuid::new_v4().to_string()[..6];
    let plan_id = format!("wr-plan-{}-{}", now_epoch_ms(), short);

    WarRoomActionPlan {
        plan_id,
        topic: truncate_chars(founder_message.trim(), 200),
        participants: participants.to_vec(),
        created_at: now_rfc3339(),
        approved: false,
        approved_at: None,
        dispatched_work_ids: Vec::new(),
        tasks,
    }
}

pub async fn run_war_room_discuss(
    sup: &CompanySupervisor,
    req: WarRoomDiscussReq,
) -> Result<Value, LastDbError> {
    let msg = req.message.trim();
    if msg.is_empty() {
        return Err(bad_request_err(
            "empty_message",
            "War Room discussion message cannot be empty",
        ));
    }

    let (agent_states_res, open_items_res, project_register) = tokio::join!(
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
        crate::work_index::open_items(&sup.db),
        probe_project_register(),
    );
    let agent_states = agent_states_res?;
    let open_items = open_items_res.unwrap_or_default();

    let participants =
        select_roundtable_participants(&req.participants, msg, &agent_states, &project_register)?;

    sup.post_message(
        WAR_ROOM_INBOX,
        WAR_ROOM_THREAD,
        "FOUNDER",
        "ALL_HANDS",
        "war_room_prompt",
        "All-Hands Roundtable",
        msg,
        "processed",
        "",
    )
    .await?;

    let company_context =
        build_compact_company_context(&agent_states, &open_items, &project_register);

    let mut prior_turns: Vec<(String, String)> = Vec::with_capacity(participants.len());
    let mut replies: Vec<Value> = Vec::with_capacity(participants.len());

    for speaker in &participants {
        let speaker_state = agent_states
            .iter()
            .find(|st| str_field(&st.record, "agent_id").eq_ignore_ascii_case(speaker))
            .map(|st| &st.record);

        let speaker_prompt = build_speaker_roundtable_prompt(
            speaker,
            speaker_state,
            msg,
            &company_context,
            &prior_turns,
            &participants,
        );

        let reply_text = match sup
            .router
            .dispatch(speaker, "fast", &speaker_prompt, 45_000)
            .await
        {
            Ok(route_res) => {
                let cleaned = strip_internal_directives(&route_res.reply);
                if cleaned.is_empty() {
                    deterministic_roundtable_turn(
                        speaker,
                        speaker_state,
                        msg,
                        &open_items,
                        &project_register,
                        &prior_turns,
                    )
                } else {
                    cleaned
                }
            }
            Err(_) => deterministic_roundtable_turn(
                speaker,
                speaker_state,
                msg,
                &open_items,
                &project_register,
                &prior_turns,
            ),
        };

        let turn_msg_id = sup
            .post_message(
                WAR_ROOM_INBOX,
                WAR_ROOM_THREAD,
                speaker,
                "ALL_HANDS",
                "war_room_turn",
                &format!("{} Roundtable Turn", speaker),
                &reply_text,
                "processed",
                "",
            )
            .await?;

        prior_turns.push((speaker.clone(), reply_text.clone()));
        replies.push(json!({
            "agent_id": speaker,
            "msg_id": turn_msg_id,
            "reply": reply_text,
        }));
    }

    let plan = synthesize_war_room_action_plan(
        sup,
        msg,
        &participants,
        &prior_turns,
        &agent_states,
        &project_register,
    )
    .await;

    let plan_pretty = serde_json::to_string_pretty(&plan)
        .map_err(|e| internal_err("plan_serialize_failed", e))?;

    sup.upsert_doc(
        WAR_ROOM_PLAN_OWNER,
        WAR_ROOM_PLAN_SLUG,
        WAR_ROOM_PLAN_TITLE,
        "config",
        &plan_pretty,
        "CEO",
    )
    .await?;

    let plan_val = serde_json::to_value(&plan).map_err(|e| internal_err("plan_value_failed", e))?;

    sup.log_ledger(
        "CEO",
        "WAR_ROOM_ROUNDTABLE",
        &plan.plan_id,
        "ok",
        &format!(
            "Completed All-Hands War Room roundtable ({}) -> proposed {} action task(s) for '{}'",
            participants.join(", "),
            plan.tasks.len(),
            truncate_chars(msg, 64)
        ),
        json!({
            "plan_id": plan.plan_id,
            "participants": participants,
            "task_count": plan.tasks.len(),
            "topic": plan.topic,
        }),
    )
    .await?;

    Ok(json!({
        "ok": true,
        "participants": participants,
        "replies": replies,
        "active_plan": plan_val,
    }))
}

pub async fn approve_war_room_plan(
    sup: &CompanySupervisor,
    req: WarRoomApproveReq,
) -> Result<Value, LastDbError> {
    let docs = sup
        .db
        .read_keys(&[(
            SCHEMA_AGENT_DOC,
            WAR_ROOM_PLAN_OWNER,
            Some(WAR_ROOM_PLAN_SLUG),
        )])
        .await?;

    let Some(plan_doc) = docs.into_iter().next().flatten() else {
        return Err(not_found_err(
            "war_room_plan_not_found",
            "No proposed War Room Action Plan exists yet; start a roundtable discussion first",
        ));
    };

    let body = str_field(&plan_doc.record, "body_markdown");
    let mut plan: WarRoomActionPlan =
        serde_json::from_str(body).map_err(|e| internal_err("invalid_war_room_plan_json", e))?;

    if let Some(expected_id) = req
        .plan_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != plan.plan_id)
    {
        return Err(conflict_err(
            "war_room_plan_mismatch",
            format!(
                "Requested plan_id '{}' does not match active plan '{}'",
                expected_id, plan.plan_id
            ),
        ));
    }

    if req.task_indices.as_ref().is_some_and(Vec::is_empty) {
        return Err(bad_request_err(
            "empty_task_indices",
            "Select at least one Action Plan task to approve and dispatch",
        ));
    }

    let selected_positions: Vec<usize> = plan
        .tasks
        .iter()
        .enumerate()
        .filter(|(pos, task)| match &req.task_indices {
            None => task.dispatched_work_id.is_none(),
            Some(indices) => {
                (indices.contains(pos) || indices.contains(&task.idx))
                    && task.dispatched_work_id.is_none()
            }
        })
        .map(|(pos, _)| pos)
        .collect();

    if selected_positions.is_empty() {
        if plan.approved && !plan.dispatched_work_ids.is_empty() {
            let existing_ids = plan.dispatched_work_ids.clone();
            let plan_val =
                serde_json::to_value(&plan).map_err(|e| internal_err("plan_value_failed", e))?;
            return Ok(json!({
                "ok": true,
                "dispatched_count": 0,
                "work_item_ids": existing_ids,
                "active_plan": plan_val,
            }));
        }
        return Err(bad_request_err(
            "no_matching_tasks",
            "No undispatched tasks matched the requested task_indices",
        ));
    }

    let mut ids: Vec<String> = Vec::with_capacity(selected_positions.len());
    let mut summary_lines: Vec<String> = Vec::with_capacity(selected_positions.len());

    for pos in selected_positions {
        let task_snapshot = plan.tasks[pos].clone();
        let created = sup
            .create_work_item(NewWorkRequest {
                title: task_snapshot.title.clone(),
                work_kind: if task_snapshot.work_kind.trim().is_empty() {
                    "feature".to_string()
                } else {
                    task_snapshot.work_kind.clone()
                },
                domain: task_snapshot.domain.clone(),
                summary: task_snapshot.summary.clone(),
                validation_signal: task_snapshot.validation_signal.clone(),
                requested_by: "FOUNDER".to_string(),
                owner_agent: if task_snapshot.owner_agent.trim().is_empty() {
                    None
                } else {
                    Some(task_snapshot.owner_agent.clone())
                },
                auto_execute: true,
            })
            .await?;

        let wi_id = str_field(&created, "item_id").to_string();
        let assigned_owner = {
            let o = str_field(&created, "owner_agent");
            if o.is_empty() {
                task_snapshot.owner_agent.as_str()
            } else {
                o
            }
        };

        plan.tasks[pos].dispatched_work_id = Some(wi_id.clone());
        if !plan.dispatched_work_ids.contains(&wi_id) {
            plan.dispatched_work_ids.push(wi_id.clone());
        }
        summary_lines.push(format!(
            "- **`{}`** → `{}` (`{}`): {}",
            wi_id, assigned_owner, task_snapshot.domain, task_snapshot.title
        ));
        ids.push(wi_id);
    }

    plan.approved = true;
    plan.approved_at = Some(now_rfc3339());

    let updated_pretty = serde_json::to_string_pretty(&plan)
        .map_err(|e| internal_err("plan_serialize_failed", e))?;

    sup.upsert_doc(
        WAR_ROOM_PLAN_OWNER,
        WAR_ROOM_PLAN_SLUG,
        WAR_ROOM_PLAN_TITLE,
        "config",
        &updated_pretty,
        "CEO",
    )
    .await?;

    let confirm_body = format!(
        "Founder approved War Room Action Plan **`{}`** — dispatched **{}** governed `WorkItem`(s) into CTO contract verification & autonomous worktree execution:\n{}",
        plan.plan_id,
        ids.len(),
        summary_lines.join("\n")
    );

    sup.post_message(
        WAR_ROOM_INBOX,
        WAR_ROOM_THREAD,
        "CEO",
        "ALL_HANDS",
        "war_room_dispatch",
        "War Room Action Plan Dispatched",
        &confirm_body,
        "processed",
        ids.first().map(String::as_str).unwrap_or(""),
    )
    .await?;

    sup.log_ledger(
        "FOUNDER",
        "WAR_ROOM_PLAN_APPROVED",
        &plan.plan_id,
        "approved",
        &format!(
            "Approved War Room Action Plan '{}' -> dispatched {} WorkItem(s): {}",
            plan.plan_id,
            ids.len(),
            ids.join(", ")
        ),
        json!({
            "plan_id": plan.plan_id,
            "work_item_ids": ids,
        }),
    )
    .await?;

    let updated_plan =
        serde_json::to_value(&plan).map_err(|e| internal_err("plan_value_failed", e))?;

    Ok(json!({
        "ok": true,
        "dispatched_count": ids.len(),
        "work_item_ids": ids,
        "active_plan": updated_plan,
    }))
}
