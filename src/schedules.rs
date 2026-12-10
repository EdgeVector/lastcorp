use crate::autonomy::{read_autonomy_state, update_autonomy_state, AutonomyUpdateReq};
use crate::company::{CompanySupervisor, NewWorkRequest};
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::probes::{probe_lastdb_apps, probe_lastdb_node, probe_papercuts};
use crate::schemas::{
    SCHEMA_ACTION_LEDGER, SCHEMA_AGENT_DOC, SCHEMA_AGENT_STATE, SCHEMA_WORKER_RUN, SCHEMA_WORK_ITEM,
};
use crate::time_util::{now_epoch_secs, now_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const SELF_LOOPS_DOC_SLUG: &str = "self-loops";
pub const LOOP_JOURNAL_DOC_SLUG: &str = "loop-journal";
pub const MIN_LOOP_INTERVAL_SECS: u64 = 60;
pub const MAX_LOOP_INTERVAL_SECS: u64 = 30 * 24 * 60 * 60;
const MAX_LOOPS_PER_AGENT: usize = 12;
const MAX_JOURNAL_ENTRIES: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfWakeupLoop {
    pub loop_id: String,
    /// `"recurring"` or `"once"`
    pub mode: String,
    pub interval_secs: u64,
    pub cadence_label: String,
    pub next_wake_epoch: u64,
    pub self_prompt: String,
    pub enabled: bool,
    pub created_by: String,
    pub created_at: String,
    #[serde(default)]
    pub last_run_at: Option<String>,
    #[serde(default)]
    pub last_route: Option<String>,
    #[serde(default)]
    pub last_summary: Option<String>,
    #[serde(default)]
    pub run_count: u64,
}

#[derive(Debug, Clone)]
pub enum AgentDirective {
    UpsertLoop {
        loop_id: String,
        mode: String,
        interval_secs: u64,
        cadence_label: String,
        self_prompt: String,
    },
    CancelLoop {
        loop_id: String,
    },
    SetAutonomy {
        enabled: bool,
    },
    TuneAutonomy {
        autonomy_enabled: Option<bool>,
        recursive_self_improve: Option<bool>,
        auto_dispatch_workers: Option<bool>,
        auto_triage_papercuts: Option<bool>,
        auto_review_prs: Option<bool>,
        self_improve_interval_mins: Option<u32>,
        daily_llm_cap: Option<u32>,
        reason: String,
    },
    RetireWork {
        pattern: String,
        reason: String,
    },
    ClosePapercut {
        slug: String,
        fixed_by: String,
        evidence: String,
    },
    VerifyPapercut {
        slug: String,
        verified_by: String,
        evidence: String,
    },
    SetProjectStatus {
        slug: String,
        status: String,
        reason: String,
    },
    EditProject {
        slug: String,
        owner: Option<String>,
        north_star: Option<String>,
    },
    RetryWork {
        target: String,
    },
    DispatchWork {
        domain: String,
        owner: Option<String>,
        title: String,
        signal: String,
        summary: String,
        work_kind: String,
    },
    HireAgent {
        agent_id: String,
        title: String,
        domain: String,
        repos: Vec<String>,
        mission: String,
        cadence_secs: u64,
        loop_id: Option<String>,
        loop_interval_secs: Option<u64>,
        loop_cadence_label: Option<String>,
        loop_prompt: Option<String>,
    },
    AssignLoop {
        target_agent: String,
        loop_id: String,
        mode: String,
        interval_secs: u64,
        cadence_label: String,
        self_prompt: String,
    },
    NotifyFounder {
        message: String,
    },
    UpsertNorthStar {
        id: String,
        title: String,
        target_domain: String,
        owner_agent: String,
        target_metric: String,
        enabled: bool,
    },
    ChainStep(crate::rollout_chains::ChainStepSpec),
}

pub fn sanitize_loop_slug(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join("-");
    if cleaned.is_empty() {
        "self-check".to_string()
    } else {
        cleaned
    }
}

/// Parses human cadence strings such as `"5m"`, `"15m"`, `"1h"`, `"6h"`, `"24h"`, `"1d"`, `"7d"`,
/// `"hourly"`, `"daily"`, `"weekly"`, or raw seconds (`>= 60`).
pub fn parse_duration_secs(raw: &str) -> Option<(u64, String)> {
    let s = raw
        .trim()
        .to_ascii_lowercase()
        .trim_start_matches("every ")
        .trim_start_matches("in ")
        .trim()
        .to_string();
    if s.is_empty() {
        return None;
    }
    match s.as_str() {
        "minute" | "minutely" | "1m" | "1min" => return Some((60, "1m".to_string())),
        "hour" | "hourly" | "1h" | "1hr" => return Some((3600, "1h".to_string())),
        "day" | "daily" | "1d" | "24h" => return Some((86_400, "24h".to_string())),
        "week" | "weekly" | "7d" | "1w" => return Some((7 * 86_400, "7d".to_string())),
        _ => {}
    }

    let mut digits = String::new();
    let mut unit = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() && unit.is_empty() {
            digits.push(ch);
        } else if !ch.is_whitespace() {
            unit.push(ch);
        }
    }
    let n = digits.parse::<u64>().ok()?;
    if n == 0 {
        return None;
    }
    let (secs, suffix) = match unit.as_str() {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => (n, "s"),
        "m" | "min" | "mins" | "minute" | "minutes" => (n.saturating_mul(60), "m"),
        "h" | "hr" | "hrs" | "hour" | "hours" => (n.saturating_mul(3600), "h"),
        "d" | "day" | "days" => (n.saturating_mul(86_400), "d"),
        "w" | "wk" | "wks" | "week" | "weeks" => (n.saturating_mul(7 * 86_400), "w"),
        _ => return None,
    };
    let clamped = secs.clamp(MIN_LOOP_INTERVAL_SECS, MAX_LOOP_INTERVAL_SECS);
    let label = if clamped != secs {
        format_duration_compact(clamped)
    } else if suffix == "s" && clamped.is_multiple_of(3600) {
        format!("{}h", clamped / 3600)
    } else if suffix == "s" && clamped.is_multiple_of(60) {
        format!("{}m", clamped / 60)
    } else {
        format!("{}{}", n, suffix)
    };
    Some((clamped, label))
}

pub fn format_duration_compact(secs: u64) -> String {
    if secs >= 86_400 && secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{}s", secs)
    }
}

pub fn parse_loops_json(raw_body: Option<&str>) -> Vec<SelfWakeupLoop> {
    let Some(txt) = raw_body.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<SelfWakeupLoop>>(txt).unwrap_or_default()
}

pub fn extract_loops_from_docs(docs: &[StoredRecord]) -> Vec<SelfWakeupLoop> {
    for d in docs {
        if d.record.get("doc_slug").and_then(Value::as_str) == Some(SELF_LOOPS_DOC_SLUG) {
            return parse_loops_json(d.record.get("body_markdown").and_then(Value::as_str));
        }
    }
    Vec::new()
}

pub async fn read_agent_loops(db: &LastDbClient, agent_id: &str) -> Vec<SelfWakeupLoop> {
    let keys = [(SCHEMA_AGENT_DOC, agent_id, Some(SELF_LOOPS_DOC_SLUG))];
    let Ok(mut res) = db.read_keys(&keys).await else {
        return Vec::new();
    };
    let doc = res.pop().flatten();
    parse_loops_json(
        doc.as_ref()
            .and_then(|d| d.record.get("body_markdown"))
            .and_then(Value::as_str),
    )
}

pub async fn read_many_agent_loops(
    db: &LastDbClient,
    agent_ids: &[String],
) -> HashMap<String, Vec<SelfWakeupLoop>> {
    let keys: Vec<(&str, &str, Option<&str>)> = agent_ids
        .iter()
        .map(|id| (SCHEMA_AGENT_DOC, id.as_str(), Some(SELF_LOOPS_DOC_SLUG)))
        .collect();
    let mut out = HashMap::new();
    let Ok(rows) = db.read_keys(&keys).await else {
        return out;
    };
    for (aid, rec_opt) in agent_ids.iter().zip(rows) {
        let loops = parse_loops_json(
            rec_opt
                .as_ref()
                .and_then(|d| d.record.get("body_markdown"))
                .and_then(Value::as_str),
        );
        out.insert(aid.clone(), loops);
    }
    out
}

pub async fn save_agent_loops(
    db: &LastDbClient,
    agent_id: &str,
    loops: &[SelfWakeupLoop],
    updated_by: &str,
) -> Result<(), LastDbError> {
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_STATE, agent_id, None),
            (crate::schemas::SCHEMA_AGENT_REGISTRY, agent_id, None),
        ])
        .await?;
    if rows
        .iter()
        .flatten()
        .any(|row| crate::agent_tools::is_managed_agent(&row.record))
    {
        return Err(LastDbError {
            status: 409,
            code: "agent_runtime_owned".to_string(),
            message: "managed agents use runtime waits rather than legacy self-loops".to_string(),
            index: None,
            reason: None,
        });
    }
    let now = now_rfc3339();
    let body = serde_json::to_string_pretty(loops).unwrap_or_else(|_| "[]".to_string());
    db.upsert_with(
        SCHEMA_AGENT_DOC,
        agent_id,
        Some(SELF_LOOPS_DOC_SLUG),
        |_| {
            json!({
                "owner_id": agent_id,
                "doc_slug": SELF_LOOPS_DOC_SLUG,
                "title": format!("{} — Self-Wakeups & Recurring Loops", agent_id),
                "doc_kind": "schedule",
                "body_markdown": body,
                "updated_by_agent": updated_by,
                "updated_at": now,
            })
        },
    )
    .await?;
    Ok(())
}

pub async fn upsert_agent_loop(
    sup: &CompanySupervisor,
    agent_id: &str,
    loop_id_raw: &str,
    mode: &str,
    interval_secs: u64,
    cadence_label: &str,
    self_prompt: &str,
    actor: &str,
) -> Result<SelfWakeupLoop, LastDbError> {
    let loop_id = sanitize_loop_slug(loop_id_raw);
    let clamped_secs = interval_secs.clamp(MIN_LOOP_INTERVAL_SECS, MAX_LOOP_INTERVAL_SECS);
    let norm_mode = if mode.eq_ignore_ascii_case("once") {
        "once".to_string()
    } else {
        "recurring".to_string()
    };
    let clean_label = if cadence_label.trim().is_empty() {
        format_duration_compact(clamped_secs)
    } else {
        cadence_label.trim().to_string()
    };
    let now_s = now_epoch_secs();
    let now_iso = now_rfc3339();

    let mut loops = read_agent_loops(&sup.db, agent_id).await;
    let updated_entry = if let Some(existing) = loops.iter_mut().find(|l| l.loop_id == loop_id) {
        existing.mode = norm_mode;
        existing.interval_secs = clamped_secs;
        existing.cadence_label = clean_label;
        existing.next_wake_epoch = now_s + clamped_secs;
        if !self_prompt.trim().is_empty() {
            existing.self_prompt = self_prompt.trim().to_string();
        }
        existing.enabled = true;
        existing.clone()
    } else {
        if loops.len() >= MAX_LOOPS_PER_AGENT {
            if let Some(pos) = loops.iter().position(|l| !l.enabled) {
                loops.remove(pos);
            } else {
                loops.remove(0);
            }
        }
        let created = SelfWakeupLoop {
            loop_id: loop_id.clone(),
            mode: norm_mode,
            interval_secs: clamped_secs,
            cadence_label: clean_label,
            next_wake_epoch: now_s + clamped_secs,
            self_prompt: self_prompt.trim().to_string(),
            enabled: true,
            created_by: actor.to_string(),
            created_at: now_iso,
            last_run_at: None,
            last_route: None,
            last_summary: None,
            run_count: 0,
        };
        loops.push(created.clone());
        created
    };

    save_agent_loops(&sup.db, agent_id, &loops, actor).await?;
    let _ = sup
        .log_ledger(
            agent_id,
            "SELF_LOOP_SCHEDULED",
            &updated_entry.loop_id,
            "ok",
            &format!(
                "Scheduled {} self-wakeup `{}` ({} · every `{}`) by `{}`",
                updated_entry.mode,
                updated_entry.loop_id,
                if updated_entry.mode == "once" {
                    format!("in {}", updated_entry.cadence_label)
                } else {
                    format!("every {}", updated_entry.cadence_label)
                },
                updated_entry.interval_secs,
                actor
            ),
            json!({
                "agent_id": agent_id,
                "loop_id": updated_entry.loop_id,
                "mode": updated_entry.mode,
                "interval_secs": updated_entry.interval_secs,
                "self_prompt": updated_entry.self_prompt,
            }),
        )
        .await;

    sup.wake_agent(agent_id).await;
    Ok(updated_entry)
}

pub async fn toggle_or_delete_agent_loop(
    sup: &CompanySupervisor,
    agent_id: &str,
    loop_id: &str,
    delete: bool,
    actor: &str,
) -> Result<Vec<SelfWakeupLoop>, LastDbError> {
    let mut loops = read_agent_loops(&sup.db, agent_id).await;
    if delete {
        loops.retain(|l| l.loop_id != loop_id);
    } else if let Some(item) = loops.iter_mut().find(|l| l.loop_id == loop_id) {
        item.enabled = !item.enabled;
        if item.enabled {
            item.next_wake_epoch =
                now_epoch_secs() + item.interval_secs.max(MIN_LOOP_INTERVAL_SECS);
        }
    }
    save_agent_loops(&sup.db, agent_id, &loops, actor).await?;
    sup.wake_agent(agent_id).await;
    Ok(loops)
}

/// Computes how many seconds the agent's Tokio loop should sleep before either its regular
/// heartbeat cadence OR its earliest enabled self-wakeup fires.
pub async fn compute_agent_sleep_secs(
    db: &LastDbClient,
    agent_id: &str,
    base_cadence_secs: u64,
) -> u64 {
    let base = base_cadence_secs.max(15);
    let loops = read_agent_loops(db, agent_id).await;
    let now_s = now_epoch_secs();
    let mut best = base;
    for l in loops {
        if !l.enabled {
            continue;
        }
        let until = l.next_wake_epoch.saturating_sub(now_s).max(2);
        if until < best {
            best = until;
        }
    }
    best
}

pub fn directive_prompt_instructions(agent_id: &str, existing_loops: &[SelfWakeupLoop]) -> String {
    let active_summary = if existing_loops.is_empty() {
        "- None scheduled yet.".to_string()
    } else {
        let now_s = now_epoch_secs();
        existing_loops
            .iter()
            .map(|l| {
                let status = if l.enabled { "ENABLED" } else { "PAUSED" };
                let due_in = if l.enabled {
                    if l.next_wake_epoch <= now_s {
                        "due now".to_string()
                    } else {
                        format!("next in {}s", l.next_wake_epoch - now_s)
                    }
                } else {
                    "paused".to_string()
                };
                format!(
                    "- `{}` [{} · {} `{}` · runs={} · {}]\n  Self-prompt: {}",
                    l.loop_id, status, l.mode, l.cadence_label, l.run_count, due_in, l.self_prompt
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let exec_controls = if agent_id == "CEO" || agent_id == "COO" || agent_id == "CTO" {
        "\n4. TEAMMATE HIRING, DELEGATED LOOPS, AUTONOMY & WORK ADVANCEMENT DIRECTIVES (use whenever the Founder asks to create/spin up a responsible Guardian, delegate recurring ownership to a teammate, tune subsystems, retire synthetic backlog, close verified papercuts, or dispatch work):\n\
           - Hire a new permanent Guardian/teammate when the Founder asks to create/spin up someone responsible for an ongoing area (e.g. observability/error reporting, release hygiene, security): `[[HIRE_AGENT: id=<NameGuardian> | title=<Role Title> | domain=<domain> | repos=<comma-separated owner/repo list or empty> | mission=<active-systems-only charter> | loop_id=<slug> | every=<duration e.g. 6h> | prompt=<recurring wakeup instructions for the new Guardian>]]`\n\
           - Assign or update a recurring schedule on ANOTHER existing teammate (e.g. `AppEcosystemGuardian`, `LastDBGuardian`) so that teammate wakes up and owns it continuously: `[[ASSIGN_LOOP: agent=<TargetAgentId> | id=<slug> | every=<duration> | prompt=<recurring instructions for that teammate>]]`\n\
           - Create & route a governed WorkItem (CRITICAL: `signal=` MUST name an exact runnable CLI command, HTTP endpoint, or `gh run list` check — NEVER prose rationale! For cross-repo audits/inventories across active systems, pass `kind=audit` and `domain=<org>/*`; for single-repo PR changes, pass `kind=feature` or `kind=bugfix` and a concrete `domain=<owner>/<repo>`; NEVER include retired or inactive apps/repos): `[[DISPATCH_WORK: kind=<feature|bugfix|audit> | domain=<owner/repo or org/*> | owner=<Guardian> | title=<title> | signal=<exact CLI/HTTP/CI proof command> | summary=<engineering scope>]]`\n\
           - Surgically tune subsystems (e.g. turn off noisy `recursive_self_improve` while keeping external work & PR reviews live): `[[TUNE_AUTONOMY: recursive_self_improve=false | auto_dispatch_workers=true | auto_triage_papercuts=true | auto_review_prs=true | reason=<why>]]`\n\
           - Enable or pause global autonomous execution: `[[SET_AUTONOMY: enabled=true]]` (or `enabled=false`)\n\
           - Retire low-ROI or obsolete WorkItems (exact id or `<prefix>*` like `rsi-*`): `[[RETIRE_WORK: id=rsi-* | reason=<why>]]`\n\
           - Record a fresh source fix as fixed (not original-symptom verified): `[[CLOSE_PAPERCUT: slug=<papercut-slug> | fixed_by=<owner/repo #PR or commit> | evidence=<concrete proof>]]`\n\
           - Request original-symptom qualification (advisory only, never closes a record): `[[VERIFY_PAPERCUT: slug=<papercut-slug> | verified_by=<original command/environment/exact source> | evidence=<actual result or pending reason>]]`. CI green is only a prerequisite. Qualification requires the original app command/environment/exact source and actual result; an authorized operator performs native papercut closure explicitly.\n\
           - Update a tracked project's owner or North Star in the project status register: `[[PROJECT_EDIT: slug=<project-slug> | owner=<GuardianOrOwner> | north_star=<optional 1-sentence outcome>]]`\n\
           - Advance or update a tracked project's status in the project status register (requires a concrete reason/evidence): `[[PROJECT_STATUS: slug=<project-slug> | status=<brainstorm|spike|building|alpha|beta|public> | reason=<what is true now and concrete proof>]]`\n\
           - Re-queue stalled `needs_attention` work items (reconciles closed papercuts first): `[[RETRY_WORK: id=all_stalled]]` or `[[RETRY_WORK: id=<item_id>]]`"
    } else {
        "\n4. GUARDIAN SELF-SUFFICIENCY & WORK DIRECTIVES (use when you detect low-ROI work in your domain, verify an upstream papercut fix, or need to advance work):\n\
           - Tune subsystem guardrails (e.g. `LastCorpGuardian` pausing `recursive_self_improve=false` when no live `lastcorp` defect exists): `[[TUNE_AUTONOMY: recursive_self_improve=false | reason=<why>]]`\n\
           - Retire obsolete or low-ROI items in your domain: `[[RETIRE_WORK: id=<item_id_or_prefix*> | reason=<why>]]`\n\
           - Record a fresh source fix as fixed (not original-symptom verified): `[[CLOSE_PAPERCUT: slug=<papercut-slug> | fixed_by=<owner/repo #PR or commit> | evidence=<concrete proof>]]`\n\
           - Request original-symptom qualification (advisory only, never closes a record): `[[VERIFY_PAPERCUT: slug=<papercut-slug> | verified_by=<original command/environment/exact source> | evidence=<actual result or pending reason>]]`. CI green is only a prerequisite. Qualification requires the original app command/environment/exact source and actual result; an authorized operator performs native papercut closure explicitly.\n\
           - Re-queue a stalled `needs_attention` item you own: `[[RETRY_WORK: id=<item_id>]]`\n\
           - Propose governed domain work (CRITICAL: `signal=` MUST name an exact runnable CLI command, HTTP endpoint, or `gh run list` check — NEVER prose rationale! Use `kind=audit` for cross-repo/read-only audits or `kind=feature`/`kind=bugfix` for concrete repo PR changes; NEVER include retired or inactive apps/repos): `[[DISPATCH_WORK: kind=<feature|bugfix|audit> | domain=<owner/repo or org/*> | owner=<Guardian> | title=<title> | signal=<exact CLI/HTTP/CI command> | summary=<engineering scope>]]`\n\
           - Update a tracked project's status in the project status register when milestone proof is met: `[[PROJECT_STATUS: slug=<project-slug> | status=<brainstorm|spike|building|alpha|beta|public> | reason=<what is true now and concrete proof>]]`"
    };

    format!(
        "=== SELF-WAKEUPS, RECURRING LOOPS & EXECUTION CONTROLS ===\n\
         Your Current Self-Loops (`{}/self-loops`):\n{}\n\n\
         DIRECTIVE SYNTAX (place any needed directive on its own line at the very end of your response; the runtime executes it immediately and strips raw tags before showing your reply):\n\
         1. CREATE OR UPDATE YOUR OWN RECURRING LOOP (cadence from `1m` up to `7d`, e.g. `5m`, `15m`, `1h`, `6h`, `24h` — write a detailed, self-authored `prompt` telling your future self exactly which KPIs, repos, open PRs, papercuts, and baselines to verify and advance):\n\
            `[[SELF_LOOP: id=<slug> | every=<duration> | prompt=<your self-authored instructions & KPI targets for future wakeups>]]`\n\
         2. SCHEDULE A ONE-SHOT SELF-WAKEUP TIMER:\n\
            `[[WAKE_ME: in=<duration> | id=<slug> | prompt=<your self-authored instructions for when you wake up>]]`\n\
         3. CANCEL A LOOP:\n\
            `[[CANCEL_LOOP: id=<slug>]]`{}",
        agent_id, active_summary, exec_controls
    )
}

fn parse_kv_fields(inner: &str) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    let mut last_key: Option<String> = None;
    for part in inner.split('|') {
        if let Some((k, v)) = part.split_once('=') {
            let key_cand = k.trim();
            if !key_cand.is_empty()
                && key_cand
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                let key = key_cand.to_ascii_lowercase();
                map.insert(key.clone(), v.to_string());
                last_key = Some(key);
                continue;
            }
        }
        if let Some(ref lk) = last_key {
            if let Some(cur) = map.get_mut(lk) {
                cur.push('|');
                cur.push_str(part);
            }
        }
    }
    for val in map.values_mut() {
        *val = val.trim().to_string();
    }
    map
}

fn clean_token(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\''))
        .trim()
        .to_string()
}

fn unwrap_single_backticks(raw: &str) -> String {
    let s = raw.trim();
    if s.starts_with('`') && s.ends_with('`') && s.len() >= 2 && !s[1..s.len() - 1].contains('`') {
        s[1..s.len() - 1].trim().to_string()
    } else {
        s.to_string()
    }
}

fn normalize_hired_agent_id(raw: &str) -> String {
    let cleaned = clean_token(raw);
    if cleaned.starts_with('<') && cleaned.ends_with('>') {
        return String::new();
    }
    let lower_all: String = cleaned
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if lower_all.is_empty() {
        return String::new();
    }
    match lower_all.as_str() {
        "ceo" => return "CEO".to_string(),
        "cto" => return "CTO".to_string(),
        "coo" => return "COO".to_string(),
        "lastcorpdogfooder" => return "LastCorpDogfooder".to_string(),
        _ => {}
    }

    let mut pascal = String::new();
    for part in cleaned.split(|c: char| !c.is_ascii_alphanumeric()) {
        if part.is_empty() {
            continue;
        }
        let is_all_upper = part.chars().all(|c| !c.is_ascii_lowercase());
        let is_all_lower = part.chars().all(|c| !c.is_ascii_uppercase());
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            pascal.push(first.to_ascii_uppercase());
            let rest = chars.as_str();
            if is_all_lower || (is_all_upper && part.len() > 3) {
                pascal.push_str(&rest.to_ascii_lowercase());
            } else {
                pascal.push_str(rest);
            }
        }
    }

    if pascal.is_empty() {
        return String::new();
    }
    if pascal.to_ascii_lowercase().ends_with("guardian") {
        let prefix_len = pascal.len() - "guardian".len();
        format!("{}Guardian", &pascal[..prefix_len])
    } else {
        format!("{}Guardian", pascal)
    }
}

fn signal_has_concrete_token(sig: &str) -> bool {
    let s = sig.trim();
    if s.len() < 6 {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    const TOKENS: &[&str] = &[
        "lastcorp",
        "lastdb",
        "papercut",
        "brain ",
        "gh ",
        "cargo ",
        "npm ",
        "pnpm ",
        "node ",
        "python",
        "curl ",
        "jq ",
        "rg ",
        "ls ",
        "cat ",
        "stat ",
        "sh ",
        "bash ",
        "http://",
        "https://",
        "/api/",
        "/v1/",
        "127.0.0.1",
        "localhost",
        "ci-required",
        "github actions",
        "&&",
        " --",
        "./",
    ];
    TOKENS.iter().any(|t| lower.contains(t))
}

pub fn parse_agent_directives(reply: &str) -> (String, Vec<AgentDirective>) {
    let mut directives = Vec::new();
    let mut clean_lines = Vec::new();

    for line in reply.lines() {
        let raw_trimmed = line.trim();
        let unwrapped = raw_trimmed
            .trim_start_matches(['-', '*', ' '])
            .trim_matches('`')
            .trim();
        let trimmed = if unwrapped.starts_with("[[") && unwrapped.ends_with("]]") {
            unwrapped
        } else {
            raw_trimmed
        };
        if let Some(rest) = trimmed.strip_prefix("[[SELF_LOOP:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let dur_raw = kv
                    .get("every")
                    .or_else(|| kv.get("cadence"))
                    .or_else(|| kv.get("interval"))
                    .map(String::as_str)
                    .unwrap_or("1h");
                let (secs, label) =
                    parse_duration_secs(&clean_token(dur_raw)).unwrap_or((3600, "1h".to_string()));
                let slug = kv
                    .get("id")
                    .map(|s| clean_token(s))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "kpi-loop".to_string());
                let prompt = kv.get("prompt").cloned().unwrap_or_default();
                let delegated_target = kv
                    .get("agent")
                    .or_else(|| kv.get("target"))
                    .map(|s| clean_token(s))
                    .filter(|s| !s.is_empty() && !s.starts_with('<'));
                if !prompt.is_empty() && !prompt.starts_with('<') {
                    if let Some(target_agent) = delegated_target {
                        directives.push(AgentDirective::AssignLoop {
                            target_agent,
                            loop_id: sanitize_loop_slug(&slug),
                            mode: "recurring".to_string(),
                            interval_secs: secs,
                            cadence_label: label,
                            self_prompt: prompt,
                        });
                    } else {
                        directives.push(AgentDirective::UpsertLoop {
                            loop_id: sanitize_loop_slug(&slug),
                            mode: "recurring".to_string(),
                            interval_secs: secs,
                            cadence_label: label,
                            self_prompt: prompt,
                        });
                    }
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[ASSIGN_LOOP:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let target_agent = kv
                    .get("agent")
                    .or_else(|| kv.get("target"))
                    .or_else(|| kv.get("owner"))
                    .map(|s| clean_token(s))
                    .unwrap_or_default();
                let dur_raw = kv
                    .get("every")
                    .or_else(|| kv.get("cadence"))
                    .or_else(|| kv.get("interval"))
                    .map(String::as_str)
                    .unwrap_or("6h");
                let (secs, label) = parse_duration_secs(&clean_token(dur_raw))
                    .unwrap_or((21_600, "6h".to_string()));
                let mode = if kv
                    .get("mode")
                    .is_some_and(|m| clean_token(m).eq_ignore_ascii_case("once"))
                {
                    "once".to_string()
                } else {
                    "recurring".to_string()
                };
                let slug = kv
                    .get("id")
                    .or_else(|| kv.get("loop_id"))
                    .map(|s| clean_token(s))
                    .filter(|s| !s.is_empty() && !s.starts_with('<'))
                    .unwrap_or_else(|| "delegated-loop".to_string());
                let prompt = kv
                    .get("prompt")
                    .or_else(|| kv.get("self_prompt"))
                    .cloned()
                    .unwrap_or_default();
                if !target_agent.is_empty()
                    && !target_agent.starts_with('<')
                    && !prompt.is_empty()
                    && !prompt.starts_with('<')
                {
                    directives.push(AgentDirective::AssignLoop {
                        target_agent,
                        loop_id: sanitize_loop_slug(&slug),
                        mode,
                        interval_secs: secs,
                        cadence_label: label,
                        self_prompt: prompt,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[HIRE_AGENT:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let raw_id = kv
                    .get("id")
                    .or_else(|| kv.get("agent"))
                    .or_else(|| kv.get("name"))
                    .map(String::as_str)
                    .unwrap_or("");
                let hired_id = normalize_hired_agent_id(raw_id);
                if !hired_id.is_empty() {
                    let title = kv
                        .get("title")
                        .map(|s| unwrap_single_backticks(s))
                        .filter(|s| !s.is_empty() && !s.starts_with('<'))
                        .unwrap_or_else(|| format!("{} Charter Lead", hired_id));
                    let domain = kv
                        .get("domain")
                        .map(|s| clean_token(s))
                        .filter(|s| !s.is_empty() && !s.starts_with('<'))
                        .unwrap_or_else(|| "observability".to_string());
                    let repos: Vec<String> = kv
                        .get("repos")
                        .map(|raw| {
                            raw.trim_matches(|c: char| matches!(c, '[' | ']'))
                                .split(',')
                                .map(clean_token)
                                .filter(|r| {
                                    !r.is_empty()
                                        && !r.contains('*')
                                        && !r.starts_with('<')
                                        && !matches!(
                                            r.to_ascii_lowercase().as_str(),
                                            "none" | "empty" | "n/a" | "-" | "null"
                                        )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let mission = kv
                        .get("mission")
                        .or_else(|| kv.get("charter"))
                        .cloned()
                        .filter(|s| !s.is_empty() && !s.starts_with('<'))
                        .unwrap_or_else(|| title.clone());
                    let cadence_secs = kv
                        .get("cadence")
                        .and_then(|s| parse_duration_secs(&clean_token(s)))
                        .map(|(secs, _)| secs)
                        .unwrap_or(600);

                    let raw_prompt = kv
                        .get("prompt")
                        .or_else(|| kv.get("loop_prompt"))
                        .cloned()
                        .filter(|s| !s.is_empty() && !s.starts_with('<'));
                    let raw_every = kv
                        .get("every")
                        .or_else(|| kv.get("loop_every"))
                        .or_else(|| kv.get("interval"))
                        .map(|s| clean_token(s))
                        .filter(|s| !s.is_empty() && !s.starts_with('<'));

                    let (loop_id, loop_interval_secs, loop_cadence_label, loop_prompt) =
                        if raw_prompt.is_some() || raw_every.is_some() {
                            let (secs, label) = raw_every
                                .as_deref()
                                .and_then(parse_duration_secs)
                                .unwrap_or((21_600, "6h".to_string()));
                            let raw_lid = kv
                                .get("loop_id")
                                .map(|s| clean_token(s))
                                .filter(|s| !s.is_empty() && !s.starts_with('<'))
                                .unwrap_or_else(|| domain.clone());
                            let lid = sanitize_loop_slug(&raw_lid);
                            let lprompt = raw_prompt.unwrap_or_else(|| {
                                format!(
                                    "Execute recurring `{}` charter ({}): audit active production systems only (excluding inactive and retired systems), verify live operational signals, triage open papercuts/PRs, maintain living evidence in Docs, and dispatch concrete signal-backed fixes.",
                                    domain, mission
                                )
                            });
                            (Some(lid), Some(secs), Some(label), Some(lprompt))
                        } else {
                            (None, None, None, None)
                        };

                    directives.push(AgentDirective::HireAgent {
                        agent_id: hired_id,
                        title,
                        domain,
                        repos,
                        mission,
                        cadence_secs,
                        loop_id,
                        loop_interval_secs,
                        loop_cadence_label,
                        loop_prompt,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[WAKE_ME:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let dur_raw = kv
                    .get("in")
                    .or_else(|| kv.get("after"))
                    .or_else(|| kv.get("every"))
                    .map(String::as_str)
                    .unwrap_or("30m");
                let (secs, label) =
                    parse_duration_secs(dur_raw).unwrap_or((1800, "30m".to_string()));
                let slug = kv.get("id").map(String::as_str).unwrap_or("followup");
                let prompt = kv.get("prompt").cloned().unwrap_or_default();
                if !prompt.is_empty() {
                    directives.push(AgentDirective::UpsertLoop {
                        loop_id: sanitize_loop_slug(slug),
                        mode: "once".to_string(),
                        interval_secs: secs,
                        cadence_label: label,
                        self_prompt: prompt,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[CANCEL_LOOP:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let slug = kv
                    .get("id")
                    .cloned()
                    .unwrap_or_else(|| inner.trim().to_string());
                if !slug.is_empty() {
                    directives.push(AgentDirective::CancelLoop {
                        loop_id: sanitize_loop_slug(&slug),
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[TUNE_AUTONOMY:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let parse_b = |k: &str| -> Option<bool> {
                    kv.get(k).map(|v| {
                        matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "on" | "yes")
                    })
                };
                directives.push(AgentDirective::TuneAutonomy {
                    autonomy_enabled: parse_b("autonomy_enabled").or_else(|| parse_b("enabled")),
                    recursive_self_improve: parse_b("recursive_self_improve")
                        .or_else(|| parse_b("rsi")),
                    auto_dispatch_workers: parse_b("auto_dispatch_workers"),
                    auto_triage_papercuts: parse_b("auto_triage_papercuts"),
                    auto_review_prs: parse_b("auto_review_prs"),
                    self_improve_interval_mins: kv
                        .get("self_improve_interval_mins")
                        .and_then(|s| s.parse::<u32>().ok()),
                    daily_llm_cap: kv.get("daily_llm_cap").and_then(|s| s.parse::<u32>().ok()),
                    reason: kv
                        .get("reason")
                        .cloned()
                        .unwrap_or_else(|| "ROI self-regulation".to_string()),
                });
                continue;
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[RETIRE_WORK:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let pattern = kv
                    .get("id")
                    .or_else(|| kv.get("pattern"))
                    .cloned()
                    .unwrap_or_else(|| inner.trim().to_string());
                let reason = kv
                    .get("reason")
                    .cloned()
                    .unwrap_or_else(|| "Retired low-ROI or superseded work".to_string());
                if !pattern.is_empty() {
                    directives.push(AgentDirective::RetireWork { pattern, reason });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[CLOSE_PAPERCUT:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let slug = kv.get("slug").cloned().unwrap_or_default();
                let fixed_by = kv
                    .get("fixed_by")
                    .cloned()
                    .unwrap_or_else(|| "main".to_string());
                let evidence = kv
                    .get("evidence")
                    .cloned()
                    .unwrap_or_else(|| "Verified fixed on main".to_string());
                if !slug.is_empty() {
                    directives.push(AgentDirective::ClosePapercut {
                        slug,
                        fixed_by,
                        evidence,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[VERIFY_PAPERCUT:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let slug = kv.get("slug").cloned().unwrap_or_default();
                let verified_by = kv
                    .get("verified_by")
                    .or_else(|| kv.get("verified-by"))
                    .cloned()
                    .unwrap_or_else(|| "original-symptom qualification requested".to_string());
                let evidence = kv
                    .get("evidence")
                    .cloned()
                    .unwrap_or_else(|| "Original-symptom qualification pending".to_string());
                if !slug.is_empty() {
                    directives.push(AgentDirective::VerifyPapercut {
                        slug,
                        verified_by,
                        evidence,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[SET_AUTONOMY:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                if let Some(en) = kv.get("enabled") {
                    let enabled = matches!(
                        en.to_ascii_lowercase().as_str(),
                        "true" | "1" | "on" | "yes"
                    );
                    directives.push(AgentDirective::SetAutonomy { enabled });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[RETRY_WORK:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let target = kv
                    .get("id")
                    .cloned()
                    .unwrap_or_else(|| inner.trim().to_string());
                if !target.is_empty() {
                    directives.push(AgentDirective::RetryWork { target });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[DISPATCH_WORK:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let kind_opt = kv
                    .get("kind")
                    .or_else(|| kv.get("work_kind"))
                    .map(|s| clean_token(s).to_ascii_lowercase())
                    .filter(|s| !s.is_empty() && !s.starts_with('<'));
                let raw_domain = kv.get("domain").map(|s| clean_token(s)).unwrap_or_default();
                let domain = if raw_domain.is_empty() && kind_opt.as_deref() == Some("audit") {
                    crate::registry_catalog::self_org_wildcard()
                } else {
                    raw_domain
                };
                let title = kv.get("title").cloned().unwrap_or_default();
                if !domain.is_empty()
                    && !domain.starts_with('<')
                    && !title.is_empty()
                    && !title.starts_with('<')
                {
                    let work_kind = if (domain.contains('*')
                        || domain.eq_ignore_ascii_case("company-wide"))
                        && kind_opt.is_none()
                    {
                        "audit".to_string()
                    } else {
                        kind_opt.unwrap_or_else(|| "feature".to_string())
                    };
                    let owner = kv
                        .get("owner")
                        .map(|s| clean_token(s))
                        .filter(|s| !s.is_empty() && !s.starts_with('<'));
                    let raw_signal = kv
                        .get("signal")
                        .map(|s| unwrap_single_backticks(s))
                        .filter(|s| !s.is_empty() && !s.starts_with('<'));
                    let signal = match raw_signal {
                        Some(s) if signal_has_concrete_token(&s) => s,
                        _ if work_kind == "audit" => "lastcorp kpis && lastdb status".to_string(),
                        _ => format!(
                            "CI prerequisite: gh run list -R {} --branch main --limit 10; original qualification pending until the original command/environment/exact source/result are recorded",
                            domain
                        ),
                    };
                    let summary = kv
                        .get("summary")
                        .cloned()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| title.clone());
                    directives.push(AgentDirective::DispatchWork {
                        domain,
                        owner,
                        title,
                        signal,
                        summary,
                        work_kind,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[PROJECT_STATUS:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let slug = kv
                    .get("slug")
                    .or_else(|| kv.get("project"))
                    .map(|s| clean_token(s))
                    .unwrap_or_default();
                let status = kv
                    .get("status")
                    .map(|s| clean_token(s).to_ascii_lowercase())
                    .unwrap_or_default();
                let reason = kv
                    .get("reason")
                    .or_else(|| kv.get("evidence"))
                    .cloned()
                    .unwrap_or_default();
                if !slug.is_empty()
                    && !slug.starts_with('<')
                    && matches!(
                        status.as_str(),
                        "brainstorm" | "spike" | "building" | "alpha" | "beta" | "public"
                    )
                    && !reason.is_empty()
                    && !reason.starts_with('<')
                {
                    directives.push(AgentDirective::SetProjectStatus {
                        slug,
                        status,
                        reason,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[PROJECT_EDIT:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let slug = kv
                    .get("slug")
                    .or_else(|| kv.get("project"))
                    .map(|s| clean_token(s))
                    .unwrap_or_default();
                let owner = kv
                    .get("owner")
                    .map(|s| clean_token(s))
                    .filter(|s| !s.is_empty() && !s.starts_with('<'));
                let north_star = kv
                    .get("north_star")
                    .cloned()
                    .filter(|s| !s.is_empty() && !s.starts_with('<'));
                if !slug.is_empty()
                    && !slug.starts_with('<')
                    && (owner.is_some() || north_star.is_some())
                {
                    directives.push(AgentDirective::EditProject {
                        slug,
                        owner,
                        north_star,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[NORTH_STAR:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let title = kv.get("title").cloned().unwrap_or_default();
                if !title.is_empty() && !title.starts_with('<') {
                    let id = kv
                        .get("id")
                        .map(|s| sanitize_loop_slug(s))
                        .map(|s| {
                            if s.starts_with("ns-") {
                                s
                            } else {
                                format!("ns-{}", s)
                            }
                        })
                        .unwrap_or_else(|| format!("ns-{}", sanitize_loop_slug(&title)));
                    let target_domain = kv
                        .get("domain")
                        .map(|s| clean_token(s))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(crate::registry_catalog::self_org_wildcard);
                    let owner_agent = kv
                        .get("owner")
                        .map(|s| clean_token(s))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "AppEcosystemGuardian".to_string());
                    let target_metric = kv
                        .get("target")
                        .or_else(|| kv.get("metric"))
                        .cloned()
                        .unwrap_or_else(|| "verified green live signal".to_string());
                    let enabled = kv.get("enabled").map(|v| clean_token(v)).is_none_or(|v| {
                        !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "off")
                    });
                    directives.push(AgentDirective::UpsertNorthStar {
                        id,
                        title,
                        target_domain,
                        owner_agent,
                        target_metric,
                        enabled,
                    });
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[CHAIN_WORK:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let kv = parse_kv_fields(inner);
                let domain = kv.get("domain").map(|s| clean_token(s)).unwrap_or_default();
                let title = kv.get("title").cloned().unwrap_or_default();
                if !domain.is_empty()
                    && !domain.starts_with('<')
                    && !title.is_empty()
                    && !title.starts_with('<')
                {
                    let alias = kv
                        .get("alias")
                        .or_else(|| kv.get("id"))
                        .map(|s| clean_token(s))
                        .unwrap_or_default();
                    let depends_on: Vec<String> = kv
                        .get("depends_on")
                        .map(|raw| {
                            raw.split(',')
                                .map(clean_token)
                                .filter(|s| !s.is_empty() && !s.starts_with('<'))
                                .collect()
                        })
                        .unwrap_or_default();
                    let work_kind = kv
                        .get("kind")
                        .or_else(|| kv.get("work_kind"))
                        .map(|s| clean_token(s))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "feature".to_string());
                    let owner_agent = kv.get("owner").map(|s| clean_token(s)).unwrap_or_default();
                    let validation_signal = kv
                        .get("signal")
                        .map(|s| unwrap_single_backticks(s))
                        .filter(|s| signal_has_concrete_token(s))
                        .unwrap_or_else(|| {
                            format!(
                                "CI prerequisite: gh run list -R {} --branch main --limit 10; live qualification pending",
                                domain
                            )
                        });
                    let summary = kv
                        .get("summary")
                        .cloned()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| title.clone());
                    directives.push(AgentDirective::ChainStep(
                        crate::rollout_chains::ChainStepSpec {
                            alias,
                            depends_on,
                            title,
                            work_kind,
                            domain,
                            owner_agent,
                            summary,
                            validation_signal,
                        },
                    ));
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("[[NOTIFY_FOUNDER:") {
            if let Some(inner) = rest.strip_suffix("]]") {
                let msg = inner.trim().to_string();
                if !msg.is_empty() {
                    directives.push(AgentDirective::NotifyFounder { message: msg });
                    continue;
                }
            }
        } else if trimmed.starts_with("[[CONSULT:") && trimmed.ends_with("]]") {
            continue;
        }
        clean_lines.push(line);
    }

    (clean_lines.join("\n").trim().to_string(), directives)
}

pub async fn execute_agent_directives(
    sup: &CompanySupervisor,
    agent_id: &str,
    directives: &[AgentDirective],
    from_background_loop: bool,
) -> Vec<String> {
    if sup.is_managed_agent(agent_id).await.unwrap_or(true) {
        return Vec::new();
    }
    let mut receipts = Vec::new();
    let mut pending_chain_steps: Vec<crate::rollout_chains::ChainStepSpec> = Vec::new();
    for dir in directives {
        match dir {
            AgentDirective::UpsertLoop {
                loop_id,
                mode,
                interval_secs,
                cadence_label,
                self_prompt,
            } => {
                if let Ok(saved) = upsert_agent_loop(
                    sup,
                    agent_id,
                    loop_id,
                    mode,
                    *interval_secs,
                    cadence_label,
                    self_prompt,
                    agent_id,
                )
                .await
                {
                    if saved.mode == "once" {
                        receipts.push(format!(
                            "scheduled one-shot self-wakeup `{}` in `{}`",
                            saved.loop_id, saved.cadence_label
                        ));
                    } else {
                        receipts.push(format!(
                            "scheduled recurring self-loop `{}` every `{}`",
                            saved.loop_id, saved.cadence_label
                        ));
                    }
                }
            }
            AgentDirective::CancelLoop { loop_id } => {
                if toggle_or_delete_agent_loop(sup, agent_id, loop_id, true, agent_id)
                    .await
                    .is_ok()
                {
                    receipts.push(format!("cancelled self-loop `{}`", loop_id));
                }
            }
            AgentDirective::TuneAutonomy {
                autonomy_enabled,
                recursive_self_improve,
                auto_dispatch_workers,
                auto_triage_papercuts,
                auto_review_prs,
                self_improve_interval_mins,
                daily_llm_cap,
                reason,
            } => {
                let req = AutonomyUpdateReq {
                    autonomy_enabled: *autonomy_enabled,
                    recursive_self_improve: *recursive_self_improve,
                    auto_dispatch_workers: *auto_dispatch_workers,
                    auto_triage_papercuts: *auto_triage_papercuts,
                    auto_review_prs: *auto_review_prs,
                    self_improve_interval_mins: *self_improve_interval_mins,
                    daily_llm_cap: *daily_llm_cap,
                    reset_today: None,
                };
                if let Ok(updated) = update_autonomy_state(sup, req).await {
                    let msg = format!(
                        "tuned autonomy (enabled={}, rsi={}, dispatch={}): {}",
                        updated.autonomy_enabled,
                        updated.recursive_self_improve,
                        updated.auto_dispatch_workers,
                        reason
                    );
                    let _ = sup
                        .log_ledger(
                            agent_id,
                            "AUTONOMY_SELF_TUNED",
                            "SYSTEM/autonomy-state",
                            "ok",
                            &msg,
                            json!({
                                "actor": agent_id,
                                "reason": reason,
                                "recursive_self_improve": updated.recursive_self_improve,
                                "autonomy_enabled": updated.autonomy_enabled,
                            }),
                        )
                        .await;
                    receipts.push(msg);
                }
            }
            AgentDirective::RetireWork { pattern, reason } => {
                let retired =
                    crate::autonomy::retire_work_items_by_pattern(sup, pattern, reason, agent_id)
                        .await;
                if !retired.is_empty() {
                    receipts.push(format!(
                        "retired {} work item(s) matching `{}`",
                        retired.len(),
                        pattern
                    ));
                }
            }
            AgentDirective::ClosePapercut {
                slug,
                fixed_by,
                evidence,
            } => {
                if let Some(mut cmd) = crate::registry_catalog::declared_defect_cli_command(&[
                    "close",
                    slug,
                    "--state",
                    "fixed",
                    "--evidence",
                    evidence,
                    "--fixed-by",
                    fixed_by,
                ]) {
                    if let Ok(Ok(out)) =
                        tokio::time::timeout(std::time::Duration::from_secs(8), cmd.output()).await
                    {
                        if out.status.success() {
                            crate::probes::invalidate_papercut_probe_cache();
                            let _ = crate::autonomy::reconcile_papercut_work_items(sup).await;
                            let _ = sup
                                .log_ledger(
                                    agent_id,
                                    "PAPERCUT_CLOSED_FIXED",
                                    slug,
                                    "approved",
                                    &format!("Closed `{}` as fixed (`{}`)", slug, fixed_by),
                                    json!({ "slug": slug, "fixed_by": fixed_by, "evidence": evidence }),
                                )
                                .await;
                            receipts.push(format!("closed papercut `{}` (`{}`)", slug, fixed_by));
                        }
                    }
                }
            }
            AgentDirective::SetProjectStatus {
                slug,
                status,
                reason,
            } => {
                if let Some(mut cmd) =
                    crate::registry_catalog::declared_project_register_cli_command(&[
                        "--by", agent_id, "set", slug, status, "--reason", reason,
                    ])
                {
                    if let Ok(Ok(out)) =
                        tokio::time::timeout(std::time::Duration::from_secs(8), cmd.output()).await
                    {
                        if out.status.success() {
                            crate::probes::invalidate_project_register_probe_cache();
                            let _ = sup
                                .log_ledger(
                                    agent_id,
                                    "PROJECT_STATUS_UPDATED",
                                    slug,
                                    "ok",
                                    &format!(
                                        "Set project `{}` status to `{}`: {}",
                                        slug, status, reason
                                    ),
                                    json!({ "slug": slug, "status": status, "reason": reason }),
                                )
                                .await;
                            receipts.push(format!("set project `{}` -> `{}`", slug, status));
                        }
                    }
                }
            }
            AgentDirective::EditProject {
                slug,
                owner,
                north_star,
            } => {
                let mut cli_args: Vec<String> = vec![
                    "--by".to_string(),
                    agent_id.to_string(),
                    "edit".to_string(),
                    slug.clone(),
                ];
                if let Some(o) = owner {
                    cli_args.push("--owner".to_string());
                    cli_args.push(o.clone());
                }
                if let Some(ns) = north_star {
                    cli_args.push("--north-star".to_string());
                    cli_args.push(ns.clone());
                }
                let arg_refs: Vec<&str> = cli_args.iter().map(String::as_str).collect();
                if let Some(mut cmd) =
                    crate::registry_catalog::declared_project_register_cli_command(&arg_refs)
                {
                    if let Ok(Ok(out)) =
                        tokio::time::timeout(std::time::Duration::from_secs(8), cmd.output()).await
                    {
                        if out.status.success() {
                            crate::probes::invalidate_project_register_probe_cache();
                            let _ = sup
                                .log_ledger(
                                    agent_id,
                                    "PROJECT_EDITED",
                                    slug,
                                    "ok",
                                    &format!("Updated project `{}` metadata", slug),
                                    json!({ "slug": slug, "owner": owner, "north_star": north_star }),
                                )
                                .await;
                            receipts.push(format!("updated project `{}`", slug));
                        }
                    }
                }
            }
            AgentDirective::VerifyPapercut {
                slug,
                verified_by,
                evidence,
            } => {
                // Legacy prompts may still emit VERIFY_PAPERCUT. Their text is
                // an unqualified request, never authority to change a record.
                let _ = sup
                    .log_ledger(
                        agent_id,
                        "PAPERCUT_QUALIFICATION_REQUESTED",
                        slug,
                        "info",
                        &format!("Advisory qualification requested for `{slug}`; this request establishes no qualification and current papercut state is unchanged"),
                        json!({
                            "slug": slug,
                            "claimed_verified_by": verified_by,
                            "claimed_evidence": evidence,
                            "qualification": "advisory_request_unqualified",
                            "papercut_state_changed": false,
                        }),
                    )
                    .await;
                receipts.push(format!(
                    "recorded qualification request for `{slug}`; papercut unchanged"
                ));
            }
            AgentDirective::SetAutonomy { enabled } => {
                let req = AutonomyUpdateReq {
                    autonomy_enabled: Some(*enabled),
                    ..Default::default()
                };
                if update_autonomy_state(sup, req).await.is_ok() {
                    receipts.push(format!("set `autonomy_enabled={}`", enabled));
                }
            }
            AgentDirective::RetryWork { target } => {
                let reconciled = crate::autonomy::reconcile_papercut_work_items(sup).await;
                let requeued = requeue_stalled_work(sup, target).await;
                if !reconciled.is_empty() {
                    receipts.push(format!(
                        "reconciled {} already-fixed item(s)",
                        reconciled.len()
                    ));
                }
                if !requeued.is_empty() {
                    receipts.push(format!("re-queued `{}`", requeued.join("`, `")));
                }
            }
            AgentDirective::HireAgent {
                agent_id: agent_id_to_hire,
                title,
                domain,
                repos,
                mission,
                cadence_secs,
                loop_id,
                loop_interval_secs,
                loop_cadence_label,
                loop_prompt,
            } => {
                if agent_id == "CEO" || agent_id == "COO" || !from_background_loop {
                    let runbook_md = format!(
                        "## {} Operating Runbook\n1. Charter: {}\n2. Scope strictly active production systems (exclude inactive and retired apps/repos).\n3. Maintain living evidence-backed docs in `{}` Docs & Inbox and verify end-to-end signals before claiming coverage.",
                        agent_id_to_hire, mission, agent_id_to_hire
                    );
                    let mut peers = vec![
                        "CEO".to_string(),
                        "CTO".to_string(),
                        "COO".to_string(),
                        "AppEcosystemGuardian".to_string(),
                        "LastDBGuardian".to_string(),
                    ];
                    peers.retain(|p| p != agent_id_to_hire);
                    let spec = crate::company::HireSpec {
                        agent_id: agent_id_to_hire.clone(),
                        title: title.clone(),
                        tier: "guardian".to_string(),
                        manager_id: "CEO".to_string(),
                        domain: domain.clone(),
                        owned_repos: repos.clone(),
                        capabilities: vec![
                            "domain_monitoring".to_string(),
                            "cross_repo_audit".to_string(),
                            "pr_review".to_string(),
                            "papercut_triage".to_string(),
                        ],
                        peers,
                        mission: mission.clone(),
                        cadence_seconds: *cadence_secs,
                        runbook_markdown: runbook_md,
                    };
                    if sup.hire_agent(spec, agent_id).await.is_ok() {
                        let mut loop_note = String::new();
                        if let Some(lp) = loop_prompt {
                            let loop_slug = loop_id.as_deref().unwrap_or("charter-loop");
                            let secs = loop_interval_secs.unwrap_or(21_600);
                            let label = loop_cadence_label.as_deref().unwrap_or("6h");
                            if let Ok(saved) = upsert_agent_loop(
                                sup,
                                agent_id_to_hire,
                                loop_slug,
                                "recurring",
                                secs,
                                label,
                                lp,
                                agent_id,
                            )
                            .await
                            {
                                loop_note = format!(
                                    " + scheduled loop `{}` (`{}`)",
                                    saved.loop_id, saved.cadence_label
                                );
                            }
                        }
                        receipts.push(format!(
                            "hired & spawned `{}` (`{}`){}",
                            agent_id_to_hire, domain, loop_note
                        ));
                    }
                }
            }
            AgentDirective::AssignLoop {
                target_agent,
                loop_id,
                mode,
                interval_secs,
                cadence_label,
                self_prompt,
            } => {
                if let Ok(saved) = upsert_agent_loop(
                    sup,
                    target_agent,
                    loop_id,
                    mode,
                    *interval_secs,
                    cadence_label,
                    self_prompt,
                    agent_id,
                )
                .await
                {
                    if target_agent != agent_id {
                        let _ = sup
                            .post_message(
                                target_agent,
                                &format!("{}--{}", agent_id, target_agent),
                                agent_id,
                                target_agent,
                                "directive",
                                &format!("Assigned {} loop `{}`", cadence_label, loop_id),
                                self_prompt,
                                "unread",
                                "",
                            )
                            .await;
                    }
                    sup.wake_agent(target_agent).await;
                    receipts.push(format!(
                        "assigned {} loop `{}` (`{}`) to `{}`",
                        mode, saved.loop_id, saved.cadence_label, target_agent
                    ));
                }
            }
            AgentDirective::DispatchWork {
                domain,
                owner,
                title,
                signal,
                summary,
                work_kind,
            } => {
                if let Ok(created) = sup
                    .create_work_item(NewWorkRequest {
                        title: title.clone(),
                        work_kind: work_kind.clone(),
                        domain: domain.clone(),
                        summary: summary.clone(),
                        validation_signal: signal.clone(),
                        requested_by: agent_id.to_string(),
                        owner_agent: owner.clone(),
                        auto_execute: true,
                    })
                    .await
                {
                    let wid = created
                        .get("item_id")
                        .and_then(Value::as_str)
                        .unwrap_or("work-item");
                    if let Some(owner_str) = created
                        .get("owner_agent")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        sup.wake_agent(owner_str).await;
                    }
                    receipts.push(format!(
                        "dispatched `{}` (`{}` · `{}`)",
                        wid, work_kind, domain
                    ));
                }
            }
            AgentDirective::NotifyFounder { message } => {
                if from_background_loop {
                    let thread_id = format!("founder--{}", agent_id);
                    let _ = sup
                        .post_message(
                            "FOUNDER",
                            &thread_id,
                            agent_id,
                            "FOUNDER",
                            "loop_update",
                            &format!("{} Self-Loop Update", agent_id),
                            message,
                            "unread",
                            "",
                        )
                        .await;
                    receipts.push("notified Founder".to_string());
                }
            }
            AgentDirective::UpsertNorthStar {
                id,
                title,
                target_domain,
                owner_agent,
                target_metric,
                enabled,
            } => {
                let goal = crate::north_star::NorthStarGoal {
                    id: id.clone(),
                    title: title.clone(),
                    target_domain: target_domain.clone(),
                    owner_agent: owner_agent.clone(),
                    target_metric: target_metric.clone(),
                    enabled: *enabled,
                    last_driven_epoch: 0,
                    last_driven_at: String::new(),
                    shipped_count: 0,
                    last_slice_item_id: String::new(),
                    last_metric_summary: String::new(),
                };
                if crate::north_star::upsert_north_star(sup, goal, agent_id)
                    .await
                    .is_ok()
                {
                    receipts.push(format!("upserted North Star `{}`", id));
                }
            }
            AgentDirective::ChainStep(spec) => {
                pending_chain_steps.push(spec.clone());
            }
        }
    }
    if !pending_chain_steps.is_empty() {
        if let Ok(created) =
            crate::rollout_chains::create_rollout_chain(sup, pending_chain_steps, agent_id).await
        {
            receipts.push(format!("created {}-step rollout chain", created.len()));
        }
    }
    receipts
}

async fn requeue_stalled_work(sup: &CompanySupervisor, target: &str) -> Vec<String> {
    let Ok(open) = crate::work_index::open_items(&sup.db).await else {
        return Vec::new();
    };
    let match_all = matches!(
        target.trim().to_ascii_lowercase().as_str(),
        "all" | "all_stalled" | "stalled" | "failed" | "*"
    );
    let now_iso = now_rfc3339();
    let mut out = Vec::new();
    let mut owners_to_wake = Vec::new();

    for w in open {
        if crate::agent_tools::is_managed_work(&w.record) {
            continue;
        }
        let iid = w
            .record
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or(&w.key.hash)
            .to_string();
        let status = w
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status != "needs_attention" {
            continue;
        }
        if !match_all && iid != target.trim() {
            continue;
        }
        let owner = w
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .unwrap_or("LastDBGuardian")
            .to_string();
        let _ = sup
            .db
            .upsert_with(SCHEMA_WORK_ITEM, &iid, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["work_status"] = json!("active");
                r["updated_at"] = json!(now_iso);
                r
            })
            .await;
        let _ = sup
            .db
            .upsert_with(SCHEMA_WORKER_RUN, &iid, None, |cur| {
                let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                r["exec_stage"] = json!("queued");
                r["last_error"] = json!("");
                r["updated_at"] = json!(now_iso);
                r
            })
            .await;
        out.push(iid);
        if !owners_to_wake.contains(&owner) {
            owners_to_wake.push(owner);
        }
    }

    for owner in owners_to_wake {
        sup.wake_agent(&owner).await;
    }
    out
}

/// Runs any due self-wakeup loops for `agent_id` (or forces a specific `force_loop_id` right now).
pub async fn run_due_self_wakeups(
    sup: &CompanySupervisor,
    agent_id: &str,
    force_loop_id: Option<&str>,
) -> Vec<Value> {
    if sup.is_managed_agent(agent_id).await.unwrap_or(true) {
        return Vec::new();
    }
    let mut loops = read_agent_loops(&sup.db, agent_id).await;
    if loops.is_empty() {
        return Vec::new();
    }

    let now_s = now_epoch_secs();
    let due_ids: Vec<String> = loops
        .iter()
        .filter(|l| {
            if let Some(fid) = force_loop_id {
                l.loop_id == fid
            } else {
                l.enabled && now_s >= l.next_wake_epoch
            }
        })
        .map(|l| l.loop_id.clone())
        .collect();

    if due_ids.is_empty() {
        return Vec::new();
    }

    // Check daily LLM cap if configured (> 0)
    let aut_st = read_autonomy_state(&sup.db).await;
    if force_loop_id.is_none()
        && aut_st.daily_llm_cap > 0
        && aut_st.calls_today >= aut_st.daily_llm_cap
    {
        return Vec::new();
    }

    // Ensure papercut reconciliation & Guardian self-sufficiency checks run before evaluating KPIs!
    if agent_id == "CEO" || agent_id == "COO" || agent_id == "AppEcosystemGuardian" {
        let _ = crate::autonomy::reconcile_papercut_work_items(sup).await;
    }
    if agent_id == "CEO" || agent_id == "COO" || agent_id == "LastCorpGuardian" {
        let _ = crate::autonomy::evaluate_guardian_self_sufficiency(sup, agent_id).await;
    }

    let mut results = Vec::new();
    for lid in due_ids {
        let Some(idx) = loops.iter().position(|l| l.loop_id == lid) else {
            continue;
        };
        let current_loop = loops[idx].clone();

        // Advance `next_wake_epoch` immediately before LLM call so overlapping wakes cannot double-fire
        let started_s = now_epoch_secs();
        loops[idx].next_wake_epoch =
            started_s + current_loop.interval_secs.max(MIN_LOOP_INTERVAL_SECS);
        if current_loop.mode == "once" && force_loop_id.is_none() {
            loops[idx].enabled = false;
        }
        let _ = save_agent_loops(&sup.db, agent_id, &loops, agent_id).await;

        let outcome = execute_single_self_wakeup(sup, agent_id, &current_loop).await;

        // Re-read loops in case the agent updated its own `self-loops` prompt/cadence via `[[SELF_LOOP: ...]]`!
        loops = read_agent_loops(&sup.db, agent_id).await;
        if let Some(pos) = loops.iter().position(|l| l.loop_id == lid) {
            loops[pos].run_count = current_loop.run_count + 1;
            loops[pos].last_run_at = Some(now_rfc3339());
            loops[pos].last_route = outcome
                .get("route")
                .and_then(Value::as_str)
                .map(String::from);
            loops[pos].last_summary = outcome
                .get("summary")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(s, 600));
            let _ = save_agent_loops(&sup.db, agent_id, &loops, agent_id).await;
        }
        results.push(outcome);
    }

    results
}

async fn execute_single_self_wakeup(
    sup: &CompanySupervisor,
    agent_id: &str,
    wakeup: &SelfWakeupLoop,
) -> Value {
    let is_kpi_exec = agent_id == "CEO" || agent_id == "COO";
    let mut doc_keys = vec![
        (SCHEMA_AGENT_STATE, agent_id, None),
        (SCHEMA_AGENT_DOC, agent_id, Some("goals")),
        (SCHEMA_AGENT_DOC, agent_id, Some("working-memory")),
        (SCHEMA_AGENT_DOC, agent_id, Some(LOOP_JOURNAL_DOC_SLUG)),
    ];
    if is_kpi_exec {
        doc_keys.push((
            SCHEMA_AGENT_DOC,
            crate::kpi_targets::KPI_TARGETS_OWNER,
            Some(crate::kpi_targets::KPI_TARGETS_DOC_SLUG),
        ));
    }
    let (keyed_res, open_work_res, shipped_res, ledger_res, all_loops) = tokio::join!(
        sup.db.read_keys(&doc_keys),
        crate::work_index::open_items(&sup.db),
        crate::shipped::collect_shipped_report(&sup.db),
        sup.db
            .read_range(SCHEMA_ACTION_LEDGER, agent_id, None, Some("actor_id"), 8),
        read_agent_loops(&sup.db, agent_id),
    );

    let keyed = keyed_res.unwrap_or_default();
    let state_json = keyed
        .first()
        .and_then(|r| r.as_ref())
        .map(|r| r.record.clone())
        .unwrap_or_else(|| json!({ "agent_id": agent_id }));
    let goals_md = keyed
        .get(1)
        .and_then(|r| r.as_ref())
        .and_then(|r| r.record.get("body_markdown"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let memory_md = keyed
        .get(2)
        .and_then(|r| r.as_ref())
        .and_then(|r| r.record.get("body_markdown"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let prior_journal = keyed
        .get(3)
        .and_then(|r| r.as_ref())
        .and_then(|r| r.record.get("body_markdown"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let kpi_targets_raw = keyed
        .get(4)
        .and_then(|r| r.as_ref())
        .and_then(|r| r.record.get("body_markdown"))
        .and_then(Value::as_str);

    let (node, apps, papercuts, aut_state, repo_workflow_pulse) = tokio::join!(
        probe_lastdb_node(),
        probe_lastdb_apps(),
        probe_papercuts(),
        read_autonomy_state(&sup.db),
        collect_agent_repo_workflow_pulse(&state_json),
    );

    let open_items = open_work_res.unwrap_or_default();
    let item_ids: Vec<&str> = open_items.iter().map(crate::work_index::item_id).collect();
    let runs_map = crate::work_index::worker_runs_for(&sup.db, &item_ids)
        .await
        .unwrap_or_default();

    let mut work_lines = Vec::new();
    for w in open_items.iter().take(20) {
        let iid = crate::work_index::item_id(w);
        let st = w
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let owner = w
            .record
            .get("owner_agent")
            .and_then(Value::as_str)
            .unwrap_or("");
        let dom = w.record.get("domain").and_then(Value::as_str).unwrap_or("");
        let title = w.record.get("title").and_then(Value::as_str).unwrap_or("");
        let run = runs_map.get(iid);
        let stage = run
            .and_then(|r| r.record.get("exec_stage"))
            .and_then(Value::as_str)
            .unwrap_or("untracked");
        let pr_url = run
            .and_then(|r| r.record.get("pr_url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let err = run
            .and_then(|r| r.record.get("last_error"))
            .and_then(Value::as_str)
            .unwrap_or("");
        work_lines.push(format!(
            "- `{}` [status=`{}` · stage=`{}` · owner=`{}` · repo=`{}`{}{}] {}{}",
            iid,
            st,
            stage,
            owner,
            dom,
            if pr_url.is_empty() {
                String::new()
            } else {
                format!(" · pr={}", pr_url)
            },
            "",
            title,
            if err.is_empty() {
                String::new()
            } else {
                format!(" (last_error: {})", truncate_chars(err, 140))
            }
        ));
    }

    let shipped_summary = shipped_res
        .ok()
        .and_then(|s| serde_json::to_string_pretty(&s["summary"]).ok())
        .unwrap_or_else(|| "{}".to_string());

    let recent_ledger_txt = ledger_res
        .unwrap_or_default()
        .iter()
        .map(|a| {
            format!(
                "- {} `{}`: {}",
                a.record
                    .get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                a.record
                    .get("action_type")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                a.record
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let roi_summary = crate::autonomy::summarize_subsystem_effectiveness(&open_items, &aut_state);
    let kpi_scorecard_section = if is_kpi_exec {
        let targets = crate::kpi_targets::parse_kpi_targets_doc(kpi_targets_raw);
        let scorecard =
            crate::kpi_targets::evaluate_kpi_scorecard(&targets, &open_items, &papercuts, &apps);
        format!(
            "=== COMPANY KPI SCORECARD (HARD NUMERIC TARGETS VS LIVE ACTUALS) ===\n\
             Score: `{}/{}` KPIs passing (thresholds from `CEO/kpi-targets`)\n{}\n\n",
            scorecard.met_count, scorecard.total_count, scorecard.markdown_table
        )
    } else {
        String::new()
    };

    let build_wakeup_prompt = |consulted: &[(String, String, String)]| -> String {
        let consult_block = if consulted.is_empty() {
            "If you need live input from a colleague (`CTO`, `COO`, `CEO`, or a Domain Guardian), emit `[[CONSULT: <AGENT_ID> | <specific question>]]` on its own line (up to 2 colleagues).".to_string()
        } else {
            consulted
                .iter()
                .map(|(p, q, a)| format!("--- CONSULTED `{}` (Q: {}) ---\n{}", p, q, a))
                .collect::<Vec<_>>()
                .join("\n\n")
        };

        format!(
            "You are `{}` in LastCorp waking up for your scheduled self-loop `{}` (mode=`{}`, cadence=`{}`, run `#{}`).\n\n\
             === YOUR SELF-AUTHORED WAKEUP PROMPT ===\n{}\n\n\
             === LONGITUDINAL LOOP JOURNAL (PAST WAKEUPS & KPI BASELINES) ===\n{}\n\n\
             {}\
             === SUBSYSTEM EFFECTIVENESS & SELF-REGULATION SCORECARD ===\n{}\n\n\
             === LIVE INFRASTRUCTURE, KPI & AUTONOMY TELEMETRY ===\n\
             (Collected directly on the host by the LastCorp supervisor right before this wakeup — evaluate these live facts directly; do NOT claim socket or network permission errors.)\n\
             - Primary Node: serving=`{}` · build=`{}` · cloud_sync=`{}` · requests=`{}` · slowest_ms=`{:.1}`\n\
             - Installed Apps: `{}` healthy ({}) · degraded=`{}`\n\
             - Papercuts KPI: `{}` open total (`{}` open P0/P1) · `{}` fixed/verified\n\
             - Open P0/P1 Papercuts:\n{}\n\
             - Autonomy Engine: enabled=`{}` · auto_dispatch_workers=`{}` · auto_triage_papercuts=`{}` · recursive_self_improve=`{}` · calls_today=`{}`\n\
             - Owned / Active GitHub Repositories & Main Workflows:\n{}\n\
             - Shipped Delivery Summary:\n{}\n\n\
             === OPEN / IN-FLIGHT / STALLED WORK ITEMS ({}) ===\n{}\n\n\
             === YOUR GOALS & WORKING MEMORY ===\nGoals:\n{}\n\nWorking Memory:\n{}\n\nRecent Actions:\n{}\n\n\
             === COLLEAGUE CONSULTATION ===\n{}\n\n\
             {}\n\
             5. FOUNDER NOTIFICATION (OPTIONAL — ONLY emit when a KPI shifted meaningfully, you self-regulated a noisy subsystem, work shipped/stalled, or Founder attention is needed; omit on quiet steady-state checks):\n\
                `[[NOTIFY_FOUNDER: <concise 1-3 sentence executive update>]]`\n\n\
             INSTRUCTIONS FOR THIS WAKEUP:\n\
             1. Evaluate your self-authored prompt AND the Subsystem Effectiveness Scorecard above against your longitudinal journal.\n\
             2. SELF-REGULATE: If any subsystem (such as `recursive_self_improve` or a bloated `rsi-*` queue) is consuming calls without real product KPI progress, immediately tune it (`[[TUNE_AUTONOMY: ...]]`) and retire noisy items (`[[RETIRE_WORK: ...]]`). A green main run or an old upstream-fix claim does not qualify the original symptom. Record exact original command/environment/source/result for explicit native qualification; do not reclose a newer or reopened papercut.\n\
             3. If you want to evolve your `self_prompt` with updated KPI baselines/targets or adjust your cadence for the next wakeup, emit `[[SELF_LOOP: id={} | every={} | prompt=<updated self-authored prompt with latest KPI baseline>]]`.\n\
             4. Write a concise, factual wakeup report (3–8 lines) for `{}/loop-journal`.",
            agent_id,
            wakeup.loop_id,
            wakeup.mode,
            wakeup.cadence_label,
            wakeup.run_count + 1,
            wakeup.self_prompt,
            if prior_journal.trim().is_empty() {
                "*(First run of this loop — establish initial KPI baseline.)*"
            } else {
                prior_journal
            },
            kpi_scorecard_section,
            roi_summary,
            node.serving,
            node.build,
            node.cloud_sync,
            node.total_requests,
            node.slowest_ms,
            apps.active_healthy.len(),
            apps.active_healthy.join(", "),
            if apps.degraded.is_empty() { "none".to_string() } else { apps.degraded.join(", ") },
            papercuts.open_total,
            papercuts.high_sev_items.len(),
            papercuts.fixed_or_verified,
            if papercuts.high_sev_items.is_empty() {
                "  (zero open P0/P1 papercuts)".to_string()
            } else {
                papercuts
                    .high_sev_items
                    .iter()
                    .map(|l| format!("  - {}", l))
                    .collect::<Vec<_>>()
                    .join("\n")
            },
            aut_state.autonomy_enabled,
            aut_state.auto_dispatch_workers,
            aut_state.auto_triage_papercuts,
            aut_state.recursive_self_improve,
            aut_state.calls_today,
            repo_workflow_pulse,
            shipped_summary,
            open_items.len(),
            if work_lines.is_empty() { "- None open.".to_string() } else { work_lines.join("\n") },
            truncate_chars(goals_md, 1000),
            truncate_chars(memory_md, 1200),
            if recent_ledger_txt.is_empty() { "- None." } else { &recent_ledger_txt },
            consult_block,
            directive_prompt_instructions(agent_id, &all_loops),
            wakeup.loop_id,
            wakeup.cadence_label,
            agent_id,
        )
    };

    let tier = if agent_id == "CEO" || agent_id == "CTO" {
        "normal"
    } else {
        "fast"
    };

    let first_prompt = build_wakeup_prompt(&[]);
    let (summary_text, route_label, receipts) = match sup.router.dispatch(agent_id, tier, &first_prompt, 65_000).await {
        Ok(mut res) => {
            let consults = extract_consult_pairs(&res.reply, agent_id);
            if !consults.is_empty() {
                let mut peers = Vec::new();
                for (peer_id, q) in consults.into_iter().take(2) {
                    if let Ok(ans) = sup.consult_peer_agent(agent_id, &peer_id, &q).await {
                        peers.push((peer_id, q, ans));
                    }
                }
                if !peers.is_empty() {
                    let second_prompt = build_wakeup_prompt(&peers);
                    if let Ok(res2) = sup.router.dispatch(agent_id, tier, &second_prompt, 65_000).await {
                        res = res2;
                    }
                }
            }
            let (clean, dirs) = parse_agent_directives(&res.reply);
            let recs = execute_agent_directives(sup, agent_id, &dirs, true).await;
            let rlabel = format!("{}/{}", res.selected_provider, res.selected_model);
            (clean, rlabel, recs)
        }
        Err(e) => (
            format!(
                "Deterministic KPI snapshot (LLM unavailable: {}): node serving={}, open_papercuts={} ({} P0/P1), open_work={}, autonomy_enabled={}",
                e,
                node.serving,
                papercuts.open_total,
                papercuts.high_sev_items.len(),
                open_items.len(),
                aut_state.autonomy_enabled
            ),
            "deterministic".to_string(),
            Vec::new(),
        ),
    };

    let now_iso = now_rfc3339();
    let actions_line = if receipts.is_empty() {
        String::new()
    } else {
        format!("\n- **Directives Executed**: {}", receipts.join(" · "))
    };
    let entry_header = format!(
        "### `{}` · Run #{} ({} via `{}`){}\n{}",
        wakeup.loop_id,
        wakeup.run_count + 1,
        now_iso,
        route_label,
        actions_line,
        summary_text
    );

    let mut journal_sections: Vec<String> = vec![entry_header];
    if !prior_journal.trim().is_empty() {
        for old in prior_journal
            .split("\n\n---\n\n")
            .take(MAX_JOURNAL_ENTRIES - 1)
        {
            let trimmed = old.trim();
            if !trimmed.is_empty() {
                journal_sections.push(trimmed.to_string());
            }
        }
    }
    let updated_journal = journal_sections.join("\n\n---\n\n");
    let _ = sup
        .db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            agent_id,
            Some(LOOP_JOURNAL_DOC_SLUG),
            |_| {
                json!({
                    "owner_id": agent_id,
                    "doc_slug": LOOP_JOURNAL_DOC_SLUG,
                    "title": format!("{} — Self-Loop KPI & Execution Journal", agent_id),
                    "doc_kind": "journal",
                    "body_markdown": updated_journal,
                    "updated_by_agent": agent_id,
                    "updated_at": now_iso,
                })
            },
        )
        .await;

    let _ = state_json;
    let first_line = summary_text
        .lines()
        .next()
        .unwrap_or("Completed self-wakeup");
    let _ = sup
        .log_ledger(
            agent_id,
            "SELF_WAKEUP_EXECUTED",
            &wakeup.loop_id,
            "ok",
            &format!(
                "Ran self-loop `{}` (#{} via `{}`): {}",
                wakeup.loop_id,
                wakeup.run_count + 1,
                route_label,
                truncate_chars(first_line, 120)
            ),
            json!({
                "agent_id": agent_id,
                "loop_id": wakeup.loop_id,
                "run_number": wakeup.run_count + 1,
                "route": route_label,
                "directives_executed": receipts,
            }),
        )
        .await;

    json!({
        "agent_id": agent_id,
        "loop_id": wakeup.loop_id,
        "run_number": wakeup.run_count + 1,
        "route": route_label,
        "summary": summary_text,
        "directives_executed": receipts,
        "executed_at": now_iso,
    })
}

fn extract_consult_pairs(reply: &str, self_id: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in reply.lines() {
        if let Some(start) = line.find("[[CONSULT:") {
            let rest = &line[start + "[[CONSULT:".len()..];
            if let Some(end) = rest.find("]]") {
                if let Some((peer, q)) = rest[..end].split_once('|') {
                    let p = peer.trim();
                    let q = q.trim();
                    if !p.is_empty() && !q.is_empty() && p != self_id {
                        out.push((p.to_string(), q.to_string()));
                    }
                }
            }
        }
    }
    out
}

fn format_pulse_main_runs_summary(pulse: &crate::github_budget::RepoMainPulse) -> Option<String> {
    if pulse.workflow_runs.is_empty() {
        if pulse.status_check_rollup.is_empty() {
            return None;
        }
        return Some(format!(
            "main rollup={} (branch={}, sha={})",
            pulse.status_check_rollup.to_ascii_lowercase(),
            pulse.default_branch,
            pulse.head_oid.chars().take(7).collect::<String>()
        ));
    }
    let items: Vec<String> = pulse
        .workflow_runs
        .iter()
        .take(3)
        .map(|r| {
            let verdict = if r.status.eq_ignore_ascii_case("completed") && !r.conclusion.is_empty()
            {
                r.conclusion.to_ascii_lowercase()
            } else {
                r.status.to_ascii_lowercase()
            };
            format!("{}={}", r.workflow_name, verdict)
        })
        .collect();
    let suffix = if pulse.unchanged_green {
        " [unchanged green]"
    } else {
        ""
    };
    Some(format!("main runs [{}]{}", items.join(", "), suffix))
}

async fn fetch_recent_main_runs_summary(repo: &str) -> String {
    let pulses = crate::github_budget::fetch_repos_main_pulse_batched(&[repo.to_string()]).await;
    if let Some(summary) = pulses.get(repo).and_then(format_pulse_main_runs_summary) {
        return summary;
    }
    if crate::github_budget::rest_budget_low().await {
        return "main workflows: skipped (rest budget low)".to_string();
    }
    let endpoint = format!("repos/{}/actions/runs?branch=main&per_page=5", repo);
    let Some(resp) = crate::github_budget::gh_rest_get_etag_cached(&endpoint, 6_000).await else {
        return "main workflows: unavailable".to_string();
    };
    let runs = resp
        .get("workflow_runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .or_else(|| resp.as_array().map(Vec::as_slice))
        .unwrap_or(&[]);
    if runs.is_empty() {
        return "main workflows: none".to_string();
    }
    let items: Vec<String> = runs
        .iter()
        .take(3)
        .map(|r| {
            let wf = r
                .get("name")
                .or_else(|| r.get("workflowName"))
                .and_then(Value::as_str)
                .unwrap_or("workflow");
            let st = r.get("status").and_then(Value::as_str).unwrap_or("");
            let conc = r.get("conclusion").and_then(Value::as_str).unwrap_or("");
            let verdict = if st.eq_ignore_ascii_case("completed") && !conc.is_empty() {
                conc
            } else {
                st
            };
            format!("{}={}", wf, verdict)
        })
        .collect();
    format!("main runs [{}]", items.join(", "))
}

async fn collect_agent_repo_workflow_pulse(state_json: &Value) -> String {
    let mut repos: Vec<String> = match state_json.get("owned_repos") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty() && !r.contains('*') && r.contains('/'))
            .map(String::from)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty() && !r.contains('*') && r.contains('/'))
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    };
    if repos.is_empty() {
        repos = crate::registry_catalog::discover_active_repo_list();
    }
    repos.truncate(8);

    let (pr_map, pulse_map, budget) = tokio::join!(
        crate::probes::probe_github_prs_batched(&repos),
        crate::github_budget::fetch_repos_main_pulse_batched(&repos),
        crate::github_budget::get_rate_limit_snapshot(),
    );

    let mut lines = Vec::new();
    for repo in &repos {
        let wf_summary = match pulse_map.get(repo).and_then(format_pulse_main_runs_summary) {
            Some(summary) => summary,
            None => fetch_recent_main_runs_summary(repo).await,
        };
        let open_prs = pr_map.get(repo).map(|v| v.len()).unwrap_or(0);
        lines.push(format!(
            "  - `{}`: open_prs=`{}` · {}",
            repo, open_prs, wf_summary
        ));
    }
    lines.push(format!(
        "  - GitHub API Budget: core=`{}/{}` (used={}, reset={}), graphql=`{}/{}` (used={}, reset={}), etag_304_hits=`{}`, gql_batches=`{}`, rest_avoided=`{}`",
        budget.core_remaining,
        budget.core_limit,
        budget.core_used,
        budget.core_reset_epoch,
        budget.graphql_remaining,
        budget.graphql_limit,
        budget.graphql_used,
        budget.graphql_reset_epoch,
        budget.cached_etag_hits,
        budget.graphql_batch_calls,
        budget.rest_calls_avoided,
    ));
    lines.join("\n")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}
