use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::probes::{
    metrics_summary_json, probe_failure_review_scopes, probe_github_prs, probe_github_prs_batched,
    probe_lastdb_apps, probe_lastdb_node, probe_papercuts, probe_project_register, RepoPrItem,
};
use crate::router::AgentRouter;
use crate::schemas::*;
use crate::time_util::{
    format_rfc3339_millis, inv_ts_range_key, now_epoch_ms, now_epoch_secs, now_rfc3339,
    parse_rfc3339_secs, today_ymd,
};
use crate::worker::WorkerCoordinator;
use lastdb_app_client::{Key, Write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock};
use uuid::Uuid;

const COO_DIGEST_COOLDOWN: Duration = Duration::from_secs(30 * 60);

fn coo_digest_cooldown_state() -> &'static Mutex<Option<(Instant, String)>> {
    static STATE: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

fn digest_content_fingerprint(record: &Value) -> String {
    let digest_date = record
        .get("digest_date")
        .and_then(Value::as_str)
        .unwrap_or("");
    let overall_health = record
        .get("overall_health")
        .and_then(Value::as_str)
        .unwrap_or("");
    let headline = record.get("headline").and_then(Value::as_str).unwrap_or("");
    let body = record
        .get("body_markdown")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stable_body = body
        .find("## 2. Open Pull Requests by Repository")
        .map(|idx| &body[idx..])
        .unwrap_or(body);
    let waiting = record
        .get("waiting_on_founder_json")
        .and_then(Value::as_str)
        .unwrap_or("[]");
    format!(
        "{}|{}|{}|{}|{}",
        digest_date, overall_health, headline, waiting, stable_body
    )
}

fn coo_digest_in_cooldown(today: &str, existing_record: Option<&Value>) -> bool {
    if let Ok(guard) = coo_digest_cooldown_state().lock() {
        if let Some((last_compiled_at, ref fp)) = *guard {
            let same_utc_day = fp.split('|').next() == Some(today);
            if same_utc_day && last_compiled_at.elapsed() < COO_DIGEST_COOLDOWN {
                return true;
            }
        }
    }
    if let Some(rec) = existing_record {
        if let Some(compiled_secs) = rec
            .get("compiled_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_secs)
        {
            let now_secs = now_epoch_ms() / 1000;
            if now_secs >= compiled_secs && now_secs - compiled_secs < COO_DIGEST_COOLDOWN.as_secs()
            {
                let age = Duration::from_secs(now_secs - compiled_secs);
                let seeded_at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
                let fp = digest_content_fingerprint(rec);
                if let Ok(mut guard) = coo_digest_cooldown_state().lock() {
                    *guard = Some((seeded_at, fp));
                }
                return true;
            }
        }
    }
    false
}

#[derive(Clone)]
pub struct AgentControl {
    pub notify: Arc<Notify>,
    pub paused: Arc<AtomicBool>,
    pub stopped: Arc<AtomicBool>,
}

pub type ActiveChatMap =
    Arc<tokio::sync::Mutex<HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>>>;

#[derive(Clone)]
pub struct CompanySupervisor {
    pub db: LastDbClient,
    pub router: AgentRouter,
    pub workers: WorkerCoordinator,
    pub agents: Arc<RwLock<HashMap<String, AgentControl>>>,
    pub active_chats: ActiveChatMap,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HireSpec {
    pub agent_id: String,
    pub title: String,
    pub tier: String,
    pub manager_id: String,
    pub domain: String,
    pub owned_repos: Vec<String>,
    pub capabilities: Vec<String>,
    pub peers: Vec<String>,
    pub mission: String,
    pub cadence_seconds: u64,
    pub runbook_markdown: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewWorkRequest {
    pub title: String,
    pub work_kind: String,
    pub domain: String,
    pub summary: String,
    pub validation_signal: String,
    pub requested_by: String,
    pub owner_agent: Option<String>,
    #[serde(default = "default_true")]
    pub auto_execute: bool,
}

pub(crate) fn comm_message(
    inbox_id: &str,
    thread_id: &str,
    sender_id: &str,
    recipient_id: &str,
    msg_kind: &str,
    subject: &str,
    body: &str,
    msg_status: &str,
    related_work_id: &str,
) -> (String, String, Value) {
    let epoch_ms = now_epoch_ms();
    let short_id = Uuid::new_v4().to_string()[..8].to_string();
    let msg_id = format!("msg-{}-{}", epoch_ms, short_id);
    let range_key = inv_ts_range_key(epoch_ms, &short_id);
    let now = now_rfc3339();

    let record = json!({
        "msg_id": msg_id,
        "thread_id": thread_id,
        "inbox_id": inbox_id,
        "sender_id": sender_id,
        "recipient_id": recipient_id,
        "msg_kind": msg_kind,
        "subject": subject,
        "body": body,
        "msg_status": msg_status,
        "related_work_id": related_work_id,
        "created_at": now,
        "sent_at": format_rfc3339_millis(epoch_ms),
    });
    (msg_id, range_key, record)
}

impl CompanySupervisor {
    pub fn new(db: LastDbClient) -> Self {
        let router = AgentRouter::new(db.clone());
        let workers = WorkerCoordinator::new();
        Self {
            db,
            router,
            workers,
            agents: Arc::new(RwLock::new(HashMap::new())),
            active_chats: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Managed agents belong to the common runner, including while their legacy
    /// registry row is paused. Legacy entry points must not start a second owner.
    pub(crate) async fn is_managed_agent(&self, agent_id: &str) -> Result<bool, LastDbError> {
        let records = self
            .db
            .read_keys(&[
                (SCHEMA_AGENT_STATE, agent_id, None),
                (SCHEMA_AGENT_REGISTRY, agent_id, None),
            ])
            .await?;
        Ok(records
            .iter()
            .flatten()
            .any(|row| crate::agent_tools::is_managed_agent(&row.record)))
    }

    async fn begin_chat_turn(&self, agent_id: &str) -> (u64, tokio::sync::watch::Receiver<bool>) {
        let mut guard = self.active_chats.lock().await;
        let next_gen = if let Some((prev_gen, prev_tx)) = guard.remove(agent_id) {
            let _ = prev_tx.send(true);
            prev_gen.wrapping_add(1).max(1)
        } else {
            1
        };
        let (tx, rx) = tokio::sync::watch::channel(false);
        guard.insert(agent_id.to_string(), (next_gen, tx));
        (next_gen, rx)
    }

    async fn finish_chat_turn(&self, agent_id: &str, turn_gen: u64) {
        let mut guard = self.active_chats.lock().await;
        if guard.get(agent_id).is_some_and(|(g, _)| *g == turn_gen) {
            guard.remove(agent_id);
        }
    }

    /// Immediately cancels any in-flight Founder chat turn for `agent_id`, dropping its LLM
    /// subprocess (`kill_on_drop`) and suppressing any stale reply write.
    pub async fn cancel_agent_chat(&self, agent_id: &str) -> bool {
        let mut guard = self.active_chats.lock().await;
        if let Some((_, tx)) = guard.remove(agent_id) {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }

    /// Read one Guardian's active WorkItems from the owner-open index. This
    /// does not retain a copy: LastDB remains the only cache for WorkItems.
    pub async fn active_work_for_guardian(
        &self,
        guardian_id: &str,
    ) -> Result<Vec<StoredRecord>, LastDbError> {
        crate::work_index::owner_open_items(&self.db, guardian_id).await
    }

    pub async fn bootstrap(&self) -> Result<(), LastDbError> {
        self.seed_company_config().await?;
        crate::autonomy::ensure_autonomy_state(&self.db).await?;
        self.router.bootstrap().await?;
        self.seed_global_contracts().await?;
        self.seed_initial_roster().await?;
        Ok(())
    }

    async fn seed_company_config(&self) -> Result<(), LastDbError> {
        let now = now_rfc3339();
        self.db
            .upsert_with(SCHEMA_COMPANY_CONFIG, "settings", None, |existing| {
                if let Some(cur) = existing {
                    return cur.record.clone();
                }
                json!({
                    "config_key": "settings",
                    "credit_mode": "lean",
                    "active_provider": "deterministic-local",
                    "model_chain_json": "[\"gemini\",\"claude\",\"codex\",\"deterministic-local\"]",
                    "auto_hire_guardians": "false",
                    "updated_at": now,
                })
            })
            .await?;
        Ok(())
    }

    async fn seed_global_contracts(&self) -> Result<(), LastDbError> {
        let contracts = [
            (
                "contract-app-api-v1",
                "LastDB App API v1 Data Access Contract",
                "## Scope\nApplies to every app and agent reading or writing LastDB.\n\n## Rules\n1. All record access uses `POST /v1/read` and `POST /v1/write` (plus `/v1/x/changes` and `/v1/x/databases`).\n2. Retired `/api/query`, `/api/list`, file-byte upload, `GET /api/changes`, and `/v1/x/alternate-keys` paths are forbidden.\n3. Alternate keys must mark declared schema fields (`field_keys` with `alternate_key` or `sorted`); LastDB computes the entries from record fields. Named `record_keys.alternates` and app-sent `alternates` on `/v1/write` are retired (`NAMED_KEYS_REMOVED`).\n4. Collect keys first (`keys_only` or `range`) and batch up to 64 reads per request; never loop single-record HTTP calls.\n5. Every write is conditional (`create`, `replace` with `revision`, `delete` with `revision`). Resolve `409 conflict` by reading the current revision.\n6. Inside `lastcorp`, keep no copy of LastDB records and memoize no LastDB reads: LastDB's warm set is the only cache. Read by key or by range in batches (`read_keys`, `read_range_pages`), never re-read a whole schema per request, poll or loop iteration when a key or range read would do, never read one record per call in a loop, and never poll LastDB per browser tab (the dashboard uses `/api/changes` page versions). WorkItems: read them only through `crate::work_index` (`open_items`, `owner_open_items` for one owner, `done_items` with a limit, newest first; `all_items` only for a page that lists every item) or by key, and WorkerRuns by key with `work_index::worker_runs_for` for the items you hold; never read the whole WorkItem or WorkerRun schema. Stage 4 rejects a change that breaks this rule.",
            ),
            (
                "contract-proof-by-signal",
                "No Tests — Proof by Live Operational Signal",
                "## Scope\nWorkspace-wide standing rule (`decision-2026-10-09-retire-all-tests-and-test-coverage`).\n\n## Rules\n1. Do not write, restore, run, or require unit/integration test suites or coverage gates.\n2. Every proposed feature or repair must specify a concrete `validation_signal`: a live command, HTTP/socket response, CI build/lint artifact, or verified UI state.\n3. Proposals lacking a `validation_signal` or introducing test suites are automatically rejected by the CTO before execution.",
            ),
            (
                "contract-ci-and-evidence",
                "CI Builds & Externalized Evidence Policy",
                "## Scope\nTracked repositories and workspace checkouts.\n\n## Rules\n1. For the core LastDB database engine repository (`lastdb`), builds and benchmarks run in GitHub Actions CI only — never run local `cargo build`, `cargo check`, or benchmarks on the owner machine. Other standalone crates run fast local `cargo check`.\n2. Do not commit raw logs, request/reply dumps, or generated receipts to Git; keep raw output in CI artifacts or `$XDG_STATE_HOME/lastcorp/artifacts/`.",
            ),
            (
                "contract-ownership-and-sharing",
                "LastDB Ownership Boundary & Paused Subsystems",
                "## Scope\nLastDB, Cloud Relay, Whole-Database Sharing, and Owner Node Posture.\n\n## Rules\n1. LastDB owns data semantics and backup retention correctness; the cloud relay stays data-agnostic.\n2. Preserve signed-history whole-database sharing invariants.\n3. Inactive apps remain untouched unless the Founder explicitly re-enables them.",
            ),
        ];

        for (slug, title, body) in contracts {
            let now = now_rfc3339();
            self.db
                .upsert_with(SCHEMA_AGENT_DOC, "GLOBAL", Some(slug), |existing| {
                    if let Some(cur) = existing {
                        let author = cur
                            .record
                            .get("updated_by_agent")
                            .and_then(|v| v.as_str())
                            .unwrap_or("CTO");
                        if author != "CTO" {
                            return cur.record.clone();
                        }
                    }
                    json!({
                        "owner_id": "GLOBAL",
                        "doc_slug": slug,
                        "title": title,
                        "doc_kind": "contract",
                        "body_markdown": body,
                        "updated_by_agent": "CTO",
                        "updated_at": now,
                    })
                })
                .await?;
        }
        Ok(())
    }

    async fn seed_initial_roster(&self) -> Result<(), LastDbError> {
        let seeds = vec![
            HireSpec {
                agent_id: "CEO".to_string(),
                title: "Chief Executive Officer".to_string(),
                tier: "executive".to_string(),
                manager_id: "FOUNDER".to_string(),
                domain: "company-strategy".to_string(),
                owned_repos: vec![],
                capabilities: vec![
                    "intent_decomposition".to_string(),
                    "guardian_hiring".to_string(),
                    "cross_domain_routing".to_string(),
                ],
                peers: vec![
                    "CTO".to_string(),
                    "COO".to_string(),
                    "LastDBGuardian".to_string(),
                    "AppEcosystemGuardian".to_string(),
                ],
                mission: "Drive Founder intents to verified delivery, staff domains with dedicated Teammates, and escalate only true human-gated calls.".to_string(),
                cadence_seconds: 45,
                runbook_markdown: "## CEO Operating Loop\n1. Drain Founder & Teammate inbox messages.\n2. Route proposed `WorkItem`s to accountable Teammates and submit to `CTO` for contract verification.\n3. Coordinate cross-domain priorities and surface concise status updates.".to_string(),
            },
            HireSpec {
                agent_id: "CTO".to_string(),
                title: "Chief Technology Officer".to_string(),
                tier: "executive".to_string(),
                manager_id: "CEO".to_string(),
                domain: "architecture-contracts".to_string(),
                owned_repos: vec![],
                capabilities: vec![
                    "contract_verification".to_string(),
                    "api_surface_audit".to_string(),
                    "drift_detection".to_string(),
                ],
                peers: vec![
                    "CEO".to_string(),
                    "COO".to_string(),
                    "LastDBGuardian".to_string(),
                ],
                mission: "Guard architectural simplicity, enforce `GLOBAL` contracts (App API v1, Proof-by-Signal, externalized evidence) before execution, and audit live node telemetry for retired-route drift.".to_string(),
                cadence_seconds: 40,
                runbook_markdown: "## CTO Operating Loop\n1. Inspect all `WorkItem`s in `cto_review` against `GLOBAL` contracts.\n2. Reject any proposal that adds test suites, omits a live `validation_signal`, or calls retired `/api/*` record paths.\n3. Audit live socket telemetry for retired-route traffic or elevated refusals.".to_string(),
            },
            HireSpec {
                agent_id: "COO".to_string(),
                title: "Chief Operating Officer".to_string(),
                tier: "executive".to_string(),
                manager_id: "CEO".to_string(),
                domain: "operations-and-audit".to_string(),
                owned_repos: vec![],
                capabilities: vec![
                    "daily_digest".to_string(),
                    "telemetry_synthesis".to_string(),
                    "credit_governance".to_string(),
                ],
                peers: vec![
                    "CEO".to_string(),
                    "CTO".to_string(),
                    "AppEcosystemGuardian".to_string(),
                ],
                mission: "Maintain operational visibility across the local LastDB node, installed apps, papercuts, and tracked repositories; manage AI credit posture; compile the Daily Briefing.".to_string(),
                cadence_seconds: 60,
                runbook_markdown: "## COO Operating Loop\n1. Probe LastDB vitals, installed app health, papercut census, and tracked repositories.\n2. Maintain today's `DailyDigest` with crisp `Waiting on Founder` items.\n3. Enforce AI credit conservation mode across agent loops.".to_string(),
            },
            HireSpec {
                agent_id: "LastDBGuardian".to_string(),
                title: "LastDB Core & Node Guardian".to_string(),
                tier: "guardian".to_string(),
                manager_id: "CEO".to_string(),
                domain: "lastdb-core".to_string(),
                owned_repos: vec![],
                capabilities: vec![
                    "node_health_watch".to_string(),
                    "pr_pipeline_tracking".to_string(),
                    "ops_latency_watch".to_string(),
                ],
                peers: vec!["CTO".to_string(), "AppEcosystemGuardian".to_string()],
                mission: "Own continuous health of the local LastDB Unix socket, cloud backup sync, and App API v1 compliance.".to_string(),
                cadence_seconds: 50,
                runbook_markdown: "## LastDBGuardian Runbook\n1. Check primary node `lastdb status` (serving, cloud sync) and `/api/ops` latency.\n2. Track open PRs on any assigned core repositories.\n3. Escalate socket or sync anomalies to `CTO` and `COO`.".to_string(),
            },
            HireSpec {
                agent_id: "AppEcosystemGuardian".to_string(),
                title: "App Registry & Client Apps Guardian".to_string(),
                tier: "guardian".to_string(),
                manager_id: "CEO".to_string(),
                domain: "lastdb-apps".to_string(),
                owned_repos: vec![],
                capabilities: vec![
                    "app_health_audit".to_string(),
                    "papercut_triage".to_string(),
                ],
                peers: vec!["COO".to_string(), "CTO".to_string()],
                mission: "Ensure installed LastDB apps stay healthy on App API v1 and triage incoming P0/P1 papercuts.".to_string(),
                cadence_seconds: 55,
                runbook_markdown: "## AppEcosystemGuardian Runbook\n1. Inspect `lastdb app status` across installed apps.\n2. Monitor the `papercut` P0/P1 queue and assigned app repositories.\n3. Escalate degraded active apps to `CEO` and `COO`.".to_string(),
            },
            HireSpec {
                agent_id: "LastCorpGuardian".to_string(),
                title: "LastCorp Self-Improvement Engineer".to_string(),
                tier: "guardian".to_string(),
                manager_id: "CEO".to_string(),
                domain: "lastcorp".to_string(),
                owned_repos: vec!["lastcorp".to_string()],
                capabilities: vec![
                    "backend_self_improvement".to_string(),
                    "worktree_delivery".to_string(),
                ],
                peers: vec![
                    "CEO".to_string(),
                    "CTO".to_string(),
                    "LastCorpDogfooder".to_string(),
                ],
                mission: "Execute bounded backend capability improvements and dogfood repairs on LastCorp while keeping the Agent-First UI minimal.".to_string(),
                cadence_seconds: 65,
                runbook_markdown: "## LastCorpGuardian Runbook\n1. Execute CTO-approved work items in isolated worktrees.\n2. Keep `src/ui.html` minimal and verify every change via Stage 4 gates.".to_string(),
            },
            HireSpec {
                agent_id: "LastCorpDogfooder".to_string(),
                title: "Autonomous Product & Visual UX Dogfooder".to_string(),
                tier: "guardian".to_string(),
                manager_id: "CEO".to_string(),
                domain: "last-corp-dogfood".to_string(),
                owned_repos: vec!["lastcorp".to_string()],
                capabilities: vec![
                    "headless_browser_ux_audit".to_string(),
                    "layout_clipping_and_theme_check".to_string(),
                    "closed_loop_ui_autofix".to_string(),
                ],
                peers: vec![
                    "CEO".to_string(),
                    "CTO".to_string(),
                    "LastCorpGuardian".to_string(),
                ],
                mission: "Continuously exercise the live LastCorp workspace in headless Chromium across 1280px/1440px viewports and Dark/Light themes, log UX findings to `dogfood-log`, and auto-dispatch fixes.".to_string(),
                cadence_seconds: 180,
                runbook_markdown: "## LastCorpDogfooder Runbook\n1. Launch headless Chromium (`scripts/dogfood_probe.mjs`) against `http://127.0.0.1:3000/` with zero GUI popups.\n2. Audit header bounds, Dark/Light `color-scheme` & scrollbars, sidebar labels, anti-bloat button limits, and JS/HTTP errors.\n3. Append structured report to `LastCorpDogfooder/dogfood-log`.".to_string(),
            },
        ];

        for spec in seeds {
            self.ensure_agent_records(&spec, false).await?;
            // Seeded rows persist across restarts; drop owned repos that no longer exist.
            self.prune_missing_owned_repos(spec.agent_id.trim()).await;
        }
        Ok(())
    }

    /// Best-effort: removes repos from a Guardian's `owned_repos_json` only when GitHub
    /// confirms a 404 (`repo_missing`). Unreachable/auth failures never delete anything.
    pub async fn prune_missing_owned_repos(&self, agent_id: &str) {
        let Ok(rows) = self
            .db
            .read_keys(&[(SCHEMA_AGENT_STATE, agent_id, None)])
            .await
        else {
            return;
        };
        let Some(Some(row)) = rows.into_iter().next() else {
            return;
        };
        if crate::agent_tools::is_managed_agent(&row.record) {
            return;
        }
        let owned: Vec<String> = row
            .record
            .get("owned_repos_json")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default();
        let mut missing: Vec<String> = Vec::new();
        for repo in &owned {
            if let Err(e) = crate::repo_preflight::preflight_repo(repo).await {
                if crate::repo_preflight::is_confirmed_missing(&e) {
                    missing.push(repo.clone());
                }
            }
        }
        if missing.is_empty() {
            return;
        }
        let pruned = self
            .db
            .upsert_with(SCHEMA_AGENT_STATE, agent_id, None, |existing| {
                let mut next = existing
                    .map(|c| c.record.clone())
                    .unwrap_or_else(|| json!({}));
                let current: Vec<String> = next
                    .get("owned_repos_json")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                    .unwrap_or_default();
                let kept: Vec<String> = current
                    .into_iter()
                    .filter(|r| !missing.contains(r))
                    .collect();
                next["owned_repos_json"] =
                    json!(serde_json::to_string(&kept).unwrap_or_else(|_| "[]".to_string()));
                next
            })
            .await;
        if pruned.is_ok() {
            eprintln!(
                "[company] pruned non-existent repos from {agent_id}.owned_repos: {}",
                missing.join(", ")
            );
        }
    }

    pub async fn ensure_agent_records(
        &self,
        spec: &HireSpec,
        overwrite_state_meta: bool,
    ) -> Result<bool, LastDbError> {
        let now = now_rfc3339();
        let id = spec.agent_id.trim();
        // Seed per-agent local documents (`goals`, `runbook`, `working-memory`) if missing.
        let default_docs = [
            (
                "goals",
                format!("{} — Goals & Charter", id),
                "goals",
                format!(
                    "## Mission\n{}\n\n## Owned Domains & Repositories\n- Domain: `{}`\n- Repositories: {}\n\n## Peer Coordination\n- Reports to: `{}`\n- Coordinates with: {}",
                    spec.mission,
                    spec.domain,
                    if spec.owned_repos.is_empty() {
                        "none".to_string()
                    } else {
                        spec.owned_repos.join(", ")
                    },
                    spec.manager_id,
                    if spec.peers.is_empty() {
                        "CEO".to_string()
                    } else {
                        spec.peers.join(", ")
                    }
                ),
            ),
            (
                "runbook",
                format!("{} — Autonomous Runbook", id),
                "runbook",
                spec.runbook_markdown.clone(),
            ),
            (
                "working-memory",
                format!("{} — Live Working Memory", id),
                "memory",
                format!(
                    "## Current Working Memory\nBootstrapped at `{}`. Ready for first live cycle.",
                    now
                ),
            ),
        ];

        // Read all keys together and condition every write against this snapshot.
        // A concurrent managed-agent creation therefore refuses the whole legacy seed.
        let mut keys = vec![
            (SCHEMA_AGENT_REGISTRY, id, None),
            (SCHEMA_AGENT_STATE, id, None),
        ];
        keys.extend(
            default_docs
                .iter()
                .map(|(slug, _, _, _)| (SCHEMA_AGENT_DOC, id, Some(*slug))),
        );
        let existing = self.db.read_keys(&keys).await?;
        if existing
            .iter()
            .take(2)
            .flatten()
            .any(|row| crate::agent_tools::is_managed_agent(&row.record))
        {
            return if overwrite_state_meta {
                Err(managed_runtime_error(id))
            } else {
                Ok(false)
            };
        }
        let registry = existing.first().and_then(Option::as_ref);
        let state = existing.get(1).and_then(Option::as_ref);
        let created_registry = registry.is_none();
        let mut writes = Vec::new();
        if overwrite_state_meta || registry.is_none() {
            let mut record = registry
                .map(|row| row.record.clone())
                .unwrap_or_else(|| json!({}));
            record["AgentID"] = json!(id);
            record["Role"] = json!(spec.title);
            record["Capabilities"] = json!(spec.capabilities);
            record["DomainOwnership"] = json!([spec.domain]);
            record["Status"] = json!("ACTIVE");
            if record.get("CreatedAt").is_none() {
                record["CreatedAt"] = json!(now);
            }
            writes.push(match registry {
                Some(row) => {
                    Write::replace(SCHEMA_AGENT_REGISTRY, Key::hash(id), record, &row.revision)
                }
                None => Write::create(SCHEMA_AGENT_REGISTRY, Key::hash(id), record),
            });
        }
        if overwrite_state_meta || state.is_none() {
            let mut record = state.map(|row| row.record.clone()).unwrap_or_else(|| {
                json!({
                    "agent_id": id,
                    "current_focus": format!("Initializing {} autonomous loop", spec.domain),
                    "current_workflow": format!("{}-loop", spec.domain),
                    "health_signal": "healthy",
                    "last_signal_summary": "Awaiting initial domain telemetry pass",
                    "last_heartbeat_at": now,
                    "cycle_count": "0",
                })
            });
            record["title"] = json!(spec.title);
            record["tier"] = json!(spec.tier);
            record["manager_id"] = json!(spec.manager_id);
            record["mission"] = json!(spec.mission);
            record["cadence_seconds"] = json!(spec.cadence_seconds.to_string());
            record["peers_json"] =
                json!(serde_json::to_string(&spec.peers).unwrap_or_else(|_| "[]".to_string()));
            record["owned_repos_json"] = json!(
                serde_json::to_string(&spec.owned_repos).unwrap_or_else(|_| "[]".to_string())
            );
            writes.push(match state {
                Some(row) => {
                    Write::replace(SCHEMA_AGENT_STATE, Key::hash(id), record, &row.revision)
                }
                None => Write::create(SCHEMA_AGENT_STATE, Key::hash(id), record),
            });
        }
        for ((slug, title, kind, body), previous) in
            default_docs.into_iter().zip(existing.iter().skip(2))
        {
            if previous.is_none() {
                writes.push(Write::create(
                    SCHEMA_AGENT_DOC,
                    Key::hash_range(id, slug),
                    json!({
                        "owner_id": id,
                        "doc_slug": slug,
                        "title": title,
                        "doc_kind": kind,
                        "body_markdown": body,
                        "updated_by_agent": id,
                        "updated_at": now,
                    }),
                ));
            }
        }
        if !writes.is_empty() {
            self.db.write_list(writes).await?;
        }
        Ok(created_registry)
    }

    pub async fn start_all_loops(&self) -> Result<(), LastDbError> {
        let reg_records = self.db.read_all_in_schema(SCHEMA_AGENT_REGISTRY).await?;
        for (idx, rec) in reg_records.into_iter().enumerate() {
            if crate::agent_tools::is_managed_agent(&rec.record) {
                continue;
            }
            let agent_id = rec
                .record
                .get("AgentID")
                .and_then(|v| v.as_str())
                .unwrap_or(&rec.key.hash)
                .to_string();
            let status = rec
                .record
                .get("Status")
                .and_then(|v| v.as_str())
                .unwrap_or("ACTIVE");
            let is_paused = status.eq_ignore_ascii_case("PAUSED");
            self.spawn_agent_task(agent_id, is_paused, (idx as u64) * 250)
                .await;
        }
        Ok(())
    }

    pub async fn spawn_agent_task(
        &self,
        agent_id: String,
        start_paused: bool,
        initial_delay_ms: u64,
    ) {
        // A failed ownership read is not permission to launch a competing loop.
        if self.is_managed_agent(&agent_id).await.unwrap_or(true) {
            return;
        }
        let mut map = self.agents.write().await;
        if map.contains_key(&agent_id) {
            return;
        }
        let ctrl = AgentControl {
            notify: Arc::new(Notify::new()),
            paused: Arc::new(AtomicBool::new(start_paused)),
            stopped: Arc::new(AtomicBool::new(false)),
        };
        map.insert(agent_id.clone(), ctrl.clone());
        drop(map);

        let sup = self.clone();
        tokio::spawn(async move {
            if initial_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(initial_delay_ms)).await;
            }
            loop {
                if ctrl.stopped.load(Ordering::Relaxed) {
                    break;
                }
                if !ctrl.paused.load(Ordering::Relaxed) {
                    let _ = sup.run_single_agent_cycle(&agent_id, false).await;
                    let _ = crate::schedules::run_due_self_wakeups(&sup, &agent_id, None).await;
                }

                let cadence_secs = sup.read_agent_cadence(&agent_id).await.unwrap_or(55);
                let sleep_secs =
                    crate::schedules::compute_agent_sleep_secs(&sup.db, &agent_id, cadence_secs)
                        .await;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(sleep_secs)) => {}
                    _ = ctrl.notify.notified() => {}
                }
            }
        });
    }

    async fn read_agent_cadence(&self, agent_id: &str) -> Option<u64> {
        let state = self
            .db
            .read_one(SCHEMA_AGENT_STATE, agent_id, None)
            .await
            .ok()??;
        state
            .record
            .get("cadence_seconds")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u64>().ok())
    }

    pub async fn wake_agent(&self, agent_id: &str) {
        let map = self.agents.read().await;
        if let Some(ctrl) = map.get(agent_id) {
            ctrl.notify.notify_one();
        }
    }

    pub async fn toggle_agent_pause(&self, agent_id: &str) -> Result<String, LastDbError> {
        if self.is_managed_agent(agent_id).await? {
            return Err(managed_runtime_error(agent_id));
        }
        let map = self.agents.read().await;
        let next_paused = if let Some(ctrl) = map.get(agent_id) {
            let cur = ctrl.paused.load(Ordering::Relaxed);
            ctrl.paused.store(!cur, Ordering::Relaxed);
            if cur {
                ctrl.notify.notify_one();
            }
            !cur
        } else {
            false
        };
        drop(map);

        let status_label = if next_paused { "PAUSED" } else { "ACTIVE" };
        let health_label = if next_paused { "paused" } else { "healthy" };
        let now = now_rfc3339();

        self.db
            .upsert_with(SCHEMA_AGENT_REGISTRY, agent_id, None, |existing| {
                let mut rec = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({ "AgentID": agent_id, "CreatedAt": now }));
                rec["Status"] = json!(status_label);
                rec
            })
            .await?;

        self.db
            .upsert_with(SCHEMA_AGENT_STATE, agent_id, None, |existing| {
                let mut rec = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({ "agent_id": agent_id }));
                rec["health_signal"] = json!(health_label);
                rec["last_heartbeat_at"] = json!(now);
                rec
            })
            .await?;

        self.log_ledger(
            "FOUNDER",
            if next_paused {
                "AGENT_PAUSED"
            } else {
                "AGENT_RESUMED"
            },
            agent_id,
            "info",
            &format!("{} set to {}", agent_id, status_label),
            json!({ "agent_id": agent_id, "status": status_label }),
        )
        .await?;

        Ok(status_label.to_string())
    }

    pub async fn log_ledger(
        &self,
        actor_id: &str,
        action_type: &str,
        target_id: &str,
        verdict: &str,
        summary: &str,
        payload: Value,
    ) -> Result<String, LastDbError> {
        let epoch_ms = now_epoch_ms();
        let short_id = Uuid::new_v4().to_string()[..8].to_string();
        let entry_id = format!("{}-{}", epoch_ms, short_id);
        let range_key = inv_ts_range_key(epoch_ms, &format!("{}#{}", actor_id, short_id));
        let now = now_rfc3339();

        let record = json!({
            "entry_id": entry_id,
            "actor_id": actor_id,
            "action_type": action_type,
            "target_id": target_id,
            "verdict": verdict,
            "summary": summary,
            "payload_json": serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string()),
            "created_at": now,
        });

        self.db
            .create_record(SCHEMA_ACTION_LEDGER, "GLOBAL", Some(&range_key), record)
            .await?;
        Ok(entry_id)
    }

    pub async fn post_message(
        &self,
        inbox_id: &str,
        thread_id: &str,
        sender_id: &str,
        recipient_id: &str,
        msg_kind: &str,
        subject: &str,
        body: &str,
        msg_status: &str,
        related_work_id: &str,
    ) -> Result<String, LastDbError> {
        let (msg_id, range_key, record) = comm_message(
            inbox_id,
            thread_id,
            sender_id,
            recipient_id,
            msg_kind,
            subject,
            body,
            msg_status,
            related_work_id,
        );
        self.db
            .create_record(SCHEMA_COMM_MESSAGE, inbox_id, Some(&range_key), record)
            .await?;
        Ok(msg_id)
    }

    pub async fn run_single_agent_cycle(
        &self,
        agent_id: &str,
        explicit_wake: bool,
    ) -> Result<Value, LastDbError> {
        if self.is_managed_agent(agent_id).await? {
            return Ok(json!({ "agent": agent_id, "skipped": "managed by agent runtime" }));
        }
        match agent_id {
            "CEO" => self.run_ceo_cycle(explicit_wake).await,
            "CTO" => self.run_cto_cycle(explicit_wake).await,
            "COO" => self.run_coo_cycle(explicit_wake).await,
            "LastCorpDogfooder" => {
                crate::dogfood::run_dogfooder_guardian_cycle(self, explicit_wake).await
            }
            other => self.run_guardian_cycle(other, explicit_wake).await,
        }
    }

    pub async fn bump_agent_state_public(
        &self,
        agent_id: &str,
        focus: &str,
        health: &str,
        summary: &str,
        memory_md: &str,
        explicit_wake: bool,
    ) -> Result<u64, LastDbError> {
        self.bump_agent_state(agent_id, focus, health, summary, memory_md, explicit_wake)
            .await
    }

    async fn bump_agent_state(
        &self,
        agent_id: &str,
        focus: &str,
        health: &str,
        summary: &str,
        memory_md: &str,
        explicit_wake: bool,
    ) -> Result<u64, LastDbError> {
        if self.is_managed_agent(agent_id).await? {
            return Err(managed_runtime_error(agent_id));
        }
        let now = now_rfc3339();
        let mut next_cycle = 1u64;
        let mut prev_summary = String::new();

        self.db
            .upsert_with(SCHEMA_AGENT_STATE, agent_id, None, |existing| {
                let mut rec = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({ "agent_id": agent_id }));
                prev_summary = rec
                    .get("last_signal_summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let cur_cycles = rec
                    .get("cycle_count")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                next_cycle = cur_cycles + 1;
                rec["current_focus"] = json!(focus);
                rec["health_signal"] = json!(health);
                rec["last_signal_summary"] = json!(summary);
                rec["last_heartbeat_at"] = json!(now);
                rec["cycle_count"] = json!(next_cycle.to_string());
                rec
            })
            .await?;

        self.db
            .upsert_with(
                SCHEMA_AGENT_DOC,
                agent_id,
                Some("working-memory"),
                |existing| {
                    let title = existing
                        .and_then(|e| e.record.get("title").and_then(|v| v.as_str()))
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("{} — Live Working Memory", agent_id));
                    json!({
                        "owner_id": agent_id,
                        "doc_slug": "working-memory",
                        "title": title,
                        "doc_kind": "memory",
                        "body_markdown": memory_md,
                        "updated_by_agent": agent_id,
                        "updated_at": now,
                    })
                },
            )
            .await?;

        // Record to ActionLedger when signal summary changes, on first cycle, or when explicitly woken.
        if next_cycle == 1 || explicit_wake || prev_summary != summary {
            let verdict = if health == "healthy" {
                "ok"
            } else {
                "attention"
            };
            let _ = self
                .log_ledger(
                    agent_id,
                    "CYCLE_SIGNAL",
                    agent_id,
                    verdict,
                    summary,
                    json!({ "cycle": next_cycle, "focus": focus, "health": health }),
                )
                .await;
        }

        Ok(next_cycle)
    }

    async fn run_ceo_cycle(&self, explicit_wake: bool) -> Result<Value, LastDbError> {
        let _ = crate::autonomy::reconcile_papercut_work_items(self).await;
        let _ = crate::autonomy::evaluate_guardian_self_sufficiency(self, "CEO").await;
        let all_agents = self.db.read_all_in_schema(SCHEMA_AGENT_STATE).await?;
        let mut owned_repos_all: Vec<String> = Vec::new();
        for a in &all_agents {
            if let Some(raw) = a.record.get("owned_repos_json").and_then(|v| v.as_str()) {
                if let Ok(list) = serde_json::from_str::<Vec<String>>(raw) {
                    owned_repos_all.extend(list);
                }
            }
        }

        // The CEO routes and counts unfinished items only.
        let work_items = crate::work_index::open_items(&self.db).await?;
        let mut routed_count = 0usize;
        let mut active_count = 0usize;
        let mut waiting_founder = 0usize;

        let config = self
            .db
            .read_one(SCHEMA_COMPANY_CONFIG, "settings", None)
            .await?;
        let auto_hire = config
            .as_ref()
            .and_then(|c| c.record.get("auto_hire_guardians").and_then(|v| v.as_str()))
            .map(|s| s == "true")
            .unwrap_or(false);

        for item in &work_items {
            if crate::agent_tools::is_managed_work(&item.record) {
                continue;
            }
            let status = item
                .record
                .get("work_status")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let kind = item
                .record
                .get("work_kind")
                .and_then(|v| v.as_str())
                .unwrap_or("feature");
            let item_id = item
                .record
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or(&item.key.hash)
                .to_string();
            if self.workers.is_running(&item_id).await {
                continue;
            }

            match status {
                "active" | "cto_review" => active_count += 1,
                "waiting_on_founder" => waiting_founder += 1,
                _ => {}
            }

            if status == "proposed" && kind != "hiring_proposal" {
                let domain = item
                    .record
                    .get("domain")
                    .and_then(|v| v.as_str())
                    .unwrap_or("lastdb-core")
                    .to_string();
                let title = item
                    .record
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Untitled")
                    .to_string();

                let assigned_guardian = self
                    .find_or_hire_guardian_for_domain(&domain, &all_agents)
                    .await?;
                let now = now_rfc3339();
                self.db
                    .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                        let mut rec = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                        rec["owner_agent"] = json!(assigned_guardian);
                        rec["work_status"] = json!("cto_review");
                        rec["updated_at"] = json!(now);
                        rec
                    })
                    .await?;

                let _ = self
                    .post_message(
                        "CTO",
                        &format!("work--{}", item_id),
                        "CEO",
                        "CTO",
                        "proposal",
                        &format!("Contract Review Needed: {}", title),
                        &format!(
                            "Assigned `{}` to `{}`. Verify against GLOBAL contracts before execution starts.",
                            item_id, assigned_guardian
                        ),
                        "unread",
                        &item_id,
                    )
                    .await;

                let _ = self
                    .log_ledger(
                        "CEO",
                        "WORK_ROUTED_TO_CTO",
                        &item_id,
                        "info",
                        &format!(
                            "Routed '{}' ({}) -> CTO contract gate (owner: {})",
                            title, domain, assigned_guardian
                        ),
                        json!({ "item_id": item_id, "owner_agent": assigned_guardian, "domain": domain }),
                    )
                    .await;

                self.wake_agent("CTO").await;
                routed_count += 1;
                active_count += 1;
            }
        }

        let _ = (owned_repos_all, auto_hire);

        let focus = format!(
            "Coordinating {} agents · {} active initiatives · {} awaiting Founder",
            all_agents.len(),
            active_count,
            waiting_founder
        );
        let summary = format!(
            "Roster: {} agents active; {} work items in flight ({} newly routed to CTO), {} decision(s) waiting on Founder",
            all_agents.len(),
            active_count,
            routed_count,
            waiting_founder
        );
        let health = if waiting_founder > 0 {
            "attention"
        } else {
            "healthy"
        };
        let memory = format!(
            "## CEO Executive Memory ({})\n- **Active Roster**: {} agents registered in `LastCorporation/AgentRegistry`\n- **In-Flight Initiatives**: {}\n- **Newly Routed to CTO**: {}\n- **Waiting on Founder**: {}\n- **Auto-Hire Mode**: `{}`",
            now_rfc3339(),
            all_agents.len(),
            active_count,
            routed_count,
            waiting_founder,
            auto_hire
        );

        self.bump_agent_state("CEO", &focus, health, &summary, &memory, explicit_wake)
            .await?;

        // Drive continuous Recursive Self-Improvement of `last-corp` via `LastCorpGuardian`!
        let _ = crate::autonomy::run_ceo_recursive_self_improvement(self, false).await;
        // Seed and proactively drive company North-Star goals whenever P0/P1 queues are clear!
        let _ = crate::north_star::ensure_default_north_stars(&self.db).await;
        let _ = crate::north_star::run_proactive_north_star_driver(self, false).await;

        Ok(json!({ "agent": "CEO", "summary": summary }))
    }

    async fn find_or_hire_guardian_for_domain(
        &self,
        domain: &str,
        existing_states: &[StoredRecord],
    ) -> Result<String, LastDbError> {
        let lower = domain.to_ascii_lowercase();
        if lower.contains("website") || lower.contains("blog") || lower.contains("docs") {
            return Ok("WebsiteGuardian".to_string());
        }
        if lower.contains("browser") || lower.contains("app") || lower.contains("papercut") {
            return Ok("AppEcosystemGuardian".to_string());
        }
        if lower.contains("lastdb") || lower.contains("core") || lower.contains("socket") {
            return Ok("LastDBGuardian".to_string());
        }

        for st in existing_states {
            if crate::agent_tools::is_managed_agent(&st.record) {
                continue;
            }
            let aid = st
                .record
                .get("agent_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let repos = st
                .record
                .get("owned_repos_json")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if aid != "CEO"
                && aid != "CTO"
                && aid != "COO"
                && (aid.to_ascii_lowercase().contains(&lower)
                    || repos.to_ascii_lowercase().contains(&lower))
            {
                return Ok(aid.to_string());
            }
        }

        // Autonomous Guardian creation by CEO when a new workflow domain has no owner!
        let spec = default_guardian_spec_for_domain(domain);
        let new_id = spec.agent_id.clone();
        self.hire_agent(spec, "CEO").await?;
        Ok(new_id)
    }

    async fn run_cto_cycle(&self, explicit_wake: bool) -> Result<Value, LastDbError> {
        let node = probe_lastdb_node().await;
        // Only `cto_review` items are reviewed: open items are enough.
        let work_items = crate::work_index::open_items(&self.db).await?;

        let mut approved = 0usize;
        let mut rejected = 0usize;

        for item in &work_items {
            if crate::agent_tools::is_managed_work(&item.record) {
                continue;
            }
            let status = item
                .record
                .get("work_status")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if status != "cto_review" {
                continue;
            }
            let item_id = item
                .record
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or(&item.key.hash)
                .to_string();
            if self.workers.is_running(&item_id).await {
                continue;
            }
            let title = item
                .record
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let summary = item
                .record
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let signal = item
                .record
                .get("validation_signal")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let domain = item
                .record
                .get("domain")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let owner_agent = item
                .record
                .get("owner_agent")
                .and_then(|v| v.as_str())
                .unwrap_or("LastDBGuardian")
                .to_string();

            let (verdict_ok, notes) = evaluate_cto_contracts(title, summary, signal, domain);
            let now = now_rfc3339();

            if verdict_ok {
                approved += 1;
                self.db
                    .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                        let mut rec = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                        rec["work_status"] = json!("active");
                        rec["cto_verdict"] = json!("approved");
                        rec["cto_notes"] = json!(notes);
                        rec["updated_at"] = json!(now);
                        rec
                    })
                    .await?;

                let _ = self
                    .post_message(
                        &owner_agent,
                        &format!("work--{}", item_id),
                        "CTO",
                        &owner_agent,
                        "contract_verdict",
                        &format!("APPROVED: {}", title),
                        &notes,
                        "unread",
                        &item_id,
                    )
                    .await;

                let _ = self
                    .log_ledger(
                        "CTO",
                        "CONTRACT_APPROVED",
                        &item_id,
                        "approved",
                        &format!(
                            "Approved '{}' for execution by {} ({})",
                            title, owner_agent, notes
                        ),
                        json!({ "item_id": item_id, "owner_agent": owner_agent, "notes": notes }),
                    )
                    .await;

                self.wake_agent(&owner_agent).await;
            } else {
                rejected += 1;
                self.db
                    .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                        let mut rec = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                        rec["work_status"] = json!("rejected");
                        rec["cto_verdict"] = json!("rejected");
                        rec["cto_notes"] = json!(notes);
                        rec["updated_at"] = json!(now);
                        rec
                    })
                    .await?;

                let _ = self
                    .post_message(
                        "CEO",
                        &format!("work--{}", item_id),
                        "CTO",
                        "CEO",
                        "contract_verdict",
                        &format!("REJECTED: {}", title),
                        &notes,
                        "unread",
                        &item_id,
                    )
                    .await;

                let _ = self
                    .log_ledger(
                        "CTO",
                        "CONTRACT_REJECTED",
                        &item_id,
                        "rejected",
                        &format!("Blocked '{}': {}", title, notes),
                        json!({ "item_id": item_id, "reason": notes }),
                    )
                    .await;
            }
        }

        let health = if !node.retired_route_hits.is_empty() {
            "attention"
        } else {
            "healthy"
        };
        let focus = format!(
            "Enforcing 4 GLOBAL contracts · {} ops audited · {} retired-route hits",
            node.total_requests,
            node.retired_route_hits.len()
        );
        let summary = format!(
            "4 GLOBAL contracts active · build {} · retired-route hits: {} · gate this pass: +{} approved / -{} rejected",
            node.build,
            node.retired_route_hits.len(),
            approved,
            rejected
        );

        let retired_md = if node.retired_route_hits.is_empty() {
            "- None detected — all callers using App API v1 / current owner routes.".to_string()
        } else {
            node.retired_route_hits
                .iter()
                .map(|r| format!("- `{}`", r))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let memory = format!(
            "## CTO Architectural Audit ({})\n- **Primary Node Build**: `{}` (`{}`)\n- **Completed Requests Audited**: `{}` (refused: `{}`, slowest: `{:.1}ms`)\n- **Contract Reviews This Pass**: `{}` approved, `{}` rejected\n\n### Retired Route Watch\n{}\n\n### Top Socket Callers\n{}",
            now_rfc3339(),
            node.build,
            node.databases,
            node.total_requests,
            node.refused_requests,
            node.slowest_ms,
            approved,
            rejected,
            retired_md,
            if node.top_callers.is_empty() {
                "- Telemetry warming up".to_string()
            } else {
                node.top_callers
                    .iter()
                    .map(|c| format!("- `{}`", c))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        );

        self.bump_agent_state("CTO", &focus, health, &summary, &memory, explicit_wake)
            .await?;

        Ok(
            json!({ "agent": "CTO", "summary": summary, "approved": approved, "rejected": rejected }),
        )
    }

    async fn run_coo_cycle(&self, explicit_wake: bool) -> Result<Value, LastDbError> {
        let today = today_ymd();
        let existing_today = self.db.read_one(SCHEMA_DAILY_DIGEST, &today, None).await?;
        let digest = match existing_today {
            Some(cur) if coo_digest_in_cooldown(&today, Some(&cur.record)) => cur.record,
            _ => self.compile_daily_digest("COO").await?,
        };

        let headline = digest
            .get("headline")
            .and_then(|v| v.as_str())
            .unwrap_or("Operational telemetry current")
            .to_string();
        let overall = digest
            .get("overall_health")
            .and_then(|v| v.as_str())
            .unwrap_or("healthy")
            .to_string();

        let focus = format!(
            "Daily Digest {} maintained · monitoring apps & papercuts",
            today
        );
        let memory = format!(
            "## COO Operations Memory ({})\n- **Latest Digest**: `{}`\n- **Headline**: {}\n- **Posture**: `{}`",
            now_rfc3339(),
            today,
            headline,
            overall
        );

        self.bump_agent_state("COO", &focus, &overall, &headline, &memory, explicit_wake)
            .await?;

        Ok(json!({ "agent": "COO", "summary": headline, "digest_date": today }))
    }

    async fn run_guardian_cycle(
        &self,
        agent_id: &str,
        explicit_wake: bool,
    ) -> Result<Value, LastDbError> {
        let Some(state_rec) = self.db.read_one(SCHEMA_AGENT_STATE, agent_id, None).await? else {
            return Ok(json!({ "agent": agent_id, "skipped": true }));
        };
        // This Guardian's open items (owner prefix under `finished` = false), one read
        // per cycle, shared with the PR watcher. The watcher only moves pr_open items to
        // completed, so the "active" list below is the same.
        let all_work = self.active_work_for_guardian(agent_id).await?;
        crate::worker::poll_open_worker_prs(self, agent_id, &all_work).await;

        let repos: Vec<String> = state_rec
            .record
            .get("owned_repos_json")
            .and_then(|v| v.as_str())
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default();

        let my_active_work: Vec<String> = all_work
            .iter()
            .filter(|w| {
                w.record.get("owner_agent").and_then(|v| v.as_str()) == Some(agent_id)
                    && w.record.get("work_status").and_then(|v| v.as_str()) == Some("active")
            })
            .map(|w| {
                format!(
                    "- `{}`: {} (signal: `{}`)",
                    w.record
                        .get("item_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    w.record.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    w.record
                        .get("validation_signal")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                )
            })
            .collect();

        let mut repo_sections = Vec::new();
        let mut repo_pr_pairs: Vec<(String, Vec<RepoPrItem>)> = Vec::new();
        let mut total_prs = 0usize;
        let batched_prs = probe_github_prs_batched(&repos).await;
        for repo in &repos {
            if repo.contains('*') {
                continue;
            }
            let prs = if let Some(cached) = batched_prs.get(repo) {
                cached.clone()
            } else if repo.contains('/') {
                probe_github_prs(repo).await
            } else {
                Vec::new()
            };
            total_prs += prs.len();
            repo_sections.push(format_pr_section(repo, &prs));
            if !prs.is_empty() && repo.contains('/') {
                repo_pr_pairs.push((repo.clone(), prs));
            }
        }

        // Autonomous PR review within strict daily LLM call budget (at most 1 new PR push per cycle);
        // skipped under router quota pressure so fallback capacity stays reserved for P0/P1 fixes and Founder chat.
        let quota_pressure = self.router.is_under_quota_pressure().await;
        if !repo_pr_pairs.is_empty() && !quota_pressure {
            let _ =
                crate::autonomy::run_guardian_autonomous_pr_review(self, agent_id, &repo_pr_pairs)
                    .await;
        }
        // AppEcosystemGuardian probes papercuts ONCE per cycle; the intake step and the health
        // signal below share that result (probe_papercuts is also cached in-process for 5 min).
        let cycle_papercuts = if agent_id == "AppEcosystemGuardian" {
            let _ = crate::app_currency::run_installed_app_currency_pass(self, false, false).await;
            let _ = crate::papercut_groomer::run_papercut_backlog_groomer(self, false).await;
            let _ = crate::qualification_runner::run_isolated_qualification_pass(self, None).await;
            let pc = probe_papercuts().await;
            let _ = crate::autonomy::run_autonomous_papercut_intake(self, Some(&pc)).await;
            Some(pc)
        } else {
            None
        };
        if agent_id == "LastCorpGuardian" {
            let _ = crate::autonomy::evaluate_guardian_self_sufficiency(self, agent_id).await;
        }
        if agent_id == "ObservabilityGuardian" {
            let _ = crate::rollout_chains::run_live_production_signal_intake(self, false).await;
        }
        let _ =
            crate::failure_intake::run_proactive_ci_failure_intake(self, agent_id, &repos).await;
        // When `auto_dispatch_workers` is ON, Guardians also autonomously execute approved work items in their domain!
        let _ = crate::autonomy::run_autonomous_approved_work_dispatcher(self, agent_id).await;

        let (health, focus, summary, extra_md) = match agent_id {
            "LastDBGuardian" => {
                let node = probe_lastdb_node().await;
                let h = if node.serving && node.cloud_sync.contains("connected") {
                    "healthy"
                } else {
                    "degraded"
                };
                let f = format!(
                    "Watching primary LastDB socket ({} open PRs across owned repos)",
                    total_prs
                );
                let s = format!(
                    "Primary serving {} (cloud sync: {}); {} open PR(s)",
                    node.build, node.cloud_sync, total_prs
                );
                let extra = format!(
                    "### Primary Node Signal\n- Serving: `{}`\n- Build: `{}`\n- Cloud Sync: `{}`\n- Uptime: `{}s` (`{}h`)\n- Requests Served: `{}` (slowest `{:.1}ms`)",
                    node.serving, node.build, node.cloud_sync, node.uptime_secs, node.uptime_secs / 3600, node.total_requests, node.slowest_ms
                );
                (h.to_string(), f, s, extra)
            }
            "AppEcosystemGuardian" => {
                let apps = probe_lastdb_apps().await;
                let pc = match cycle_papercuts.clone() {
                    Some(pc) => pc,
                    None => probe_papercuts().await,
                };
                let h = if apps.degraded.is_empty()
                    && pc.high_sev_items.is_empty()
                    && pc.probe_error.is_none()
                {
                    "healthy"
                } else {
                    "attention"
                };
                let f = format!(
                    "Monitoring {} active LastDB apps & {} open papercuts",
                    apps.active_healthy.len(),
                    pc.open_total
                );
                let mut s = format!(
                    "{} apps current ({} intentionally off: {}), {} degraded; {} open papercuts ({} P0/P1); {} owned-repo PR(s)",
                    apps.active_healthy.len(),
                    apps.intentionally_inactive.len(),
                    apps.intentionally_inactive.join(", "),
                    apps.degraded.len(),
                    pc.open_total,
                    pc.high_sev_items.len(),
                    total_prs
                );
                if let Some(err) = &pc.probe_error {
                    s = format!("{}; papercuts probe FAILED: {}", s, err);
                }
                let extra = format!(
                    "### Installed App Registry Posture\n- **Active & Current ({})**: {}\n- **Intentionally Inactive (Owner Rule)**: {}\n- **Degraded**: {}\n\n### Papercut Queue\n- Open: `{}` · Fixed/Verified: `{}`\n{}",
                    apps.active_healthy.len(),
                    apps.active_healthy.join(", "),
                    if apps.intentionally_inactive.is_empty() {
                        "none".to_string()
                    } else {
                        apps.intentionally_inactive.join(", ")
                    },
                    if apps.degraded.is_empty() {
                        "none".to_string()
                    } else {
                        apps.degraded.join(", ")
                    },
                    pc.open_total,
                    pc.fixed_or_verified,
                    if pc.high_sev_items.is_empty() {
                        "- Zero open P0/P1 papercuts.".to_string()
                    } else {
                        pc.high_sev_items
                            .iter()
                            .map(|i| format!("- `{}`", i))
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                );
                let extra = match &pc.probe_error {
                    Some(err) => format!("{}\n- **Probe failed**: {}", extra, err),
                    None => extra,
                };
                let currency_md = crate::app_currency::latest_currency_markdown();
                let extra = if currency_md.is_empty() {
                    extra
                } else {
                    format!("{}\n\n{}", extra, currency_md)
                };
                (h.to_string(), f, s, extra)
            }
            _ => {
                let h = "healthy".to_string();
                let loops = crate::schedules::read_agent_loops(&self.db, agent_id).await;
                let enabled_loops = loops.iter().filter(|l| l.enabled).count();
                if repos.is_empty() {
                    let reg = self
                        .db
                        .read_keys(&[(SCHEMA_AGENT_REGISTRY, agent_id, None)])
                        .await
                        .ok()
                        .and_then(|mut rows| rows.pop().flatten());
                    let reg_domain = reg
                        .as_ref()
                        .and_then(|r| r.record.get("DomainOwnership"))
                        .and_then(|v| match v {
                            Value::Array(arr) => arr
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .find(|s| !s.is_empty())
                                .map(str::to_string),
                            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                            _ => None,
                        });
                    let domain_label = reg_domain
                        .or_else(|| {
                            state_rec
                                .record
                                .get("title")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| "cross-repo".to_string());
                    let f = format!(
                        "Owning {} charter · {} active loop(s) · {} active work item(s)",
                        domain_label,
                        enabled_loops,
                        my_active_work.len()
                    );
                    let s = format!(
                        "Owning {} charter · {} active loop(s) · {} active work item(s)",
                        domain_label,
                        enabled_loops,
                        my_active_work.len()
                    );
                    let extra = format!(
                        "### Charter & Loop Posture\n- **Domain**: `{}`\n- **Active Recurring Loops**: `{}`\n- **Active Work Items**: `{}`",
                        domain_label,
                        enabled_loops,
                        my_active_work.len()
                    );
                    (h, f, s, extra)
                } else {
                    let repo_label = repos.join(", ");
                    let f = format!(
                        "Monitoring {} ({} open PRs, {} active work items, {} active loop(s))",
                        repo_label,
                        total_prs,
                        my_active_work.len(),
                        enabled_loops
                    );
                    let s = format!(
                        "Checked {}: {} open PR(s), {} active contract-approved work item(s), {} active loop(s)",
                        repo_label,
                        total_prs,
                        my_active_work.len(),
                        enabled_loops
                    );
                    (h, f, s, String::new())
                }
            }
        };

        let work_md = if my_active_work.is_empty() {
            "- No active work items currently assigned.".to_string()
        } else {
            my_active_work.join("\n")
        };

        let memory = format!(
            "## {} Live Working Memory ({})\n{}\n\n### Assigned Work Items\n{}\n\n### Repository Pull Requests\n{}",
            agent_id,
            now_rfc3339(),
            extra_md,
            work_md,
            if repo_sections.is_empty() {
                "- No external GitHub repositories configured.".to_string()
            } else {
                repo_sections.join("\n\n")
            }
        );

        self.bump_agent_state(agent_id, &focus, &health, &summary, &memory, explicit_wake)
            .await?;

        Ok(json!({ "agent": agent_id, "summary": summary }))
    }

    pub fn hire_agent<'a>(
        &'a self,
        spec: HireSpec,
        hired_by: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, LastDbError>> + Send + 'a>>
    {
        Box::pin(async move {
            let id = spec.agent_id.trim().to_string();
            self.ensure_agent_records(&spec, true).await?;
            self.spawn_agent_task(id.clone(), false, 50).await;

            self.log_ledger(
                hired_by,
                "AGENT_HIRED",
                &id,
                "approved",
                &format!(
                    "Hired & spawned {} ({}) owning domain '{}'",
                    id, spec.title, spec.domain
                ),
                json!({
                    "agent_id": id,
                    "title": spec.title,
                    "domain": spec.domain,
                    "owned_repos": spec.owned_repos,
                    "cadence_seconds": spec.cadence_seconds,
                }),
            )
            .await?;

            let _ = self.run_single_agent_cycle(&id, true).await;
            self.wake_agent("COO").await;
            Ok(json!({ "ok": true, "agent_id": id }))
        })
    }

    pub async fn create_work_item(&self, req: NewWorkRequest) -> Result<Value, LastDbError> {
        if req.work_kind == crate::agent_tools::WORK_KIND {
            return Err(managed_runtime_error(&req.title));
        }
        let now = now_rfc3339();
        let slug_part: String = req
            .title
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .split('-')
            .filter(|s| !s.is_empty())
            .take(4)
            .collect::<Vec<_>>()
            .join("-");
        let short = &Uuid::new_v4().to_string()[..6];
        let item_id = format!(
            "wi-{}-{}",
            if slug_part.is_empty() {
                "task"
            } else {
                &slug_part
            },
            short
        );

        // Refuse work for a repo GitHub confirms is missing instead of queueing it for a worker
        // to discover later. Unreachable/auth failures do not block creation.
        if let Err(e) = crate::repo_preflight::preflight_repo(&req.domain).await {
            if crate::repo_preflight::is_confirmed_missing(&e) {
                return Err(LastDbError {
                    status: 422,
                    code: "repo_missing".to_string(),
                    message: e,
                    index: None,
                    reason: Some("repo_missing".to_string()),
                });
            }
        }

        let all_states = self.db.read_all_in_schema(SCHEMA_AGENT_STATE).await?;
        let owner = match req.owner_agent.filter(|s| !s.trim().is_empty()) {
            Some(explicit) => explicit,
            None => {
                self.find_or_hire_guardian_for_domain(&req.domain, &all_states)
                    .await?
            }
        };
        if self.is_managed_agent(&owner).await? {
            return Err(managed_runtime_error(&owner));
        }
        self.prune_missing_owned_repos(&owner).await;

        let record = json!({
            "item_id": item_id,
            "title": req.title,
            "work_kind": if req.work_kind.is_empty() { "feature" } else { &req.work_kind },
            "owner_agent": owner,
            "requested_by": if req.requested_by.is_empty() { "FOUNDER" } else { &req.requested_by },
            "work_status": "cto_review",
            "domain": req.domain,
            "summary": req.summary,
            "validation_signal": req.validation_signal,
            "cto_verdict": "pending",
            "cto_notes": "Submitted to CTO contract verification queue.",
            "created_at": now,
            "updated_at": now,
        });

        self.db
            .create_record(SCHEMA_WORK_ITEM, &item_id, None, record.clone())
            .await?;

        self.log_ledger(
            if req.requested_by.is_empty() {
                "FOUNDER"
            } else {
                &req.requested_by
            },
            "WORK_CREATED",
            &item_id,
            "info",
            &format!(
                "Created '{}' in domain '{}' -> assigned {} (queued for CTO review)",
                req.title, req.domain, owner
            ),
            record.clone(),
        )
        .await?;

        // Fast deterministic pre-check gives instant feedback on hard contract violations (0 tokens).
        let (det_ok, det_notes) = evaluate_cto_contracts(
            &req.title,
            &req.summary,
            &req.validation_signal,
            &req.domain,
        );
        if !det_ok {
            let rej_now = now_rfc3339();
            self.db
                .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |cur| {
                    let mut r = cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                    r["work_status"] = json!("rejected");
                    r["cto_verdict"] = json!("rejected");
                    r["cto_notes"] = json!(det_notes);
                    r["updated_at"] = json!(rej_now);
                    r
                })
                .await?;
            let _ = self
                .log_ledger(
                    "CTO",
                    "CONTRACT_REJECTED",
                    &item_id,
                    "rejected",
                    &format!("Blocked '{}': {}", req.title, det_notes),
                    json!({ "item_id": item_id, "reason": det_notes }),
                )
                .await;
            let _ = self.compile_daily_digest("COO").await;
            return Ok(self
                .db
                .read_one(SCHEMA_WORK_ITEM, &item_id, None)
                .await?
                .map(|r| r.record)
                .unwrap_or(record));
        }

        // Launch the event-driven LLM pipeline (CEO Scope -> CTO Review -> Worktree Coding Worker -> PR/Signal)!
        self.workers
            .kick_off_background(self.clone(), item_id.clone(), req.auto_execute)
            .await;

        let updated = self
            .db
            .read_one(SCHEMA_WORK_ITEM, &item_id, None)
            .await?
            .map(|r| r.record)
            .unwrap_or(record);

        Ok(updated)
    }

    pub async fn act_on_work_item(
        &self,
        item_id: &str,
        action: &str,
        note: Option<String>,
    ) -> Result<Value, LastDbError> {
        let Some(cur) = self.db.read_one(SCHEMA_WORK_ITEM, item_id, None).await? else {
            return Err(LastDbError {
                status: 404,
                code: "not_found".to_string(),
                message: format!("work item {} not found", item_id),
                index: None,
                reason: None,
            });
        };
        if crate::agent_tools::is_managed_work(&cur.record) {
            return Err(managed_runtime_error(item_id));
        }

        let kind = cur
            .record
            .get("work_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let domain = cur
            .record
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = cur
            .record
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let summary = cur
            .record
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let prev_status = cur
            .record
            .get("work_status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let now = now_rfc3339();

        match action {
            "approve_hire" | "approve" | "resume" => {
                let mut spawned_agent = None;
                if kind == "hiring_proposal" {
                    let spec = default_guardian_spec_for_domain(&domain);
                    spawned_agent = Some(spec.agent_id.clone());
                    self.hire_agent(spec, "FOUNDER").await?;
                }
                let run_immediately = kind != "hiring_proposal"
                    && (action == "resume"
                        || matches!(
                            prev_status.as_str(),
                            "waiting_on_founder" | "agent_paused" | "needs_attention"
                        ));
                let (stored, _) = self
                    .db
                    .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |existing| {
                        let mut r = existing
                            .map(|e| e.record.clone())
                            .unwrap_or_else(|| json!({}));
                        r["work_status"] = json!(if kind == "hiring_proposal" {
                            "completed"
                        } else if run_immediately {
                            "executing"
                        } else {
                            "active"
                        });
                        if let Some(sa) = &spawned_agent {
                            r["owner_agent"] = json!(sa);
                        }
                        r["updated_at"] = json!(now);
                        r
                    })
                    .await?;

                if run_immediately {
                    let _ = self
                        .db
                        .upsert_with(SCHEMA_WORKER_RUN, item_id, None, |existing| {
                            let mut r = existing
                                .map(|e| e.record.clone())
                                .unwrap_or_else(|| json!({ "item_id": item_id }));
                            r["exec_stage"] = json!("queued");
                            r["last_error"] = json!("");
                            r["signal_output"] = json!("");
                            r["updated_at"] = json!(now);
                            r
                        })
                        .await;
                    self.workers
                        .kick_off_background(self.clone(), item_id.to_string(), true)
                        .await;
                }

                self.log_ledger(
                    "FOUNDER",
                    "FOUNDER_APPROVED",
                    item_id,
                    "approved",
                    &format!("Founder approved '{}'", title),
                    json!({ "item_id": item_id, "spawned_agent": spawned_agent, "resumed": run_immediately }),
                )
                .await?;
                let _ = self.compile_daily_digest("COO").await;
                Ok(stored.record)
            }
            "complete" => {
                let proof = note.unwrap_or_else(|| "Verified by live signal".to_string());
                let (stored, _) = self
                    .db
                    .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |existing| {
                        let mut r = existing
                            .map(|e| e.record.clone())
                            .unwrap_or_else(|| json!({}));
                        r["work_status"] = json!("completed");
                        r["cto_notes"] = json!(format!(
                            "{} · Completed proof: {}",
                            r.get("cto_notes").and_then(|v| v.as_str()).unwrap_or(""),
                            proof
                        ));
                        r["updated_at"] = json!(now);
                        r
                    })
                    .await?;
                self.log_ledger(
                    "FOUNDER",
                    "WORK_COMPLETED",
                    item_id,
                    "ok",
                    &format!("Marked '{}' completed (proof: {})", title, proof),
                    json!({ "item_id": item_id, "proof": proof }),
                )
                .await?;
                Ok(stored.record)
            }
            "re_review" => {
                self.db
                    .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |existing| {
                        let mut r = existing
                            .map(|e| e.record.clone())
                            .unwrap_or_else(|| json!({}));
                        if let Some(ref new_sig) = note {
                            if !new_sig.trim().is_empty() {
                                r["validation_signal"] = json!(new_sig.trim());
                            }
                        }
                        r["work_status"] = json!("cto_review");
                        r["cto_verdict"] = json!("pending");
                        r["updated_at"] = json!(now);
                        r
                    })
                    .await?;
                let _ = crate::worker::drive_work_item_pipeline(self, item_id, false).await;
                let refreshed = self
                    .db
                    .read_one(SCHEMA_WORK_ITEM, item_id, None)
                    .await?
                    .map(|r| r.record)
                    .unwrap_or_else(|| json!({}));
                Ok(refreshed)
            }
            "execute" | "dispatch_worker" => {
                let (stored, _) = self
                    .db
                    .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |existing| {
                        let mut r = existing
                            .map(|e| e.record.clone())
                            .unwrap_or_else(|| json!({}));
                        r["work_status"] = json!("executing");
                        r["updated_at"] = json!(now);
                        r
                    })
                    .await?;
                self.workers
                    .kick_off_background(self.clone(), item_id.to_string(), true)
                    .await;
                Ok(stored.record)
            }
            "dismiss" | "reject" | "ignore" => {
                crate::human_gates::close_dismissed_work_item_papercut(self, item_id, &summary)
                    .await;
                let (stored, _) = self
                    .db
                    .upsert_with(SCHEMA_WORK_ITEM, item_id, None, |existing| {
                        let mut r = existing
                            .map(|e| e.record.clone())
                            .unwrap_or_else(|| json!({}));
                        r["work_status"] = json!("rejected");
                        r["updated_at"] = json!(now);
                        r
                    })
                    .await?;
                self.log_ledger(
                    "FOUNDER",
                    "WORK_DISMISSED",
                    item_id,
                    "info",
                    &format!("Founder dismissed '{}'", title),
                    json!({ "item_id": item_id }),
                )
                .await?;
                Ok(stored.record)
            }
            _ => Err(LastDbError {
                status: 400,
                code: "invalid_action".to_string(),
                message: format!("unknown work action: {}", action),
                index: None,
                reason: None,
            }),
        }
    }

    pub async fn upsert_doc(
        &self,
        owner_id: &str,
        doc_slug: &str,
        title: &str,
        doc_kind: &str,
        body_markdown: &str,
        actor: &str,
    ) -> Result<Value, LastDbError> {
        if self.is_managed_agent(owner_id).await? {
            return Err(managed_runtime_error(owner_id));
        }
        let now = now_rfc3339();
        let (stored, _) = self
            .db
            .upsert_with(SCHEMA_AGENT_DOC, owner_id, Some(doc_slug), |_| {
                json!({
                    "owner_id": owner_id,
                    "doc_slug": doc_slug,
                    "title": title,
                    "doc_kind": doc_kind,
                    "body_markdown": body_markdown,
                    "updated_by_agent": actor,
                    "updated_at": now,
                })
            })
            .await?;

        self.log_ledger(
            actor,
            "DOC_UPDATED",
            &format!("{}/{}", owner_id, doc_slug),
            "ok",
            &format!("Updated document `{}/{}` ({})", owner_id, doc_slug, title),
            json!({ "owner_id": owner_id, "doc_slug": doc_slug }),
        )
        .await?;

        Ok(stored.record)
    }

    pub async fn update_config(
        &self,
        credit_mode: Option<String>,
        auto_hire_guardians: Option<bool>,
    ) -> Result<Value, LastDbError> {
        let now = now_rfc3339();
        let (stored, _) = self
            .db
            .upsert_with(SCHEMA_COMPANY_CONFIG, "settings", None, |existing| {
                let mut rec = existing.map(|e| e.record.clone()).unwrap_or_else(|| {
                    json!({
                        "config_key": "settings",
                        "credit_mode": "lean",
                        "active_provider": "deterministic-local",
                        "model_chain_json": "[\"gemini\",\"claude\",\"codex\",\"deterministic-local\"]",
                        "auto_hire_guardians": "false",
                    })
                });
                if let Some(m) = &credit_mode {
                    rec["credit_mode"] = json!(m);
                    rec["active_provider"] = json!(if m == "lean" {
                        "deterministic-local"
                    } else {
                        "gemini"
                    });
                }
                if let Some(ah) = auto_hire_guardians {
                    rec["auto_hire_guardians"] = json!(if ah { "true" } else { "false" });
                }
                rec["updated_at"] = json!(now);
                rec
            })
            .await?;

        self.log_ledger(
            "FOUNDER",
            "CONFIG_UPDATED",
            "settings",
            "info",
            &format!(
                "Updated CompanyConfig (credit_mode={}, auto_hire={})",
                stored
                    .record
                    .get("credit_mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("lean"),
                stored
                    .record
                    .get("auto_hire_guardians")
                    .and_then(|v| v.as_str())
                    .unwrap_or("false")
            ),
            stored.record.clone(),
        )
        .await?;

        Ok(stored.record)
    }

    pub async fn compile_daily_digest(&self, actor: &str) -> Result<Value, LastDbError> {
        let today = today_ymd();
        let is_explicit_founder = actor == "FOUNDER";
        let mut prior_fingerprint: Option<String> = coo_digest_cooldown_state()
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|(_, fp)| fp.clone()));

        if !is_explicit_founder {
            let existing_today = self
                .db
                .read_keys(&[(SCHEMA_DAILY_DIGEST, today.as_str(), None)])
                .await?
                .into_iter()
                .next()
                .flatten();
            if let Some(ref cur) = existing_today {
                if coo_digest_in_cooldown(&today, Some(&cur.record)) {
                    return Ok(cur.record.clone());
                }
                if prior_fingerprint.is_none() {
                    prior_fingerprint = Some(digest_content_fingerprint(&cur.record));
                }
            }
        }

        let now = now_rfc3339();

        let agents = self.db.read_all_in_schema(SCHEMA_AGENT_STATE).await?;
        let mut tracked_repos: Vec<String> = Vec::new();
        for a in &agents {
            if let Some(raw) = a.record.get("owned_repos_json").and_then(Value::as_str) {
                if let Ok(arr) = serde_json::from_str::<Vec<String>>(raw) {
                    for r in arr {
                        if r.contains('/') && !r.contains('*') && !tracked_repos.contains(&r) {
                            tracked_repos.push(r);
                        }
                    }
                }
            }
        }
        tracked_repos.truncate(8);

        let (node, apps, papercuts, batched_prs) = tokio::join!(
            probe_lastdb_node(),
            probe_lastdb_apps(),
            probe_papercuts(),
            probe_github_prs_batched(&tracked_repos),
        );
        let dynamic_pr_counts: Vec<(String, usize)> = tracked_repos
            .iter()
            .map(|repo| {
                let count = batched_prs.get(repo).map(|prs| prs.len()).unwrap_or(0);
                (repo.clone(), count)
            })
            .collect();
        let (_, ufr_scopes) = probe_failure_review_scopes();

        // Open items plus every rejected item (the digest lists all CTO rejections).
        let work_items = crate::work_index::all_items(&self.db).await?;

        let mut waiting_on_founder: Vec<Value> = Vec::new();
        let mut active_work_lines: Vec<String> = Vec::new();
        let mut rejected_work_lines: Vec<String> = Vec::new();

        for w in &work_items {
            let status = w
                .record
                .get("work_status")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let id = w
                .record
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let title = w.record.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let owner = w
                .record
                .get("owner_agent")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let summary = w
                .record
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            match status {
                "waiting_on_founder" => {
                    waiting_on_founder.push(json!({
                        "item_id": id,
                        "title": title,
                        "summary": summary,
                        "owner_agent": owner,
                    }));
                }
                "active" | "cto_review" => {
                    active_work_lines
                        .push(format!("- **{}** (`{}`, owner `{}`)", title, status, owner));
                }
                "rejected" => {
                    let reason = w
                        .record
                        .get("cto_notes")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    rejected_work_lines
                        .push(format!("- **{}** — blocked by CTO: {}", title, reason));
                }
                _ => {}
            }
        }

        if !apps.degraded.is_empty() {
            waiting_on_founder.push(json!({
                "item_id": "ops-degraded-apps",
                "title": format!("Inspect degraded LastDB app(s): {}", apps.degraded.join(", ")),
                "summary": "Detected non-current state on active installed app(s).",
                "owner_agent": "AppEcosystemGuardian",
            }));
        }

        let pr_counts_refs: Vec<(&str, usize)> = dynamic_pr_counts
            .iter()
            .map(|(r, c)| (r.as_str(), *c))
            .collect();
        let total_open_prs: usize = pr_counts_refs.iter().map(|(_, c)| *c).sum();

        let overall_health = if !node.serving || !apps.degraded.is_empty() {
            "degraded"
        } else if !waiting_on_founder.is_empty() || !papercuts.high_sev_items.is_empty() {
            "attention"
        } else {
            "healthy"
        };

        let headline = format!(
            "Node serving {} (sync: {}) · {} agents active · {} apps healthy · {} open PRs · {} open papercuts · {} waiting on Founder",
            node.build,
            node.cloud_sync,
            agents.len(),
            apps.active_healthy.len(),
            total_open_prs,
            papercuts.open_total,
            waiting_on_founder.len()
        );

        let waiting_md = if waiting_on_founder.is_empty() {
            "- None — all active workflows are unblocked.".to_string()
        } else {
            waiting_on_founder
                .iter()
                .map(|w| {
                    format!(
                        "- **{}** (`{}`): {}",
                        w.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        w.get("item_id").and_then(|v| v.as_str()).unwrap_or(""),
                        w.get("summary").and_then(|v| v.as_str()).unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let pr_lines_md = if dynamic_pr_counts.is_empty() {
            "- No external GitHub repositories assigned yet (use `+ Hire` to assign repositories)."
                .to_string()
        } else {
            dynamic_pr_counts
                .iter()
                .map(|(r, c)| format!("- `{}`: **{}** open PR(s)", r, c))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let body_md = format!(
            "# LastCorp Daily Executive Briefing — {}\n\n\
             **Compiled at**: `{}` by `{}` · **Posture**: `{}`\n\n\
             ## 1. System & Infrastructure Pulse (Proof-by-Signal)\n\
             - **Primary LastDB Node**: serving `{}` · uptime `{}h` · cloud sync `{}` · `{}` completed socket ops (slowest `{:.1}ms`)\n\
             - **Installed App Registry**: `{}` apps active & current ({}); inactive: `{}`\n\
             - **Monitored Failure Scopes**: `{}`\n\
             - **Papercut Backlog**: `{}` open (`{}` P0/P1) · `{}` fixed/verified\n\n\
             ## 2. Open Pull Requests by Repository\n{}\n\n\
             ## 3. Company Initiatives & CTO Governance\n\
             ### Active Initiatives\n{}\n\n\
             ### CTO Contract Rejections\n{}\n\n\
             ## 4. Waiting on Founder\n{}",
            today,
            now,
            actor,
            overall_health.to_uppercase(),
            node.build,
            node.uptime_secs / 3600,
            node.cloud_sync,
            node.total_requests,
            node.slowest_ms,
            apps.active_healthy.len(),
            apps.active_healthy.join(", "),
            apps.intentionally_inactive.join(", "),
            ufr_scopes,
            papercuts.open_total,
            papercuts.high_sev_items.len(),
            papercuts.fixed_or_verified,
            pr_lines_md,
            if active_work_lines.is_empty() {
                "- No active initiatives queued.".to_string()
            } else {
                active_work_lines.join("\n")
            },
            if rejected_work_lines.is_empty() {
                "- Zero contract violations.".to_string()
            } else {
                rejected_work_lines.join("\n")
            },
            waiting_md
        );

        let metrics = metrics_summary_json(&node, &apps, &papercuts, &pr_counts_refs, ufr_scopes);
        let metrics_str = serde_json::to_string(&metrics).unwrap_or_else(|_| "{}".to_string());
        let waiting_str =
            serde_json::to_string(&waiting_on_founder).unwrap_or_else(|_| "[]".to_string());

        let record = json!({
            "digest_date": today,
            "headline": headline,
            "overall_health": overall_health,
            "compiled_by": actor,
            "body_markdown": body_md,
            "metrics_json": metrics_str,
            "waiting_on_founder_json": waiting_str,
            "compiled_at": now,
        });

        let content_fingerprint = digest_content_fingerprint(&record);
        let is_unchanged_duplicate = !is_explicit_founder
            && prior_fingerprint.as_deref() == Some(content_fingerprint.as_str());
        if let Ok(mut guard) = coo_digest_cooldown_state().lock() {
            *guard = Some((Instant::now(), content_fingerprint));
        }

        self.db
            .upsert_with(SCHEMA_DAILY_DIGEST, &today, None, |_| record.clone())
            .await?;

        let mut latest_rec = record.clone();
        latest_rec["digest_date"] = json!("LATEST");
        self.db
            .upsert_with(SCHEMA_DAILY_DIGEST, "LATEST", None, |_| latest_rec.clone())
            .await?;

        if !is_unchanged_duplicate {
            self.log_ledger(
                actor,
                "DIGEST_COMPILED",
                &today,
                "ok",
                &format!(
                    "Compiled Daily Executive Digest for {}: {}",
                    today, headline
                ),
                metrics,
            )
            .await?;
        }

        Ok(record)
    }

    /// Direct conversation with ANY agent (`CEO`, `CTO`, `COO`, or any Guardian).
    /// Executes actionable commands immediately on LastDB and answers grounded in the agent's live memory & telemetry.
    pub async fn talk_to_agent(
        &self,
        agent_id: &str,
        user_message: &str,
        use_llm_override: bool,
    ) -> Result<Value, LastDbError> {
        let Some(state_rec) = self.db.read_one(SCHEMA_AGENT_STATE, agent_id, None).await? else {
            return Err(LastDbError {
                status: 404,
                code: "agent_not_found".to_string(),
                message: format!("agent '{}' is not registered in LastCorporation", agent_id),
                index: None,
                reason: None,
            });
        };
        if crate::agent_tools::is_managed_agent(&state_rec.record) {
            return Err(managed_runtime_error(agent_id));
        }

        let thread_id = format!("founder--{}", agent_id);
        let msg_trimmed = user_message.trim();
        let (turn_gen, mut cancel_rx) = self.begin_chat_turn(agent_id).await;

        // 1. Persist Founder's message in the agent's CommMessage inbox immediately so
        //    even if a subsequent message interrupts this turn, the full sequence is preserved.
        if let Err(e) = self
            .post_message(
                agent_id,
                &thread_id,
                "FOUNDER",
                agent_id,
                "chat",
                "Founder Direct Message",
                msg_trimmed,
                "processed",
                "",
            )
            .await
        {
            self.finish_chat_turn(agent_id, turn_gen).await;
            return Err(e);
        }

        let turn_outcome = tokio::select! {
            biased;
            _ = cancel_rx.changed() => None,
            res = self.compute_and_persist_agent_chat_reply(
                agent_id,
                state_rec,
                &thread_id,
                msg_trimmed,
                use_llm_override,
            ) => Some(res),
        };
        self.finish_chat_turn(agent_id, turn_gen).await;

        match turn_outcome {
            Some(res) => res,
            None => {
                let thread_msgs = self
                    .db
                    .read_range(SCHEMA_COMM_MESSAGE, &thread_id, None, Some("thread_id"), 50)
                    .await
                    .unwrap_or_default();
                Ok(json!({
                    "agent_id": agent_id,
                    "interrupted": true,
                    "reply": Value::Null,
                    "thread": thread_msgs.into_iter().map(|r| r.record).collect::<Vec<_>>(),
                }))
            }
        }
    }

    async fn compute_and_persist_agent_chat_reply(
        &self,
        agent_id: &str,
        state_rec: StoredRecord,
        thread_id: &str,
        msg_trimmed: &str,
        use_llm_override: bool,
    ) -> Result<Value, LastDbError> {
        let cfg = self
            .db
            .read_one(SCHEMA_COMPANY_CONFIG, "settings", None)
            .await?;
        let credit_mode = cfg
            .as_ref()
            .and_then(|c| c.record.get("credit_mode").and_then(|v| v.as_str()))
            .unwrap_or("lean")
            .to_string();
        let llm_active = use_llm_override || credit_mode == "balanced" || credit_mode == "full";

        // 2. Check for explicit prefix commands (or deterministic lean-mode shortcuts) first.
        // When `llm_active` is true, natural-language requests go through the LLM with structured
        // `[[SELF_LOOP]]` / `[[WAKE_ME]]` / `[[SET_AUTONOMY]]` / `[[RETRY_WORK]]` / `[[DISPATCH_WORK]]` directives!
        let lower = msg_trimmed.to_ascii_lowercase();
        let mut action_taken: Option<String> = None;

        if agent_id == "CEO" {
            if lower.starts_with("hire ")
                || lower.starts_with("hire guardian")
                || (!llm_active
                    && (lower.contains("create agent")
                        || lower.contains("add agent")
                        || lower.contains("add guardian")
                        || lower.contains("spin up")))
            {
                let domain = extract_domain_from_text(msg_trimmed);
                let spec = default_guardian_spec_for_domain(&domain);
                let hired_id = spec.agent_id.clone();
                let hired_repos = spec.owned_repos.clone();
                self.hire_agent(spec, "CEO").await?;
                let slug_part = domain
                    .trim()
                    .rsplit('/')
                    .next()
                    .unwrap_or(&domain)
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>()
                    .trim_matches('-')
                    .to_string();
                if !slug_part.is_empty() {
                    let hire_work_id = format!("hire-{}-guardian", slug_part);
                    let _ = self
                        .act_on_work_item(
                            &hire_work_id,
                            "complete",
                            Some("Hired via CEO chat".to_string()),
                        )
                        .await;
                }
                action_taken = Some(format!(
                    "Done — I created and started **`{}`** in `{}` and spawned its live Tokio loop (owning `{}`). Its initial domain probe has already written to `{}/working-memory`.",
                    hired_id,
                    SCHEMA_AGENT_REGISTRY,
                    hired_repos.join(", "),
                    hired_id
                ));
            } else if !llm_active
                && (lower.contains("self-improve")
                    || lower.contains("self improve")
                    || lower.contains("recursive")
                    || lower.contains("improve ui")
                    || lower.contains("improve last-corp"))
            {
                match crate::autonomy::run_ceo_recursive_self_improvement(self, true).await? {
                    Some(rec) => {
                        let wid = rec.get("item_id").and_then(|v| v.as_str()).unwrap_or("");
                        let wtitle = rec.get("title").and_then(|v| v.as_str()).unwrap_or("");
                        action_taken = Some(format!(
                            "Initiated **{}** (`{}`) and dispatched **`LastCorpGuardian`** in an isolated worktree. Watch its live 5-stage progress in the **Work** tab!",
                            wtitle, wid
                        ));
                    }
                    None => {
                        action_taken = Some(
                            "A `last-corp` self-improvement iteration is already running in flight — waiting for it to pass `node --check` + `cargo build` and merge to `main` first."
                                .to_string(),
                        );
                    }
                }
            } else if !llm_active
                && lower.contains("retry")
                && (lower.contains("papercut")
                    || lower.contains("failed")
                    || lower.contains("blocked"))
            {
                let all_w = crate::work_index::open_items(&self.db).await?;
                let mut requeued = Vec::new();
                let now_iso = now_rfc3339();
                for w in all_w {
                    let iid = w
                        .record
                        .get("item_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let st = w
                        .record
                        .get("work_status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if iid.starts_with("pc-") && st == "needs_attention" {
                        let _ = self
                            .db
                            .upsert_with(SCHEMA_WORK_ITEM, &iid, None, |cur| {
                                let mut r =
                                    cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                                r["work_status"] = json!("active");
                                r["updated_at"] = json!(now_iso);
                                r
                            })
                            .await;
                        let _ = self
                            .db
                            .upsert_with(SCHEMA_WORKER_RUN, &iid, None, |cur| {
                                let mut r =
                                    cur.map(|c| c.record.clone()).unwrap_or_else(|| json!({}));
                                r["exec_stage"] = json!("queued");
                                r["last_error"] = json!("");
                                r["updated_at"] = json!(now_iso);
                                r
                            })
                            .await;
                        requeued.push(iid);
                    }
                }
                action_taken = Some(if requeued.is_empty() {
                    "No `pc-*` papercut work items are currently in `needs_attention`.".to_string()
                } else {
                    format!(
                        "Re-queued **{}** previously stalled papercut initiative(s) (`{}`) back to `active` so their Domain Guardians dispatch fresh isolated worktree workers.",
                        requeued.len(),
                        requeued.join("`, `")
                    )
                });
            } else if lower.starts_with("feature:")
                || lower.starts_with("propose:")
                || lower.starts_with("deliver:")
                || lower.starts_with("build:")
            {
                let body_part = msg_trimmed
                    .splitn(2, ':')
                    .nth(1)
                    .unwrap_or(msg_trimmed)
                    .trim();
                let domain = extract_domain_from_text(body_part);
                let created = self
                    .create_work_item(NewWorkRequest {
                        title: body_part.to_string(),
                        work_kind: "feature".to_string(),
                        domain: domain.clone(),
                        summary: format!("Founder directive via CEO CommLink: {}", body_part),
                        validation_signal: format!(
                            "Live CI / operational signal verified in {}",
                            domain
                        ),
                        requested_by: "FOUNDER".to_string(),
                        owner_agent: None,
                        auto_execute: true,
                    })
                    .await?;
                let wi_id = created
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let verdict = created
                    .get("cto_verdict")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let owner = created
                    .get("owner_agent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                action_taken = Some(format!(
                    "Logged initiative **`{}`**, routed it through `CTO` contract verification (`verdict: {}`), and assigned **`{}`** to drive execution.",
                    wi_id, verdict, owner
                ));
            }
        } else if !llm_active
            && agent_id == "COO"
            && (lower.contains("compile") || lower.contains("digest") || lower.contains("report"))
        {
            let digest = self.compile_daily_digest("COO").await?;
            let headline = digest
                .get("headline")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            action_taken = Some(format!(
                "Compiled fresh `DailyDigest` for **`{}`** into LastDB:\n\n> {}",
                today_ymd(),
                headline
            ));
        } else if !llm_active
            && agent_id == "CTO"
            && (lower.contains("audit") || lower.contains("review"))
        {
            let res = self.run_cto_cycle(true).await?;
            let sum = res.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            action_taken = Some(format!(
                "Completed fresh architectural & socket-ops audit:\n\n> {}",
                sum
            ));
        } else if lower.starts_with("goal:") || lower.starts_with("update goal:") {
            let new_goal = msg_trimmed
                .splitn(2, ':')
                .nth(1)
                .unwrap_or(msg_trimmed)
                .trim();
            let cur_goals = self
                .db
                .read_one(SCHEMA_AGENT_DOC, agent_id, Some("goals"))
                .await?
                .and_then(|r| {
                    r.record
                        .get("body_markdown")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_default();
            let updated_body = format!(
                "{}\n\n### Founder Directive ({})\n- {}",
                cur_goals,
                now_rfc3339(),
                new_goal
            );
            self.upsert_doc(
                agent_id,
                "goals",
                &format!("{} — Goals & Charter", agent_id),
                "goals",
                &updated_body,
                "FOUNDER",
            )
            .await?;
            action_taken = Some(format!(
                "Updated `{}/goals` in LastDB with your directive: *\"{}\"*. Running a fresh domain cycle now.",
                agent_id, new_goal
            ));
            let _ = self.run_single_agent_cycle(agent_id, true).await;
        } else if !llm_active
            && (lower.contains("check now")
                || lower.contains("run now")
                || lower.contains("refresh"))
        {
            let res = self.run_single_agent_cycle(agent_id, true).await?;
            let sum = res.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            action_taken = Some(format!("Executed live domain probe:\n\n> {}", sum));
        }

        // Refresh state & working memory after any action.
        let latest_state = self
            .db
            .read_one(SCHEMA_AGENT_STATE, agent_id, None)
            .await?
            .unwrap_or(state_rec);
        let docs = self
            .db
            .read_range(SCHEMA_AGENT_DOC, agent_id, None, None, 20)
            .await?;
        let recent_actions = self
            .db
            .read_range(SCHEMA_ACTION_LEDGER, agent_id, None, Some("actor_id"), 8)
            .await?;

        let reply_text = if let Some(direct) = action_taken {
            direct
        } else {
            let grounding = self
                .collect_live_grounding_snapshot(agent_id, &latest_state.record)
                .await;
            if llm_active {
                let is_quick_status_query = lower.contains("24h brief")
                    || lower.contains("what's stuck")
                    || lower.contains("whats stuck")
                    || lower.contains("next priorities")
                    || lower.contains("stuck on")
                    || lower.contains("quick")
                    || lower.contains("summary");
                let tier = if !is_quick_status_query && (agent_id == "CEO" || agent_id == "CTO") {
                    if credit_mode == "full" {
                        "hard"
                    } else {
                        "normal"
                    }
                } else {
                    "fast"
                };
                let dispatch_timeout_ms = if is_quick_status_query {
                    35_000
                } else {
                    65_000
                };
                let prior_thread = self
                    .db
                    .read_range(SCHEMA_COMM_MESSAGE, thread_id, None, Some("thread_id"), 12)
                    .await
                    .unwrap_or_default();

                // Detect if Founder explicitly asked `agent_id` to consult/ask a colleague (e.g. "Can you ask the CTO?").
                let mut consulted_peers: Vec<(String, String, String)> = Vec::new();
                if let Some(explicit_peer) = detect_explicit_peer_consult_target(
                    agent_id,
                    msg_trimmed,
                    &grounding.active_agent_ids,
                ) {
                    let consult_q = build_consult_question_from_thread(
                        &prior_thread,
                        msg_trimmed,
                        &explicit_peer,
                    );
                    if let Ok(peer_ans) = self
                        .consult_peer_agent(agent_id, &explicit_peer, &consult_q)
                        .await
                    {
                        consulted_peers.push((explicit_peer, consult_q, peer_ans));
                    }
                }

                let context_prompt = self
                    .build_live_agent_chat_prompt(
                        agent_id,
                        &latest_state.record,
                        &docs,
                        &recent_actions,
                        &prior_thread,
                        &consulted_peers,
                        &grounding,
                        msg_trimmed,
                    )
                    .await;
                match self
                    .router
                    .dispatch(agent_id, tier, &context_prompt, dispatch_timeout_ms)
                    .await
                {
                    Ok(mut route_res) => {
                        // Also support autonomous agent-initiated `[[CONSULT: <AGENT_ID> | <QUESTION>]]` directives!
                        let auto_consults = parse_consult_directives(&route_res.reply, agent_id);
                        if !auto_consults.is_empty() && consulted_peers.is_empty() {
                            for (peer_id, peer_q) in auto_consults.into_iter().take(2) {
                                if let Ok(peer_ans) =
                                    self.consult_peer_agent(agent_id, &peer_id, &peer_q).await
                                {
                                    consulted_peers.push((peer_id, peer_q, peer_ans));
                                }
                            }
                            if !consulted_peers.is_empty() {
                                let followup_prompt = self
                                    .build_live_agent_chat_prompt(
                                        agent_id,
                                        &latest_state.record,
                                        &docs,
                                        &recent_actions,
                                        &prior_thread,
                                        &consulted_peers,
                                        &grounding,
                                        msg_trimmed,
                                    )
                                    .await;
                                if let Ok(second_res) = self
                                    .router
                                    .dispatch(agent_id, tier, &followup_prompt, 65_000)
                                    .await
                                {
                                    route_res = second_res;
                                }
                            }
                        }

                        let raw_no_consult = strip_consult_directives(route_res.reply.trim());
                        let (clean_reply, directives) =
                            crate::schedules::parse_agent_directives(&raw_no_consult);
                        let directive_receipts = crate::schedules::execute_agent_directives(
                            self,
                            agent_id,
                            &directives,
                            false,
                        )
                        .await;
                        let directive_note = if directive_receipts.is_empty() {
                            String::new()
                        } else {
                            format!("{} · ", directive_receipts.join(" · "))
                        };
                        let consult_note = if consulted_peers.is_empty() {
                            String::new()
                        } else {
                            let names: Vec<&str> =
                                consulted_peers.iter().map(|(p, _, _)| p.as_str()).collect();
                            format!("consulted `{}` via CommMessage · ", names.join("`, `"))
                        };
                        let badge = if route_res.failover_occurred {
                            format!(
                                "{}{}routed via `{} / {}` · failover · `{}ms`",
                                directive_note,
                                consult_note,
                                route_res.selected_provider,
                                route_res.selected_model,
                                route_res.latency_ms
                            )
                        } else {
                            format!(
                                "{}{}routed via `{} / {}` · `{}ms`",
                                directive_note,
                                consult_note,
                                route_res.selected_provider,
                                route_res.selected_model,
                                route_res.latency_ms
                            )
                        };
                        format!("{}\n\n*({})*", clean_reply, badge)
                    }
                    Err(_) => {
                        format!(
                            "{}\n\n*(all LLM providers out of credits — answered via deterministic LastDB state)*",
                            synthesize_grounded_reply(
                                agent_id,
                                &latest_state.record,
                                &docs,
                                &recent_actions,
                                Some(&grounding),
                                msg_trimmed,
                            )
                        )
                    }
                }
            } else {
                synthesize_grounded_reply(
                    agent_id,
                    &latest_state.record,
                    &docs,
                    &recent_actions,
                    Some(&grounding),
                    msg_trimmed,
                )
            }
        };

        // 3. Persist agent's reply in CommMessage + log interaction to ActionLedger.
        self.post_message(
            "FOUNDER",
            thread_id,
            agent_id,
            "FOUNDER",
            "reply",
            &format!("Reply from {}", agent_id),
            &reply_text,
            "unread",
            "",
        )
        .await?;

        self.log_ledger(
            agent_id,
            "FOUNDER_CHAT_REPLY",
            "FOUNDER",
            "ok",
            &format!(
                "Replied to Founder query ('{}')",
                truncate_str(msg_trimmed, 72)
            ),
            json!({ "agent_id": agent_id, "query": msg_trimmed }),
        )
        .await?;

        let thread_msgs = self
            .db
            .read_range(SCHEMA_COMM_MESSAGE, thread_id, None, Some("thread_id"), 50)
            .await?;

        Ok(json!({
            "agent_id": agent_id,
            "reply": reply_text,
            "thread": thread_msgs.into_iter().map(|r| r.record).collect::<Vec<_>>(),
        }))
    }

    /// Live inter-agent consultation: `asker_id` sends a real `CommMessage` question to `peer_id`,
    /// `peer_id` answers using its full domain docs (plus `GLOBAL` contracts for `CTO`), and the
    /// reply is persisted back into `asker_id`'s `CommMessage` inbox + `ActionLedger`.
    pub async fn consult_peer_agent(
        &self,
        asker_id: &str,
        peer_id: &str,
        question: &str,
    ) -> Result<String, LastDbError> {
        let Some(peer_state) = self.db.read_one(SCHEMA_AGENT_STATE, peer_id, None).await? else {
            return Err(LastDbError {
                status: 404,
                code: "peer_not_found".to_string(),
                message: format!("colleague agent '{}' is not registered", peer_id),
                index: None,
                reason: None,
            });
        };

        if crate::agent_tools::is_managed_agent(&peer_state.record) {
            return Err(managed_runtime_error(peer_id));
        }

        let inter_thread = format!("consult--{}--{}", asker_id, peer_id);
        let _ = self
            .post_message(
                peer_id,
                &inter_thread,
                asker_id,
                peer_id,
                "consult_request",
                &format!("Consultation from {}", asker_id),
                question,
                "processed",
                "",
            )
            .await;

        let (peer_docs_res, global_docs_res, peer_actions_res, peer_open_items_res) = tokio::join!(
            self.db
                .read_range(SCHEMA_AGENT_DOC, peer_id, None, None, 20),
            self.db
                .read_range(SCHEMA_AGENT_DOC, "GLOBAL", None, None, 20),
            self.db
                .read_range(SCHEMA_ACTION_LEDGER, peer_id, None, Some("actor_id"), 10),
            crate::work_index::owner_open_items(&self.db, peer_id),
        );

        let mut combined_docs = peer_docs_res.unwrap_or_default();
        if peer_id == "CTO" {
            combined_docs.extend(global_docs_res.unwrap_or_default());
        }
        let peer_actions = peer_actions_res.unwrap_or_default();

        let peer_open_items = peer_open_items_res.unwrap_or_default();
        let held_item_ids: Vec<&str> = peer_open_items
            .iter()
            .map(crate::work_index::item_id)
            .collect();
        let held_runs = crate::work_index::worker_runs_for(&self.db, &held_item_ids)
            .await
            .unwrap_or_default();
        let held_work_summary =
            held_work_risk_summary(&peer_open_items, &held_runs, now_epoch_ms() / 1000);

        let peer_prompt = format!(
            "You are `{}` in The Last Corporation. Your colleague `{}` is consulting you live on behalf of the Founder.\n\
             Answer `{}`'s question directly, accurately, and concisely using ONLY your real documents, contracts, and telemetry below.\n\n\
             HELD WORK ITEMS WITH BLOCKERS OR STALE ACTIVITY (bounded):\n{}\n\n\
             {}",
            peer_id,
            asker_id,
            asker_id,
            held_work_summary,
            build_agent_context_prompt(peer_id, &peer_state.record, &combined_docs, &peer_actions, question)
        );

        let answer = match self
            .router
            .dispatch(peer_id, "fast", &peer_prompt, 50_000)
            .await
        {
            Ok(res) => res.reply.trim().to_string(),
            Err(_) => format!(
                "{}\n\n**Held Work Items (blocked/stale)**:\n{}",
                synthesize_grounded_reply(
                    peer_id,
                    &peer_state.record,
                    &combined_docs,
                    &peer_actions,
                    None,
                    question,
                ),
                held_work_summary
            ),
        };

        let _ = self
            .post_message(
                asker_id,
                &inter_thread,
                peer_id,
                asker_id,
                "consult_reply",
                &format!("Consultation Reply from {}", peer_id),
                &answer,
                "processed",
                "",
            )
            .await;

        let _ = self
            .log_ledger(
                asker_id,
                "INTER_AGENT_CONSULT",
                peer_id,
                "ok",
                &format!(
                    "`{}` consulted `{}` ('{}')",
                    asker_id,
                    peer_id,
                    truncate_str(question, 68)
                ),
                json!({
                    "from": asker_id,
                    "to": peer_id,
                    "question": question,
                    "reply_preview": truncate_str(&answer, 240),
                }),
            )
            .await;

        Ok(answer)
    }

    async fn collect_live_grounding_snapshot(
        &self,
        agent_id: &str,
        agent_state: &Value,
    ) -> LiveGroundingSnapshot {
        let is_executive = matches!(agent_id, "CEO" | "COO" | "CTO");
        let owned_repos: Vec<String> = agent_state
            .get("owned_repos_json")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default();

        let (
            all_states_res,
            all_work_res,
            global_docs_res,
            shipped_res,
            surfaces,
            kpi_targets_res,
            papercuts,
            apps,
            project_register,
            north_stars,
            quota,
            aut_st,
        ) = tokio::join!(
            self.db.read_all_in_schema(SCHEMA_AGENT_STATE),
            crate::work_index::all_items(&self.db),
            self.db
                .read_range(SCHEMA_AGENT_DOC, "GLOBAL", None, None, 20),
            crate::shipped::collect_shipped_report(&self.db),
            crate::rollout_chains::read_live_alert_matrix(&self.db),
            crate::kpi_targets::read_kpi_targets(&self.db),
            probe_papercuts(),
            probe_lastdb_apps(),
            probe_project_register(),
            crate::north_star::list_north_stars(&self.db),
            crate::github_budget::get_rate_limit_snapshot(),
            crate::autonomy::read_autonomy_state(&self.db),
        );

        let all_states = all_states_res.unwrap_or_default();
        let all_work = all_work_res.unwrap_or_default();
        let global_docs = global_docs_res.unwrap_or_default();
        let work_ids: Vec<&str> = all_work.iter().map(crate::work_index::item_id).collect();
        let runs_map: HashMap<String, Value> =
            crate::work_index::worker_runs_for(&self.db, &work_ids)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(id, r)| (id, r.record))
                .collect();

        // Collect concrete repos for live GitHub open PR lookup (batched, GraphQL-cached).
        let mut target_repos: Vec<String> = Vec::new();
        if is_executive {
            for st in &all_states {
                let repos: Vec<String> = st
                    .record
                    .get("owned_repos_json")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                for r in repos {
                    if r.contains('/') && !r.contains('*') && !target_repos.contains(&r) {
                        target_repos.push(r);
                    }
                }
            }
        } else {
            for r in &owned_repos {
                if r.contains('/') && !r.contains('*') && !target_repos.contains(r) {
                    target_repos.push(r.clone());
                }
            }
        }
        let live_repo_prs = probe_github_prs_batched(&target_repos).await;

        let now_secs = now_epoch_secs();
        let open_only: Vec<StoredRecord> = all_work
            .iter()
            .filter(|w| work_item_is_active(&w.record))
            .cloned()
            .collect();
        let roi_summary = crate::autonomy::summarize_subsystem_effectiveness(&open_only, &aut_st);
        let kpi_targets = kpi_targets_res.unwrap_or_default();
        let scorecard =
            crate::kpi_targets::evaluate_kpi_scorecard(&kpi_targets, &open_only, &papercuts, &apps);

        let shipped_summary_json = match &shipped_res {
            Ok(rep) => serde_json::to_string_pretty(&rep["summary"]).unwrap_or_default(),
            Err(_) => "{}".to_string(),
        };

        // 1. 24h Actual Merged PRs & Self-Upgrades (strictly distinct from PR reviews)
        let mut merged_24h = Vec::new();
        let mut merged_older = Vec::new();
        let mut recent_reviews = Vec::new();
        let mut company_24h_merges_total = 0usize;

        if let Ok(rep) = &shipped_res {
            if let Some(arr) = rep.get("deliveries").and_then(Value::as_array) {
                for d in arr {
                    let kind = d.get("kind").and_then(Value::as_str).unwrap_or("");
                    let category = d.get("category").and_then(Value::as_str).unwrap_or("");
                    let actor = d.get("actor").and_then(Value::as_str).unwrap_or("");
                    let domain = d.get("domain").and_then(Value::as_str).unwrap_or("");
                    let title = d.get("title").and_then(Value::as_str).unwrap_or("");
                    let pr_url = d.get("pr_url").and_then(Value::as_str).unwrap_or("");
                    let sha = d.get("commit_sha").and_then(Value::as_str).unwrap_or("");
                    let badge = d.get("badge").and_then(Value::as_str).unwrap_or("");
                    let ts_str = d.get("timestamp").and_then(Value::as_str).unwrap_or("");
                    let ts_epoch = d
                        .get("timestamp_epoch")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let details = d.get("details").and_then(Value::as_str).unwrap_or("");
                    let in_24h = ts_epoch > 0 && now_secs.saturating_sub(ts_epoch) <= 86_400;
                    let belongs = is_executive
                        || actor == agent_id
                        || repo_matches_owned(domain, agent_id, &owned_repos);

                    if matches!(kind, "external_pr_merged" | "self_upgrade") {
                        if in_24h {
                            company_24h_merges_total += 1;
                        }
                        if !belongs {
                            continue;
                        }
                        let age_lbl = if ts_epoch > 0 {
                            format_duration_human(now_secs.saturating_sub(ts_epoch))
                        } else {
                            ts_str.to_string()
                        };
                        let loc = if !pr_url.is_empty() {
                            format!("PR: {}", pr_url)
                        } else if !sha.is_empty() {
                            format!("Commit: `{}`", sha)
                        } else {
                            "merged".to_string()
                        };
                        let line = format!(
                            "- [{}] `{}` | Guardian: `{}` | {} | {} ago | {}{}",
                            badge,
                            domain,
                            actor,
                            loc,
                            age_lbl,
                            truncate_str(title, 110),
                            if details.is_empty() {
                                String::new()
                            } else {
                                format!(" — {}", truncate_str(&details.replace('\n', " "), 140))
                            }
                        );
                        if in_24h {
                            merged_24h.push(line);
                        } else if merged_older.len() < 6 {
                            merged_older.push(line);
                        }
                    } else if category == "pr_review" && belongs && recent_reviews.len() < 10 {
                        let verdict = d.get("verdict").and_then(Value::as_str).unwrap_or("");
                        let age_lbl = if ts_epoch > 0 {
                            format!(
                                "{} ago",
                                format_duration_human(now_secs.saturating_sub(ts_epoch))
                            )
                        } else {
                            ts_str.to_string()
                        };
                        recent_reviews.push(format!(
                            "- [{}] `{}` | PR: {} | Auditor: `{}` | Verdict: `{}` | {} | {}",
                            badge,
                            domain,
                            pr_url,
                            actor,
                            verdict,
                            age_lbl,
                            truncate_str(title, 100)
                        ));
                    }
                }
            }
        }

        // 2. Active / Queued / Paused / Open-PR WorkItems with exact stage duration & errors
        let mut open_prs = Vec::new();
        let mut seen_pr_urls: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut active_or_queued = Vec::new();
        let mut paused_or_waiting = Vec::new();
        let mut recent_rejected = Vec::new();

        let mut sorted_work: Vec<&Value> = all_work.iter().map(|w| &w.record).collect();
        sorted_work.sort_by(|a, b| {
            let ua = a.get("updated_at").and_then(Value::as_str).unwrap_or("");
            let ub = b.get("updated_at").and_then(Value::as_str).unwrap_or("");
            ub.cmp(ua)
        });

        for w in sorted_work {
            let iid = w.get("item_id").and_then(Value::as_str).unwrap_or("");
            let kind = w.get("work_kind").and_then(Value::as_str).unwrap_or("");
            if iid.is_empty() || kind == "hiring_proposal" {
                continue;
            }
            let title = w.get("title").and_then(Value::as_str).unwrap_or("");
            let domain = w.get("domain").and_then(Value::as_str).unwrap_or("");
            let owner = w.get("owner_agent").and_then(Value::as_str).unwrap_or("");
            let req_by = w.get("requested_by").and_then(Value::as_str).unwrap_or("");
            let raw_status = w.get("work_status").and_then(Value::as_str).unwrap_or("");
            let cto_notes = w.get("cto_notes").and_then(Value::as_str).unwrap_or("");

            let belongs = is_executive
                || owner == agent_id
                || (req_by == agent_id && !owner.is_empty())
                || repo_matches_owned(domain, agent_id, &owned_repos);
            if !belongs {
                continue;
            }

            let empty_run = json!({});
            let run = runs_map.get(iid).unwrap_or(&empty_run);
            let pr_url = run.get("pr_url").and_then(Value::as_str).unwrap_or("");
            let last_err = run
                .get("last_error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let sig_out = run
                .get("signal_output")
                .and_then(Value::as_str)
                .unwrap_or("");
            let worker_summary = run
                .get("worker_summary")
                .and_then(Value::as_str)
                .unwrap_or("");

            let effective_status = if raw_status == "needs_attention" {
                crate::human_gates::classify_work_failure(last_err).0
            } else {
                raw_status
            };

            let stage_dur = crate::worker::current_stage_duration(w, run, now_secs);
            let stage_name = stage_dur
                .get("stage")
                .and_then(Value::as_str)
                .unwrap_or(effective_status);
            let age_str = stage_dur
                .get("duration_secs")
                .and_then(Value::as_u64)
                .map(format_duration_human)
                .unwrap_or_else(|| "unknown".to_string());
            let aging_tag = if stage_dur
                .get("is_aging")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                " [AGING]"
            } else {
                ""
            };
            let detail_excerpt = if !worker_summary.is_empty() {
                truncate_str(&worker_summary.replace('\n', " "), 200)
            } else {
                truncate_str(&cto_notes.replace('\n', " "), 180)
            };

            match effective_status {
                "completed" => {}
                "pr_open" => {
                    if !pr_url.is_empty() {
                        seen_pr_urls.insert(pr_url.to_string());
                    }
                    open_prs.push(format!(
                        "- [PR OPEN] `{}` | Repo: `{}` | Owner: `{}` | Stage: `{}` ({}){} | PR: {} | Signal: {} | Title: {}",
                        iid,
                        domain,
                        owner,
                        stage_name,
                        age_str,
                        aging_tag,
                        if pr_url.is_empty() { "pending URL" } else { pr_url },
                        truncate_str(sig_out, 120),
                        truncate_str(title, 100)
                    ));
                }
                "agent_paused" | "waiting_on_founder" | "needs_attention" => {
                    let err_txt = if !last_err.is_empty() {
                        truncate_str(&last_err.replace('\n', " "), 220)
                    } else if !cto_notes.is_empty() {
                        truncate_str(&cto_notes.replace('\n', " "), 180)
                    } else {
                        "none recorded".to_string()
                    };
                    paused_or_waiting.push(format!(
                        "- [{}] `{}` | Repo: `{}` | Owner: `{}` | Stage: `{}` ({}){} | Title: {} | Error/Note: {}",
                        effective_status.to_ascii_uppercase(),
                        iid,
                        domain,
                        owner,
                        stage_name,
                        age_str,
                        aging_tag,
                        truncate_str(title, 100),
                        err_txt
                    ));
                }
                "rejected" => {
                    if recent_rejected.len() < 5 {
                        let reason = if !last_err.is_empty() {
                            last_err
                        } else {
                            cto_notes
                        };
                        recent_rejected.push(format!(
                            "- [REJECTED] `{}` | Repo: `{}` | Owner: `{}` | Title: {} | Reason: {}",
                            iid,
                            domain,
                            owner,
                            truncate_str(title, 90),
                            truncate_str(&reason.replace('\n', " "), 140)
                        ));
                    }
                }
                _ => {
                    let err_note = if !last_err.is_empty() {
                        format!(
                            " | LastError: {}",
                            truncate_str(&last_err.replace('\n', " "), 140)
                        )
                    } else {
                        String::new()
                    };
                    active_or_queued.push(format!(
                        "- [{}] `{}` | Repo: `{}` | Owner: `{}` | Stage: `{}` ({}){}{} | Title: {} | Note: {}",
                        effective_status.to_ascii_uppercase(),
                        iid,
                        domain,
                        owner,
                        stage_name,
                        age_str,
                        aging_tag,
                        err_note,
                        truncate_str(title, 100),
                        detail_excerpt
                    ));
                }
            }
        }

        // Supplement with live GitHub open PRs on owned repos not already captured via WorkItems.
        for (repo, prs) in &live_repo_prs {
            for pr in prs {
                let url = format!("https://github.com/{}/pull/{}", repo, pr.number);
                if seen_pr_urls.contains(&url) {
                    continue;
                }
                let review_lbl = if pr.review_decision.is_empty() {
                    "REVIEW_PENDING"
                } else {
                    pr.review_decision.as_str()
                };
                open_prs.push(format!(
                    "- [LIVE GITHUB PR{} · {}] `{}#{}` | URL: {} | Branch: `{}` | Updated: {} | Title: {}",
                    if pr.is_draft { " · DRAFT" } else { "" },
                    review_lbl,
                    repo,
                    pr.number,
                    url,
                    pr.branch,
                    pr.updated_at,
                    truncate_str(&pr.title, 100)
                ));
            }
        }

        // 3. 5-Surface Production Alert Matrix
        let relevant_surfaces: Vec<&crate::rollout_chains::ProductionSurfaceStatus> =
            if is_executive || agent_id == "ObservabilityGuardian" {
                surfaces.iter().collect()
            } else {
                surfaces
                    .iter()
                    .filter(|s| {
                        s.owner_agent == agent_id
                            || repo_matches_owned(&s.repo, agent_id, &owned_repos)
                    })
                    .collect()
            };
        let total_healthy = surfaces.iter().filter(|s| s.healthy).count();
        let surfaces_block = if surfaces.is_empty() {
            "No production alert matrix snapshot recorded yet (`ObservabilityGuardian` has not run yet)."
                .to_string()
        } else if relevant_surfaces.is_empty() {
            format!(
                "Company-wide production surfaces: `{}/{}` healthy (no surfaces assigned directly to `{}`).",
                total_healthy,
                surfaces.len(),
                agent_id
            )
        } else {
            let lines: Vec<String> = relevant_surfaces
                .iter()
                .map(|s| {
                    format!(
                        "- [{}] `{}` ({}) | Owner: `{}` | Repo: `{}` | Checked: `{}` | {}",
                        if s.healthy { "HEALTHY" } else { "UNHEALTHY" },
                        s.surface_id,
                        s.name,
                        s.owner_agent,
                        s.repo,
                        s.checked_at,
                        truncate_str(&s.detail.replace('\n', " "), 120)
                    )
                })
                .collect();
            format!(
                "Production Surfaces (`{}/{}` healthy overall):\n{}",
                total_healthy,
                surfaces.len(),
                lines.join("\n")
            )
        };

        // 4. KPI Scorecard (`met` vs `GAP`)
        let owned_stalled_count = open_only
            .iter()
            .filter(|w| {
                w.record.get("owner_agent").and_then(Value::as_str) == Some(agent_id)
                    && matches!(
                        w.record.get("work_status").and_then(Value::as_str),
                        Some("needs_attention" | "waiting_on_founder" | "agent_paused")
                    )
            })
            .count();
        let kpi_lines: Vec<String> = scorecard
            .rows
            .iter()
            .filter(|row| {
                if is_executive {
                    return true;
                }
                match agent_id {
                    "AppEcosystemGuardian" => {
                        row.metric.contains("Papercut") || row.metric.contains("Apps")
                    }
                    "LastCorpGuardian" => {
                        row.metric.contains("RSI") || row.metric.contains("Stalled")
                    }
                    "LastDBGuardian" => {
                        row.metric.contains("Apps") || row.metric.contains("Stalled")
                    }
                    _ => row.metric.contains("Stalled"),
                }
            })
            .map(|row| {
                format!(
                    "- [{}] {}: actual `{}` (target `{}`)",
                    if row.met { "met" } else { "GAP" },
                    row.metric,
                    row.actual,
                    row.target_desc
                )
            })
            .collect();
        let kpi_block = format!(
            "Company KPI Scorecard (`{}/{}` met, evaluated `{}`):\n{}{}",
            scorecard.met_count,
            scorecard.total_count,
            scorecard.evaluated_at,
            if kpi_lines.is_empty() {
                "- All company KPI rows summarized above.".to_string()
            } else {
                kpi_lines.join("\n")
            },
            if !is_executive {
                format!(
                    "\n- Domain Owned Paused/Stalled Work Items: `{}`",
                    owned_stalled_count
                )
            } else {
                String::new()
            }
        );

        // 5. North-Star Progress
        let relevant_ns: Vec<&crate::north_star::NorthStarGoal> = if is_executive {
            north_stars.iter().collect()
        } else {
            north_stars
                .iter()
                .filter(|g| {
                    g.owner_agent == agent_id
                        || repo_matches_owned(&g.target_domain, agent_id, &owned_repos)
                })
                .collect()
        };
        let north_stars_block = if relevant_ns.is_empty() {
            format!(
                "No North Star goals assigned directly to `{}` ({} company-wide).",
                agent_id,
                north_stars.len()
            )
        } else {
            relevant_ns
                .iter()
                .map(|g| {
                    format!(
                        "- `{}` [{} · owner=`{}` · domain=`{}`] `{}` | Shipped: `{}` | Last Driven: `{}` | Last Slice: `{}` | Target: {} | Metric Summary: {}",
                        g.id,
                        if g.enabled { "enabled" } else { "paused" },
                        g.owner_agent,
                        g.target_domain,
                        g.title,
                        g.shipped_count,
                        if g.last_driven_at.is_empty() {
                            "never"
                        } else {
                            g.last_driven_at.as_str()
                        },
                        if g.last_slice_item_id.is_empty() {
                            "none"
                        } else {
                            g.last_slice_item_id.as_str()
                        },
                        g.target_metric,
                        if g.last_metric_summary.is_empty() {
                            "pending"
                        } else {
                            g.last_metric_summary.as_str()
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // 6. Project Status Register (dynamically discovered via declared dependency receipt)
        let project_register_block = if let Some(err) = &project_register.probe_error {
            format!("Project status register probe error: {}", err)
        } else if !project_register.available {
            "No declared project-register app is currently active.".to_string()
        } else if project_register.projects.is_empty() {
            format!(
                "Project register (`{}`): 0 active projects on the board.",
                if project_register.cli_name.is_empty() {
                    "project-register"
                } else {
                    project_register.cli_name.as_str()
                }
            )
        } else {
            let mut counts: std::collections::BTreeMap<String, usize> =
                std::collections::BTreeMap::new();
            for p in &project_register.projects {
                *counts.entry(p.status.clone()).or_insert(0) += 1;
            }
            let counts_summary: String =
                ["brainstorm", "spike", "building", "alpha", "beta", "public"]
                    .iter()
                    .filter_map(|st| counts.get(*st).map(|n| format!("`{}={}`", st, n)))
                    .collect::<Vec<_>>()
                    .join(", ");
            let relevant_projects: Vec<&crate::probes::ProjectRegisterItem> = if is_executive
                || agent_id == "AppEcosystemGuardian"
            {
                project_register.projects.iter().collect()
            } else if agent_id == "WebsiteGuardian" {
                project_register
                    .projects
                    .iter()
                    .filter(|p| {
                        p.status == "public"
                            || p.areas.iter().any(|a| a.eq_ignore_ascii_case("website"))
                            || p.owner.eq_ignore_ascii_case(agent_id)
                    })
                    .collect()
            } else {
                project_register
                    .projects
                    .iter()
                    .filter(|p| {
                        p.owner.eq_ignore_ascii_case(agent_id)
                            || p.links.iter().any(|lnk| {
                                crate::registry_catalog::parse_github_repo_from_source(lnk)
                                    .is_some_and(|r| repo_matches_owned(&r, agent_id, &owned_repos))
                            })
                    })
                    .collect()
            };
            let list_to_render = if relevant_projects.is_empty() {
                project_register.projects.iter().collect::<Vec<_>>()
            } else {
                relevant_projects
            };
            let lines: Vec<String> = list_to_render
                .iter()
                .map(|p| {
                    let areas = if p.areas.is_empty() {
                        "-".to_string()
                    } else {
                        p.areas.join(", ")
                    };
                    let ns = if p.north_star.is_empty() {
                        String::new()
                    } else {
                        format!(" | North Star: {}", truncate_str(&p.north_star, 140))
                    };
                    let links = if p.links.is_empty() {
                        String::new()
                    } else {
                        format!(" | Links: {}", p.links.join(", "))
                    };
                    format!(
                        "- [{}] `{}` (\"{}\") | Owner: `{}` | Areas: `{}`{}{}",
                        p.status, p.slug, p.name, p.owner, areas, ns, links
                    )
                })
                .collect();
            format!(
                "Active Projects on Board (`{}` total · {}):\n{}",
                project_register.projects.len(),
                counts_summary,
                lines.join("\n")
            )
        };

        // 7. GitHub API Quota Savings
        let github_quota_block = format!(
            "GitHub API Budget & Savings: core_remaining=`{}/{}` (used={}), graphql_remaining=`{}/{}` (used={}), rest_calls_avoided=`{}`, cached_etag_hits=`{}`, graphql_batch_calls=`{}`",
            quota.core_remaining,
            quota.core_limit,
            quota.core_used,
            quota.graphql_remaining,
            quota.graphql_limit,
            quota.graphql_used,
            quota.rest_calls_avoided,
            quota.cached_etag_hits,
            quota.graphql_batch_calls
        );

        let active_agent_ids: Vec<String> = all_states
            .iter()
            .filter_map(|s| {
                s.record
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(String::from)
            })
            .collect();

        let roster_lines: Vec<String> = all_states
            .iter()
            .map(|s| {
                let r = &s.record;
                format!(
                    "- `{}` ({}, signal=`{}`): focus=\"{}\" | last_signal=\"{}\"",
                    r.get("agent_id").and_then(Value::as_str).unwrap_or(""),
                    r.get("tier").and_then(Value::as_str).unwrap_or(""),
                    r.get("health_signal").and_then(Value::as_str).unwrap_or(""),
                    truncate_str(
                        r.get("current_focus").and_then(Value::as_str).unwrap_or(""),
                        90
                    ),
                    truncate_str(
                        r.get("last_signal_summary")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        110
                    ),
                )
            })
            .collect();

        LiveGroundingSnapshot {
            is_executive,
            active_agent_ids,
            global_docs,
            roi_summary,
            shipped_summary_json,
            company_24h_merges_total,
            merged_24h,
            merged_older,
            open_prs,
            active_or_queued,
            paused_or_waiting,
            recent_rejected,
            recent_reviews,
            surfaces_block,
            kpi_block,
            north_stars_block,
            project_register_block,
            github_quota_block,
            roster_lines,
        }
    }

    async fn build_live_agent_chat_prompt(
        &self,
        agent_id: &str,
        state: &Value,
        docs: &[StoredRecord],
        recent_actions: &[StoredRecord],
        prior_thread: &[StoredRecord],
        consulted_peers: &[(String, String, String)],
        snap: &LiveGroundingSnapshot,
        question: &str,
    ) -> String {
        let thread_txt: String = prior_thread
            .iter()
            .take(8)
            .rev()
            .map(|m| {
                let from = m
                    .record
                    .get("sender_id")
                    .or_else(|| m.record.get("from_agent"))
                    .and_then(Value::as_str)
                    .unwrap_or("UNKNOWN");
                let body = m.record.get("body").and_then(Value::as_str).unwrap_or("");
                format!("[{}]: {}", from, truncate_str(body, 420))
            })
            .collect::<Vec<_>>()
            .join("\n");

        let mut effective_docs: Vec<StoredRecord> = docs.to_vec();
        if agent_id == "CTO" {
            effective_docs.extend(snap.global_docs.clone());
        } else if !snap.global_docs.is_empty() {
            // Give non-CTO agents a compact index of active GLOBAL contract slugs/titles
            let index_body = snap
                .global_docs
                .iter()
                .map(|d| {
                    format!(
                        "- `{}` — {}",
                        d.record
                            .get("doc_slug")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        d.record.get("title").and_then(Value::as_str).unwrap_or(""),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            effective_docs.push(StoredRecord {
                key: crate::lastdb::KeyObj {
                    hash: "GLOBAL".to_string(),
                    range: Some("contracts-index".to_string()),
                },
                revision: String::new(),
                record: json!({
                    "doc_slug": "global-contracts-index",
                    "body_markdown": format!("Active CTO Global Contracts (consult `CTO` for full rule bodies):\n{}", index_body),
                }),
                created_by: None,
            });
        }

        let consult_section = if consulted_peers.is_empty() {
            let peer_list = if snap.active_agent_ids.is_empty() {
                "`CEO`, `CTO`, `COO`, `LastDBGuardian`, `AppEcosystemGuardian`, `LastCorpGuardian`, `LastCorpDogfooder`".to_string()
            } else {
                snap.active_agent_ids
                    .iter()
                    .map(|id| format!("`{}`", id))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            format!(
                "INTER-AGENT CONSULTATION TOOL (AVAILABLE):\n\
                 You can ask any colleague agent ({}) a live question whenever the Founder asks you to check with them OR whenever their specialized contracts, runbooks, PR reviews, or audit logs are needed.\n\
                 To consult a colleague right now, emit ONLY `[[CONSULT: <AGENT_ID> | <specific question>]]` on its own line (up to 2 colleagues), and the system will immediately fetch their live response for you!",
                peer_list
            )
        } else {
            let blocks: Vec<String> = consulted_peers
                .iter()
                .map(|(peer, q, ans)| {
                    format!(
                        "--- LIVE CONSULTATION WITH `{}` ---\nQuestion asked by `{}`: {}\nLive Reply from `{}`:\n{}",
                        peer, agent_id, q, peer, ans
                    )
                })
                .collect();
            format!(
                "LIVE COLLEAGUE CONSULTATION RESULTS (already executed via CommMessage — incorporate directly in your answer, do NOT emit another [[CONSULT]] tag):\n{}",
                blocks.join("\n\n")
            )
        };

        let existing_loops = crate::schedules::extract_loops_from_docs(docs);
        let loop_instructions =
            crate::schedules::directive_prompt_instructions(agent_id, &existing_loops);
        let consecutive_founder_interrupt = prior_thread.len() >= 2
            && [0usize, 1usize].into_iter().all(|idx| {
                prior_thread[idx]
                    .record
                    .get("sender_id")
                    .or_else(|| prior_thread[idx].record.get("from_agent"))
                    .and_then(Value::as_str)
                    == Some("FOUNDER")
            });
        let effective_question = if consecutive_founder_interrupt {
            format!(
                "[Note: The Founder sent an earlier message and then interrupted your turn before you finished replying to send this follow-up/correction. Consider the consecutive [FOUNDER] messages in RECENT CONVERSATION THREAD together, prioritizing this latest message where it updates or changes direction.]\n{}",
                question
            )
        } else {
            question.to_string()
        };
        let org_wildcard = crate::registry_catalog::self_org_wildcard();
        let delegation_rules_section = if agent_id == "CEO" || agent_id == "COO" {
            format!(
                "=== DELEGATION, HIRING & CROSS-REPO OWNERSHIP RULES ===\n\
                 1. CREATING A NEW TEAMMATE / PERMANENT OWNER: Whenever the Founder says \"create someone\", \"hire a guardian/agent\", or \"spin up someone responsible for X in the indefinite future\", DO NOT dump it on an unrelated busy Guardian — emit:\n\
                    `[[HIRE_AGENT: id=<NameGuardian> | title=<Title> | domain=<domain> | repos=<concrete owner/repo list or empty> | mission=<active-systems-only charter> | loop_id=<slug> | every=12h | prompt=<concrete recurring verification & ownership instructions>]]`\n\
                    AND dispatch initial work (`[[DISPATCH_WORK: ... | owner=<NameGuardian> | ...]]`) to that new Guardian!\n\
                 2. ASSIGNING ONGOING RESPONSIBILITY TO AN EXISTING GUARDIAN: Use:\n\
                    `[[ASSIGN_LOOP: agent=<TargetGuardian> | id=<slug> | every=<duration> | prompt=<recurring instructions>]]`\n\
                    (Do NOT only put `[[SELF_LOOP]]` on `CEO`, or the delegated Guardian won't wake up on schedule!)\n\
                 3. DISPATCHING EXECUTABLE WORK (`[[DISPATCH_WORK]]`):\n\
                    - ALWAYS exclude inactive or retired apps (never include them in scope!).\n\
                    - `signal=` MUST be a concrete, runnable live command, endpoint, or CI check (e.g. `lastcorp kpis && lastdb status`, `curl -fsS http://127.0.0.1:3000/api/overview`, or `gh run list -R <owner>/<repo> --limit 1`), NEVER a prose explanation of why previous items were rejected!\n\
                    - For company-wide / multi-repo audits & inventories (`{}`), pass `kind=audit | domain={}` — the runtime executes a real cross-repo Guardian audit, writes a living coverage doc in the Guardian's `Docs & Inbox`, and fans out concrete per-repo tasks. For code changes, target a concrete single repo `domain=<owner>/<repo>`.\n\n",
                org_wildcard, org_wildcard
            )
        } else {
            format!(
                "=== DELEGATION, HIRING & CROSS-REPO OWNERSHIP RULES ===\n\
                 - ALWAYS exclude inactive or retired apps (never include them in scope!).\n\
                 - Whenever emitting `[[DISPATCH_WORK]]`, `signal=` MUST be a concrete, runnable live command, endpoint, or CI check (e.g. `lastcorp kpis && lastdb status`, `curl -fsS http://127.0.0.1:3000/api/overview`, or `gh run list -R <owner>/<repo> --limit 1`), NEVER a prose explanation of why previous items were rejected!\n\
                 - For company-wide / multi-repo audits & inventories (`{}`), pass `kind=audit | domain={}`; for code changes, target a concrete single repo `domain=<owner>/<repo>`.\n\n",
                org_wildcard, org_wildcard
            )
        };
        let base_prompt = build_agent_context_prompt(
            agent_id,
            state,
            &effective_docs,
            recent_actions,
            &effective_question,
        );
        let scope_label = if snap.is_executive {
            "COMPANY-WIDE (ALL GUARDIANS)".to_string()
        } else {
            format!("DOMAIN-SCOPED TO `{}`", agent_id)
        };
        let mut prompt = format!(
            "You are `{}` of The Last Corporation speaking directly with the user (the Founder).\n\
             CRITICAL IDENTITY RULE: Address the user neutrally as 'you' (or 'Founder' when needed) — NEVER address the user by any personal first name from host-level agent config files unless the user explicitly introduces themselves by name in RECENT CONVERSATION THREAD below.\n\
             ZERO-HALLUCINATION GROUNDING RULES:\n\
             - Ground every claim strictly in the live `{}` telemetry below. Never invent PR numbers, URLs, commits, or work items.\n\
             - STRICT DISTINCTION: Actual **merged PRs / self-upgrades (last 24h)** are listed separately from **open PRs in flight** and **PR audits (code reviews)** — NEVER count PR reviews or open PRs as merged PRs!\n\
             - Name concrete PR URLs, WorkItem IDs, exact stage ages, error reasons, KPI `met` vs `GAP` status, production surface status, North Stars, and GitHub quota numbers when relevant.\n\
             - If a section lists `None`, state `0` / `None` honestly.\n\n\
             === AUTONOMY ENGINE & SUBSYSTEM ROI SCORECARD ===\n\
             {}\n\n\
             === {} ===\n\n\
             === KPI SCORECARD (`met` vs `GAP`) ===\n\
             {}\n\n\
             === PRODUCTION SURFACES (LIVE ALERT MATRIX) ===\n\
             {}\n\n\
             === NORTH STAR GOALS PROGRESS ===\n\
             {}\n\n\
             === PROJECT STATUS REGISTER (LIVE BOARD) ===\n\
             {}\n\n\
             {}\n\n\
             {}=== INTER-AGENT COLLABORATION ===\n{}\n\n\
             === COMPANY-WIDE SHIPPED SUMMARY JSON ===\n{}\n\n\
             === 24H ACTUAL MERGED PRS & SELF-UPGRADES ({} | company-wide 24h total: {}) ===\n{}\n\n\
             === OPEN PRS IN FLIGHT ({}) ===\n{}\n\n\
             === ACTIVE / QUEUED WORK ITEMS WITH STAGE AGE ({}) ===\n{}\n\n\
             === PAUSED / WAITING / STUCK WORK ITEMS WITH STAGE AGE & ERRORS ({}) ===\n{}\n\n\
             === RECENT AUTONOMOUS PR REVIEWS / AUDITS — NOT MERGED PRS ({}) ===\n{}\n\n\
             === OLDER MERGED PRS (>24H SAMPLE) ===\n{}\n\n\
             === RECENT REJECTED WORK ITEMS ===\n{}\n\n\
             === LIVE ROSTER SNAPSHOT ===\n{}\n\n\
             === RECENT CONVERSATION THREAD ===\n{}\n\n\
             === AGENT-SPECIFIC CONTEXT & FOUNDER QUESTION ===\n{}",
            agent_id,
            scope_label,
            snap.roi_summary,
            snap.github_quota_block,
            snap.kpi_block,
            snap.surfaces_block,
            snap.north_stars_block,
            snap.project_register_block,
            loop_instructions,
            delegation_rules_section,
            consult_section,
            snap.shipped_summary_json,
            snap.merged_24h.len(),
            snap.company_24h_merges_total,
            if snap.merged_24h.is_empty() {
                "- None in the last 24h.".to_string()
            } else {
                snap.merged_24h.join("\n")
            },
            snap.open_prs.len(),
            if snap.open_prs.is_empty() {
                "- None currently open.".to_string()
            } else {
                snap.open_prs.join("\n")
            },
            snap.active_or_queued.len(),
            if snap.active_or_queued.is_empty() {
                "- None queued or executing.".to_string()
            } else {
                snap.active_or_queued.join("\n")
            },
            snap.paused_or_waiting.len(),
            if snap.paused_or_waiting.is_empty() {
                "- None paused or stuck.".to_string()
            } else {
                snap.paused_or_waiting.join("\n")
            },
            snap.recent_reviews.len(),
            if snap.recent_reviews.is_empty() {
                "- None.".to_string()
            } else {
                snap.recent_reviews.join("\n")
            },
            if snap.merged_older.is_empty() {
                "- None.".to_string()
            } else {
                snap.merged_older.join("\n")
            },
            if snap.recent_rejected.is_empty() {
                "- None.".to_string()
            } else {
                snap.recent_rejected.join("\n")
            },
            snap.roster_lines.join("\n"),
            if thread_txt.is_empty() {
                "(new conversation)".to_string()
            } else {
                thread_txt
            },
            base_prompt
        );
        prompt.push_str(&crate::app_skills::context(question).await);
        prompt
    }
}

struct LiveGroundingSnapshot {
    is_executive: bool,
    active_agent_ids: Vec<String>,
    global_docs: Vec<StoredRecord>,
    roi_summary: String,
    shipped_summary_json: String,
    company_24h_merges_total: usize,
    merged_24h: Vec<String>,
    merged_older: Vec<String>,
    open_prs: Vec<String>,
    active_or_queued: Vec<String>,
    paused_or_waiting: Vec<String>,
    recent_rejected: Vec<String>,
    recent_reviews: Vec<String>,
    surfaces_block: String,
    kpi_block: String,
    north_stars_block: String,
    project_register_block: String,
    github_quota_block: String,
    roster_lines: Vec<String>,
}

fn format_duration_human(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        let h = secs / 3_600;
        let m = (secs % 3_600) / 60;
        if m == 0 {
            format!("{}h", h)
        } else {
            format!("{}h {}m", h, m)
        }
    } else {
        let d = secs / 86_400;
        let h = (secs % 86_400) / 3_600;
        if h == 0 {
            format!("{}d", d)
        } else {
            format!("{}d {}h", d, h)
        }
    }
}

fn managed_runtime_error(target: &str) -> LastDbError {
    LastDbError {
        status: 409,
        code: "agent_runtime_owned".to_string(),
        message: format!("{target} is managed by the agent runtime; use its management tools"),
        index: None,
        reason: None,
    }
}

fn repo_matches_owned(repo_or_domain: &str, agent_id: &str, owned_repos: &[String]) -> bool {
    let cand = repo_or_domain.trim().to_ascii_lowercase();
    if cand.is_empty() {
        return false;
    }
    if agent_id == "LastCorpGuardian" && crate::registry_catalog::is_self_domain(&cand) {
        return true;
    }
    let cand_slug = cand.rsplit('/').next().unwrap_or(&cand);
    for raw in owned_repos {
        let rl = raw.trim().to_ascii_lowercase();
        if rl == "*" || rl.ends_with("/*") {
            return true;
        }
        let r_slug = rl.rsplit('/').next().unwrap_or(&rl);
        if cand == rl || (!cand_slug.is_empty() && cand_slug == r_slug) {
            return true;
        }
    }
    false
}

fn detect_explicit_peer_consult_target(
    current_agent: &str,
    msg: &str,
    active_agent_ids: &[String],
) -> Option<String> {
    let lower = msg.to_ascii_lowercase();
    let has_ask_verb = lower.contains("ask ")
        || lower.contains("check with ")
        || lower.contains("consult ")
        || lower.contains("talk to ")
        || lower.contains("ping ");
    if !has_ask_verb {
        return None;
    }
    if current_agent != "LastCorpDogfooder" && lower.contains("dogfooder") {
        return Some("LastCorpDogfooder".to_string());
    }
    for candidate in active_agent_ids {
        let canonical = candidate.trim();
        if !canonical.is_empty()
            && canonical != current_agent
            && lower.contains(&canonical.to_ascii_lowercase())
        {
            return Some(canonical.to_string());
        }
    }
    for (needle, canonical) in [("cto", "CTO"), ("coo", "COO"), ("ceo", "CEO")] {
        if canonical != current_agent && lower.contains(needle) {
            return Some(canonical.to_string());
        }
    }
    None
}

fn build_consult_question_from_thread(
    prior_thread: &[StoredRecord],
    current_msg: &str,
    target_peer: &str,
) -> String {
    let recent_context: Vec<String> = prior_thread
        .iter()
        .take(5)
        .rev()
        .map(|m| {
            let from = m
                .record
                .get("sender_id")
                .and_then(Value::as_str)
                .unwrap_or("UNKNOWN");
            let body = m.record.get("body").and_then(Value::as_str).unwrap_or("");
            format!("[{}]: {}", from, truncate_str(body, 280))
        })
        .collect();
    if recent_context.is_empty() {
        current_msg.to_string()
    } else {
        format!(
            "Founder asked us (`{}`): \"{}\"\nRecent conversation context:\n{}\nPlease provide the authoritative `{}` answer and exact details.",
            target_peer,
            current_msg,
            recent_context.join("\n"),
            target_peer
        )
    }
}

fn parse_consult_directives(reply: &str, self_id: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in reply.lines() {
        if let Some(start) = line.find("[[CONSULT:") {
            let rest = &line[start + "[[CONSULT:".len()..];
            if let Some(end) = rest.find("]]") {
                let inner = &rest[..end];
                if let Some((agent_part, q_part)) = inner.split_once('|') {
                    let peer = agent_part.trim();
                    let q = q_part.trim();
                    if !peer.is_empty() && !q.is_empty() && peer != self_id {
                        out.push((peer.to_string(), q.to_string()));
                    }
                }
            }
        }
    }
    out
}

fn strip_consult_directives(reply: &str) -> String {
    reply
        .lines()
        .filter(|l| !l.trim().starts_with("[[CONSULT:"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

pub fn evaluate_cto_contracts(
    title: &str,
    summary: &str,
    validation_signal: &str,
    domain: &str,
) -> (bool, String) {
    let combined = format!("{} {} {}", title, summary, validation_signal).to_ascii_lowercase();

    // 1. No-tests contract check
    let banned_test_phrases = [
        "cargo test",
        "npm test",
        "pytest",
        "vitest",
        "jest ",
        "unit test",
        "test suite",
        "test coverage",
        "integration test",
    ];
    for phrase in banned_test_phrases {
        if combined.contains(phrase) {
            return (
                false,
                format!(
                    "Violates `contract-proof-by-signal`: '{}' is prohibited (tests & coverage gates are retired across all repos). Specify a live operational Proof-by-Signal instead.",
                    phrase
                ),
            );
        }
    }

    // 2. Proof-by-Signal requirement
    if validation_signal.trim().len() < 6 {
        return (
            false,
            "Violates `contract-proof-by-signal`: `validation_signal` is missing or too vague. Name the live command, endpoint, CI check, or operational signal that proves completion."
                .to_string(),
        );
    }

    // 3. Retired LastDB routes & named alternate-key check
    let retired_routes = [
        "/api/query",
        "/api/list",
        "get /api/changes",
        "/v1/x/alternate-keys",
    ];
    for route in retired_routes {
        if combined.contains(route) {
            return (
                false,
                format!(
                    "Violates `contract-app-api-v1`: retired route `{}` no longer exists. Use `POST /v1/read`, `POST /v1/write`, `POST /v1/x/changes`, and schema `field_keys`.",
                    route
                ),
            );
        }
    }
    if combined.contains("record_keys.alternates")
        && !combined.contains("remove")
        && !combined.contains("retire")
    {
        return (
            false,
            "Violates `contract-app-api-v1`: named `record_keys.alternates` are retired (`NAMED_KEYS_REMOVED`); mark a declared schema field in `field_keys` (`alternate_key` or `sorted`) instead."
                .to_string(),
        );
    }

    // 4. Local LastDB build check
    if domain.to_ascii_lowercase().contains("lastdb")
        && !domain.to_ascii_lowercase().contains("browser")
        && (combined.contains("local cargo build") || combined.contains("local benchmark"))
    {
        return (
            false,
            "Violates `contract-ci-and-evidence`: core `lastdb` builds and benchmarks run in GitHub Actions CI only, never locally on the owner machine."
                .to_string(),
        );
    }

    (
        true,
        format!(
            "Verified against all 4 GLOBAL contracts. Proof-by-Signal accepted: `{}`.",
            validation_signal.trim()
        ),
    )
}

pub fn default_guardian_spec_for_domain(raw_domain: &str) -> HireSpec {
    let trimmed = raw_domain.trim();
    let repo_part = trimmed.split('/').next_back().unwrap_or(trimmed);

    let clean_words: Vec<String> = repo_part
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|w| {
            let mut ch = w.chars();
            match ch.next() {
                None => String::new(),
                Some(f) => f.to_ascii_uppercase().to_string() + &ch.as_str().to_ascii_lowercase(),
            }
        })
        .collect();
    let base = if trimmed == "*" || repo_part == "*" || trimmed.ends_with("/*") {
        "Workspace".to_string()
    } else if clean_words.is_empty() {
        "Domain".to_string()
    } else {
        clean_words.join("")
    };
    let agent_id = if base.ends_with("Guardian") {
        base.clone()
    } else {
        format!("{}Guardian", base)
    };
    let is_cross_repo_scope = trimmed.contains('*')
        || trimmed.eq_ignore_ascii_case("company-wide")
        || trimmed.eq_ignore_ascii_case("workspace")
        || trimmed.eq_ignore_ascii_case("cross-repo");
    let repo_guess: Vec<String> = if is_cross_repo_scope {
        vec![]
    } else if trimmed.contains('/') {
        vec![trimmed.to_string()]
    } else if let Ok(default_org) = std::env::var("LASTCORP_GITHUB_ORG") {
        let org = default_org.trim();
        if org.is_empty() {
            vec![]
        } else {
            vec![format!(
                "{}/{}",
                org,
                trimmed.to_ascii_lowercase().replace(' ', "-")
            )]
        }
    } else {
        vec![]
    }
    .into_iter()
    .filter(|r| {
        let lower = r.to_ascii_lowercase();
        !r.contains('*') && lower != "company-wide" && !lower.ends_with("/company-wide")
    })
    .collect();

    HireSpec {
        agent_id: agent_id.clone(),
        title: format!("{} Domain Guardian", base),
        tier: "guardian".to_string(),
        manager_id: "CEO".to_string(),
        domain: trimmed.to_string(),
        owned_repos: repo_guess.clone(),
        capabilities: vec!["domain_monitoring".to_string(), "pr_tracking".to_string()],
        peers: vec!["CEO".to_string(), "CTO".to_string()],
        mission: format!(
            "Maintain continuous operational health, PR progress, and design contract compliance for `{}`.",
            trimmed
        ),
        cadence_seconds: 60,
        runbook_markdown: format!(
            "## {} Runbook\n1. Monitor `{}` open PRs and operational signals.\n2. Coordinate contract reviews with `CTO` and escalate blockers to `CEO`.",
            agent_id,
            if repo_guess.is_empty() {
                trimmed.to_string()
            } else {
                repo_guess.join(", ")
            }
        ),
    }
}

fn extract_domain_from_text(text: &str) -> String {
    for token in text.split_whitespace() {
        let cleaned =
            token.trim_matches(|c: char| c == '`' || c == '\'' || c == '"' || c == '.' || c == ',');
        if cleaned.contains('/') && !cleaned.starts_with("http") {
            return cleaned.to_string();
        }
    }
    let lower = text.to_ascii_lowercase();
    if let Some(idx) = lower.find("for ") {
        let rest = text[idx + 4..].trim().trim_end_matches('.');
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    "lastdb-core".to_string()
}

fn format_pr_section(repo: &str, prs: &[RepoPrItem]) -> String {
    if prs.is_empty() {
        return format!("#### `{}`\n- Zero open PRs (`main` clean).", repo);
    }
    let lines: Vec<String> = prs
        .iter()
        .map(|p| {
            format!(
                "- **#{}** {}{} (`{}`)",
                p.number,
                p.title,
                if p.is_draft { " [DRAFT]" } else { "" },
                p.branch
            )
        })
        .collect();
    format!("#### `{}` ({} open)\n{}", repo, prs.len(), lines.join("\n"))
}

fn synthesize_grounded_reply(
    agent_id: &str,
    state: &Value,
    docs: &[StoredRecord],
    recent_actions: &[StoredRecord],
    snap: Option<&LiveGroundingSnapshot>,
    question: &str,
) -> String {
    let title = state
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or(agent_id);
    let focus = state
        .get("current_focus")
        .and_then(|v| v.as_str())
        .unwrap_or("active");
    let health = state
        .get("health_signal")
        .and_then(|v| v.as_str())
        .unwrap_or("healthy");
    let last_sig = state
        .get("last_signal_summary")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let cycles = state
        .get("cycle_count")
        .and_then(|v| v.as_str())
        .unwrap_or("0");
    let last_hb = state
        .get("last_heartbeat_at")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mem_snippet = docs
        .iter()
        .find(|d| d.record.get("doc_slug").and_then(|v| v.as_str()) == Some("working-memory"))
        .and_then(|d| d.record.get("body_markdown").and_then(|v| v.as_str()))
        .unwrap_or("");

    let recent_lines: Vec<String> = recent_actions
        .iter()
        .take(4)
        .map(|a| {
            format!(
                "- `{}` ({}) — {}",
                a.record
                    .get("action_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                a.record
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                a.record
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            )
        })
        .collect();

    let tip = match agent_id {
        "CEO" => "Tip: tell me `hire guardian for <owner>/<repo>` or `feature: <goal>` to trigger immediate staffing or governed work creation.",
        "CTO" => "Tip: tell me `audit` to run an immediate contract & socket-ops check, or submit a WorkItem to test contract enforcement.",
        "COO" => "Tip: tell me `compile digest` to generate a fresh Daily Executive Digest from live LastDB, app, PR, and papercut telemetry.",
        _ => "Tip: tell me `check now` for an immediate domain probe, or `goal: <directive>` to append a standing objective to my LastDB `goals` doc.",
    };

    let grounded_brief = if let Some(s) = snap {
        let format_list = |items: &[String], empty: &str, max_n: usize| -> String {
            if items.is_empty() {
                empty.to_string()
            } else {
                items
                    .iter()
                    .take(max_n)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };
        format!(
            "\n\n### 24h Actual Merged PRs & Upgrades ({} | company-wide 24h: {})\n{}\n\n\
             ### Open PRs in Flight ({})\n{}\n\n\
             ### Active / Queued Work ({})\n{}\n\n\
             ### Paused / Waiting / Stuck Work ({})\n{}\n\n\
             ### Recent PR Reviews / Audits — Not Merged PRs ({})\n{}\n\n\
             ### KPIs & Production Surfaces\n{}\n\n{}\n\n\
             ### North Stars\n{}\n\n\
             ### Project Status Register\n{}\n\n\
             ### GitHub API Quota\n{}",
            s.merged_24h.len(),
            s.company_24h_merges_total,
            format_list(&s.merged_24h, "- None in the last 24h.", 15),
            s.open_prs.len(),
            format_list(&s.open_prs, "- None open right now.", 12),
            s.active_or_queued.len(),
            format_list(&s.active_or_queued, "- None active or queued.", 12),
            s.paused_or_waiting.len(),
            format_list(&s.paused_or_waiting, "- None paused or waiting.", 12),
            s.recent_reviews.len(),
            format_list(&s.recent_reviews, "- None recorded recently.", 8),
            s.kpi_block,
            s.surfaces_block,
            s.north_stars_block,
            s.project_register_block,
            s.github_quota_block,
        )
    } else {
        String::new()
    };

    format!(
        "**{} (`{}`)** · Posture: `{}` · Cycle `#{}` (last heartbeat `{}`)\n\n\
         **Current Focus**: {}\n\
         **Latest Live Signal**: {}{}\n\n\
         {}\n\n\
         ### Recent Ledger Actions (`via: actor_id`)\n{}\n\n\
         *Query received: \"{}\". {}*",
        title,
        agent_id,
        health.to_uppercase(),
        cycles,
        last_hb,
        focus,
        last_sig,
        grounded_brief,
        mem_snippet,
        if recent_lines.is_empty() {
            "- No prior ledger entries yet.".to_string()
        } else {
            recent_lines.join("\n")
        },
        truncate_str(question, 90),
        tip
    )
}

fn build_agent_context_prompt(
    agent_id: &str,
    state: &Value,
    docs: &[StoredRecord],
    recent_actions: &[StoredRecord],
    question: &str,
) -> String {
    let docs_txt: String = docs
        .iter()
        .map(|d| {
            format!(
                "--- DOC {} ---\n{}",
                d.record
                    .get("doc_slug")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                d.record
                    .get("body_markdown")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let actions_txt: String = recent_actions
        .iter()
        .take(6)
        .map(|a| {
            format!(
                "- {}: {}",
                a.record
                    .get("action_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                a.record
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "You are agent `{}` in LastCorp (an autonomous multi-agent software company running on LastDB).\n\
         Answer the Founder concisely in technical Markdown using ONLY the real live state below.\n\n\
         LIVE STATE JSON:\n{}\n\n\
         AGENT DOCUMENTS:\n{}\n\n\
         RECENT LEDGER ACTIONS:\n{}\n\n\
         FOUNDER MESSAGE:\n{}",
        agent_id,
        serde_json::to_string_pretty(state).unwrap_or_default(),
        docs_txt,
        actions_txt,
        question
    )
}

/// Derived operational attention score for a Guardian/agent, computed purely from
/// already-tracked health, heartbeat, and work signals — no new persisted fields.
/// Returns a 0-100 score (higher = needs attention sooner) and a compact label.
/// A heartbeat gets an extra cadence of scheduling room before Command raises
/// an operational alert. The cadence and heartbeat timestamp remain the source.
pub const GUARDIAN_HEARTBEAT_OVERDUE_CADENCES: u64 = 2;

pub fn guardian_heartbeat_is_overdue(
    heartbeat_age_secs: Option<u64>,
    cadence_seconds: u64,
) -> bool {
    let overdue_after_secs = cadence_seconds
        .max(1)
        .saturating_mul(GUARDIAN_HEARTBEAT_OVERDUE_CADENCES);
    heartbeat_age_secs.map_or(true, |age_secs| age_secs > overdue_after_secs)
}

pub fn guardian_attention_score(
    health_signal: &str,
    heartbeat_age_secs: Option<u64>,
    cadence_seconds: u64,
    open_pr_count: u64,
    pending_work_count: u64,
    needs_attention_count: u64,
) -> (u32, &'static str) {
    let mut score: u32 = match health_signal {
        "degraded" => 55,
        "attention" => 35,
        "paused" => 15,
        _ => 0,
    };

    if let Some(age) = heartbeat_age_secs {
        let cadence = cadence_seconds.max(1);
        let overdue_ratio = age / cadence;
        if guardian_heartbeat_is_overdue(Some(age), cadence) {
            score += (overdue_ratio - GUARDIAN_HEARTBEAT_OVERDUE_CADENCES).min(6) as u32 * 5;
        }
    }

    score += (open_pr_count.min(3) * 8) as u32;
    score += (pending_work_count.min(5) * 4) as u32;
    score += (needs_attention_count.min(2) * 15) as u32;

    let score = score.min(100);
    let label = match score {
        0..=19 => "Nominal",
        20..=44 => "Watch",
        45..=69 => "Needs attention",
        _ => "Critical",
    };
    (score, label)
}

/// Work that has not changed for this long needs queue triage. This is a
/// read-time presentation rule; it does not add a persisted WorkItem field.
pub const WORK_ATTENTION_STALE_AFTER_SECS: u64 = 7 * 24 * 60 * 60;

/// Whether a WorkItem belongs in the Work queue's active-status filter.
/// This is presentation-only and uses the record the caller already loaded.
pub fn work_item_is_active(work_item: &Value) -> bool {
    !matches!(
        work_item.get("work_status").and_then(Value::as_str),
        Some("completed" | "rejected")
    )
}

/// Whether a WorkItem belongs in the Work queue's blocked filter. The web
/// overview adds `blocker_reason` from already-loaded WorkItem state.
pub fn work_item_is_blocked(work_item: &Value) -> bool {
    work_item
        .get("blocker_reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.trim().is_empty())
}

/// Whether a WorkItem belongs in the Work queue's needs-attention filter.
/// The overview derives `attention_reasons` from already-loaded state.
pub fn work_item_needs_attention(work_item: &Value) -> bool {
    work_item_is_active(work_item)
        && work_item
            .get("attention_reasons")
            .and_then(Value::as_array)
            .is_some_and(|reasons| !reasons.is_empty())
}

/// Return compact, presentation-only reasons a currently active WorkItem needs
/// attention. Both values come from records the caller already read (no extra read).
pub fn work_attention_reasons(
    work_item: &Value,
    worker_run: &Value,
    now_secs: u64,
) -> Vec<&'static str> {
    let status = work_item
        .get("work_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !work_item_is_active(work_item) {
        return Vec::new();
    }

    let mut reasons = Vec::with_capacity(4);
    if work_item
        .get("blocker_reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.trim().is_empty())
    {
        reasons.push("blocked");
    }

    let activity_at = work_item
        .get("updated_at")
        .or_else(|| worker_run.get("updated_at"))
        .or_else(|| work_item.get("created_at"))
        .or_else(|| worker_run.get("created_at"))
        .and_then(Value::as_str);
    let stale = activity_at
        .and_then(parse_rfc3339_secs)
        .map_or(true, |activity_secs| {
            now_secs.saturating_sub(activity_secs) >= WORK_ATTENTION_STALE_AFTER_SECS
        });
    if stale {
        reasons.push("stale");
    }

    if work_item
        .get("owner_agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        reasons.push("unowned");
    }
    if status == "waiting_on_founder" {
        reasons.push("human_gated");
    }
    reasons
}

/// Bounded (at most 5 lines) summary of WorkItems a peer currently holds
/// (`owner_agent` == the peer) that are blocked or stale, for live CEO/CTO
/// peer-consultation context. Built only from already-read WorkItem/WorkerRun
/// state — no extra reads.
fn held_work_risk_summary(
    held_items: &[StoredRecord],
    runs_by_item_id: &HashMap<String, StoredRecord>,
    now_secs: u64,
) -> String {
    let lines: Vec<String> = held_items
        .iter()
        .filter_map(|w| {
            let record = &w.record;
            let item_id = crate::work_index::item_id(w);
            let empty_run = json!({});
            let worker_run = runs_by_item_id
                .get(item_id)
                .map(|r| &r.record)
                .unwrap_or(&empty_run);
            let status = record
                .get("work_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cto_notes = record
                .get("cto_notes")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let worker_error = worker_run
                .get("last_error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let blocker_reason = match status {
                "needs_attention" if !worker_error.is_empty() => Some(worker_error),
                "needs_attention" if !cto_notes.is_empty() => Some(cto_notes),
                "rejected" if !cto_notes.is_empty() => Some(cto_notes),
                "rejected" if !worker_error.is_empty() => Some(worker_error),
                "waiting_on_founder" => {
                    Some("Founder approval is required before this work can proceed.")
                }
                _ => None,
            };
            let mut tagged = record.clone();
            if let Some(reason) = blocker_reason {
                tagged["blocker_reason"] = json!(reason);
            }
            let reasons = work_attention_reasons(&tagged, worker_run, now_secs);
            if !reasons.contains(&"blocked") && !reasons.contains(&"stale") {
                return None;
            }
            let title = record.get("title").and_then(Value::as_str).unwrap_or("");
            Some(format!(
                "- `{}` [{} · {}] {}",
                item_id,
                status,
                reasons.join("/"),
                truncate_str(title, 100)
            ))
        })
        .take(5)
        .collect();
    if lines.is_empty() {
        "- None currently blocked or stale.".to_string()
    } else {
        lines.join("\n")
    }
}

/// Guardians should acknowledge an open PR review within one operating day.
/// This is derived at read time from existing WorkItem timestamps, so it does
/// not add or mutate persisted review data.
pub const GUARDIAN_PR_REVIEW_RESPONSE_WINDOW_SECS: u64 = 24 * 60 * 60;

/// Live review-state counts for the open PRs a Guardian owns. These values are
/// derived from GitHub probe data and are never persisted in a LastDB schema.
#[derive(Clone, Copy, Debug, Default)]
pub struct GuardianPrReviewStateTotals {
    pub pending: u64,
    pub approved: u64,
    pub changes_requested: u64,
}

pub fn guardian_pr_review_state_totals(prs: &[RepoPrItem]) -> GuardianPrReviewStateTotals {
    let mut totals = GuardianPrReviewStateTotals::default();
    for pr in prs {
        match pr.review_decision.as_str() {
            "APPROVED" => totals.approved += 1,
            "CHANGES_REQUESTED" => totals.changes_requested += 1,
            _ => totals.pending += 1,
        }
    }
    totals
}

/// Merge-readiness counts for the open PRs a Guardian owns, derived purely
/// from existing GitHub PR state (draft status + review decision).
#[derive(Clone, Copy, Debug, Default)]
pub struct GuardianPrMergeReadiness {
    pub ready: u64,
    pub waiting_review: u64,
    pub blocked: u64,
}

pub fn guardian_pr_merge_readiness(prs: &[RepoPrItem]) -> GuardianPrMergeReadiness {
    let mut readiness = GuardianPrMergeReadiness::default();
    for pr in prs {
        if pr.is_draft || pr.review_decision == "CHANGES_REQUESTED" {
            readiness.blocked += 1;
        } else if pr.review_decision == "APPROVED" {
            readiness.ready += 1;
        } else {
            readiness.waiting_review += 1;
        }
    }
    readiness
}

/// Summarize the oldest pending PR review assigned to one Guardian.
///
/// `updated_at` is the existing timestamp for the current `pr_open` state; a
/// legacy record without it falls back to `created_at`. Invalid timestamps are
/// retained in the count but excluded from the age calculation.
#[allow(dead_code)]
pub fn guardian_pending_review_age_summary(
    work_items: &[Value],
    guardian_id: &str,
    now_secs: u64,
) -> Value {
    let mut pending_count = 0_u64;
    let mut oldest: Option<(u64, String, String)> = None;

    for work_item in work_items {
        if work_item.get("owner_agent").and_then(Value::as_str) != Some(guardian_id)
            || work_item.get("work_status").and_then(Value::as_str) != Some("pr_open")
        {
            continue;
        }
        pending_count += 1;
        let timestamp = work_item
            .get("updated_at")
            .and_then(Value::as_str)
            .or_else(|| work_item.get("created_at").and_then(Value::as_str));
        let Some(timestamp) = timestamp else {
            continue;
        };
        let Some(created_secs) = parse_rfc3339_secs(timestamp) else {
            continue;
        };
        let age_secs = now_secs.saturating_sub(created_secs);
        if oldest
            .as_ref()
            .is_none_or(|(oldest_age, _, _)| age_secs > *oldest_age)
        {
            oldest = Some((
                age_secs,
                timestamp.to_string(),
                work_item
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ));
        }
    }

    let (oldest_pending_age_secs, oldest_pending_at, oldest_work_item_id) = oldest
        .map(|(age, timestamp, item_id)| (Some(age), Some(timestamp), Some(item_id)))
        .unwrap_or((None, None, None));
    let overdue = oldest_pending_age_secs
        .is_some_and(|age_secs| age_secs >= GUARDIAN_PR_REVIEW_RESPONSE_WINDOW_SECS);

    json!({
        "pending_count": pending_count,
        "oldest_pending_age_secs": oldest_pending_age_secs,
        "oldest_pending_at": oldest_pending_at,
        "oldest_work_item_id": oldest_work_item_id,
        "response_window_secs": GUARDIAN_PR_REVIEW_RESPONSE_WINDOW_SECS,
        "overdue": overdue,
    })
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}
