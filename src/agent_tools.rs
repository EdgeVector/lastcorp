//! Agent-owned work and delegation. The caller identity is supplied by the run's
//! authenticated transport, never by model-provided tool arguments.

use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{
    SCHEMA_AGENT_DOC, SCHEMA_AGENT_REGISTRY, SCHEMA_AGENT_STATE, SCHEMA_COMM_MESSAGE,
    SCHEMA_WORK_ITEM,
};
use crate::time_util::{format_rfc3339_millis, inv_ts_range_key, now_epoch_ms, now_rfc3339};
use lastdb_app_client::{Key, Write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use uuid::Uuid;

pub const WORK_KIND: &str = "agent_managed";
pub const RUNTIME_WORKFLOW: &str = "agent-runtime";
pub const RUNTIME_SLUG: &str = "runtime";
pub const CHECKPOINT_SLUG: &str = "runtime-checkpoint";
const MAX_CHILDREN: usize = 16;
const MAX_WORK: usize = 64;
const MAX_BODY: usize = 24 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AgentSpec {
    pub agent_id: String,
    pub parent_agent: Option<String>,
    pub root_agent: String,
    pub project: String,
    pub goal: String,
    pub workspace: String,
    pub max_turns: u32,
    pub wall_time_secs: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentContext {
    pub agent_id: String,
    pub run_id: String,
    pub root_agent: String,
    pub project: String,
    pub workspace: String,
    pub max_turns: u32,
    pub wall_time_secs: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolRequest {
    pub request_id: String,
    pub operation: String,
    #[serde(default = "empty_arguments")]
    pub arguments: Value,
}

fn empty_arguments() -> Value {
    json!({})
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum ToolEffect {
    Spawn { agent_id: String },
    Stop { agent_id: String },
    Wait { children: Vec<String> },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolReply {
    pub result: Value,
    pub effect: Option<ToolEffect>,
}

fn error(status: u16, code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn identifier(value: &str, label: &str) -> Result<(), LastDbError> {
    if value.is_empty()
        || value.len() > 80
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
    {
        return Err(error(
            400,
            "invalid_identifier",
            format!("{label} must use 1-80 letters, digits, - _ . or :"),
        ));
    }
    Ok(())
}

fn text(args: &Value, name: &str, max: usize) -> Result<String, LastDbError> {
    let value = args.get(name).and_then(Value::as_str).unwrap_or("").trim();
    if value.is_empty() || value.len() > max {
        return Err(error(
            400,
            "invalid_arguments",
            format!("{name} must contain 1-{max} bytes"),
        ));
    }
    Ok(value.to_string())
}

fn optional_text(args: &Value, name: &str, max: usize) -> Result<String, LastDbError> {
    let value = args.get(name).and_then(Value::as_str).unwrap_or("").trim();
    if value.len() > max {
        return Err(error(
            400,
            "invalid_arguments",
            format!("{name} exceeds {max} bytes"),
        ));
    }
    Ok(value.to_string())
}

fn strings(value: Option<&Value>) -> Result<Vec<String>, LastDbError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(error(
            400,
            "invalid_arguments",
            "Expected an array of strings",
        ));
    };
    if items.len() > MAX_CHILDREN {
        return Err(error(
            400,
            "limit_exceeded",
            "At most 16 references are accepted",
        ));
    }
    items
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| error(400, "invalid_arguments", "Expected string references"))
        })
        .collect()
}

fn body(record: &StoredRecord) -> Result<Value, LastDbError> {
    let raw = record
        .record
        .get("body_markdown")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            error(
                409,
                "invalid_runtime_record",
                "Runtime document has no body",
            )
        })?;
    let value: Value = serde_json::from_str(raw).map_err(|_| {
        error(
            409,
            "invalid_runtime_record",
            "Runtime document is not valid JSON",
        )
    })?;
    if !value.is_object() {
        return Err(error(
            409,
            "invalid_runtime_record",
            "Runtime document must be a JSON object",
        ));
    }
    Ok(value)
}

fn doc_record(owner: &str, slug: &str, value: &Value, actor: &str) -> Result<Value, LastDbError> {
    let raw =
        serde_json::to_string(value).map_err(|e| error(400, "invalid_arguments", e.to_string()))?;
    if raw.len() > MAX_BODY {
        return Err(error(
            413,
            "runtime_record_too_large",
            "Keep runtime documents below 24 KiB; use external result references",
        ));
    }
    Ok(json!({
        "owner_id":owner,"doc_slug":slug,"title":format!("Agent runtime / {slug}"),
        "doc_kind":"agent-runtime","body_markdown":raw,
        "updated_by_agent":actor,"updated_at":now_rfc3339()
    }))
}

fn doc_write(
    owner: &str,
    slug: &str,
    value: &Value,
    actor: &str,
    existing: Option<&StoredRecord>,
) -> Result<Write, LastDbError> {
    let mut record = existing
        .map(|r| r.record.clone())
        .unwrap_or_else(|| json!({}));
    let updated = doc_record(owner, slug, value, actor)?;
    for (key, value) in updated.as_object().expect("document object") {
        record[key] = value.clone();
    }
    Ok(match existing {
        Some(cur) => Write::replace(
            SCHEMA_AGENT_DOC,
            Key::hash_range(owner, slug),
            record,
            &cur.revision,
        ),
        None => Write::create(SCHEMA_AGENT_DOC, Key::hash_range(owner, slug), record),
    })
}

async fn doc(
    db: &LastDbClient,
    owner: &str,
    slug: &str,
) -> Result<Option<StoredRecord>, LastDbError> {
    Ok(db
        .read_keys(&[(SCHEMA_AGENT_DOC, owner, Some(slug))])
        .await?
        .into_iter()
        .next()
        .flatten())
}

pub fn is_managed_work(value: &Value) -> bool {
    value.get("work_kind").and_then(Value::as_str) == Some(WORK_KIND)
}

pub fn is_managed_agent(value: &Value) -> bool {
    value.get("current_workflow").and_then(Value::as_str) == Some(RUNTIME_WORKFLOW)
        || value.get("tier").and_then(Value::as_str) == Some("runtime")
        || value
            .get("Capabilities")
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|s| s.as_str() == Some(RUNTIME_WORKFLOW)))
}

pub(crate) fn validate_spec(spec: &AgentSpec) -> Result<(), LastDbError> {
    identifier(&spec.agent_id, "agent_id")?;
    identifier(&spec.root_agent, "root_agent")?;
    if let Some(parent) = &spec.parent_agent {
        identifier(parent, "parent_agent")?;
    }
    if spec.goal.trim().is_empty()
        || spec.goal.len() > 8000
        || spec.project.len() > 256
        || spec.workspace.len() > 4096
        || !Path::new(&spec.workspace).is_absolute()
        || !(1..=32).contains(&spec.max_turns)
        || !(10..=1800).contains(&spec.wall_time_secs)
    {
        return Err(error(
            400,
            "invalid_agent_spec",
            "Use an absolute workspace, a bounded goal, 1-32 turns, and 10-1800 seconds per turn",
        ));
    }
    Ok(())
}

fn agent_writes(spec: &AgentSpec, ancestors: &[String]) -> Result<Vec<Write>, LastDbError> {
    validate_spec(spec)?;
    let now = now_rfc3339();
    let runtime = json!({"spec":spec,"status":"ready","summary":"","result":"",
        "children":[],"work_ids":[],"ancestors":ancestors,"turns_remaining":spec.max_turns,
        "turns_used":0,"budget_returned":false,"stop_requested":false,"updated_at":now});
    Ok(vec![
        Write::create(
            SCHEMA_AGENT_REGISTRY,
            Key::hash(&spec.agent_id),
            json!({
                "AgentID":spec.agent_id,"Role":"Project agent","Capabilities":[RUNTIME_WORKFLOW],
                "DomainOwnership":[spec.project],"Status":"PAUSED","CreatedAt":now
            }),
        ),
        Write::create(
            SCHEMA_AGENT_STATE,
            Key::hash(&spec.agent_id),
            json!({
                "agent_id":spec.agent_id,"title":"Project agent","tier":"runtime",
                "manager_id":spec.parent_agent.as_deref().unwrap_or("FOUNDER"),"mission":spec.goal,
                "current_focus":spec.goal,"current_workflow":RUNTIME_WORKFLOW,"health_signal":"ready",
                "last_signal_summary":"Awaiting managed execution","cadence_seconds":"0",
                "peers_json":"[]","owned_repos_json":"[]","last_heartbeat_at":now,"cycle_count":"0"
            }),
        ),
        doc_write(
            &spec.agent_id,
            RUNTIME_SLUG,
            &runtime,
            spec.parent_agent.as_deref().unwrap_or(&spec.agent_id),
            None,
        )?,
    ])
}

pub async fn read_runtime(db: &LastDbClient, id: &str) -> Result<Value, LastDbError> {
    identifier(id, "agent_id")?;
    let record = doc(db, id, RUNTIME_SLUG)
        .await?
        .ok_or_else(|| error(404, "agent_not_found", format!("No runtime agent {id}")))?;
    body(&record)
}

pub async fn read_spec(db: &LastDbClient, id: &str) -> Result<AgentSpec, LastDbError> {
    let runtime = read_runtime(db, id).await?;
    serde_json::from_value(runtime.get("spec").cloned().unwrap_or(Value::Null)).map_err(|_| {
        error(
            409,
            "invalid_runtime_record",
            "Runtime agent spec is invalid",
        )
    })
}

/// A bounded owned tree, deepest descendants first. Each edge is checked before
/// cancellation is allowed to follow it, so a corrupt reference cannot stop a peer.
async fn subtree(
    db: &LastDbClient,
    id: &str,
) -> Result<Vec<(String, StoredRecord, Value)>, LastDbError> {
    identifier(id, "agent_id")?;
    let mut frontier = vec![(id.to_string(), None::<String>)];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut root = None::<String>;
    while !frontier.is_empty() {
        if out.len() + frontier.len() > 64 {
            return Err(error(
                409,
                "agent_tree_limit",
                "The owned team exceeds its bounded tree limit",
            ));
        }
        let keys: Vec<_> = frontier
            .iter()
            .map(|(agent, _)| (SCHEMA_AGENT_DOC, agent.as_str(), Some(RUNTIME_SLUG)))
            .collect();
        let records = db.read_keys(&keys).await?;
        let mut next = Vec::new();
        for ((agent, parent), record) in frontier.into_iter().zip(records) {
            if !seen.insert(agent.clone()) {
                return Err(error(
                    409,
                    "invalid_agent_tree",
                    "Agent ownership contains a cycle or duplicate child",
                ));
            }
            let record = record
                .ok_or_else(|| error(409, "invalid_agent_tree", "An owned child is missing"))?;
            let value = body(&record)?;
            let team = value["spec"]["root_agent"]
                .as_str()
                .ok_or_else(|| error(409, "invalid_agent_tree", "Agent has no root identity"))?;
            if value["spec"]["agent_id"].as_str() != Some(agent.as_str())
                || root.as_ref().is_some_and(|expected| expected != team)
                || parent.as_ref().is_some_and(|expected| {
                    value["spec"]["parent_agent"].as_str() != Some(expected.as_str())
                })
            {
                return Err(error(
                    409,
                    "invalid_agent_tree",
                    "Agent ownership does not match its stored tree",
                ));
            }
            if root.is_none() {
                root = Some(team.to_string());
            }
            for child in strings(value.get("children"))? {
                next.push((child, Some(agent.clone())));
            }
            out.push((agent, record, value));
        }
        frontier = next;
    }
    out.reverse();
    Ok(out)
}

/// Deepest-first descendants, excluding `id`; useful for cancellation and turn
/// refunds before stopping their parent.
pub async fn descendant_ids(db: &LastDbClient, id: &str) -> Result<Vec<String>, LastDbError> {
    Ok(subtree(db, id)
        .await?
        .into_iter()
        .map(|(agent, _, _)| agent)
        .filter(|agent| agent != id)
        .collect())
}

/// Fence every owned provider before cancellation. Terminal status and turn
/// refunds must wait until the runtime confirms those processes have exited.
pub async fn request_stop_tree(db: &LastDbClient, id: &str) -> Result<Vec<String>, LastDbError> {
    for _ in 0..4 {
        let tree = subtree(db, id).await?;
        let ids = tree.iter().map(|(agent, _, _)| agent.clone()).collect();
        let mut writes = Vec::with_capacity(tree.len());
        for (agent, record, mut value) in tree {
            value["stop_requested"] = json!(true);
            writes.push(doc_write(&agent, RUNTIME_SLUG, &value, id, Some(&record))?);
        }
        match db.write_list(writes).await {
            Ok(_) => return Ok(ids),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        409,
        "conflict",
        "Owned execution changed while requesting its stop; retry before cancellation",
    ))
}

/// Stop a subtree with no launched execution left to reconcile. Only never-run
/// ready agents and already-terminal agents are eligible for this shortcut.
/// Active providers must be reaped and finalized by their owning runtime first.
/// Refunds and runtime records are committed together, deepest children first.
pub async fn stop_tree(db: &LastDbClient, id: &str) -> Result<Vec<String>, LastDbError> {
    for _ in 0..4 {
        let tree = subtree(db, id).await?;
        for (agent, _, value) in &tree {
            let status = value["status"].as_str().unwrap_or("");
            let never_launched = status == "ready"
                && value["turns_used"].as_u64() == Some(0)
                && value["current_run"].is_null();
            if !terminal(status) && !never_launched {
                return Err(error(
                    409,
                    "execution_ownership_unknown",
                    format!(
                        "Agent {agent} may have launched execution; its owning runtime must confirm process exit before finalizing its stop"
                    ),
                ));
            }
        }
        let ids: Vec<String> = tree.iter().map(|(agent, _, _)| agent.clone()).collect();
        let target = tree
            .iter()
            .find(|(agent, _, _)| agent == id)
            .ok_or_else(|| error(409, "invalid_agent_tree", "Stop target is missing"))?;
        let ancestors = strings(target.2.get("ancestors"))?;
        let team = target.2["spec"]["root_agent"].clone();
        let project = target.2["spec"]["project"].clone();
        let mut records: BTreeMap<String, (StoredRecord, Value)> = tree
            .into_iter()
            .map(|(agent, record, value)| (agent, (record, value)))
            .collect();
        let mut keys: Vec<_> = ancestors
            .iter()
            .map(|agent| (SCHEMA_AGENT_DOC, agent.as_str(), Some(RUNTIME_SLUG)))
            .collect();
        keys.extend(
            ids.iter()
                .map(|agent| (SCHEMA_AGENT_STATE, agent.as_str(), None)),
        );
        let snapshots = db.read_keys(&keys).await?;
        for (agent, record) in ancestors
            .iter()
            .zip(snapshots[..ancestors.len()].iter().cloned())
        {
            let record = record
                .ok_or_else(|| error(409, "invalid_agent_tree", "An owning ancestor is missing"))?;
            let value = body(&record)?;
            if value["spec"]["agent_id"].as_str() != Some(agent.as_str())
                || value["spec"]["root_agent"] != team
                || value["spec"]["project"] != project
            {
                return Err(error(
                    409,
                    "invalid_agent_tree",
                    "Stop ancestry belongs to a different team",
                ));
            }
            records.insert(agent.clone(), (record, value));
        }
        let mut changed = HashSet::new();
        for agent in &ids {
            let (_, value) = records.get_mut(agent).expect("collected tree");
            value["stop_requested"] = json!(true);
            if !terminal(value["status"].as_str().unwrap_or("")) {
                value["status"] = json!("stopped");
                value["summary"] = json!("Stopped by owner before provider launch");
            }
            value["updated_at"] = json!(now_rfc3339());
            let parent = value["spec"]["parent_agent"].as_str().map(str::to_string);
            let refund = if value["budget_returned"].as_bool() == Some(true) {
                0
            } else {
                value["turns_remaining"].as_u64().unwrap_or(0)
            };
            if parent.is_some() {
                value["turns_remaining"] = json!(0);
                value["budget_returned"] = json!(true);
            }
            changed.insert(agent.clone());
            let mut parent = parent;
            let mut visited = HashSet::new();
            while let Some(owner) = parent {
                if !visited.insert(owner.clone()) {
                    return Err(error(
                        409,
                        "invalid_agent_tree",
                        "Budget ownership contains a cycle",
                    ));
                }
                let (_, value) = records
                    .get_mut(&owner)
                    .ok_or_else(|| error(409, "invalid_agent_tree", "Budget owner is missing"))?;
                if value["budget_returned"].as_bool() == Some(true) {
                    parent = value["spec"]["parent_agent"].as_str().map(str::to_string);
                    continue;
                }
                let total = value["turns_remaining"]
                    .as_u64()
                    .unwrap_or(0)
                    .checked_add(refund)
                    .filter(|n| *n <= value["spec"]["max_turns"].as_u64().unwrap_or(0))
                    .ok_or_else(|| {
                        error(
                            409,
                            "invalid_runtime_record",
                            "Stop refund exceeds the owning budget",
                        )
                    })?;
                value["turns_remaining"] = json!(total);
                changed.insert(owner);
                break;
            }
        }
        let mut writes: Vec<Write> = changed
            .iter()
            .map(|agent| {
                let (record, value) = records.get(agent).expect("changed runtime");
                doc_write(agent, RUNTIME_SLUG, value, id, Some(record))
            })
            .collect::<Result<_, _>>()?;
        for (agent, state) in ids.iter().zip(&snapshots[ancestors.len()..]) {
            let state = state.as_ref().ok_or_else(|| {
                error(409, "invalid_agent_tree", "Stopped agent state is missing")
            })?;
            let (_, value) = records.get(agent).expect("collected stopped runtime");
            let mut record = state.record.clone();
            record["health_signal"] = value["status"].clone();
            record["last_signal_summary"] = value["summary"].clone();
            record["last_heartbeat_at"] = json!(now_rfc3339());
            writes.push(Write::replace(
                SCHEMA_AGENT_STATE,
                Key::hash(agent),
                record,
                &state.revision,
            ));
        }
        match db.write_list(writes).await {
            Ok(_) => return Ok(ids),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        409,
        "conflict",
        "Owned tree changed while stopping; inspect current ownership",
    ))
}

pub async fn create_agent(db: &LastDbClient, spec: &AgentSpec) -> Result<Value, LastDbError> {
    validate_spec(spec)?;
    if spec.parent_agent.is_some() || spec.root_agent != spec.agent_id {
        return Err(error(
            400,
            "invalid_agent_spec",
            "Create root agents here; children use spawn_agent",
        ));
    }
    let keys = [
        (SCHEMA_AGENT_DOC, spec.agent_id.as_str(), Some(RUNTIME_SLUG)),
        (SCHEMA_AGENT_REGISTRY, spec.agent_id.as_str(), None),
        (SCHEMA_AGENT_STATE, spec.agent_id.as_str(), None),
    ];
    let existing = db.read_keys(&keys).await?;
    if existing.iter().any(Option::is_some) {
        if let (Some(runtime), Some(registry), Some(state)) =
            (&existing[0], &existing[1], &existing[2])
        {
            let value = body(runtime)?;
            if value.get("spec")
                == Some(
                    &serde_json::to_value(spec)
                        .map_err(|e| error(400, "invalid_agent_spec", e.to_string()))?,
                )
                && is_managed_agent(&registry.record)
                && is_managed_agent(&state.record)
            {
                return Ok(value);
            }
        }
        return Err(error(
            409,
            "agent_exists",
            "Agent identity already exists with a different or incomplete spec",
        ));
    }
    db.write_list(agent_writes(spec, &[])?).await?;
    read_runtime(db, &spec.agent_id).await
}

fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "stopped")
}

async fn refund_owner(
    db: &LastDbClient,
    runtime: &Value,
    amount: u64,
) -> Result<(String, StoredRecord, Value), LastDbError> {
    let ancestors = strings(runtime.get("ancestors"))?;
    if ancestors.last().map(String::as_str) != runtime["spec"]["parent_agent"].as_str() {
        return Err(error(
            409,
            "invalid_agent_tree",
            "Budget ancestry does not match the parent",
        ));
    }
    let keys: Vec<_> = ancestors
        .iter()
        .map(|id| (SCHEMA_AGENT_DOC, id.as_str(), Some(RUNTIME_SLUG)))
        .collect();
    let records = db.read_keys(&keys).await?;
    for (id, record) in ancestors.into_iter().zip(records).rev() {
        let record =
            record.ok_or_else(|| error(409, "invalid_agent_tree", "Budget ancestor is missing"))?;
        let mut value = body(&record)?;
        if value["spec"]["agent_id"].as_str() != Some(id.as_str())
            || value["spec"]["root_agent"] != runtime["spec"]["root_agent"]
            || value["spec"]["project"] != runtime["spec"]["project"]
        {
            return Err(error(
                409,
                "invalid_agent_tree",
                "Budget ancestor belongs to a different team",
            ));
        }
        if value["budget_returned"].as_bool() == Some(true) {
            continue;
        }
        let total = value["turns_remaining"]
            .as_u64()
            .unwrap_or(0)
            .checked_add(amount)
            .filter(|n| *n <= value["spec"]["max_turns"].as_u64().unwrap_or(0))
            .ok_or_else(|| {
                error(
                    409,
                    "invalid_runtime_record",
                    "Child refund exceeds the owning turn budget",
                )
            })?;
        value["turns_remaining"] = json!(total);
        return Ok((id, record, value));
    }
    Err(error(
        409,
        "invalid_agent_tree",
        "No owning turn budget remains",
    ))
}

pub async fn set_status(
    db: &LastDbClient,
    id: &str,
    status: &str,
    summary: &str,
) -> Result<(), LastDbError> {
    if !matches!(
        status,
        "ready"
            | "running"
            | "waiting"
            | "completed"
            | "failed"
            | "stopped"
            | "reconciliation_required"
    ) {
        return Err(error(400, "invalid_agent_status", "Unknown runtime status"));
    }
    for _ in 0..4 {
        let records = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, id, Some(RUNTIME_SLUG)),
                (SCHEMA_AGENT_STATE, id, None),
            ])
            .await?;
        let cur = records[0]
            .as_ref()
            .ok_or_else(|| error(404, "agent_not_found", "Runtime agent does not exist"))?;
        let mut runtime = body(cur)?;
        let previous = runtime["status"].as_str().unwrap_or("").to_string();
        if terminal(status) {
            let children = strings(runtime.get("children"))?;
            let keys: Vec<_> = children
                .iter()
                .map(|agent| (SCHEMA_AGENT_DOC, agent.as_str(), Some(RUNTIME_SLUG)))
                .collect();
            let rows = if keys.is_empty() {
                Vec::new()
            } else {
                db.read_keys(&keys).await?
            };
            for row in rows {
                let value = body(&row.ok_or_else(|| {
                    error(409, "invalid_agent_tree", "An owned child is missing")
                })?)?;
                if !terminal(value["status"].as_str().unwrap_or("")) {
                    return Err(error(
                        409,
                        "children_active",
                        "Owned children must finish or stop before their parent becomes terminal",
                    ));
                }
            }
        }
        if status == "running" && runtime["stop_requested"].as_bool() == Some(true) {
            return Err(error(
                409,
                "agent_stopped",
                "An agent with a pending stop cannot start another turn",
            ));
        }
        if status == "running"
            && matches!(
                previous.as_str(),
                "stopped" | "completed" | "reconciliation_required"
            )
        {
            return Err(error(
                409,
                "agent_finished",
                "A finished agent or an unresolved process cannot start another turn",
            ));
        }
        if status == "stopped" && terminal(&previous) {
            return Ok(());
        }
        let mut remaining = runtime["turns_remaining"].as_u64().unwrap_or(0);
        if status == "running" && previous != "running" {
            if runtime["budget_returned"].as_bool() == Some(true) || remaining == 0 {
                return Err(error(
                    409,
                    "budget_exhausted",
                    "No allocated agent turns remain",
                ));
            }
            remaining -= 1;
            runtime["turns_used"] = json!(runtime["turns_used"].as_u64().unwrap_or(0) + 1);
        }
        let parent = runtime["spec"]["parent_agent"].as_str().map(str::to_string);
        let mut parent_update = None;
        if terminal(status)
            && runtime["budget_returned"].as_bool() != Some(true)
            && parent.is_some()
        {
            parent_update = Some(refund_owner(db, &runtime, remaining).await?);
            remaining = 0;
            runtime["budget_returned"] = json!(true);
        }
        runtime["turns_remaining"] = json!(remaining);
        runtime["status"] = json!(status);
        runtime["summary"] = json!(summary.chars().take(6000).collect::<String>());
        if status == "completed" {
            runtime["result"] = runtime["summary"].clone();
        }
        runtime["updated_at"] = json!(now_rfc3339());
        let mut writes = vec![doc_write(id, RUNTIME_SLUG, &runtime, id, Some(cur))?];
        if let Some(state) = &records[1] {
            let mut value = state.record.clone();
            value["health_signal"] = json!(status);
            value["last_signal_summary"] = runtime["summary"].clone();
            value["last_heartbeat_at"] = json!(now_rfc3339());
            writes.push(Write::replace(
                SCHEMA_AGENT_STATE,
                Key::hash(id),
                value,
                &state.revision,
            ));
        }
        if let Some((parent, record, value)) = parent_update {
            writes.push(doc_write(&parent, RUNTIME_SLUG, &value, id, Some(&record))?);
        }
        match db.write_list(writes).await {
            Ok(_) => return Ok(()),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        409,
        "conflict",
        "Runtime status changed concurrently; read it again",
    ))
}

fn scoped(runtime: &Value, ctx: &AgentContext) -> Result<(), LastDbError> {
    if runtime["spec"]["root_agent"].as_str() != Some(ctx.root_agent.as_str())
        || runtime["spec"]["project"].as_str() != Some(ctx.project.as_str())
    {
        return Err(error(
            403,
            "out_of_scope",
            "Agent is outside this project team",
        ));
    }
    Ok(())
}

fn manages(runtime: &Value, ctx: &AgentContext) -> bool {
    runtime["spec"]["agent_id"].as_str() == Some(ctx.agent_id.as_str())
        || runtime["ancestors"].as_array().is_some_and(|v| {
            v.iter()
                .any(|id| id.as_str() == Some(ctx.agent_id.as_str()))
        })
}

async fn target_runtime(
    db: &LastDbClient,
    id: &str,
    ctx: &AgentContext,
) -> Result<(StoredRecord, Value), LastDbError> {
    identifier(id, "agent_id")?;
    let record = doc(db, id, RUNTIME_SLUG)
        .await?
        .ok_or_else(|| error(404, "agent_not_found", "No such runtime agent"))?;
    let value = body(&record)?;
    scoped(&value, ctx)?;
    Ok((record, value))
}

fn work_slug(id: &str) -> String {
    format!("runtime-work-{id}")
}

async fn owned_work(
    db: &LastDbClient,
    ctx: &AgentContext,
    id: &str,
) -> Result<(StoredRecord, StoredRecord, Value, StoredRecord, Value), LastDbError> {
    identifier(id, "work_id")?;
    let slug = work_slug(id);
    let rows = db
        .read_keys(&[
            (SCHEMA_WORK_ITEM, id, None),
            (
                SCHEMA_AGENT_DOC,
                ctx.root_agent.as_str(),
                Some(slug.as_str()),
            ),
        ])
        .await?;
    let work = rows[0]
        .clone()
        .ok_or_else(|| error(404, "work_not_found", "No such work item"))?;
    let meta = rows[1]
        .clone()
        .ok_or_else(|| error(403, "out_of_scope", "Work is not managed by this team"))?;
    let value = body(&meta)?;
    if !is_managed_work(&work.record)
        || value["root_agent"].as_str() != Some(ctx.root_agent.as_str())
        || value["project"].as_str() != Some(ctx.project.as_str())
    {
        return Err(error(
            403,
            "out_of_scope",
            "Work is not managed by this team",
        ));
    }
    let owner = work.record["owner_agent"]
        .as_str()
        .ok_or_else(|| error(409, "invalid_runtime_record", "Work has no owner"))?;
    if value["owner"].as_str() != Some(owner) || value["id"].as_str() != Some(id) {
        return Err(error(
            409,
            "invalid_runtime_record",
            "Work ownership metadata disagrees with its record",
        ));
    }
    let (owner_record, owner_runtime) = target_runtime(db, owner, ctx).await?;
    if !manages(&owner_runtime, ctx) {
        return Err(error(
            403,
            "out_of_scope",
            "Only the owner or its manager may change this work",
        ));
    }
    Ok((work, meta, value, owner_record, owner_runtime))
}

fn generation(args: &Value, meta: &Value) -> Result<(), LastDbError> {
    if args["claim_generation"].as_u64() != meta["claim_generation"].as_u64() {
        return Err(error(
            409,
            "stale_claim",
            "Supply the current claim_generation from create_work/list_work",
        ));
    }
    Ok(())
}

pub async fn execute(
    db: &LastDbClient,
    ctx: &AgentContext,
    req: ToolRequest,
) -> Result<ToolReply, LastDbError> {
    identifier(&req.request_id, "request_id")?;
    if !req.arguments.is_object()
        || serde_json::to_vec(&req.arguments)
            .map_err(|e| error(400, "invalid_arguments", e.to_string()))?
            .len()
            > 16 * 1024
    {
        return Err(error(
            400,
            "invalid_arguments",
            "Use a JSON object below 16 KiB",
        ));
    }
    let receipt_slug = format!("runtime-op-{}", req.request_id);
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, ctx.agent_id.as_str(), Some(RUNTIME_SLUG)),
                (
                    SCHEMA_AGENT_DOC,
                    ctx.root_agent.as_str(),
                    Some(RUNTIME_SLUG),
                ),
                (
                    SCHEMA_AGENT_DOC,
                    ctx.agent_id.as_str(),
                    Some(receipt_slug.as_str()),
                ),
            ])
            .await?;
        let actor_record = rows[0]
            .as_ref()
            .ok_or_else(|| error(403, "unknown_caller", "No runtime caller"))?;
        let mut actor = body(actor_record)?;
        scoped(&actor, ctx)?;
        if actor["spec"]["agent_id"].as_str() != Some(ctx.agent_id.as_str())
            || actor["spec"]["workspace"].as_str() != Some(ctx.workspace.as_str())
        {
            return Err(error(
                403,
                "invalid_caller",
                "Run context does not match its agent",
            ));
        }
        if let Some(receipt) = &rows[2] {
            let prior = body(receipt)?;
            if prior["operation"] != req.operation || prior["arguments"] != req.arguments {
                return Err(error(
                    409,
                    "request_id_reused",
                    "This request_id already names different arguments",
                ));
            }
            return serde_json::from_value(prior["reply"].clone())
                .map_err(|_| error(409, "invalid_runtime_record", "Invalid tool receipt"));
        }
        let read_only = matches!(req.operation.as_str(), "inspect_agent" | "list_work");
        if !read_only {
            let status = actor["status"].as_str().unwrap_or("");
            if ctx.run_id.starts_with("operator-") {
                if matches!(status, "running" | "claiming" | "waiting") {
                    return Err(error(
                        409,
                        "run_already_active",
                        "Operator management cannot mutate an active or waiting agent",
                    ));
                }
            } else {
                if actor["current_run"].as_str() != Some(ctx.run_id.as_str()) {
                    return Err(error(409, "stale_run", "This run no longer owns the agent"));
                }
                if status != "running" {
                    return Err(error(
                        409,
                        "agent_not_running",
                        "Mutation requires the current active provider turn",
                    ));
                }
            }
        }
        if (terminal(actor["status"].as_str().unwrap_or(""))
            || actor["stop_requested"].as_bool() == Some(true))
            && !read_only
        {
            return Err(error(
                409,
                "agent_not_running",
                "This agent is stopped or finished",
            ));
        }
        let root_record = rows[1]
            .as_ref()
            .ok_or_else(|| error(409, "invalid_runtime_record", "Root runtime is missing"))?;
        let mut root = body(root_record)?;
        if ctx.agent_id == ctx.root_agent && actor_record.revision != root_record.revision {
            continue;
        }
        scoped(&root, ctx)?;
        if root["spec"]["agent_id"].as_str() != Some(ctx.root_agent.as_str()) {
            return Err(error(
                409,
                "invalid_runtime_record",
                "Root runtime identity is inconsistent",
            ));
        }
        let mut writes = Vec::new();
        let mut actor_touched = false;
        let args = &req.arguments;
        let mut effect = None;
        let result = match req.operation.as_str() {
            "spawn_agent" => {
                let goal = text(args, "goal", 8000)?;
                let mut children = strings(actor.get("children"))?;
                if children.len() >= MAX_CHILDREN {
                    return Err(error(
                        409,
                        "child_limit",
                        "An agent may own at most 16 children",
                    ));
                }
                let remaining = actor["turns_remaining"].as_u64().unwrap_or(0);
                let turns = args["max_turns"].as_u64().unwrap_or(1);
                if turns == 0 || turns > u64::from(ctx.max_turns) || turns >= remaining {
                    return Err(error(
                        409,
                        "budget_exhausted",
                        "Child allocation must leave a turn for its parent's continuation",
                    ));
                }
                let id = match args.get("agent_id").and_then(Value::as_str) {
                    Some(id) => id.to_string(),
                    None => format!("ra-{}", Uuid::new_v4().simple()),
                };
                identifier(&id, "agent_id")?;
                if id == ctx.agent_id || id == ctx.root_agent {
                    return Err(error(409, "agent_exists", "Use a new child agent identity"));
                }
                let spec = AgentSpec {
                    agent_id: id.clone(),
                    parent_agent: Some(ctx.agent_id.clone()),
                    root_agent: ctx.root_agent.clone(),
                    project: ctx.project.clone(),
                    goal,
                    workspace: ctx.workspace.clone(),
                    max_turns: turns as u32,
                    wall_time_secs: args["wall_time_secs"]
                        .as_u64()
                        .unwrap_or(ctx.wall_time_secs)
                        .min(ctx.wall_time_secs),
                };
                let mut ancestors = strings(actor.get("ancestors"))?;
                ancestors.push(ctx.agent_id.clone());
                if ancestors.len() > 8 {
                    return Err(error(
                        409,
                        "delegation_depth",
                        "Delegation is limited to eight levels",
                    ));
                }
                writes.extend(agent_writes(&spec, &ancestors)?);
                children.push(id.clone());
                actor["children"] = json!(children);
                actor["turns_remaining"] = json!(remaining - turns);
                writes.push(doc_write(
                    &ctx.agent_id,
                    RUNTIME_SLUG,
                    &actor,
                    &ctx.agent_id,
                    Some(actor_record),
                )?);
                actor_touched = true;
                effect = Some(ToolEffect::Spawn {
                    agent_id: id.clone(),
                });
                json!({"agent_id":id,"spec":spec,"status":"ready"})
            }
            "inspect_agent" => {
                let id = args["agent_id"].as_str().unwrap_or(&ctx.agent_id);
                let (_, value) = target_runtime(db, id, ctx).await?;
                let checkpoint = doc(db, id, CHECKPOINT_SLUG)
                    .await?
                    .as_ref()
                    .map(body)
                    .transpose()?;
                json!({"agent":value,"checkpoint":checkpoint})
            }
            "message_agent" => {
                let recipient = text(args, "agent_id", 80)?;
                target_runtime(db, &recipient, ctx).await?;
                let message = text(args, "message", 8000)?;
                let epoch = now_epoch_ms();
                let short = Uuid::new_v4().simple().to_string();
                let id = format!("rm-{short}");
                let range = inv_ts_range_key(epoch, &short);
                writes.push(Write::create(SCHEMA_COMM_MESSAGE,Key::hash_range(&recipient,&range),json!({
                    "msg_id":id,"thread_id":format!("runtime/{}",ctx.root_agent),"inbox_id":recipient,
                    "sender_id":ctx.agent_id,"recipient_id":recipient,"msg_kind":"runtime",
                    "subject":"Agent message","body":message,"msg_status":"unread","related_work_id":"",
                    "created_at":now_rfc3339(),"sent_at":format_rfc3339_millis(epoch)
                })));
                json!({"message_id":id,"recipient":recipient})
            }
            "stop_agent" => {
                let id = text(args, "agent_id", 80)?;
                let (_, value) = target_runtime(db, &id, ctx).await?;
                if !manages(&value, ctx) {
                    return Err(error(
                        403,
                        "out_of_scope",
                        "Only an agent's manager may stop it",
                    ));
                }
                for (agent, record, mut value) in subtree(db, &id).await? {
                    scoped(&value, ctx)?;
                    if agent == ctx.agent_id && record.revision != actor_record.revision {
                        return Err(error(409,"conflict","Caller changed while stopping its owned tree; retry the same request ID"));
                    }
                    value["stop_requested"] = json!(true);
                    actor_touched |= agent == ctx.agent_id;
                    writes.push(doc_write(
                        &agent,
                        RUNTIME_SLUG,
                        &value,
                        &ctx.agent_id,
                        Some(&record),
                    )?);
                }
                effect = Some(ToolEffect::Stop {
                    agent_id: id.clone(),
                });
                json!({"agent_id":id,"stop_requested":true})
            }
            "create_work" => {
                let goal = text(args, "goal", 6000)?;
                let owner = args["owner_agent"]
                    .as_str()
                    .unwrap_or(&ctx.agent_id)
                    .to_string();
                let (_, owner_runtime) = target_runtime(db, &owner, ctx).await?;
                if !manages(&owner_runtime, ctx) {
                    return Err(error(
                        403,
                        "out_of_scope",
                        "Assign work only to yourself or your descendants",
                    ));
                }
                let parent = optional_text(args, "parent_id", 80)?;
                if !parent.is_empty() {
                    owned_work(db, ctx, &parent).await?;
                }
                let mut ids = root["work_ids"].as_array().cloned().ok_or_else(|| {
                    error(
                        409,
                        "invalid_runtime_record",
                        "Root work membership is invalid",
                    )
                })?;
                if ids.len() >= MAX_WORK {
                    return Err(error(
                        409,
                        "work_limit",
                        "This bounded project supports at most 64 work items",
                    ));
                }
                let id = format!("aw-{}", Uuid::new_v4().simple());
                let now = now_rfc3339();
                let mut record = json!({"item_id":id,"title":goal.chars().take(180).collect::<String>(),"work_kind":WORK_KIND,
                    "owner_agent":owner,"requested_by":ctx.agent_id,"work_status":"agent_managed","domain":ctx.project,
                    "summary":goal,"validation_signal":"Agent result with observed operation, version, environment, and evidence",
                    "cto_verdict":"not_required","cto_notes":"Owned by the managed agent runtime","created_at":now,"updated_at":now});
                crate::work_index::complete_work_fields(SCHEMA_WORK_ITEM, &mut record);
                writes.push(Write::create(SCHEMA_WORK_ITEM, Key::hash(&id), record));
                let meta = json!({"id":id,"parent_id":parent,"root_agent":ctx.root_agent,"project":ctx.project,"owner":owner,
                    "creator":ctx.agent_id,"claim_generation":1,"status":"open","execution_started":false,"next_action":"","result":"","result_links":[],"disposition":null});
                writes.push(doc_write(
                    &ctx.root_agent,
                    &work_slug(&id),
                    &meta,
                    &ctx.agent_id,
                    None,
                )?);
                ids.push(json!(id));
                root["work_ids"] = json!(ids);
                writes.push(doc_write(
                    &ctx.root_agent,
                    RUNTIME_SLUG,
                    &root,
                    &ctx.agent_id,
                    Some(root_record),
                )?);
                actor_touched |= ctx.agent_id == ctx.root_agent;
                meta
            }
            "assign_work" | "update_work" => {
                let id = text(args, "work_id", 80)?;
                let (work, metadata, mut meta, previous_owner_record, previous_owner_runtime) =
                    owned_work(db, ctx, &id).await?;
                generation(args, &meta)?;
                let mut record = work.record.clone();
                // Records created before this marker existed are treated as
                // started. Reopening or marking done must never erase execution.
                let execution_started = meta["execution_started"].as_bool() != Some(false)
                    || matches!(meta["status"].as_str(), Some("doing" | "done"));
                meta["execution_started"] = json!(execution_started);
                if req.operation == "assign_work" {
                    let owner = text(args, "owner_agent", 80)?;
                    let (_, owner_runtime) = target_runtime(db, &owner, ctx).await?;
                    if !manages(&owner_runtime, ctx) {
                        return Err(error(
                            403,
                            "out_of_scope",
                            "New owner must be in your managed subtree",
                        ));
                    }
                    if meta["status"] == "doing" {
                        return Err(error(409,"work_in_progress","Stop/reconcile the current owner, then mark the work blocked before reassignment"));
                    }
                    if meta["owner"].as_str() != Some(owner.as_str()) && execution_started {
                        if !terminal(previous_owner_runtime["status"].as_str().unwrap_or("")) {
                            return Err(error(
                                409,
                                "work_owner_active",
                                "Started work can change owners only after its previous owner has stopped or finished",
                            ));
                        }
                        let previous_owner = meta["owner"].as_str().ok_or_else(|| {
                            error(409, "invalid_runtime_record", "Work has no previous owner")
                        })?;
                        if previous_owner == ctx.agent_id
                            && previous_owner_record.revision != actor_record.revision
                        {
                            continue;
                        }
                        writes.push(doc_write(
                            previous_owner,
                            RUNTIME_SLUG,
                            &previous_owner_runtime,
                            &ctx.agent_id,
                            Some(&previous_owner_record),
                        )?);
                        actor_touched |= previous_owner == ctx.agent_id;
                    }
                    meta["owner"] = json!(owner);
                    record["owner_agent"] = meta["owner"].clone();
                    meta["claim_generation"] =
                        json!(meta["claim_generation"].as_u64().unwrap_or(0) + 1);
                    meta["status"] = json!("open");
                    meta["result"] = json!("");
                    meta["result_links"] = json!([]);
                    meta["disposition"] = Value::Null;
                    record["work_status"] = json!("agent_managed");
                } else {
                    let status = text(args, "status", 16)?;
                    if !matches!(status.as_str(), "open" | "doing" | "blocked" | "done") {
                        return Err(error(
                            400,
                            "invalid_work_status",
                            "Use open, doing, blocked, or done",
                        ));
                    }
                    let next = optional_text(args, "next_action", 2000)?;
                    let result = optional_text(args, "result", 6000)?;
                    if status == "blocked" && next.is_empty() {
                        return Err(error(
                            400,
                            "invalid_arguments",
                            "Blocked work requires next_action",
                        ));
                    }
                    if status == "done" && result.is_empty() {
                        return Err(error(
                            400,
                            "invalid_arguments",
                            "Done requires an observed result",
                        ));
                    }
                    let disposition = args["disposition"].as_str().unwrap_or("completed");
                    if !matches!(
                        disposition,
                        "completed" | "cancelled" | "superseded" | "already_satisfied"
                    ) {
                        return Err(error(400, "invalid_arguments", "Unknown work disposition"));
                    }
                    let links = strings(args.get("result_links"))?;
                    if links.iter().any(|v| v.len() > 2048) {
                        return Err(error(
                            400,
                            "invalid_arguments",
                            "Result references must stay below 2048 bytes",
                        ));
                    }
                    meta["status"] = json!(status);
                    if matches!(status.as_str(), "doing" | "done") {
                        meta["execution_started"] = json!(true);
                    }
                    meta["next_action"] = json!(next);
                    meta["result"] = json!(result);
                    meta["result_links"] = json!(links);
                    meta["disposition"] = if status == "done" {
                        json!(disposition)
                    } else {
                        Value::Null
                    };
                    record["work_status"] = json!(if status == "done" {
                        "completed"
                    } else {
                        "agent_managed"
                    });
                }
                record["updated_at"] = json!(now_rfc3339());
                crate::work_index::complete_work_fields(SCHEMA_WORK_ITEM, &mut record);
                writes.push(Write::replace(
                    SCHEMA_WORK_ITEM,
                    Key::hash(&id),
                    record,
                    &work.revision,
                ));
                writes.push(doc_write(
                    &ctx.root_agent,
                    &work_slug(&id),
                    &meta,
                    &ctx.agent_id,
                    Some(&metadata),
                )?);
                meta
            }
            "list_work" => {
                let ids = root["work_ids"].as_array().cloned().ok_or_else(|| {
                    error(
                        409,
                        "invalid_runtime_record",
                        "Root work membership is invalid",
                    )
                })?;
                if ids.len() > MAX_WORK {
                    return Err(error(
                        409,
                        "invalid_runtime_record",
                        "Project work membership exceeds its bound",
                    ));
                }
                let offset = args["offset"].as_u64().unwrap_or(0).min(MAX_WORK as u64) as usize;
                let limit = args["limit"].as_u64().unwrap_or(3).clamp(1, 5) as usize;
                let names: Vec<String> = ids
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .map(|id| {
                        id.as_str().map(str::to_string).ok_or_else(|| {
                            error(409, "invalid_runtime_record", "Invalid work membership")
                        })
                    })
                    .collect::<Result<_, _>>()?;
                let slugs: Vec<String> = names.iter().map(|id| work_slug(id)).collect();
                let mut keys = Vec::new();
                for (id, slug) in names.iter().zip(&slugs) {
                    keys.push((SCHEMA_WORK_ITEM, id.as_str(), None));
                    keys.push((
                        SCHEMA_AGENT_DOC,
                        ctx.root_agent.as_str(),
                        Some(slug.as_str()),
                    ));
                }
                let records = if keys.is_empty() {
                    Vec::new()
                } else {
                    db.read_keys(&keys).await?
                };
                let mut items = Vec::new();
                for pair in records.chunks(2) {
                    let (Some(work), Some(meta)) = (&pair[0], &pair[1]) else {
                        return Err(error(
                            409,
                            "invalid_runtime_record",
                            "Project work membership is incomplete",
                        ));
                    };
                    if !is_managed_work(&work.record) {
                        return Err(error(
                            409,
                            "invalid_runtime_record",
                            "Unexpected legacy work in runtime membership",
                        ));
                    }
                    let metadata = body(meta)?;
                    if metadata["root_agent"].as_str() != Some(ctx.root_agent.as_str())
                        || metadata["project"].as_str() != Some(ctx.project.as_str())
                        || metadata["owner"] != work.record["owner_agent"]
                    {
                        return Err(error(
                            409,
                            "invalid_runtime_record",
                            "Work metadata disagrees with the project membership",
                        ));
                    }
                    items.push(json!({"work":work.record,"runtime":metadata}));
                }
                json!({"items":items,"next_offset":if offset+names.len()<ids.len(){Some(offset+names.len())}else{None}})
            }
            "checkpoint" | "wait" => {
                let summary = text(args, "summary", 6000)?;
                let next = optional_text(args, "next_action", 2000)?;
                let checkpoint = json!({"summary":summary,"next_action":next,"references":strings(args.get("references"))?,"run_id":ctx.run_id,"updated_at":now_rfc3339()});
                let current = doc(db, &ctx.agent_id, CHECKPOINT_SLUG).await?;
                writes.push(doc_write(
                    &ctx.agent_id,
                    CHECKPOINT_SLUG,
                    &checkpoint,
                    &ctx.agent_id,
                    current.as_ref(),
                )?);
                if req.operation == "wait" {
                    let children = strings(args.get("children"))?;
                    if children.is_empty() {
                        return Err(error(
                            400,
                            "invalid_arguments",
                            "wait requires child agent IDs",
                        ));
                    }
                    let keys: Vec<_> = children
                        .iter()
                        .map(|id| (SCHEMA_AGENT_DOC, id.as_str(), Some(RUNTIME_SLUG)))
                        .collect();
                    let records = db.read_keys(&keys).await?;
                    let mut unfinished = false;
                    for record in records {
                        let value = body(&record.ok_or_else(|| {
                            error(404, "agent_not_found", "Wait target does not exist")
                        })?)?;
                        scoped(&value, ctx)?;
                        if value["spec"]["parent_agent"].as_str() != Some(ctx.agent_id.as_str()) {
                            return Err(error(
                                403,
                                "out_of_scope",
                                "Wait only for your own children",
                            ));
                        }
                        unfinished |= !terminal(value["status"].as_str().unwrap_or(""));
                    }
                    if unfinished {
                        actor["status"] = json!("waiting");
                        actor["wait_children"] = json!(children);
                        actor["summary"] = checkpoint["summary"].clone();
                        writes.push(doc_write(
                            &ctx.agent_id,
                            RUNTIME_SLUG,
                            &actor,
                            &ctx.agent_id,
                            Some(actor_record),
                        )?);
                        actor_touched = true;
                        effect = Some(ToolEffect::Wait { children });
                    }
                }
                json!({"checkpoint":checkpoint,"waiting":effect.is_some()})
            }
            _ => {
                return Err(error(
                    400,
                    "unknown_tool",
                    "Unknown management operation; use lastcorp tool help",
                ))
            }
        };
        let reply = ToolReply { result, effect };
        if matches!(req.operation.as_str(), "inspect_agent" | "list_work") {
            // Reads stay live: storing their replies would be a second record cache.
            return Ok(reply);
        }
        if !actor_touched {
            // Fence every mutation against a concurrent stop/reassignment. Stop
            // replaces the same runtime record before revoking its process token.
            writes.push(doc_write(
                &ctx.agent_id,
                RUNTIME_SLUG,
                &actor,
                &ctx.agent_id,
                Some(actor_record),
            )?);
        }
        let receipt = json!({"request_id":req.request_id,"operation":req.operation,"arguments":req.arguments,"reply":reply,"run_id":ctx.run_id,"created_at":now_rfc3339()});
        writes.push(doc_write(
            &ctx.agent_id,
            &receipt_slug,
            &receipt,
            &ctx.agent_id,
            None,
        )?);
        match db.write_list(writes).await {
            Ok(_) => return Ok(reply),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(409,"conflict","Management records changed concurrently; read the current state and retry the same request ID"))
}

pub fn tool_guide() -> String {
    r#"Use the real shell tool to call `lastcorp tool OP --request-id ID` with one JSON arguments object on stdin. Choose a stable ID per intended operation; reuse it only to retry that same operation. The runtime supplies identity and credentials; never print them. Operations:
- spawn_agent: {"goal":"bounded assignment","max_turns":1}; optional agent_id and wall_time_secs. Child allocations come from your remaining turns and must leave one turn for your continuation. Give a child >=3 turns if it needs to delegate.
- inspect_agent: {"agent_id":"ID"}; defaults to yourself. Returns agent status, spec, children, remaining turns, result/summary, and checkpoint.
- message_agent: {"agent_id":"ID","message":"facts or request"}.
- stop_agent: {"agent_id":"your child ID"}. Stops owned execution; unfinished work remains.
- create_work: {"goal":"assignment","owner_agent":"your ID or descendant","parent_id":"optional existing work ID"}. Returns id and claim_generation.
- list_work: {"offset":0,"limit":3}. Returns a page of this project's work and runtime metadata, including claim_generation and next_offset; limit is at most 5. inspect_agent/list_work always reread current data rather than caching read replies.
- assign_work: {"work_id":"ID","owner_agent":"your ID or descendant","claim_generation":1}. Once execution_started is true, stop/reconcile the previous owner and mark doing work blocked before changing ownership. Open work whose execution never started can be reassigned directly.
- update_work: {"work_id":"ID","claim_generation":1,"status":"doing","next_action":"..."}. Status is open/doing/blocked/done. Blocked requires next_action. Done requires result describing the actual operation/version/environment/observation; optional result_links is an array and disposition is completed/cancelled/superseded/already_satisfied. Read and use the current generation from create_work or list_work.
- checkpoint: {"summary":"concise current facts","next_action":"next action","references":[]}.
- wait: {"children":["your child ID"],"summary":"current facts","next_action":"what to do after results"}. This persists your checkpoint. If waiting=true, immediately end your native provider turn with a brief final reply, allowing the runner to release your slot. Do not poll or perform more work. On resume, inspect children and continue from the checkpoint. Already-finished children return immediately.
Use isolated workspaces and existing build/review/release gates. Check actual PR/app state before repeating external actions. A source fix or merged PR is not original-symptom verification. Finish, stop, or transfer child responsibilities before your own final reply. These tools provide management; use your ordinary file/shell tools to do the assigned product work."#.to_string()
}
