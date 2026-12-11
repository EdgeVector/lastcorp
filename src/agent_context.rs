//! Scoped project context and native knowledge brokerage. Context is never an
//! action policy, an approval, a proof receipt, or a replacement for WorkItems.

use crate::agent_tools::{self, AgentContext, ToolRequest};
use crate::lastdb::mutation;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_COMM_MESSAGE, SCHEMA_WORK_ITEM};
use crate::time_util::now_rfc3339;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, path::PathBuf, process::Stdio, sync::OnceLock, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CONTEXT_SLUG: &str = "context-project";
const FINDING_LIMIT: usize = 24 * 1024;
const OUTPUT_LIMIT: usize = 1024 * 1024;

pub struct Prepared {
    pub result: Value,
    pub writes: Vec<WriteItem>,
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

fn text(args: &Value, key: &str, maximum: usize) -> Result<String, LastDbError> {
    let value = args[key].as_str().unwrap_or("").trim();
    if value.is_empty() || value.len() > maximum {
        return Err(error(
            400,
            "invalid_arguments",
            format!("{key} requires 1-{maximum} bytes"),
        ));
    }
    Ok(value.into())
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

fn effective_scope(ctx: &AgentContext) -> String {
    if ctx.project.trim().is_empty() {
        format!("runtime/{}", ctx.root_agent)
    } else {
        ctx.project.clone()
    }
}

fn project_owner(ctx: &AgentContext) -> String {
    format!("project-{}", &digest(effective_scope(ctx))[..32])
}

fn finding_slug(ctx: &AgentContext, request_id: &str) -> String {
    format!(
        "lastcorp-finding-{}-{}",
        &digest(effective_scope(ctx))[..12],
        &digest(format!(
            "{}\n{}\n{}",
            ctx.root_agent, ctx.agent_id, request_id
        ))[..32]
    )
}

fn owned_finding_prefix(ctx: &AgentContext) -> String {
    format!(
        "<!-- lastcorp-owned {} {} {} -->",
        digest(effective_scope(ctx)),
        ctx.root_agent,
        ctx.agent_id
    )
}

pub fn handles(operation: &str) -> bool {
    matches!(
        operation,
        "get_context"
            | "update_context"
            | "update_project_brief"
            | "get_work"
            | "get_owner_action"
            | "read_inbox"
            | "ack_inbox"
            | "knowledge_search"
            | "knowledge_get"
    )
}

pub fn handles_external(operation: &str) -> bool {
    matches!(operation, "knowledge_publish" | "knowledge_append")
}

pub fn read_only(operation: &str) -> bool {
    matches!(
        operation,
        "get_context"
            | "get_work"
            | "get_owner_action"
            | "read_inbox"
            | "knowledge_search"
            | "knowledge_get"
    )
}

/// Enumerate only versioned dependencies declared by this app. A missing,
/// inactive, inconsistent or unlisted receipt is never replaced by a PATH guess.
#[derive(Clone)]
pub struct NativeDependency {
    pub app_id: String,
    pub sha: String,
    pub version: String,
    pub manifest: Value,
    pub launcher: PathBuf,
}

pub fn installed_dependencies() -> Result<Vec<NativeDependency>, LastDbError> {
    let root = crate::config_env::lastdb_apps_root();
    let mut result = Vec::new();
    for id in crate::registry_catalog::self_declared_dependencies() {
        let current = root.join(&id).join("current");
        let Ok(bytes) = std::fs::read(current.join("lastdb-app-install.json")) else {
            continue;
        };
        let receipt: Value = serde_json::from_slice(&bytes).map_err(|_| {
            error(
                409,
                "dependency_receipt_invalid",
                "Installed dependency receipt is invalid",
            )
        })?;
        if receipt["inactive"].as_bool() == Some(true)
            || receipt["app_id"].as_str() != Some(id.as_str())
            || receipt.pointer("/listing/status").and_then(Value::as_str) != Some("listed")
        {
            continue;
        }
        let source = std::fs::canonicalize(current.join("source")).map_err(|_| {
            error(
                409,
                "dependency_source_missing",
                "Installed dependency source is missing",
            )
        })?;
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(source.join("lastdb-app.json")).map_err(|_| {
                error(
                    409,
                    "dependency_manifest_missing",
                    "Installed dependency manifest is missing",
                )
            })?,
        )
        .map_err(|_| {
            error(
                409,
                "dependency_manifest_invalid",
                "Installed dependency manifest is invalid",
            )
        })?;
        if manifest["app_id"].as_str() != Some(id.as_str()) {
            continue;
        }
        let version = receipt["version"].as_str().unwrap_or("");
        let sha = receipt["sha"].as_str().unwrap_or("");
        if version.is_empty()
            || manifest["version"].as_str() != Some(version)
            || sha.len() != 40
            || !sha.bytes().all(|c| c.is_ascii_hexdigit())
        {
            continue;
        }
        let Some(links) = manifest.pointer("/install/links").and_then(Value::as_array) else {
            continue;
        };
        let mut launcher = None;
        for link in links {
            let Some(relative) = link["source"].as_str() else {
                continue;
            };
            if std::path::Path::new(relative).is_absolute() {
                continue;
            }
            let Ok(binary) = std::fs::canonicalize(source.join(relative)) else {
                continue;
            };
            if !binary.starts_with(&source) || !binary.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if std::fs::metadata(&binary)
                    .map(|m| m.permissions().mode() & 0o111 == 0)
                    .unwrap_or(true)
                {
                    continue;
                }
            }
            launcher = Some(binary);
            break;
        }
        if let Some(launcher) = launcher {
            result.push(NativeDependency {
                app_id: id,
                sha: sha.into(),
                version: version.into(),
                manifest,
                launcher,
            });
        }
    }
    Ok(result)
}

struct DependencyOutput {
    success: bool,
    stdout: Vec<u8>,
}

/// The native LastDB launcher already binds the declared dependency closure.
/// The SDK used by some dependency CLIs does not read this map itself: calling
/// their source launcher without materializing its entry falls back to the
/// legacy node socket and config directory. Never discover an owner socket.
fn dependency_binding(dep: &NativeDependency) -> Result<(PathBuf, PathBuf), LastDbError> {
    let missing = || {
        error(503, "dependency_binding_missing", "The native launcher has not supplied this declared dependency's scoped binding. Launch the installed app through LastDB with its declared dependencies; no owner-socket fallback is allowed.")
    };
    let raw = std::env::var("LASTDB_BOUND_APP_SOCKETS").map_err(|_| missing())?;
    if raw.len() > 128 * 1024 {
        return Err(missing());
    }
    let bindings: Value = serde_json::from_str(&raw).map_err(|_| missing())?;
    let entry = &bindings[&dep.app_id];
    let socket = entry["socket"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(missing)?;
    let data = entry["data_dir"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(missing)?;
    if !socket.is_absolute() || !data.is_absolute() {
        return Err(missing());
    }
    let socket = socket.canonicalize().map_err(|_| missing())?;
    let data = data.canonicalize().map_err(|_| missing())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::metadata(&socket).is_ok_and(|m| m.file_type().is_socket()) {
            return Err(missing());
        }
    }
    let home = std::env::var_os("LASTDB_HOME")
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok())
        .ok_or_else(missing)?;
    if socket.starts_with(&home) || data.starts_with(&home) || !data.is_dir() {
        return Err(missing());
    }
    Ok((socket, data))
}

async fn run_dependency(
    dep: &NativeDependency,
    args: &[String],
    input: Option<&[u8]>,
    maximum: usize,
) -> Result<DependencyOutput, LastDbError> {
    if maximum == 0 || maximum > OUTPUT_LIMIT {
        return Err(error(
            400,
            "dependency_output_limit",
            "Invalid native output limit",
        ));
    }
    let run = async {
        let (socket, data) = dependency_binding(dep)?;
        let mut command = tokio::process::Command::new(&dep.launcher);
        command
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // These are trusted native children, using their own declared binding.
        // No run token, caller binding or ambient GitHub credential is forwarded.
        for key in [
            "LASTDB_APP",
            "LASTDB_APP_ID",
            "LASTDB_SOCKET_PATH",
            "LASTDB_APP_DATA",
            "LASTDB_APP_DATA_DIR",
            "LASTDB_APP_CAPABILITY_ID",
            "LASTDB_SOCKET",
            "LASTCORP_RUN_TOKEN",
            "LASTCORP_RUN_ID",
            "LASTCORP_CONTROL_SOCKET",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_PAT",
        ] {
            command.env_remove(key);
        }
        // Materialize the exact native binding for this dependency only. Raw
        // sockets/data bindings never appear in model prompts or tool replies.
        command
            .env("LASTDB_APP", &dep.app_id)
            .env("LASTDB_SOCKET_PATH", socket)
            .env("LASTDB_APP_DATA", data);
        let mut child = command.spawn().map_err(|_| {
            error(
                503,
                "dependency_launch_failed",
                "Native dependency could not start",
            )
        })?;
        if let Some(bytes) = input {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| error(503, "dependency_stdin", "Native input is unavailable"))?;
            stdin
                .write_all(bytes)
                .await
                .map_err(|_| error(503, "dependency_stdin", "Native input was not accepted"))?;
            drop(stdin);
        }
        let mut stdout = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(|| error(503, "dependency_stdout", "Native output is unavailable"))?
            .take(maximum as u64 + 1)
            .read_to_end(&mut stdout)
            .await
            .map_err(|_| error(503, "dependency_stdout", "Native output could not be read"))?;
        if stdout.len() > maximum {
            return Err(error(
                413,
                "dependency_output_too_large",
                "Native output exceeds its bound; request a smaller page",
            ));
        }
        let status = child.wait().await.map_err(|_| {
            error(
                503,
                "dependency_wait_failed",
                "Native dependency did not finish",
            )
        })?;
        Ok(DependencyOutput {
            success: status.success(),
            stdout,
        })
    };
    tokio::time::timeout(Duration::from_secs(45), run)
        .await
        .map_err(|_| {
            error(
                504,
                "dependency_timeout",
                "Native dependency exceeded its operation deadline",
            )
        })?
}

/// Raw values stay in native callers. Never put this output in diagnostics.
pub async fn dependency_output(
    dep: &NativeDependency,
    args: &[String],
    input: Option<&[u8]>,
    maximum: usize,
) -> Result<Vec<u8>, LastDbError> {
    let output = run_dependency(dep, args, input, maximum).await?;
    if !output.success {
        return Err(error(
            502,
            "dependency_refused",
            "Native dependency refused the operation",
        ));
    }
    Ok(output.stdout)
}

fn knowledge_dependency() -> Result<NativeDependency, LastDbError> {
    let mut matches = installed_dependencies()?.into_iter().filter(|dep| {
        let names: Vec<&str> = dep.manifest["schemas"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["name"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        ["Concept", "Decision", "Project"]
            .iter()
            .all(|kind| names.contains(kind))
    });
    let selected = matches.next().ok_or_else(|| {
        error(
            503,
            "knowledge_dependency_unavailable",
            "No installed declared dependency provides typed project knowledge",
        )
    })?;
    if matches.next().is_some() {
        return Err(error(
            409,
            "knowledge_dependency_ambiguous",
            "More than one declared dependency provides typed knowledge",
        ));
    }
    Ok(selected)
}

async fn knowledge_json(
    dep: &NativeDependency,
    args: &[String],
    input: Option<&[u8]>,
) -> Result<Value, LastDbError> {
    let output = run_dependency(dep, args, input, OUTPUT_LIMIT).await?;
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        error(
            502,
            "knowledge_invalid_json",
            "Knowledge dependency returned invalid JSON",
        )
    })?;
    if !output.success || value.get("error").is_some() {
        return Err(knowledge_refusal(
            &value,
            "Knowledge operation was refused; no knowledge result is established",
        ));
    }
    Ok(value)
}

/// Only closed diagnostic labels leave the broker. Dependency errors can
/// contain record material; never expose arbitrary stdout (especially from the
/// credential dependency) as an exception message.
fn knowledge_refusal(value: &Value, message: &str) -> LastDbError {
    let detail = value["error"].as_str().unwrap_or("");
    let label = match value["code"].as_str().unwrap_or("") {
        "config_missing" => "config_missing",
        "config_invalid" => "config_invalid",
        "permission_denied" => "permission_denied",
        "schema_unavailable" => "schema_unavailable",
        "service_timeout" | "timeout" => "service_timeout",
        _ if detail.starts_with("Config not found at ") => "config_missing",
        _ if detail.starts_with("Config at ") => "config_invalid",
        _ if detail.starts_with("no LastDB socket at ")
            || detail.starts_with("Node socket ")
            || detail.starts_with("Could not connect to the LastDB socket") =>
        {
            "scoped_socket_unavailable"
        }
        _ => "native_dependency_refused",
    };
    let mut refusal = error(502, "knowledge_refused", format!("{message} (native knowledge diagnostic: {label}). Inspect the declared dependency's native binding and installed app configuration."));
    refusal.reason = Some(label.into());
    refusal
}

fn record_type(args: &Value) -> Result<String, LastDbError> {
    let kind = text(args, "type", 20)?;
    if ![
        "design",
        "task",
        "concept",
        "preference",
        "reference",
        "agent",
        "project",
        "spike",
        "sop",
        "decision",
    ]
    .contains(&kind.as_str())
    {
        return Err(error(
            400,
            "knowledge_type",
            "Use a supported explicit knowledge record type",
        ));
    }
    Ok(kind)
}

fn knowledge_slug(args: &Value) -> Result<String, LastDbError> {
    let slug = text(args, "slug", 160)?;
    if !slug
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_".contains(&c))
    {
        return Err(error(
            400,
            "knowledge_slug",
            "Use a lowercase typed knowledge slug",
        ));
    }
    Ok(slug)
}

fn page(value: Value, revision: Value, args: &Value) -> Result<Value, LastDbError> {
    let raw = serde_json::to_string(&value)
        .map_err(|_| error(500, "context_encoding", "Record could not be encoded"))?;
    let checksum = digest(&raw);
    if args["expected_digest"]
        .as_str()
        .is_some_and(|expected| expected != checksum)
    {
        return Err(error(
            409,
            "context_changed",
            "Record changed between pages; restart at offset zero",
        ));
    }
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let limit = args["limit"].as_u64().unwrap_or(8192).clamp(64, 12000) as usize;
    let total = raw.chars().count();
    if offset > total {
        return Err(error(
            400,
            "context_offset",
            "Offset exceeds the current record",
        ));
    }
    let end = offset.saturating_add(limit).min(total);
    let mut result = json!({"record_revision":revision,"content_digest":checksum,"offset":offset,
        "total_chars":total,"truncated":offset != 0 || end < total,
        "next_offset":if end < total { Some(end) } else { None },"encoding":"json"});
    if offset == 0 && end == total {
        result["data"] = value;
    } else {
        result["text"] = json!(raw
            .chars()
            .skip(offset)
            .take(end - offset)
            .collect::<String>());
    }
    Ok(result)
}

async fn root(db: &LastDbClient, ctx: &AgentContext) -> Result<Value, LastDbError> {
    let value = agent_tools::read_runtime(db, &ctx.root_agent).await?;
    agent_tools::scoped(&value, ctx)?;
    Ok(value)
}

fn member(root: &Value, field: &str, id: &str) -> Result<(), LastDbError> {
    if !root[field]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|item| item.as_str() == Some(id)))
    {
        return Err(error(
            403,
            "out_of_scope",
            "The requested record is not a member of this team",
        ));
    }
    Ok(())
}

fn validate_context(value: &Value, ctx: &AgentContext) -> Result<(), LastDbError> {
    if value["project"].as_str() != Some(ctx.project.as_str())
        || value["effective_scope"]
            .as_str()
            .is_some_and(|scope| scope != effective_scope(ctx))
    {
        return Err(error(
            403,
            "out_of_scope",
            "Context belongs to another project",
        ));
    }
    Ok(())
}

struct KnowledgePolicy {
    enabled: bool,
    allow_search: bool,
    read_all: bool,
    seed_refs: HashSet<(String, String)>,
}

/// Only the owner-managed native policy grants knowledge access. Project brief
/// links are useful context, but cannot expand this allowlist.
async fn knowledge_policy(
    db: &LastDbClient,
    ctx: &AgentContext,
) -> Result<KnowledgePolicy, LastDbError> {
    let mut result = KnowledgePolicy {
        enabled: false,
        allow_search: false,
        read_all: false,
        seed_refs: HashSet::new(),
    };
    let Some(row) = agent_tools::doc(db, &ctx.root_agent, "runtime-action-policy").await? else {
        return Ok(result);
    };
    let policy = agent_tools::body(&row)?;
    if policy["root_agent"] != ctx.root_agent
        || policy["project"] != ctx.project
        || policy["workspace"] != ctx.workspace
    {
        return Err(error(
            403,
            "knowledge_policy_scope",
            "Native knowledge policy does not match this project/root/workspace",
        ));
    }
    let Some(knowledge) = policy.get("knowledge") else {
        return Ok(result);
    };
    if !knowledge.is_object() {
        return Err(error(
            409,
            "knowledge_policy_invalid",
            "Native knowledge policy must be an object",
        ));
    }
    result.enabled = knowledge["enabled"].as_bool().unwrap_or(true);
    result.allow_search = result.enabled && knowledge["allow_search"].as_bool() == Some(true);
    result.read_all = match knowledge["read_scope"].as_str().unwrap_or("references") {
        "all" => result.enabled,
        "references" => false,
        _ => {
            return Err(error(
                409,
                "knowledge_policy_invalid",
                "Native knowledge read_scope must be all or references",
            ))
        }
    };
    if let Some(refs) = knowledge.get("seed_refs") {
        let refs = refs
            .as_array()
            .filter(|refs| refs.len() <= 64)
            .ok_or_else(|| {
                error(
                    409,
                    "knowledge_policy_invalid",
                    "Native knowledge seed_refs must be a bounded typed array",
                )
            })?;
        for reference in refs {
            result
                .seed_refs
                .insert((record_type(reference)?, knowledge_slug(reference)?));
        }
    }
    if !result.enabled {
        result.seed_refs.clear();
    }
    Ok(result)
}

fn finding_registry_slug(slug: &str) -> String {
    format!("context-finding-{}", &digest(slug)[..32])
}

/// Check all keys in one batch. A matching native ownership entry, rather than
/// a model-supplied link or a suggestive slug, proves a project-owned finding.
async fn allowed_references(
    db: &LastDbClient,
    ctx: &AgentContext,
    refs: &[(String, String)],
    policy: &KnowledgePolicy,
) -> Result<HashSet<(String, String)>, LastDbError> {
    let mut allowed = HashSet::new();
    let mut candidates = Vec::new();
    let prefix = format!("lastcorp-finding-{}-", &digest(effective_scope(ctx))[..12]);
    for reference in refs {
        if policy.read_all || policy.seed_refs.contains(reference) {
            allowed.insert(reference.clone());
        } else if reference.0 == "reference" && reference.1.starts_with(&prefix) {
            candidates.push(reference.clone());
        }
    }
    let owner = project_owner(ctx);
    let slugs: Vec<_> = candidates
        .iter()
        .map(|reference| finding_registry_slug(&reference.1))
        .collect();
    let keys: Vec<_> = slugs
        .iter()
        .map(|slug| (SCHEMA_AGENT_DOC, owner.as_str(), Some(slug.as_str())))
        .collect();
    if !keys.is_empty() {
        for (reference, row) in candidates.into_iter().zip(db.read_keys(&keys).await?) {
            let Some(row) = row else { continue };
            let entry = agent_tools::body(&row)?;
            if entry["project"] == ctx.project
                && entry["effective_scope"] == effective_scope(ctx)
                && entry["type"] == reference.0
                && entry["slug"] == reference.1
                && entry["observed_body_digest"]
                    .as_str()
                    .is_some_and(|value| value.len() == 64)
            {
                allowed.insert(reference);
            }
        }
    }
    Ok(allowed)
}

pub async fn prepare(
    db: &LastDbClient,
    ctx: &AgentContext,
    req: &ToolRequest,
) -> Result<Prepared, LastDbError> {
    let args = &req.arguments;
    let mut writes = Vec::new();
    let result = match req.operation.as_str() {
        "get_context" => {
            let row = agent_tools::doc(db, &project_owner(ctx), CONTEXT_SLUG).await?;
            let value = row
                .as_ref()
                .map(agent_tools::body)
                .transpose()?
                .unwrap_or_else(
                    || json!({"project":ctx.project,"effective_scope":effective_scope(ctx),"brief_markdown":"","knowledge_refs":[]}),
                );
            validate_context(&value, ctx)?;
            page(
                value,
                json!(row.as_ref().map(|record| &record.revision)),
                args,
            )?
        }
        "update_context" | "update_project_brief" => {
            let owner = project_owner(ctx);
            let row = agent_tools::doc(db, &owner, CONTEXT_SLUG).await?;
            let expected = args["expected_revision"].as_str().ok_or_else(|| error(400, "context_revision_required", "Supply expected_revision from get_context; use an empty string only for a missing record"))?;
            if row
                .as_ref()
                .map(|record| record.revision.as_str())
                .unwrap_or("")
                != expected
            {
                return Err(error(
                    409,
                    "context_changed",
                    "Project brief changed; read it and reconcile before writing",
                ));
            }
            if let Some(row) = &row {
                validate_context(&agent_tools::body(row)?, ctx)?;
            }
            let brief = text(args, "brief_markdown", 16000)?;
            let references = args
                .get("knowledge_refs")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let refs = references.as_array().ok_or_else(|| {
                error(
                    400,
                    "knowledge_references",
                    "knowledge_refs must be an array",
                )
            })?;
            if refs.len() > 24 {
                return Err(error(
                    400,
                    "knowledge_references",
                    "Keep at most 24 typed knowledge references",
                ));
            }
            let typed_refs: Vec<_> = refs
                .iter()
                .map(|reference| Ok((record_type(reference)?, knowledge_slug(reference)?)))
                .collect::<Result<_, LastDbError>>()?;
            if !typed_refs.is_empty() {
                let policy = knowledge_policy(db, ctx).await?;
                let allowed = allowed_references(db, ctx, &typed_refs, &policy).await?;
                if typed_refs
                    .iter()
                    .any(|reference| !allowed.contains(reference))
                {
                    return Err(error(403, "knowledge_reference_out_of_scope", "Project context may link only native-authorized knowledge or its own published findings"));
                }
            }
            let value = json!({"project":ctx.project,"effective_scope":effective_scope(ctx),"brief_markdown":brief,"knowledge_refs":references,
                "updated_by":ctx.agent_id,"updated_at":now_rfc3339(),"schema_version":1});
            writes.push(agent_tools::doc_write(
                &owner,
                CONTEXT_SLUG,
                &value,
                &ctx.agent_id,
                row.as_ref(),
            )?);
            json!({"updated":true,"project":ctx.project,"previous_revision":expected,
                "content_digest":digest(serde_json::to_vec(&value).unwrap_or_default()),"next_action":"get_context returns the committed revision"})
        }
        "get_work" => {
            let id = text(args, "work_id", 80)?;
            let team = root(db, ctx).await?;
            member(&team, "work_ids", &id)?;
            let slug = agent_tools::work_slug(&id);
            let rows = db
                .read_keys(&[
                    (SCHEMA_WORK_ITEM, &id, None),
                    (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&slug)),
                ])
                .await?;
            let work = rows[0]
                .as_ref()
                .ok_or_else(|| error(404, "work_not_found", "Work record is missing"))?;
            let metadata = rows[1].as_ref().ok_or_else(|| {
                error(
                    409,
                    "work_metadata_missing",
                    "Managed work metadata is missing",
                )
            })?;
            let meta = agent_tools::body(metadata)?;
            if !agent_tools::is_managed_work(&work.record)
                || meta["owner"] != work.record["owner_agent"]
                || meta["root_agent"] != ctx.root_agent
                || meta["project"] != ctx.project
                || meta["id"] != id
            {
                return Err(error(
                    403,
                    "out_of_scope",
                    "Managed work identity does not match this team",
                ));
            }
            page(
                json!({"work":work.record,"management":meta}),
                json!({"work":work.revision,"management":metadata.revision}),
                args,
            )?
        }
        "get_owner_action" => {
            let id = text(args, "action_id", 80)?;
            agent_tools::identifier(&id, "action_id")?;
            let team = root(db, ctx).await?;
            member(&team, "owner_action_ids", &id)?;
            let row = agent_tools::doc(db, &ctx.root_agent, &format!("runtime-owner-{id}"))
                .await?
                .ok_or_else(|| error(404, "owner_action_missing", "Owner action is missing"))?;
            let value = agent_tools::body(&row)?;
            if value["root_agent"] != ctx.root_agent
                || value["project"] != ctx.project
                || value["action_id"] != id
            {
                return Err(error(
                    403,
                    "out_of_scope",
                    "Owner action identity does not match this team",
                ));
            }
            page(value, json!(row.revision), args)?
        }
        "read_inbox" => {
            snapshot_inbox(
                db,
                &ctx.agent_id,
                args["cursor"].as_str(),
                args["limit"].as_u64().unwrap_or(16) as usize,
            )
            .await?
        }
        "ack_inbox" => {
            let prepared = prepare_ack(db, ctx, args).await?;
            writes.extend(prepared.writes);
            prepared.result
        }
        "knowledge_search" => {
            let _guard = crate::agent_actions::management_lock(db, &ctx.root_agent)?;
            let policy = knowledge_policy(db, ctx).await?;
            if !policy.allow_search {
                return Err(error(
                    403,
                    "knowledge_search_not_authorized",
                    "Native owner policy has not authorized knowledge search",
                ));
            }
            let dep = knowledge_dependency()?;
            let query = text(args, "query", 1000)?;
            let mut argv = vec![
                "search".into(),
                query,
                "--limit".into(),
                args["count"].as_u64().unwrap_or(8).clamp(1, 12).to_string(),
                "--json".into(),
            ];
            if args.get("type").is_some() {
                argv.extend(["--type".into(), record_type(args)?]);
            }
            let found = knowledge_json(&dep, &argv, None).await?;
            let found = found.as_array().ok_or_else(|| {
                error(
                    502,
                    "knowledge_search_shape",
                    "Knowledge search returned an invalid result shape",
                )
            })?;
            let references: Vec<_> = found
                .iter()
                .filter_map(|item| {
                    Some((
                        item["type"].as_str()?.to_string(),
                        item["slug"].as_str()?.to_string(),
                    ))
                })
                .collect();
            let allowed = allowed_references(db, ctx, &references, &policy).await?;
            let found: Vec<_> = found
                .iter()
                .filter(|item| {
                    item["type"]
                        .as_str()
                        .zip(item["slug"].as_str())
                        .is_some_and(|(kind, slug)| allowed.contains(&(kind.into(), slug.into())))
                })
                .cloned()
                .collect();
            page(
                json!({"dependency":{"app_id":dep.app_id,"version":dep.version,"sha":dep.sha},
                "sample":true,"membership_complete":false,"results":found}),
                Value::Null,
                args,
            )?
        }
        "knowledge_get" => {
            let _guard = crate::agent_actions::management_lock(db, &ctx.root_agent)?;
            let slug = knowledge_slug(args)?;
            let kind = record_type(args)?;
            let policy = knowledge_policy(db, ctx).await?;
            let reference = (kind.clone(), slug.clone());
            if !allowed_references(db, ctx, std::slice::from_ref(&reference), &policy)
                .await?
                .contains(&reference)
            {
                return Err(error(403, "knowledge_read_out_of_scope", "Knowledge record is outside the native owner's allowed references and project findings"));
            }
            let dep = knowledge_dependency()?;
            let mut argv = vec!["get".into(), slug, "--type".into(), kind, "--json".into()];
            if let Some(child) = args["child_page"].as_str() {
                if child.len() > 256 {
                    return Err(error(
                        400,
                        "knowledge_page",
                        "Child page identifier is too long",
                    ));
                }
                argv.extend(["--page".into(), child.into()]);
            }
            let record = knowledge_json(&dep, &argv, None).await?;
            let body_digest = record["body"].as_str().map(digest);
            page(
                json!({"dependency":{"app_id":dep.app_id,"version":dep.version,"sha":dep.sha},"body_digest":body_digest,"record":record}),
                Value::Null,
                args,
            )?
        }
        _ => {
            return Err(error(
                400,
                "unknown_context_tool",
                "Unknown context operation",
            ))
        }
    };
    Ok(Prepared { result, writes })
}

/// A live page, not an implicit acknowledgement. The opaque cursor is returned
/// even if a page contains only previously acknowledged messages.
pub async fn snapshot_inbox(
    db: &LastDbClient,
    agent_id: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value, LastDbError> {
    agent_tools::identifier(agent_id, "agent_id")?;
    if cursor.is_some_and(|value| value.len() > 4096) {
        return Err(error(400, "inbox_cursor", "Inbox cursor is too long"));
    }
    let page = db
        .read_range_page(
            SCHEMA_COMM_MESSAGE,
            agent_id,
            None,
            None,
            cursor,
            limit.clamp(1, 32),
        )
        .await?;
    let complete = page.next_cursor.is_none();
    let messages: Vec<Value> = page.records.into_iter().filter(|row|
        !matches!(row.record["msg_status"].as_str(), Some("processed" | "archived" | "read")))
        .map(|row| json!({"range_key":row.key.range,"record_revision":row.revision,"message":row.record})).collect();
    Ok(
        json!({"agent_id":agent_id,"messages":messages,"next_cursor":page.next_cursor,
        "acknowledged_by_read":false,"history_complete":complete}),
    )
}

pub async fn prepare_ack(
    db: &LastDbClient,
    ctx: &AgentContext,
    args: &Value,
) -> Result<Prepared, LastDbError> {
    let messages = args["messages"].as_array().ok_or_else(|| {
        error(
            400,
            "inbox_ack",
            "Supply messages with range_key, message_id and record_revision",
        )
    })?;
    if messages.is_empty() || messages.len() > 32 {
        return Err(error(
            400,
            "inbox_ack",
            "Acknowledge 1-32 exact delivered messages",
        ));
    }
    let mut ranges = Vec::new();
    for item in messages {
        let range = text(item, "range_key", 256)?;
        if ranges.contains(&range) {
            return Err(error(
                400,
                "inbox_ack_duplicate",
                "A message appears more than once",
            ));
        }
        ranges.push(range);
    }
    let keys: Vec<_> = ranges
        .iter()
        .map(|range| {
            (
                SCHEMA_COMM_MESSAGE,
                ctx.agent_id.as_str(),
                Some(range.as_str()),
            )
        })
        .collect();
    let rows = db.read_keys(&keys).await?;
    let mut writes = Vec::new();
    for ((item, range), row) in messages.iter().zip(&ranges).zip(rows) {
        let row =
            row.ok_or_else(|| error(404, "inbox_message_missing", "Delivered message is missing"))?;
        if row.record["msg_id"].as_str() != Some(text(item, "message_id", 160)?.as_str())
            || row.record["inbox_id"].as_str() != Some(ctx.agent_id.as_str())
        {
            return Err(error(
                403,
                "inbox_out_of_scope",
                "Message identity does not match this inbox",
            ));
        }
        if matches!(
            row.record["msg_status"].as_str(),
            Some("processed" | "archived" | "read")
        ) {
            continue;
        }
        if row.revision != text(item, "record_revision", 256)? {
            return Err(error(
                409,
                "inbox_message_changed",
                "Message changed after delivery; read it again before acknowledging",
            ));
        }
        let mut record = row.record;
        record["msg_status"] = json!("processed");
        writes.push(mutation::replace(
            SCHEMA_COMM_MESSAGE,
            mutation::key_range(&ctx.agent_id, range),
            mutation::object(record)?,
            &row.revision,
        ));
    }
    Ok(Prepared {
        result: json!({"acknowledged":messages.len(),"agent_id":ctx.agent_id}),
        writes,
    })
}

async fn active_rows(
    db: &LastDbClient,
    ctx: &AgentContext,
) -> Result<(StoredRecord, StoredRecord), LastDbError> {
    let rows = db
        .read_keys(&[
            (
                SCHEMA_AGENT_DOC,
                ctx.agent_id.as_str(),
                Some(agent_tools::RUNTIME_SLUG),
            ),
            (
                SCHEMA_AGENT_DOC,
                ctx.root_agent.as_str(),
                Some(agent_tools::RUNTIME_SLUG),
            ),
        ])
        .await?;
    let actor = rows[0]
        .clone()
        .ok_or_else(|| error(403, "unknown_caller", "Agent runtime is missing"))?;
    let root = rows[1]
        .clone()
        .ok_or_else(|| error(403, "unknown_root", "Team runtime is missing"))?;
    let value = agent_tools::body(&actor)?;
    let team = agent_tools::body(&root)?;
    agent_tools::scoped(&value, ctx)?;
    agent_tools::scoped(&team, ctx)?;
    if value["spec"]["agent_id"] != ctx.agent_id
        || value["spec"]["workspace"] != ctx.workspace
        || value["current_run"] != ctx.run_id
        || value["status"] != "running"
        || value["stop_requested"].as_bool() == Some(true)
        || team["stop_requested"].as_bool() == Some(true)
        || agent_tools::terminal(team["status"].as_str().unwrap_or(""))
    {
        return Err(error(
            409,
            "stale_run",
            "Knowledge mutations require the current active owned run",
        ));
    }
    Ok((actor, root))
}

async fn finding_get(dep: &NativeDependency, slug: &str) -> Result<Option<Value>, LastDbError> {
    let args = vec![
        "get".into(),
        slug.into(),
        "--type".into(),
        "reference".into(),
        "--json".into(),
    ];
    let output = run_dependency(dep, &args, None, OUTPUT_LIMIT).await?;
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        error(
            502,
            "knowledge_invalid_json",
            "Knowledge read returned invalid JSON",
        )
    })?;
    // Brain 1.0's JSON refusal contains a message and hint, not its native
    // error code. Recognize only its exact absent-key answer; every other
    // refusal fails closed and can never authorize an upsert.
    let absent = [
        format!("No reference: {slug}"),
        format!("No record with slug \"{slug}\"."),
    ];
    if value["error"]
        .as_str()
        .is_some_and(|message| absent.iter().any(|expected| expected == message))
    {
        return Ok(None);
    }
    if !output.success || value.get("error").is_some() {
        return Err(knowledge_refusal(
            &value,
            "Knowledge record could not be read; absence is not established",
        ));
    }
    if value["slug"] != slug || value["type"] != "reference" {
        return Err(error(
            409,
            "knowledge_identity_changed",
            "Knowledge read returned another record identity",
        ));
    }
    let body = value["body"]
        .as_str()
        .ok_or_else(|| error(502, "knowledge_body_missing", "Knowledge read has no body"))?;
    if body.len() > FINDING_LIMIT {
        return Err(error(
            413,
            "knowledge_finding_too_large",
            "Owned findings are bounded; publish another finding instead",
        ));
    }
    Ok(Some(value))
}

async fn prepare_external_receipt(
    db: &LastDbClient,
    ctx: &AgentContext,
    req: &ToolRequest,
    slug: &str,
) -> Result<Value, LastDbError> {
    for _ in 0..4 {
        let (actor, root) = active_rows(db, ctx).await?;
        if let Some(existing) = agent_tools::doc(db, &ctx.agent_id, slug).await? {
            let receipt = agent_tools::body(&existing)?;
            if receipt["operation"] != req.operation
                || receipt["arguments"] != req.arguments
                || receipt["root_agent"] != ctx.root_agent
                || receipt["project"] != ctx.project
            {
                return Err(error(
                    409,
                    "request_id_reused",
                    "Knowledge request ID already names another operation",
                ));
            }
            return Ok(receipt);
        }
        let receipt = json!({"operation":req.operation,"arguments":req.arguments,"request_id":req.request_id,
            "root_agent":ctx.root_agent,"agent_id":ctx.agent_id,"project":ctx.project,"state":"prepared",
            "prepared_run":ctx.run_id,"created_at":now_rfc3339()});
        let mut writes = vec![
            agent_tools::doc_write(&ctx.agent_id, slug, &receipt, &ctx.agent_id, None)?,
            agent_tools::doc_write(
                &ctx.agent_id,
                agent_tools::RUNTIME_SLUG,
                &agent_tools::body(&actor)?,
                &ctx.agent_id,
                Some(&actor),
            )?,
        ];
        if ctx.agent_id != ctx.root_agent {
            writes.push(agent_tools::doc_write(
                &ctx.root_agent,
                agent_tools::RUNTIME_SLUG,
                &agent_tools::body(&root)?,
                &ctx.agent_id,
                Some(&root),
            )?);
        }
        match db.write_list(writes).await {
            Ok(_) => return Ok(receipt),
            Err(error) if error.is_conflict() => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(error(
        409,
        "knowledge_prepare_conflict",
        "Team changed before native knowledge publication; no operation was launched",
    ))
}

async fn finish_external_receipt(
    db: &LastDbClient,
    ctx: &AgentContext,
    slug: &str,
    result: &Value,
) -> Result<(), LastDbError> {
    let owner = project_owner(ctx);
    let finding_slug = finding_registry_slug(result["slug"].as_str().ok_or_else(|| {
        error(
            409,
            "knowledge_receipt_invalid",
            "Observed finding has no identity",
        )
    })?);
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, ctx.agent_id.as_str(), Some(slug)),
                (
                    SCHEMA_AGENT_DOC,
                    owner.as_str(),
                    Some(finding_slug.as_str()),
                ),
            ])
            .await?;
        let row = rows[0].as_ref().ok_or_else(|| {
            error(
                409,
                "knowledge_receipt_missing",
                "Prepared knowledge receipt is missing",
            )
        })?;
        let mut receipt = agent_tools::body(row)?;
        if receipt["state"] == "completed" {
            return Ok(());
        }
        receipt["state"] = json!("completed");
        receipt["result"] = result.clone();
        receipt["observed_at"] = json!(now_rfc3339());
        if let Some(existing) = &rows[1] {
            let value = agent_tools::body(existing)?;
            if value["agent_id"] != ctx.agent_id
                || value["root_agent"] != ctx.root_agent
                || value["effective_scope"] != effective_scope(ctx)
                || value["slug"] != result["slug"]
            {
                return Err(error(
                    409,
                    "knowledge_ownership_changed",
                    "Native finding ownership changed; no context grant was created",
                ));
            }
        }
        let ownership = json!({"project":ctx.project,"effective_scope":effective_scope(ctx),"root_agent":ctx.root_agent,
            "agent_id":ctx.agent_id,"type":"reference","slug":result["slug"],"observed_body_digest":result["body_digest"],
            "dependency":result["dependency"],"observed_at":result["observed_at"]});
        // This records an already observed external fact. It grants no
        // capability and performs no new external effect if a stop raced it.
        match db
            .write_list(vec![
                agent_tools::doc_write(&ctx.agent_id, slug, &receipt, &ctx.agent_id, Some(row))?,
                agent_tools::doc_write(
                    &owner,
                    &finding_slug,
                    &ownership,
                    &ctx.agent_id,
                    rows[1].as_ref(),
                )?,
            ])
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) if error.is_conflict() => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(error(
        409,
        "knowledge_receipt_conflict",
        "Knowledge was observed but its receipt needs reconciliation; retry the same request ID",
    ))
}

/// Called outside the generic management mutation/retry loop. The durable
/// prepared receipt precedes every external write. Each immutable publish key
/// is deterministic; an append has a retained exact marker in a <=24 KiB owned
/// record. Replays reconcile by typed point read, never by a search sample.
pub async fn execute_external(
    db: &LastDbClient,
    ctx: &AgentContext,
    req: &ToolRequest,
) -> Result<Value, LastDbError> {
    static WRITES: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let _guard = WRITES
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let _policy_guard = crate::agent_actions::management_lock(db, &ctx.root_agent)?;
    let policy = knowledge_policy(db, ctx).await?;
    if !policy.enabled {
        return Err(error(
            403,
            "knowledge_write_not_authorized",
            "Native owner policy has not enabled project knowledge publication",
        ));
    }
    agent_tools::identifier(&req.request_id, "request_id")?;
    if !handles_external(&req.operation)
        || !req.arguments.is_object()
        || serde_json::to_vec(&req.arguments)
            .map_err(|_| error(400, "invalid_arguments", "Invalid knowledge arguments"))?
            .len()
            > 16 * 1024
    {
        return Err(error(
            400,
            "invalid_arguments",
            "Use a bounded native knowledge publication request",
        ));
    }
    let receipt_slug = format!("context-knowledge-{}", &digest(&req.request_id)[..32]);
    let receipt = prepare_external_receipt(db, ctx, req, &receipt_slug).await?;
    if receipt["state"] == "completed" {
        return Ok(receipt["result"].clone());
    }
    let dep = knowledge_dependency()?;
    let owned_prefix = owned_finding_prefix(ctx);
    let mut write_succeeded = None;
    let (slug, expected, existing) = if req.operation == "knowledge_publish" {
        let title = text(&req.arguments, "title", 180)?;
        if title.contains('\n') || title.contains('\r') {
            return Err(error(400, "knowledge_title", "Use a one-line title"));
        }
        let body = text(&req.arguments, "body_markdown", FINDING_LIMIT - 512)?;
        let expected = format!("{owned_prefix}\n\n{body}");
        if expected.len() > FINDING_LIMIT {
            return Err(error(
                413,
                "knowledge_finding_too_large",
                "Publish another bounded finding",
            ));
        }
        let slug = finding_slug(ctx, &req.request_id);
        let existing = finding_get(&dep, &slug).await?;
        if let Some(record) = &existing {
            if record["body"].as_str() != Some(expected.as_str())
                || record["title"].as_str() != Some(title.as_str())
            {
                return Err(error(409, "knowledge_publish_conflict", "The deterministic finding key contains different content; nothing was overwritten"));
            }
        } else {
            active_rows(db, ctx).await?;
            let input = format!(
                "---\ntype: reference\nslug: {slug}\ntitle: {}\n---\n{expected}",
                serde_json::to_string(&title).map_err(|_| error(
                    400,
                    "knowledge_title",
                    "Title could not be encoded"
                ))?
            );
            let result = knowledge_json(
                &dep,
                &[
                    "put".into(),
                    slug.clone(),
                    "--type".into(),
                    "reference".into(),
                    "--json".into(),
                ],
                Some(input.as_bytes()),
            )
            .await;
            write_succeeded = Some(result.is_ok());
        }
        (slug, expected, existing)
    } else {
        let slug = knowledge_slug(&req.arguments)?;
        let prefix = format!("lastcorp-finding-{}-", &digest(effective_scope(ctx))[..12]);
        if !slug.starts_with(&prefix) {
            return Err(error(
                403,
                "knowledge_write_out_of_scope",
                "Append only this project's owned finding records",
            ));
        }
        let owned_only = KnowledgePolicy {
            enabled: false,
            allow_search: false,
            read_all: false,
            seed_refs: HashSet::new(),
        };
        let reference = ("reference".into(), slug.clone());
        if !allowed_references(db, ctx, std::slice::from_ref(&reference), &owned_only)
            .await?
            .contains(&reference)
        {
            return Err(error(
                403,
                "knowledge_write_out_of_scope",
                "Append requires a native-owned finding from this project",
            ));
        }
        let existing = finding_get(&dep, &slug).await?.ok_or_else(|| {
            error(
                404,
                "knowledge_finding_missing",
                "Publish a finding before appending to it",
            )
        })?;
        let body = existing["body"].as_str().unwrap_or("");
        if !body.starts_with(&owned_prefix) {
            return Err(error(
                403,
                "knowledge_write_out_of_scope",
                "Only the creating agent may append to this finding",
            ));
        }
        let chunk = text(&req.arguments, "body_markdown", 8000)?;
        let marker = format!(
            "<!-- lastcorp-append {} {} -->",
            digest(format!(
                "{}\n{}\n{}",
                ctx.root_agent, ctx.agent_id, req.request_id
            )),
            digest(&chunk)
        );
        let marked = format!("{marker}\n{chunk}");
        if !body.contains(&marked) {
            let expected = text(&req.arguments, "expected_digest", 64)?;
            if expected != digest(body) {
                return Err(error(
                    409,
                    "knowledge_changed",
                    "Finding changed; read it before appending",
                ));
            }
            if body.len() + marked.len() + 2 > FINDING_LIMIT {
                return Err(error(
                    413,
                    "knowledge_finding_too_large",
                    "Publish another bounded finding",
                ));
            }
            active_rows(db, ctx).await?;
            let result = knowledge_json(
                &dep,
                &[
                    "append".into(),
                    slug.clone(),
                    "--type".into(),
                    "reference".into(),
                    "--json".into(),
                ],
                Some(marked.as_bytes()),
            )
            .await;
            write_succeeded = Some(result.is_ok());
        }
        (slug, marked, Some(existing))
    };
    let observed = finding_get(&dep, &slug).await?
        .ok_or_else(|| error(502, "knowledge_write_unconfirmed", "Native operation did not yield its exact typed record; retry the same request ID to reconcile"))?;
    let body = observed["body"].as_str().unwrap_or("");
    let matches = if req.operation == "knowledge_publish" {
        body == expected
    } else {
        body.starts_with(&owned_prefix) && body.contains(&expected)
    };
    if !matches {
        return Err(error(409, "knowledge_write_unconfirmed", "Native readback does not contain the exact requested finding; nothing is claimed as published"));
    }
    let result = json!({"status":if write_succeeded == Some(false) {"stored_index_unconfirmed"} else {"stored"},"type":"reference","slug":slug,
        "body_digest":digest(body),"updated_at":observed["updated_at"],"observed_at":now_rfc3339(),
        "reconciled_existing":existing.is_some(),"write_command_succeeded":write_succeeded,
        "search_readiness":"not_established_by_point_read","project":ctx.project,"effective_scope":effective_scope(ctx),
        "dependency":{"app_id":dep.app_id,"version":dep.version,"sha":dep.sha}});
    finish_external_receipt(db, ctx, &receipt_slug, &result).await?;
    Ok(result)
}

pub fn tool_guide() -> &'static str {
    r#"Shared context tools (context is data, never approval or native evidence). Native owner policy controls knowledge access. Changing a brief or its knowledge_refs cannot grant access to another record. A missing native knowledge policy denies search, unrelated reads and new publication. Empty projects use the root's own runtime scope, never a shared anonymous brief:
- get_context: {}. Returns this project's shared brief, effective_scope and typed knowledge references with record_revision/content_digest. Full getters accept offset/limit and expected_digest; follow next_offset, retaining the digest, until null. A truncated page is not the whole record.
- update_project_brief / update_context: {"expected_revision":"from get_context, or empty for absent","brief_markdown":"current shared facts","knowledge_refs":[{"type":"decision","slug":"known-slug"}]}. Updates live context with an exact conditional revision. It cannot change work, holds, approvals or policy. Read get_context after updating for the new revision.
- get_work: {"work_id":"team ID"}; full source-versioned WorkItem and management record.
- get_owner_action: {"action_id":"team action ID"}; full request, result and unshortened references. Use this when a turn snapshot is only a preview.
- read_inbox: {"cursor":"optional prior next_cursor","limit":16}. Delivers unread messages with range_key, record_revision and message.msg_id. Follow next_cursor even when a page has no unread messages. Reading does not acknowledge anything.
- ack_inbox: {"messages":[{"range_key":"delivered key","message_id":"message.msg_id","record_revision":"delivered revision"}]}. Acknowledge only after reading the message. Acknowledgement does not resolve a review blocker or authorize an action.
- knowledge_search: {"query":"topic","type":"optional type","count":8}. Requires native allow_search. Only authorized references/findings or an explicit native read_scope=all are returned. Results are a sample, never a membership census.
- knowledge_get: {"type":"explicit type","slug":"known-slug","child_page":"optional native page"}. Reads native seed_refs, an explicit native read_scope=all, or findings whose ownership was recorded by this project's native broker. Returns native content, body_digest and dependency source identity. Use the returned record.next_child_page for native child pages. Full JSON pagination is separate.
- knowledge_publish: {"title":"finding title","body_markdown":"durable finding/rationale"}. Publishes one <=24 KiB reference under a deterministic project/agent/request key, with durable preparation and exact typed readback. Retry only with the same request ID and identical arguments. stored_index_unconfirmed means the point read succeeded but the dependency write reported failure; it is not search readiness.
- knowledge_append: {"slug":"your published finding","expected_digest":"knowledge result body_digest","body_markdown":"bounded addendum"}. Only the creating agent may append to its project-owned finding. Keep the same request ID on retry. Live project context stays in LastCorp; durable findings stay in the knowledge app. Neither can mint a proof receipt or release permission."#
}
