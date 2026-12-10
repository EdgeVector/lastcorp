//! Opt-in, tool-enabled agent sessions. The native provider owns its tool loop;
//! this module owns scoped management calls, child processes and durable waits.
use crate::agent_tools::{self, AgentContext, AgentSpec, ToolEffect, ToolRequest};
use crate::company::CompanySupervisor;
use crate::lastdb::LastDbError;
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_COMM_MESSAGE};
use crate::time_util::now_rfc3339;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Mutex, Notify, Semaphore};
use uuid::Uuid;

const MAX_WIRE_BYTES: u64 = 48 * 1024;
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;
const MAX_REPLY_BYTES: usize = 8 * 1024;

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
    expires: std::time::Instant,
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
}

impl AgentRuntime {
    async fn new(
        supervisor: CompanySupervisor,
        execute_children: bool,
        concurrency: usize,
    ) -> Result<(Arc<Self>, UnixListener), LastDbError> {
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
        let tool_bin =
            std::env::current_exe().map_err(|e| error("runtime_executable", e.to_string()))?;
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
            }),
            listener,
        ))
    }

    fn listen(self: &Arc<Self>, listener: UnixListener) -> tokio::task::JoinHandle<()> {
        let runtime = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let runtime = runtime.clone();
                tokio::spawn(async move {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(30), runtime.handle(stream)).await;
                });
            }
        })
    }

    async fn handle(self: &Arc<Self>, mut stream: UnixStream) -> Result<(), LastDbError> {
        let mut bytes = Vec::new();
        (&mut stream)
            .take(MAX_WIRE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| error("tool_transport", e.to_string()))?;
        let response = if bytes.len() as u64 > MAX_WIRE_BYTES {
            json!({"ok":false,"error":"tool request exceeds the size limit"})
        } else {
            match serde_json::from_slice::<WireRequest>(&bytes) {
                Ok(request) => self.dispatch(request).await,
                Err(_) => json!({"ok":false,"error":"invalid tool request"}),
            }
        };
        let encoded =
            serde_json::to_vec(&response).map_err(|e| error("tool_reply", e.to_string()))?;
        stream
            .write_all(&encoded)
            .await
            .map_err(|e| error("tool_transport", e.to_string()))?;
        stream
            .shutdown()
            .await
            .map_err(|e| error("tool_transport", e.to_string()))?;
        Ok(())
    }

    async fn dispatch(self: &Arc<Self>, wire: WireRequest) -> Value {
        let turn = self.tokens.lock().await.get(&wire.token).cloned();
        let Some(turn) = turn else {
            return json!({"ok":false,"error":"run capability is missing, expired, or revoked"});
        };
        if std::time::Instant::now() >= turn.expires {
            self.tokens.lock().await.remove(&wire.token);
            return json!({"ok":false,"error":"run capability has expired"});
        }
        match agent_tools::execute(&self.supervisor.db, &turn.context, wire.request).await {
            Ok(reply) => {
                if let Some(effect) = reply.effect {
                    match &effect {
                        ToolEffect::Spawn { agent_id } if self.execute_children => {
                            self.schedule(agent_id.clone()).await
                        }
                        ToolEffect::Wait { .. } => {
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
        let mut ids = agent_tools::descendant_ids(&self.supervisor.db, agent_id).await?;
        ids.push(agent_id.to_string());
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
        if !self
            .scheduled
            .lock()
            .await
            .iter()
            .any(|id| ids.contains(id))
        {
            agent_tools::stop_tree(&self.supervisor.db, agent_id).await?;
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
                    if e.code == "operational_stop_unconfirmed" {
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
        &self,
        agent_id: &str,
        ids: &[String],
    ) -> Result<Vec<Value>, LastDbError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
        loop {
            let notified = self.changed.notified();
            let own = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if own.get("status").and_then(Value::as_str) == Some("stopped")
                || own.get("stop_requested").and_then(Value::as_bool) == Some(true)
            {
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
            if children.iter().all(|c| {
                matches!(
                    c.get("status").and_then(Value::as_str),
                    Some("completed" | "failed" | "stopped")
                )
            }) {
                return Ok(children);
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! { _ = notified => {}, _ = tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + Duration::from_secs(5))) => {} }
        }
        Err(error(
            "wait_timeout",
            "children did not finish within the bounded wait; inspect and resume explicitly",
        ))
    }

    async fn run_agent(self: &Arc<Self>, agent_id: &str) -> Result<(), LastDbError> {
        let spec = agent_tools::read_spec(&self.supervisor.db, agent_id).await?;
        let mut child_results = Vec::<Value>::new();
        for _ in 0..spec.max_turns.clamp(1, 12) {
            let state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if matches!(
                state.get("status").and_then(Value::as_str),
                Some("completed" | "stopped")
            ) {
                return Ok(());
            }
            let permit = self
                .slots
                .acquire()
                .await
                .map_err(|_| error("runtime_stopped", "runtime is stopping"))?;
            let run_id = Uuid::new_v4().to_string();
            if let Err(e) = self.claim_run(agent_id, &run_id).await {
                if e.code == "agent_stopped" {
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
            let (cancel, receiver) = watch::channel(false);
            let reason = Arc::new(Mutex::new(None));
            self.tokens.lock().await.insert(
                token.clone(),
                ActiveTurn {
                    context,
                    cancel: cancel.clone(),
                    reason: reason.clone(),
                    expires: std::time::Instant::now()
                        + Duration::from_secs(spec.wall_time_secs + 60),
                },
            );
            // A stop committed before capability insertion cannot be missed;
            // a later stop sees this capability and cancels its owned process.
            let launch_state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if launch_state.get("stop_requested").and_then(Value::as_bool) == Some(true) {
                let _ = cancel.send(true);
            }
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
            let inbox = self
                .supervisor
                .db
                .read_range_page(SCHEMA_COMM_MESSAGE, agent_id, None, None, None, 16)
                .await?;
            let inbox: Vec<Value> = inbox.records.into_iter().map(|r| r.record).collect();
            let guides = crate::app_skills::context(&spec.goal).await;
            let prompt = format!(
                "You are a working LastCorp agent. Act on your assignment using shell/files and the management tools.\nAssignment: {}\nAgent: {}\nProject: {}\nWorkspace: {}\nCheckpoint: {}\nChild results: {}\n{}\nUse the executable in LASTCORP_TOOL_BIN, never another installed version: printf '%s' '<JSON arguments>' | \"$LASTCORP_TOOL_BIN\" tool <operation> --request-id <stable-id>. Do not print or inspect run credentials. Keep request IDs stable on retries. Children share your existing scope and turn budget. To await a child, call wait with a working summary and child IDs. If its reply says waiting=true, immediately end this provider turn with a brief final reply; do not poll or perform more work. The runner releases your slot after you exit and resumes you with child results. When resumed, use those results to continue. Do not claim a working outcome from a PR alone. Follow repository/user instructions; tests are retired. Use isolated owned workspaces and existing merge gates. You may commit, open PRs, and manage your assignment when authorized. Do not alter host automations or primary data. Browser and shared knowledge execution are not advertised in this first runtime.\n{}",
                spec.goal, spec.agent_id, spec.project, spec.workspace, json!({"checkpoint":checkpoint,"inbox":inbox}), json!(child_results), agent_tools::tool_guide(), guides
            );
            let env = vec![
                (
                    "LASTCORP_CONTROL_SOCKET".into(),
                    self.socket.display().to_string(),
                ),
                ("LASTCORP_RUN_TOKEN".into(), token.clone()),
                ("LASTCORP_RUN_ID".into(), run_id.clone()),
                (
                    "LASTCORP_TOOL_BIN".into(),
                    self.tool_bin.display().to_string(),
                ),
            ];
            self.run_record(agent_id, &run_id, "running", "").await?;
            let result = self
                .supervisor
                .router
                .dispatch_operational(
                    agent_id,
                    &prompt,
                    &spec.workspace,
                    &env,
                    receiver,
                    spec.wall_time_secs.clamp(15, 600) * 1000,
                )
                .await;
            self.tokens.lock().await.remove(&token);
            drop(permit);
            let wait = reason.lock().await.take();
            if let Some(ToolEffect::Wait { children }) = wait {
                if let Err(error) = &result {
                    if error.code == "operational_stop_unconfirmed" {
                        return Err(error.clone());
                    }
                }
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
                self.run_record(agent_id, &run_id, "waiting", &summary)
                    .await?;
                agent_tools::set_status(
                    &self.supervisor.db,
                    agent_id,
                    "waiting",
                    "Waiting for child results",
                )
                .await?;
                child_results = self.wait_children(agent_id, &children).await?;
                continue;
            }
            // A turn deadline is a confirmed process stop, not a terminal agent
            // result. Preserve the completed turn record and use the next
            // allocated turn to continue from the durable workspace/checkpoint.
            // This lets a lead yield through an external CI wait without treating
            // an otherwise healthy, still-budgeted delivery as a failed agent.
            if matches!(&result, Err(error) if error.code == "operational_turn_timeout") {
                let state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
                if state.get("status").and_then(Value::as_str) == Some("stopped")
                    || state.get("stop_requested").and_then(Value::as_bool) == Some(true)
                {
                    agent_tools::set_status(
                        &self.supervisor.db,
                        agent_id,
                        "stopped",
                        "Owned provider process stopped at its turn deadline",
                    )
                    .await?;
                    self.run_record(agent_id, &run_id, "stopped", "Stopped by owner")
                        .await?;
                    return Ok(());
                }
                self.run_record(
                    agent_id,
                    &run_id,
                    "timed_out",
                    "Provider turn reached its deadline; continuing with remaining turn budget",
                )
                .await?;
                agent_tools::set_status(
                    &self.supervisor.db,
                    agent_id,
                    "ready",
                    "Provider turn reached its deadline; continuing with remaining turn budget",
                )
                .await?;
                continue;
            }
            let route = result?;
            let state = agent_tools::read_runtime(&self.supervisor.db, agent_id).await?;
            if state.get("status").and_then(Value::as_str) == Some("stopped")
                || state.get("stop_requested").and_then(Value::as_bool) == Some(true)
            {
                agent_tools::set_status(
                    &self.supervisor.db,
                    agent_id,
                    "stopped",
                    "Owned provider process stopped",
                )
                .await?;
                self.run_record(agent_id, &run_id, "stopped", "Stopped by owner")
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
            self.run_record(agent_id, &run_id, "completed", &summary)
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
                agent_tools::set_status(&self.supervisor.db, agent_id, "waiting", &summary).await?;
                child_results = self.wait_children(agent_id, &children).await?;
                continue;
            }
            agent_tools::set_status(&self.supervisor.db, agent_id, "completed", &summary).await?;
            return Ok(());
        }
        Err(error(
            "turn_budget_exhausted",
            "agent reached its turn limit; inspect unfinished work before resuming",
        ))
    }

    async fn run_record(
        &self,
        agent: &str,
        run: &str,
        status: &str,
        summary: &str,
    ) -> Result<(), LastDbError> {
        let slug = format!("runtime-run-{run}");
        let now = now_rfc3339();
        self.supervisor.db.upsert_with(SCHEMA_AGENT_DOC, agent, Some(&slug), |previous| {
            let mut body = previous.and_then(|r| r.record.get("body_markdown")).and_then(Value::as_str).and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or_else(|| json!({"run_id":run,"agent_id":agent,"started_at":now}));
            body["status"] = json!(status); body["summary"] = json!(summary); body["updated_at"] = json!(now);
            json!({"owner_id":agent,"doc_slug":slug,"title":"Agent runtime turn","doc_kind":"runtime","body_markdown":body.to_string(),"updated_by_agent":agent,"updated_at":now})
        }).await?;
        Ok(())
    }

    async fn claim_run(&self, agent: &str, run: &str) -> Result<(), LastDbError> {
        use lastdb_app_client::{Key, Write};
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
            Some("waiting") => {
                let owned = self.owned_runs.lock().await.get(agent).cloned();
                if owned.as_deref() != body.get("current_run").and_then(Value::as_str) || owned.is_none() {
                    return Err(error("run_already_active", "another coordinator owns this waiting agent; inspect it before recovery"));
                }
            }
            Some("stopped" | "completed") => return Err(error("agent_stopped", "agent is terminal")),
            _ => {}
        }
        if body.get("stop_requested").and_then(Value::as_bool) == Some(true) {
            return Err(error("agent_stopped", "agent has a pending stop"));
        }
        body["status"] = json!("claiming");
        body["current_run"] = json!(run);
        record["body_markdown"] = json!(body.to_string());
        record["updated_at"] = json!(now_rfc3339());
        self.supervisor
            .db
            .write_list(vec![Write::replace(
                SCHEMA_AGENT_DOC,
                Key::hash_range(agent, "runtime"),
                record,
                &row.revision,
            )])
            .await
            .map_err(|e| {
                if e.is_conflict() {
                    error("runtime_claim_conflict", "another caller claimed the agent")
                } else {
                    e.into()
                }
            })?;
        self.owned_runs
            .lock()
            .await
            .insert(agent.to_string(), run.to_string());
        Ok(())
    }

    async fn close(&self) {
        for turn in self.tokens.lock().await.values() {
            let _ = turn.cancel.send(true);
        }
        self.tokens.lock().await.clear();
        let _ = tokio::fs::remove_file(&self.socket).await;
        let _ = tokio::fs::remove_dir(&self.directory).await;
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
    send(
        &socket,
        WireRequest {
            token,
            request: ToolRequest {
                request_id,
                operation: operation.clone(),
                arguments,
            },
        },
    )
    .await
}

async fn send(socket: &str, wire: WireRequest) -> Result<Value, LastDbError> {
    let operation = async {
        let mut stream = UnixStream::connect(socket).await.map_err(|_| {
            error(
                "run_unavailable",
                "the agent control endpoint is unavailable",
            )
        })?;
        let payload = serde_json::to_vec(&wire).map_err(|e| error("tool_input", e.to_string()))?;
        stream
            .write_all(&payload)
            .await
            .map_err(|_| error("tool_transport", "could not send the management request"))?;
        stream
            .shutdown()
            .await
            .map_err(|_| error("tool_transport", "could not finish the management request"))?;
        let mut bytes = Vec::new();
        (&mut stream)
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| error("tool_transport", "could not read the management result"))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| error("tool_reply", "invalid management response"))
    };
    tokio::time::timeout(Duration::from_secs(30), operation)
        .await
        .map_err(|_| {
            error(
                "tool_timeout",
                "management call timed out; retry with the same request ID",
            )
        })?
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

pub async fn command(supervisor: CompanySupervisor, args: &[String]) -> Result<Value, LastDbError> {
    if std::env::var_os("LASTCORP_RUN_TOKEN").is_some() {
        return Err(error(
            "tool_required",
            "agents must use their scoped management tools",
        ));
    }
    let action = args.first().map(String::as_str).unwrap_or("help");
    if action == "inspect" {
        let id = args
            .get(1)
            .ok_or_else(|| error("usage", "lastcorp agent inspect <agent-id>"))?;
        return agent_tools::read_runtime(&supervisor.db, id).await;
    }
    if !matches!(action, "run" | "manage") {
        return Ok(
            json!({"usage":"lastcorp agent run|manage --agent <id> --workspace <isolated-path> [--project <yard/slug>] [--goal <goal>] [--max-turns 6] [--timeout-secs 180]"}),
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
        project: flag(args, "--project").unwrap_or_default(),
        goal: flag(args, "--goal")
            .unwrap_or_else(|| "Manage the selected project and report observed results".into()),
        workspace: workspace.display().to_string(),
        max_turns: flag(args, "--max-turns")
            .and_then(|s| s.parse().ok())
            .unwrap_or(6)
            .clamp(1, 12),
        wall_time_secs: flag(args, "--timeout-secs")
            .and_then(|s| s.parse().ok())
            .unwrap_or(180)
            .clamp(15, 600),
    };
    let (runtime, listener) = AgentRuntime::new(
        supervisor,
        action == "run",
        flag(args, "--concurrency")
            .and_then(|s| s.parse().ok())
            .unwrap_or(2),
    )
    .await?;
    let listener_task = runtime.listen(listener);
    let result = async {
        agent_tools::create_agent(&runtime.supervisor.db, &spec).await?;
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
            runtime.schedule(id.clone()).await;
            loop {
                let notified = runtime.changed.notified();
                if runtime.scheduled.lock().await.is_empty() {
                    break;
                }
                tokio::select! {_ = notified=>{},_ = tokio::time::sleep(Duration::from_secs(2))=>{}}
            }
            let state = agent_tools::read_runtime(&runtime.supervisor.db, &id).await?;
            if state.get("status").and_then(Value::as_str) != Some("completed") {
                return Err(error(
                    "agent_incomplete",
                    state
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("agent did not complete; inspect its runtime record"),
                ));
            }
            Ok(state)
        }
    }
    .await;
    listener_task.abort();
    runtime.close().await;
    result
}

pub async fn run_project(
    supervisor: CompanySupervisor,
    key: &str,
    goal: &str,
    workspace: &Path,
    agent_id: &str,
) -> Result<Value, LastDbError> {
    command(
        supervisor,
        &[
            "run".into(),
            "--agent".into(),
            agent_id.into(),
            "--workspace".into(),
            workspace.display().to_string(),
            "--project".into(),
            key.into(),
            "--goal".into(),
            goal.into(),
        ],
    )
    .await
}
