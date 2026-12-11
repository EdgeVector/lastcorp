//! Opt-in, tool-enabled agent sessions. The native provider owns its tool loop;
//! this module owns scoped management calls, child processes and durable waits.
use crate::agent_role::AgentRole;
use crate::agent_tools::{self, AgentContext, AgentSpec, ToolEffect, ToolRequest};
use crate::company::CompanySupervisor;
use crate::lastdb::LastDbError;
use crate::router::OperationalReadiness;
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_AGENT_STATE};
use crate::time_util::{format_rfc3339_secs, now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Mutex, Notify, Semaphore};
use uuid::Uuid;

const MAX_WIRE_BYTES: u64 = 48 * 1024;
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;
const MAX_REPLY_BYTES: usize = 8 * 1024;
const MAX_TOOL_CONNECTIONS: usize = 32;
const WIRE_IO_TIMEOUT: Duration = Duration::from_secs(10);
const TOOL_REPLY_TIMEOUT: Duration = Duration::from_secs(600);

fn error(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 400,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

#[derive(Serialize, Deserialize)]
struct WireRequest {
    token: String,
    request: ToolRequest,
}

#[derive(Clone)]
struct ActiveTurn {
    context: AgentContext,
    cancel: watch::Sender<bool>,
    reason: Arc<Mutex<Option<ToolEffect>>>,
    management_used: Arc<AtomicBool>,
    expires: std::time::Instant,
}

#[derive(Clone, Copy)]
enum ProviderAttempt {
    Unreserved,
    UnstartedReservation,
    Started,
}

#[derive(Clone, Copy)]
enum TurnAttentionKind {
    ProviderAvailability,
    OrchestrationToolsUnused,
}

pub struct AgentRuntime {
    supervisor: CompanySupervisor,
    socket: PathBuf,
    directory: PathBuf,
    tokens: Mutex<HashMap<String, ActiveTurn>>,
    scheduled: Mutex<HashSet<String>>,
    owned_runs: Mutex<HashMap<String, String>>,
    changed: Notify,
    slots: Semaphore,
    tool_bin: PathBuf,
    execute_children: bool,
    coordinator: Value,
}

impl AgentRuntime {
    async fn new(
        supervisor: CompanySupervisor,
        execute_children: bool,
        concurrency: usize,
    ) -> Result<(Arc<Self>, UnixListener), LastDbError> {
        let coordinator = crate::agent_owner::coordinator_identity().await?;
        // macOS Unix sockets have a short path limit. Runner TMPDIR values can
        // already exceed it, so keep this private, random IPC directory short.
        let directory = PathBuf::from("/tmp")
            .join(format!("lc-{}", &Uuid::new_v4().simple().to_string()[..12]));
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|e| error("runtime_directory", e.to_string()))?;
        tokio::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| error("runtime_directory", e.to_string()))?;
        let socket = directory.join("control.sock");
        let listener =
            UnixListener::bind(&socket).map_err(|e| error("runtime_socket", e.to_string()))?;
        tokio::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|e| error("runtime_socket", e.to_string()))?;
        let tool_bin = crate::provider_host::startup_executable()
            .map_err(|e| error("runtime_executable", e))?
            .to_path_buf();
        Ok((
            Arc::new(Self {
                supervisor,
                socket,
                directory,
                tokens: Mutex::new(HashMap::new()),
                scheduled: Mutex::new(HashSet::new()),
                owned_runs: Mutex::new(HashMap::new()),
                changed: Notify::new(),
                slots: Semaphore::new(concurrency.clamp(1, 4)),
                tool_bin,
                execute_children,
                coordinator,
            }),
            listener,
        ))
    }

    fn listen(self: &Arc<Self>, listener: UnixListener) -> tokio::task::JoinHandle<()> {
        let runtime = self.clone();
        tokio::spawn(async move {
            // Limit idle/untrusted readers as well as admitted requests. Slow
            // clients cannot create an unbounded collection of handler tasks.
            let connections = Arc::new(Semaphore::new(MAX_TOOL_CONNECTIONS));
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(permit) = connections.clone().try_acquire_owned() else {
                    continue;
                };
                let runtime = runtime.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    // The handler bounds framing separately. Once a native
                    // operation is admitted, disconnecting its client must not
                    // drop the effect future or its durable completion receipt.
                    let _ = runtime.handle(stream).await;
                });
            }
        })
    }

    async fn handle(self: &Arc<Self>, mut stream: UnixStream) -> Result<(), LastDbError> {
        let mut bytes = Vec::new();
        tokio::time::timeout(WIRE_IO_TIMEOUT, async {
            (&mut stream)
                .take(MAX_WIRE_BYTES + 1)
                .read_to_end(&mut bytes)
                .await
        })
        .await
        .map_err(|_| error("tool_wire_timeout", "management request framing timed out"))?
        .map_err(|e| error("tool_transport", e.to_string()))?;
        let response = if bytes.len() as u64 > MAX_WIRE_BYTES {
            json!({"ok":false,"error":"tool request exceeds the size limit"})
        } else {
            match serde_json::from_slice::<WireRequest>(&bytes) {
                Ok(request) => self.dispatch(request).await,
                Err(_) => json!({"ok":false,"error":"invalid tool request"}),
            }
        };
        let mut encoded =
            serde_json::to_vec(&response).map_err(|e| error("tool_reply", e.to_string()))?;
        if encoded.len() as u64 > MAX_RESPONSE_BYTES {
            encoded = serde_json::to_vec(&json!({"ok":false,"code":"tool_reply_too_large",
                "error":"management result exceeds the wire limit; inspect its durable receipt with a paged reader"}))
                .map_err(|e| error("tool_reply", e.to_string()))?;
        }
        // This deadline applies only after dispatch has returned and its native
        // outcome is retained. A dead or non-reading client cannot keep a slot.
        tokio::time::timeout(WIRE_IO_TIMEOUT, async {
            stream.write_all(&encoded).await?;
            stream.shutdown().await
        })
        .await
        .map_err(|_| {
            error(
                "tool_wire_timeout",
                "management reply delivery timed out; its native receipt is retained",
            )
        })?
        .map_err(|e| error("tool_transport", e.to_string()))?;
        Ok(())
    }

    async fn dispatch(self: &Arc<Self>, wire: WireRequest) -> Value {
        let turn = {
            let mut tokens = self.tokens.lock().await;
            let Some(turn) = tokens.get(&wire.token) else {
                return json!({"ok":false,"error":"run capability is missing, expired, or revoked"});
            };
            if std::time::Instant::now() >= turn.expires {
                tokens.remove(&wire.token);
                return json!({"ok":false,"error":"run capability has expired"});
            }
            // Synchronize admission with the provider's token removal. No
            // authenticated call can be cloned without its turn observing use.
            turn.management_used.store(true, Ordering::Release);
            turn.clone()
        };
        match agent_tools::execute(&self.supervisor.db, &turn.context, wire.request).await {
            Ok(reply) => {
                if let Some(effect) = reply.effect {
                    match &effect {
                        ToolEffect::Spawn { agent_id } if self.execute_children => {
                            self.schedule(agent_id.clone()).await
                        }
                        ToolEffect::Wait { .. }
                        | ToolEffect::Yield { .. }
                        | ToolEffect::OwnerWait { .. } => {
                            *turn.reason.lock().await = Some(effect.clone());
                            // Yield cooperatively: the committed waiting state
                            // fences further mutations. Let the native provider
                            // finish its reply before releasing its process slot.
                        }
                        ToolEffect::Stop { agent_id } => {
                            if let Err(e) = self.cancel_agent(agent_id).await {
                                return json!({"ok":false,"error":e.message,"code":e.code});
                            }
                        }
                        _ => {}
                    }
                }
                self.changed.notify_waiters();
                json!({"ok":true,"result":reply.result})
            }
            Err(e) => json!({"ok":false,"error":e.message,"code":e.code}),
        }
    }

    async fn cancel_agent(self: &Arc<Self>, agent_id: &str) -> Result<(), LastDbError> {
        let tree = agent_tools::subtree(&self.supervisor.db, agent_id).await?;
        let ids: HashSet<String> = tree.iter().map(|(id, _, _)| id.clone()).collect();
        let mut tokens = self.tokens.lock().await;
        let revoke: Vec<String> = tokens
            .iter()
            .filter(|(_, t)| ids.contains(&t.context.agent_id))
            .map(|(k, _)| k.clone())
            .collect();
        for key in revoke {
            if let Some(turn) = tokens.remove(&key) {
                let _ = turn.cancel.send(true);
            }
        }
        drop(tokens);
        self.changed.notify_waiters();
        let mut scheduled = self.scheduled.lock().await.clone();
        for (id, _, value) in &tree {
            if value["status"] == "waiting"
                && value["owner_attention"].is_object()
                && value["process_exit_confirmed"].as_bool() == Some(true)
                && value["stop_requested"].as_bool() == Some(true)
            {
                // Parking has finished its provider and cannot launch again.
                // Its task may still be removing itself from the scheduled set.
                scheduled.remove(id);
            }
        }
        let eligible: HashSet<String> = tree
            .iter()
            .filter(|(id, _, _)| {
                !scheduled.contains(id)
                    && !tree.iter().any(|(child, _, value)| {
                        scheduled.contains(child)
                            && value["ancestors"].as_array().is_some_and(|ancestors| {
                                ancestors
                                    .iter()
                                    .any(|ancestor| ancestor.as_str() == Some(id.as_str()))
                            })
                    })
            })
            .map(|(id, _, _)| id.clone())
            .collect();
        // Finalize disjoint unscheduled branches, deepest first. A scheduled
        // parent must not leave virgin ready or already parked children behind.
        // No selected branch includes a locally scheduled provider.
        for (id, _, value) in tree {
            if eligible.contains(&id)
                && !value["spec"]["parent_agent"]
                    .as_str()
                    .is_some_and(|parent| eligible.contains(parent))
            {
                agent_tools::stop_tree(&self.supervisor.db, &id).await?;
            }
        }
        Ok(())
    }

    fn schedule(
        self: &Arc<Self>,
        agent_id: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if !self.scheduled.lock().await.insert(agent_id.clone()) {
                return;
            }
            let runtime = self.clone();
            tokio::spawn(async move {
                let result = runtime.run_agent(&agent_id).await;
                if let Err(e) = result {
                    if !runtime.owned_runs.lock().await.contains_key(&agent_id) {
                        runtime.scheduled.lock().await.remove(&agent_id);
                        runtime.changed.notify_waiters();
                        return;
                    }
                    if matches!(
                        e.code.as_str(),
                        "turn_budget_exhausted" | "budget_exhausted"
                    ) {
                        let _ = runtime.park_for_owner(&agent_id, &e.code, &e.message).await;
                    } else if e.code == "child_reconciliation_required" {
                        let _ = agent_tools::set_status(
                            &runtime.supervisor.db,
                            &agent_id,
                            "reconciliation_required",
                            &e.message,
                        )
                        .await;
                    } else if e.code == "operational_stop_unconfirmed" {
                        let summary = match runtime.stop_after_failure(&agent_id).await {
                            Ok(()) => e.message.clone(),
                            Err(cleanup) => format!(
                                "{}; cleanup {}: {}",
                                e.message, cleanup.code, cleanup.message
                            ),
                        };
                        let _ = agent_tools::set_status(
                            &runtime.supervisor.db,
                            &agent_id,
                            "reconciliation_required",
                            &summary,
                        )
                        .await;
                    } else if !matches!(
                        e.code.as_str(),
                        "run_already_active" | "runtime_claim_conflict" | "agent_stopped"
                    ) {
                        // A failed manager cannot leave descendants executing and
                        // refund their reserved turns to an ancestor. Fence the
                        // tree, revoke capabilities, then await confirmed stops.
                        let drained = runtime.stop_after_failure(&agent_id).await;
                        let terminal = if drained.is_ok() {
                            "failed"
                        } else {
                            "reconciliation_required"
                        };
                        let summary = match drained {
                            Ok(()) => e.message.clone(),
                            Err(cleanup) => format!(
                                "{}; cleanup {}: {}",
                                e.message, cleanup.code, cleanup.message
                            ),
                        };
                        let _ = agent_tools::set_status(
                            &runtime.supervisor.db,
                            &agent_id,
                            terminal,
                            &summary,
                        )
                        .await;
                    }
                }
                runtime.scheduled.lock().await.remove(&agent_id);
                runtime.changed.notify_waiters();
            });
        })
    }

    async fn stop_after_failure(self: &Arc<Self>, agent: &str) -> Result<(), LastDbError> {
        agent_tools::request_stop_tree(&self.supervisor.db, agent).await?;
        self.cancel_agent(agent).await?;
        let ids = agent_tools::descendant_ids(&self.supervisor.db, agent).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let notified = self.changed.notified();
            if self.children(&ids).await?.iter().all(|c| {
                matches!(
                    c.get("status").and_then(Value::as_str),
                    Some("completed" | "failed" | "stopped")
                )
            }) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(error(
                    "descendants_unconfirmed",
                    "Descendant stops require reconciliation",
                ));
            }
            tokio::select! { _ = notified => {}, _ = tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + Duration::from_millis(250))) => {} }
        }
    }

    async fn children(&self, ids: &[String]) -> Result<Vec<Value>, LastDbError> {
        let keys: Vec<(&str, &str, Option<&str>)> = ids
            .iter()
            .map(|id| (SCHEMA_AGENT_DOC, id.as_str(), Some("runtime")))
            .collect();
        self.supervisor
            .db
            .read_keys(&keys)
            .await?
            .into_iter()
            .map(|row| {
                let row = row.ok_or_else(|| {
                    error("child_missing", "a referenced child has no runtime record")
                })?;
                let body = row
                    .record
                    .get("body_markdown")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                serde_json::from_str(body)
                    .map_err(|_| error("child_invalid", "a child runtime record is invalid"))
            })
            .collect()
    }

    async fn wait_children(
        self: &Arc<Self>,
        agent_id: &str,
        ids: &[String],
    ) -> Result<Vec<Value>, LastDbError> {
        loop {
            let notified = self.changed.notified();
            let own = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if own.get("status").and_then(Value::as_str) == Some("stopped")
                || own.get("stop_requested").and_then(Value::as_bool) == Some(true)
            {
                self.stop_after_failure(agent_id).await?;
                agent_tools::set_status(
                    &self.supervisor.db,
                    agent_id,
                    "stopped",
                    "Stopped while waiting",
                )
                .await?;
                return Err(error("agent_stopped", "agent was stopped while waiting"));
            }
            let children = self.children(ids).await?;
            if children
                .iter()
                .any(|c| c["status"] == "reconciliation_required")
            {
                return Err(error("child_reconciliation_required", "A child has unconfirmed execution; reconcile its process before resuming the parent"));
            }
            if children.iter().all(|c| {
                matches!(
                    c.get("status").and_then(Value::as_str),
                    Some("completed" | "failed" | "stopped")
                )
            }) {
                return Ok(children);
            }
            let scheduled = self.scheduled.lock().await.clone();
            for child in &children {
                let id = child["spec"]["agent_id"]
                    .as_str()
                    .ok_or_else(|| error("child_invalid", "Child identity is missing"))?;
                if child["status"] == "ready" && !scheduled.contains(id) && self.execute_children {
                    self.schedule(id.to_string()).await;
                } else if child["status"] == "waiting"
                    && !scheduled.contains(id)
                    && child["owner_attention"].is_object()
                {
                    // Give the live manager the parked child's facts. It may stop
                    // and take over the work, or request an owner resource grant.
                    return Ok(children);
                } else if !matches!(
                    child["status"].as_str(),
                    Some("completed" | "failed" | "stopped" | "ready")
                ) && !scheduled.contains(id)
                {
                    // Completion can race the first read and local task removal.
                    let current = agent_tools::read_runtime(&self.supervisor.db, id).await?;
                    if matches!(
                        current["status"].as_str(),
                        Some("completed" | "failed" | "stopped")
                    ) {
                        continue;
                    }
                    if current["status"] == "waiting" && current["owner_attention"].is_object() {
                        return Ok(children);
                    }
                    return Err(error("child_reconciliation_required", "A referenced child has no locally owned execution; inspect ownership before recovery"));
                }
            }
            // Turn deadlines bound providers, not the lifetime of a multi-turn
            // child. Waiting consumes neither a provider slot nor another turn.
            tokio::select! { _ = notified => {}, _ = tokio::time::sleep(Duration::from_secs(5)) => {} }
        }
    }

    async fn run_agent(self: &Arc<Self>, agent_id: &str) -> Result<(), LastDbError> {
        let spec = agent_tools::read_spec(&self.supervisor.db, agent_id).await?;
        let execution_role = spec.execution_role();
        if execution_role.is_orchestrator() != (spec.agent_id == spec.root_agent) {
            return Err(error(
                "runtime_role",
                "Native agent role and team identity disagree",
            ));
        }
        let mut child_results = Vec::<Value>::new();
        loop {
            let state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if state["current_run"].is_string()
                && (state["coordinator"]["id"] != self.coordinator["id"]
                    || self
                        .owned_runs
                        .lock()
                        .await
                        .get(agent_id)
                        .map(String::as_str)
                        != state["current_run"].as_str())
            {
                return Err(error(
                    "run_already_active",
                    "Another coordinator owns this agent; explicit owner recovery is required",
                ));
            }
            if matches!(
                state.get("status").and_then(Value::as_str),
                Some("completed" | "stopped")
            ) {
                return Ok(());
            }
            self.honor_wait(agent_id, &state, &mut child_results)
                .await?;
            let state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if state["turns_remaining"].as_u64().unwrap_or(0) == 0 {
                return Err(error("turn_budget_exhausted", "The granted turn budget is exhausted; use owner resume with an explicit additional allocation"));
            }
            let run_id = Uuid::new_v4().to_string();
            if let Err(e) = self.claim_run(agent_id, &run_id).await {
                if e.code == "agent_stopped" && self.owned_runs.lock().await.contains_key(agent_id)
                {
                    let _ = agent_tools::set_status(
                        &self.supervisor.db,
                        agent_id,
                        "stopped",
                        "Stopped before provider launch",
                    )
                    .await;
                }
                return Err(e);
            }
            let admission = match self.supervisor.router.operational_readiness().await {
                Ok(readiness) => readiness,
                Err(e) => OperationalReadiness::Unavailable {
                    reason: format!(
                        "Provider admission could not be confirmed ({}): {}",
                        e.code, e.message
                    ),
                },
            };
            if !matches!(&admission, OperationalReadiness::Ready) {
                if self
                    .park_provider(agent_id, &run_id, &admission, ProviderAttempt::Unreserved)
                    .await?
                {
                    continue;
                }
                return Ok(());
            }
            let permit = self
                .slots
                .acquire()
                .await
                .map_err(|_| error("runtime_stopped", "runtime is stopping"))?;
            let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let context = AgentContext {
                agent_id: spec.agent_id.clone(),
                run_id: run_id.clone(),
                root_agent: spec.root_agent.clone(),
                project: spec.project.clone(),
                workspace: spec.workspace.clone(),
                max_turns: spec.max_turns,
                wall_time_secs: spec.wall_time_secs,
            };
            // The delegated goal can be abbreviated by its manager. Read the
            // immutable accepted assignment from native team state before any
            // capability or provider-turn reservation exists.
            let mut work = agent_tools::work_snapshot(&self.supervisor.db, agent_id).await?;
            let root_assignment = work
                .as_object_mut()
                .and_then(|value| value.remove("root_assignment"))
                .ok_or_else(|| error("invalid_runtime_record", "Original assignment is missing"))?;
            if root_assignment["root_agent"] != spec.root_agent
                || root_assignment["project"] != spec.project
                || root_assignment["workspace"] != spec.workspace
            {
                return Err(error(
                    "invalid_runtime_record",
                    "Original assignment belongs to a different agent scope",
                ));
            }
            let original_goal = root_assignment["goal"].as_str().ok_or_else(|| {
                error(
                    "invalid_runtime_record",
                    "Original assignment has no full goal",
                )
            })?;
            let assignment_identity = json!({
                "root_agent":root_assignment["root_agent"],
                "project":root_assignment["project"],
                "workspace":root_assignment["workspace"],
                "content_digest":root_assignment["content_digest"],
            });
            let skill_scope = format!("{original_goal}\n{}", spec.goal);
            let guides = crate::app_skills::context(&skill_scope).await;
            let (cancel, receiver) = watch::channel(false);
            let reason = Arc::new(Mutex::new(None));
            let management_used = Arc::new(AtomicBool::new(false));
            self.tokens.lock().await.insert(
                token.clone(),
                ActiveTurn {
                    context: context.clone(),
                    cancel: cancel.clone(),
                    reason: reason.clone(),
                    management_used: management_used.clone(),
                    expires: std::time::Instant::now()
                        + Duration::from_secs(spec.wall_time_secs + 60),
                },
            );
            let checkpoint = self
                .supervisor
                .db
                .read_keys(&[(SCHEMA_AGENT_DOC, agent_id, Some("runtime-checkpoint"))])
                .await?
                .into_iter()
                .next()
                .flatten()
                .map(|r| r.record)
                .unwrap_or(Value::Null);
            let inbox =
                crate::agent_context::snapshot_inbox(&self.supervisor.db, agent_id, None, 16)
                    .await?;
            let project_context = crate::agent_context::prepare(
                &self.supervisor.db,
                &context,
                &ToolRequest {
                    request_id: "turn-context".into(),
                    operation: "get_context".into(),
                    arguments: json!({"limit":4096}),
                },
            )
            .await?
            .result;
            let action_policy =
                crate::agent_actions::snapshot(&self.supervisor.db, &spec.root_agent).await?;
            let owner_actions =
                agent_tools::owner_actions_snapshot(&self.supervisor.db, agent_id).await?;
            // Admission and context preparation do not consume a provider turn.
            // Reserve only when this owned attempt is ready to dispatch.
            if let Err(e) = agent_tools::set_status(
                &self.supervisor.db,
                agent_id,
                "running",
                "Tool-enabled agent turn",
            )
            .await
            {
                if e.code == "agent_stopped" {
                    agent_tools::set_status(
                        &self.supervisor.db,
                        agent_id,
                        "stopped",
                        "Stopped before provider launch",
                    )
                    .await?;
                }
                return Err(e);
            }
            // A stop committed before capability insertion cannot be missed;
            // a later stop sees this capability and cancels its owned process.
            let launch_state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if launch_state.get("stop_requested").and_then(Value::as_bool) == Some(true) {
                let _ = cancel.send(true);
            }
            let role_instructions = if execution_role.is_orchestrator() {
                "You are an employee orchestrator. Plan, spawn and manage worker subagents, manage shared context and Brain, and coordinate independent review and native release. Delegate every hands-on implementation, file edit, command, commit and bundle to workers; do not do their source work. Use the native LastCorp manage MCP tool with {request_id,operation,arguments}. You may use Codex's tool-routing host/functions.exec solely to invoke this scoped manage MCP tool; that routing host grants no OS shell or filesystem-write authority. For NEW features, give a worker ownership of a child implementation/delivery work item through native PR, review, proofs and merge; keep your original work and verify team installed delivery before closing it. Existing PR claims remain intact; any new source must come from a worker producer. Workers can spawn further children, including independent reviewers. Allocate enough turns for the full pipeline and retain your own continuation. You have read-only workspace/Git access and no generic command executor."
            } else {
                "You are a working subagent. Implement your assigned work using shell/files and native management tools. You may spawn further subagents, manage scoped work and shared context, and obtain a distinct independent review. Keep your claim through native PR/proofs/merge when assigned end-to-end delivery. Use the executable in LASTCORP_TOOL_BIN, never another installed version: printf '%s' '<JSON arguments>' | \"$LASTCORP_TOOL_BIN\" tool <operation> --request-id <stable-id>."
            };
            let turn_context = json!({
                "execution_role":execution_role,
                "run_id": run_id,
                "deadline_at": format_rfc3339_secs(now_epoch_secs() + spec.wall_time_secs.clamp(15, 600)),
                "wall_time_secs": spec.wall_time_secs, "turns_remaining": launch_state["turns_remaining"],
                "last_outcome": launch_state["last_outcome"], "resume_reason": launch_state["resume_reason"],
                "original_assignment": assignment_identity,
                "work": work, "owner_actions": owner_actions, "project_context":project_context, "action_policy":action_policy,
            });
            let prompt = format!(
                "{}\nOriginal assignment and acceptance (immutable native root goal):\n{}\n\nDelegated assignment for this agent:\n{}\nThe original assignment provides the acceptance baseline. Apply explicit owner amendments from native messages and current policy. Your delegated assignment scopes your work; mutable project context is a working plan. Native policy controls permissions.\nAgent: {}\nProject: {}\nWorkspace: {}\nCheckpoint: {}\nChild results: {}\n{}\nDo not print or inspect run credentials. Keep request IDs stable on retries. Children share your existing scope and turn budget. To await a child, call wait with a working summary and child IDs. If its reply says waiting=true, immediately end this provider turn with a brief final reply; do not poll or perform more work. The runner releases your slot after you exit and resumes you with child results. When resumed, use those results to continue. Do not claim a working outcome from a PR alone. Follow repository/user instructions; tests are retired. Use isolated owned workspaces and existing merge gates. Use only your native role authority; workers may commit and implement while employees orchestrate. Do not alter host automations or primary data. Browser control is not integrated; use authorized knowledge tools for shared Brain context.\n{}",
                role_instructions, original_goal, spec.goal, spec.agent_id, spec.project, spec.workspace, json!({"checkpoint":checkpoint,"inbox":inbox,"turn":turn_context}), json!(child_results), agent_tools::tool_guide_for(execution_role), guides
            );
            let prompt = format!("{prompt}\nThe turn deadline is absolute. External CI/release/owner waits can outlive a turn: save concrete progress and references, call yield with a suitable resume_after_secs, then finish your reply. Do not spend the turn in a watch command. Request owner actions through request_owner; a file is an artifact, not an owner-control channel. On a confirmed timeout you continue as the SAME agent with remaining budget: reconcile real Git/work/PR/action state before acting again, and never blindly repeat an external effect. Before a root finishes, close every unfinished item from the current work snapshot using observed evidence or an explicit disposition. Prose alone does not complete owned work.\n");
            let prompt = format!("{prompt}\nUse native github_* operations for authenticated GitHub actions; employee manage calls and worker shells hold no release credentials. Native policy and source-bound evidence control release eligibility. Owner holds are authoritative state in action_policy, separate from chat feedback. Read the entire relevant inbox using read_inbox pages and explicitly ack_inbox the exact messages you consumed. Use full scoped work/action/context readers when previews are truncated. Authorized Brain operations are knowledge_* tools; publish scoped findings and let children retrieve them. Read current PR comments/reviews before recording an independent review. A passed check, completed assignment, shipped artifact and verified original defect are distinct claims.\n");
            let env = vec![
                (
                    "LASTCORP_CONTROL_SOCKET".into(),
                    self.socket.display().to_string(),
                ),
                ("LASTCORP_RUN_TOKEN".into(), token.clone()),
                ("LASTCORP_RUN_ID".into(), run_id.clone()),
                (
                    "LASTCORP_GIT_DIRS_JSON".into(),
                    serde_json::to_string(
                        &action_policy["policy"]
                            .get("filesystem_git_dirs")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                    )
                    .map_err(|_| {
                        error("policy_paths", "Invalid native Git directory authorization")
                    })?,
                ),
                (
                    "LASTCORP_TOOL_BIN".into(),
                    self.tool_bin.display().to_string(),
                ),
            ];
            self.run_record(
                agent_id,
                &run_id,
                "running",
                "",
                Some((&root_assignment, execution_role)),
            )
            .await?;
            self.turn_outcome(agent_id, &run_id, "running", false, "Provider turn started")
                .await?;
            let result = self
                .supervisor
                .router
                .dispatch_operational(
                    agent_id,
                    execution_role,
                    &prompt,
                    &spec.workspace,
                    &env,
                    receiver,
                    spec.wall_time_secs.clamp(15, 600) * 1000,
                )
                .await;
            self.tokens.lock().await.remove(&token);
            drop(permit);
            let (outcome, confirmed, outcome_summary) = match &result {
                Ok(route) => (
                    route.outcome.as_str(),
                    true,
                    "Native provider exited".to_string(),
                ),
                Err(e) => (
                    e.code.as_str(),
                    e.code != "operational_stop_unconfirmed",
                    e.message.clone(),
                ),
            };
            self.turn_outcome(agent_id, &run_id, outcome, confirmed, &outcome_summary)
                .await?;
            if let Err(refusal) = &result {
                if matches!(
                    refusal.code.as_str(),
                    "operational_provider_unavailable"
                        | "operational_provider_not_started"
                        | "operational_provider_deferred"
                ) {
                    // This router code is emitted only before process launch.
                    // A health change after admission must not spend a turn or
                    // stop descendants that still own useful work.
                    let admission = if refusal.code == "operational_provider_deferred" {
                        OperationalReadiness::Cooldown {
                            wake_at: format_rfc3339_secs(now_epoch_secs() + 30),
                            reason: refusal.message.clone(),
                        }
                    } else {
                        refusal
                            .reason
                            .as_deref()
                            .and_then(|reason| {
                                serde_json::from_str::<OperationalReadiness>(reason).ok()
                            })
                            .filter(|readiness| !matches!(readiness, OperationalReadiness::Ready))
                            .unwrap_or_else(|| OperationalReadiness::Unavailable {
                                reason: refusal.message.clone(),
                            })
                    };
                    if self
                        .park_provider(
                            agent_id,
                            &run_id,
                            &admission,
                            ProviderAttempt::UnstartedReservation,
                        )
                        .await?
                    {
                        continue;
                    }
                    return Ok(());
                }
            }
            if !confirmed {
                return match result {
                    Err(e) => Err(e),
                    Ok(_) => Err(error(
                        "operational_stop_unconfirmed",
                        "Provider exit could not be confirmed",
                    )),
                };
            }
            let wait = reason.lock().await.take();
            let state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if state["stop_requested"].as_bool() == Some(true) || state["status"] == "stopped" {
                self.stop_after_failure(agent_id).await?;
                agent_tools::set_status(
                    &self.supervisor.db,
                    agent_id,
                    "stopped",
                    "Owned execution stopped",
                )
                .await?;
                return Ok(());
            }
            if let Some(
                effect @ (ToolEffect::Wait { .. }
                | ToolEffect::Yield { .. }
                | ToolEffect::OwnerWait { .. }),
            ) = wait
            {
                // `wait` has already committed the checkpoint and fenced further
                // mutations. Continue only after the owned provider process has
                // exited; an unconfirmed stop requires reconciliation instead.
                let summary = match &result {
                    Ok(_) => "Checkpointed wait".to_string(),
                    Err(error) => format!(
                        "Checkpointed wait after native provider exit: {}",
                        error.message
                    ),
                };
                self.run_record(agent_id, &run_id, "waiting", &summary, None)
                    .await?;
                agent_tools::set_status(
                    &self.supervisor.db,
                    agent_id,
                    "waiting",
                    match effect {
                        ToolEffect::Wait { .. } => "Waiting for child results",
                        ToolEffect::Yield { .. } => "Checkpointed external wait",
                        _ => "Waiting for owner response",
                    },
                )
                .await?;
                continue;
            }
            if result.as_ref().is_err_and(|e| {
                matches!(
                    e.code.as_str(),
                    "operational_turn_timeout" | "operational_reply_lost"
                )
            }) {
                self.park_continuation(agent_id, &run_id, "Provider cleanup confirmed; inspect saved work and native effect receipts before continuing without replay", true).await?;
                continue;
            }
            if let Err(failure) = &result {
                if failure.code == "operational_provider_failed" {
                    // A started turn can perform useful work before its provider
                    // fails. Retain its charge and exact outcome, then wait on
                    // the router's captured health observation. Never replay it
                    // on another provider or reload a racy global cooldown.
                    let admission = failure
                        .reason
                        .as_deref()
                        .and_then(|reason| {
                            serde_json::from_str::<OperationalReadiness>(reason).ok()
                        })
                        .filter(|value| !matches!(value, OperationalReadiness::Ready))
                        .unwrap_or_else(|| OperationalReadiness::Unavailable {
                            reason: failure.message.clone(),
                        });
                    if self
                        .park_provider(agent_id, &run_id, &admission, ProviderAttempt::Started)
                        .await?
                    {
                        continue;
                    }
                    return Ok(());
                }
            }
            let route = result?;
            let state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if state.get("status").and_then(Value::as_str) == Some("stopped")
                || state.get("stop_requested").and_then(Value::as_bool) == Some(true)
            {
                self.stop_after_failure(agent_id).await?;
                agent_tools::set_status(
                    &self.supervisor.db,
                    agent_id,
                    "stopped",
                    "Owned provider process stopped",
                )
                .await?;
                self.run_record(agent_id, &run_id, "stopped", "Stopped by owner", None)
                    .await?;
                return Ok(());
            }
            if route.outcome == "cancelled" {
                return Err(error(
                    "run_cancelled",
                    "run was cancelled without a committed wait",
                ));
            }
            let mut end = route.reply.len().min(MAX_REPLY_BYTES);
            while !route.reply.is_char_boundary(end) {
                end -= 1;
            }
            let summary = route.reply[..end].to_string();
            self.run_record(agent_id, &run_id, "completed", &summary, None)
                .await?;
            let children: Vec<String> = state
                .get("children")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let results = self.children(&children).await?;
            if results.iter().any(|c| {
                !matches!(
                    c.get("status").and_then(Value::as_str),
                    Some("completed" | "failed" | "stopped")
                )
            }) {
                self.park_continuation(agent_id, &run_id, &summary, true)
                    .await?;
                continue;
            }
            let work = agent_tools::work_snapshot(&self.supervisor.db, agent_id).await?;
            let owner_actions =
                agent_tools::owner_actions_snapshot(&self.supervisor.db, agent_id).await?;
            if spec.parent_agent.is_none()
                && (work["all_terminal"].as_bool() != Some(true)
                    || owner_actions["pending_count"].as_u64().unwrap_or(0) > 0)
            {
                if execution_role.is_orchestrator() && !management_used.load(Ordering::Acquire) {
                    if self
                        .park_unused_orchestration_tools(agent_id, &run_id)
                        .await?
                    {
                        continue;
                    }
                    return Ok(());
                }
                self.park_continuation(agent_id, &run_id, "The previous reply ended but team work or owner requests remain unresolved; inspect the current snapshot and finish or explicitly disposition them", false).await?;
                continue;
            }
            match agent_tools::set_status(&self.supervisor.db, agent_id, "completed", &summary)
                .await
            {
                Ok(()) => return Ok(()),
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "unfinished_work"
                            | "pending_owner_actions"
                            | "action_delivery_incomplete"
                            | "action_in_flight"
                    ) =>
                {
                    if execution_role.is_orchestrator() && !management_used.load(Ordering::Acquire)
                    {
                        if self
                            .park_unused_orchestration_tools(agent_id, &run_id)
                            .await?
                        {
                            continue;
                        }
                        return Ok(());
                    }
                    self.park_continuation(agent_id, &run_id, &e.message, false)
                        .await?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Provider availability is a durable wait after confirmed process exit.
    /// Only an unstarted reservation is refunded in the waiting transaction.
    async fn park_provider(
        self: &Arc<Self>,
        agent: &str,
        run: &str,
        admission: &OperationalReadiness,
        attempt: ProviderAttempt,
    ) -> Result<bool, LastDbError> {
        self.park_turn(
            agent,
            run,
            admission,
            attempt,
            TurnAttentionKind::ProviderAvailability,
        )
        .await
    }

    async fn park_unused_orchestration_tools(
        self: &Arc<Self>,
        agent: &str,
        run: &str,
    ) -> Result<bool, LastDbError> {
        self.park_turn(
            agent,
            run,
            &OperationalReadiness::Unavailable {
                reason: "Unfinished work, owner requests or delivery remain, but this employee turn made no authenticated scoped management call. Restore or inspect its native management capability before owner resume.".into(),
            },
            ProviderAttempt::Started,
            TurnAttentionKind::OrchestrationToolsUnused,
        )
        .await
    }

    /// Park a confirmed-ended turn without changing provider health. Native
    /// terminal, stop and committed checkpoint state wins every CAS attempt.
    async fn park_turn(
        self: &Arc<Self>,
        agent: &str,
        run: &str,
        admission: &OperationalReadiness,
        attempt: ProviderAttempt,
        attention: TurnAttentionKind,
    ) -> Result<bool, LastDbError> {
        use lastdb_app_client::{Key, Write};
        let refund = matches!(attempt, ProviderAttempt::UnstartedReservation);
        let started = matches!(attempt, ProviderAttempt::Started);
        let (wake, reason) = match admission {
            OperationalReadiness::Cooldown { wake_at, reason } => {
                let wake = parse_rfc3339_secs(wake_at).map(|_| wake_at.clone());
                (wake, reason.as_str())
            }
            OperationalReadiness::Unavailable { reason } => (None, reason.as_str()),
            OperationalReadiness::Ready => {
                return Err(error(
                    "runtime_invalid",
                    "A ready provider cannot be parked",
                ))
            }
        };
        let (attention_code, attention_domain, prefix) = match attention {
            TurnAttentionKind::ProviderAvailability => (
                "operational_provider_unavailable",
                "provider",
                "Provider availability deferred",
            ),
            TurnAttentionKind::OrchestrationToolsUnused => (
                "orchestration_tools_unused",
                "orchestration",
                "Employee orchestration requires attention",
            ),
        };
        let summary: String = format!("{prefix}: {reason}").chars().take(512).collect();
        for _ in 0..4 {
            let rows = self
                .supervisor
                .db
                .read_keys(&[
                    (SCHEMA_AGENT_DOC, agent, Some("runtime")),
                    (SCHEMA_AGENT_STATE, agent, None),
                ])
                .await?;
            let row = rows[0]
                .as_ref()
                .ok_or_else(|| error("agent_missing", "Runtime record is missing"))?;
            let state_row = rows[1]
                .as_ref()
                .ok_or_else(|| error("agent_missing", "Agent state is missing"))?;
            let mut body = agent_tools::body(row)?;
            if body["current_run"].as_str() != Some(run)
                || body["coordinator"]["id"] != self.coordinator["id"]
                || body["process_exit_confirmed"].as_bool() != Some(true)
            {
                return Err(error(
                    "runtime_claim_conflict",
                    "Turn wait no longer owns this confirmed-ended attempt",
                ));
            }
            // A previously admitted tool can finish while the provider exits.
            // Recheck terminal/stop priority inside every conditional-write
            // attempt; a conflict must never reopen completed or stopped work.
            if matches!(
                body["status"].as_str(),
                Some("completed" | "stopped" | "failed")
            ) {
                return Ok(false);
            }
            if body["stop_requested"] == true {
                self.wait_tick(agent, Duration::ZERO).await?;
                return Ok(false);
            }
            if body["budget_returned"] == true {
                return Err(error(
                    "runtime_invalid",
                    "A returned allocation cannot enter a turn wait",
                ));
            }
            if started
                && body["status"] == "waiting"
                && matches!(
                    body["wait_kind"].as_str(),
                    Some("children" | "external" | "owner")
                )
            {
                // The tool can commit before publishing its in-memory effect.
                // Honor that durable checkpoint on the next loop iteration.
                return Ok(true);
            }
            if refund && body["unstarted_turn_refunded_run"].as_str() != Some(run) {
                if body["status"] != "running" || body["budget_returned"].as_bool() != Some(false) {
                    return Err(error(
                        "runtime_invalid",
                        "Only this unstarted running reservation can be refunded",
                    ));
                }
                let capacity = body["turns_granted"]
                    .as_u64()
                    .or_else(|| body["spec"]["max_turns"].as_u64())
                    .ok_or_else(|| error("runtime_invalid", "Turn allocation is missing"))?;
                let remaining = body["turns_remaining"]
                    .as_u64()
                    .and_then(|turns| turns.checked_add(1))
                    .filter(|turns| *turns <= capacity)
                    .ok_or_else(|| {
                        error(
                            "runtime_invalid",
                            "Unused reservation exceeds the granted allocation",
                        )
                    })?;
                let used = body["turns_used"]
                    .as_u64()
                    .and_then(|turns| turns.checked_sub(1))
                    .ok_or_else(|| {
                        error("runtime_invalid", "Unused reservation has no charged turn")
                    })?;
                body["turns_remaining"] = json!(remaining);
                body["turns_used"] = json!(used);
                body["unstarted_turn_refunded_run"] = json!(run);
            }
            body["status"] = json!("waiting");
            body["summary"] = json!(summary);
            body["wait_kind"] = if wake.is_some() {
                json!("provider")
            } else {
                Value::Null
            };
            body["wake_at"] = json!(wake);
            body["wait_children"] = json!([]);
            body["owner_attention"] = if wake.is_none() {
                json!({"code":attention_code,"domain":attention_domain,"message":summary,"run_id":run,"at":now_rfc3339()})
            } else {
                Value::Null
            };
            if started {
                if body["last_outcome"]["run_id"].as_str() != Some(run)
                    || body["last_outcome"]["process_exit_confirmed"] != true
                {
                    return Err(error(
                        "runtime_invalid",
                        "A started turn wait requires its confirmed native outcome",
                    ));
                }
                body["last_outcome"]["provider_started"] = json!(true);
                body["last_outcome"]["unused_turn_refunded"] = json!(false);
                body["last_outcome"]["provider_wake_at"] = json!(wake);
                if matches!(attention, TurnAttentionKind::OrchestrationToolsUnused) {
                    body["last_outcome"]["management_used"] = json!(false);
                }
            } else {
                body["last_outcome"] = json!({"run_id":run,"outcome":"operational_provider_unavailable","provider_started":false,
                    "process_exit_confirmed":true,"unused_turn_refunded":refund,"summary":summary,"at":now_rfc3339()});
            }
            body["updated_at"] = json!(now_rfc3339());
            if !agent_tools::is_managed_agent(&state_row.record) {
                return Err(error(
                    "runtime_invalid",
                    "Turn wait state is not runtime-managed",
                ));
            }
            let mut state = state_row.record.clone();
            state["health_signal"] = json!("waiting");
            state["last_signal_summary"] = json!(summary);
            state["last_heartbeat_at"] = json!(now_rfc3339());
            let writes = vec![
                agent_tools::doc_write(agent, "runtime", &body, agent, Some(row))?,
                Write::replace(
                    SCHEMA_AGENT_STATE,
                    Key::hash(agent),
                    state,
                    &state_row.revision,
                ),
            ];
            match self.supervisor.db.write_list(writes).await {
                Ok(_) => {
                    // A stop committed during admission still belongs to this
                    // coordinator and must be honored before it leaves the task.
                    self.wait_tick(agent, Duration::ZERO).await?;
                    return Ok(wake.is_some());
                }
                Err(e) if e.is_conflict() => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(error(
            "runtime_claim_conflict",
            "Provider admission changed concurrently",
        ))
    }

    async fn update_owned<F>(&self, agent: &str, run: &str, update: F) -> Result<(), LastDbError>
    where
        F: Fn(&mut Value) + Send + Sync,
    {
        for _ in 0..4 {
            let row = self
                .supervisor
                .db
                .read_keys(&[(SCHEMA_AGENT_DOC, agent, Some("runtime"))])
                .await?
                .into_iter()
                .next()
                .flatten()
                .ok_or_else(|| error("agent_missing", "Runtime record is missing"))?;
            let mut body = agent_tools::body(&row)?;
            if body["current_run"].as_str() != Some(run)
                || body["coordinator"]["id"] != self.coordinator["id"]
            {
                return Err(error(
                    "runtime_claim_conflict",
                    "This coordinator no longer owns the run",
                ));
            }
            update(&mut body);
            body["updated_at"] = json!(now_rfc3339());
            let write = agent_tools::doc_write(agent, "runtime", &body, agent, Some(&row))?;
            match self.supervisor.db.write_list(vec![write]).await {
                Ok(_) => return Ok(()),
                Err(e) if e.is_conflict() => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(error(
            "runtime_claim_conflict",
            "Run state changed concurrently",
        ))
    }

    async fn turn_outcome(
        &self,
        agent: &str,
        run: &str,
        outcome: &str,
        confirmed: bool,
        summary: &str,
    ) -> Result<(), LastDbError> {
        let summary: String = summary.chars().take(1000).collect();
        self.update_owned(agent, run, |state| {
            state["process_exit_confirmed"] = json!(confirmed);
            state["last_outcome"] = json!({"run_id":run,"outcome":outcome,"process_exit_confirmed":confirmed,"summary":summary,"at":now_rfc3339()});
        }).await?;
        self.run_record(agent, run, outcome, &summary, None).await
    }

    async fn park_continuation(
        &self,
        agent: &str,
        run: &str,
        summary: &str,
        await_children: bool,
    ) -> Result<(), LastDbError> {
        self.update_owned(agent, run, |state| {
            state["wait_kind"] = if await_children {
                json!("children")
            } else {
                Value::Null
            };
            state["wait_children"] = if await_children {
                state["children"].clone()
            } else {
                json!([])
            };
        })
        .await?;
        agent_tools::set_status(&self.supervisor.db, agent, "waiting", summary).await
    }

    async fn park_for_owner(
        self: &Arc<Self>,
        agent: &str,
        code: &str,
        summary: &str,
    ) -> Result<(), LastDbError> {
        let state = agent_tools::read_runtime(&self.supervisor.db, agent).await?;
        if state["stop_requested"].as_bool() == Some(true) {
            self.stop_after_failure(agent).await?;
            return agent_tools::set_status(
                &self.supervisor.db,
                agent,
                "stopped",
                "Stopped instead of parking an exhausted allocation",
            )
            .await;
        }
        let run = state["current_run"]
            .as_str()
            .ok_or_else(|| error("runtime_invalid", "Parked run is missing"))?;
        self.update_owned(agent, run, |body| {
            body["owner_attention"] =
                json!({"code":code,"message":summary,"run_id":run,"at":now_rfc3339()});
            body["wait_kind"] = Value::Null;
        })
        .await?;
        agent_tools::set_status(&self.supervisor.db, agent, "waiting", summary).await?;
        // A stop may have committed while the park was being saved. Honor it
        // before this task leaves the coordinator's scheduled set.
        let state = agent_tools::read_runtime(&self.supervisor.db, agent).await?;
        if state["stop_requested"].as_bool() == Some(true) {
            self.stop_after_failure(agent).await?;
            agent_tools::set_status(
                &self.supervisor.db,
                agent,
                "stopped",
                "Stopped while parking an exhausted allocation",
            )
            .await?;
        }
        Ok(())
    }

    async fn honor_wait(
        self: &Arc<Self>,
        agent: &str,
        state: &Value,
        child_results: &mut Vec<Value>,
    ) -> Result<(), LastDbError> {
        if state["status"] != "waiting" {
            return Ok(());
        }
        if state["stop_requested"].as_bool() == Some(true) {
            self.stop_after_failure(agent).await?;
            agent_tools::set_status(
                &self.supervisor.db,
                agent,
                "stopped",
                "Stopped while waiting",
            )
            .await?;
            return Err(error("agent_stopped", "Agent stopped while waiting"));
        }
        match state["wait_kind"].as_str() {
            Some("children") => {
                let ids: Vec<String> = state["wait_children"]
                    .as_array()
                    .map(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                *child_results = self.wait_children(agent, &ids).await?;
            }
            Some("external" | "provider") => {
                let wake = state["wake_at"]
                    .as_str()
                    .and_then(parse_rfc3339_secs)
                    .ok_or_else(|| error("wait_invalid", "External wait has no valid wake time"))?;
                while now_epoch_secs() < wake {
                    self.wait_tick(
                        agent,
                        Duration::from_secs(wake.saturating_sub(now_epoch_secs()).clamp(1, 5)),
                    )
                    .await?;
                }
            }
            Some("owner") => {
                let action_id = state["owner_action_id"]
                    .as_str()
                    .ok_or_else(|| error("wait_invalid", "Owner wait has no action identity"))?;
                let slug = format!("runtime-owner-{action_id}");
                let root = state["spec"]["root_agent"]
                    .as_str()
                    .ok_or_else(|| error("runtime_invalid", "Owner wait has no root"))?;
                loop {
                    let row = self
                        .supervisor
                        .db
                        .read_keys(&[(SCHEMA_AGENT_DOC, root, Some(&slug))])
                        .await?
                        .into_iter()
                        .next()
                        .flatten()
                        .ok_or_else(|| error("owner_action_missing", "Owner action is missing"))?;
                    let action = agent_tools::body(&row)?;
                    if action["agent_id"] != agent || action["run_id"] != state["current_run"] {
                        return Err(error(
                            "owner_action_stale",
                            "Owner action no longer belongs to this waiting run",
                        ));
                    }
                    if matches!(action["status"].as_str(), Some("resolved" | "cancelled")) {
                        break;
                    }
                    if action["status"] != "pending" {
                        return Err(error(
                            "owner_action_invalid",
                            "Owner action status is invalid",
                        ));
                    }
                    self.wait_tick(agent, Duration::from_secs(5)).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn wait_tick(self: &Arc<Self>, agent: &str, delay: Duration) -> Result<(), LastDbError> {
        let notified = self.changed.notified();
        let state = agent_tools::read_runtime(&self.supervisor.db, agent).await?;
        if state["stop_requested"].as_bool() == Some(true) {
            self.stop_after_failure(agent).await?;
            agent_tools::set_status(
                &self.supervisor.db,
                agent,
                "stopped",
                "Stopped during a non-provider wait",
            )
            .await?;
            return Err(error("agent_stopped", "Agent stopped while waiting"));
        }
        tokio::select! { _ = notified => {}, _ = tokio::time::sleep(delay) => {} }
        Ok(())
    }

    async fn run_record(
        &self,
        agent: &str,
        run: &str,
        status: &str,
        summary: &str,
        assignment: Option<(&Value, AgentRole)>,
    ) -> Result<(), LastDbError> {
        let slug = format!("runtime-run-{run}");
        let now = now_rfc3339();
        // Retain the identity/digest used by the actual prompt, not its text.
        let assignment_metadata = assignment.map(|(value, _)| {
            json!({
                "root_agent":value["root_agent"],"project":value["project"],
                "workspace":value["workspace"],"content_digest":value["content_digest"],
                "goal_bytes":value["goal"].as_str().map(str::len),
            })
        });
        self.supervisor.db.upsert_with(SCHEMA_AGENT_DOC, agent, Some(&slug), |previous| {
            let mut body = previous.and_then(|r| r.record.get("body_markdown")).and_then(Value::as_str).and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or_else(|| json!({"run_id":run,"agent_id":agent,"started_at":now}));
            body["status"] = json!(status); body["summary"] = json!(summary); body["updated_at"] = json!(now);
            if let Some(assignment) = &assignment_metadata { body["original_assignment"] = assignment.clone(); }
            if let Some((_, role)) = assignment { body["execution_role"] = json!(role); }
            json!({"owner_id":agent,"doc_slug":slug,"title":"Agent runtime turn","doc_kind":"runtime","body_markdown":body.to_string(),"updated_by_agent":agent,"updated_at":now})
        }).await?;
        Ok(())
    }

    async fn claim_run(&self, agent: &str, run: &str) -> Result<(), LastDbError> {
        use lastdb_app_client::{Key, Write};
        // Shared-root children may race on the same ownership fence. Only
        // these no-effect conditional admissions are retried, never a provider.
        for _ in 0..8 {
            let row = self
                .supervisor
                .db
                .read_keys(&[(SCHEMA_AGENT_DOC, agent, Some("runtime"))])
                .await?
                .into_iter()
                .next()
                .flatten()
                .ok_or_else(|| error("agent_missing", "agent runtime record is missing"))?;
            let mut record = row.record;
            let mut body: Value = serde_json::from_str(
                record
                    .get("body_markdown")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
            .map_err(|_| error("runtime_invalid", "agent runtime record is invalid"))?;
            match body.get("status").and_then(Value::as_str) {
            Some("running" | "claiming" | "reconciliation_required") => return Err(error("run_already_active", "an active or interrupted run already owns this agent; inspect its process before recovery")),
            Some("waiting" | "ready") if body["current_run"].is_string() => {
                let owned = self.owned_runs.lock().await.get(agent).cloned();
                if owned.as_deref() != body.get("current_run").and_then(Value::as_str) || owned.is_none() || body["coordinator"]["id"] != self.coordinator["id"] {
                    return Err(error("run_already_active", "another coordinator owns this waiting agent; inspect it before recovery"));
                }
            }
            Some("stopped" | "completed" | "failed") => return Err(error("agent_stopped", "agent is terminal; explicit owner resume is required")),
            Some("ready") if body["current_run"].is_null() => {}
            _ => return Err(error("runtime_invalid", "Agent state cannot be claimed; inspect before recovery")),
        }
            if body.get("stop_requested").and_then(Value::as_bool) == Some(true) {
                return Err(error("agent_stopped", "agent has a pending stop"));
            }
            let spec: AgentSpec = serde_json::from_value(body["spec"].clone())
                .map_err(|_| error("runtime_invalid", "Agent spec is invalid"))?;
            if spec.agent_id != agent {
                return Err(error("runtime_invalid", "Agent spec identity changed"));
            }
            let mut writes =
                crate::agent_intake::workspace_claim(&self.supervisor.db, &spec).await?;
            body["status"] = json!("claiming");
            body["current_run"] = json!(run);
            body["coordinator"] = self.coordinator.clone();
            body["process_exit_confirmed"] = json!(true);
            body["owner_attention"] = Value::Null;
            body["wait_kind"] = Value::Null;
            body["wait_children"] = json!([]);
            body["wake_at"] = Value::Null;
            body["owner_action_id"] = Value::Null;
            record["body_markdown"] = json!(body.to_string());
            record["updated_at"] = json!(now_rfc3339());
            writes.push(Write::replace(
                SCHEMA_AGENT_DOC,
                Key::hash_range(agent, "runtime"),
                record,
                &row.revision,
            ));
            match self.supervisor.db.write_list(writes).await {
                Ok(_) => {}
                Err(e) if e.is_conflict() => continue,
                Err(e) => return Err(e.into()),
            }
            self.owned_runs
                .lock()
                .await
                .insert(agent.to_string(), run.to_string());
            return Ok(());
        }
        Err(error(
            "runtime_claim_conflict",
            "Agent or workspace ownership changed during admission; inspect before retrying",
        ))
    }

    async fn close(&self) {
        for turn in self.tokens.lock().await.values() {
            let _ = turn.cancel.send(true);
        }
        self.tokens.lock().await.clear();
        let _ = tokio::fs::remove_file(&self.socket).await;
        let _ = tokio::fs::remove_dir(&self.directory).await;
    }

    async fn execute_root(self: &Arc<Self>, id: &str) -> Result<Value, LastDbError> {
        self.schedule(id.to_string()).await;
        loop {
            let notified = self.changed.notified();
            if self.scheduled.lock().await.is_empty() {
                break;
            }
            tokio::select! {_ = notified=>{},_ = tokio::time::sleep(Duration::from_secs(2))=>{}}
        }
        let mut state = agent_tools::read_runtime(&self.supervisor.db, id).await?;
        state["work"] = agent_tools::work_snapshot(&self.supervisor.db, id).await?;
        state["owner_actions"] =
            agent_tools::owner_actions_snapshot(&self.supervisor.db, id).await?;
        if state["status"] != "completed" {
            return Err(error("agent_incomplete", format!("Agent {id} is {}; {}. Inspect its durable work and owner actions before recovery", state["status"], state["summary"])));
        }
        Ok(state)
    }
}

pub async fn tool_client(args: &[String]) -> Result<Value, LastDbError> {
    let operation = args.first().ok_or_else(|| {
        error(
            "usage",
            "lastcorp tool <operation> --request-id <id>; JSON arguments on stdin",
        )
    })?;
    if operation == "help" || operation == "--help" {
        return Ok(json!({"guide":agent_tools::tool_guide()}));
    }
    let request_id = flag(args, "--request-id")
        .ok_or_else(|| error("request_id_required", "--request-id is required"))?;
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .take(MAX_WIRE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| error("tool_input", e.to_string()))?;
    if bytes.len() as u64 > MAX_WIRE_BYTES {
        return Err(error("tool_input", "arguments exceed the size limit"));
    }
    let arguments = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes)
            .map_err(|_| error("tool_input", "stdin must contain JSON arguments"))?
    };
    scoped_tool_request(ToolRequest {
        request_id,
        operation: operation.clone(),
        arguments,
    })
    .await
}

/// Both transport adapters use the same authenticated coordinator capability.
/// They cannot choose identity, extend scope, or retry an external effect.
pub(crate) async fn scoped_tool_request(request: ToolRequest) -> Result<Value, LastDbError> {
    let token = std::env::var("LASTCORP_RUN_TOKEN").map_err(|_| {
        error(
            "run_required",
            "management tools require an active scoped agent run",
        )
    })?;
    let socket = std::env::var("LASTCORP_CONTROL_SOCKET").map_err(|_| {
        error(
            "run_required",
            "management tools require an active scoped agent run",
        )
    })?;
    send(&socket, WireRequest { token, request }).await
}

async fn send(socket: &str, wire: WireRequest) -> Result<Value, LastDbError> {
    let operation = async {
        let mut stream = tokio::time::timeout(WIRE_IO_TIMEOUT, UnixStream::connect(socket))
            .await
            .map_err(|_| {
                error(
                    "run_unavailable",
                    "the agent control connection timed out before request admission",
                )
            })?
            .map_err(|_| {
                error(
                    "run_unavailable",
                    "the agent control endpoint is unavailable",
                )
            })?;
        let payload = serde_json::to_vec(&wire).map_err(|e| error("tool_input", e.to_string()))?;
        if payload.len() as u64 > MAX_WIRE_BYTES {
            return Err(error(
                "tool_input",
                "management request exceeds the wire limit",
            ));
        }
        tokio::time::timeout(WIRE_IO_TIMEOUT, async {
            stream.write_all(&payload).await?;
            stream.shutdown().await
        })
            .await
            .map_err(|_| error("tool_wire_timeout", "management request delivery timed out; retry the same request ID to reconcile admission"))?
            .map_err(|_| error("tool_transport", "could not finish the management request"))?;
        let mut bytes = Vec::new();
        (&mut stream)
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| error("tool_transport", "could not read the management result"))?;
        if bytes.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(error(
                "tool_reply_too_large",
                "management response exceeds the wire limit; use its paged native receipt reader",
            ));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| error("tool_reply", "invalid management response"))
    };
    // Native commands have their own execution/cleanup deadlines, including
    // 120-second Git operations and subsequent source-bound readback. This is
    // a caller wait bound, never permission to cancel an admitted server task.
    tokio::time::timeout(TOOL_REPLY_TIMEOUT, operation)
        .await
        .map_err(|_| {
            error(
                "tool_timeout",
                "management reply deadline elapsed; native execution may still finish, inspect/reconcile with the same request ID",
            )
        })?
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn bounded_number(
    args: &[String],
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, LastDbError> {
    let invalid = || {
        error(
            "usage",
            format!("{name} must be an integer in {min}..{max}"),
        )
    };
    let value = flag(args, name)
        .map(|text| text.parse::<u64>().map_err(|_| invalid()))
        .transpose()?
        .unwrap_or(default);
    if !(min..=max).contains(&value) {
        return Err(invalid());
    }
    Ok(value)
}

pub async fn command(supervisor: CompanySupervisor, args: &[String]) -> Result<Value, LastDbError> {
    if std::env::var_os("LASTCORP_RUN_TOKEN").is_some() {
        return Err(error(
            "tool_required",
            "agents must use their scoped management tools",
        ));
    }
    let action = args.first().map(String::as_str).unwrap_or("help");
    if action == "rename" {
        return crate::agent_rename::rename(&supervisor, args).await;
    }
    if action == "rename-repo" {
        return crate::agent_rename::rename_repo(&supervisor, args).await;
    }
    if action == "pause" {
        return crate::agent_owner::owner_pause(&supervisor.db, args).await;
    }
    if action == "message" {
        return crate::agent_owner::owner_message(&supervisor.db, args).await;
    }
    if action == "reconcile" {
        return crate::agent_owner::owner_reconcile(&supervisor.db, args).await;
    }
    if action == "resolve" {
        return crate::agent_owner::owner_resolve(&supervisor.db, args).await;
    }
    if matches!(action, "policy" | "hold" | "clear-hold") {
        let id = flag(args, "--agent").ok_or_else(|| error("usage", "--agent is required"))?;
        let expected = flag(args, "--expected-run").ok_or_else(|| {
            error(
                "usage",
                "--expected-run is required; use none for a ready root",
            )
        })?;
        let request =
            flag(args, "--request-id").ok_or_else(|| error("usage", "--request-id is required"))?;
        return if action == "policy" {
            let path = flag(args, "--file")
                .ok_or_else(|| error("usage", "--file must name a native policy JSON file"))?;
            let bytes = std::fs::read(&path)
                .map_err(|_| error("policy_file", "Cannot read policy file"))?;
            if bytes.len() > 16 * 1024 {
                return Err(error("policy_file", "Policy must fit in 16 KiB"));
            }
            let policy: Value = serde_json::from_slice(&bytes)
                .map_err(|_| error("policy_file", "Policy file must be JSON"))?;
            crate::agent_actions::owner_policy(&supervisor.db, &id, &expected, &request, policy)
                .await
        } else {
            let hold =
                flag(args, "--hold-id").ok_or_else(|| error("usage", "--hold-id is required"))?;
            let reason =
                flag(args, "--reason").ok_or_else(|| error("usage", "--reason is required"))?;
            crate::agent_actions::owner_hold(
                &supervisor.db,
                &id,
                &expected,
                &request,
                &hold,
                &reason,
                action == "clear-hold",
            )
            .await
        };
    }
    if action == "inspect" {
        let id = args
            .get(1)
            .ok_or_else(|| error("usage", "lastcorp agent inspect <agent-id>"))?;
        let mut state = agent_tools::read_runtime(&supervisor.db, id).await?;
        let spec: AgentSpec = serde_json::from_value(state["spec"].clone())
            .map_err(|_| error("runtime_invalid", "Stored agent spec is invalid"))?;
        state["effective_execution_role"] = json!(spec.execution_role());
        state["work"] = agent_tools::work_snapshot(&supervisor.db, id).await?;
        state["owner_actions"] = agent_tools::owner_actions_snapshot(&supervisor.db, id).await?;
        let root = state["spec"]["root_agent"].as_str().unwrap_or(id);
        state["action_policy"] = crate::agent_actions::snapshot(&supervisor.db, root).await?;
        return Ok(state);
    }
    if action == "actions" {
        let id = args
            .get(1)
            .ok_or_else(|| error("usage", "lastcorp agent actions <agent-id>"))?;
        return agent_tools::owner_actions_snapshot(&supervisor.db, id).await;
    }
    if action == "resume" {
        let id = flag(args, "--agent").ok_or_else(|| error("usage", "--agent is required"))?;
        let expected = flag(args, "--expected-run")
            .ok_or_else(|| error("usage", "--expected-run is required"))?;
        let request =
            flag(args, "--request-id").ok_or_else(|| error("usage", "--request-id is required"))?;
        let reason = flag(args, "--reason")
            .ok_or_else(|| error("usage", "--reason must explain observed recovery evidence"))?;
        let additional = flag(args, "--additional-turns")
            .map(|s| {
                s.parse::<u32>()
                    .map_err(|_| error("usage", "--additional-turns must be an integer"))
            })
            .transpose()?
            .unwrap_or(0);
        let spec = agent_tools::read_spec(&supervisor.db, &id).await?;
        let workspace = std::fs::canonicalize(&spec.workspace)
            .map_err(|_| error("workspace_missing", "Stored workspace does not exist"))?;
        if !workspace.is_dir() {
            return Err(error(
                "workspace_invalid",
                "Stored workspace must be a directory",
            ));
        }
        crate::config_env::refuse_install_tree(&workspace, "agent runtime")
            .map_err(|e| error("workspace_invalid", e))?;
        let (runtime, listener) = AgentRuntime::new(
            supervisor,
            true,
            bounded_number(args, "--concurrency", 2, 1, 4)? as usize,
        )
        .await?;
        let listener_task = runtime.listen(listener);
        let result = async {
            let state = crate::agent_owner::prepare_resume(
                &runtime.supervisor.db,
                crate::agent_owner::ResumeRequest {
                    agent_id: &id,
                    expected_run: &expected,
                    request_id: request,
                    reason: &reason,
                    confirmed_stopped: args.iter().any(|s| s == "--confirm-stopped"),
                    new_coordinator: runtime.coordinator.clone(),
                    additional_turns: additional,
                },
            )
            .await?;
            if state["replayed"].as_bool() == Some(true) {
                return Ok(state);
            }
            let old_run = state["current_run"]
                .as_str()
                .ok_or_else(|| error("runtime_invalid", "Resume has no prior run identity"))?;
            runtime
                .owned_runs
                .lock()
                .await
                .insert(id.clone(), old_run.to_string());
            runtime.execute_root(&id).await
        }
        .await;
        listener_task.abort();
        runtime.close().await;
        return result;
    }
    if !matches!(action, "run" | "manage") {
        return Ok(
            json!({"usage":"lastcorp agent run|manage --agent <id> --workspace <isolated-path> [--project <yard/slug>] [--goal <goal>] [--max-turns 6] [--timeout-secs 180]; inspect|actions <id>; message --agent <id> --expected-run <run> --request-id <id> --message <feedback>; resume --agent <id> --expected-run <run> --request-id <id> --reason <evidence> [--confirm-stopped] [--additional-turns 1..12]; pause --agent <root> --expected-run <run> --expected-coordinator <id> --request-id <id> --reason <evidence>; reconcile|resolve: see installed skill"}),
        );
    }
    let id = flag(args, "--agent").ok_or_else(|| {
        error(
            "usage",
            "--agent is required; use a new runtime agent identity",
        )
    })?;
    let workspace = flag(args, "--workspace")
        .ok_or_else(|| error("usage", "--workspace must name an owned isolated workspace"))?;
    let workspace = std::fs::canonicalize(&workspace)
        .map_err(|_| error("workspace_missing", "workspace does not exist"))?;
    if !workspace.is_dir() {
        return Err(error("workspace_invalid", "workspace must be a directory"));
    }
    crate::config_env::refuse_install_tree(&workspace, "agent runtime")
        .map_err(|e| error("workspace_invalid", e))?;
    let spec = AgentSpec {
        agent_id: id.clone(),
        parent_agent: None,
        root_agent: id.clone(),
        project: flag(args, "--project").unwrap_or_else(|| format!("runtime/{id}")),
        goal: flag(args, "--goal")
            .unwrap_or_else(|| "Manage the selected project and report observed results".into()),
        workspace: workspace.display().to_string(),
        max_turns: bounded_number(args, "--max-turns", 6, 1, 64)? as u32,
        wall_time_secs: bounded_number(args, "--timeout-secs", 180, 15, 600)?,
    };
    let (runtime, listener) = AgentRuntime::new(
        supervisor,
        action == "run",
        bounded_number(args, "--concurrency", 2, 1, 4)? as usize,
    )
    .await?;
    let listener_task = runtime.listen(listener);
    let result = async {
        agent_tools::create_agent(&runtime.supervisor.db, &spec).await?;
        if let Some(work_id) = flag(args, "--work") {
            let work_revision = flag(args, "--expected-work-revision").ok_or_else(|| {
                error(
                    "usage",
                    "--expected-work-revision is required for legacy import",
                )
            })?;
            let worker_revision =
                flag(args, "--expected-worker-revision").unwrap_or_else(|| "absent".into());
            let evidence = flag(args, "--legacy-stop-evidence").ok_or_else(|| {
                error(
                    "usage",
                    "--legacy-stop-evidence must identify actual stopped execution/remote state",
                )
            })?;
            agent_tools::adopt_legacy_work(
                &runtime.supervisor.db,
                &id,
                &work_id,
                &work_revision,
                &worker_revision,
                args.iter().any(|v| v == "--confirm-legacy-stopped"),
                &evidence,
            )
            .await?;
        }
        if let Some(path) = flag(args, "--policy-file") {
            let bytes = std::fs::read(path)
                .map_err(|_| error("policy_file", "Cannot read native policy file"))?;
            if bytes.len() > 16 * 1024 {
                return Err(error("policy_file", "Policy must fit in 16 KiB"));
            }
            let policy: Value = serde_json::from_slice(&bytes)
                .map_err(|_| error("policy_file", "Policy file must be JSON"))?;
            crate::agent_actions::owner_policy(
                &runtime.supervisor.db,
                &id,
                "none",
                "initial-policy",
                policy,
            )
            .await?;
        }
        if action == "manage" {
            let state = agent_tools::read_runtime(&runtime.supervisor.db, &id).await?;
            if matches!(
                state.get("status").and_then(Value::as_str),
                Some("running" | "claiming" | "waiting" | "reconciliation_required")
            ) {
                return Err(error(
                    "run_already_active",
                    "operator management cannot impersonate a running agent",
                ));
            }
            let (cancel, _) = watch::channel(false);
            let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            runtime.tokens.lock().await.insert(
                token.clone(),
                ActiveTurn {
                    context: AgentContext {
                        agent_id: id.clone(),
                        run_id: format!("operator-{}", Uuid::new_v4()),
                        root_agent: id.clone(),
                        project: spec.project.clone(),
                        workspace: spec.workspace.clone(),
                        max_turns: spec.max_turns,
                        wall_time_secs: spec.wall_time_secs,
                    },
                    cancel,
                    reason: Arc::new(Mutex::new(None)),
                    management_used: Arc::new(AtomicBool::new(false)),
                    expires: std::time::Instant::now() + Duration::from_secs(600),
                },
            );
            let mut bytes = Vec::new();
            tokio::io::stdin()
                .take(MAX_WIRE_BYTES + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| error("tool_input", e.to_string()))?;
            if bytes.len() as u64 > MAX_WIRE_BYTES {
                return Err(error(
                    "tool_input",
                    "management stream exceeds the size limit",
                ));
            }
            let mut results = Vec::new();
            for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                let request: ToolRequest = serde_json::from_slice(line)
                    .map_err(|_| error("tool_input", "each line must be a JSON ToolRequest"))?;
                let reply = send(
                    &runtime.socket.display().to_string(),
                    WireRequest {
                        token: token.clone(),
                        request,
                    },
                )
                .await?;
                if reply.get("ok").and_then(Value::as_bool) != Some(true) {
                    return Err(error(
                        "tool_refused",
                        reply
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("tool call refused"),
                    ));
                }
                results.push(reply);
            }
            Ok(json!({"agent_id":id,"execution":"management_only","results":results}))
        } else {
            runtime.execute_root(&id).await
        }
    }
    .await;
    listener_task.abort();
    runtime.close().await;
    result
}
