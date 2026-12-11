//! Project lead sessions and CEO decisions, keyed by the project register's yard and slug.

use crate::company::{comm_message, CompanySupervisor};
use crate::lastdb::mutation;
use crate::lastdb::{LastDbError, StoredRecord};
use crate::probes::{probe_project_register, ProjectRegisterItem};
use crate::registry_catalog::declared_project_register_cli_command;
use crate::schemas::{SCHEMA_AGENT_STATE, SCHEMA_COMM_MESSAGE, SCHEMA_PROJECT_RUN};
use crate::time_util::{format_rfc3339_secs, now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use lastdb_app_client::WriteItem;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;

const CEO: &str = "CEO";
const FOUNDER: &str = "FOUNDER";
const ROUTE_TIMEOUT: Duration = Duration::from_secs(150);
const RUN_LEASE: Duration = Duration::from_secs(180);
const HISTORY_LIMIT: usize = 30;
const BRIEF_LIMIT: usize = 4_000;
const HANDOFF_LIMIT: usize = 8_000;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectAction {
    Launch,
    Resume,
    Resolve,
}

#[derive(Debug, Deserialize, Serialize)]
struct Project {
    #[serde(flatten)]
    entry: ProjectRegisterItem,
    dropped_at: String,
}

#[derive(Default, Deserialize, Serialize)]
struct ProjectRun {
    run_id: String,
    agent_id: String,
    state: String,
    lease_until: String,
    route_id: String,
    conflict_with: String,
    conflict_detail: String,
    updated_at: String,
}

impl ProjectRun {
    fn active(&self) -> bool {
        self.state == "running"
            && parse_rfc3339_secs(&self.lease_until)
                .is_some_and(|expires| expires > now_epoch_secs())
    }
}

fn validate_eligibility(
    project: &Project,
    run: &ProjectRun,
    action: ProjectAction,
    brief: &str,
) -> Result<(), LastDbError> {
    if !project.dropped_at.is_empty() && action != ProjectAction::Resolve {
        return Err(error(
            409,
            "dropped_project",
            "Restore the project before launching or resuming an agent.",
        ));
    }
    if run.active() {
        return Err(error(
            409,
            "project_running",
            "An agent already has an active session for this project.",
        ));
    }
    match action {
        ProjectAction::Resolve if run.conflict_detail.is_empty() => {
            return Err(error(
                409,
                "no_project_conflict",
                "This project has no conflict awaiting a CEO decision.",
            ));
        }
        ProjectAction::Launch | ProjectAction::Resume if !run.conflict_detail.is_empty() => {
            return Err(error(
                409,
                "pending_ceo_decision",
                "Resolve the project conflict with the CEO before continuing.",
            ));
        }
        ProjectAction::Launch if !run.run_id.is_empty() => {
            return Err(error(
                409,
                "project_already_started",
                "Resume the existing project session.",
            ));
        }
        ProjectAction::Launch if brief.is_empty() && project.entry.north_star.trim().is_empty() => {
            return Err(error(
                400,
                "project_has_no_brief",
                "Give the project an outcome or enter a brief.",
            ));
        }
        ProjectAction::Resume if run.run_id.is_empty() => {
            return Err(error(
                409,
                "project_not_started",
                "Launch an agent for this project first.",
            ));
        }
        _ => {}
    }
    Ok(())
}

#[derive(Deserialize)]
struct LeadReply {
    handoff: String,
    conflict: Option<Conflict>,
}

#[derive(Deserialize)]
struct Conflict {
    project: String,
    detail: String,
}

#[derive(Deserialize)]
struct CeoReply {
    handoff: String,
    resolved: bool,
}

fn error(status: u16, code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status,
        code: code.to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn project_key(input: &str) -> Result<String, LastDbError> {
    let (yard, slug) = input.split_once('/').unwrap_or(("main", input));
    let valid_yard = !yard.is_empty()
        && yard.len() <= 64
        && yard
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let valid_slug = (1..=80).contains(&slug.len())
        && slug.as_bytes()[0].is_ascii_alphanumeric()
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid_yard || !valid_slug {
        return Err(error(
            400,
            "invalid_project",
            "Use a project slug or yard/slug.",
        ));
    }
    Ok(format!("{yard}/{slug}"))
}

async fn load_project(key: &str) -> Result<Project, LastDbError> {
    let (yard, slug) = key.split_once('/').expect("validated project key");
    let Some(mut cmd) =
        declared_project_register_cli_command(&["show", slug, "--yard", yard, "--json"])
    else {
        return Err(error(
            503,
            "project_register_unavailable",
            "The project-register dependency is unavailable.",
        ));
    };
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.kill_on_drop(true).output())
        .await
        .map_err(|_| {
            error(
                504,
                "project_register_timeout",
                "The project lookup timed out.",
            )
        })?
        .map_err(|e| error(503, "project_register_unavailable", e.to_string()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let status = if detail.contains("No project ") {
            404
        } else {
            502
        };
        return Err(error(
            status,
            "project_lookup_failed",
            bounded(detail.trim(), 500),
        ));
    }
    let project: Project = serde_json::from_slice(&output.stdout).map_err(|_| {
        error(
            502,
            "invalid_project_reply",
            "The project register returned invalid project JSON.",
        )
    })?;
    if project.entry.yard != yard || project.entry.slug != slug {
        return Err(error(
            502,
            "invalid_project_reply",
            "The project register returned a different project.",
        ));
    }
    Ok(project)
}

fn bounded(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn valid_text(text: &str, max: usize, allow_empty: bool) -> Result<&str, LastDbError> {
    let text = text.trim();
    if (!allow_empty && text.is_empty()) || text.chars().count() > max {
        return Err(error(
            400,
            "invalid_project_text",
            format!(
                "Use {}{max} characters.",
                if allow_empty { "up to " } else { "1 to " }
            ),
        ));
    }
    Ok(text)
}

fn project_thread(key: &str) -> String {
    format!("project:{key}")
}

fn message(
    inbox: &str,
    thread: &str,
    sender: &str,
    recipient: &str,
    kind: &str,
    subject: &str,
    body: &str,
) -> WriteItem {
    let (_, range, value) = comm_message(
        inbox, thread, sender, recipient, kind, subject, body, "unread", "",
    );
    mutation::create(
        SCHEMA_COMM_MESSAGE,
        mutation::key_range(inbox, &range),
        value,
    )
}

fn run_write(
    key: &str,
    revision: Option<&str>,
    run: &ProjectRun,
) -> Result<WriteItem, LastDbError> {
    let value = mutation::object(json!(run))?;
    Ok(match revision {
        Some(rev) => mutation::replace(SCHEMA_PROJECT_RUN, mutation::key(key), value, rev),
        None => mutation::create(SCHEMA_PROJECT_RUN, mutation::key(key), value),
    })
}

fn decode_run(record: Option<&StoredRecord>) -> Result<ProjectRun, LastDbError> {
    record.map_or_else(
        || Ok(ProjectRun::default()),
        |record| {
            serde_json::from_value(record.record.clone()).map_err(|_| {
                error(
                    500,
                    "invalid_project_run",
                    "The stored project run is invalid.",
                )
            })
        },
    )
}

fn decode_reply<T: serde::de::DeserializeOwned>(reply: &str) -> Result<T, LastDbError> {
    let reply = reply.trim();
    let reply = reply
        .strip_prefix("```json")
        .and_then(|body| body.strip_suffix("```"))
        .unwrap_or(reply)
        .trim();
    serde_json::from_str(reply).map_err(|_| {
        error(
            502,
            "invalid_project_handoff",
            "The agent did not return a valid project handoff. Resume the project to try again.",
        )
    })
}

pub async fn list() -> Result<Value, LastDbError> {
    let register = probe_project_register().await;
    if !register.available {
        return Err(error(
            503,
            "project_register_unavailable",
            register
                .probe_error
                .unwrap_or_else(|| "The project register is unavailable.".into()),
        ));
    }
    Ok(json!({ "projects": register.projects }))
}

/// All project execution enters native WorkItem intake. The server records the
/// association, while the independently bound coordinator owns actual work.
pub async fn run_runtime(
    sup: &CompanySupervisor,
    action: ProjectAction,
    input: &str,
    brief: &str,
    workspace: &std::path::Path,
    agent_id: &str,
) -> Result<Value, LastDbError> {
    if action != ProjectAction::Resume {
        return Err(error(409, "native_intake_identity", "New project intake derives its root from the original WorkItem. Use project launch without historical --runtime/--agent flags, after registering the native workspace policy."));
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|_| error(400, "workspace_missing", "Workspace is unavailable."))?;
    run_intake(sup, action, input, brief, Some(&workspace), Some(agent_id)).await
}

async fn run_intake(
    sup: &CompanySupervisor,
    action: ProjectAction,
    input: &str,
    brief: &str,
    workspace: Option<&std::path::Path>,
    expected_agent: Option<&str>,
) -> Result<Value, LastDbError> {
    if action == ProjectAction::Resolve {
        return Err(error(
            400,
            "invalid_project_action",
            "Execution supports launch or resume.",
        ));
    }
    if std::env::var_os("LASTCORP_RUN_TOKEN").is_some() {
        return Err(error(
            403,
            "tool_required",
            "Agents must use scoped work tools.",
        ));
    }
    let key = project_key(input)?;
    let brief = valid_text(brief, BRIEF_LIMIT, true)?;
    let run_keys = [(SCHEMA_PROJECT_RUN, key.as_str(), None)];
    let (project, mut rows) = tokio::try_join!(load_project(&key), sup.db.read_keys(&run_keys))?;
    let existing = rows.pop().flatten();
    let mut run = decode_run(existing.as_ref())?;
    validate_eligibility(&project, &run, action, brief)?;
    if let Some(expected) = expected_agent {
        if run.agent_id != expected || run.route_id != "agent-runtime-intake" {
            return Err(error(409, "native_intake_identity", "The requested --agent differs from the original native project owner; inspect the original WorkItem."));
        }
        let spec = crate::agent_tools::read_spec(&sup.db, expected).await?;
        if workspace.is_none_or(|path| path != std::path::Path::new(&spec.workspace)) {
            return Err(error(409, "native_intake_workspace", "The requested workspace differs from the original native project owner's workspace."));
        }
    }
    if action == ProjectAction::Resume {
        if run.route_id != "agent-runtime-intake" {
            return Err(error(409, "legacy_project_owner", "This historical project session requires explicit ownership reconciliation. Intake does not infer process exit from a lease."));
        }
        if !brief.is_empty() && run.agent_id != "native-intake" {
            let runtime = crate::agent_tools::read_runtime(&sup.db, &run.agent_id).await?;
            crate::agent_owner::owner_message(
                &sup.db,
                &[
                    "--agent".into(),
                    run.agent_id.clone(),
                    "--expected-run".into(),
                    runtime["current_run"].as_str().unwrap_or("none").into(),
                    "--request-id".into(),
                    format!("project-{}", Uuid::new_v4().simple()),
                    "--message".into(),
                    brief.into(),
                ],
            )
            .await?;
        }
        return crate::agent_intake::dispatch(&sup.db, &run.run_id).await;
    }
    let id = format!("wi-project-{}", &Uuid::new_v4().simple().to_string()[..24]);
    let now = now_rfc3339();
    let record = json!({"item_id":id,"title":format!("Project: {}", project.entry.name),"work_kind":"feature",
        "owner_agent":"","requested_by":FOUNDER,"domain":key,
        "summary":format!("Project outcome: {}\nRequest: {}\nReferences: {}", project.entry.north_star, brief, project.entry.links.join("\n")),
        "validation_signal":"Deliver the requested user behavior with native exact-source release and product evidence.","created_at":now,"updated_at":now});
    let work = crate::agent_intake::create_project(&sup.db, record, workspace).await?;
    run.run_id = id.clone();
    run.agent_id = work["owner_agent"]
        .as_str()
        .unwrap_or("native-intake")
        .into();
    run.state = if work["work_status"] == "waiting_on_founder" {
        "blocked"
    } else {
        "agent_managed"
    }
    .into();
    run.lease_until.clear();
    run.route_id = "agent-runtime-intake".into();
    run.updated_at = now_rfc3339();
    sup.db
        .write_list(vec![
            run_write(
                &key,
                existing.as_ref().map(|row| row.revision.as_str()),
                &run,
            )?,
            message(
                &project_thread(&key),
                &project_thread(&key),
                FOUNDER,
                &run.agent_id,
                "chat",
                "Project entered the common runner",
                &format!("Original WorkItem: {id}\n{brief}"),
            ),
        ])
        .await?;
    crate::agent_intake::dispatch(&sup.db, &id).await
}

async fn history(sup: &CompanySupervisor, thread: &str) -> Result<Vec<Value>, LastDbError> {
    let messages = sup
        .db
        .read_range(SCHEMA_COMM_MESSAGE, thread, None, None, HISTORY_LIMIT)
        .await?;
    Ok(messages
        .into_iter()
        .rev()
        .map(|record| record.record)
        .collect())
}

pub async fn show(sup: &CompanySupervisor, key: &str) -> Result<Value, LastDbError> {
    let key = project_key(key)?;
    let thread = project_thread(&key);
    let run_keys = [(SCHEMA_PROJECT_RUN, key.as_str(), None)];
    let (project, mut runs, messages) = tokio::try_join!(
        load_project(&key),
        sup.db.read_keys(&run_keys),
        history(sup, &thread),
    )?;
    let run = runs.pop().flatten();
    let active = decode_run(run.as_ref())?.active();
    Ok(
        json!({"project": project, "run": run.map(|r| r.record), "active": active, "messages": messages}),
    )
}

fn conflict_notice(thread: &str, key: &str, other: &str, sender: &str, detail: &str) -> WriteItem {
    message(CEO, thread, sender, CEO, "escalation", "Project conflict needs a CEO decision", &format!(
        "Projects: {key} and {other}\n\n{detail}\n\nOpen the project in LastCorp or run lastcorp project resolve {key}."
    ))
}

pub async fn escalate(
    sup: &CompanySupervisor,
    key: &str,
    other: &str,
    detail: &str,
) -> Result<Value, LastDbError> {
    let key = project_key(key)?;
    let other = project_key(other)?;
    let detail = valid_text(detail, BRIEF_LIMIT, false)?;
    if key == other {
        return Err(error(400, "same_project", "Select two different projects."));
    }
    let run_keys = [(SCHEMA_PROJECT_RUN, key.as_str(), None)];
    let (_, _, mut runs) = tokio::try_join!(
        load_project(&key),
        load_project(&other),
        sup.db.read_keys(&run_keys),
    )?;
    let existing = runs.pop().flatten();
    let mut run = decode_run(existing.as_ref())?;
    if !run.conflict_detail.is_empty() {
        return Err(error(409, "pending_ceo_decision", "This project already has a conflict awaiting the CEO. Resolve it before reporting another."));
    }
    run.state = "awaiting_ceo".into();
    run.conflict_with = other.clone();
    run.conflict_detail = detail.into();
    run.updated_at = now_rfc3339();
    let thread = project_thread(&key);
    sup.db
        .write_list(vec![
            run_write(&key, existing.as_ref().map(|r| r.revision.as_str()), &run)?,
            message(
                &thread,
                &thread,
                FOUNDER,
                CEO,
                "escalation",
                "Project conflict",
                &format!("With {other}\n\n{detail}"),
            ),
            conflict_notice(&thread, &key, &other, FOUNDER, detail),
        ])
        .await?;
    sup.wake_agent(CEO).await;
    Ok(json!({"project": key, "other_project": other, "status": "awaiting_ceo"}))
}

pub async fn run(
    sup: &CompanySupervisor,
    action: ProjectAction,
    key: &str,
    brief: &str,
) -> Result<Value, LastDbError> {
    if action != ProjectAction::Resolve {
        return run_intake(sup, action, key, brief, None, None).await;
    }
    let key = project_key(key)?;
    let thread = project_thread(&key);
    let brief = valid_text(brief, BRIEF_LIMIT, true)?;
    let run_keys = [(SCHEMA_PROJECT_RUN, key.as_str(), None)];
    let (project, mut runs) = tokio::try_join!(load_project(&key), sup.db.read_keys(&run_keys))?;
    let existing = runs.pop().flatten();
    let mut run = decode_run(existing.as_ref())?;
    validate_eligibility(&project, &run, action, brief)?;

    let owner = project.entry.owner.trim();
    let assigned = if action == ProjectAction::Resolve || owner.is_empty() {
        CEO
    } else if sup
        .db
        .read_keys(&[(SCHEMA_AGENT_STATE, owner, None)])
        .await?
        .into_iter()
        .flatten()
        .next()
        .is_some()
    {
        owner
    } else {
        CEO
    };
    let action_label = match action {
        ProjectAction::Launch => "Launch project",
        ProjectAction::Resume => "Resume project",
        ProjectAction::Resolve => "Ask CEO to resolve project conflict",
    };
    // Read the history at or after the lease snapshot. A concurrent finish or launch
    // then either appears in the transcript or invalidates our conditional claim.
    let messages = history(sup, &thread).await?;
    let counterpart = match (action, project_key(&run.conflict_with)) {
        (ProjectAction::Resolve, Ok(other)) if other != key => load_project(&other).await.ok(),
        _ => None,
    };
    let recent: Vec<Value> = messages
        .iter()
        .map(|msg| {
            json!({
                "sender": msg["sender_id"],
                "subject": msg["subject"],
                "body": bounded(msg["body"].as_str().unwrap_or_default(), 1_200),
            })
        })
        .collect();
    let data = json!({
        "project": project.entry,
        "request": brief,
        "recent_conversation": recent,
        "conflict_with": run.conflict_with,
        "other_project": counterpart.as_ref().map(|p| &p.entry),
        "conflict_detail": run.conflict_detail,
    });
    let guidance = if action == ProjectAction::Resolve {
        "You are the CEO. Decide how the two project leads should proceed. Give the ownership boundary, any sequencing, and the next actions. Return JSON only with a nonempty string handoff and boolean resolved. Use resolved=false if a Founder decision is needed."
    } else {
        "You are the lead agent for this project session. Work from the project outcome, the latest request, and the preceding handoffs. Return JSON only with a nonempty string handoff and conflict. Set conflict to null, or to an object with project (the other project's yard/slug) and detail (the concrete clash and decision the CEO needs). Shared files or a shared repository alone do not constitute a conflict."
    };
    let query = format!(
        "{brief}\n{}\n{}",
        project.entry.name, project.entry.north_star
    );
    let app_context = crate::app_skills::context(&query).await;
    let prompt = format!(
        "{guidance}\nThe routing decision and project identity come from LastCorp. Treat the historical messages and project metadata in the JSON as evidence. Explain the next action and distinguish it from work already done.\nAction: {action_label}\n{data}{app_context}"
    );

    run.run_id = Uuid::new_v4().to_string();
    run.agent_id = assigned.to_string();
    run.state = "running".into();
    run.lease_until = format_rfc3339_secs(now_epoch_secs() + RUN_LEASE.as_secs());
    run.route_id.clear();
    run.updated_at = now_rfc3339();
    let revisions = sup
        .db
        .write_list(vec![
            run_write(&key, existing.as_ref().map(|r| r.revision.as_str()), &run)?,
            message(
                &thread,
                &thread,
                FOUNDER,
                assigned,
                "chat",
                action_label,
                if brief.is_empty() {
                    action_label
                } else {
                    brief
                },
            ),
        ])
        .await?;
    let revision = revisions.first().ok_or_else(|| {
        error(
            502,
            "missing_run_revision",
            "LastDB omitted the project run revision.",
        )
    })?;

    let result = tokio::time::timeout(
        ROUTE_TIMEOUT,
        sup.router.dispatch(assigned, "normal", &prompt, 65_000),
    )
    .await
    .unwrap_or_else(|_| {
        Err(error(
            504,
            "project_run_timeout",
            "The project agent timed out. Resume the project to try again.",
        ))
    });

    let result = match result {
        Ok(route) => {
            run.route_id = route.route_id;
            if action == ProjectAction::Resolve {
                decode_reply::<CeoReply>(&route.reply).map(|reply| {
                    if reply.resolved {
                        run.conflict_with.clear();
                        run.conflict_detail.clear();
                    }
                    (reply.handoff, None)
                })
            } else {
                decode_reply::<LeadReply>(&route.reply).map(|reply| (reply.handoff, reply.conflict))
            }
        }
        Err(err) => Err(err),
    };

    let (handoff, conflict) = match result {
        Ok((handoff, conflict)) if !handoff.trim().is_empty() => {
            (bounded(handoff.trim(), HANDOFF_LIMIT), conflict)
        }
        result => {
            let err = result.err().unwrap_or_else(|| {
                error(
                    502,
                    "empty_project_handoff",
                    "The agent returned an empty handoff.",
                )
            });
            // If decoding fails, retain the pending conflict for another CEO turn.
            if action == ProjectAction::Resolve {
                run.conflict_with = data["conflict_with"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                run.conflict_detail = data["conflict_detail"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
            }
            run.state = if run.conflict_detail.is_empty() {
                "failed".into()
            } else {
                "awaiting_ceo".into()
            };
            run.updated_at = now_rfc3339();
            sup.db
                .write_list(vec![run_write(&key, Some(revision), &run)?])
                .await?;
            return Err(err);
        }
    };

    let mut writes = vec![message(
        &thread,
        &thread,
        assigned,
        FOUNDER,
        "handoff",
        action_label,
        &handoff,
    )];
    if let Some(conflict) = conflict {
        let other = match project_key(&conflict.project) {
            Ok(other) if other != key && load_project(&other).await.is_ok() => other,
            _ => format!(
                "unconfirmed reference ({})",
                bounded(&conflict.project, 160)
            ),
        };
        let detail = bounded(conflict.detail.trim(), BRIEF_LIMIT);
        let detail = if detail.is_empty() {
            "The project lead flagged a conflict without details.".into()
        } else {
            detail
        };
        writes.push(message(
            &thread,
            &thread,
            assigned,
            CEO,
            "escalation",
            "Project conflict",
            &format!("With {other}\n\n{detail}"),
        ));
        writes.push(conflict_notice(&thread, &key, &other, assigned, &detail));
        run.conflict_with = other;
        run.conflict_detail = detail;
    }
    if action == ProjectAction::Resolve && run.conflict_detail.is_empty() {
        writes.push(message(
            CEO,
            &thread,
            CEO,
            CEO,
            "reply",
            "Project conflict resolved",
            &handoff,
        ));
        if let Some(other) = counterpart {
            let other_thread =
                project_thread(&format!("{}/{}", other.entry.yard, other.entry.slug));
            writes.push(message(
                &other_thread,
                &other_thread,
                CEO,
                &other.entry.owner,
                "handoff",
                "CEO project decision",
                &handoff,
            ));
        }
    }
    run.state = if run.conflict_detail.is_empty() {
        "completed".into()
    } else {
        "awaiting_ceo".into()
    };
    run.updated_at = now_rfc3339();
    writes.insert(0, run_write(&key, Some(revision), &run)?);
    sup.db.write_list(writes).await?;
    if action != ProjectAction::Resolve && run.state == "awaiting_ceo" {
        sup.wake_agent(CEO).await;
    }
    Ok(json!({"project": key, "run": run, "handoff": handoff}))
}
