//! Native external effects for managed agents. Models supply intent, never a
//! GitHub credential, policy, proof outcome, or another actor's identity.

use crate::agent_tools::{self, AgentContext, ToolRequest};
use crate::lastdb::mutation;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::time_util::now_rfc3339;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write as IoWrite};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const POLICY: &str = "runtime-action-policy";
const INDEX: &str = "runtime-action-index";
pub(crate) const MAX_NATIVE_ACTIONS: usize = 512;
const DEFAULT_NATIVE_ACTIONS: usize = 128;
const MAX_NATIVE_INDEX_BODY: usize = 48 * 1024;
const MAX_NATIVE_INDEX_RECORD: usize = 60 * 1024;
const MAX_OUTPUT: usize = 512 * 1024;
const CHUNK_BYTES: usize = 8 * 1024;
const MAX_BUNDLE_BYTES: u64 = 128 * 1024 * 1024;

fn error(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 409,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn text(value: &Value, key: &str, max: usize) -> Result<String, LastDbError> {
    let result = value[key].as_str().unwrap_or("").trim();
    if result.is_empty() || result.len() > max {
        return Err(error(
            "action_arguments",
            format!("{key} must contain 1-{max} bytes"),
        ));
    }
    Ok(result.into())
}

fn sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn repository(value: &str) -> bool {
    let parts: Vec<_> = value.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 100
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
}

fn digest(value: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).expect("JSON value"))
    )
}

fn slug(prefix: &str, id: &str) -> String {
    format!("runtime-{prefix}-{id}")
}

fn native_root() -> Result<PathBuf, LastDbError> {
    let path = std::env::var("LASTDB_APP_DATA_DIR")
        .or_else(|_| std::env::var("LASTDB_APP_DATA"))
        .map(PathBuf::from)
        .map_err(|_| {
            error(
                "action_native_state",
                "Native actions require the app-owned data directory",
            )
        })?
        .join("native-actions");
    std::fs::create_dir_all(&path)
        .map_err(|_| error("action_native_state", "Cannot create native action state"))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .map_err(|_| error("action_native_state", "Cannot protect native action state"))?;
    path.canonicalize()
        .map_err(|_| error("action_native_state", "Cannot resolve native action state"))
}

pub struct ActionGuard(File);
pub fn management_lock(_db: &LastDbClient, root: &str) -> Result<ActionGuard, LastDbError> {
    ActionGuard::acquire(root)
}
impl ActionGuard {
    fn acquire(root: &str) -> Result<Self, LastDbError> {
        agent_tools::identifier(root, "root agent")?;
        let path = native_root()?.join(format!("{root}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|_| error("action_lock", "Cannot open native action admission lock"))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(error(
                "action_busy",
                "Another native action or policy change is active; yield and inspect its receipt",
            ));
        }
        Ok(Self(file))
    }
}
impl Drop for ActionGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn root_fence(root: &str, row: &StoredRecord) -> Result<WriteItem, LastDbError> {
    let mut value = row.record.clone();
    value["updated_by_agent"] = json!(format!("native-action:{}", uuid::Uuid::new_v4()));
    value["updated_at"] = json!(now_rfc3339());
    Ok(mutation::replace(
        SCHEMA_AGENT_DOC,
        mutation::key_range(root, agent_tools::RUNTIME_SLUG),
        mutation::object(value)?,
        &row.revision,
    ))
}

fn action_budget(policy: &Value) -> Result<usize, LastDbError> {
    match policy.get("max_actions") {
        None => Ok(DEFAULT_NATIVE_ACTIONS),
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=MAX_NATIVE_ACTIONS as u64).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| {
                error(
                    "action_policy",
                    "max_actions must be an integer from 1 through 512",
                )
            }),
    }
}

fn indexed_action_ids(index: &Value) -> Result<Vec<String>, LastDbError> {
    let values = index["ids"]
        .as_array()
        .filter(|ids| ids.len() <= MAX_NATIVE_ACTIONS)
        .ok_or_else(|| {
            error(
                "action_index",
                "Native action history is missing or exceeds its hard bound",
            )
        })?;
    let mut seen = BTreeSet::new();
    let mut ids = Vec::with_capacity(values.len());
    for value in values {
        let id = value.as_str().ok_or_else(|| {
            error(
                "action_index",
                "Native action history contains a non-string ID",
            )
        })?;
        if agent_tools::identifier(id, "native action ID").is_err() || !seen.insert(id) {
            return Err(error(
                "action_index",
                "Native action history contains an invalid or duplicate ID",
            ));
        }
        ids.push(id.to_string());
    }
    Ok(ids)
}

/// Only this native journal may exceed the generic 24KiB runtime-body limit.
/// 512 maximum-length IDs fit within 48KiB; serialized AgentDoc data remains
/// below the database's 64KiB record ceiling. Model/context limits stay intact.
fn action_index_write(
    root: &str,
    index: &Value,
    current: Option<&StoredRecord>,
) -> Result<WriteItem, LastDbError> {
    indexed_action_ids(index)?;
    let raw = serde_json::to_string(index)
        .map_err(|_| error("action_index", "Native action index is not serializable"))?;
    if raw.len() > MAX_NATIVE_INDEX_BODY {
        return Err(error(
            "action_index",
            "Native action index exceeds its bounded body size",
        ));
    }
    let mut record = current
        .map(|row| row.record.clone())
        .unwrap_or_else(|| json!({}));
    record["owner_id"] = json!(root);
    record["doc_slug"] = json!(INDEX);
    record["title"] = json!(format!("Agent runtime / {INDEX}"));
    record["doc_kind"] = json!("agent-runtime");
    record["body_markdown"] = json!(raw);
    record["updated_by_agent"] = json!("native");
    record["updated_at"] = json!(now_rfc3339());
    if serde_json::to_vec(&record)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
        > MAX_NATIVE_INDEX_RECORD
    {
        return Err(error(
            "action_index",
            "Native action index exceeds its bounded record size",
        ));
    }
    Ok(match current {
        Some(row) => mutation::replace(
            SCHEMA_AGENT_DOC,
            mutation::key_range(root, INDEX),
            mutation::object(record)?,
            &row.revision,
        ),
        None => mutation::create(
            SCHEMA_AGENT_DOC,
            mutation::key_range(root, INDEX),
            mutation::object(record)?,
        ),
    })
}

pub(crate) fn validate_policy(value: &Value) -> Result<(), LastDbError> {
    action_budget(value)?;
    if value["schema_version"] != 1 || !repository(value["repository"].as_str().unwrap_or("")) {
        return Err(error(
            "action_policy",
            "Policy needs schema_version1 and one explicit owner/repository",
        ));
    }
    let prefix = text(value, "branch_prefix", 160)?;
    if prefix.starts_with('-') || prefix.contains("..") || !prefix.ends_with('/') {
        return Err(error(
            "action_policy",
            "Use a bounded branch prefix ending in /",
        ));
    }
    text(value, "base_branch", 100)?;
    text(&value["credential"], "app_id", 80)?;
    text(&value["credential"], "key", 160)?;
    if value["require_installed_delivery"] == true
        || value.get("installed_delivery").is_some()
        || value["allowed_actions"]
            .as_array()
            .is_some_and(|ops| ops.iter().any(|op| op == "app_deliver"))
    {
        validate_installed_target(&value["installed_delivery"])?;
    }
    if let Some(dirs) = value.get("filesystem_git_dirs") {
        let dirs = dirs
            .as_array()
            .ok_or_else(|| error("action_policy", "filesystem_git_dirs must be an array"))?;
        if dirs.len() > 4 {
            return Err(error(
                "action_policy",
                "At most four explicit native-approved Git metadata directories are allowed",
            ));
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .and_then(|p| p.canonicalize().ok())
            .ok_or_else(|| {
                error(
                    "action_policy",
                    "Cannot resolve the native owner home for Git grant validation",
                )
            })?;
        let app_data = native_root()?
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| error("action_policy", "Invalid native action state root"))?;
        for dir in dirs {
            let supplied = dir.as_str().map(Path::new).ok_or_else(|| {
                error(
                    "action_policy",
                    "Git metadata grant must be an absolute path",
                )
            })?;
            let canonical = supplied.canonicalize().map_err(|_| {
                error(
                    "action_policy",
                    "An approved Git metadata directory is unavailable",
                )
            })?;
            if !supplied.is_absolute()
                || canonical != supplied
                || home.starts_with(&canonical)
                || canonical.starts_with(&app_data)
                || !canonical.is_dir()
                || !canonical.join("HEAD").is_file()
                || !(canonical.join("objects").is_dir() || canonical.join("commondir").is_file())
            {
                return Err(error("action_policy","Git grants must name canonical Git metadata directories, never a home/root or native app/action state"));
            }
        }
    }
    if !value["required_checks"]
        .as_array()
        .is_some_and(|v| !v.is_empty() && v.len() <= 32)
        || !value["allowed_actions"].is_array()
        || !value["required_proofs"].is_array()
        || !value["holds"].is_array()
    {
        return Err(error(
            "action_policy",
            "Declare required_checks, allowed_actions, required_proofs and holds arrays",
        ));
    }
    for proof in value["required_proofs"].as_array().expect("array") {
        if !repository(proof["workflow_repository"].as_str().unwrap_or("")) {
            return Err(error(
                "action_policy",
                "Proof workflow_repository must be explicit",
            ));
        }
        for key in [
            "id",
            "workflow",
            "ref",
            "source_input",
            "required_job",
            "required_step",
        ] {
            text(proof, key, 200)?;
        }
        if !proof["required_inputs"].is_object() {
            return Err(error(
                "action_policy",
                "Proof required_inputs must be an object",
            ));
        }
    }
    Ok(())
}

fn validate_installed_target(target: &Value) -> Result<(), LastDbError> {
    crate::provider_host::validate_app_delivery_target(target)
        .map_err(|message| error("action_policy", message))
}

/// Owner-only integration: do not expose this function as a model tool.
pub async fn owner_policy(
    db: &LastDbClient,
    root: &str,
    expected_run: &str,
    request_id: &str,
    policy: Value,
) -> Result<Value, LastDbError> {
    agent_tools::identifier(request_id, "request ID")?;
    validate_policy(&policy)?;
    let _lock = ActionGuard::acquire(root)?;
    let receipt_slug = slug("policy-op", request_id);
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, root, Some(agent_tools::RUNTIME_SLUG)),
            (SCHEMA_AGENT_DOC, root, Some(POLICY)),
            (SCHEMA_AGENT_DOC, root, Some(&receipt_slug)),
        ])
        .await?;
    let current = rows[0]
        .as_ref()
        .ok_or_else(|| error("agent_not_found", "Root is missing"))?;
    let runtime = agent_tools::body(current)?;
    let run_matches = runtime["current_run"] == expected_run
        || (expected_run == "none" && runtime["current_run"].is_null());
    if runtime["spec"]["root_agent"] != root || runtime["spec"]["agent_id"] != root || !run_matches
    {
        return Err(error(
            "action_policy_scope",
            "Root/run changed while updating policy",
        ));
    }
    let intent = json!({"policy":policy,"expected_run":expected_run});
    if let Some(row) = &rows[2] {
        let receipt = agent_tools::body(row)?;
        if receipt["intent"] != intent {
            return Err(error(
                "action_request_reused",
                "Policy request ID names different intent",
            ));
        }
        return Ok(receipt["result"].clone());
    }
    let mut policy = policy;
    policy["project"] = runtime["spec"]["project"].clone();
    policy["workspace"] = runtime["spec"]["workspace"].clone();
    policy["root_agent"] = json!(root);
    policy["revision_id"] = json!(uuid::Uuid::new_v4().to_string());
    policy["updated_at"] = json!(now_rfc3339());
    let result = json!({"root_agent":root,"policy_digest":digest(&policy),"request_id":request_id,"updated":true});
    db.write_list(vec![
        root_fence(root, current)?,
        agent_tools::doc_write(root, POLICY, &policy, "owner", rows[1].as_ref())?,
        agent_tools::doc_write(
            root,
            &receipt_slug,
            &json!({"intent":intent,"result":result}),
            "owner",
            None,
        )?,
    ])
    .await?;
    Ok(result)
}

/// Holds serialize with action admission. Acknowledging a hold means any earlier
/// admitted effect has returned; later effects see the new policy revision.
pub async fn owner_hold(
    db: &LastDbClient,
    root: &str,
    expected_run: &str,
    request_id: &str,
    hold_id: &str,
    reason: &str,
    clear: bool,
) -> Result<Value, LastDbError> {
    agent_tools::identifier(hold_id, "hold ID")?;
    agent_tools::identifier(request_id, "request ID")?;
    let _lock = ActionGuard::acquire(root)?;
    let receipt_key = slug("hold-op", request_id);
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, root, Some(agent_tools::RUNTIME_SLUG)),
            (SCHEMA_AGENT_DOC, root, Some(POLICY)),
            (SCHEMA_AGENT_DOC, root, Some(&receipt_key)),
        ])
        .await?;
    let root_row = rows[0]
        .as_ref()
        .ok_or_else(|| error("agent_not_found", "Root is missing"))?;
    let runtime = agent_tools::body(root_row)?;
    let intent =
        json!({"expected_run":expected_run,"hold_id":hold_id,"reason":reason,"clear":clear});
    if let Some(row) = &rows[2] {
        let receipt = agent_tools::body(row)?;
        if receipt["intent"] != intent {
            return Err(error(
                "action_request_reused",
                "Hold request ID names different intent",
            ));
        }
        return Ok(receipt["result"].clone());
    }
    if runtime["spec"]["agent_id"] != root
        || runtime["spec"]["root_agent"] != root
        || !(runtime["current_run"] == expected_run
            || (expected_run == "none" && runtime["current_run"].is_null()))
    {
        return Err(error(
            "action_policy_scope",
            "Root/run changed while setting hold",
        ));
    }
    let row = rows[1]
        .as_ref()
        .ok_or_else(|| error("action_policy_missing", "Set native policy first"))?;
    let mut policy = agent_tools::body(row)?;
    let mut holds = policy["holds"].as_array().cloned().unwrap_or_default();
    holds.retain(|hold| hold["id"] != hold_id);
    if !clear {
        if reason.is_empty() || reason.len() > 2000 {
            return Err(error("action_policy", "Hold needs a bounded reason"));
        }
        holds.push(json!({"id":hold_id,"reason":reason}));
    }
    policy["holds"] = json!(holds);
    policy["revision_id"] = json!(uuid::Uuid::new_v4().to_string());
    policy["updated_at"] = json!(now_rfc3339());
    let result = json!({"root_agent":root,"hold_id":hold_id,"cleared":clear,"policy_revision":policy["revision_id"]});
    db.write_list(vec![
        root_fence(root, root_row)?,
        agent_tools::doc_write(root, POLICY, &policy, "owner", Some(row))?,
        agent_tools::doc_write(
            root,
            &receipt_key,
            &json!({"intent":intent,"result":result}),
            "owner",
            None,
        )?,
    ])
    .await?;
    Ok(result)
}

/// Caller holds the admission guard and commits this write atomically with its
/// authenticated owner message/audit/root fence. Informational messages do not
/// call this helper. A model never receives this native policy capability.
pub async fn blocking_message_write(
    db: &LastDbClient,
    root: &str,
    hold_id: &str,
    reason: &str,
    detail_ref: Value,
    _guard: &ActionGuard,
) -> Result<WriteItem, LastDbError> {
    agent_tools::identifier(hold_id, "hold ID")?;
    if reason.is_empty() || reason.len() > 2000 {
        return Err(error(
            "action_policy",
            "Blocking feedback needs a bounded hold summary",
        ));
    }
    let row = agent_tools::doc(db, root, POLICY).await?.ok_or_else(|| {
        error(
            "action_policy_missing",
            "Cannot acknowledge enforced blocking feedback before native action policy exists",
        )
    })?;
    let mut policy = agent_tools::body(&row)?;
    let mut holds = policy["holds"].as_array().cloned().unwrap_or_default();
    holds.retain(|h| h["id"] != hold_id);
    holds.push(
        json!({"id":hold_id,"reason":reason,"detail_ref":detail_ref,"source":"owner_feedback"}),
    );
    policy["holds"] = json!(holds);
    policy["revision_id"] = json!(uuid::Uuid::new_v4().to_string());
    policy["updated_at"] = json!(now_rfc3339());
    agent_tools::doc_write(root, POLICY, &policy, "owner", Some(&row))
}

async fn credential(policy: &Value) -> Result<String, LastDbError> {
    let app = text(&policy["credential"], "app_id", 80)?;
    let key = text(&policy["credential"], "key", 160)?;
    let dependencies = crate::agent_context::installed_dependencies()?;
    let dependency = dependencies
        .iter()
        .find(|dep| dep.app_id == app)
        .ok_or_else(|| {
            error(
                "action_credential",
                "Credential dependency is not declared and installed",
            )
        })?;
    let bytes =
        crate::agent_context::dependency_output(dependency, &["get".into(), key], None, 16 * 1024)
            .await?;
    let token = String::from_utf8(bytes)
        .map_err(|_| error("action_credential", "Credential response was not UTF-8"))?;
    let token = token.trim();
    if token.is_empty() || token.contains('\n') || token.len() > 16 * 1024 {
        return Err(error(
            "action_credential",
            "Credential dependency returned an invalid token",
        ));
    }
    Ok(token.into())
}

fn binary(name: &str) -> Result<PathBuf, LastDbError> {
    for root in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let path = Path::new(root).join(name);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(error(
        "action_program_missing",
        format!("Native {name} is not installed"),
    ))
}

async fn process(
    program: &Path,
    args: &[String],
    input: Option<Vec<u8>>,
    token: Option<&str>,
    directory: &Path,
    timeout: u64,
) -> Result<Vec<u8>, LastDbError> {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env(
            "PATH",
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GH_HOST", "github.com")
        .env("GH_CONFIG_DIR", native_root()?.join("empty-gh-config"))
        .env("GH_PROMPT_DISABLED", "1")
        .current_dir(directory)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(token) = token {
        command.env("GH_TOKEN", token);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| error("action_launch", "Native command could not start"))?;
    let stdin = child.stdin.take();
    let group = child.id();
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| error("action_launch", "Native output pipe is missing"))?;
    let mut reader = tokio::spawn(async move {
        let mut captured = Vec::new();
        let mut overflow = false;
        let mut chunk = [0u8; 8192];
        loop {
            let count = stdout.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            let keep = count.min(MAX_OUTPUT.saturating_sub(captured.len()));
            captured.extend_from_slice(&chunk[..keep]);
            overflow |= keep != count;
        }
        Ok::<_, std::io::Error>((captured, overflow))
    });
    let writer = tokio::spawn(async move {
        if let Some(mut stdin) = stdin {
            if let Some(bytes) = input {
                let _ = stdin.write_all(&bytes).await;
            }
            let _ = stdin.shutdown().await;
        }
    });
    let status = match tokio::time::timeout(Duration::from_secs(timeout), child.wait()).await {
        Ok(Ok(status)) => status,
        _ => {
            let stopped = crate::router::stop_owned_command(&mut child, group)
                .await
                .is_ok();
            reader.abort();
            writer.abort();
            return Err(error(
                "action_external_unknown",
                if stopped {
                    "Native command timed out and its owned group stopped; reconcile the external outcome"
                } else {
                    "Native command stop is unconfirmed; preserve and reconcile its action"
                },
            ));
        }
    };
    let output = match tokio::time::timeout(Duration::from_secs(5), &mut reader).await {
        Ok(Ok(Ok(output))) => output,
        _ => {
            let _ = crate::router::stop_owned_command(&mut child, group).await;
            reader.abort();
            writer.abort();
            return Err(error(
                "action_external_unknown",
                "Native output did not close cleanly; reconcile its external action",
            ));
        }
    };
    let _ = writer.await;
    if !status.success() {
        return Err(error(
            "action_external_failed",
            "Native command refused the action; inspect remote state before a new request",
        ));
    }
    if output.1 {
        return Err(error(
            "action_output_limit",
            "Native output exceeds the bounded reader",
        ));
    }
    Ok(output.0)
}

async fn gh(token: &str, args: &[String], input: Option<Value>) -> Result<Vec<u8>, LastDbError> {
    process(
        &binary("gh")?,
        args,
        input.map(|v| serde_json::to_vec(&v).expect("JSON")),
        Some(token),
        &native_root()?,
        90,
    )
    .await
}

async fn graphql(token: &str, query: &str, variables: Value) -> Result<Value, LastDbError> {
    let body = json!({"query":query,"variables":variables});
    let bytes = gh(
        token,
        &["api".into(), "graphql".into(), "--input".into(), "-".into()],
        Some(body),
    )
    .await?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| error("action_external_reply", "GitHub returned invalid JSON"))?;
    if value.get("errors").is_some() {
        return Err(error(
            "action_external_reply",
            "GitHub GraphQL refused the native request",
        ));
    }
    Ok(value["data"].clone())
}

fn variables(repo: &str, number: u64) -> Value {
    let (owner, name) = repo.split_once('/').expect("validated repository");
    json!({"owner":owner,"name":name,"number":number})
}

async fn pr(token: &str, repo: &str, number: u64) -> Result<Value, LastDbError> {
    let query = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id number url title body state isDraft headRefOid baseRefOid baseRefName mergeable reviewDecision mergeCommit{oid message} author{login} commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){nodes{__typename ... on CheckRun{name status conclusion} ... on StatusContext{context state}} pageInfo{hasNextPage}}}}}}}}}";
    let value = graphql(token, query, variables(repo, number)).await?;
    let value = value["repository"]["pullRequest"].clone();
    if !value.is_object() {
        return Err(error(
            "action_pr_missing",
            "Pull request does not exist in the authorized repository",
        ));
    }
    if value["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["pageInfo"]
        ["hasNextPage"]
        == true
    {
        return Err(error(
            "action_read_incomplete",
            "PR has more checks than the bounded native reader can verify",
        ));
    }
    Ok(value)
}

async fn discussion(
    token: &str,
    repo: &str,
    number: u64,
    field: &str,
) -> Result<Vec<Value>, LastDbError> {
    let fields = match field {
        "comments" => "id body updatedAt author{login}",
        "reviews" => "id body state submittedAt author{login} commit{oid}",
        "reviewThreads" => "id isResolved isOutdated comments(first:100){nodes{id body updatedAt author{login}} pageInfo{hasNextPage}}",
        _ => return Err(error("action_read", "Unsupported discussion collection")),
    };
    let query = format!("query($owner:String!,$name:String!,$number:Int!,$cursor:String){{repository(owner:$owner,name:$name){{pullRequest(number:$number){{{field}(first:50,after:$cursor){{nodes{{{fields}}} pageInfo{{hasNextPage endCursor}}}}}}}}}}" );
    let mut vars = variables(repo, number);
    vars["cursor"] = Value::Null;
    let mut nodes = Vec::new();
    for _ in 0..20 {
        let page = graphql(token, &query, vars.clone()).await?;
        let page = &page["repository"]["pullRequest"][field];
        let items = page["nodes"]
            .as_array()
            .ok_or_else(|| error("action_read_incomplete", "Missing discussion page"))?;
        if field == "reviewThreads"
            && items
                .iter()
                .any(|v| v["comments"]["pageInfo"]["hasNextPage"] == true)
        {
            return Err(error(
                "action_read_incomplete",
                "A review thread exceeds the bounded reader; no approval was recorded",
            ));
        }
        nodes.extend(items.iter().cloned());
        if page["pageInfo"]["hasNextPage"] == false {
            return Ok(nodes);
        }
        vars["cursor"] = page["pageInfo"]["endCursor"].clone();
    }
    Err(error(
        "action_read_incomplete",
        "Discussion pagination exceeds the bounded reader",
    ))
}

async fn current_discussion(token: &str, repo: &str, number: u64) -> Result<Value, LastDbError> {
    let (comments, reviews, threads) = tokio::try_join!(
        discussion(token, repo, number, "comments"),
        discussion(token, repo, number, "reviews"),
        discussion(token, repo, number, "reviewThreads")
    )?;
    Ok(json!({"comments":comments,"reviews":reviews,"threads":threads}))
}

fn chunks(raw: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut start = 0;
    while start < raw.len() {
        let mut end = (start + CHUNK_BYTES).min(raw.len());
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        result.push(raw[start..end].into());
        start = end;
    }
    result
}

struct Admission {
    policy: Value,
    policy_revision: String,
    work_id: String,
    generation: u64,
    action: Value,
    action_slug: String,
    action_row: StoredRecord,
}

async fn admit(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
) -> Result<Result<Admission, Value>, LastDbError> {
    let read_only = matches!(
        request.operation.as_str(),
        "github_inspect"
            | "github_read"
            | "github_action_status"
            | "github_logs"
            | "app_delivery_status"
    );
    agent_tools::identifier(&request.request_id, "request ID")?;
    let action_slug = slug("action", &request.request_id);
    let work_id = text(&request.arguments, "work_id", 80)?;
    let generation = request.arguments["claim_generation"]
        .as_u64()
        .filter(|v| *v > 0)
        .ok_or_else(|| {
            error(
                "action_work",
                "Action requires the current claim_generation",
            )
        })?;
    let work_slug = format!("runtime-work-{work_id}");
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(POLICY)),
            (
                SCHEMA_AGENT_DOC,
                &ctx.root_agent,
                Some(agent_tools::RUNTIME_SLUG),
            ),
            (
                SCHEMA_AGENT_DOC,
                &ctx.agent_id,
                Some(agent_tools::RUNTIME_SLUG),
            ),
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&work_slug)),
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&action_slug)),
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(INDEX)),
        ])
        .await?;
    let policy_row = rows[0].as_ref().ok_or_else(|| {
        error(
            "action_policy_missing",
            "Native owner must set project action policy",
        )
    })?;
    let policy = agent_tools::body(policy_row)?;
    validate_policy(&policy)?;
    let root = agent_tools::body(
        rows[1]
            .as_ref()
            .ok_or_else(|| error("agent_not_found", "Root is missing"))?,
    )?;
    let actor = agent_tools::body(
        rows[2]
            .as_ref()
            .ok_or_else(|| error("agent_not_found", "Actor is missing"))?,
    )?;
    if policy["project"] != ctx.project
        || policy["workspace"] != ctx.workspace
        || policy["root_agent"] != ctx.root_agent
        || actor["current_run"] != ctx.run_id
        || actor["status"] != "running"
        || actor["stop_requested"] == true
        || root["stop_requested"] == true
        || matches!(
            root["status"].as_str(),
            Some("completed" | "stopped" | "reconciliation_required")
        )
        || actor["spec"]["project"] != ctx.project
        || actor["spec"]["root_agent"] != ctx.root_agent
    {
        return Err(error(
            "action_scope",
            "The active actor, root or project policy changed",
        ));
    }
    let work = agent_tools::body(
        rows[3]
            .as_ref()
            .ok_or_else(|| error("action_work", "Managed work metadata is missing"))?,
    )?;
    if work["owner"] != ctx.agent_id
        || work["claim_generation"] != generation
        || work["root_agent"] != ctx.root_agent
        || work["project"] != ctx.project
        || work["status"] == "done"
    {
        return Err(error(
            "action_work_changed",
            "Work ownership, generation or unfinished scope changed",
        ));
    }
    let proof_contract = if request.operation == "github_dispatch" {
        policy["required_proofs"]
            .as_array()
            .expect("proofs")
            .iter()
            .find(|p| p["id"] == request.arguments["proof_id"])
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut intent = json!({"operation":request.operation,"arguments":request.arguments,"actor":ctx.agent_id,"project":ctx.project,
        "work_id":work_id,"claim_generation":generation,"repository":policy["repository"],"base_branch":policy["base_branch"],"proof_contract":proof_contract});
    if matches!(
        request.operation.as_str(),
        "app_deliver" | "app_delivery_status"
    ) {
        intent["delivery_contract"] = policy["installed_delivery"].clone();
    }
    if let Some(row) = &rows[4] {
        let existing = agent_tools::body(row)?;
        if existing["intent"] != intent {
            return Err(error(
                "action_request_reused",
                "Action ID names different intent",
            ));
        }
        if existing["status"] == "completed" && !read_only {
            return Ok(Err(existing["result"].clone()));
        }
        if existing["effect_started"] == false {
            // A previous attempt performed only native reads. Re-admit the
            // same intent; authenticated external effects are never replayed.
        } else {
            return Err(error("action_reconciliation_required", "Action already started; inspect/reconcile its receipt instead of replaying the effect"));
        }
    }
    if !read_only
        && !policy["allowed_actions"]
            .as_array()
            .is_some_and(|v| v.iter().any(|op| op == &request.operation))
    {
        return Err(error(
            "action_not_allowed",
            "This native action is outside project policy",
        ));
    }
    let held = matches!(
        request.operation.as_str(),
        "github_merge" | "github_dispatch" | "app_deliver"
    ) && !policy["holds"].as_array().expect("holds").is_empty();
    let mut ids = rows[5]
        .as_ref()
        .map(agent_tools::body)
        .transpose()?
        .unwrap_or_else(|| json!({"ids":[]}));
    indexed_action_ids(&ids)?;
    let budget = action_budget(&policy)?;
    let list = ids["ids"]
        .as_array_mut()
        .ok_or_else(|| error("action_index", "Invalid action index"))?;
    if !list.contains(&json!(request.request_id)) {
        if list.len() >= budget {
            return Err(error(
                "action_limit",
                "Owner-authorized action budget reached; inspect native policy instead of deleting or bypassing receipts",
            ));
        }
        list.push(json!(request.request_id));
    }
    let nonce = rows[4]
        .as_ref()
        .map(agent_tools::body)
        .transpose()?
        .and_then(|v| v["effect_nonce"].as_str().map(str::to_string))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let previous = rows[4]
        .as_ref()
        .map(agent_tools::body)
        .transpose()?
        .unwrap_or(Value::Null);
    let mut action = json!({"id":request.request_id,"intent":intent,"status":"executing","effect_started":false,"effect_nonce":nonce,"policy_revision":policy["revision_id"],
        "repository":policy["repository"],"base_branch":policy["base_branch"],
        "first_admitted_run":previous["first_admitted_run"].as_str().unwrap_or(&ctx.run_id),"admitted_run":ctx.run_id,
        "attempt":previous["attempt"].as_u64().unwrap_or(0)+1,"last_blocked":previous["error"],"last_denial":previous["last_denial"],
        "created_at":previous["created_at"].as_str().map(str::to_string).unwrap_or_else(now_rfc3339),"updated_at":now_rfc3339(),"result":null});
    if held {
        let denial = json!({"request_id":request.request_id,"actor":ctx.agent_id,"run_id":ctx.run_id,
            "policy_revision":policy["revision_id"],"effect_started":false,"denied_at":now_rfc3339(),
            "error":{"code":"action_held","message":"A native release hold is active"}});
        action["status"] = json!("blocked");
        action["effect_nonce"] = Value::Null;
        action["error"] = denial["error"].clone();
        action["finished_at"] = denial["denied_at"].clone();
        // Keep the last actual native denial after a later same-intent retry
        // succeeds; changing heads or clearing a hold does not erase the fact.
        action["last_denial"] = denial;
    }
    let mut writes = vec![
        root_fence(&ctx.root_agent, rows[1].as_ref().expect("root"))?,
        agent_tools::doc_write(
            &ctx.root_agent,
            &action_slug,
            &action,
            &ctx.agent_id,
            rows[4].as_ref(),
        )?,
        action_index_write(&ctx.root_agent, &ids, rows[5].as_ref())?,
    ];
    if ctx.agent_id != ctx.root_agent {
        writes.push(root_fence(&ctx.agent_id, rows[2].as_ref().expect("actor"))?);
    }
    // Policy and work revisions are fenced in the same transaction as admission.
    writes.push(mutation::replace(
        SCHEMA_AGENT_DOC,
        mutation::key_range(&ctx.root_agent, POLICY),
        mutation::object(policy_row.record.clone())?,
        &policy_row.revision,
    ));
    let work_row = rows[3].as_ref().expect("work");
    writes.push(mutation::replace(
        SCHEMA_AGENT_DOC,
        mutation::key_range(&ctx.root_agent, &work_slug),
        mutation::object(work_row.record.clone())?,
        &work_row.revision,
    ));
    db.write_list(writes).await?;
    if held {
        return Err(error("action_held", "A native release hold is active"));
    }
    let action_row = agent_tools::doc(db, &ctx.root_agent, &action_slug)
        .await?
        .ok_or_else(|| error("action_receipt", "Admitted action receipt disappeared"))?;
    let policy_revision = policy["revision_id"].as_str().unwrap_or("").to_string();
    Ok(Ok(Admission {
        policy,
        policy_revision,
        work_id,
        generation,
        action,
        action_slug,
        action_row,
    }))
}

fn head(args: &Value) -> Result<String, LastDbError> {
    let head = text(args, "head_sha", 40)?;
    if !sha(&head) {
        return Err(error("action_head", "Use a full40-character source SHA"));
    }
    Ok(head)
}

fn number(args: &Value) -> Result<u64, LastDbError> {
    args["pr"]
        .as_u64()
        .filter(|v| *v > 0)
        .ok_or_else(|| error("action_pr", "Use a positive PR number"))
}

/// Model-facing entry point. The caller must route here outside the generic
/// management CAS retry loop; an external effect is never blindly replayed.
pub async fn execute(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
) -> Result<Value, LastDbError> {
    let _lock = ActionGuard::acquire(&ctx.root_agent)?;
    let mut admitted = match admit(db, ctx, request).await? {
        Ok(v) => v,
        Err(result) => return Ok(result),
    };
    let token = match if matches!(
        request.operation.as_str(),
        "github_read" | "app_deliver" | "app_delivery_status"
    ) {
        Ok(String::new())
    } else {
        credential(&admitted.policy).await
    } {
        Ok(v) => v,
        Err(e) => return finish(db, ctx, admitted, Err(e)).await,
    };
    let result = perform(db, ctx, request, &mut admitted, &token).await;
    finish(db, ctx, admitted, result).await
}

async fn finish(
    db: &LastDbClient,
    ctx: &AgentContext,
    mut admitted: Admission,
    result: Result<Value, LastDbError>,
) -> Result<Value, LastDbError> {
    // Internal review facts and their completed receipt publish atomically.
    // An interrupted acknowledgement must return that durable result.
    if let Some(row) = agent_tools::doc(db, &ctx.root_agent, &admitted.action_slug).await? {
        let current = agent_tools::body(&row)?;
        if current["status"] == "completed" && current["intent"] == admitted.action["intent"] {
            return Ok(current["result"].clone());
        }
    }
    match &result {
        Ok(value) => {
            admitted.action["status"] = json!("completed");
            admitted.action["result"] = if matches!(
                admitted.action["intent"]["operation"].as_str(),
                Some("github_inspect" | "github_read" | "github_action_status" | "github_logs")
            ) {
                // Full bytes live in scoped snapshot pages, not duplicated in
                // every read receipt. Read tools always fetch fresh results.
                json!({"read_id":value["read_id"],"head_sha":value["head_sha"],"pages":value["pages"],"page":value["page"],
                    "status":value["status"],"target_action_id":value["id"],"complete":value["complete"]})
            } else {
                value.clone()
            };
        }
        Err(e) => {
            admitted.action["status"] = json!(if admitted.action["effect_started"] == true {
                "uncertain"
            } else {
                "blocked"
            });
            admitted.action["error"] = json!({"code":e.code,"message":e.message});
        }
    }
    admitted.action["finished_at"] = json!(now_rfc3339());
    db.write_list(vec![agent_tools::doc_write(
        &ctx.root_agent,
        &admitted.action_slug,
        &admitted.action,
        "native",
        Some(&admitted.action_row),
    )?])
    .await?;
    result
}

async fn start_effect(
    db: &LastDbClient,
    ctx: &AgentContext,
    a: &mut Admission,
) -> Result<(), LastDbError> {
    let work_key = format!("runtime-work-{}", a.work_id);
    let rows = db
        .read_keys(&[
            (
                SCHEMA_AGENT_DOC,
                &ctx.root_agent,
                Some(agent_tools::RUNTIME_SLUG),
            ),
            (
                SCHEMA_AGENT_DOC,
                &ctx.agent_id,
                Some(agent_tools::RUNTIME_SLUG),
            ),
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&work_key)),
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(POLICY)),
        ])
        .await?;
    let root = agent_tools::body(
        rows[0]
            .as_ref()
            .ok_or_else(|| error("action_scope", "Root disappeared"))?,
    )?;
    let actor = agent_tools::body(
        rows[1]
            .as_ref()
            .ok_or_else(|| error("action_scope", "Actor disappeared"))?,
    )?;
    let work = agent_tools::body(
        rows[2]
            .as_ref()
            .ok_or_else(|| error("action_scope", "Work disappeared"))?,
    )?;
    let policy = agent_tools::body(
        rows[3]
            .as_ref()
            .ok_or_else(|| error("action_scope", "Policy disappeared"))?,
    )?;
    if root["stop_requested"] == true
        || actor["stop_requested"] == true
        || actor["status"] != "running"
        || actor["current_run"] != ctx.run_id
        || work["owner"] != ctx.agent_id
        || work["claim_generation"] != a.generation
        || work["status"] == "done"
        || policy["revision_id"] != a.policy_revision
    {
        return Err(error(
            "action_scope_changed",
            "Actor, work claim or policy changed before external effect",
        ));
    }
    a.action["effect_started"] = json!(true);
    let mut writes = vec![
        agent_tools::doc_write(
            &ctx.root_agent,
            &a.action_slug,
            &a.action,
            "native",
            Some(&a.action_row),
        )?,
        root_fence(&ctx.root_agent, rows[0].as_ref().expect("root"))?,
    ];
    if ctx.agent_id != ctx.root_agent {
        writes.push(root_fence(&ctx.agent_id, rows[1].as_ref().expect("actor"))?);
    }
    for (index, key) in [(2, work_key.as_str()), (3, POLICY)] {
        let row = rows[index].as_ref().expect("fenced record");
        writes.push(mutation::replace(
            SCHEMA_AGENT_DOC,
            mutation::key_range(&ctx.root_agent, key),
            mutation::object(row.record.clone())?,
            &row.revision,
        ));
    }
    db.write_list(writes).await?;
    a.action_row = agent_tools::doc(db, &ctx.root_agent, &a.action_slug)
        .await?
        .ok_or_else(|| error("action_receipt", "Action receipt disappeared before effect"))?;
    Ok(())
}

async fn perform(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    a: &mut Admission,
    token: &str,
) -> Result<Value, LastDbError> {
    let repo = a.policy["repository"]
        .as_str()
        .expect("policy repository")
        .to_string();
    let args = &request.arguments;
    match request.operation.as_str() {
        "github_push" => push(db, ctx, args, a, token).await,
        "github_open_pr" => open_pr(db, ctx, request, a, token).await,
        "github_dispatch" => dispatch(db, ctx, request, a, token).await,
        "github_inspect" => inspect(db, ctx, request, args, &repo, token).await,
        "github_read" => read_snapshot(db, ctx, args).await,
        "github_review" => review(db, ctx, request, args, &repo, token).await,
        "github_merge" => merge(db, ctx, request, a, token).await,
        "github_action_status" => action_status(db, ctx, args, token, &request.request_id).await,
        "github_logs" => logs(db, ctx, request, args, &a.policy, token).await,
        "app_deliver" => deliver_app(db, ctx, request, a).await,
        "app_delivery_status" => delivery_status(db, ctx, request, a).await,
        _ => Err(error(
            "action_operation",
            "Unsupported native GitHub action",
        )),
    }
}

pub async fn snapshot(db: &LastDbClient, root: &str) -> Result<Value, LastDbError> {
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, root, Some(POLICY)),
            (SCHEMA_AGENT_DOC, root, Some(INDEX)),
        ])
        .await?;
    let policy = rows[0].as_ref().map(agent_tools::body).transpose()?;
    let index = rows[1]
        .as_ref()
        .map(agent_tools::body)
        .transpose()?
        .unwrap_or_else(|| json!({"ids":[]}));
    let mut public_policy = policy.unwrap_or(Value::Null);
    let ids = indexed_action_ids(&index)?;
    let budget = action_budget(&public_policy)?;
    if let Some(value) = public_policy.as_object_mut() {
        value.remove("credential");
    }
    Ok(
        json!({"policy_revision":public_policy["revision_id"],"policy":public_policy,"action_ids":ids,
            "action_budget":{"limit":budget,"used":ids.len(),"remaining":budget.saturating_sub(ids.len()),"hard_limit":MAX_NATIVE_ACTIONS}}),
    )
}

pub fn handles(operation: &str) -> bool {
    matches!(
        operation,
        "github_push"
            | "github_open_pr"
            | "github_dispatch"
            | "github_inspect"
            | "github_read"
            | "github_review"
            | "github_merge"
            | "github_action_status"
            | "github_logs"
            | "app_deliver"
            | "app_delivery_status"
    )
}

pub fn tool_guide() -> &'static str {
    r#"Native GitHub actions keep all credentials in the executor. Every operation requires your owned work_id and current claim_generation. Targets, branches, required checks/proofs and holds come from native owner policy; agents cannot set or waive them. Owner max_actions defaults to 128 and may be set explicitly from 1 through 512; action_budget reports used/remaining. Every native action ID retains its journal entry; a depleted budget requires owner policy, never deleting receipts or bypassing native tools.
- github_push: {work_id,claim_generation,head_sha,branch,bundle_path,expected_remote_sha?:fullSHA}. A worker first creates a full self-contained Git bundle inside its sandboxed workspace, without prerequisites or filters, and performs its native push. An orchestrator may broker-publish only a repository/branch/head already pushed by a worker in this same root; native history supplies producer identity, never model author text. Supply the bundle's absolute regular-file path (no symlinks, at most 128MiB). Native push snapshots and verifies only that bundle in a fresh mirror, never reads repository metadata. Keep the bundle untracked and delegate its removal after delivery. Branch must match policy prefix. expected_remote_sha gives an explicit force-with-lease for a rebase.
- github_open_pr: {work_id,claim_generation,head_sha,branch,push_action_id,title,body}. Requires your exact-head native push receipt. Opens ready for review or returns the matching existing PR; retains native implementer identity.
- github_inspect: {work_id,claim_generation,pr,head_sha}. Fetches full PR metadata, diff, all bounded-paginated issue comments/reviews/review threads, and checks. Returns read_id, page0 and total pages. No silent truncation.
- github_read: {work_id,claim_generation,read_id,page}. Read every remaining page of your own snapshot before issuing a review.
- github_logs: {work_id,claim_generation,pr,head_sha,run_id} or dispatch_action_id instead of run_id. Reads completed failed-CI output only for this exact PR/source or a correlated native proof dispatch. Returns bounded snapshot pages through github_read; raw URLs are not accepted.
- github_review: {work_id,claim_generation,pr,head_sha,read_id,discussion_digest,verdict:approve|request_changes,summary,findings:[]}. Native internal independent-agent review; an implementer cannot approve its own change. Use the exact discussion_digest returned by inspection. request_changes needs findings and creates a stable root-wide finding ID. Approve may explicitly resolve full-read open finding IDs with resolves:[ID], resolution:<rationale>, evidence_refs:[bounded references]. A new head/PR never implicitly clears findings. Native checks full-read receipt, current head and full discussion digest. This does not submit a GitHub self-approval or clear owner holds.
- github_dispatch: {work_id,claim_generation,pr,proof_id,head_sha}. Requires a current independent full-read review before executing candidate code in a trusted proof workflow. Dispatches only a native-policy proof workflow, exact source input and fixed required inputs. Returns native correlated run ID. Repeat requests reuse existing dispatch rather than launching duplicate workflows.
- github_action_status: {work_id,claim_generation,action_id}. Reads/reconciles a native receipt and its actual workflow result. This is the only accepted workflow proof source; an arbitrary URL or prose cannot substitute.
- github_merge: {work_id,claim_generation,pr,head_sha}. Native executor re-reads current checks, GitHub review state/threads, independent exact-head full-discussion review receipt, required exact-source dispatched workflow successes, and owner holds. It merges conditionally on that exact head, never arms auto-merge or bypasses protection. Missing facts require yield/new inspection, not a claim of release.
- app_deliver: {work_id,claim_generation,merge_action_id}. Requests the ordinary signed-channel upgrade only when owner policy allows it, then requires the installed signed source to match this feature's native merge receipt exactly. A concurrent channel publication can produce a mismatch, which blocks delivery. Uses the supported app sandbox launcher, verifies the app probe and owned current-version service, and preserves normal updater behavior. The model cannot supply an app, version, executable, URL or launch arguments. New publisher/grant consent is never automatic. A release hold blocks installation.
- app_delivery_status: {work_id,claim_generation,action_id}. Freshly observes or reconciles an earlier app_deliver receipt against the installed signed source and owned live service. Unknown effects require reconciliation; never launch a replacement by changing request IDs. Root completion may require verified installed delivery as well as merge and candidate proof.
Use stable request IDs for intended operations. completed replays return the native receipt; no-effect blocked actions may be retried with the same intent. An uncertain external effect must be reconciled, never blindly replayed. Never run authenticated gh/git/curl yourself or try to retrieve a token. Local source work remains available in your workspace."#
}

/// Work-level completion cannot substitute prose for an unfinished native PR.
/// A pure reviewer work item has no native PR-open effect and may finish normally.
pub async fn assert_completion(
    db: &LastDbClient,
    ctx: &AgentContext,
    work_id: &str,
    args: &Value,
) -> Result<(), LastDbError> {
    if args["status"] != "done"
        || matches!(
            args["disposition"].as_str(),
            Some("cancelled" | "superseded")
        )
    {
        return Ok(());
    }
    let actions = all_actions(db, &ctx.root_agent).await.or_else(|e| {
        if e.code == "action_index" {
            Ok(Vec::new())
        } else {
            Err(e)
        }
    })?;
    let opened = actions.iter().any(|a| {
        a["status"] == "completed"
            && a["intent"]["operation"] == "github_open_pr"
            && a["intent"]["work_id"] == work_id
    });
    if opened
        && !actions.iter().any(|a| {
            a["status"] == "completed"
                && a["intent"]["operation"] == "github_merge"
                && a["intent"]["work_id"] == work_id
                && a["result"]["merged"] == true
                && a["result"]["executed_by_native"] == true
        })
    {
        return Err(error(
            "action_delivery_incomplete",
            "This work opened a native PR but has no completed native release receipt",
        ));
    }
    Ok(())
}

/// Use in the root's final completion guard, after ordinary work/child checks.
pub async fn assert_root_completion(db: &LastDbClient, root: &str) -> Result<(), LastDbError> {
    let Some(row) = agent_tools::doc(db, root, POLICY).await? else {
        return Ok(());
    };
    let policy = agent_tools::body(&row)?;
    if !policy["holds"].as_array().is_some_and(Vec::is_empty) {
        return Err(error(
            "action_delivery_incomplete",
            "An owner hold remains active",
        ));
    }
    let actions = all_actions(db, root).await.or_else(|e| {
        if e.code == "action_index" {
            Ok(Vec::new())
        } else {
            Err(e)
        }
    })?;
    if actions
        .iter()
        .any(|a| matches!(a["status"].as_str(), Some("executing" | "uncertain")))
    {
        return Err(error(
            "action_delivery_incomplete",
            "Native admitted or uncertain actions remain; reconcile their actual outcomes",
        ));
    }
    if policy["require_delivery"] == false && policy["require_installed_delivery"] != true {
        return Ok(());
    }
    if !open_findings(&actions).is_empty() {
        return Err(error(
            "action_delivery_incomplete",
            "Native review findings remain unresolved across this feature's heads and PRs",
        ));
    }
    let release = actions.iter().rev().find(|a| {
        a["status"] == "completed"
            && a["intent"]["operation"] == "github_merge"
            && a["result"]["merged"] == true
            && a["result"]["executed_by_native"] == true
            && a["result"]["repository"] == policy["repository"]
    });
    let Some(release) = release else {
        return Err(error("action_delivery_incomplete","Delivery policy requires an actual native merged-PR receipt before the root may finish"));
    };
    let token = credential(&policy).await?;
    verify_required_proofs(
        &actions,
        &policy,
        release["result"]["head_sha"].as_str().unwrap_or(""),
        &token,
    )
    .await
    .map_err(|e| error("action_delivery_incomplete", e.message))?;
    if policy["require_installed_delivery"] == true {
        require_installed_delivery(db, root, &policy, &actions, release).await?;
    }
    Ok(())
}

fn delivery_arguments(args: &Value, field: &str) -> Result<String, LastDbError> {
    let allowed = ["work_id", "claim_generation", field];
    if !args
        .as_object()
        .is_some_and(|object| object.keys().all(|key| allowed.contains(&key.as_str())))
    {
        return Err(error(
            "action_arguments",
            "Delivery accepts only the current work claim and a native action ID",
        ));
    }
    let id = text(args, field, 80)?;
    agent_tools::identifier(&id, "native action ID")?;
    Ok(id)
}

fn delivery_observation(value: &Value, request: &Value) -> Result<Value, LastDbError> {
    let target = &request["target"];
    let service = &value["service"];
    let local = service["url"]
        .as_str()
        .and_then(|url| url.strip_prefix("http://127.0.0.1:"))
        .and_then(|port| port.strip_suffix('/').unwrap_or(port).parse::<u16>().ok())
        .is_some_and(|port| port > 0);
    if value["delivered"] != true
        || value["registry_verified"] != true
        || value["probe_passed"] != true
        || value["app_id"] != target["app_id"]
        || value["repository"] != request["repository"]
        || value["sha"] != request["merge_sha"]
        || value["version"] != target["expected_version"]
        || value["publisher"] != target["publisher_key"]
        || service["health"] != true
        || !service["pid"]
            .as_u64()
            .is_some_and(|pid| pid > 0 && pid <= u32::MAX as u64)
        || !service["start_marker"]
            .as_str()
            .is_some_and(|v| !v.is_empty() && v.len() <= 128)
        || !local
    {
        return Err(error("action_installed_delivery_unverified", "Native observation did not establish the exact signed source, app probe and owned live service"));
    }
    // Publish only a safe receipt projection. Native helper paths, journals and
    // installer output are not model-controlled artifacts or tool output.
    Ok(
        json!({"delivered":true,"registry_verified":true,"probe_passed":true,
        "app_id":value["app_id"],"repository":value["repository"],"sha":value["sha"],
        "version":value["version"],"publisher":value["publisher"],"service":{
            "pid":service["pid"],"start_marker":service["start_marker"],"url":service["url"],"health":true},
        "observed_at":now_rfc3339(),"merge_action_id":request["merge_action_id"],
        "delivery_action_id":request["action_id"],"delivery_contract_digest":digest(target)}),
    )
}

async fn observe_delivery(request: &Value) -> Result<Value, LastDbError> {
    crate::provider_host::app_delivery("observe", request)
        .await
        .map_err(|message| error("action_installed_delivery_unverified", message))
}

async fn deliver_app(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    a: &mut Admission,
) -> Result<Value, LastDbError> {
    let merge_id = delivery_arguments(&request.arguments, "merge_action_id")?;
    let target = &a.policy["installed_delivery"];
    validate_installed_target(target)?;
    let actions = all_actions(db, &ctx.root_agent).await?;
    clean_action_history(&actions, &request.request_id)?;
    let release = actions
        .iter()
        .rev()
        .find(|action| {
            action["status"] == "completed"
                && action["intent"]["operation"] == "github_merge"
                && action["result"]["merged"] == true
                && action["result"]["executed_by_native"] == true
                && action["result"]["repository"] == a.policy["repository"]
        })
        .ok_or_else(|| {
            error(
                "action_merge_required",
                "Installed delivery requires this feature's completed native merge receipt",
            )
        })?;
    if release["id"] != merge_id || !release["result"]["merge_sha"].as_str().is_some_and(sha) {
        return Err(error("action_merge_required", "Installed delivery must consume the latest native merge receipt and its exact merge commit SHA"));
    }
    let prior = actions.iter().find(|action| {
        action["id"] != request.request_id
            && action["intent"]["operation"] == "app_deliver"
            && action["intent"]["arguments"]["merge_action_id"] == merge_id
            && action["intent"]["delivery_contract"] == *target
            && action["status"] == "completed"
    });
    if let Some(prior) = prior {
        a.action["delivery_request"] = prior["delivery_request"].clone();
        let observed = observe_delivery(&a.action["delivery_request"]).await?;
        return delivery_observation(&observed, &a.action["delivery_request"]);
    }
    let node_home = std::env::var_os("LASTDB_HOME")
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok())
        .filter(|path| path.is_absolute() && path.is_dir())
        .ok_or_else(|| {
            error(
                "action_delivery_scope",
                "Installed delivery requires the native coordinator's canonical LASTDB_HOME",
            )
        })?;
    let delivery_request = json!({"action_id":request.request_id,"root_agent":ctx.root_agent,"node_home":node_home,
        "policy_revision":a.policy_revision,"target":target,"repository":a.policy["repository"],
        "merge_action_id":merge_id,"merge_sha":release["result"]["merge_sha"]});
    a.action["delivery_request"] = delivery_request.clone();
    // Persist the exact native source and owner target before the host can
    // install or launch. A dropped socket is reconciled through this request.
    start_effect(db, ctx, a).await?;
    let value = crate::provider_host::app_delivery("deliver", &delivery_request)
        .await
        .map_err(|message| error("action_installed_delivery_uncertain", message))?;
    a.action["delivery_observation"] = safe_delivery_outcome(&value);
    if delivery_no_effect(&value) {
        a.action["effect_started"] = json!(false);
        return Err(error("action_delivery_pending", "Native helper confirmed no install or launch was admitted; inspect the signed channel and retry the same intent when ready"));
    }
    delivery_observation(&value, &delivery_request)
}

fn delivery_no_effect(value: &Value) -> bool {
    matches!(value["status"].as_str(), Some("not_started" | "blocked"))
        && value["effect_started"] == false
}

fn safe_delivery_outcome(value: &Value) -> Value {
    let mut outcome = json!({"delivered":value["delivered"] == true,"effect_started":value["effect_started"] == true});
    for key in [
        "status",
        "reason",
        "app_id",
        "sha",
        "version",
        "publisher",
        "observed_sha",
    ] {
        if let Some(text) = value[key].as_str().filter(|s| s.len() <= 256) {
            outcome[key] = json!(text);
        }
    }
    let mut installed = json!({});
    for key in ["sha", "version", "publisher", "observed_at"] {
        if let Some(text) = value["observed_install"][key]
            .as_str()
            .filter(|s| s.len() <= 256)
        {
            installed[key] = json!(text);
        }
    }
    if let Some(source) = value["observed_install"]["source"]
        .as_str()
        .filter(|s| s.len() <= 256)
    {
        if crate::registry_catalog::parse_github_repo_from_source(source).is_some() {
            installed["source"] = json!(source);
        }
    }
    outcome["observed_install"] = installed;
    outcome
}

async fn delivery_status(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    a: &Admission,
) -> Result<Value, LastDbError> {
    let id = delivery_arguments(&request.arguments, "action_id")?;
    if id == request.request_id {
        return Err(error(
            "action_arguments",
            "Inspect an earlier delivery using a separate request ID",
        ));
    }
    let (row, mut action) = read_action(db, &ctx.root_agent, &id).await?;
    if action["intent"]["operation"] != "app_deliver"
        || action["intent"]["delivery_contract"] != a.policy["installed_delivery"]
    {
        return Err(error(
            "action_delivery_scope",
            "Delivery receipt does not match the current native installed-delivery policy",
        ));
    }
    let native_request = action["delivery_request"].clone();
    let observed = if native_request.is_object() {
        observe_delivery(&native_request).await?
    } else if action["effect_started"] == false {
        json!({"status":"not_started","effect_started":false})
    } else {
        return Err(error("action_installed_delivery_uncertain", "An admitted delivery lacks its native source request; owner reconciliation is required"));
    };
    action["delivery_observation"] = safe_delivery_outcome(&observed);
    let completed_before = action["status"] == "completed" && action["result"]["delivered"] == true;
    if delivery_no_effect(&observed) && !completed_before {
        action["status"] = json!("blocked");
        action["effect_started"] = json!(false);
        action["ready"] = json!(false);
        action["error"] = json!({"code":"action_delivery_no_effect","message":"Native helper confirmed no install or launch was admitted; same-intent retry is safe"});
    } else {
        match delivery_observation(&observed, &native_request) {
            Ok(result) => {
                action["result"] = result;
                action["status"] = json!("completed");
                action["ready"] = json!(true);
                action["error"] = Value::Null;
                action["finished_at"] = json!(now_rfc3339());
            }
            Err(error) => {
                // Historical success stays a completed effect even if its
                // service later becomes unhealthy. Missing helper state can
                // never turn that known effect into permission to replay it.
                if !completed_before {
                    action["status"] = json!("uncertain");
                }
                action["ready"] = json!(false);
                action["error"] = json!({"code":error.code,"message":error.message});
            }
        }
    }
    db.write_list(vec![agent_tools::doc_write(
        &ctx.root_agent,
        &slug("action", &id),
        &action,
        "native",
        Some(&row),
    )?])
    .await?;
    Ok(
        json!({"id":id,"status":action["status"],"ready":action["ready"],"result":action["result"],"observation":action["delivery_observation"],"error":action["error"]}),
    )
}

async fn require_installed_delivery(
    db: &LastDbClient,
    root: &str,
    policy: &Value,
    actions: &[Value],
    release: &Value,
) -> Result<(), LastDbError> {
    let delivery = actions
        .iter()
        .rev()
        .find(|action| {
            action["status"] == "completed"
                && action["intent"]["operation"] == "app_deliver"
                && action["intent"]["delivery_contract"] == policy["installed_delivery"]
                && action["result"]["merge_action_id"] == release["id"]
                && action["result"]["sha"] == release["result"]["merge_sha"]
        })
        .ok_or_else(|| {
            error(
                "action_delivery_incomplete",
                "The exact native merge lacks a completed installed-delivery receipt",
            )
        })?;
    let observed = observe_delivery(&delivery["delivery_request"])
        .await
        .map_err(|e| error("action_delivery_incomplete", e.message))?;
    let observation = delivery_observation(&observed, &delivery["delivery_request"])
        .map_err(|e| error("action_delivery_incomplete", e.message))?;
    let id = delivery["id"].as_str().ok_or_else(|| {
        error(
            "action_delivery_incomplete",
            "Invalid native delivery receipt",
        )
    })?;
    let (row, mut current) = read_action(db, root, id).await?;
    current["last_completion_observation"] = observation;
    db.write_list(vec![agent_tools::doc_write(
        root,
        &slug("action", id),
        &current,
        "native",
        Some(&row),
    )?])
    .await?;
    Ok(())
}

fn implemented_by(actions: &[Value], metadata: &Value, actor: &str, head: &str) -> bool {
    metadata["implementers"]
        .as_array()
        .is_some_and(|v| v.iter().any(|id| id == actor))
        || actions.iter().any(|action| {
            action["status"] == "completed"
                && action["intent"]["operation"] == "github_push"
                && action["intent"]["actor"] == actor
                && action["result"]["repository"] == metadata["repository"]
                && (action["result"]["head_sha"] == head
                    || (metadata["branch"].as_str().is_some_and(|v| !v.is_empty())
                        && action["result"]["branch"] == metadata["branch"]))
        })
}

fn approved_review(
    actions: &[Value],
    metadata: &Value,
    pr: u64,
    head: &str,
    base: &Value,
    discussion: &Value,
) -> bool {
    if !open_findings(actions).is_empty() {
        return false;
    }
    actions.iter().any(|action| {
        action["status"] == "completed"
            && action["intent"]["operation"] == "github_review"
            && action["result"]["pr"] == pr
            && action["result"]["repository"] == metadata["repository"]
            && action["result"]["head_sha"] == head
            && action["result"]["base_sha"] == *base
            && action["result"]["verdict"] == "approve"
            && action["result"]["discussion_digest"] == digest(discussion)
            && !implemented_by(
                actions,
                metadata,
                action["result"]["reviewer"].as_str().unwrap_or(""),
                head,
            )
    })
}

fn open_findings(actions: &[Value]) -> Vec<Value> {
    let mut open: BTreeMap<String, Value> = BTreeMap::new();
    let mut reviews: Vec<_> = actions
        .iter()
        .filter(|a| a["status"] == "completed" && a["intent"]["operation"] == "github_review")
        .collect();
    reviews.sort_by_key(|a| a["result"]["review_sequence"].as_u64().unwrap_or(0));
    for action in reviews {
        if action["status"] != "completed" || action["intent"]["operation"] != "github_review" {
            continue;
        }
        let result = &action["result"];
        if result["verdict"] == "request_changes" {
            let id = format!("finding-{}", action["id"].as_str().unwrap_or(""));
            open.insert(id.clone(),json!({"id":id,"review_id":action["id"],"reviewer":result["reviewer"],
                "pr":result["pr"],"head_sha":result["head_sha"],"summary":result["summary"],"findings":result["findings"]}));
        } else if result["verdict"] == "approve" {
            for id in result["resolves"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                open.remove(id);
            }
        }
    }
    open.into_values().collect()
}

fn clean_action_history(actions: &[Value], current: &str) -> Result<(), LastDbError> {
    if actions.iter().any(|a| {
        a["id"] != current && matches!(a["status"].as_str(), Some("executing" | "uncertain"))
    }) {
        return Err(error("action_reconciliation_required","Another native effect or internal receipt has an unresolved outcome; reconcile it before privileged execution"));
    }
    Ok(())
}

async fn verify_required_proofs(
    actions: &[Value],
    policy: &Value,
    head: &str,
    token: &str,
) -> Result<(), LastDbError> {
    for requirement in policy["required_proofs"].as_array().expect("proofs") {
        let mut passed = false;
        for candidate in actions.iter().filter(|a| {
            a["status"] == "completed"
                && a["intent"]["operation"] == "github_dispatch"
                && a["result"]["head_sha"] == head
                && a["result"]["source_repository"] == policy["repository"]
                && a["result"]["proof_id"] == requirement["id"]
                && a["result"]["proof_contract_digest"] == digest(requirement)
        }) {
            if verify_run(token, &candidate["result"]).await?["proof_complete"] == true {
                passed = true;
                break;
            }
        }
        if !passed {
            return Err(error(
                "action_proof_required",
                "A current policy proof lacks a successful correlated exact-source native workflow",
            ));
        }
    }
    Ok(())
}

async fn require_dispatch_review(
    db: &LastDbClient,
    ctx: &AgentContext,
    args: &Value,
    a: &Admission,
    token: &str,
) -> Result<(), LastDbError> {
    let number = number(args)?;
    let head = head(args)?;
    let repo = a.policy["repository"].as_str().expect("repository");
    let key = format!("runtime-github-pr-{number}");
    let metadata = agent_tools::doc(db, &ctx.root_agent, &key)
        .await?
        .ok_or_else(|| {
            error(
                "action_pr_receipt",
                "Trusted CI requires a native PR authorship receipt",
            )
        })?;
    let metadata = agent_tools::body(&metadata)?;
    if metadata["repository"] != repo
        || metadata["head_sha"] != head
        || metadata["work_id"] != a.work_id
        || metadata["claim_generation"] != a.generation
    {
        return Err(error(
            "action_pr_claim_changed",
            "Refresh the native PR receipt under this exact source/work claim before trusted CI",
        ));
    }
    let (current, discussion, actions) = tokio::try_join!(
        pr(token, repo, number),
        current_discussion(token, repo, number),
        all_actions(db, &ctx.root_agent)
    )?;
    clean_action_history(&actions, a.action["id"].as_str().unwrap_or(""))?;
    if current["headRefOid"] != head
        || current["state"] != "OPEN"
        || current["baseRefName"] != a.policy["base_branch"]
    {
        return Err(error(
            "action_head_changed",
            "Trusted CI candidate PR source/target is not current and open",
        ));
    }
    if a.policy["require_independent_review"] != false
        && !approved_review(
            &actions,
            &metadata,
            number,
            &head,
            &current["baseRefOid"],
            &discussion,
        )
    {
        return Err(error("action_review_required","Trusted candidate CI requires a distinct actor's current exact-head full-discussion review"));
    }
    Ok(())
}

struct Scratch(PathBuf);
impl Scratch {
    fn create() -> Result<Self, LastDbError> {
        let path = native_root()?.join(format!("scratch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path)
            .map_err(|_| error("action_scratch", "Cannot create native action workspace"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| error("action_scratch", "Cannot protect native action workspace"))?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if self
            .0
            .file_name()
            .is_some_and(|v| v.to_string_lossy().starts_with("scratch-"))
        {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// The model exports Git objects under its own filesystem authority. Native Git
/// must never follow a model repository's alternates, config, or object paths.
fn snapshot_bundle(
    workspace: &Path,
    supplied: &str,
    scratch: &Scratch,
) -> Result<PathBuf, LastDbError> {
    let reject = || {
        error("action_bundle", "Bundle must be a regular self-contained file within the workspace, without symlinks or hardlinks, at most 128MiB")
    };
    let supplied = Path::new(supplied);
    let canonical = supplied.canonicalize().map_err(|_| reject())?;
    if !supplied.is_absolute() || supplied != canonical {
        return Err(reject());
    }
    let relative = supplied.strip_prefix(workspace).map_err(|_| reject())?;
    let parts: Vec<_> = relative.components().collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(reject());
    }
    let mut directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(workspace)
        .map_err(|_| reject())?;
    let mut source = None;
    for (index, part) in parts.iter().enumerate() {
        let Component::Normal(name) = part else {
            return Err(reject());
        };
        let name = CString::new(name.as_bytes()).map_err(|_| reject())?;
        let last = index + 1 == parts.len();
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | if last { 0 } else { libc::O_DIRECTORY };
        // Each component is opened relative to the already opened directory;
        // swapping any parent to a symlink cannot redirect the native read.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(reject());
        }
        let opened = unsafe { File::from_raw_fd(fd) };
        if last {
            source = Some(opened);
        } else {
            directory = opened;
        }
    }
    let source = source.ok_or_else(reject)?;
    let metadata = source.metadata().map_err(|_| reject())?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > MAX_BUNDLE_BYTES {
        return Err(reject());
    }
    let destination = scratch.0.join("source.bundle");
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&destination)
        .map_err(|_| error("action_scratch", "Cannot create private bundle snapshot"))?;
    let copied =
        std::io::copy(&mut source.take(MAX_BUNDLE_BYTES + 1), &mut output).map_err(|_| reject())?;
    if copied > MAX_BUNDLE_BYTES {
        return Err(reject());
    }
    output.flush().map_err(|_| reject())?;
    // Bound parsing before handing a private, immutable snapshot to Git. A fresh
    // empty mirror also verifies that no prerequisite object is required.
    let file = File::open(&destination).map_err(|_| reject())?;
    let mut header = BufReader::new(file.take(64 * 1024 + 1));
    let mut line = String::new();
    header.read_line(&mut line).map_err(|_| reject())?;
    if line != "# v2 git bundle\n" && line != "# v3 git bundle\n" {
        return Err(reject());
    }
    loop {
        line.clear();
        if header.read_line(&mut line).map_err(|_| reject())? == 0 {
            return Err(reject());
        }
        if line == "\n" {
            break;
        }
        if line.starts_with('-') || (line.starts_with('@') && line != "@object-format=sha1\n") {
            return Err(reject());
        }
    }
    Ok(destination)
}

async fn git(
    directory: &Path,
    args: &[String],
    token: Option<&str>,
) -> Result<Vec<u8>, LastDbError> {
    let mut safe = vec![
        "-c".into(),
        "core.hooksPath=/dev/null".into(),
        "-c".into(),
        "core.fsmonitor=false".into(),
        "-c".into(),
        "credential.helper=".into(),
        "-c".into(),
        "protocol.ext.allow=never".into(),
    ];
    if token.is_some() {
        safe.extend([
            "-c".into(),
            format!(
                "credential.https://github.com.helper=!{} auth git-credential",
                binary("gh")?.display()
            ),
        ]);
    }
    safe.extend_from_slice(args);
    process(&binary("git")?, &safe, None, token, directory, 120).await
}

fn branch(args: &Value, policy: &Value) -> Result<String, LastDbError> {
    let branch = text(args, "branch", 200)?;
    if !branch.starts_with(policy["branch_prefix"].as_str().expect("prefix"))
        || branch == policy["base_branch"].as_str().unwrap_or("")
        || branch.starts_with('-')
        || branch.contains("..")
        || branch.contains('@')
        || !branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/ .".contains(&b))
        || branch.contains(' ')
    {
        return Err(error(
            "action_branch",
            "Branch must belong to the native policy prefix",
        ));
    }
    Ok(branch)
}

async fn push(
    db: &LastDbClient,
    ctx: &AgentContext,
    args: &Value,
    a: &mut Admission,
    token: &str,
) -> Result<Value, LastDbError> {
    let policy = a.policy.clone();
    let head = head(args)?;
    let branch = branch(args, &policy)?;
    if ctx.execution_role().is_orchestrator() {
        // The root's authenticated native index, not a model-named author or
        // Git commit field, establishes worker provenance. Keep that push in
        // the existing history so implemented_by also excludes its producer
        // from independent review after the root republishes the same source.
        let actions = all_actions(db, &ctx.root_agent).await?;
        let produced_by_worker = actions.iter().any(|action| {
            action["status"] == "completed"
                && action["intent"]["operation"] == "github_push"
                && action["intent"]["actor"].as_str().is_some_and(|actor| {
                    actor != ctx.root_agent
                        && agent_tools::identifier(actor, "worker producer").is_ok()
                })
                && action["intent"]["project"] == ctx.project
                && action["intent"]["repository"] == policy["repository"]
                && action["result"]["repository"] == policy["repository"]
                && action["result"]["branch"] == branch
                && action["result"]["head_sha"] == head
                && action["result"]["pushed"] == true
        });
        if !produced_by_worker {
            return Err(error(
                "action_worker_producer_required",
                "Delegate implementation, commit/bundle creation and the first native push to a worker child. An orchestrator can publish only that worker's completed same-repository/branch/head push in this team.",
            ));
        }
    }
    let original_workspace = Path::new(&ctx.workspace);
    let workspace = original_workspace
        .canonicalize()
        .map_err(|_| error("action_workspace", "Workspace is unavailable"))?;
    if workspace != original_workspace {
        return Err(error(
            "action_workspace",
            "The native-approved workspace path changed",
        ));
    }
    let expected = format!(
        "https://github.com/{}",
        policy["repository"].as_str().expect("repository")
    );
    let scratch = Scratch::create()?;
    let bundle = snapshot_bundle(
        original_workspace,
        &text(args, "bundle_path", 4096)?,
        &scratch,
    )?;
    git(
        &scratch.0,
        &["init".into(), "--bare".into(), ".".into()],
        None,
    )
    .await?;
    let bundle_path = bundle.to_string_lossy().to_string();
    git(
        &scratch.0,
        &["bundle".into(), "verify".into(), bundle_path.clone()],
        None,
    )
    .await?;
    let advertised = git(
        &scratch.0,
        &["bundle".into(), "list-heads".into(), bundle_path.clone()],
        None,
    )
    .await?;
    if !String::from_utf8_lossy(&advertised)
        .lines()
        .any(|line| line.split_whitespace().next() == Some(head.as_str()))
    {
        return Err(error(
            "action_bundle",
            "The self-contained bundle must advertise the requested full commit SHA",
        ));
    }
    git(
        &scratch.0,
        &[
            "fetch".into(),
            "--no-tags".into(),
            "--no-write-fetch-head".into(),
            bundle_path,
            head.clone(),
        ],
        None,
    )
    .await?;
    let mut command = vec!["push".into(), "--porcelain".into()];
    if let Some(expected) = args["expected_remote_sha"].as_str() {
        if !sha(expected) {
            return Err(error(
                "action_head",
                "expected_remote_sha must be a full SHA",
            ));
        }
        command.push(format!("--force-with-lease=refs/heads/{branch}:{expected}"));
    }
    command.extend([
        format!("{expected}.git"),
        format!("{head}:refs/heads/{branch}"),
    ]);
    start_effect(db, ctx, a).await?;
    git(&scratch.0, &command, Some(token)).await?;
    Ok(json!({"repository":policy["repository"],"branch":branch,"head_sha":head,"pushed":true}))
}

async fn read_action(
    db: &LastDbClient,
    root: &str,
    id: &str,
) -> Result<(StoredRecord, Value), LastDbError> {
    agent_tools::identifier(id, "action ID")?;
    let row = agent_tools::doc(db, root, &slug("action", id))
        .await?
        .ok_or_else(|| error("action_missing", "Native action receipt is missing"))?;
    let value = agent_tools::body(&row)?;
    Ok((row, value))
}

async fn open_pr(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    a: &mut Admission,
    token: &str,
) -> Result<Value, LastDbError> {
    let args = &request.arguments;
    let head = head(args)?;
    let branch = branch(args, &a.policy)?;
    let push_id = text(args, "push_action_id", 80)?;
    let (_, pushed) = read_action(db, &ctx.root_agent, &push_id).await?;
    if pushed["status"] != "completed"
        || pushed["intent"]["operation"] != "github_push"
        || pushed["intent"]["actor"] != ctx.agent_id
        || pushed["result"]["head_sha"] != head
        || pushed["result"]["branch"] != branch
        || pushed["result"]["repository"] != a.policy["repository"]
        || pushed["intent"]["work_id"] != a.work_id
        || pushed["intent"]["claim_generation"] != a.generation
    {
        return Err(error(
            "action_push_required",
            "Open PR requires this actor's completed exact-head native push receipt",
        ));
    }
    let repo = a.policy["repository"]
        .as_str()
        .expect("repository")
        .to_string();
    let title = text(args, "title", 240)?;
    let body = text(args, "body", 12000)?;
    if title.contains(token) || body.contains(token) {
        return Err(error(
            "action_secret",
            "PR content contains a native credential",
        ));
    }
    // Make the native merge owner visible to other clients sharing the same
    // GitHub account. This notice is coordination metadata, not a remote gate.
    let body = format!(
        "{body}\n\n<!-- lastcorp-managed -->\nMerge owner: LastCorp's native runner. Please leave merge to that runner; it verifies source-bound operational proofs, independent review and owner holds. Do not enable auto-merge or merge this PR from another client.\n"
    );
    let existing = gh(
        token,
        &[
            "pr".into(),
            "list".into(),
            "-R".into(),
            repo.clone(),
            "--head".into(),
            branch.clone(),
            "--base".into(),
            a.policy["base_branch"].as_str().expect("base").into(),
            "--state".into(),
            "open".into(),
            "--json".into(),
            "number,headRefOid,url".into(),
        ],
        None,
    )
    .await?;
    let existing: Value = serde_json::from_slice(&existing)
        .map_err(|_| error("action_external_reply", "Invalid PR list"))?;
    let number = if let Some(pr) = existing.as_array().and_then(|v| v.first()) {
        if pr["headRefOid"] != head {
            return Err(error(
                "action_head_changed",
                "Existing PR head differs from pushed source",
            ));
        }
        pr["number"]
            .as_u64()
            .ok_or_else(|| error("action_external_reply", "Missing PR number"))?
    } else {
        start_effect(db, ctx, a).await?;
        let bytes = process(
            &binary("gh")?,
            &[
                "pr".into(),
                "create".into(),
                "-R".into(),
                repo.clone(),
                "--head".into(),
                branch.clone(),
                "--base".into(),
                a.policy["base_branch"].as_str().expect("base").into(),
                "--title".into(),
                title,
                "--body-file".into(),
                "-".into(),
            ],
            Some(body.into_bytes()),
            Some(token),
            &native_root()?,
            90,
        )
        .await?;
        let prefix = format!("https://github.com/{repo}/pull/");
        String::from_utf8_lossy(&bytes)
            .split_whitespace()
            .find_map(|part| part.strip_prefix(&prefix))
            .and_then(|part| part.parse::<u64>().ok())
            .ok_or_else(|| {
                error(
                    "action_external_unknown",
                    "PR creation returned no correlated PR number",
                )
            })?
    };
    let pr_slug = format!("runtime-github-pr-{number}");
    let current = agent_tools::doc(db, &ctx.root_agent, &pr_slug).await?;
    let mut implementers: BTreeSet<String> = current
        .as_ref()
        .map(agent_tools::body)
        .transpose()?
        .and_then(|v| v["implementers"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    implementers.insert(ctx.agent_id.clone());
    let metadata = json!({"repository":repo,"pr":number,"head_sha":head,"branch":branch,"implementers":implementers,
        "work_id":a.work_id,"claim_generation":a.generation,"opened_by":ctx.agent_id,"updated_at":now_rfc3339()});
    db.write_list(vec![agent_tools::doc_write(
        &ctx.root_agent,
        &pr_slug,
        &metadata,
        "native",
        current.as_ref(),
    )?])
    .await?;
    Ok(
        json!({"repository":repo,"pr":number,"head_sha":head,"url":format!("https://github.com/{repo}/pull/{number}"),"pr_receipt":pr_slug}),
    )
}

async fn dispatch(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    a: &mut Admission,
    token: &str,
) -> Result<Value, LastDbError> {
    let args = &request.arguments;
    require_dispatch_review(db, ctx, args, a, token).await?;
    let head = head(args)?;
    let id = text(args, "proof_id", 80)?;
    let proof = a.policy["required_proofs"]
        .as_array()
        .expect("proofs")
        .iter()
        .find(|v| v["id"] == id)
        .ok_or_else(|| {
            error(
                "action_proof_scope",
                "Workflow is not a declared native proof requirement",
            )
        })?
        .clone();
    for action in all_actions(db, &ctx.root_agent).await? {
        if action["id"] == request.request_id
            || action["intent"]["operation"] != "github_dispatch"
            || action["intent"]["arguments"]["proof_id"] != id
            || action["intent"]["arguments"]["head_sha"] != head
        {
            continue;
        }
        if action["status"] != "completed" && action["effect_started"] == true {
            return Err(error(
                "action_reconciliation_required",
                "A matching workflow dispatch has an unresolved external outcome",
            ));
        }
        if action["status"] == "completed"
            && action["result"]["proof_contract_digest"] == digest(&proof)
        {
            return Ok(action["result"].clone());
        }
    }
    let repo = proof["workflow_repository"]
        .as_str()
        .expect("proof repository");
    let mut inputs = proof["required_inputs"]
        .as_object()
        .expect("proof inputs")
        .clone();
    inputs.insert(
        proof["source_input"].as_str().expect("source input").into(),
        json!(head),
    );
    let mut command = vec![
        "workflow".into(),
        "run".into(),
        proof["workflow"].as_str().expect("workflow").into(),
        "-R".into(),
        repo.into(),
        "--ref".into(),
        proof["ref"].as_str().expect("ref").into(),
    ];
    for (key, value) in &inputs {
        if key.len() > 200 || !value.is_string() {
            return Err(error(
                "action_policy",
                "Proof inputs must be bounded strings",
            ));
        }
        command.extend([
            "-f".into(),
            format!("{key}={}", value.as_str().expect("string")),
        ]);
    }
    start_effect(db, ctx, a).await?;
    let bytes = gh(token, &command, None).await?;
    let output = String::from_utf8_lossy(&bytes);
    let prefix = format!("https://github.com/{repo}/actions/runs/");
    let run_id = output
        .split_whitespace()
        .find_map(|part| part.strip_prefix(&prefix))
        .and_then(|part| part.parse::<u64>().ok())
        .ok_or_else(|| {
            error(
                "action_external_unknown",
                "Workflow dispatch returned no correlated run ID; do not repeat it",
            )
        })?;
    Ok(
        json!({"proof_id":id,"proof_contract_digest":digest(&proof),"head_sha":head,"source_repository":a.policy["repository"],"workflow_repository":repo,
        "workflow":proof["workflow"],"workflow_ref":proof["ref"],"inputs":inputs,"run_id":run_id,
        "required_job":proof["required_job"],"required_step":proof["required_step"],
        "url":format!("{prefix}{run_id}"),"proof_complete":false,"status":"dispatched"}),
    )
}

async fn inspect(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    args: &Value,
    repo: &str,
    token: &str,
) -> Result<Value, LastDbError> {
    let number = number(args)?;
    let expected = head(args)?;
    let initial = pr(token, repo, number).await?;
    if initial["headRefOid"] != expected {
        return Err(error(
            "action_head_changed",
            "PR source changed before full native inspection",
        ));
    }
    let base = initial["baseRefOid"]
        .as_str()
        .filter(|v| sha(v))
        .ok_or_else(|| error("action_external_reply", "PR has no full base commit SHA"))?;
    // Compare immutable commits, rather than a moving PR diff endpoint. Keep
    // arguments alive across try_join, and reject a moving base or head below.
    let diff_args = vec![
        "api".into(),
        format!("repos/{repo}/compare/{base}...{expected}"),
        "-H".into(),
        "Accept: application/vnd.github.diff".into(),
    ];
    let (discussion, diff) = tokio::try_join!(
        current_discussion(token, repo, number),
        gh(token, &diff_args, None)
    )?;
    let current = pr(token, repo, number).await?;
    if current["headRefOid"] != expected || current["baseRefOid"] != base {
        return Err(error(
            "action_head_changed",
            "PR source or base changed during full native inspection; inspect again",
        ));
    }
    let diff = String::from_utf8(diff)
        .map_err(|_| error("action_external_reply", "PR diff was not UTF-8"))?;
    let findings = open_findings(&all_actions(db, &ctx.root_agent).await?);
    let finding_ids: Vec<_> = findings.iter().map(|v| v["id"].clone()).collect();
    let snapshot =
        json!({"pr":current,"discussion":discussion,"diff":diff,"native_open_findings":findings});
    let metadata = json!({"kind":"pr","pr":number,"repository":repo,"head_sha":expected,"base_sha":base,"discussion_digest":digest(&snapshot["discussion"]),"read_findings":finding_ids});
    store_read(db, ctx, request, snapshot, metadata).await
}

async fn logs(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    args: &Value,
    policy: &Value,
    token: &str,
) -> Result<Value, LastDbError> {
    let number = number(args)?;
    let expected = head(args)?;
    let target_repo = policy["repository"].as_str().expect("repository");
    if pr(token, target_repo, number).await?["headRefOid"] != expected {
        return Err(error(
            "action_head_changed",
            "CI logs require the current exact PR head",
        ));
    }
    let (repo, run_id, correlated) = if let Some(id) = args["dispatch_action_id"].as_str() {
        let (_, action) = read_action(db, &ctx.root_agent, id).await?;
        if action["status"] != "completed"
            || action["intent"]["operation"] != "github_dispatch"
            || action["result"]["head_sha"] != expected
        {
            return Err(error(
                "action_log_scope",
                "Proof logs require a completed native exact-source dispatch receipt",
            ));
        }
        verify_run(token, &action["result"]).await?;
        (
            action["result"]["workflow_repository"]
                .as_str()
                .ok_or_else(|| error("action_log_scope", "Missing native workflow target"))?
                .to_string(),
            action["result"]["run_id"]
                .as_u64()
                .ok_or_else(|| error("action_log_scope", "Missing native run ID"))?,
            true,
        )
    } else {
        (
            target_repo.to_string(),
            args["run_id"].as_u64().filter(|v| *v > 0).ok_or_else(|| {
                error(
                    "action_log_scope",
                    "Specify a run ID or native dispatch_action_id",
                )
            })?,
            false,
        )
    };
    let bytes = gh(
        token,
        &["api".into(), format!("repos/{repo}/actions/runs/{run_id}")],
        None,
    )
    .await?;
    let run: Value = serde_json::from_slice(&bytes)
        .map_err(|_| error("action_external_reply", "Invalid CI run JSON"))?;
    if run["id"] != run_id
        || !run["repository"]["full_name"]
            .as_str()
            .unwrap_or("")
            .eq_ignore_ascii_case(&repo)
        || (!correlated && run["head_sha"] != expected)
    {
        return Err(error(
            "action_log_scope",
            "CI run does not belong to the authorized source/dispatch",
        ));
    }
    if run["status"] != "completed" {
        return Err(error(
            "action_not_ready",
            "CI log run is still active; yield before reading it",
        ));
    }
    let output = gh(
        token,
        &[
            "run".into(),
            "view".into(),
            run_id.to_string(),
            "-R".into(),
            repo.clone(),
            "--log-failed".into(),
        ],
        None,
    )
    .await?;
    let output = String::from_utf8(output)
        .map_err(|_| error("action_external_reply", "CI logs were not UTF-8"))?
        .replace(token, "[redacted]");
    let snapshot = json!({"run":{"id":run_id,"repository":repo,"status":run["status"],"conclusion":run["conclusion"],"url":run["html_url"]},"failed_log":output});
    store_read(
        db,
        ctx,
        request,
        snapshot,
        json!({"kind":"logs","pr":number,"repository":target_repo,"head_sha":expected}),
    )
    .await
}

async fn store_read(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    snapshot: Value,
    mut metadata: Value,
) -> Result<Value, LastDbError> {
    let raw = serde_json::to_string(&snapshot).expect("JSON");
    let parts = chunks(&raw);
    if parts.len() > 32 {
        return Err(error(
            "action_read_limit",
            "Full PR review exceeds the bounded32-page reader",
        ));
    }
    let keys: Vec<String> = parts
        .iter()
        .enumerate()
        .map(|(index, _)| format!("runtime-github-read-{}-{index}", request.request_id))
        .collect();
    let read_slug = format!("runtime-github-read-{}", request.request_id);
    let mut read_keys: Vec<_> = keys
        .iter()
        .map(|key| {
            (
                SCHEMA_AGENT_DOC,
                ctx.root_agent.as_str(),
                Some(key.as_str()),
            )
        })
        .collect();
    read_keys.push((
        SCHEMA_AGENT_DOC,
        ctx.root_agent.as_str(),
        Some(read_slug.as_str()),
    ));
    let existing = db.read_keys(&read_keys).await?;
    let mut writes = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        writes.push(agent_tools::doc_write(
            &ctx.root_agent,
            &keys[index],
            &json!({"text":part}),
            "native",
            existing[index].as_ref(),
        )?);
    }
    metadata["id"] = json!(request.request_id);
    metadata["actor"] = json!(ctx.agent_id);
    metadata["snapshot_digest"] = json!(digest(&snapshot));
    metadata["pages"] = json!(parts.len());
    metadata["seen_pages"] = json!([0]);
    writes.push(agent_tools::doc_write(
        &ctx.root_agent,
        &read_slug,
        &metadata,
        "native",
        existing.last().and_then(Option::as_ref),
    )?);
    db.write_list(writes).await?;
    Ok(
        json!({"read_id":request.request_id,"head_sha":metadata["head_sha"],"discussion_digest":metadata["discussion_digest"],
        "pages":parts.len(),"page":0,"text":parts.first(),"complete":parts.len() == 1}),
    )
}

async fn read_snapshot(
    db: &LastDbClient,
    ctx: &AgentContext,
    args: &Value,
) -> Result<Value, LastDbError> {
    let id = text(args, "read_id", 80)?;
    agent_tools::identifier(&id, "read ID")?;
    let page = args["page"]
        .as_u64()
        .ok_or_else(|| error("action_read", "Specify page number"))?;
    let key = format!("runtime-github-read-{id}");
    let page_key = format!("{key}-{page}");
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&key)),
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&page_key)),
        ])
        .await?;
    let row = rows[0]
        .as_ref()
        .ok_or_else(|| error("action_read", "Full-read receipt does not exist"))?;
    let mut metadata = agent_tools::body(row)?;
    if metadata["actor"] != ctx.agent_id || page >= metadata["pages"].as_u64().unwrap_or(0) {
        return Err(error(
            "action_read_scope",
            "Read page is outside this actor's snapshot",
        ));
    }
    let value = agent_tools::body(
        rows[1]
            .as_ref()
            .ok_or_else(|| error("action_read", "Snapshot page is missing"))?,
    )?;
    let seen = metadata["seen_pages"].as_array_mut().expect("seen pages");
    if !seen.contains(&json!(page)) {
        seen.push(json!(page));
    }
    let complete = seen.len() as u64 == metadata["pages"].as_u64().expect("pages");
    db.write_list(vec![agent_tools::doc_write(
        &ctx.root_agent,
        &key,
        &metadata,
        "native",
        Some(row),
    )?])
    .await?;
    Ok(
        json!({"read_id":id,"page":page,"pages":metadata["pages"],"text":value["text"],"complete":complete}),
    )
}

async fn review(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    args: &Value,
    repo: &str,
    token: &str,
) -> Result<Value, LastDbError> {
    let number = number(args)?;
    let expected = head(args)?;
    let id = text(args, "read_id", 80)?;
    let expected_digest = text(args, "discussion_digest", 64)?;
    let read_slug = format!("runtime-github-read-{id}");
    let pr_slug = format!("runtime-github-pr-{number}");
    let rows = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&read_slug)),
            (SCHEMA_AGENT_DOC, &ctx.root_agent, Some(&pr_slug)),
        ])
        .await?;
    let read = agent_tools::body(rows[0].as_ref().ok_or_else(|| {
        error(
            "action_read_required",
            "Inspect and read all PR pages before reviewing",
        )
    })?)?;
    let pr_record = agent_tools::body(
        rows[1]
            .as_ref()
            .ok_or_else(|| error("action_pr_receipt", "PR has no native authorship receipt"))?,
    )?;
    if read["kind"] != "pr"
        || read["actor"] != ctx.agent_id
        || read["discussion_digest"] != expected_digest
        || read["head_sha"] != expected
        || read["repository"] != repo
        || read["pr"] != number
        || read["seen_pages"].as_array().map(Vec::len) != read["pages"].as_u64().map(|v| v as usize)
    {
        return Err(error(
            "action_read_required",
            "This actor has not read the complete exact-head PR snapshot",
        ));
    }
    let actions = all_actions(db, &ctx.root_agent).await?;
    if implemented_by(&actions, &pr_record, &ctx.agent_id, &expected) {
        return Err(error(
            "action_review_independence",
            "An implementer cannot issue the independent review receipt",
        ));
    }
    let current = current_discussion(token, repo, number).await?;
    let pr = pr(token, repo, number).await?;
    if pr["headRefOid"] != expected
        || pr["baseRefOid"] != read["base_sha"]
        || digest(&current) != read["discussion_digest"].as_str().unwrap_or("")
    {
        return Err(error(
            "action_review_stale",
            "PR source, base or discussion changed; inspect and read it again",
        ));
    }
    let verdict = text(args, "verdict", 16)?;
    if !matches!(verdict.as_str(), "approve" | "request_changes") {
        return Err(error(
            "action_review",
            "Verdict must be approve or request_changes",
        ));
    }
    let summary = text(args, "summary", 2000)?;
    let findings = args["findings"].as_array().ok_or_else(|| {
        error(
            "action_review",
            "Review requires an explicit findings array",
        )
    })?;
    if findings.len() > 32
        || serde_json::to_vec(findings)
            .map(|v| v.len())
            .unwrap_or(usize::MAX)
            > 4096
        || (verdict == "approve" && !findings.is_empty())
        || (verdict == "request_changes" && findings.is_empty())
    {
        return Err(error(
            "action_review",
            "Approval requires no unresolved findings",
        ));
    }
    let resolves = args["resolves"].as_array().cloned().unwrap_or_default();
    if resolves.len() > 32 || (verdict != "approve" && !resolves.is_empty()) {
        return Err(error(
            "action_review",
            "Only an approving independent review may explicitly resolve bounded finding IDs",
        ));
    }
    let active = open_findings(&actions);
    for id in &resolves {
        if !id.is_string()
            || !read["read_findings"]
                .as_array()
                .is_some_and(|v| v.contains(id))
            || !active.iter().any(|v| v["id"] == *id)
        {
            return Err(error("action_review_stale","A finding resolution needs its current full-read snapshot and an actually open finding ID"));
        }
    }
    let resolution = if resolves.is_empty() {
        String::new()
    } else {
        text(args, "resolution", 1000)?
    };
    let evidence = args["evidence_refs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !resolves.is_empty()
        && (evidence.is_empty()
            || evidence.len() > 8
            || evidence.iter().any(|v| {
                v.as_str()
                    .map(|s| s.is_empty() || s.len() > 256)
                    .unwrap_or(true)
            }))
    {
        return Err(error("action_review","Finding resolutions require bounded evidence_refs; these are context, not trusted workflow proof"));
    }
    let mut value = json!({"id":request.request_id,"reviewer":ctx.agent_id,"pr":number,"head_sha":expected,"base_sha":read["base_sha"],"repository":repo,
        "discussion_digest":read["discussion_digest"],"read_id":id,"verdict":verdict,"summary":summary,"findings":findings,
        "resolves":resolves,"resolution":resolution,"evidence_refs":evidence,"created_at":now_rfc3339()});
    let index_row = agent_tools::doc(db, &ctx.root_agent, INDEX)
        .await?
        .ok_or_else(|| error("action_index", "Native action index disappeared"))?;
    let mut index = agent_tools::body(&index_row)?;
    let sequence = index["review_sequence"]
        .as_u64()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| error("action_limit", "Native review sequence exhausted"))?;
    index["review_sequence"] = json!(sequence);
    value["review_sequence"] = json!(sequence);
    let (action_row, mut action) = read_action(db, &ctx.root_agent, &request.request_id).await?;
    action["status"] = json!("completed");
    action["result"] = value.clone();
    action["finished_at"] = json!(now_rfc3339());
    // Check the final receipt size before creating an authoritative review fact.
    let _ = agent_tools::doc_write(
        &ctx.root_agent,
        &slug("action", &request.request_id),
        &action,
        "native",
        Some(&action_row),
    )?;
    let key = format!("runtime-github-review-{}", request.request_id);
    let existing = agent_tools::doc(db, &ctx.root_agent, &key).await?;
    db.write_list(vec![
        agent_tools::doc_write(
            &ctx.root_agent,
            &slug("action", &request.request_id),
            &action,
            "native",
            Some(&action_row),
        )?,
        action_index_write(&ctx.root_agent, &index, Some(&index_row))?,
        agent_tools::doc_write(
            &ctx.root_agent,
            &key,
            &value,
            &ctx.agent_id,
            existing.as_ref(),
        )?,
    ])
    .await?;
    Ok(value)
}

async fn all_actions(db: &LastDbClient, root: &str) -> Result<Vec<Value>, LastDbError> {
    let row = agent_tools::doc(db, root, INDEX)
        .await?
        .ok_or_else(|| error("action_index", "Action index is missing"))?;
    let index = agent_tools::body(&row)?;
    let action_ids = indexed_action_ids(&index)?;
    let ids: Vec<String> = action_ids.iter().map(|id| slug("action", id)).collect();
    let keys: Vec<_> = ids
        .iter()
        .map(|id| (SCHEMA_AGENT_DOC, root, Some(id.as_str())))
        .collect();
    let rows = db.read_keys(&keys).await?;
    if rows.len() != action_ids.len() {
        return Err(error(
            "action_receipt",
            "Native action history read is incomplete",
        ));
    }
    rows.into_iter()
        .zip(&action_ids)
        .map(|(row, id)| {
            let value = row
                .ok_or_else(|| error("action_receipt", "Indexed action is missing"))
                .and_then(|r| agent_tools::body(&r))?;
            if value["id"] != id.as_str() {
                return Err(error(
                    "action_receipt",
                    "Indexed action identity does not match its receipt",
                ));
            }
            Ok(value)
        })
        .collect()
}

async fn verify_run(token: &str, proof: &Value) -> Result<Value, LastDbError> {
    let repo = proof["workflow_repository"]
        .as_str()
        .ok_or_else(|| error("action_proof", "Missing workflow repository"))?;
    let id = proof["run_id"]
        .as_u64()
        .ok_or_else(|| error("action_proof", "Missing correlated run ID"))?;
    let bytes = gh(
        token,
        &["api".into(), format!("repos/{repo}/actions/runs/{id}")],
        None,
    )
    .await?;
    let run: Value = serde_json::from_slice(&bytes)
        .map_err(|_| error("action_external_reply", "Invalid workflow run JSON"))?;
    let expected_path = format!(
        ".github/workflows/{}",
        proof["workflow"].as_str().unwrap_or("")
    );
    if run["id"] != id
        || !run["repository"]["full_name"]
            .as_str()
            .unwrap_or("")
            .eq_ignore_ascii_case(repo)
        || run["event"] != "workflow_dispatch"
        || run["path"].as_str().unwrap_or("").split('@').next() != Some(expected_path.as_str())
        || run["head_branch"] != proof["workflow_ref"]
    {
        return Err(error(
            "action_proof_identity",
            "Correlated workflow identity/ref does not match native dispatch",
        ));
    }
    let mut operation_passed = false;
    if run["status"] == "completed" && run["conclusion"] == "success" {
        let bytes = gh(
            token,
            &[
                "api".into(),
                format!("repos/{repo}/actions/runs/{id}/jobs?filter=latest&per_page=100"),
            ],
            None,
        )
        .await?;
        let jobs: Value = serde_json::from_slice(&bytes)
            .map_err(|_| error("action_external_reply", "Invalid workflow job JSON"))?;
        let items = jobs["jobs"]
            .as_array()
            .ok_or_else(|| error("action_proof_incomplete", "Workflow jobs are missing"))?;
        if jobs["total_count"].as_u64().unwrap_or(u64::MAX) > items.len() as u64 {
            return Err(error(
                "action_proof_incomplete",
                "Workflow job page is incomplete; no proof was accepted",
            ));
        }
        let selected: Vec<_> = items
            .iter()
            .filter(|job| job["name"] == proof["required_job"])
            .collect();
        operation_passed = selected.len() == 1
            && selected[0]["conclusion"] == "success"
            && selected[0]["steps"].as_array().is_some_and(|steps| {
                steps.iter().any(|step| {
                    step["name"] == proof["required_step"]
                        && step["status"] == "completed"
                        && step["conclusion"] == "success"
                })
            });
    }
    Ok(
        json!({"id":id,"url":run["html_url"],"status":run["status"],"conclusion":run["conclusion"],
        "workflow_head_sha":run["head_sha"],"operation_passed":operation_passed,"proof_complete":run["status"] == "completed" && run["conclusion"] == "success" && operation_passed}),
    )
}

async fn action_status(
    db: &LastDbClient,
    ctx: &AgentContext,
    args: &Value,
    token: &str,
    current_id: &str,
) -> Result<Value, LastDbError> {
    let id = text(args, "action_id", 80)?;
    if id == current_id {
        return Err(error(
            "action_arguments",
            "Use a separate request ID to inspect an earlier action",
        ));
    }
    let (row, mut action) = read_action(db, &ctx.root_agent, &id).await?;
    let mut changed = false;
    if action["status"] == "executing" && action["effect_started"] == false {
        let review = if action["intent"]["operation"] == "github_review" {
            agent_tools::doc(db, &ctx.root_agent, &format!("runtime-github-review-{id}")).await?
        } else {
            None
        };
        if let Some(review) = review {
            action["result"] = agent_tools::body(&review)?;
            action["status"] = json!("completed");
        } else {
            // Acquiring the same admission lock proves the earlier handler is
            // no longer active. No authenticated effect was admitted.
            action["status"] = json!("blocked");
            action["error"] = json!({"code":"action_no_effect","message":"Previous handler stopped before an external effect; same-intent retry is safe"});
        }
        changed = true;
    } else if action["intent"]["operation"] == "github_dispatch" && action["status"] == "completed"
    {
        let run = verify_run(token, &action["result"]).await?;
        action["result"]["run"] = run.clone();
        action["result"]["proof_complete"] = run["proof_complete"].clone();
        changed = true;
    } else if matches!(action["status"].as_str(), Some("uncertain" | "executing"))
        && action["effect_started"] == true
    {
        let repo = action["repository"]
            .as_str()
            .ok_or_else(|| error("action_receipt", "Missing native action target"))?
            .to_string();
        if !repository(&repo) {
            return Err(error("action_receipt", "Invalid native action repository"));
        }
        let intent = action["intent"]["arguments"].clone();
        let expected = head(&intent)?;
        match action["intent"]["operation"].as_str() {
            Some("github_merge") => {
                let number = number(&intent)?;
                let current = pr(token, &repo, number).await?;
                let marker = format!(
                    "LastCorp-Action: {}/{}",
                    ctx.root_agent,
                    action["effect_nonce"].as_str().unwrap_or("")
                );
                if current["state"] == "MERGED"
                    && current["headRefOid"] == expected
                    && current["mergeCommit"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains(&marker)
                {
                    action["result"] = json!({"pr":number,"head_sha":expected,"repository":repo,"url":current["url"],
                        "merged":true,"executed_by_native":true,"merge_sha":current["mergeCommit"]["oid"],"reconciled":true});
                    action["status"] = json!("completed");
                    changed = true;
                }
            }
            Some("github_push") => {
                let branch = text(&intent, "branch", 200)?;
                let bytes = git(
                    &native_root()?,
                    &[
                        "ls-remote".into(),
                        format!("https://github.com/{repo}.git"),
                        format!("refs/heads/{branch}"),
                    ],
                    Some(token),
                )
                .await?;
                if String::from_utf8_lossy(&bytes).split_whitespace().next()
                    == Some(expected.as_str())
                {
                    action["result"] = json!({"repository":repo,"branch":branch,"head_sha":expected,"pushed":true,"reconciled":true});
                    action["status"] = json!("completed");
                    changed = true;
                }
            }
            Some("github_open_pr") => {
                let branch = text(&intent, "branch", 200)?;
                let bytes = gh(
                    token,
                    &[
                        "pr".into(),
                        "list".into(),
                        "-R".into(),
                        repo.clone(),
                        "--head".into(),
                        branch.clone(),
                        "--base".into(),
                        action["base_branch"].as_str().unwrap_or("").into(),
                        "--state".into(),
                        "all".into(),
                        "--json".into(),
                        "number,headRefOid,url,state".into(),
                    ],
                    None,
                )
                .await?;
                let items: Value = serde_json::from_slice(&bytes).map_err(|_| {
                    error("action_external_reply", "Invalid PR reconciliation reply")
                })?;
                let matching: Vec<_> = items
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| v["headRefOid"] == expected)
                    .collect();
                if matching.len() == 1 {
                    let number = matching[0]["number"].as_u64().ok_or_else(|| {
                        error("action_external_reply", "Missing observed PR number")
                    })?;
                    let key = format!("runtime-github-pr-{number}");
                    let current = agent_tools::doc(db, &ctx.root_agent, &key).await?;
                    let mut implementers: BTreeSet<String> = current
                        .as_ref()
                        .map(agent_tools::body)
                        .transpose()?
                        .and_then(|v| v["implementers"].as_array().cloned())
                        .unwrap_or_default()
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    implementers
                        .insert(action["intent"]["actor"].as_str().unwrap_or("").to_string());
                    let metadata = json!({"repository":repo,"pr":number,"head_sha":expected,"branch":branch,"implementers":implementers,
                        "work_id":action["intent"]["work_id"],"claim_generation":action["intent"]["claim_generation"],
                        "opened_by":action["intent"]["actor"],"reconciled":true,"updated_at":now_rfc3339()});
                    db.write_list(vec![agent_tools::doc_write(
                        &ctx.root_agent,
                        &key,
                        &metadata,
                        "native",
                        current.as_ref(),
                    )?])
                    .await?;
                    action["result"] = json!({"repository":repo,"pr":number,"head_sha":expected,"url":matching[0]["url"],"reconciled":true});
                    action["status"] = json!("completed");
                    changed = true;
                }
            }
            Some("github_dispatch") => {
                action["reconciliation"] = json!({"state":"uncorrelated_dispatch","owner_required":true,
                    "reason":"The external response contained no durable run identity. Do not infer proof from an arbitrary run URL or repeat dispatch."});
                changed = true;
            }
            _ => {}
        }
    }
    if changed {
        db.write_list(vec![agent_tools::doc_write(
            &ctx.root_agent,
            &slug("action", &id),
            &action,
            "native",
            Some(&row),
        )?])
        .await?;
    }
    // This nonce is native-only until it appears on the committed remote
    // effect. A model must not pre-forge a racing merge's correlation marker.
    if let Some(value) = action.as_object_mut() {
        value.remove("effect_nonce");
    }
    Ok(action)
}

async fn merge(
    db: &LastDbClient,
    ctx: &AgentContext,
    request: &ToolRequest,
    a: &mut Admission,
    token: &str,
) -> Result<Value, LastDbError> {
    let args = &request.arguments;
    let number = number(args)?;
    let head = head(args)?;
    let repo = a.policy["repository"]
        .as_str()
        .expect("repository")
        .to_string();
    let (current, discussion) = tokio::try_join!(
        pr(token, &repo, number),
        current_discussion(token, &repo, number)
    )?;
    if current["headRefOid"] != head || current["baseRefName"] != a.policy["base_branch"] {
        return Err(error(
            "action_head_changed",
            "PR source or target changed before merge",
        ));
    }
    if current["state"] == "MERGED" {
        return Err(error("action_already_merged","PR is already merged; reconcile the original native merge action rather than claiming a new delivery"));
    }
    let pr_key = format!("runtime-github-pr-{number}");
    let pr_receipt = agent_tools::doc(db, &ctx.root_agent, &pr_key)
        .await?
        .ok_or_else(|| {
            error(
                "action_pr_receipt",
                "Only a PR opened through this project's native executor may be released",
            )
        })?;
    let pr_receipt = agent_tools::body(&pr_receipt)?;
    if pr_receipt["repository"] != repo
        || pr_receipt["head_sha"] != head
        || pr_receipt["work_id"] != a.work_id
        || pr_receipt["claim_generation"] != a.generation
    {
        return Err(error("action_pr_claim_changed","PR authorship/source/work claim receipt is stale; refresh native push/open under the current claim"));
    }
    if current["state"] != "OPEN"
        || current["isDraft"] == true
        || current["mergeable"] != "MERGEABLE"
        || matches!(
            current["reviewDecision"].as_str(),
            Some("CHANGES_REQUESTED" | "REVIEW_REQUIRED")
        )
    {
        return Err(error(
            "action_not_ready",
            "PR is not open, reviewed and mergeable",
        ));
    }
    let checks = current["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"]
        .as_array();
    for required in a.policy["required_checks"].as_array().expect("checks") {
        let matches: Vec<_> = checks
            .into_iter()
            .flatten()
            .filter(|v| v["name"] == *required || v["context"] == *required)
            .collect();
        if matches.is_empty()
            || matches.iter().any(|v| {
                !((v["status"] == "COMPLETED" && v["conclusion"] == "SUCCESS")
                    || v["state"] == "SUCCESS")
            })
        {
            return Err(error(
                "action_not_ready",
                "A required exact-head check is missing, pending or unsuccessful",
            ));
        }
    }
    if discussion["threads"].as_array().is_some_and(|v| {
        v.iter()
            .any(|thread| thread["isResolved"] == false && thread["isOutdated"] == false)
    }) {
        return Err(error(
            "action_review_required",
            "An unresolved current GitHub review thread remains",
        ));
    }
    let actions = all_actions(db, &ctx.root_agent).await?;
    clean_action_history(&actions, &request.request_id)?;
    if a.policy["require_independent_review"] != false
        && !approved_review(
            &actions,
            &pr_receipt,
            number,
            &head,
            &current["baseRefOid"],
            &discussion,
        )
    {
        return Err(error(
            "action_review_required",
            "A distinct actor's current full-read review receipt is required",
        ));
    }
    verify_required_proofs(&actions, &a.policy, &head, token).await?;
    // Re-read source/discussion just before the external conditional operation.
    let (final_pr, final_discussion) = tokio::try_join!(
        pr(token, &repo, number),
        current_discussion(token, &repo, number)
    )?;
    if final_pr["headRefOid"] != head
        || final_pr["baseRefOid"] != current["baseRefOid"]
        || digest(&final_discussion) != digest(&discussion)
    {
        return Err(error(
            "action_review_stale",
            "PR changed during native release verification",
        ));
    }
    start_effect(db, ctx, a).await?;
    let marker = format!(
        "LastCorp-Action: {}/{}",
        ctx.root_agent,
        a.action["effect_nonce"].as_str().expect("native nonce")
    );
    gh(
        token,
        &[
            "pr".into(),
            "merge".into(),
            number.to_string(),
            "-R".into(),
            repo.clone(),
            "--squash".into(),
            "--match-head-commit".into(),
            head.clone(),
            "--body".into(),
            marker.clone(),
        ],
        None,
    )
    .await?;
    let merged = pr(token, &repo, number).await?;
    if merged["state"] != "MERGED"
        || !merged["mergeCommit"]["message"]
            .as_str()
            .unwrap_or("")
            .contains(&marker)
    {
        return Err(error(
            "action_external_unknown",
            "Merge reply did not establish terminal merged state",
        ));
    }
    let value = json!({"pr":number,"head_sha":head,"repository":repo,"url":merged["url"],"merged":true,"executed_by_native":true,"merge_sha":merged["mergeCommit"]["oid"],
        "policy_revision":a.policy_revision,"work_id":a.work_id,"claim_generation":a.generation,"action_id":request.request_id});
    let key = format!("runtime-github-release-{}", request.request_id);
    db.write_list(vec![agent_tools::doc_write(
        &ctx.root_agent,
        &key,
        &value,
        "native",
        None,
    )?])
    .await?;
    Ok(value)
}
