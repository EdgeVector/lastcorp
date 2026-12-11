//! Agent-owned work and delegation. The caller identity is supplied by the run's
//! authenticated transport, never by model-provided tool arguments.

use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{
    SCHEMA_AGENT_DOC, SCHEMA_AGENT_REGISTRY, SCHEMA_AGENT_STATE, SCHEMA_COMM_MESSAGE,
    SCHEMA_WORK_ITEM,
};
use crate::time_util::{
    format_rfc3339_millis, format_rfc3339_secs, inv_ts_range_key, now_epoch_ms, now_rfc3339,
};
use lastdb_app_client::{Key, Write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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
const MAX_RUNTIME_SUMMARY: usize = 2 * 1024;
const MAX_RUNTIME_RESULT: usize = 3 * 1024;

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

impl AgentSpec {
    pub fn execution_role(&self) -> crate::agent_role::AgentRole {
        crate::agent_role::AgentRole::for_parent(self.parent_agent.as_deref())
    }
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

impl AgentContext {
    pub fn execution_role(&self) -> crate::agent_role::AgentRole {
        if self.agent_id == self.root_agent {
            crate::agent_role::AgentRole::Orchestrator
        } else {
            crate::agent_role::AgentRole::Worker
        }
    }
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
    Yield { resume_after_secs: u64 },
    OwnerWait { action_id: String },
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

pub(crate) fn identifier(value: &str, label: &str) -> Result<(), LastDbError> {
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

pub(crate) fn body(record: &StoredRecord) -> Result<Value, LastDbError> {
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

fn bounded_text(value: &str, maximum: usize) -> String {
    let mut end = value.len().min(maximum);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn turn_capacity(runtime: &Value) -> u64 {
    runtime["turns_granted"]
        .as_u64()
        .unwrap_or_else(|| runtime["spec"]["max_turns"].as_u64().unwrap_or(0))
}

fn doc_record(owner: &str, slug: &str, value: &Value, actor: &str) -> Result<Value, LastDbError> {
    let mut value = value.clone();
    if slug == RUNTIME_SLUG {
        for (field, maximum) in [
            ("summary", MAX_RUNTIME_SUMMARY),
            ("result", MAX_RUNTIME_RESULT),
        ] {
            if let Some(text) = value.get(field).and_then(Value::as_str) {
                let text = bounded_text(text, maximum);
                value[field] = json!(text);
            }
        }
    }
    let raw = serde_json::to_string(&value)
        .map_err(|e| error(400, "invalid_arguments", e.to_string()))?;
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

pub(crate) fn doc_write(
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

pub(crate) async fn doc(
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
    value.get("current_workflow").and_then(Value::as_str) == Some("native-intake")
        || value.get("current_workflow").and_then(Value::as_str) == Some(RUNTIME_WORKFLOW)
        || value.get("tier").and_then(Value::as_str) == Some("runtime")
        || value
            .get("Capabilities")
            .and_then(Value::as_array)
            .is_some_and(|v| {
                v.iter()
                    .any(|s| matches!(s.as_str(), Some(RUNTIME_WORKFLOW | "native-intake")))
            })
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
        || !(1..=64).contains(&spec.max_turns)
        || !(10..=1800).contains(&spec.wall_time_secs)
    {
        return Err(error(
            400,
            "invalid_agent_spec",
            "Use an absolute workspace, a bounded goal, 1-64 turns, and 10-1800 seconds per turn",
        ));
    }
    Ok(())
}

pub(crate) fn initial_runtime(spec: &AgentSpec, ancestors: &[String]) -> Value {
    json!({"spec":spec,"status":"ready","summary":"","result":"",
        "children":[],"work_ids":[],"owner_action_ids":[],"ancestors":ancestors,"turns_remaining":spec.max_turns,"turns_granted":spec.max_turns,
        "turns_used":0,"budget_returned":false,"stop_requested":false,"updated_at":now_rfc3339()})
}

pub(crate) fn agent_writes(
    spec: &AgentSpec,
    ancestors: &[String],
) -> Result<Vec<Write>, LastDbError> {
    validate_spec(spec)?;
    let now = now_rfc3339();
    let runtime = initial_runtime(spec, ancestors);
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
pub(crate) async fn subtree(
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
    let runtime = read_runtime(db, id).await?;
    let root = runtime["spec"]["root_agent"]
        .as_str()
        .ok_or_else(|| error(409, "invalid_runtime_record", "Missing root identity"))?;
    let _action_guard = crate::agent_actions::management_lock(db, root)?;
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

/// Stop a subtree with no launched execution left to reconcile. Never-run ready,
/// terminal, or explicitly stopped/process-confirmed parked agents are eligible.
/// Active providers must be reaped and finalized by their owning runtime first.
/// Refunds and runtime records are committed together, deepest children first.
pub async fn stop_tree(db: &LastDbClient, id: &str) -> Result<Vec<String>, LastDbError> {
    let runtime = read_runtime(db, id).await?;
    let root = runtime["spec"]["root_agent"]
        .as_str()
        .ok_or_else(|| error(409, "invalid_runtime_record", "Missing root identity"))?;
    let _action_guard = crate::agent_actions::management_lock(db, root)?;
    for _ in 0..4 {
        let tree = subtree(db, id).await?;
        for (agent, _, value) in &tree {
            let status = value["status"].as_str().unwrap_or("");
            let never_launched = status == "ready"
                && value["turns_used"].as_u64() == Some(0)
                && value["current_run"].is_null();
            let confirmed_stop = value["stop_requested"].as_bool() == Some(true)
                && value["process_exit_confirmed"].as_bool() == Some(true);
            if status == "reconciliation_required"
                || value["process_exit_confirmed"].as_bool() == Some(false)
                || (!terminal(status) && !never_launched && !confirmed_stop)
            {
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
                value["summary"] =
                    json!("Stopped by owner with execution absent or confirmed exited");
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
                    .filter(|n| *n <= turn_capacity(value))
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
    for _ in 0..4 {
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
        let mut writes = agent_writes(spec, &[])?;
        writes.extend(crate::agent_intake::workspace_claim(db, spec).await?);
        match db.write_list(writes).await {
            Ok(_) => return read_runtime(db, &spec.agent_id).await,
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        409,
        "conflict",
        "Root or workspace claim changed during creation; retry the same identity",
    ))
}

pub(crate) fn terminal(status: &str) -> bool {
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
            .filter(|n| *n <= turn_capacity(&value))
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
    let before = if status == "completed" {
        Some(read_runtime(db, id).await?)
    } else {
        None
    };
    let _completion_guard = if before
        .as_ref()
        .is_some_and(|value| value["spec"]["parent_agent"].is_null())
    {
        Some(crate::agent_actions::management_lock(db, id)?)
    } else {
        None
    };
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
        if status == "completed" && runtime["spec"]["parent_agent"].is_null() {
            let work = match work_snapshot_from_root(db, id, &runtime, &cur.revision).await {
                Err(error) if error.code == "work_snapshot_changed" => continue,
                result => result?,
            };
            if work["all_terminal"].as_bool() != Some(true) {
                return Err(error(409, "unfinished_work", "Team work remains unfinished; inspect the work snapshot and close or explicitly resolve it before completing"));
            }
            let actions = owner_actions_snapshot_from_root(db, id, &runtime).await?;
            if actions["pending_count"].as_u64().unwrap_or(0) != 0 {
                return Err(error(409, "pending_owner_actions", "Owner actions are still pending; wait for their resolution or cancel them before completing"));
            }
            crate::agent_actions::assert_root_completion(db, id).await?;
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
        runtime["summary"] = json!(bounded_text(summary, MAX_RUNTIME_SUMMARY));
        if status == "completed" {
            runtime["result"] = json!(bounded_text(summary, MAX_RUNTIME_RESULT));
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

pub(crate) fn scoped(runtime: &Value, ctx: &AgentContext) -> Result<(), LastDbError> {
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

pub(crate) fn work_slug(id: &str) -> String {
    format!("runtime-work-{id}")
}

fn member_ids(
    value: Option<&Value>,
    limit: usize,
    label: &str,
) -> Result<Vec<String>, LastDbError> {
    let ids = value.and_then(Value::as_array).ok_or_else(|| {
        error(
            409,
            "invalid_runtime_record",
            format!("{label} membership is invalid"),
        )
    })?;
    if ids.len() > limit {
        return Err(error(
            409,
            "invalid_runtime_record",
            format!("{label} membership exceeds its bound"),
        ));
    }
    let mut seen = HashSet::new();
    ids.iter()
        .map(|id| {
            let id = id.as_str().ok_or_else(|| {
                error(
                    409,
                    "invalid_runtime_record",
                    format!("{label} identity is invalid"),
                )
            })?;
            identifier(id, label)?;
            if !seen.insert(id) {
                return Err(error(
                    409,
                    "invalid_runtime_record",
                    format!("{label} membership contains a duplicate"),
                ));
            }
            Ok(id.to_string())
        })
        .collect()
}

/// Current work for the whole scoped team. Membership is explicit and bounded;
/// no record list or cached copy is used to decide completion.
pub async fn work_snapshot(db: &LastDbClient, agent_id: &str) -> Result<Value, LastDbError> {
    for _ in 0..4 {
        match work_snapshot_once(db, agent_id).await {
            Err(error) if error.code == "work_snapshot_changed" => continue,
            result => return result,
        }
    }
    Err(error(
        409,
        "work_snapshot_changed",
        "Team changed while reading its work; fetch current context",
    ))
}

async fn work_snapshot_once(db: &LastDbClient, agent_id: &str) -> Result<Value, LastDbError> {
    identifier(agent_id, "agent_id")?;
    let actor = doc(db, agent_id, RUNTIME_SLUG)
        .await?
        .ok_or_else(|| error(404, "agent_not_found", "Runtime agent does not exist"))?;
    let actor_value = body(&actor)?;
    let root_id = actor_value["spec"]["root_agent"]
        .as_str()
        .ok_or_else(|| error(409, "invalid_runtime_record", "Agent has no root identity"))?;
    identifier(root_id, "root_agent")?;
    let root = if root_id == agent_id {
        actor.clone()
    } else {
        doc(db, root_id, RUNTIME_SLUG)
            .await?
            .ok_or_else(|| error(409, "invalid_runtime_record", "Team root is missing"))?
    };
    let value = body(&root)?;
    if value["spec"]["project"] != actor_value["spec"]["project"] {
        return Err(error(
            409,
            "invalid_runtime_record",
            "Agent and root project disagree",
        ));
    }
    let snapshot = work_snapshot_from_root(db, root_id, &value, &root.revision).await?;
    let current = doc(db, root_id, RUNTIME_SLUG)
        .await?
        .ok_or_else(|| error(409, "invalid_runtime_record", "Team root is missing"))?;
    if current.revision != root.revision {
        return Err(error(
            409,
            "work_snapshot_changed",
            "Team changed while reading its work; fetch current context",
        ));
    }
    Ok(snapshot)
}

/// Preserve the accepted native assignment independently of mutable plans and
/// abbreviated work previews. Scoped tools cannot replace an existing spec.
fn root_assignment(root_id: &str, root: &Value) -> Result<Value, LastDbError> {
    let spec: AgentSpec = serde_json::from_value(root["spec"].clone()).map_err(|_| {
        error(
            409,
            "invalid_runtime_record",
            "Team root assignment spec is missing or invalid",
        )
    })?;
    validate_spec(&spec).map_err(|_| {
        error(
            409,
            "invalid_runtime_record",
            "Team root assignment exceeds its accepted spec bounds",
        )
    })?;
    if spec.agent_id != root_id || spec.root_agent != root_id || spec.parent_agent.is_some() {
        return Err(error(
            409,
            "invalid_runtime_record",
            "Team root identity is invalid",
        ));
    }
    // Hash exact UTF-8 content, not runtime revision, child goal or shared plan.
    // No normalization/truncation may change an accepted assignment's digest.
    let content_digest = format!("{:x}", Sha256::digest(spec.goal.as_bytes()));
    Ok(
        json!({"root_agent":spec.root_agent,"project":spec.project,"workspace":spec.workspace,
        "goal":spec.goal,"content_digest":content_digest}),
    )
}

pub(crate) async fn work_snapshot_from_root(
    db: &LastDbClient,
    root_id: &str,
    root: &Value,
    revision: &str,
) -> Result<Value, LastDbError> {
    let assignment = root_assignment(root_id, root)?;
    let ids = member_ids(root.get("work_ids"), MAX_WORK, "work")?;
    let slugs: Vec<String> = ids.iter().map(|id| work_slug(id)).collect();
    let mut keys = Vec::with_capacity(ids.len() * 2);
    for (id, slug) in ids.iter().zip(&slugs) {
        keys.push((SCHEMA_WORK_ITEM, id.as_str(), None));
        keys.push((SCHEMA_AGENT_DOC, root_id, Some(slug.as_str())));
    }
    let records = if keys.is_empty() {
        Vec::new()
    } else {
        db.read_keys(&keys).await?
    };
    let mut work = Vec::with_capacity(ids.len());
    let mut owner_ids = Vec::new();
    for (id, pair) in ids.iter().zip(records.chunks(2)) {
        let (Some(item), Some(metadata)) = (&pair[0], &pair[1]) else {
            return Err(error(
                409,
                "invalid_runtime_record",
                "Team work membership is incomplete",
            ));
        };
        let meta = body(metadata)?;
        let owner = item.record["owner_agent"]
            .as_str()
            .ok_or_else(|| error(409, "invalid_runtime_record", "Work has no owner"))?;
        identifier(owner, "owner_agent")?;
        if !is_managed_work(&item.record)
            || item.record["item_id"].as_str() != Some(id.as_str())
            || meta["id"].as_str() != Some(id.as_str())
            || meta["root_agent"].as_str() != Some(root_id)
            || meta["project"] != root["spec"]["project"]
            || meta["owner"].as_str() != Some(owner)
            || meta["claim_generation"].as_u64().unwrap_or(0) == 0
        {
            return Err(error(
                409,
                "invalid_runtime_record",
                "Work identity, owner or generation disagrees with its team",
            ));
        }
        owner_ids.push(owner.to_string());
        work.push((id.clone(), item.record.clone(), meta));
    }
    owner_ids.sort();
    owner_ids.dedup();
    let owner_keys: Vec<_> = owner_ids
        .iter()
        .map(|id| (SCHEMA_AGENT_DOC, id.as_str(), Some(RUNTIME_SLUG)))
        .collect();
    let owner_records = if owner_keys.is_empty() {
        Vec::new()
    } else {
        db.read_keys(&owner_keys).await?
    };
    let mut owners = BTreeMap::new();
    for (owner, record) in owner_ids.into_iter().zip(owner_records) {
        let record = record
            .ok_or_else(|| error(409, "invalid_runtime_record", "A work owner is missing"))?;
        let value = body(&record)?;
        if value["spec"]["agent_id"].as_str() != Some(owner.as_str())
            || value["spec"]["root_agent"].as_str() != Some(root_id)
            || value["spec"]["project"] != root["spec"]["project"]
        {
            return Err(error(
                409,
                "invalid_runtime_record",
                "Work owner belongs to a different team",
            ));
        }
        if owner == root_id && record.revision != revision {
            return Err(error(
                409,
                "work_snapshot_changed",
                "Team changed while reading its work; fetch current context",
            ));
        }
        owners.insert(owner, value);
    }
    let detail_budget = (8192 / work.len().max(1)).min(512);
    let detail_part = detail_budget / 3;
    let mut items = Vec::with_capacity(work.len());
    let mut unfinished = 0;
    for (id, item, meta) in work {
        let status = meta["status"].as_str().unwrap_or("unknown");
        let disposition = meta["disposition"].as_str().unwrap_or("");
        let result = meta["result"].as_str().unwrap_or("");
        let finished = status == "done"
            && item["work_status"] == "completed"
            && item["finished"].as_bool() == Some(true)
            && !result.trim().is_empty()
            && matches!(
                disposition,
                "completed" | "cancelled" | "superseded" | "already_satisfied"
            );
        if !finished {
            unfinished += 1;
        }
        let owner = meta["owner"].as_str().expect("validated owner");
        let owner_status = owners
            .get(owner)
            .and_then(|value| value["status"].as_str())
            .unwrap_or("unknown");
        items.push(json!({"id":id,"owner":owner,"status":status,"work_status":item["work_status"],
            "claim_generation":meta["claim_generation"],"terminal":finished,"owner_status":owner_status,
            "goal":bounded_text(item["summary"].as_str().unwrap_or(""),detail_part),
            "next_action":bounded_text(meta["next_action"].as_str().unwrap_or(""),detail_part),
            "result":bounded_text(result,detail_budget - detail_part * 2),"disposition":meta["disposition"]}));
    }
    Ok(
        json!({"root_agent":root_id,"project":root["spec"]["project"],"revision":revision,"root_assignment":assignment,
        "total":items.len(),"unfinished_count":unfinished,"all_terminal":unfinished == 0,"items":items}),
    )
}

fn accepts_work(runtime: &Value) -> Result<(), LastDbError> {
    if terminal(runtime["status"].as_str().unwrap_or(""))
        || runtime["status"] == "reconciliation_required"
        || runtime
            .get("owner_attention")
            .is_some_and(|value| !value.is_null())
        || runtime["stop_requested"].as_bool() == Some(true)
        || runtime["budget_returned"].as_bool() == Some(true)
    {
        return Err(error(
            409,
            "work_owner_unavailable",
            "Work owner is finished, stopping or requires reconciliation",
        ));
    }
    Ok(())
}

pub async fn owner_actions_snapshot(
    db: &LastDbClient,
    agent_id: &str,
) -> Result<Value, LastDbError> {
    identifier(agent_id, "agent_id")?;
    let actor = read_runtime(db, agent_id).await?;
    let root_id = actor["spec"]["root_agent"]
        .as_str()
        .ok_or_else(|| error(409, "invalid_runtime_record", "Agent has no root identity"))?;
    identifier(root_id, "root_agent")?;
    let root = if root_id == agent_id {
        actor.clone()
    } else {
        read_runtime(db, root_id).await?
    };
    if root["spec"]["project"] != actor["spec"]["project"] {
        return Err(error(
            409,
            "invalid_runtime_record",
            "Agent and root project disagree",
        ));
    }
    owner_actions_snapshot_from_root(db, root_id, &root).await
}

async fn owner_actions_snapshot_from_root(
    db: &LastDbClient,
    root_id: &str,
    root: &Value,
) -> Result<Value, LastDbError> {
    if root["spec"]["agent_id"].as_str() != Some(root_id)
        || root["spec"]["root_agent"].as_str() != Some(root_id)
        || !root["spec"]["parent_agent"].is_null()
    {
        return Err(error(
            409,
            "invalid_runtime_record",
            "Owner action root is invalid",
        ));
    }
    let empty = json!([]);
    let ids = member_ids(
        Some(root.get("owner_action_ids").unwrap_or(&empty)),
        MAX_CHILDREN,
        "owner action",
    )?;
    let slugs: Vec<String> = ids.iter().map(|id| format!("runtime-owner-{id}")).collect();
    let keys: Vec<_> = slugs
        .iter()
        .map(|slug| (SCHEMA_AGENT_DOC, root_id, Some(slug.as_str())))
        .collect();
    let rows = if keys.is_empty() {
        Vec::new()
    } else {
        db.read_keys(&keys).await?
    };
    let work_ids = member_ids(root.get("work_ids"), MAX_WORK, "work")?;
    let mut validated = Vec::with_capacity(ids.len());
    let mut requester_ids = Vec::new();
    let mut pending = 0;
    for (id, row) in ids.into_iter().zip(rows) {
        let action = body(&row.ok_or_else(|| {
            error(
                409,
                "invalid_runtime_record",
                "Owner action membership is incomplete",
            )
        })?)?;
        if action["action_id"].as_str() != Some(id.as_str())
            || action["root_agent"].as_str() != Some(root_id)
            || action["project"] != root["spec"]["project"]
            || !matches!(
                action["status"].as_str(),
                Some("pending" | "resolved" | "cancelled")
            )
        {
            return Err(error(
                409,
                "invalid_runtime_record",
                "Owner action does not match its membership",
            ));
        }
        identifier(action["agent_id"].as_str().unwrap_or(""), "agent_id")?;
        identifier(action["run_id"].as_str().unwrap_or(""), "run_id")?;
        let work_id = action["work_id"].as_str().ok_or_else(|| {
            error(
                409,
                "invalid_runtime_record",
                "Owner action work identity is invalid",
            )
        })?;
        if (!work_id.is_empty() && !work_ids.iter().any(|id| id == work_id))
            || !action["payload"].is_object()
            || serde_json::to_vec(&action["payload"])
                .map_err(|e| error(409, "invalid_runtime_record", e.to_string()))?
                .len()
                > 8 * 1024
        {
            return Err(error(
                409,
                "invalid_runtime_record",
                "Owner action scope or payload is invalid",
            ));
        }
        requester_ids.push(
            action["agent_id"]
                .as_str()
                .expect("validated requester")
                .to_string(),
        );
        pending += usize::from(action["status"] == "pending");
        validated.push((id, action));
    }
    requester_ids.sort();
    requester_ids.dedup();
    let keys: Vec<_> = requester_ids
        .iter()
        .map(|id| (SCHEMA_AGENT_DOC, id.as_str(), Some(RUNTIME_SLUG)))
        .collect();
    let rows = if keys.is_empty() {
        Vec::new()
    } else {
        db.read_keys(&keys).await?
    };
    for (id, row) in requester_ids.iter().zip(rows) {
        let requester = body(&row.ok_or_else(|| {
            error(
                409,
                "invalid_runtime_record",
                "Owner action requester is missing",
            )
        })?)?;
        if requester["spec"]["agent_id"].as_str() != Some(id.as_str())
            || requester["spec"]["root_agent"].as_str() != Some(root_id)
            || requester["spec"]["project"] != root["spec"]["project"]
        {
            return Err(error(
                409,
                "invalid_runtime_record",
                "Owner action requester belongs to another team",
            ));
        }
    }
    let mut actions = Vec::with_capacity(validated.len());
    for (id, action) in validated {
        let references = strings(action.get("references"))?;
        let references_truncated =
            references.len() > 4 || references.iter().any(|value| value.len() > 256);
        let references: Vec<String> = references
            .iter()
            .take(4)
            .map(|value| bounded_text(value, 256))
            .collect();
        actions.push(json!({"action_id":id,"agent_id":action["agent_id"],"run_id":action["run_id"],
            "root_agent":root_id,"work_id":action["work_id"],"kind":action["kind"],"status":action["status"],
            "request":bounded_text(action["request"].as_str().unwrap_or(""),512),
            "request_truncated":action["request"].as_str().unwrap_or("").len()>512,"payload":action["payload"],
            "outcome":action["outcome"],"result":bounded_text(action["result"].as_str().unwrap_or(""),1024),
            "result_truncated":action["result"].as_str().unwrap_or("").len()>1024,
            "full_reader":"get_owner_action","references":references,"references_truncated":references_truncated,"resolved_at":action["resolved_at"],"resolved_by":action["resolved_by"]}));
    }
    Ok(
        json!({"root_agent":root_id,"pending_count":pending,"total":actions.len(),"actions":actions}),
    )
}

fn request_references(args: &Value) -> Result<Vec<String>, LastDbError> {
    if args.get("references").is_some()
        && args.get("refs").is_some()
        && args["references"] != args["refs"]
    {
        return Err(error(
            400,
            "invalid_arguments",
            "Use the same value for references and refs, or supply only references",
        ));
    }
    let references = strings(args.get("references").or_else(|| args.get("refs")))?;
    if references.iter().any(|value| value.len() > 2048) {
        return Err(error(
            400,
            "invalid_arguments",
            "Keep each reference below 2048 bytes",
        ));
    }
    Ok(references)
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
    let expected = meta["claim_generation"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            error(
                409,
                "invalid_runtime_record",
                "Work claim generation is missing or invalid",
            )
        })?;
    if args["claim_generation"].as_u64() != Some(expected) {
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
    // Native external actions commit their own admission and effect receipts.
    // They must never be replayed by the management transaction retry loop.
    if crate::agent_actions::handles(&req.operation) {
        return Ok(ToolReply {
            result: crate::agent_actions::execute(db, ctx, &req).await?,
            effect: None,
        });
    }
    if crate::agent_context::handles_external(&req.operation) {
        return Ok(ToolReply {
            result: crate::agent_context::execute_external(db, ctx, &req).await?,
            effect: None,
        });
    }
    let receipt_slug = format!("runtime-op-{}", req.request_id);
    let _action_guard = if matches!(
        req.operation.as_str(),
        "assign_work" | "update_work" | "stop_agent"
    ) {
        Some(crate::agent_actions::management_lock(db, &ctx.root_agent)?)
    } else {
        None
    };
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
        let read_only = matches!(req.operation.as_str(), "inspect_agent" | "list_work")
            || crate::agent_context::read_only(&req.operation);
        if !read_only {
            let status = actor["status"].as_str().unwrap_or("");
            if ctx.run_id.starts_with("operator-") {
                if matches!(
                    status,
                    "running" | "claiming" | "waiting" | "reconciliation_required"
                ) {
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
        let mut root_touched = false;
        let args = &req.arguments;
        let mut effect = None;
        let result = match req.operation.as_str() {
            operation if crate::agent_context::handles(operation) => {
                let prepared = crate::agent_context::prepare(db, ctx, &req).await?;
                writes.extend(prepared.writes);
                prepared.result
            }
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
                if turns == 0 || turns > turn_capacity(&actor).min(64) || turns >= remaining {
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
                let completion_scope = args["completion_scope"].as_str().unwrap_or("assignment");
                if !matches!(
                    completion_scope,
                    "assignment"
                        | "implementation"
                        | "review"
                        | "feature_qualification"
                        | "original_symptom_verification"
                        | "delivery"
                ) {
                    return Err(error(400, "invalid_arguments", "Unknown completion_scope"));
                }
                let owner = args["owner_agent"]
                    .as_str()
                    .unwrap_or(&ctx.agent_id)
                    .to_string();
                let (owner_record, owner_runtime) = target_runtime(db, &owner, ctx).await?;
                if !manages(&owner_runtime, ctx) {
                    return Err(error(
                        403,
                        "out_of_scope",
                        "Assign work only to yourself or your descendants",
                    ));
                }
                accepts_work(&owner_runtime)?;
                if owner != ctx.agent_id {
                    writes.push(doc_write(
                        &owner,
                        RUNTIME_SLUG,
                        &owner_runtime,
                        &ctx.agent_id,
                        Some(&owner_record),
                    )?);
                } else if owner_record.revision != actor_record.revision {
                    continue;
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
                    "creator":ctx.agent_id,"claim_generation":1,"completion_scope":completion_scope,"status":"open","execution_started":false,"next_action":"","result":"","result_links":[],"disposition":null});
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
                root_touched = true;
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
                    let (owner_record, owner_runtime) = target_runtime(db, &owner, ctx).await?;
                    if !manages(&owner_runtime, ctx) {
                        return Err(error(
                            403,
                            "out_of_scope",
                            "New owner must be in your managed subtree",
                        ));
                    }
                    accepts_work(&owner_runtime)?;
                    if owner != ctx.agent_id {
                        writes.push(doc_write(
                            &owner,
                            RUNTIME_SLUG,
                            &owner_runtime,
                            &ctx.agent_id,
                            Some(&owner_record),
                        )?);
                    } else if owner_record.revision != actor_record.revision {
                        continue;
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
                        root_touched |= previous_owner == ctx.root_agent;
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
                    if status == "done" {
                        crate::agent_actions::assert_completion(db, ctx, &id, args).await?;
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
            "request_owner" => {
                let summary = text(args, "summary", 6000)?;
                let next = text(args, "next_action", 2000)?;
                let kind = text(args, "kind", 80)?;
                let request = text(args, "request", 6000)?;
                let work_id = optional_text(args, "work_id", 80)?;
                if !work_id.is_empty() {
                    owned_work(db, ctx, &work_id).await?;
                }
                let payload = args.get("payload").cloned().unwrap_or_else(|| json!({}));
                if !payload.is_object()
                    || serde_json::to_vec(&payload)
                        .map_err(|e| error(400, "invalid_arguments", e.to_string()))?
                        .len()
                        > 8 * 1024
                {
                    return Err(error(
                        400,
                        "invalid_arguments",
                        "Owner payload must be a JSON object below 8 KiB",
                    ));
                }
                let empty = json!([]);
                let mut actions = member_ids(
                    Some(root.get("owner_action_ids").unwrap_or(&empty)),
                    MAX_CHILDREN,
                    "owner action",
                )?;
                if actions.len() >= MAX_CHILDREN {
                    return Err(error(
                        409,
                        "owner_action_limit",
                        "This team supports at most 16 owner action references",
                    ));
                }
                let action_id = Uuid::new_v4().to_string();
                let slug = format!("runtime-owner-{action_id}");
                let now = now_rfc3339();
                let action = json!({"action_id":action_id,"root_agent":ctx.root_agent,"project":ctx.project,
                    "agent_id":ctx.agent_id,"run_id":ctx.run_id,"work_id":work_id,"kind":kind,"request":request,
                    "payload":payload,"status":"pending","result":"","references":[],"created_at":now,"updated_at":now});
                let checkpoint = json!({"summary":summary,"next_action":next,"references":request_references(args)?,"run_id":ctx.run_id,"owner_action_id":action_id,"updated_at":now});
                let current = doc(db, &ctx.agent_id, CHECKPOINT_SLUG).await?;
                writes.push(doc_write(
                    &ctx.agent_id,
                    CHECKPOINT_SLUG,
                    &checkpoint,
                    &ctx.agent_id,
                    current.as_ref(),
                )?);
                writes.push(doc_write(
                    &ctx.root_agent,
                    &slug,
                    &action,
                    &ctx.agent_id,
                    None,
                )?);
                actions.push(action_id.clone());
                root["owner_action_ids"] = json!(actions);
                actor["status"] = json!("waiting");
                actor["wait_kind"] = json!("owner");
                actor["owner_action_id"] = json!(action_id);
                actor["summary"] = checkpoint["summary"].clone();
                if ctx.agent_id == ctx.root_agent {
                    actor["owner_action_ids"] = root["owner_action_ids"].clone();
                } else {
                    writes.push(doc_write(
                        &ctx.root_agent,
                        RUNTIME_SLUG,
                        &root,
                        &ctx.agent_id,
                        Some(root_record),
                    )?);
                }
                root_touched = true;
                writes.push(doc_write(
                    &ctx.agent_id,
                    RUNTIME_SLUG,
                    &actor,
                    &ctx.agent_id,
                    Some(actor_record),
                )?);
                actor_touched = true;
                effect = Some(ToolEffect::OwnerWait {
                    action_id: action_id.clone(),
                });
                json!({"action_id":action_id,"root_agent":ctx.root_agent,"agent_id":ctx.agent_id,"run_id":ctx.run_id,"status":"pending","waiting":true})
            }
            "cancel_owner" => {
                let action_id = text(args, "action_id", 80)?;
                identifier(&action_id, "action_id")?;
                let reason = text(args, "reason", 6000)?;
                let empty = json!([]);
                let actions = member_ids(
                    Some(root.get("owner_action_ids").unwrap_or(&empty)),
                    MAX_CHILDREN,
                    "owner action",
                )?;
                if !actions.contains(&action_id) {
                    return Err(error(
                        403,
                        "out_of_scope",
                        "Owner action is not in this team",
                    ));
                }
                let slug = format!("runtime-owner-{action_id}");
                let current = doc(db, &ctx.root_agent, &slug).await?.ok_or_else(|| {
                    error(409, "invalid_runtime_record", "Owner action is missing")
                })?;
                let mut action = body(&current)?;
                if action["action_id"].as_str() != Some(action_id.as_str())
                    || action["root_agent"].as_str() != Some(ctx.root_agent.as_str())
                    || action["project"].as_str() != Some(ctx.project.as_str())
                {
                    return Err(error(
                        409,
                        "invalid_runtime_record",
                        "Owner action identity is inconsistent",
                    ));
                }
                if action["status"] != "pending" {
                    return Err(error(
                        409,
                        "owner_action_finished",
                        "Only a pending owner action may be cancelled",
                    ));
                }
                let requester = action["agent_id"].as_str().ok_or_else(|| {
                    error(
                        409,
                        "invalid_runtime_record",
                        "Owner action has no requester",
                    )
                })?;
                let (requester_record, requester_value) =
                    target_runtime(db, requester, ctx).await?;
                if !manages(&requester_value, ctx) {
                    return Err(error(
                        403,
                        "out_of_scope",
                        "Cancel only your own or your descendants' requests",
                    ));
                }
                if requester != ctx.agent_id && requester != ctx.root_agent {
                    writes.push(doc_write(
                        requester,
                        RUNTIME_SLUG,
                        &requester_value,
                        &ctx.agent_id,
                        Some(&requester_record),
                    )?);
                } else if requester == ctx.agent_id
                    && requester_record.revision != actor_record.revision
                {
                    continue;
                }
                action["status"] = json!("cancelled");
                action["outcome"] = json!("cancelled");
                action["result"] = json!(reason);
                action["resolved_by"] = json!(ctx.agent_id);
                action["resolved_at"] = json!(now_rfc3339());
                action["updated_at"] = action["resolved_at"].clone();
                writes.push(doc_write(
                    &ctx.root_agent,
                    &slug,
                    &action,
                    &ctx.agent_id,
                    Some(&current),
                )?);
                json!({"action_id":action_id,"status":"cancelled"})
            }
            "checkpoint" | "wait" | "yield" => {
                let summary = text(args, "summary", 6000)?;
                let next = optional_text(args, "next_action", 2000)?;
                let checkpoint = json!({"summary":summary,"next_action":next,"references":request_references(args)?,"run_id":ctx.run_id,"updated_at":now_rfc3339()});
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
                        actor["wait_kind"] = json!("children");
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
                if req.operation == "yield" {
                    let resume_after_secs = args
                        .get("resume_after_secs")
                        .map(|value| {
                            value.as_u64().ok_or_else(|| {
                                error(
                                    400,
                                    "invalid_arguments",
                                    "resume_after_secs must be an integer",
                                )
                            })
                        })
                        .transpose()?
                        .unwrap_or(60);
                    if !(1..=300).contains(&resume_after_secs) || next.is_empty() {
                        return Err(error(
                            400,
                            "invalid_arguments",
                            "yield requires next_action and resume_after_secs between 1 and 300",
                        ));
                    }
                    let now = now_epoch_ms();
                    actor["status"] = json!("waiting");
                    actor["wait_kind"] = json!("external");
                    actor["wake_at"] = json!(format_rfc3339_secs(
                        now.saturating_add(resume_after_secs * 1000)
                            .saturating_add(999)
                            / 1000
                    ));
                    actor["summary"] = checkpoint["summary"].clone();
                    writes.push(doc_write(
                        &ctx.agent_id,
                        RUNTIME_SLUG,
                        &actor,
                        &ctx.agent_id,
                        Some(actor_record),
                    )?);
                    actor_touched = true;
                    effect = Some(ToolEffect::Yield { resume_after_secs });
                    json!({"checkpoint_saved":true,"waiting":true,"resume_after_secs":resume_after_secs,"wake_at":actor["wake_at"]})
                } else {
                    json!({"checkpoint":checkpoint,"waiting":effect.is_some()})
                }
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
        if matches!(req.operation.as_str(), "inspect_agent" | "list_work")
            || crate::agent_context::read_only(&req.operation)
        {
            // Reads stay live: storing their replies would be a second record cache.
            return Ok(reply);
        }
        if matches!(
            req.operation.as_str(),
            "create_work" | "assign_work" | "update_work" | "cancel_owner"
        ) && ctx.agent_id != ctx.root_agent
            && !root_touched
        {
            // Completion conditionally writes this same record. Every work/action
            // mutation therefore participates in one atomic team fence.
            writes.push(doc_write(
                &ctx.root_agent,
                RUNTIME_SLUG,
                &root,
                &ctx.agent_id,
                Some(root_record),
            )?);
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
    tool_guide_for(crate::agent_role::AgentRole::Worker)
}

pub fn tool_guide_for(role: crate::agent_role::AgentRole) -> String {
    format!(
        "{}\n{}\n{}",
        management_tool_guide(role),
        crate::agent_context::tool_guide(),
        crate::agent_actions::tool_guide()
    )
}

/// Native transfer into a ready root. The old record keeps its identity and
/// brief, and the historical WorkerRun is fenced without being rewritten.
pub async fn adopt_legacy_work(
    db: &LastDbClient,
    root_id: &str,
    work_id: &str,
    expected_work: &str,
    expected_worker: &str,
    confirmed_stopped: bool,
    stop_evidence: &str,
) -> Result<Value, LastDbError> {
    identifier(root_id, "root agent")?;
    identifier(work_id, "work ID")?;
    let receipt_slug = format!("runtime-adopt-{work_id}");
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, root_id, Some(RUNTIME_SLUG)),
            (SCHEMA_AGENT_DOC, root_id, Some(receipt_slug.as_str())),
        ])
        .await?;
    if let Some(receipt) = &rows[1] {
        let prior = body(receipt)?;
        if prior["work_id"] != work_id
            || prior["expected_work_revision"] != expected_work
            || prior["expected_worker_revision"] != expected_worker
        {
            return Err(error(
                409,
                "adoption_reused",
                "Existing transfer receipt names a different snapshot",
            ));
        }
        return Ok(json!({"work_id":work_id,"root_agent":root_id,"replayed":true}));
    }
    let root_record = rows[0]
        .as_ref()
        .ok_or_else(|| error(404, "agent_not_found", "Ready root is missing"))?;
    let mut root = body(root_record)?;
    if root["status"] != "ready"
        || !root["current_run"].is_null()
        || root["spec"]["agent_id"] != root_id
        || !root["spec"]["parent_agent"].is_null()
        || !root["work_ids"].as_array().is_some_and(|v| v.is_empty())
        || !root["children"].as_array().is_some_and(|v| v.is_empty())
    {
        return Err(error(
            409,
            "adoption_root_busy",
            "Transfer requires a new ready root with no children or work",
        ));
    }
    let import =
        crate::work_ownership::inspect_import(db, work_id, confirmed_stopped, stop_evidence)
            .await?;
    if import.work.revision != expected_work
        || import
            .worker_run
            .as_ref()
            .map(|r| r.revision.as_str())
            .unwrap_or("absent")
            != expected_worker
    {
        return Err(error(
            409,
            "adoption_snapshot_changed",
            "Legacy work/worker changed; inspect before retrying",
        ));
    }
    let project = root["spec"]["project"].as_str().unwrap_or("").to_string();
    let previous = json!({"owner":import.work.record["owner_agent"],"kind":import.work.record["work_kind"],"status":import.work.record["work_status"]});
    let now = now_rfc3339();
    let mut work = import.work.record.clone();
    work["owner_agent"] = json!(root_id);
    work["work_kind"] = json!(WORK_KIND);
    work["work_status"] = json!("agent_managed");
    work["updated_at"] = json!(now);
    crate::work_index::complete_work_fields(SCHEMA_WORK_ITEM, &mut work);
    root["work_ids"] = json!([work_id]);
    let metadata = json!({"id":work_id,"parent_id":"","root_agent":root_id,"project":project,
        "owner":root_id,"creator":"owner","claim_generation":1,"status":"open",
        "execution_started":false,"next_action":"Continue the original assignment after reading retained history",
        "result":"","result_links":[],"disposition":null,"legacy_origin":previous});
    let audit = json!({"work_id":work_id,"root_agent":root_id,"expected_work_revision":expected_work,
        "expected_worker_revision":expected_worker,"previous":previous,"stop_evidence":stop_evidence,"created_at":now});
    let writes = vec![
        Write::replace(
            SCHEMA_WORK_ITEM,
            Key::hash(work_id),
            work,
            &import.work.revision,
        ),
        doc_write(root_id, RUNTIME_SLUG, &root, "owner", Some(root_record))?,
        doc_write(root_id, &work_slug(work_id), &metadata, "owner", None)?,
        doc_write(root_id, &receipt_slug, &audit, "owner", None)?,
    ];
    import.commit(db, writes).await?;
    Ok(json!({"work_id":work_id,"root_agent":root_id,"claim_generation":1,"previous":previous}))
}

fn management_tool_guide(role: crate::agent_role::AgentRole) -> String {
    let mut guide = if role.is_orchestrator() {
        "Use the native LastCorp manage MCP tool with {request_id, operation, arguments}; names below are operation values. Employees orchestrate; delegate hands-on implementation to worker subagents. "
    } else {
        "Use the real shell tool to call `lastcorp tool OP --request-id ID` with one JSON arguments object on stdin. "
    }.to_string();
    guide.push_str(r#"Choose a stable ID per intended operation; reuse it only to retry that same operation. The runtime supplies identity and credentials; never print them. Operations:
- spawn_agent: {"goal":"bounded assignment","max_turns":1}; optional agent_id and wall_time_secs. Child allocations come from your remaining turns and must leave one turn for your continuation. Give a child >=3 turns if it needs to delegate. The child goal defines its delegated role; native root_assignment preserves the original acceptance separately from this goal and mutable project context.
- inspect_agent: {"agent_id":"ID"}; defaults to yourself. Returns agent status, spec, children, remaining turns, result/summary, and checkpoint.
- message_agent: {"agent_id":"ID","message":"facts or request"}.
- stop_agent: {"agent_id":"your child ID"}. Stops owned execution; unfinished work remains.
- create_work: {"goal":"assignment","owner_agent":"your ID or descendant","parent_id":"optional existing work ID","completion_scope":"assignment|implementation|review|feature_qualification|original_symptom_verification|delivery"}. Returns id and claim_generation. Scope states the claim; a qualification result does not verify an unknown original defect.
- list_work: {"offset":0,"limit":3}. Returns a page of this project's work and runtime metadata, including claim_generation and next_offset; limit is at most 5. inspect_agent/list_work always reread current data rather than caching read replies.
- assign_work: {"work_id":"ID","owner_agent":"your ID or descendant","claim_generation":1}. Once execution_started is true, stop/reconcile the previous owner and mark doing work blocked before changing ownership. Open work whose execution never started can be reassigned directly.
- update_work: {"work_id":"ID","claim_generation":1,"status":"doing","next_action":"..."}. Status is open/doing/blocked/done. Blocked requires next_action. Done requires result describing the actual operation/version/environment/observation; optional result_links is an array and disposition is completed/cancelled/superseded/already_satisfied. Read and use the current generation from create_work or list_work.
- checkpoint: {"summary":"concise current facts","next_action":"next action","references":[]}.
- wait: {"children":["your child ID"],"summary":"current facts","next_action":"what to do after results"}. This persists your checkpoint. If waiting=true, immediately end your native provider turn with a brief final reply, allowing the runner to release your slot. Do not poll or perform more work. On resume, inspect children and continue from the checkpoint. Already-finished children return immediately.
- yield: {"summary":"current facts","next_action":"the external state to inspect on resume","references":[],"resume_after_secs":60}. Checkpoint without requiring a child, then immediately end this native turn. The same agent resumes after 1-300 seconds (default 60), subject to its remaining budget. Use this instead of polling external CI inside a long provider turn. The refs alias is accepted for references.
- request_owner: {"summary":"current facts","next_action":"what to inspect after the owner responds","kind":"install_app","request":"concrete authorized owner operation","work_id":"optional owned work ID","payload":{},"references":[]}. Payload is a JSON object below 8 KiB. This saves a durable pending owner action and checkpoint; the reply includes action_id, agent_id, run_id, root_agent and waiting=true. Immediately end this provider turn. Use this for authorized operations outside your scoped binding, not direct owner-socket access or a file-handshake workaround. The same agent resumes with the recorded owner outcome.
- cancel_owner: {"action_id":"owned pending action ID","reason":"why it is no longer needed"}. Cancel your own or your descendants' pending request. This does not claim the requester process stopped.
Your turn context lists existing work and owner actions. Update those work IDs; creating a second item does not finish the first. A root can complete only after every team work item has an explicit done disposition/result and no owner action is pending. A child can return results to its live parent; the parent retains responsibility to verify and close or explicitly resolve the work. Blocked work requires yield, owner action or reconciliation, not a claim of completion. Use isolated workspaces and existing build/review/release gates. Check actual PR/app state before repeating external actions. A source fix or merged PR is not original-symptom verification. Finish, stop, or transfer child responsibilities before your own final reply. "#);
    guide.push_str(if role.is_orchestrator() {
        "Create a worker-owned child work item for implementation through native PR, independent review, proofs and merge. Workers can delegate further. Keep the original assignment and verify team delivery before closing it. Existing PRs retain their native claim; delegate any new source work and coordinate publication only from a worker's native producer receipt. You have no implementation shell or workspace-write authority."
    } else {
        "Use your file/shell tools for assigned product work. You may spawn subagents for implementation or independent review while preserving your work claim through native merge and reporting the observed result to your parent."
    });
    guide
}
