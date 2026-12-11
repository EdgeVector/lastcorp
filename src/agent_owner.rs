//! Native owner recovery and decisions. These commands never borrow a model's
//! active capability or infer process death from an empty local task list.
use crate::agent_tools::{self, body, doc_write, identifier, terminal, work_slug, RUNTIME_SLUG};
use crate::lastdb::mutation;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_AGENT_STATE, SCHEMA_COMM_MESSAGE, SCHEMA_WORK_ITEM};
use crate::time_util::now_rfc3339;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};
use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::io::Read;
use uuid::Uuid;

fn error(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 409,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn required(args: &[String], name: &str, maximum: usize) -> Result<String, LastDbError> {
    let value = flag(args, name).unwrap_or_default().trim().to_string();
    if value.is_empty() || value.len() > maximum {
        return Err(error(
            "owner_usage",
            format!("{name} must contain 1-{maximum} bytes"),
        ));
    }
    Ok(value)
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn references(args: &[String]) -> Result<Vec<String>, LastDbError> {
    let value = flag(args, "--references-json").unwrap_or_else(|| "[]".into());
    let values: Vec<String> = serde_json::from_str(&value).map_err(|_| {
        error(
            "owner_usage",
            "--references-json must be a JSON array of strings",
        )
    })?;
    if values.len() > 16
        || values
            .iter()
            .any(|value| value.is_empty() || value.len() > 2048)
    {
        return Err(error(
            "owner_usage",
            "Use at most 16 nonempty references, each below 2048 bytes",
        ));
    }
    Ok(values)
}

fn expected_run(value: &Value, expected: &str) -> Result<(), LastDbError> {
    let actual = value
        .get("current_run")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected = if expected == "none" { "" } else { expected };
    if !expected.is_empty() {
        identifier(expected, "expected_run")?;
    }
    if actual != expected {
        return Err(error(
            "owner_run_changed",
            "The agent's current_run differs from --expected-run; inspect it again",
        ));
    }
    Ok(())
}

fn root_identity(value: &Value, id: &str) -> Result<(), LastDbError> {
    if value["spec"]["agent_id"].as_str() != Some(id)
        || value["spec"]["root_agent"].as_str() != Some(id)
        || !value["spec"]["parent_agent"].is_null()
    {
        return Err(error(
            "owner_root_required",
            "Owner recovery operates only on an existing team root",
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) async fn process_marker(pid: u32) -> Result<Option<String>, LastDbError> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the native API receives a correctly sized/aligned output buffer.
    // No field is read unless it reports that the entire structure was written.
    let returned = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    let os_error = std::io::Error::last_os_error();
    if returned <= 0 && os_error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(None);
    }
    if returned != size {
        return Err(error(
            "coordinator_identity_unknown",
            format!(
                "proc_pidinfo(PROC_PIDTBSDINFO, pid={pid}) returned {returned}/{size} bytes (errno={}): {os_error}",
                os_error.raw_os_error().unwrap_or(0)
            ),
        ));
    }
    // SAFETY: proc_pidinfo reported initialization of all bytes above.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid || info.pbi_start_tvsec == 0 || info.pbi_start_tvusec >= 1_000_000 {
        return Err(error(
            "coordinator_identity_unknown",
            format!(
                "proc_pidinfo(PROC_PIDTBSDINFO, pid={pid}) returned an invalid process identity"
            ),
        ));
    }
    Ok(Some(format!(
        "macos-bsd-v1:{}:{}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    )))
}

#[cfg(target_os = "linux")]
fn process_file(path: &str, maximum: usize) -> Result<String, std::io::Error> {
    let file = std::fs::File::open(path)?;
    let mut text = String::new();
    file.take(maximum as u64 + 1).read_to_string(&mut text)?;
    if text.len() > maximum {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Process identity exceeds its bounded size",
        ));
    }
    Ok(text)
}

#[cfg(target_os = "linux")]
pub(crate) async fn process_marker(pid: u32) -> Result<Option<String>, LastDbError> {
    let path = format!("/proc/{pid}/stat");
    let stat = match process_file(&path, 8192) {
        Ok(stat) => stat,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(error(
                "coordinator_identity_unknown",
                format!(
                    "read({path}) failed (errno={}): {e}",
                    e.raw_os_error().unwrap_or(0)
                ),
            ));
        }
    };
    // comm may contain spaces and parentheses. Fields after its last ')' start
    // at field 3 (state), so starttime (field 22) is offset 19 from there.
    let close = stat.rfind(')').ok_or_else(|| {
        error(
            "coordinator_identity_unknown",
            format!("read({path}) has no process command boundary"),
        )
    })?;
    let identity = stat
        .split_once('(')
        .and_then(|(id, _)| id.trim().parse::<u32>().ok());
    let start = stat[close + 1..]
        .split_ascii_whitespace()
        .nth(19)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| {
            error(
                "coordinator_identity_unknown",
                format!("read({path}) has no valid starttime"),
            )
        })?;
    if identity != Some(pid) {
        return Err(error(
            "coordinator_identity_unknown",
            format!("read({path}) returned a different process identity"),
        ));
    }
    let boot_path = "/proc/sys/kernel/random/boot_id";
    let boot = process_file(boot_path, 80).map_err(|e| {
        error(
            "coordinator_identity_unknown",
            format!(
                "read({boot_path}) failed (errno={}): {e}",
                e.raw_os_error().unwrap_or(0)
            ),
        )
    })?;
    let boot = Uuid::parse_str(boot.trim()).map_err(|_| {
        error(
            "coordinator_identity_unknown",
            format!("read({boot_path}) returned an invalid boot identity"),
        )
    })?;
    Ok(Some(format!("linux-proc-v1:{boot}:{start}")))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) async fn process_marker(_pid: u32) -> Result<Option<String>, LastDbError> {
    Err(error(
        "coordinator_identity_unknown",
        "Native process identity is unsupported on this platform",
    ))
}

fn marker_kind(marker: &str) -> Option<&'static str> {
    let parts: Vec<_> = marker.split(':').collect();
    match parts.as_slice() {
        ["macos-bsd-v1", seconds, micros] => {
            let seconds = seconds.parse::<u64>().ok()?;
            let micros = micros.parse::<u64>().ok()?;
            (seconds > 0
                && micros < 1_000_000
                && marker == format!("macos-bsd-v1:{seconds}:{micros}"))
            .then_some("macos-bsd-v1")
        }
        ["linux-proc-v1", boot, ticks] => {
            let boot = Uuid::parse_str(boot).ok()?;
            let ticks = ticks.parse::<u64>().ok()?;
            (marker == format!("linux-proc-v1:{boot}:{ticks}")).then_some("linux-proc-v1")
        }
        _ => None,
    }
}

/// A PID alone can be reused; the marker fixes the identity to its birth time.
pub async fn coordinator_identity() -> Result<Value, LastDbError> {
    let pid = std::process::id();
    let marker = process_marker(pid).await?.ok_or_else(|| {
        error(
            "coordinator_identity_unknown",
            "Cannot identify this coordinator process",
        )
    })?;
    Ok(json!({"id":Uuid::new_v4().to_string(),"pid":pid,"start_marker":marker}))
}

async fn coordinator_ended(coordinator: &Value) -> Result<(), LastDbError> {
    let id = coordinator["id"].as_str().unwrap_or("");
    identifier(id, "coordinator_id")?;
    let pid = coordinator["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
        .ok_or_else(|| {
            error(
                "coordinator_identity_unknown",
                "Stored coordinator PID is invalid",
            )
        })?;
    let expected = coordinator["start_marker"]
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 1024)
        .ok_or_else(|| {
            error(
                "coordinator_identity_unknown",
                "Stored coordinator birth marker is missing",
            )
        })?;
    if let Some(actual) = process_marker(pid).await? {
        let kind = marker_kind(expected);
        if kind.is_none() || kind != marker_kind(&actual) {
            return Err(error(
                "coordinator_identity_unknown",
                format!("Coordinator pid={pid} is present but its saved birth marker uses an unsupported format; process reuse cannot be inferred"),
            ));
        }
        if actual == expected {
            return Err(error(
                "owner_coordinator_active",
                "The recorded coordinator is still running; do not impersonate it",
            ));
        }
        // A different birth marker proves this PID now belongs to another process.
        return Ok(());
    }
    // A missing process record is not proof of death. ESRCH from signal zero is.
    // SAFETY: kill takes scalar values, retains no references, and signal zero
    // only inspects the positive PID; it sends no signal to the process.
    let present = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if present == 0 {
        return Err(error(
            "owner_coordinator_active",
            format!("Coordinator pid={pid} is still present; its exit cannot be confirmed"),
        ));
    }
    let os_error = std::io::Error::last_os_error();
    if os_error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(error(
        "coordinator_identity_unknown",
        format!(
            "kill(pid={pid}, 0) could not confirm coordinator exit (errno={}): {os_error}",
            os_error.raw_os_error().unwrap_or(0)
        ),
    ))
}

fn never_launched(value: &Value) -> bool {
    value["turns_used"].as_u64() == Some(0) && value.get("current_run").is_none_or(Value::is_null)
}

/// Check every member before owner mutation. Root revision is subsequently
/// fenced in the same transaction as the requested mutation.
async fn inactive_team(
    db: &LastDbClient,
    id: &str,
    root_record: &StoredRecord,
    root: &Value,
    confirmed_stopped: bool,
    allow_waiting: bool,
) -> Result<HashSet<String>, LastDbError> {
    root_identity(root, id)?;
    let state = root["status"].as_str().unwrap_or("");
    let parked = allow_waiting
        && state == "waiting"
        && root["process_exit_confirmed"].as_bool() == Some(true)
        && root.get("coordinator").is_some_and(Value::is_object);
    if !(terminal(state) || (state == "ready" && never_launched(root)) || parked) {
        return Err(error(
            "owner_execution_active",
            "The team root is active or has uncertain execution ownership",
        ));
    }
    let tree = agent_tools::subtree(db, id).await?;
    let mut coordinators = Vec::new();
    let mut seen = HashSet::new();
    let mut members = HashSet::new();
    for (member_id, record, value) in tree {
        members.insert(member_id.clone());
        if value["spec"]["root_agent"].as_str() != Some(id)
            || value["spec"]["project"] != root["spec"]["project"]
        {
            return Err(error(
                "invalid_agent_tree",
                "A recovery member belongs to another team",
            ));
        }
        if member_id == id {
            if record.revision != root_record.revision {
                return Err(error(
                    "owner_state_changed",
                    "The team changed during owner inspection",
                ));
            }
        } else if !terminal(value["status"].as_str().unwrap_or("")) {
            return Err(error(
                "owner_children_active",
                "Finish or reconcile every child before owner recovery",
            ));
        }
        if value["process_exit_confirmed"].as_bool() == Some(false)
            || value["status"] == "reconciliation_required"
        {
            return Err(error(
                "owner_stop_unconfirmed",
                "An unconfirmed provider stop cannot be overridden by owner acknowledgement",
            ));
        }
        if let Some(coordinator) = value.get("coordinator").filter(|v| !v.is_null()) {
            if value["process_exit_confirmed"].as_bool() != Some(true) {
                return Err(error(
                    "owner_stop_unconfirmed",
                    "A coordinator record has no confirmed provider exit",
                ));
            }
            let key = coordinator.to_string();
            if seen.insert(key) {
                coordinators.push(coordinator.clone());
            }
        } else if !never_launched(&value) && !confirmed_stopped {
            return Err(error("owner_confirmation_required", "Legacy execution lacks process metadata; pass --confirm-stopped with actual evidence"));
        }
    }
    let tasks: Vec<_> = coordinators
        .into_iter()
        .map(|coordinator| tokio::spawn(async move { coordinator_ended(&coordinator).await }))
        .collect();
    for task in tasks {
        task.await.map_err(|_| {
            error(
                "coordinator_identity_unknown",
                "Coordinator inspection did not complete",
            )
        })??;
    }
    Ok(members)
}

fn fence_root(id: &str, row: &StoredRecord) -> Result<WriteItem, LastDbError> {
    // Preserve the historical runtime body exactly. A fresh wrapper author
    // makes the revision change even when two owner actions occur in one second.
    let mut record = row.record.clone();
    record["updated_by_agent"] = json!(format!("owner:{}", Uuid::new_v4()));
    record["updated_at"] = json!(now_rfc3339());
    Ok(mutation::replace(
        SCHEMA_AGENT_DOC,
        mutation::key_range(id, RUNTIME_SLUG),
        mutation::object(record)?,
        &row.revision,
    ))
}

fn receipt_matches(
    row: Option<&StoredRecord>,
    intent: &Value,
) -> Result<Option<Value>, LastDbError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let value = body(row)?;
    if value["intent"] != *intent {
        return Err(error(
            "owner_request_reused",
            "This owner request ID already names a different action",
        ));
    }
    Ok(Some(value["reply"].clone()))
}

fn bounded_intent(intent: &Value) -> Result<(), LastDbError> {
    if intent.to_string().len() > 16 * 1024 {
        return Err(error(
            "owner_request_too_large",
            "Keep owner evidence below 16 KiB; use external references",
        ));
    }
    Ok(())
}

async fn live_coordinator(coordinator: &Value, expected_id: &str) -> Result<(), LastDbError> {
    if coordinator["id"].as_str() != Some(expected_id) {
        return Err(error(
            "owner_coordinator_changed",
            "The stored coordinator differs from --expected-coordinator",
        ));
    }
    let pid = coordinator["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
        .ok_or_else(|| {
            error(
                "coordinator_identity_unknown",
                "Stored coordinator PID is invalid",
            )
        })?;
    let expected = coordinator["start_marker"]
        .as_str()
        .filter(|marker| marker.len() <= 1024 && marker_kind(marker).is_some())
        .ok_or_else(|| {
            error(
                "coordinator_identity_unknown",
                "Stored coordinator birth marker is invalid",
            )
        })?;
    let actual = process_marker(pid).await?.ok_or_else(|| {
        error(
            "coordinator_identity_unknown",
            "The recorded coordinator is not confirmed live; inspect it before recovery",
        )
    })?;
    if actual != expected {
        return Err(error(
            "owner_coordinator_changed",
            "The recorded coordinator process identity changed; no pause was requested",
        ));
    }
    Ok(())
}

/// Request a stop only at an observed provider-free boundary. The existing
/// coordinator owns shutdown: older runners already honor stop_requested in
/// wait_tick, so this command never signals or impersonates their processes.
pub async fn owner_pause(db: &LastDbClient, args: &[String]) -> Result<Value, LastDbError> {
    let id = required(args, "--agent", 80)?;
    identifier(&id, "agent_id")?;
    let expected = required(args, "--expected-run", 80)?;
    identifier(&expected, "expected_run")?;
    if expected == "none" {
        return Err(error(
            "owner_usage",
            "Pause requires an existing launched run",
        ));
    }
    let coordinator_id = required(args, "--expected-coordinator", 80)?;
    identifier(&coordinator_id, "coordinator_id")?;
    let request = required(args, "--request-id", 80)?;
    identifier(&request, "request_id")?;
    let reason = required(args, "--reason", 2000)?;
    let intent = json!({"operation":"pause","root_agent":id,"expected_run":expected,
        "expected_coordinator":coordinator_id,"reason":reason});
    bounded_intent(&intent)?;
    let receipt_slug = format!("runtime-owner-op-{request}");
    // Serializes with native effects, policy changes and manager stop requests.
    // A busy handler must finish and journal its outcome before pause admission.
    for _ in 0..4 {
        let guard = crate::agent_actions::management_lock(db, &id)?;
        let rows = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, id.as_str(), Some(RUNTIME_SLUG)),
                (SCHEMA_AGENT_DOC, id.as_str(), Some(receipt_slug.as_str())),
                (SCHEMA_AGENT_DOC, id.as_str(), Some("runtime-action-index")),
            ])
            .await?;
        let row = rows[0]
            .as_ref()
            .ok_or_else(|| error("agent_not_found", "Team root is missing"))?;
        let mut root = body(row)?;
        root_identity(&root, &id)?;
        if let Some(mut reply) = receipt_matches(rows[1].as_ref(), &intent)? {
            reply["replayed"] = json!(true);
            return Ok(reply);
        }
        expected_run(&root, &expected)?;
        if root["status"] != "waiting" || root["process_exit_confirmed"] != true {
            return Err(error(
                "owner_pause_not_idle",
                "Pause requires a waiting root with confirmed provider exit",
            ));
        }
        if root["stop_requested"] == true {
            return Err(error(
                "owner_stop_pending",
                "A different stop request is already pending; inspect its outcome",
            ));
        }
        live_coordinator(&root["coordinator"], &coordinator_id).await?;
        let index = rows[2]
            .as_ref()
            .map(body)
            .transpose()?
            .unwrap_or_else(|| json!({"ids":[]}));
        let action_ids = index["ids"]
            .as_array()
            .filter(|ids| ids.len() <= crate::agent_actions::MAX_NATIVE_ACTIONS)
            .ok_or_else(|| {
                error(
                    "action_index",
                    "Native action membership is invalid or exceeds its bound",
                )
            })?;
        let mut action_slugs = Vec::with_capacity(action_ids.len());
        let mut seen_actions = HashSet::new();
        for action_id in action_ids {
            let action_id = action_id
                .as_str()
                .ok_or_else(|| error("action_index", "Native action ID is invalid"))?;
            identifier(action_id, "native action ID")?;
            if !seen_actions.insert(action_id) {
                return Err(error(
                    "action_index",
                    "Native action membership contains a duplicate",
                ));
            }
            action_slugs.push(format!("runtime-action-{action_id}"));
        }
        let action_keys: Vec<_> = action_slugs
            .iter()
            .map(|slug| (SCHEMA_AGENT_DOC, id.as_str(), Some(slug.as_str())))
            .collect();
        let read_actions = async {
            if action_keys.is_empty() {
                Ok(Vec::new())
            } else {
                db.read_keys(&action_keys).await
            }
        };
        let (tree, actions) = tokio::try_join!(agent_tools::subtree(db, &id), read_actions)?;
        for (action_id, action) in action_ids.iter().zip(actions.iter()) {
            let action =
                body(action.as_ref().ok_or_else(|| {
                    error("action_receipt", "An indexed native action is missing")
                })?)?;
            if action["id"] != *action_id
                || !matches!(action["status"].as_str(), Some("completed" | "blocked"))
                || (action["status"] == "blocked" && action["effect_started"] != false)
            {
                return Err(error(
                    "owner_actions_active",
                    "Native admitted or uncertain effects must be reconciled before pausing",
                ));
            }
        }
        let mut child_fences = Vec::new();
        let mut checked_coordinators = HashSet::new();
        for (member, record, value) in tree {
            if value["spec"]["root_agent"] != id
                || value["spec"]["project"] != root["spec"]["project"]
            {
                return Err(error(
                    "invalid_agent_tree",
                    "Pause membership belongs to another team",
                ));
            }
            if member == id {
                if record.revision != row.revision {
                    return Err(error(
                        "owner_state_changed",
                        "The root changed during pause inspection",
                    ));
                }
                continue;
            }
            if !terminal(value["status"].as_str().unwrap_or("")) {
                return Err(error(
                    "owner_children_active",
                    "Every descendant must be terminal before pausing",
                ));
            }
            let coordinator = value.get("coordinator").filter(|value| !value.is_null());
            if !(value["process_exit_confirmed"] == true
                || (never_launched(&value) && coordinator.is_none()))
            {
                return Err(error(
                    "owner_stop_unconfirmed",
                    "A descendant has no confirmed provider exit",
                ));
            }
            if let Some(coordinator) = coordinator {
                if *coordinator != root["coordinator"]
                    && checked_coordinators.insert(coordinator.to_string())
                {
                    coordinator_ended(coordinator).await?;
                }
            } else if !never_launched(&value) {
                return Err(error(
                    "coordinator_identity_unknown",
                    "A launched descendant lacks coordinator identity",
                ));
            }
            // Fence the observed terminal membership without rewriting results,
            // work, budgets or runtime bodies.
            child_fences.push(fence_root(&member, &record)?);
        }
        // Recheck native identity immediately before the conditional admission.
        // A changed run or newly claimed provider conflicts on the root revision.
        live_coordinator(&root["coordinator"], &coordinator_id).await?;
        let now = now_rfc3339();
        let reply = json!({"root_agent":id,"expected_run":expected,"request_id":request,
            "status":"pause_requested","stop_requested":true,"coordinator":root["coordinator"],
            "provider_exit_confirmed":true,"coordinator_exit_confirmed":false});
        let audit = json!({"intent":intent,"reply":reply,"created_at":now,"updated_by":"owner"});
        root["stop_requested"] = json!(true);
        root["updated_at"] = json!(now);
        let mut writes = vec![
            doc_write(&id, RUNTIME_SLUG, &root, "owner", Some(row))?,
            doc_write(&id, &receipt_slug, &audit, "owner", None)?,
        ];
        writes.extend(child_fences);
        // Older coordinators take this same nonblocking lock when they honor
        // stop_requested. Release it before publication so they cannot observe
        // the flag while we still hold their shutdown lock. The conditional
        // root revision still excludes every competing native admission and
        // provider claim; a conflict restarts preflight under a fresh guard.
        drop(guard);
        match db.write_list(writes).await {
            Ok(_) => return Ok(reply),
            Err(error) if error.is_conflict() => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(error(
        "owner_conflict",
        "The team changed during pause admission; inspect and retry the same request ID",
    ))
}

/// Queue owner feedback for the root's next normal inbox read. This is message
/// data, not a scoped agent capability, an approval, or an execution transition.
pub async fn owner_message(db: &LastDbClient, args: &[String]) -> Result<Value, LastDbError> {
    let id = required(args, "--agent", 80)?;
    identifier(&id, "agent_id")?;
    let expected = required(args, "--expected-run", 80)?;
    identifier(&expected, "expected_run")?;
    if expected == "none" {
        return Err(error(
            "owner_usage",
            "Owner feedback requires an existing current run",
        ));
    }
    let request = required(args, "--request-id", 80)?;
    identifier(&request, "request_id")?;
    let message = required(args, "--message", 8192)?;
    let hold_id = flag(args, "--hold-id");
    if let Some(hold_id) = &hold_id {
        identifier(hold_id, "hold_id")?;
    }
    // Blocking feedback and its inbox message commit together. Plain messages
    // remain context; only an acknowledged native hold fences release actions.
    let action_guard = hold_id
        .as_ref()
        .map(|_| crate::agent_actions::management_lock(db, &id))
        .transpose()?;
    let subject = flag(args, "--subject").unwrap_or_else(|| "Owner feedback".into());
    let subject = subject.trim().to_string();
    if subject.is_empty() || subject.len() > 256 {
        return Err(error("owner_usage", "--subject must contain 1-256 bytes"));
    }
    let refs = references(args)?;
    let mut text = message;
    if !refs.is_empty() {
        text.push_str("\n\nReferences:\n");
        for reference in &refs {
            text.push_str("- ");
            text.push_str(reference);
            text.push('\n');
        }
    }
    if text.len() > 8192 {
        return Err(error(
            "owner_usage",
            "Message and rendered references must fit within 8192 bytes",
        ));
    }
    let mut intent = json!({"operation":"message","root_agent":id,"expected_run":expected,
        "subject":subject,"message":text,"references":refs});
    if let Some(hold_id) = &hold_id {
        intent["hold_id"] = json!(hold_id);
    }
    bounded_intent(&intent)?;
    let receipt_slug = format!("runtime-owner-op-{request}");
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, &id, Some(RUNTIME_SLUG)),
                (SCHEMA_AGENT_DOC, &id, Some(&receipt_slug)),
            ])
            .await?;
        let root_row = rows[0]
            .as_ref()
            .ok_or_else(|| error("agent_not_found", "Team root is missing"))?;
        let root = body(root_row)?;
        root_identity(&root, &id)?;
        if let Some(mut reply) = receipt_matches(rows[1].as_ref(), &intent)? {
            reply["replayed"] = json!(true);
            return Ok(reply);
        }
        expected_run(&root, &expected)?;
        let (message_id, range, message) = crate::company::comm_message(
            &id,
            &format!("runtime/{id}"),
            "FOUNDER",
            &id,
            "owner_feedback",
            &subject,
            &text,
            "unread",
            "",
        );
        let reply = json!({"root_agent":id,"expected_run":expected,"request_id":request,
            "message_id":message_id,"status":"queued","delivery":"next_turn_inbox",
            "hold_id":hold_id,"release_blocked":hold_id.is_some()});
        let audit =
            json!({"intent":intent,"reply":reply,"created_at":now_rfc3339(),"updated_by":"owner"});
        let mut writes = vec![
            fence_root(&id, root_row)?,
            mutation::create(
                SCHEMA_COMM_MESSAGE,
                mutation::key_range(&id, &range),
                message,
            ),
            doc_write(&id, &receipt_slug, &audit, "owner", None)?,
        ];
        if let (Some(hold_id), Some(guard)) = (&hold_id, &action_guard) {
            writes.push(
                crate::agent_actions::blocking_message_write(
                    db,
                    &id,
                    hold_id,
                    &subject,
                    json!({"message_id":message_id,"request_id":request}),
                    guard,
                )
                .await?,
            );
        }
        match db.write_list(writes).await {
            Ok(_) => return Ok(reply),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error("owner_conflict", "Root changed while queuing feedback; inspect its current run and retry the same request ID"))
}

/// Close one stranded work record without rewriting the historical agent run.
pub async fn owner_reconcile(db: &LastDbClient, args: &[String]) -> Result<Value, LastDbError> {
    let id = required(args, "--agent", 80)?;
    identifier(&id, "agent_id")?;
    let expected = required(args, "--expected-run", 80)?;
    let request = required(args, "--request-id", 80)?;
    identifier(&request, "request_id")?;
    let work_id = required(args, "--work", 80)?;
    identifier(&work_id, "work_id")?;
    let generation: u64 = required(args, "--claim-generation", 20)?
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| error("owner_usage", "--claim-generation must be positive"))?;
    let result = required(args, "--result", 6000)?;
    let reason = required(args, "--reason", 2000)?;
    let evidence = flag(args, "--evidence").unwrap_or_else(|| reason.clone());
    if evidence.trim().is_empty() || evidence.len() > 4000 {
        return Err(error(
            "owner_usage",
            "Owner evidence must contain 1-4000 bytes",
        ));
    }
    let disposition = required(args, "--disposition", 32)?;
    if !matches!(
        disposition.as_str(),
        "completed" | "cancelled" | "superseded" | "already_satisfied"
    ) {
        return Err(error(
            "owner_usage",
            "Use an explicit completed/cancelled/superseded/already_satisfied disposition",
        ));
    }
    let refs = references(args)?;
    let confirmed = has(args, "--confirm-stopped");
    let intent = json!({"operation":"reconcile","root_agent":id,"expected_run":expected,"work_id":work_id,
        "claim_generation":generation,"result":result,"disposition":disposition,"references":refs,
        "reason":reason,"evidence":evidence,"confirmed_stopped":confirmed});
    bounded_intent(&intent)?;
    let receipt_slug = format!("runtime-owner-op-{request}");
    let meta_slug = work_slug(&work_id);
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, &id, Some(RUNTIME_SLUG)),
                (SCHEMA_AGENT_DOC, &id, Some(&receipt_slug)),
                (SCHEMA_WORK_ITEM, &work_id, None),
                (SCHEMA_AGENT_DOC, &id, Some(&meta_slug)),
            ])
            .await?;
        let root_row = rows[0]
            .as_ref()
            .ok_or_else(|| error("agent_not_found", "Team root does not exist"))?;
        let root = body(root_row)?;
        root_identity(&root, &id)?;
        if let Some(reply) = receipt_matches(rows[1].as_ref(), &intent)? {
            return Ok(reply);
        }
        expected_run(&root, &expected)?;
        let members = inactive_team(db, &id, root_row, &root, confirmed, false).await?;
        let membership = root["work_ids"]
            .as_array()
            .ok_or_else(|| error("invalid_runtime_record", "Root work membership is missing"))?;
        if !membership
            .iter()
            .any(|value| value.as_str() == Some(work_id.as_str()))
        {
            return Err(error(
                "owner_work_out_of_scope",
                "The work is not in this team's explicit membership",
            ));
        }
        let work = rows[2]
            .as_ref()
            .ok_or_else(|| error("work_not_found", "Work item is missing"))?;
        let metadata = rows[3]
            .as_ref()
            .ok_or_else(|| error("work_not_found", "Work metadata is missing"))?;
        let mut meta = body(metadata)?;
        if !agent_tools::is_managed_work(&work.record)
            || work.record["item_id"].as_str() != Some(work_id.as_str())
            || meta["id"].as_str() != Some(work_id.as_str())
            || meta["root_agent"].as_str() != Some(id.as_str())
            || meta["project"] != root["spec"]["project"]
            || meta["owner"] != work.record["owner_agent"]
            || !meta["owner"]
                .as_str()
                .is_some_and(|owner| members.contains(owner))
            || meta["claim_generation"].as_u64() != Some(generation)
        {
            return Err(error(
                "owner_work_changed",
                "Work identity, ownership or claim generation changed; inspect it again",
            ));
        }
        let snapshot =
            agent_tools::work_snapshot_from_root(db, &id, &root, &root_row.revision).await?;
        if !snapshot["items"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["id"].as_str() == Some(work_id.as_str()))
        }) {
            return Err(error(
                "owner_work_out_of_scope",
                "Current work membership does not include this item",
            ));
        }
        let prior = json!({"status":meta["status"],"result":meta["result"],"disposition":meta["disposition"]});
        meta["status"] = json!("done");
        meta["execution_started"] = json!(true);
        meta["next_action"] = json!("");
        meta["result"] = json!(result);
        meta["result_links"] = json!(refs);
        meta["disposition"] = json!(disposition);
        let mut value = work.record.clone();
        value["work_status"] = json!("completed");
        value["updated_at"] = json!(now_rfc3339());
        crate::work_index::complete_work_fields(SCHEMA_WORK_ITEM, &mut value);
        let reply = json!({"root_agent":id,"work_id":work_id,"claim_generation":generation,"status":"done","request_id":request,"reconciled":true});
        let audit = json!({"intent":intent,"reply":reply,"previous_agent_status":root["status"],"previous_work":prior,"updated_by":"owner","created_at":now_rfc3339()});
        let writes = vec![
            fence_root(&id, root_row)?,
            mutation::replace(
                SCHEMA_WORK_ITEM,
                mutation::key(&work_id),
                mutation::object(value)?,
                &work.revision,
            ),
            doc_write(&id, &meta_slug, &meta, "owner", Some(metadata))?,
            doc_write(&id, &receipt_slug, &audit, "owner", None)?,
        ];
        match db.write_list(writes).await {
            Ok(_) => return Ok(reply),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error("owner_conflict", "Work or team changed during owner reconciliation; retry the same request ID after inspection"))
}

/// Resolve a durable owner request without assuming the waiting actor's role.
pub async fn owner_resolve(db: &LastDbClient, args: &[String]) -> Result<Value, LastDbError> {
    let id = required(args, "--agent", 80)?;
    identifier(&id, "agent_id")?;
    let action_id = required(args, "--action", 80)?;
    identifier(&action_id, "action_id")?;
    let expected = required(args, "--expected-run", 80)?;
    identifier(&expected, "expected_run")?;
    let request = required(args, "--request-id", 80)?;
    identifier(&request, "request_id")?;
    let outcome = required(args, "--outcome", 16)?;
    if !matches!(outcome.as_str(), "completed" | "denied" | "failed") {
        return Err(error(
            "owner_usage",
            "--outcome must be completed, denied or failed",
        ));
    }
    let result = required(args, "--result", 6000)?;
    let refs = references(args)?;
    let intent = json!({"operation":"resolve","root_agent":id,"action_id":action_id,"expected_run":expected,"outcome":outcome,"result":result,"references":refs});
    bounded_intent(&intent)?;
    let action_slug = format!("runtime-owner-{action_id}");
    let receipt_slug = format!("runtime-owner-op-{request}");
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, &id, Some(RUNTIME_SLUG)),
                (SCHEMA_AGENT_DOC, &id, Some(&action_slug)),
                (SCHEMA_AGENT_DOC, &id, Some(&receipt_slug)),
            ])
            .await?;
        let root_row = rows[0]
            .as_ref()
            .ok_or_else(|| error("agent_not_found", "Team root is missing"))?;
        let root = body(root_row)?;
        root_identity(&root, &id)?;
        if let Some(reply) = receipt_matches(rows[2].as_ref(), &intent)? {
            return Ok(reply);
        }
        if terminal(root["status"].as_str().unwrap_or(""))
            || root["status"] == "reconciliation_required"
            || root["stop_requested"].as_bool() == Some(true)
        {
            return Err(error(
                "owner_team_unavailable",
                "A stopped, finished or uncertain team cannot accept an owner action result",
            ));
        }
        if !root["owner_action_ids"].as_array().is_some_and(|ids| {
            ids.iter()
                .any(|value| value.as_str() == Some(action_id.as_str()))
        }) {
            return Err(error(
                "owner_action_out_of_scope",
                "This owner action is not a member of the team",
            ));
        }
        let action_row = rows[1]
            .as_ref()
            .ok_or_else(|| error("owner_action_missing", "Owner action does not exist"))?;
        let mut action = body(action_row)?;
        if action["action_id"].as_str() != Some(action_id.as_str())
            || action["root_agent"].as_str() != Some(id.as_str())
            || action["project"] != root["spec"]["project"]
            || action["run_id"].as_str() != Some(expected.as_str())
        {
            return Err(error(
                "owner_action_changed",
                "Owner request identity or requesting run changed",
            ));
        }
        if action["status"] != "pending" {
            return Err(error(
                "owner_action_finished",
                "This owner action is already resolved or cancelled",
            ));
        }
        let requester = action["agent_id"]
            .as_str()
            .ok_or_else(|| error("owner_action_invalid", "Owner request has no actor"))?
            .to_string();
        identifier(&requester, "requester")?;
        let actor_row = if requester == id {
            root_row.clone()
        } else {
            agent_tools::subtree(db, &id)
                .await?
                .into_iter()
                .find(|(member, _, _)| member == &requester)
                .map(|(_, record, _)| record)
                .ok_or_else(|| error("owner_action_invalid", "Requesting actor is missing"))?
        };
        let actor = body(&actor_row)?;
        if actor["spec"]["agent_id"].as_str() != Some(requester.as_str())
            || actor["spec"]["root_agent"].as_str() != Some(id.as_str())
            || actor["spec"]["project"] != root["spec"]["project"]
            || actor["current_run"].as_str() != Some(expected.as_str())
            || actor["status"] != "waiting"
            || actor["owner_action_id"].as_str() != Some(action_id.as_str())
            || actor["stop_requested"].as_bool() == Some(true)
        {
            return Err(error(
                "owner_requester_changed",
                "The requesting actor is no longer safely waiting on this action and run",
            ));
        }
        action["status"] = json!("resolved");
        action["outcome"] = json!(outcome);
        action["result"] = json!(result);
        action["references"] = json!(refs);
        action["resolved_by"] = json!("owner");
        action["resolved_at"] = json!(now_rfc3339());
        action["updated_at"] = json!(now_rfc3339());
        let reply = json!({"root_agent":id,"action_id":action_id,"requesting_agent":requester,"requesting_run":expected,"status":"resolved","outcome":outcome,"request_id":request});
        let audit =
            json!({"intent":intent,"reply":reply,"created_at":now_rfc3339(),"updated_by":"owner"});
        let mut writes = vec![
            fence_root(&id, root_row)?,
            doc_write(&id, &action_slug, &action, "owner", Some(action_row))?,
            doc_write(&id, &receipt_slug, &audit, "owner", None)?,
        ];
        if requester != id {
            writes.push(fence_root(&requester, &actor_row)?);
        }
        match db.write_list(writes).await {
            Ok(_) => return Ok(reply),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        "owner_conflict",
        "Owner action or requesting actor changed; retry the same request ID after inspection",
    ))
}

pub struct ResumeRequest<'a> {
    pub agent_id: &'a str,
    pub expected_run: &'a str,
    pub request_id: String,
    pub reason: &'a str,
    pub confirmed_stopped: bool,
    pub new_coordinator: Value,
    pub additional_turns: u32,
}

/// Admit a new coordinator to a known-ended root without minting a new identity.
pub async fn prepare_resume(
    db: &LastDbClient,
    request: ResumeRequest<'_>,
) -> Result<Value, LastDbError> {
    let ResumeRequest {
        agent_id: id,
        expected_run: expected,
        request_id,
        reason,
        confirmed_stopped,
        new_coordinator,
        additional_turns,
    } = request;
    identifier(id, "agent_id")?;
    identifier(&request_id, "request_id")?;
    if reason.trim().is_empty() || reason.len() > 6000 {
        return Err(error(
            "owner_usage",
            "Resume needs 1-6000 bytes of reason/evidence",
        ));
    }
    if additional_turns > 12 {
        return Err(error(
            "owner_usage",
            "An explicit resume grant is at most 12 turns",
        ));
    }
    let coordinator_id = new_coordinator["id"].as_str().ok_or_else(|| {
        error(
            "coordinator_identity_unknown",
            "New coordinator identity is missing",
        )
    })?;
    identifier(coordinator_id, "coordinator_id")?;
    let marker = process_marker(std::process::id()).await?.ok_or_else(|| {
        error(
            "coordinator_identity_unknown",
            "Cannot identify this coordinator process",
        )
    })?;
    if new_coordinator["pid"].as_u64() != Some(u64::from(std::process::id()))
        || new_coordinator["start_marker"].as_str() != Some(marker.as_str())
    {
        return Err(error(
            "coordinator_identity_unknown",
            "Resume coordinator is not this process",
        ));
    }
    let receipt_slug = format!("runtime-owner-op-{request_id}");
    let intent = json!({"operation":"resume","root_agent":id,"expected_run":expected,"reason":reason,
        "confirmed_stopped":confirmed_stopped,"additional_turns":additional_turns});
    bounded_intent(&intent)?;
    for _ in 0..4 {
        let rows = db
            .read_keys(&[
                (SCHEMA_AGENT_DOC, id, Some(RUNTIME_SLUG)),
                (SCHEMA_AGENT_DOC, id, Some(&receipt_slug)),
                (SCHEMA_AGENT_STATE, id, None),
            ])
            .await?;
        let row = rows[0]
            .as_ref()
            .ok_or_else(|| error("agent_not_found", "Team root is missing"))?;
        let mut actor = body(row)?;
        root_identity(&actor, id)?;
        if let Some(mut reply) = receipt_matches(rows[1].as_ref(), &intent)? {
            reply["replayed"] = json!(true);
            return Ok(reply);
        }
        expected_run(&actor, expected)?;
        if actor["current_run"].as_str().is_none_or(str::is_empty) {
            return Err(error(
                "owner_never_launched",
                "This root has never launched; use agent run for its initial execution",
            ));
        }
        inactive_team(db, id, row, &actor, confirmed_stopped, true).await?;
        if actor["budget_returned"].as_bool() != Some(false) {
            return Err(error(
                "owner_budget_returned",
                "Returned allocations cannot be reclaimed by resume",
            ));
        }
        let capacity = actor["turns_granted"]
            .as_u64()
            .or_else(|| actor["spec"]["max_turns"].as_u64())
            .ok_or_else(|| error("invalid_runtime_record", "Root allocation is missing"))?;
        let remaining = actor["turns_remaining"]
            .as_u64()
            .filter(|value| *value <= capacity)
            .ok_or_else(|| {
                error(
                    "invalid_runtime_record",
                    "Remaining allocation is inconsistent",
                )
            })?;
        let granted = capacity
            .checked_add(u64::from(additional_turns))
            .ok_or_else(|| {
                error(
                    "owner_budget_overflow",
                    "Owner grant exceeds the budget representation",
                )
            })?;
        let remaining = remaining
            .checked_add(u64::from(additional_turns))
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                error(
                    "owner_budget_required",
                    "No turns remain; an explicit --additional-turns grant is required",
                )
            })?;
        let previous = json!({"status":actor["status"],"summary":actor["summary"],"result":actor["result"],
            "current_run":actor["current_run"],"coordinator":actor["coordinator"],"turns_remaining":actor["turns_remaining"],"turns_granted":capacity});
        actor["status"] = json!("waiting");
        actor["stop_requested"] = json!(false);
        actor["coordinator"] = new_coordinator.clone();
        actor["process_exit_confirmed"] = json!(true);
        actor["resume_request_id"] = json!(request_id);
        let mut reason_end = reason.len().min(2048);
        while !reason.is_char_boundary(reason_end) {
            reason_end -= 1;
        }
        actor["resume_reason"] = json!(&reason[..reason_end]);
        actor["turns_remaining"] = json!(remaining);
        actor["turns_granted"] = json!(granted);
        actor["summary"] =
            json!("Owner reconciled prior execution; continuing this team from durable context");
        actor["result"] = json!("");
        actor["updated_at"] = json!(now_rfc3339());
        let reply = json!({"root_agent":id,"current_run":actor["current_run"],"status":"waiting","turns_remaining":remaining,"turns_granted":granted,"request_id":request_id,"coordinator":new_coordinator});
        let audit = json!({"intent":intent,"reply":reply,"previous":previous,"created_at":now_rfc3339(),"updated_by":"owner"});
        let spec: crate::agent_tools::AgentSpec = serde_json::from_value(actor["spec"].clone())
            .map_err(|_| error("invalid_runtime_record", "Root spec is invalid"))?;
        let mut writes = crate::agent_intake::workspace_claim(db, &spec).await?;
        writes.extend([
            doc_write(id, RUNTIME_SLUG, &actor, "owner", Some(row))?,
            doc_write(id, &receipt_slug, &audit, "owner", None)?,
        ]);
        if let Some(state) = &rows[2] {
            if !agent_tools::is_managed_agent(&state.record) {
                return Err(error(
                    "invalid_runtime_record",
                    "Root state is not managed by the agent runtime",
                ));
            }
            let mut value = state.record.clone();
            value["health_signal"] = json!("waiting");
            value["last_signal_summary"] = actor["summary"].clone();
            value["last_heartbeat_at"] = json!(now_rfc3339());
            writes.push(mutation::replace(
                SCHEMA_AGENT_STATE,
                mutation::key(id),
                mutation::object(value)?,
                &state.revision,
            ));
        } else {
            return Err(error("invalid_runtime_record", "Root state is missing"));
        }
        match db.write_list(writes).await {
            Ok(_) => return Ok(actor),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error(
        "owner_conflict",
        "Team changed during owner resume; inspect and retry the same recovery",
    ))
}
