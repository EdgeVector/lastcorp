//! One native intake for new operational work. Templates are owner authority,
//! not agent context. A workspace is consumed by one root; it is never reset or
//! automatically recycled merely because a process or lease looks old.
use crate::agent_tools::{self, AgentSpec};
use crate::lastdb::mutation;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{
    SCHEMA_AGENT_DOC, SCHEMA_AGENT_REGISTRY, SCHEMA_AGENT_STATE, SCHEMA_COMM_MESSAGE,
    SCHEMA_WORK_ITEM,
};
use crate::time_util::now_rfc3339;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const OWNER: &str = "native-intake";
const POLICY: &str = "runtime-action-policy";

fn error(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 409,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn hash(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
fn receipt_key(id: &str) -> String {
    format!("runtime-intake-{}", hash(id))
}
fn template_key(scope: &str) -> String {
    format!("runtime-template-{}", hash(scope))
}
fn root_id(id: &str) -> String {
    format!("managed-{}", &hash(id)[..32])
}

fn bounded(value: &str, maximum: usize) -> &str {
    let mut end = value.len().min(maximum);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn required(value: &Value, key: &str, maximum: usize) -> Result<String, LastDbError> {
    let text = value[key].as_str().unwrap_or("").trim();
    if text.is_empty() || text.len() > maximum {
        return Err(error(
            "intake_policy",
            format!("{key} must contain 1-{maximum} bytes"),
        ));
    }
    Ok(text.into())
}

fn scope(record: &Value) -> Result<String, LastDbError> {
    let value = record["project_key"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| record["domain"].as_str())
        .unwrap_or("")
        .trim();
    if value.is_empty() || value.len() > 256 {
        return Err(error(
            "intake_scope",
            "Work needs one explicit domain or project_key",
        ));
    }
    Ok(value.into())
}

fn workspace(value: &Value) -> Result<PathBuf, LastDbError> {
    let supplied = PathBuf::from(required(value, "workspace", 4096)?);
    let canonical = supplied
        .canonicalize()
        .map_err(|_| error("intake_workspace", "Approved workspace is unavailable"))?;
    let approved = PathBuf::from(required(value, "approved_parent", 4096)?);
    let allowed = approved.canonicalize().map_err(|_| {
        error(
            "intake_workspace",
            "The owner-approved DEV parent is unavailable",
        )
    })?;
    if approved != allowed || !allowed.is_dir() || allowed.parent().is_none() {
        return Err(error(
            "intake_workspace",
            "approved_parent must be a canonical isolated DEV parent, never the filesystem root",
        ));
    }
    if supplied != canonical
        || canonical == allowed
        || !canonical.starts_with(&allowed)
        || !canonical.is_dir()
    {
        return Err(error(
            "intake_workspace",
            "Use an existing canonical isolated DEV workspace below the owner-approved parent",
        ));
    }
    for name in ["LASTDB_HOME", "LASTDB_APP_DATA", "LASTDB_APP_DATA_DIR"] {
        if let Some(root) = std::env::var_os(name)
            .map(PathBuf::from)
            .and_then(|p| p.canonicalize().ok())
        {
            if canonical.starts_with(&root) || root.starts_with(&canonical) {
                return Err(error(
                    "intake_workspace",
                    "A workspace cannot contain native database/app state or lie inside it",
                ));
            }
        }
    }
    crate::config_env::refuse_install_tree(&canonical, "managed intake")
        .map_err(|e| error("intake_workspace", e))?;
    Ok(supplied)
}

fn validate_template(value: &Value) -> Result<PathBuf, LastDbError> {
    if value["schema_version"] != 1 {
        return Err(error("intake_policy", "Template requires schema_version 1"));
    }
    required(value, "project", 256)?;
    let workspace = workspace(value)?;
    if !value["max_turns"]
        .as_u64()
        .is_some_and(|v| (1..=64).contains(&v))
        || !value["wall_time_secs"]
            .as_u64()
            .is_some_and(|v| (15..=600).contains(&v))
        || !value["concurrency"]
            .as_u64()
            .is_some_and(|v| (1..=4).contains(&v))
    {
        return Err(error(
            "intake_policy",
            "Set 1-64 turns, 15-600 seconds per turn and concurrency 1-4",
        ));
    }
    crate::agent_actions::validate_policy(&value["action_policy"])?;
    Ok(workspace)
}

fn write_work(
    id: &str,
    record: Value,
    current: Option<&StoredRecord>,
) -> Result<WriteItem, LastDbError> {
    let record = mutation::object(record)?;
    Ok(match current {
        Some(row) => mutation::replace(SCHEMA_WORK_ITEM, mutation::key(id), record, &row.revision),
        None => mutation::create(SCHEMA_WORK_ITEM, mutation::key(id), record),
    })
}

/// An exclusive directory claim and immutable ancestor markers arbitrate all
/// overlapping roots without a scan or a growing list of historical owners.
/// Children inherit root_agent; all returned writes commit with run admission.
pub(crate) async fn workspace_claim(
    db: &LastDbClient,
    spec: &AgentSpec,
) -> Result<Vec<WriteItem>, LastDbError> {
    let supplied = Path::new(&spec.workspace);
    let canonical = supplied
        .canonicalize()
        .map_err(|_| error("intake_workspace", "Workspace is unavailable"))?;
    if canonical != supplied || !canonical.is_dir() || canonical.parent().is_none() {
        return Err(error(
            "intake_workspace",
            "Workspace must remain its original canonical non-root directory",
        ));
    }
    let mut paths = vec![spec.workspace.clone()];
    let mut ancestor = supplied.parent();
    while let Some(path) = ancestor {
        if paths.len() > 32 {
            return Err(error(
                "intake_workspace_depth",
                "Workspace may have at most 32 canonical ancestors",
            ));
        }
        paths.push(path.to_string_lossy().into_owned());
        ancestor = path.parent();
    }
    let slugs: Vec<_> = paths
        .iter()
        .map(|path| format!("runtime-workspace-{}", hash(path)))
        .collect();
    let keys: Vec<_> = slugs
        .iter()
        .map(|key| (SCHEMA_AGENT_DOC, OWNER, Some(key.as_str())))
        .collect();
    let rows = db.read_keys(&keys).await?;
    let mut writes = Vec::new();
    for (index, ((path, key), row)) in paths.iter().zip(&slugs).zip(&rows).enumerate() {
        if let Some(row) = row {
            let value = agent_tools::body(row)?;
            if value["workspace"] != path.as_str() {
                return Err(error(
                    "intake_workspace_lease",
                    "Native workspace claim path does not match its key",
                ));
            }
            let kind = value["lease_kind"].as_str().unwrap_or_else(|| {
                if value["root_agent"].as_str().is_some_and(|v| !v.is_empty()) {
                    "exclusive"
                } else {
                    "invalid"
                }
            });
            match kind {
                "descendants" if index == 0 => return Err(error("intake_workspace_overlap", "Another root owns a directory below this workspace. Choose a disjoint isolated workspace; no expiry or automatic reuse is allowed.")),
                "descendants" => {}, // Shared and immutable: never update a sentinel.
                "exclusive" => {
                    if value["root_agent"] != spec.root_agent {
                        return Err(error("intake_workspace_owned", "Another root owns this workspace or an ancestor directory. Inspect that owner or choose a disjoint isolated workspace; no expiry or automatic reuse is allowed."));
                    }
                    // Preserve original work/scope provenance. This conditional
                    // same-root assertion is an ownership fence, not renewal.
                    writes.push(mutation::replace(SCHEMA_AGENT_DOC, mutation::key_range(OWNER, key), mutation::object(row.record.clone())?, &row.revision));
                }
                _ => return Err(error("intake_workspace_lease", "Native workspace claim has an unknown ownership format")),
            }
        } else {
            let value = if index == 0 {
                json!({"lease_kind":"exclusive","workspace":path,"root_agent":spec.root_agent,"scope":spec.project,"created_at":now_rfc3339()})
            } else {
                json!({"lease_kind":"descendants","workspace":path,"created_at":now_rfc3339()})
            };
            writes.push(agent_tools::doc_write(
                OWNER,
                key,
                &value,
                "owner-intake",
                None,
            )?);
        }
    }
    Ok(writes)
}

fn owner_message(id: &str, title: &str, detail: &str) -> WriteItem {
    let (_, range, record) = crate::company::comm_message(
        "FOUNDER",
        &format!("work--{id}"),
        "native-intake",
        "FOUNDER",
        "intake_blocked",
        title,
        detail,
        "unread",
        id,
    );
    mutation::create(
        SCHEMA_COMM_MESSAGE,
        mutation::key_range("FOUNDER", &range),
        record,
    )
}

async fn blocked(
    db: &LastDbClient,
    mut record: Value,
    current: Option<&StoredRecord>,
    prior: Option<&StoredRecord>,
    scope: &str,
    reason: &str,
) -> Result<Value, LastDbError> {
    let id = required(&record, "item_id", 80)?;
    let original_kind = prior
        .map(agent_tools::body)
        .transpose()?
        .map(|p| p["original_kind"].clone())
        .unwrap_or_else(|| record["work_kind"].clone());
    record["work_kind"] = json!(agent_tools::WORK_KIND);
    record["owner_agent"] = json!(OWNER);
    record["work_status"] = json!("waiting_on_founder");
    record["cto_verdict"] = json!("not_required");
    record["cto_notes"] = json!(reason);
    record["updated_at"] = json!(now_rfc3339());
    crate::work_index::complete_work_fields(SCHEMA_WORK_ITEM, &mut record);
    let receipt = json!({"kind":"native_intake_pending","work_id":id,"scope":scope,"status":"blocked","runnable":false,"root_agent":null,
        "original_kind":original_kind,"reason":reason,"updated_at":now_rfc3339()});
    let unchanged = prior
        .map(agent_tools::body)
        .transpose()?
        .is_some_and(|p| p["reason"] == reason && p["status"] == "blocked");
    let mut writes = vec![
        write_work(&id, record.clone(), current)?,
        agent_tools::doc_write(OWNER, &receipt_key(&id), &receipt, "owner-intake", prior)?,
    ];
    // This is a real paused native intake owner, not an invented runnable root
    // or an unregistered Founder identity. It has no AgentSpec or workspace and
    // cannot run the legacy model loops. First pending intake registers it in
    // the same atomic transaction as the blocked original WorkItem.
    let owners = db
        .read_keys(&[
            (SCHEMA_AGENT_REGISTRY, OWNER, None),
            (SCHEMA_AGENT_STATE, OWNER, None),
        ])
        .await?;
    let now = now_rfc3339();
    for (index, row) in owners.iter().enumerate() {
        if let Some(row) = row {
            let matches = if index == 0 {
                row.record["Capabilities"]
                    .as_array()
                    .is_some_and(|values| values.iter().any(|v| v == "native-intake"))
            } else {
                row.record["current_workflow"] == "native-intake"
            };
            if !matches {
                return Err(error("intake_owner_collision", "The reserved native intake owner belongs to another agent; reconcile it before creating work"));
            }
        } else if index == 0 {
            writes.push(mutation::create(
                SCHEMA_AGENT_REGISTRY,
                mutation::key(OWNER),
                mutation::object(json!({
                "AgentID":OWNER,"Role":"Native work intake","Capabilities":["native-intake"],
                "DomainOwnership":[],"Status":"PAUSED","CreatedAt":now}))?,
            ));
        } else {
            writes.push(mutation::create(SCHEMA_AGENT_STATE, mutation::key(OWNER), mutation::object(json!({
                "agent_id":OWNER,"title":"Native work intake","tier":"native-intake","manager_id":"FOUNDER",
                "mission":"Retain blocked work until its native owner policy and isolated workspace are registered",
                "current_focus":"Owner policy required; no runnable agent or workspace has been invented",
                "current_workflow":"native-intake","health_signal":"blocked","last_signal_summary":"Intentional native intake block",
                "cadence_seconds":"0","peers_json":"[]","owned_repos_json":"[]","last_heartbeat_at":now,"cycle_count":"0"}))?));
        }
    }
    if !unchanged {
        writes.push(owner_message(
            &id,
            "Work intake needs native owner context",
            reason,
        ));
    }
    db.write_list(writes).await?;
    Ok(record)
}

/// Atomically give the original ID to one ready common-runner root. Only writes
/// with no external effect are retried. Coordinator launch happens afterwards.
async fn prepare(
    db: &LastDbClient,
    original: Value,
    expected_workspace: Option<&Path>,
) -> Result<Value, LastDbError> {
    let id = required(&original, "item_id", 80)?;
    agent_tools::identifier(&id, "work ID")?;
    let target = scope(&original)?;
    let receipt_slug = receipt_key(&id);
    let template_slug = template_key(&target);
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_WORK_ITEM, &id, None),
                (SCHEMA_AGENT_DOC, OWNER, Some(&receipt_slug)),
                (SCHEMA_AGENT_DOC, OWNER, Some(&template_slug)),
            ])
            .await?;
        if let Some(row) = &rows[0] {
            if !agent_tools::is_managed_work(&row.record) {
                return Err(error("intake_legacy_owned", "Existing work requires explicit stopped legacy ownership transfer; intake never resets it"));
            }
            if let Some(receipt) = &rows[1] {
                let receipt = agent_tools::body(receipt)?;
                if receipt["root_agent"].is_string() {
                    return Ok(row.record.clone());
                }
            } else {
                return Err(error(
                    "intake_owner_unknown",
                    "Managed work has no native intake receipt; use its owning root",
                ));
            }
            // A pending original assignment keeps its stored scope. A fresh
            // caller cannot select another template while retaining its ID and
            // brief. Already-owned root replays above retain their old owner.
            if scope(&row.record)? != target {
                return Err(error("intake_scope_changed", "The supplied scope differs from the stored original WorkItem. Reconcile that original assignment; intake will not redirect it to another native policy."));
            }
        }
        let record = rows[0]
            .as_ref()
            .map(|r| r.record.clone())
            .unwrap_or_else(|| original.clone());
        let template_row = match &rows[2] {
            Some(row) => row,
            None => return blocked(db, record, rows[0].as_ref(), rows[1].as_ref(), &target,
                "No owner-registered native policy template for this scope. Register an approved clean isolated workspace and release/knowledge policy, then execute this original WorkItem again.").await,
        };
        let template = agent_tools::body(template_row)?;
        let path = match validate_template(&template) {
            Ok(path) => path,
            Err(e) => {
                return blocked(
                    db,
                    record,
                    rows[0].as_ref(),
                    rows[1].as_ref(),
                    &target,
                    &e.message,
                )
                .await
            }
        };
        if expected_workspace.is_some_and(|expected| expected != path.as_path()) {
            return blocked(db, record, rows[0].as_ref(), rows[1].as_ref(), &target, "The requested workspace differs from the owner-registered native template; reconcile the original request and policy before execution.").await;
        }
        if template["scope"] != target || template["owner_confirmed_clean_workspace"] != true {
            return blocked(
                db,
                record,
                rows[0].as_ref(),
                rows[1].as_ref(),
                &target,
                "The native template lacks exact scope or owner-confirmed workspace ownership.",
            )
            .await;
        }
        let root = root_id(&id);
        if agent_tools::doc(db, &root, agent_tools::RUNTIME_SLUG)
            .await?
            .is_some()
        {
            return Err(error("intake_root_unknown", "Root already exists without this intake's completed ownership receipt; inspect native state"));
        }
        let title = record["title"].as_str().unwrap_or("Operational work");
        let summary = record["summary"].as_str().unwrap_or("");
        let signal = record["validation_signal"].as_str().unwrap_or("");
        let spec = AgentSpec { agent_id: root.clone(), parent_agent: None, root_agent: root.clone(),
            project: required(&template, "project", 256)?,
            goal: format!("Original WorkItem: {id}\nTitle: {}\nAssignment: {}\nAcceptance: {}\nRead the full original record with get_work. Own planning, delegation and delivery under native policy. Preserve this original work ID; do not create a duplicate of it.", bounded(title, 500), bounded(summary, 4900), bounded(signal, 1600)),
            workspace: path.display().to_string(), max_turns: template["max_turns"].as_u64().expect("validated") as u32,
            wall_time_secs: template["wall_time_secs"].as_u64().expect("validated") };
        let workspace_writes = match workspace_claim(db, &spec).await {
            Ok(writes) => writes,
            Err(e) => {
                return blocked(
                    db,
                    record,
                    rows[0].as_ref(),
                    rows[1].as_ref(),
                    &target,
                    &e.message,
                )
                .await
            }
        };
        let original_kind = rows[1]
            .as_ref()
            .map(agent_tools::body)
            .transpose()?
            .map(|p| p["original_kind"].clone())
            .unwrap_or_else(|| record["work_kind"].clone());
        let mut work = record;
        work["owner_agent"] = json!(root);
        work["work_kind"] = json!(agent_tools::WORK_KIND);
        work["work_status"] = json!("agent_managed");
        work["cto_verdict"] = json!("not_required");
        work["cto_notes"] = json!("One common-runner root owns planning, delegation and execution under the native owner policy.");
        work["updated_at"] = json!(now_rfc3339());
        crate::work_index::complete_work_fields(SCHEMA_WORK_ITEM, &mut work);
        let mut runtime = agent_tools::initial_runtime(&spec, &[]);
        runtime["work_ids"] = json!([id]);
        let completion_scope = if original_kind == "papercut_qualification" {
            "original_symptom_verification"
        } else if template["action_policy"]["require_delivery"] == false {
            "assignment"
        } else {
            "delivery"
        };
        let metadata = json!({"id":id,"parent_id":"","root_agent":root,"project":spec.project,
            "owner":root,"creator":"native-intake","claim_generation":1,"status":"open","execution_started":false,
            "completion_scope":completion_scope,"next_action":"Read the original assignment and plan/delegate the work", "result":"","result_links":[],"disposition":null,
            "original_kind":original_kind});
        let mut policy = template["action_policy"].clone();
        policy["root_agent"] = json!(root);
        policy["project"] = json!(spec.project);
        policy["workspace"] = json!(spec.workspace);
        policy["revision_id"] = json!(uuid::Uuid::new_v4().to_string());
        policy["updated_at"] = json!(now_rfc3339());
        policy["intake_template_scope"] = json!(target);
        policy["intake_template_revision"] = json!(template_row.revision);
        let receipt = json!({"work_id":id,"scope":target,"root_agent":root,"status":"ready","original_kind":original_kind,
            "spec":spec,"concurrency":template["concurrency"],"template_revision":template_row.revision,"created_at":now_rfc3339()});
        let mut writes = agent_tools::agent_writes(&spec, &[])?;
        writes.pop(); // Replace the initial empty membership with original work membership.
        writes.extend(workspace_writes);
        writes.extend([
            agent_tools::doc_write(
                &root,
                agent_tools::RUNTIME_SLUG,
                &runtime,
                "native-intake",
                None,
            )?,
            write_work(&id, work.clone(), rows[0].as_ref())?,
            agent_tools::doc_write(
                &root,
                &agent_tools::work_slug(&id),
                &metadata,
                "native-intake",
                None,
            )?,
            agent_tools::doc_write(&root, POLICY, &policy, "owner-intake", None)?,
            agent_tools::doc_write(
                OWNER,
                &receipt_slug,
                &receipt,
                "owner-intake",
                rows[1].as_ref(),
            )?,
            mutation::replace(
                SCHEMA_AGENT_DOC,
                mutation::key_range(OWNER, &template_slug),
                mutation::object(template_row.record.clone())?,
                &template_row.revision,
            ),
        ]);
        match db.write_list(writes).await {
            Ok(_) => return Ok(work),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        "intake_conflict",
        "Intake scope or workspace ownership changed; retry the same original WorkItem",
    ))
}

pub async fn create(
    db: &LastDbClient,
    record: Value,
    auto_execute: bool,
) -> Result<Value, LastDbError> {
    let prepared = prepare_retry(db, record, None).await?;
    if auto_execute {
        return dispatch(db, prepared["item_id"].as_str().expect("prepared ID")).await;
    }
    Ok(prepared)
}

pub async fn create_project(
    db: &LastDbClient,
    record: Value,
    expected_workspace: Option<&Path>,
) -> Result<Value, LastDbError> {
    prepare_retry(db, record, expected_workspace).await
}

async fn prepare_retry(
    db: &LastDbClient,
    record: Value,
    workspace: Option<&Path>,
) -> Result<Value, LastDbError> {
    for _ in 0..4 {
        match prepare(db, record.clone(), workspace).await {
            // Only a failed write condition (409 `conflict`) is a retry. Other 409
            // refusals (workspace ownership, policy, scope) are not retries.
            Err(e) if e.is_conflict() => continue,
            result => return result,
        }
    }
    Err(error(
        "intake_conflict",
        "Native intake changed concurrently; retry the same original WorkItem",
    ))
}

/// Route execution/retry to the original owning root. The helper's durable launch
/// receipt handles lost replies.
pub async fn dispatch(db: &LastDbClient, id: &str) -> Result<Value, LastDbError> {
    agent_tools::identifier(id, "work ID")?;
    let work = db
        .read_one(SCHEMA_WORK_ITEM, id, None)
        .await?
        .ok_or_else(|| error("work_not_found", "WorkItem is missing"))?;
    if !agent_tools::is_managed_work(&work.record) {
        return Err(error(
            "intake_legacy_owned",
            "Historical legacy work is drain-only; use explicit stopped ownership transfer",
        ));
    }
    if agent_tools::doc(db, OWNER, &receipt_key(id))
        .await?
        .is_none()
    {
        let owner = work.record["owner_agent"].as_str().unwrap_or("");
        let runtime = agent_tools::read_runtime(db, owner).await?;
        let mut result = work.record;
        result["intake"] = json!({"root_agent":runtime["spec"]["root_agent"],"runtime_status":runtime["status"],
            "routed_to_owner":true,"next_action":"Use the existing root's native inspect/resume controls; intake does not replace an earlier managed owner."});
        return Ok(result);
    }
    let prepared = prepare_retry(db, work.record, None).await?;
    let receipt_row = agent_tools::doc(db, OWNER, &receipt_key(id))
        .await?
        .ok_or_else(|| error("intake_receipt", "Native intake receipt is missing"))?;
    let mut receipt = agent_tools::body(&receipt_row)?;
    let Some(root) = receipt["root_agent"].as_str().map(str::to_string) else {
        return Ok(prepared);
    };
    let runtime = agent_tools::read_runtime(db, &root).await?;
    if runtime["status"] != "ready" || !runtime["current_run"].is_null() {
        let mut result = prepared;
        result["intake"] = json!({"root_agent":root,"runtime_status":runtime["status"],"current_run":runtime["current_run"],
            "routed_to_owner":true,"next_action":"Inspect this owning root; explicit owner recovery is required for stopped or interrupted execution."});
        return Ok(result);
    }
    let spec: AgentSpec = serde_json::from_value(receipt["spec"].clone())
        .map_err(|_| error("intake_receipt", "Native launch spec is invalid"))?;
    let node_home = std::env::var_os("LASTDB_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .and_then(|p| p.canonicalize().ok())
        .ok_or_else(|| {
            error(
                "intake_node_home",
                "Native launcher must supply the real absolute LASTDB_HOME",
            )
        })?;
    let request = json!({"request_id":format!("intake-{root}"),"root_agent":root,"work_id":id,
        "node_home":node_home,"workspace":spec.workspace,"project":spec.project,"goal":spec.goal,
        "max_turns":spec.max_turns,"timeout_secs":spec.wall_time_secs,"concurrency":receipt["concurrency"]});
    let previous_launch = receipt["launch"].clone();
    let outcome = crate::provider_host::start_coordinator(&request).await;
    receipt["launch"] = match outcome {
        Ok(value) => value,
        Err(message) => json!({"started":false,"status":"owner_required","reason":message}),
    };
    receipt["updated_at"] = json!(now_rfc3339());
    // Never retry the launch from a generic transaction retry loop. A conflict
    // after launch requires inspecting its native durable helper receipt.
    let mut writes = vec![agent_tools::doc_write(
        OWNER,
        &receipt_key(id),
        &receipt,
        "native-intake",
        Some(&receipt_row),
    )?];
    if receipt["launch"]["started"] != true && receipt["launch"] != previous_launch {
        writes.push(owner_message(id, "Coordinator launch needs native owner inspection", &format!("Original WorkItem {id}; owning root {root}. The independent native coordinator has not been confirmed started. Inspect its durable intake/helper receipt; do not reset a legacy worker or create a replacement root. {}", bounded(receipt["launch"]["reason"].as_str().unwrap_or("Launch ended or its result remains uncertain."), 1600))));
    }
    db.write_list(writes).await?;
    let mut result = prepared;
    result["intake"] = json!({"root_agent":root,"launch":receipt["launch"]});
    Ok(result)
}

pub async fn act(
    db: &LastDbClient,
    id: &str,
    action: &str,
    note: Option<&str>,
) -> Result<Value, LastDbError> {
    if let Some(note) = note.filter(|s| !s.trim().is_empty()) {
        let work = db
            .read_one(SCHEMA_WORK_ITEM, id, None)
            .await?
            .ok_or_else(|| error("work_not_found", "WorkItem is missing"))?;
        let owner = work.record["owner_agent"].as_str().unwrap_or("");
        if owner == OWNER {
            return Err(error("intake_owner_context", "This work is blocked before a root exists. Register its native policy before delivering root guidance."));
        }
        let runtime = agent_tools::read_runtime(db, owner).await?;
        let root = runtime["spec"]["root_agent"]
            .as_str()
            .ok_or_else(|| error("intake_owner_context", "Work owner has no root identity"))?;
        let state = agent_tools::read_runtime(db, root).await?;
        crate::agent_owner::owner_message(
            db,
            &[
                "--agent".into(),
                root.into(),
                "--expected-run".into(),
                state["current_run"].as_str().unwrap_or("none").into(),
                "--request-id".into(),
                format!("work-note-{}", uuid::Uuid::new_v4().simple()),
                "--message".into(),
                format!("WorkItem {id} ({action}):\n{note}"),
            ],
        )
        .await?;
    }
    if matches!(
        action,
        "approve" | "resume" | "retry" | "execute" | "dispatch_worker"
    ) {
        return dispatch(db, id).await;
    }
    let work = db
        .read_one(SCHEMA_WORK_ITEM, id, None)
        .await?
        .ok_or_else(|| error("work_not_found", "WorkItem is missing"))?;
    let mut result = work.record;
    let owner = result["owner_agent"].as_str().unwrap_or("").to_string();
    if matches!(action, "pause" | "stop") && owner != OWNER {
        let runtime = agent_tools::read_runtime(db, &owner).await?;
        let root = runtime["spec"]["root_agent"].as_str().unwrap_or(&owner);
        agent_tools::request_stop_tree(db, root).await?;
        result["intake"] =
            json!({"root_agent":root,"stop_requested":true,"process_exit_confirmed":false});
    } else {
        result["intake"] = json!({"root_agent":owner,"routed_to_owner":true,"action":action,"note":note,
            "next_action":"Use the owning root's scoped work tools or native owner controls; an intake action cannot fabricate completion or reset a worker."});
    }
    Ok(result)
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|v| v == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Native owner CLI only. No model-facing dispatch exposes template writes.
pub async fn command(db: &LastDbClient, args: &[String]) -> Result<Value, LastDbError> {
    if std::env::var_os("LASTCORP_RUN_TOKEN").is_some() {
        return Err(error(
            "tool_required",
            "Agents cannot install native intake policy",
        ));
    }
    match args.first().map(String::as_str) {
        Some("dispatch") => dispatch(db, args.get(1).ok_or_else(|| error("intake_usage", "intake dispatch WORK_ID"))?).await,
        Some("inspect") => {
            let target = flag(args, "--scope").ok_or_else(|| error("intake_usage", "--scope is required"))?;
            let row = agent_tools::doc(db, OWNER, &template_key(&target)).await?;
            let mut value = row.as_ref().map(agent_tools::body).transpose()?.unwrap_or(Value::Null);
            if let Some(policy) = value["action_policy"].as_object_mut() { policy.remove("credential"); }
            Ok(json!({"scope":target,"template":value,"revision":row.as_ref().map(|r| &r.revision)}))
        }
        Some("set-policy") => {
            let target = flag(args, "--scope").filter(|s| !s.trim().is_empty() && s.len() <= 256).ok_or_else(|| error("intake_usage", "--scope is required"))?;
            let path = flag(args, "--file").ok_or_else(|| error("intake_usage", "--file is required"))?;
            let request = flag(args, "--request-id").ok_or_else(|| error("intake_usage", "--request-id is required"))?;
            agent_tools::identifier(&request, "request ID")?;
            if !args.iter().any(|s| s == "--confirm-clean-owned-workspace") { return Err(error("intake_owner_attestation", "Inspect the isolated workspace first, then use --confirm-clean-owned-workspace. Intake never resets or recycles it.")); }
            let bytes = std::fs::read(path).map_err(|_| error("intake_policy", "Cannot read native intake template"))?;
            if bytes.len() > 20 * 1024 { return Err(error("intake_policy", "Keep template below 20 KiB")); }
            let mut template: Value = serde_json::from_slice(&bytes).map_err(|_| error("intake_policy", "Template must be JSON"))?;
            validate_template(&template)?;
            template["scope"] = json!(target); template["owner_confirmed_clean_workspace"] = json!(true);
            let operation = format!("runtime-template-op-{request}");
            let key = template_key(&target);
            let rows = db.read_keys(&[(SCHEMA_AGENT_DOC, OWNER, Some(&key)), (SCHEMA_AGENT_DOC, OWNER, Some(&operation))]).await?;
            if let Some(row) = &rows[1] {
                let receipt = agent_tools::body(row)?;
                if receipt["scope"] != target || receipt["template"] != template { return Err(error("intake_request_reused", "Request ID names another native template")); }
                return Ok(receipt["result"].clone());
            }
            let result = json!({"scope":target,"registered":true,"workspace":template["workspace"],"request_id":request});
            db.write_list(vec![agent_tools::doc_write(OWNER, &key, &template, "owner", rows[0].as_ref())?,
                agent_tools::doc_write(OWNER, &operation, &json!({"scope":target,"template":template,"result":result}), "owner", None)?]).await?;
            Ok(result)
        }
        _ => Err(error("intake_usage", "lastcorp intake set-policy --scope DOMAIN_OR_PROJECT --file JSON --request-id ID --confirm-clean-owned-workspace | inspect --scope SCOPE | dispatch WORK_ID")),
    }
}
