use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::hash::Hash;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NodeSignal {
    pub serving: bool,
    pub build: String,
    pub uptime_secs: u64,
    pub cloud_sync: String,
    pub databases: String,
    pub total_requests: u64,
    pub refused_requests: u64,
    pub slowest_ms: f64,
    pub retired_route_hits: Vec<String>,
    pub top_callers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppsSignal {
    pub active_healthy: Vec<String>,
    pub intentionally_inactive: Vec<String>,
    pub degraded: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PapercutSignal {
    pub open_total: u64,
    pub fixed_or_verified: u64,
    #[serde(default)]
    pub fixed_unverified: u64,
    #[serde(default)]
    pub open_p0_p1_total: u64,
    #[serde(default)]
    pub open_p2_estimate: u64,
    #[serde(default)]
    pub open_p3_total: u64,
    pub high_sev_items: Vec<String>,
    /// Set when `papercut census` or `papercut list` failed or timed out. A failed probe is
    /// a health problem: it is never cached and it marks the Guardian `attention`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectRegisterItem {
    pub yard: String,
    pub slug: String,
    pub name: String,
    pub areas: Vec<String>,
    pub status: String,
    pub status_since: String,
    pub north_star: String,
    pub owner: String,
    pub public_text: String,
    pub links: Vec<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectRegisterSignal {
    pub available: bool,
    pub cli_name: String,
    pub projects: Vec<ProjectRegisterItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PrCheckContext {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub conclusion: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub details_url: String,
    #[serde(default)]
    pub database_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RepoPrItem {
    pub number: u64,
    pub title: String,
    pub branch: String,
    pub head_sha: String,
    #[serde(default)]
    pub base_sha: String,
    pub is_draft: bool,
    pub updated_at: String,
    pub review_decision: String,
    #[serde(default)]
    pub mergeable: String,
    #[serde(default)]
    pub merge_state_status: String,
    #[serde(default)]
    pub auto_merge_enabled: bool,
    #[serde(default)]
    pub rollup_state: String,
    #[serde(default)]
    pub check_contexts: Vec<PrCheckContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PapercutDetail {
    pub slug: String,
    pub title: String,
    pub symptom: String,
    pub component: String,
    pub repo: String,
    pub severity: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub fixed_by: String,
    #[serde(default)]
    pub verified_by: String,
    #[serde(default)]
    pub seen_count: u64,
    #[serde(default)]
    pub updated_at: String,
    pub sightings: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PrDiffSnapshot {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub branch: String,
    pub head_sha: String,
    pub base_sha: String,
    pub files: Vec<String>,
    pub green_checks: usize,
    pub pending_checks: usize,
    pub failed_checks: Vec<String>,
    pub diff_excerpt: String,
}

async fn run_cmd_raw(
    program: &str,
    args: &[&str],
    clear_gh_tokens: bool,
    timeout_ms: u64,
) -> Option<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if program == "lastdb" {
        // Only `lastdb app status` runs here (the crate has no call for it). The app launcher
        // gives this process the app socket; the CLI must find the owner socket from the home.
        crate::config_env::configure_lastdb_subprocess_env(&mut cmd, true);
    }
    // Ensure ~/.local/bin and /opt/homebrew/bin are always reachable.
    let home = crate::config_env::home_dir();
    let base_path = env::var("PATH").unwrap_or_default();
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
            home, base_path
        ),
    );
    crate::config_env::configure_github_subprocess_env(&mut cmd, clear_gh_tokens);
    cmd.kill_on_drop(true);

    tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .ok()?
        .ok()
}

async fn run_cmd_timeout(
    program: &str,
    args: &[&str],
    clear_gh_tokens: bool,
    timeout_ms: u64,
) -> Option<String> {
    let out = run_cmd_raw(program, args, clear_gh_tokens, timeout_ms).await?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() && !out.status.success() {
        return None;
    }
    Some(stdout)
}

async fn run_defect_cli_timeout(args: &[&str], timeout_ms: u64) -> Option<String> {
    let mut cmd = crate::registry_catalog::declared_defect_cli_command(args)?;
    let out = tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .ok()?
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() && !out.status.success() {
        return None;
    }
    Some(stdout)
}

const PROJECT_REGISTER_PROBE_TTL: Duration = Duration::from_secs(30);
static PROJECT_REGISTER_PROBE_GENERATION: AtomicU64 = AtomicU64::new(0);

fn project_register_probe_cache() -> &'static Mutex<Option<(Instant, u64, ProjectRegisterSignal)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, u64, ProjectRegisterSignal)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn invalidate_project_register_probe_cache() {
    PROJECT_REGISTER_PROBE_GENERATION.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut guard) = project_register_probe_cache().lock() {
        *guard = None;
    }
}

pub async fn probe_project_register() -> ProjectRegisterSignal {
    let generation = PROJECT_REGISTER_PROBE_GENERATION.load(Ordering::SeqCst);
    if let Ok(guard) = project_register_probe_cache().lock() {
        if let Some((at, cached_gen, sig)) = guard.as_ref() {
            if *cached_gen == generation && at.elapsed() < PROJECT_REGISTER_PROBE_TTL {
                return sig.clone();
            }
        }
    }
    let sig = probe_project_register_uncached().await;
    if sig.available && sig.probe_error.is_none() {
        if let Ok(mut guard) = project_register_probe_cache().lock() {
            if PROJECT_REGISTER_PROBE_GENERATION.load(Ordering::SeqCst) == generation {
                *guard = Some((Instant::now(), generation, sig.clone()));
            }
        }
    }
    sig
}

async fn probe_project_register_uncached() -> ProjectRegisterSignal {
    let cli_name =
        crate::registry_catalog::resolve_declared_project_register_cli_name().unwrap_or_default();
    let Some(mut cmd) =
        crate::registry_catalog::declared_project_register_cli_command(&["list", "--json"])
    else {
        return ProjectRegisterSignal {
            available: false,
            cli_name,
            projects: Vec::new(),
            probe_error: None,
        };
    };
    let out = match tokio::time::timeout(Duration::from_millis(4500), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return ProjectRegisterSignal {
                available: false,
                cli_name,
                projects: Vec::new(),
                probe_error: Some(format!("failed to spawn project-register CLI: {}", e)),
            };
        }
        Err(_) => {
            return ProjectRegisterSignal {
                available: false,
                cli_name,
                projects: Vec::new(),
                probe_error: Some("project-register CLI timed out after 4500ms".to_string()),
            };
        }
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return ProjectRegisterSignal {
            available: false,
            cli_name,
            projects: Vec::new(),
            probe_error: Some(if stderr.is_empty() {
                format!("project-register CLI exited with {}", out.status)
            } else {
                stderr
            }),
        };
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(stdout.trim()) else {
        return ProjectRegisterSignal {
            available: false,
            cli_name,
            projects: Vec::new(),
            probe_error: Some("project-register CLI returned invalid JSON array".to_string()),
        };
    };
    let mut projects = Vec::with_capacity(arr.len());
    for item in arr {
        let dropped_at = item
            .get("dropped_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !dropped_at.is_empty() {
            continue;
        }
        let slug = item
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if slug.is_empty() {
            continue;
        }
        let str_field = |k: &str| {
            item.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let arr_field = |k: &str| -> Vec<String> {
            item.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        projects.push(ProjectRegisterItem {
            yard: str_field("yard"),
            slug,
            name: str_field("name"),
            areas: arr_field("areas"),
            status: str_field("status"),
            status_since: str_field("status_since"),
            north_star: str_field("north_star"),
            owner: str_field("owner"),
            public_text: str_field("public_text"),
            links: arr_field("links"),
            updated_at: str_field("updated_at"),
        });
    }
    ProjectRegisterSignal {
        available: true,
        cli_name,
        projects,
        probe_error: None,
    }
}

pub async fn probe_lastdb_node() -> NodeSignal {
    let mut sig = NodeSignal::default();

    // Node facts come from the crate's `node_status` / `node_ops`, which find the owner socket
    // through the `lastdb` command. Inside the per-app capability sandbox (`LASTDB_IN_APP_SANDBOX=1`),
    // owner-socket access is denied by design; fall back to probing our bound capability socket directly
    // so Guardians never report a false `cloud_sync: offline` / `degraded` state.
    let in_app_sandbox = env::var("LASTDB_IN_APP_SANDBOX").ok().as_deref() == Some("1");
    let owner_status = if in_app_sandbox {
        Err(())
    } else {
        crate::lastdb::status_json(Duration::from_secs(3))
            .await
            .map_err(|_| ())
    };

    if let Ok(status) = owner_status {
        sig.serving = status.get("daemon_status").and_then(Value::as_str) == Some("serving");
        sig.build = status
            .get("daemon_build")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let connected = status
            .pointer("/cloud_sync/connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        sig.cloud_sync = if connected { "connected" } else { "offline" }.to_string();
        let open = status
            .pointer("/databases/open")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        sig.databases = format!("{} database(s) open", open);
    } else {
        let app_db = crate::lastdb::LastDbClient::from_env();
        if app_db
            .read_keys(&[(crate::schemas::SCHEMA_COMPANY_CONFIG, "settings", None)])
            .await
            .is_ok()
        {
            sig.serving = true;
            sig.build = "app-capability-socket".to_string();
            sig.cloud_sync = "connected".to_string();
            sig.databases = "1 bound database open".to_string();
        }
        return sig;
    }

    let ops_json = crate::lastdb::ops_json(Duration::from_secs(5)).await.ok();
    if let Some(ops_json) = ops_json {
        sig.uptime_secs = ops_json
            .get("uptime_secs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(calls) = ops_json.get("calls").and_then(|v| v.as_array()) {
            let mut caller_totals: Vec<(u64, String)> = Vec::new();
            for row in calls {
                let count = row
                    .get("requests")
                    .or_else(|| row.get("count"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                sig.total_requests += count;

                let slowest = row
                    .get("slowest_ns")
                    .and_then(|v| v.as_f64())
                    .map(|ns| ns / 1_000_000.0)
                    .or_else(|| row.get("slowest_ms").and_then(|v| v.as_f64()))
                    .or_else(|| {
                        row.get("slowest_us")
                            .and_then(|v| v.as_f64())
                            .map(|us| us / 1000.0)
                    })
                    .unwrap_or(0.0);
                if slowest > sig.slowest_ms {
                    sig.slowest_ms = slowest;
                }

                if let Some(refused) = row.get("refused").and_then(|v| v.as_object()) {
                    for val in refused.values() {
                        sig.refused_requests += val.as_u64().unwrap_or(0);
                    }
                }

                let route = row
                    .get("call")
                    .or_else(|| row.get("route"))
                    .or_else(|| row.get("path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if route.starts_with("/api/query")
                    || route.starts_with("/api/list")
                    || route.starts_with("/api/db/list")
                    || route.starts_with("/api/changes")
                {
                    let caller = row
                        .get("client")
                        .or_else(|| row.get("caller"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let entry = format!("{} -> {} ({}x)", caller, route, count);
                    if !sig.retired_route_hits.contains(&entry) {
                        sig.retired_route_hits.push(entry);
                    }
                }

                let label = row
                    .get("client")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| row.get("caller").and_then(|v| v.as_str()))
                    .unwrap_or("owner");
                caller_totals.push((count, format!("{} {} ({})", label, route, count)));
            }
            caller_totals.sort_by(|a, b| b.0.cmp(&a.0));
            sig.top_callers = caller_totals.into_iter().take(5).map(|(_, s)| s).collect();
        }
    }

    sig
}

pub async fn probe_lastdb_apps() -> AppsSignal {
    let mut sig = AppsSignal::default();
    // Note: `lastdb app status` exits non-zero when an installed app is inactive,
    // while still printing the complete JSON array on stdout.
    let Some(stdout) = run_cmd_timeout("lastdb", &["app", "status", "--json"], false, 4000).await
    else {
        return sig;
    };
    let json_slice = match (stdout.find('['), stdout.rfind(']')) {
        (Some(s), Some(e)) if e >= s => &stdout[s..=e],
        _ => return sig,
    };
    let Ok(Value::Array(apps)) = serde_json::from_str::<Value>(json_slice) else {
        return sig;
    };

    for item in apps {
        let name = item
            .get("app")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let state = item
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let receipt = item.get("receipt");
        let receipt_inactive = receipt
            .and_then(|r| r.get("inactive"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let receipt_repo = receipt
            .and_then(|r| r.pointer("/listing/source"))
            .and_then(|v| v.as_str())
            .and_then(crate::registry_catalog::parse_github_repo_from_source);

        if state == "inactive"
            || receipt_inactive
            || crate::registry_catalog::is_app_retired(&name, receipt_repo.as_deref())
        {
            sig.intentionally_inactive
                .push(format!("{} ({})", name, state));
        } else if state == "current" {
            sig.active_healthy.push(name);
        } else {
            sig.degraded.push(format!("{} ({})", name, state));
        }
    }
    sig.active_healthy.sort();
    sig.intentionally_inactive.sort();
    sig.degraded.sort();
    sig
}

/// How long a successful papercuts probe is reused. The 55 s AppEcosystemGuardian cycle and the
/// daily digest used to shell out to `papercut census` + `papercut list` on every call, which was
/// most of the papercuts app's read time on the primary. Papercuts change a few times an hour.
const PAPERCUT_PROBE_TTL: Duration = Duration::from_secs(300);

/// Bumped by `invalidate_papercut_probe_cache` whenever last-corp itself files, sees or closes a
/// papercut. A probe that started before the bump is not stored, so no caller reuses a result
/// that predates last-corp's own write.
static PAPERCUT_PROBE_GENERATION: AtomicU64 = AtomicU64::new(0);

fn papercut_probe_cache() -> &'static Mutex<Option<(Instant, u64, PapercutSignal)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, u64, PapercutSignal)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Drop the cached papercuts probe. Call after any `papercut file|see|close` that last-corp runs.
pub fn invalidate_papercut_probe_cache() {
    PAPERCUT_PROBE_GENERATION.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut guard) = papercut_probe_cache().lock() {
        *guard = None;
    }
}

/// Papercuts probe with a short in-process cache (see `PAPERCUT_PROBE_TTL`). Errors are not cached.
pub async fn probe_papercuts() -> PapercutSignal {
    let generation = PAPERCUT_PROBE_GENERATION.load(Ordering::SeqCst);
    if let Ok(guard) = papercut_probe_cache().lock() {
        if let Some((at, cached_gen, sig)) = guard.as_ref() {
            if *cached_gen == generation && at.elapsed() < PAPERCUT_PROBE_TTL {
                return sig.clone();
            }
        }
    }
    let sig = probe_papercuts_uncached().await;
    if sig.probe_error.is_none() {
        if let Ok(mut guard) = papercut_probe_cache().lock() {
            if PAPERCUT_PROBE_GENERATION.load(Ordering::SeqCst) == generation {
                *guard = Some((Instant::now(), generation, sig.clone()));
            }
        }
    }
    sig
}

async fn probe_papercuts_uncached() -> PapercutSignal {
    let mut sig = PapercutSignal::default();
    let mut errors: Vec<&str> = Vec::new();
    if let Some(census) = run_defect_cli_timeout(&["census"], 3500).await {
        for line in census.lines() {
            let mut parts = line.split_whitespace();
            let k = parts.next().unwrap_or("");
            let n = parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            match k {
                "open" | "partial" => sig.open_total += n,
                "fixed" => {
                    sig.fixed_or_verified += n;
                    sig.fixed_unverified += n;
                }
                "verified" => sig.fixed_or_verified += n,
                _ => {}
            }
        }
    } else {
        errors.push("`papercut census` failed or timed out");
    }
    let mut open_p0_p1_count = 0u64;
    if let Some(list) =
        run_defect_cli_timeout(&["list", "--state", "open", "--severity", "p0,p1"], 3500).await
    {
        for line in list.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                open_p0_p1_count += 1;
                if sig.high_sev_items.len() < 25 {
                    sig.high_sev_items.push(trimmed.to_string());
                }
            }
        }
    } else {
        errors.push("`papercut list --state open --severity p0,p1` failed or timed out");
    }
    sig.open_p0_p1_total = open_p0_p1_count;
    if let Some(p2_txt) = run_defect_cli_timeout(
        &["count", "--state", "open,partial", "--severity", "p2"],
        3500,
    )
    .await
    .and_then(|s| s.trim().parse::<u64>().ok())
    {
        sig.open_p2_estimate = p2_txt;
        sig.open_p3_total = sig
            .open_total
            .saturating_sub(open_p0_p1_count.saturating_add(p2_txt));
    } else {
        sig.open_p2_estimate = sig.open_total.saturating_sub(open_p0_p1_count);
    }
    if !errors.is_empty() {
        sig.probe_error = Some(errors.join("; "));
    }
    sig
}

/// Fetches open P2 papercut slugs when all P0/P1 defects are already handled so Domain Guardians
/// continue driving down real product defects instead of idling.
pub async fn probe_open_p2_papercuts(limit: usize) -> Vec<String> {
    let Some(list) =
        run_defect_cli_timeout(&["list", "--state", "open", "--severity", "p2"], 3500).await
    else {
        return Vec::new();
    };
    list.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|slug| !slug.is_empty())
        .take(limit)
        .map(String::from)
        .collect()
}

/// Checks if `lastcorp` itself has any open papercut filed against it.
pub async fn count_open_lastcorp_papercuts() -> usize {
    let Some(list) = run_defect_cli_timeout(&["list", "--state", "open"], 3500).await else {
        return 0;
    };
    list.lines()
        .filter(|line| {
            let l = line.to_ascii_lowercase();
            l.contains("lastcorp") || l.contains("last-corp")
        })
        .count()
}

const GITHUB_PR_PROBE_TTL: Duration = Duration::from_secs(60);
const PR_DIFF_CACHE_MAX_ENTRIES: usize = 128;
const ETAG_REST_CACHE_MAX_ENTRIES: usize = 256;
const GRAPHQL_PR_ROLLUP_SELECTION: &str = "commits(last: 1) { nodes { commit { oid statusCheckRollup { state contexts(first: 25) { nodes { ... on CheckRun { name status conclusion detailsUrl databaseId } ... on StatusContext { context state targetUrl } } } } } } }";
const GRAPHQL_PR_LIST_FIELDS: &str = "number title headRefName headRefOid baseRefOid isDraft updatedAt reviewDecision mergeable mergeStateStatus autoMergeRequest { enabledAt }";
const GRAPHQL_PR_STATUS_FIELDS: &str = "number state url isDraft headRefName headRefOid baseRefOid reviewDecision mergeable mergeStateStatus autoMergeRequest { enabledAt } mergeCommit { oid }";

type PrProbeCacheMap = HashMap<String, (Instant, Vec<RepoPrItem>)>;

/// Bounded in-memory LRU cache used for immutable GitHub PR diffs, failed job logs, and ETag entries.
pub(crate) struct BoundedLru<K, V> {
    capacity: usize,
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Eq + Hash + Clone, V: Clone> BoundedLru<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            map: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
        }
    }

    pub(crate) fn get(&mut self, key: &K) -> Option<V> {
        let val = self.map.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(val)
    }

    pub(crate) fn insert(&mut self, key: K, val: V) {
        if self.capacity == 0 {
            return;
        }
        if self.map.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        } else {
            while self.order.len() >= self.capacity {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    pub(crate) fn remove_where(&mut self, pred: impl Fn(&K) -> bool) {
        self.order.retain(|k| !pred(k));
        self.map.retain(|k, _| !pred(k));
    }
}

type PrDiffCache = Mutex<BoundedLru<(String, u64, String), String>>;
type RestEtagCache = Mutex<BoundedLru<String, (String, String)>>;

static GITHUB_PR_REFRESH_INFLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn github_pr_probe_cache() -> &'static Mutex<PrProbeCacheMap> {
    static CACHE: OnceLock<Mutex<PrProbeCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn github_pr_refresh_inflight() -> &'static Mutex<HashSet<String>> {
    GITHUB_PR_REFRESH_INFLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

struct PrRefreshInflightGuard {
    repos: Vec<String>,
}

impl Drop for PrRefreshInflightGuard {
    fn drop(&mut self) {
        let mut guard = github_pr_refresh_inflight()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for repo in &self.repos {
            guard.remove(repo);
        }
    }
}

fn github_pr_diff_cache() -> &'static PrDiffCache {
    static CACHE: OnceLock<PrDiffCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedLru::new(PR_DIFF_CACHE_MAX_ENTRIES)))
}

fn github_rest_etag_cache() -> &'static RestEtagCache {
    static CACHE: OnceLock<RestEtagCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedLru::new(ETAG_REST_CACHE_MAX_ENTRIES)))
}

pub(crate) fn extract_pr_head_oid(pr_node: &Value) -> String {
    pr_node
        .get("headRefOid")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            pr_node
                .pointer("/commits/nodes/0/commit/oid")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(crate) fn normalize_graphql_check_contexts(pr_node: &Value) -> Vec<Value> {
    if let Some(nodes) = pr_node
        .pointer("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes")
        .and_then(Value::as_array)
    {
        return nodes.clone();
    }
    pr_node
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn normalize_graphql_pr_node(pr_node: &Value) -> Value {
    let head_oid = extract_pr_head_oid(pr_node);
    let rollup_state = pr_node
        .pointer("/commits/nodes/0/commit/statusCheckRollup/state")
        .and_then(Value::as_str)
        .unwrap_or("");
    let contexts = normalize_graphql_check_contexts(pr_node);
    json!({
        "number": pr_node.get("number").and_then(Value::as_u64).unwrap_or(0),
        "state": pr_node.get("state").and_then(Value::as_str).unwrap_or(""),
        "url": pr_node.get("url").and_then(Value::as_str).unwrap_or(""),
        "isDraft": pr_node.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "headRefName": pr_node.get("headRefName").and_then(Value::as_str).unwrap_or(""),
        "headRefOid": head_oid,
        "baseRefOid": pr_node.get("baseRefOid").and_then(Value::as_str).unwrap_or(""),
        "reviewDecision": pr_node.get("reviewDecision").and_then(Value::as_str).unwrap_or(""),
        "mergeable": pr_node.get("mergeable").and_then(Value::as_str).unwrap_or(""),
        "mergeStateStatus": pr_node.get("mergeStateStatus").and_then(Value::as_str).unwrap_or(""),
        "autoMergeRequest": pr_node.get("autoMergeRequest").cloned().unwrap_or(Value::Null),
        "mergeCommit": pr_node.get("mergeCommit").cloned().unwrap_or(Value::Null),
        "statusCheckRollupState": rollup_state,
        "statusCheckRollup": contexts,
    })
}

fn parse_check_contexts(pr_node: &Value) -> Vec<PrCheckContext> {
    normalize_graphql_check_contexts(pr_node)
        .into_iter()
        .map(|c| PrCheckContext {
            name: c
                .get("name")
                .or_else(|| c.get("context"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            status: c
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            conclusion: c
                .get("conclusion")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            state: c
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            details_url: c
                .get("detailsUrl")
                .or_else(|| c.get("targetUrl"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            database_id: c.get("databaseId").and_then(Value::as_u64),
        })
        .collect()
}

fn parse_repo_pr_items(items: &[Value]) -> Vec<RepoPrItem> {
    items
        .iter()
        .filter_map(|v| {
            let head_sha = extract_pr_head_oid(v);
            let rollup_state = v
                .pointer("/commits/nodes/0/commit/statusCheckRollup/state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let auto_merge_enabled = v.get("autoMergeRequest").is_some_and(|am| !am.is_null());
            Some(RepoPrItem {
                number: v.get("number")?.as_u64()?,
                title: v.get("title")?.as_str()?.to_string(),
                branch: v
                    .get("headRefName")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                head_sha,
                base_sha: v
                    .get("baseRefOid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                is_draft: v.get("isDraft").and_then(|x| x.as_bool()).unwrap_or(false),
                updated_at: v
                    .get("updatedAt")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                review_decision: v
                    .get("reviewDecision")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                mergeable: v
                    .get("mergeable")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                merge_state_status: v
                    .get("mergeStateStatus")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                auto_merge_enabled,
                rollup_state,
                check_contexts: parse_check_contexts(v),
            })
        })
        .collect()
}

fn parse_concrete_github_repo(raw: &str) -> Option<(String, String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('*') {
        return None;
    }
    let (owner, name) = trimmed.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    let is_safe = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    if !is_safe(owner) || !is_safe(name) {
        return None;
    }
    Some((trimmed.to_string(), owner.to_string(), name.to_string()))
}

fn split_http_header_body(raw: &str) -> Option<(&str, &str)> {
    match (raw.find("\r\n\r\n"), raw.find("\n\n")) {
        (Some(crlf), Some(lf)) => {
            if crlf <= lf {
                Some((&raw[..crlf], &raw[crlf + 4..]))
            } else {
                Some((&raw[..lf], &raw[lf + 2..]))
            }
        }
        (Some(crlf), None) => Some((&raw[..crlf], &raw[crlf + 4..])),
        (None, Some(lf)) => Some((&raw[..lf], &raw[lf + 2..])),
        (None, None) => Some((raw, "")),
    }
}

fn parse_http_headers_and_body(raw: &str) -> Option<(u16, Option<String>, &str)> {
    let mut rest = raw;
    let mut last_status = None;
    let mut last_etag = None;
    while rest.starts_with("HTTP/1.") || rest.starts_with("HTTP/2") {
        let (hdrs, body) = split_http_header_body(rest)?;
        let status_code = hdrs
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())?;
        let mut etag = None;
        for line in hdrs.lines().skip(1) {
            if let Some((name, val)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("etag") {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        etag = Some(trimmed.to_string());
                    }
                }
            }
        }
        last_status = Some(status_code);
        last_etag = etag;
        rest = body;
        if status_code != 301 && status_code != 302 && status_code != 307 && status_code != 308 {
            break;
        }
    }
    last_status.map(|st| (st, last_etag, rest))
}

/// Conditional GitHub REST GET using `If-None-Match` ETag headers (`gh api -i`).
/// On `304 Not Modified` (which costs 0 GitHub REST rate-limit quota and causes `gh api`
/// to exit non-zero), returns the cached body immediately.
pub(crate) async fn gh_api_rest_conditional(endpoint: &str, timeout_ms: u64) -> Option<String> {
    let cached = github_rest_etag_cache()
        .lock()
        .ok()
        .and_then(|mut guard| guard.get(&endpoint.to_string()));

    let mut attempt_with_etag = cached.is_some();
    for _ in 0..2 {
        let mut args = vec!["api", "-i", endpoint];
        let header_arg;
        if attempt_with_etag {
            if let Some((ref etag, _)) = cached {
                header_arg = format!("If-None-Match: {}", etag);
                args.push("-H");
                args.push(&header_arg);
            }
        }
        let out = run_cmd_raw("gh", &args, true, timeout_ms).await?;
        let raw = String::from_utf8_lossy(&out.stdout);
        if let Some((status, new_etag, body)) = parse_http_headers_and_body(&raw) {
            if status == 304 {
                if let Some((_, cached_body)) = cached {
                    return Some(cached_body);
                }
            }
            if out.status.success() && (200..300).contains(&status) {
                let body_str = body.trim().to_string();
                if let Some(etag) = new_etag {
                    if let Ok(mut guard) = github_rest_etag_cache().lock() {
                        guard.insert(endpoint.to_string(), (etag, body_str.clone()));
                    }
                }
                return Some(body_str);
            }
        }
        if attempt_with_etag {
            // Retry once unconditionally if the server rejected our conditional header.
            attempt_with_etag = false;
            continue;
        }
        break;
    }
    None
}

async fn run_gh_graphql(query: &str, timeout_ms: u64) -> Option<Value> {
    let query_arg = format!("query={}", query);
    let out = run_cmd_raw(
        "gh",
        &["api", "graphql", "-f", &query_arg],
        true,
        timeout_ms,
    )
    .await?;
    // GitHub returns partial GraphQL data with a non-zero `gh` exit when one
    // aliased repository is NOT_FOUND. Keep the valid stdout so callers can
    // retain successful aliases and cache the missing repository as empty,
    // rather than falling back to one `gh pr list` process per repository.
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<Value>(&stdout)
        .ok()
        .filter(|val| val.get("data").is_some())
}

/// Fetches a PR diff via `gh pr diff`, memoized immutably by `(repo, pr_number, head_ref_oid)`
/// (bounded to 128 entries) so identical PR heads never incur duplicate REST calls.
pub(crate) async fn fetch_pr_diff_cached(repo: &str, pr_number: u64, head_ref_oid: &str) -> String {
    let oid = head_ref_oid.trim();
    if !oid.is_empty() {
        if let Ok(mut guard) = github_pr_diff_cache().lock() {
            if let Some(cached) = guard.get(&(repo.to_string(), pr_number, oid.to_string())) {
                return cached;
            }
        }
    }
    let num_str = pr_number.to_string();
    let Some(out) = run_cmd_raw("gh", &["pr", "diff", &num_str, "-R", repo], true, 12_000).await
    else {
        return String::new();
    };
    if !out.status.success() {
        return String::new();
    }
    let diff = String::from_utf8_lossy(&out.stdout).to_string();
    if !oid.is_empty() {
        if let Ok(mut guard) = github_pr_diff_cache().lock() {
            guard.insert((repo.to_string(), pr_number, oid.to_string()), diff.clone());
        }
    }
    diff
}

struct RepoPrBatchTarget {
    full: String,
    owner: String,
    name: String,
    pr_nums: Vec<u64>,
}

/// Batches open PR status queries across `(repo, pr_number)` pairs into GraphQL (using the
/// separate 5,000/hr `graphql` pool instead of `core` REST) for `worker::poll_open_worker_prs`.
pub(crate) async fn probe_github_prs_status_batched(
    targets: &[(String, u64)],
) -> HashMap<(String, u64), Value> {
    let mut out = HashMap::new();
    if targets.is_empty() {
        return out;
    }

    let mut by_repo: std::collections::BTreeMap<String, (String, String, Vec<u64>)> =
        std::collections::BTreeMap::new();
    for (repo, num) in targets {
        if *num == 0 {
            continue;
        }
        if let Some((full, owner, name)) = parse_concrete_github_repo(repo) {
            let entry = by_repo
                .entry(full)
                .or_insert_with(|| (owner, name, Vec::new()));
            if !entry.2.contains(num) {
                entry.2.push(*num);
            }
        }
    }
    if by_repo.is_empty() {
        return out;
    }

    // Chunk at ~20 PRs per GraphQL request to stay safely inside GitHub's GraphQL node budget.
    let mut repo_chunks: Vec<Vec<RepoPrBatchTarget>> = Vec::new();
    let mut current_chunk: Vec<RepoPrBatchTarget> = Vec::new();
    let mut current_count = 0usize;
    for (full, (owner, name, nums)) in by_repo {
        for num_slice in nums.chunks(20) {
            if current_count + num_slice.len() > 20 && !current_chunk.is_empty() {
                repo_chunks.push(current_chunk);
                current_chunk = Vec::new();
                current_count = 0;
            }
            current_count += num_slice.len();
            current_chunk.push(RepoPrBatchTarget {
                full: full.clone(),
                owner: owner.clone(),
                name: name.clone(),
                pr_nums: num_slice.to_vec(),
            });
        }
    }
    if !current_chunk.is_empty() {
        repo_chunks.push(current_chunk);
    }

    for chunk in repo_chunks {
        let mut repo_fragments = Vec::with_capacity(chunk.len());
        for (r_idx, item) in chunk.iter().enumerate() {
            let mut pr_fragments = Vec::with_capacity(item.pr_nums.len());
            for (p_idx, num) in item.pr_nums.iter().enumerate() {
                pr_fragments.push(format!(
                    "p{}: pullRequest(number: {}) {{ {} {} }}",
                    p_idx, num, GRAPHQL_PR_STATUS_FIELDS, GRAPHQL_PR_ROLLUP_SELECTION
                ));
            }
            repo_fragments.push(format!(
                "r{}: repository(owner: \"{}\", name: \"{}\") {{ {} }}",
                r_idx,
                item.owner,
                item.name,
                pr_fragments.join(" ")
            ));
        }
        let query = format!("query {{ {} }}", repo_fragments.join(" "));
        let Some(parsed_root) = run_gh_graphql(&query, 12_000).await else {
            continue;
        };
        let Some(data_obj) = parsed_root.get("data").and_then(Value::as_object) else {
            continue;
        };
        for (r_idx, item) in chunk.iter().enumerate() {
            let repo_alias = format!("r{}", r_idx);
            let Some(repo_obj) = data_obj.get(&repo_alias) else {
                continue;
            };
            for (p_idx, num) in item.pr_nums.iter().enumerate() {
                let pr_alias = format!("p{}", p_idx);
                if let Some(pr_node) = repo_obj.get(&pr_alias).filter(|v| !v.is_null()) {
                    out.insert(
                        (item.full.clone(), *num),
                        normalize_graphql_pr_node(pr_node),
                    );
                }
            }
        }
    }
    out
}

/// Normalizes REST `commits/<sha>/check-runs` JSON into the GraphQL `statusCheckRollup`
/// check-context shape and computes the aggregate `statusCheckRollupState`.
fn normalize_rest_check_runs(raw_json: &str) -> (String, Vec<Value>) {
    let Ok(parsed) = serde_json::from_str::<Value>(raw_json) else {
        return (String::new(), Vec::new());
    };
    let Some(runs) = parsed.get("check_runs").and_then(Value::as_array) else {
        return (String::new(), Vec::new());
    };
    if runs.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut any_pending = false;
    let mut any_failed = false;
    let mut contexts = Vec::with_capacity(runs.len());
    for run in runs {
        let name = run.get("name").and_then(Value::as_str).unwrap_or("");
        let status = run
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let conclusion = run
            .get("conclusion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        if status != "COMPLETED" {
            any_pending = true;
        } else if !matches!(conclusion.as_str(), "SUCCESS" | "SKIPPED" | "NEUTRAL") {
            any_failed = true;
        }
        let html_url = run.get("html_url").and_then(Value::as_str).unwrap_or("");
        let details_url = run.get("details_url").and_then(Value::as_str).unwrap_or("");
        let resolved_url = if html_url.contains("/actions/runs/") || details_url.is_empty() {
            html_url
        } else {
            details_url
        };
        contexts.push(json!({
            "name": name,
            "status": status,
            "conclusion": conclusion,
            "detailsUrl": resolved_url,
            "databaseId": run.get("id").cloned().unwrap_or(Value::Null),
        }));
    }
    let rollup_state = if any_pending {
        "PENDING"
    } else if any_failed {
        "FAILURE"
    } else {
        "SUCCESS"
    };
    (rollup_state.to_string(), contexts)
}

/// Conditional ETag REST fallback for reading a single PR when GraphQL does not return it.
pub(crate) async fn probe_github_pr_rest_conditional(repo: &str, pr_number: u64) -> Option<Value> {
    let endpoint = format!("repos/{}/pulls/{}", repo, pr_number);
    let body = gh_api_rest_conditional(&endpoint, 12_000).await?;
    let v: Value = serde_json::from_str(&body).ok()?;
    let merged = v.get("merged").and_then(Value::as_bool).unwrap_or(false);
    let raw_state = v.get("state").and_then(Value::as_str).unwrap_or("");
    let state = if merged {
        "MERGED"
    } else if raw_state.eq_ignore_ascii_case("closed") {
        "CLOSED"
    } else if raw_state.eq_ignore_ascii_case("open") {
        "OPEN"
    } else {
        raw_state
    };
    let mergeable = match v.get("mergeable").and_then(Value::as_bool) {
        Some(true) => "MERGEABLE",
        Some(false) => "CONFLICTING",
        None => "UNKNOWN",
    };
    let merge_state = v
        .get("mergeable_state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    let merge_commit = v
        .get("merge_commit_sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|oid| json!({ "oid": oid }))
        .unwrap_or(Value::Null);
    let head_sha = v.pointer("/head/sha").and_then(Value::as_str).unwrap_or("");
    let base_sha = v.pointer("/base/sha").and_then(Value::as_str).unwrap_or("");
    let (rollup_state, check_contexts) = if state == "OPEN" && !head_sha.is_empty() {
        let check_runs_ep = format!("repos/{repo}/commits/{head_sha}/check-runs?per_page=100");
        gh_api_rest_conditional(&check_runs_ep, 8_000)
            .await
            .map(|raw| normalize_rest_check_runs(&raw))
            .unwrap_or_default()
    } else {
        (String::new(), Vec::new())
    };
    Some(json!({
        "number": pr_number,
        "state": state,
        "url": v.get("html_url").and_then(Value::as_str).unwrap_or(""),
        "isDraft": v.get("draft").and_then(Value::as_bool).unwrap_or(false),
        "headRefName": v.pointer("/head/ref").and_then(Value::as_str).unwrap_or(""),
        "headRefOid": head_sha,
        "baseRefOid": base_sha,
        "reviewDecision": v.get("reviewDecision").and_then(Value::as_str).unwrap_or(""),
        "mergeable": mergeable,
        "mergeStateStatus": merge_state,
        "autoMergeRequest": v.get("auto_merge").cloned().unwrap_or(Value::Null),
        "mergeCommit": merge_commit,
        "statusCheckRollupState": rollup_state,
        "statusCheckRollup": check_contexts,
    }))
}

pub async fn probe_github_prs_batched(repos: &[String]) -> HashMap<String, Vec<RepoPrItem>> {
    let mut result = HashMap::new();
    let mut concrete: Vec<(String, String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in repos {
        if let Some((full, owner, name)) = parse_concrete_github_repo(raw) {
            if seen.insert(full.clone()) {
                concrete.push((full, owner, name));
            }
        }
    }
    if concrete.is_empty() {
        return result;
    }

    let mut missing: Vec<(String, String, String)> = Vec::new();
    if let Ok(guard) = github_pr_probe_cache().lock() {
        for (full, owner, name) in concrete {
            if let Some((at, cached)) = guard.get(&full) {
                if at.elapsed() < GITHUB_PR_PROBE_TTL {
                    result.insert(full, cached.clone());
                    continue;
                }
            }
            missing.push((full, owner, name));
        }
    } else {
        missing = concrete;
    }

    if missing.is_empty() {
        return result;
    }

    let mut fragments = Vec::with_capacity(missing.len());
    for (idx, (_, owner, name)) in missing.iter().enumerate() {
        fragments.push(format!(
            "r{}: repository(owner: \"{}\", name: \"{}\") {{ pullRequests(states: OPEN, first: 8, orderBy: {{field: UPDATED_AT, direction: DESC}}) {{ nodes {{ {} {} }} }} }}",
            idx, owner, name, GRAPHQL_PR_LIST_FIELDS, GRAPHQL_PR_ROLLUP_SELECTION
        ));
    }
    let query = format!("query {{ {} }}", fragments.join(" "));

    if let Some(parsed_root) = run_gh_graphql(&query, 10_000).await {
        if let Some(data_obj) = parsed_root.get("data").and_then(Value::as_object) {
            let all_null_with_non_not_found_err = data_obj.values().all(Value::is_null)
                && parsed_root
                    .get("errors")
                    .and_then(Value::as_array)
                    .is_some_and(|errs| {
                        !errs.is_empty()
                            && errs
                                .iter()
                                .any(|e| e.get("type").and_then(Value::as_str) != Some("NOT_FOUND"))
                    });
            if !all_null_with_non_not_found_err {
                let now = Instant::now();
                let mut batch_entries: Vec<(String, Vec<RepoPrItem>)> =
                    Vec::with_capacity(missing.len());
                for (idx, (full, _, _)) in missing.iter().enumerate() {
                    let alias = format!("r{}", idx);
                    let items = data_obj
                        .get(&alias)
                        .and_then(|r| r.pointer("/pullRequests/nodes"))
                        .and_then(Value::as_array)
                        .map(|nodes| parse_repo_pr_items(nodes))
                        .unwrap_or_default();
                    batch_entries.push((full.clone(), items));
                }
                if let Ok(mut guard) = github_pr_probe_cache().lock() {
                    for (full, items) in &batch_entries {
                        guard.insert(full.clone(), (now, items.clone()));
                    }
                }
                for (full, items) in batch_entries {
                    result.insert(full, items);
                }
                return result;
            }
        }
    }

    for (full, _, _) in missing {
        let prs = probe_github_prs_cli_fallback(&full).await;
        result.insert(full, prs);
    }
    result
}

async fn probe_github_prs_cli_fallback(repo: &str) -> Vec<RepoPrItem> {
    let parsed = match run_cmd_timeout(
        "gh",
        &[
            "pr",
            "list",
            "-R",
            repo,
            "--state",
            "open",
            "--limit",
            "8",
            "--json",
            "number,title,headRefName,headRefOid,baseRefOid,isDraft,updatedAt,reviewDecision",
        ],
        true,
        6000,
    )
    .await
    .and_then(|stdout| serde_json::from_str::<Value>(&stdout).ok())
    {
        Some(Value::Array(items)) => parse_repo_pr_items(&items),
        _ => Vec::new(),
    };

    if let Ok(mut guard) = github_pr_probe_cache().lock() {
        guard.insert(repo.to_string(), (Instant::now(), parsed.clone()));
    }
    parsed
}

/// Non-blocking stale-while-revalidate GitHub PR probe for dashboard overview reads.
/// Synchronously returns any cached `Vec<RepoPrItem>` entries (including stale entries past
/// `GITHUB_PR_PROBE_TTL`) and schedules a deduplicated background GraphQL refresh for missing
/// or stale repositories without waiting on any `gh` subprocess.
pub fn probe_github_prs_nonblocking(repos: &[String]) -> HashMap<String, Vec<RepoPrItem>> {
    let mut result = HashMap::new();
    let mut concrete: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for raw in repos {
        if let Some((full, _, _)) = parse_concrete_github_repo(raw) {
            if seen.insert(full.clone()) {
                concrete.push(full);
            }
        }
    }
    if concrete.is_empty() {
        return result;
    }

    let mut stale_or_missing: Vec<String> = Vec::new();
    if let Ok(guard) = github_pr_probe_cache().lock() {
        for full in concrete {
            match guard.get(&full) {
                Some((at, cached)) => {
                    result.insert(full.clone(), cached.clone());
                    if at.elapsed() >= GITHUB_PR_PROBE_TTL {
                        stale_or_missing.push(full);
                    }
                }
                None => {
                    stale_or_missing.push(full);
                }
            }
        }
    } else {
        stale_or_missing = concrete;
    }

    if stale_or_missing.is_empty() {
        return result;
    }

    let mut to_refresh: Vec<String> = Vec::new();
    {
        let mut inflight = github_pr_refresh_inflight()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for full in stale_or_missing {
            if inflight.insert(full.clone()) {
                to_refresh.push(full);
            }
        }
    }

    if !to_refresh.is_empty() {
        let inflight_guard = PrRefreshInflightGuard { repos: to_refresh };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let guard = inflight_guard;
                probe_github_prs_batched(&guard.repos).await;
            });
        }
    }

    result
}

pub async fn probe_github_prs(repo: &str) -> Vec<RepoPrItem> {
    let mut batched = probe_github_prs_batched(&[repo.to_string()]).await;
    batched.remove(repo).unwrap_or_default()
}

pub async fn probe_papercut_detail(slug: &str) -> Option<PapercutDetail> {
    let show_txt = run_defect_cli_timeout(&["show", slug], 4000).await?;
    let mut detail = PapercutDetail {
        slug: slug.to_string(),
        severity: "p1".to_string(),
        ..Default::default()
    };
    for line in show_txt.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let val = v.trim().to_string();
            match k.trim() {
                "title" => detail.title = val,
                "symptom" => detail.symptom = val,
                "component" => detail.component = val,
                "repo" => detail.repo = val,
                "severity" => detail.severity = val,
                "state" => detail.state = val,
                "fixed_by" => detail.fixed_by = val,
                "verified_by" => detail.verified_by = val,
                "seen_count" => detail.seen_count = val.parse::<u64>().unwrap_or(1),
                "updated_at" => detail.updated_at = val,
                _ => {}
            }
        }
    }
    if detail.title.is_empty() {
        return None;
    }
    if let Some(sightings) = run_defect_cli_timeout(&["sightings", slug], 4000).await {
        detail.sightings = sightings.chars().take(2400).collect();
    }
    Some(detail)
}

async fn fetch_single_pr_metadata_graphql(repo: &str, pr_number: u64) -> Option<Value> {
    let (_, owner, name) = parse_concrete_github_repo(repo)?;
    let query = format!(
        "query {{ repository(owner: \"{}\", name: \"{}\") {{ pullRequest(number: {}) {{ number title body isDraft headRefName headRefOid baseRefOid reviewDecision mergeable mergeStateStatus autoMergeRequest {{ enabledAt }} files(first: 40) {{ nodes {{ path }} }} {} }} }} }}",
        owner, name, pr_number, GRAPHQL_PR_ROLLUP_SELECTION
    );
    let root = run_gh_graphql(&query, 10_000).await?;
    let pr_node = root.pointer("/data/repository/pullRequest")?;
    (!pr_node.is_null()).then(|| pr_node.clone())
}

pub async fn probe_github_pr_diff(repo: &str, pr_number: u64) -> Option<PrDiffSnapshot> {
    let num_str = pr_number.to_string();
    let meta: Value = match fetch_single_pr_metadata_graphql(repo, pr_number).await {
        Some(node) => node,
        None => {
            let meta_raw = run_cmd_timeout(
                "gh",
                &[
                    "pr",
                    "view",
                    &num_str,
                    "-R",
                    repo,
                    "--json",
                    "number,title,body,isDraft,headRefName,headRefOid,baseRefOid,reviewDecision,mergeable,mergeStateStatus,autoMergeRequest,statusCheckRollup,files",
                ],
                true,
                10_000,
            )
            .await?;
            serde_json::from_str(&meta_raw).ok()?
        }
    };

    let mut files = Vec::new();
    let file_nodes = meta
        .pointer("/files/nodes")
        .or_else(|| meta.get("files"))
        .and_then(|v| v.as_array());
    if let Some(arr) = file_nodes {
        for f in arr.iter().take(40) {
            if let Some(p) = f.get("path").and_then(|x| x.as_str()) {
                files.push(p.to_string());
            }
        }
    }

    let mut green_checks = 0usize;
    let mut pending_checks = 0usize;
    let mut failed_checks = Vec::new();
    for c in normalize_graphql_check_contexts(&meta) {
        let name = c
            .get("name")
            .or_else(|| c.get("context"))
            .and_then(|v| v.as_str())
            .unwrap_or("check");
        let status = c
            .get("status")
            .or_else(|| c.get("state"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let conclusion = c.get("conclusion").and_then(|v| v.as_str()).unwrap_or("");

        if conclusion.eq_ignore_ascii_case("SUCCESS")
            || conclusion.eq_ignore_ascii_case("SKIPPED")
            || conclusion.eq_ignore_ascii_case("NEUTRAL")
            || status.eq_ignore_ascii_case("SUCCESS")
        {
            green_checks += 1;
        } else if conclusion.eq_ignore_ascii_case("FAILURE")
            || conclusion.eq_ignore_ascii_case("TIMED_OUT")
            || conclusion.eq_ignore_ascii_case("CANCELLED")
            || status.eq_ignore_ascii_case("FAILURE")
            || status.eq_ignore_ascii_case("ERROR")
        {
            failed_checks.push(format!(
                "{} ({})",
                name,
                if conclusion.is_empty() {
                    status
                } else {
                    conclusion
                }
            ));
        } else {
            pending_checks += 1;
        }
    }

    let head_ref_oid = extract_pr_head_oid(&meta);
    let base_ref_oid = meta
        .get("baseRefOid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let diff_raw = fetch_pr_diff_cached(repo, pr_number, &head_ref_oid).await;
    let diff_excerpt: String = diff_raw.chars().take(8500).collect();
    let body: String = meta
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(1800)
        .collect();

    Some(PrDiffSnapshot {
        number: pr_number,
        title: meta
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        body,
        branch: meta
            .get("headRefName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        head_sha: head_ref_oid,
        base_sha: base_ref_oid,
        files,
        green_checks,
        pending_checks,
        failed_checks,
        diff_excerpt,
    })
}

pub fn probe_failure_review_scopes() -> (bool, usize) {
    let Some(cfg_path) = env::var("LASTCORP_FAILURE_REVIEW_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
    else {
        return (false, 0);
    };
    let path = Path::new(cfg_path.trim());
    let Ok(content) = std::fs::read_to_string(path) else {
        return (false, 0);
    };
    let count = content
        .lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("[[") && t.ends_with("]]")
        })
        .count();
    (true, count)
}

/// Bounded, deterministic root-cause categories for a failed or incomplete Work run.
/// These mirror signals the WorkerRun record already carries (`exec_stage`,
/// `last_error`) and the aging check `worker::current_stage_duration` already
/// computes; no new schema field and no extra LastDB read.
pub const WORK_RUN_CAUSE_MISSING_RUN: &str = "missing_worker_run";
pub const WORK_RUN_CAUSE_BUILD_FAILURE: &str = "build_or_compile_failure";
pub const WORK_RUN_CAUSE_TEST_FAILURE: &str = "test_failure";
pub const WORK_RUN_CAUSE_PR_FAILURE: &str = "pr_or_review_failure";
pub const WORK_RUN_CAUSE_LASTDB_FAILURE: &str = "lastdb_or_read_gate_failure";
pub const WORK_RUN_CAUSE_TIMEOUT: &str = "timeout_or_hang";
pub const WORK_RUN_CAUSE_STALLED_STAGE: &str = "stalled_stage";
pub const WORK_RUN_CAUSE_UNCLASSIFIED: &str = "unclassified_failure";

/// Classify a WorkerRun's terminal `last_error` text into one of the bounded
/// categories above by matching known failure signals (case-insensitive). Anything
/// that does not match a known signal falls back to `WORK_RUN_CAUSE_UNCLASSIFIED`.
fn classify_worker_run_failure(last_error: &str) -> &'static str {
    let err = last_error.trim().to_ascii_lowercase();
    if err.is_empty() {
        WORK_RUN_CAUSE_UNCLASSIFIED
    } else if err.contains("timed out") || err.contains("timeout") {
        WORK_RUN_CAUSE_TIMEOUT
    } else if err.contains("cargo build")
        || err.contains("cargo check")
        || err.contains("compile")
        || err.contains("error[e")
    {
        WORK_RUN_CAUSE_BUILD_FAILURE
    } else if err.contains("cargo test") || err.contains("test failed") || err.contains("assertion")
    {
        WORK_RUN_CAUSE_TEST_FAILURE
    } else if err.contains("lastdb")
        || err.contains("read_gate")
        || err.contains("read gate")
        || err.contains("read-allowlist")
    {
        WORK_RUN_CAUSE_LASTDB_FAILURE
    } else if err.contains("gh pr")
        || err.contains("github")
        || err.contains("pull request")
        || err.contains("push rejected")
    {
        WORK_RUN_CAUSE_PR_FAILURE
    } else {
        WORK_RUN_CAUSE_UNCLASSIFIED
    }
}

/// A bounded, human-readable likely-cause summary for one failed or incomplete Work
/// run, or `None` when the run is healthy (verified, or still progressing within the
/// normal aging window). `exec_stage` is `None` when the open WorkItem has no current
/// WorkerRun record at all; `is_stalled` is the aging/overdue flag the caller already
/// derives from `worker::current_stage_duration`.
pub fn work_run_root_cause(
    exec_stage: Option<&str>,
    last_error: &str,
    is_stalled: bool,
) -> Option<(&'static str, String)> {
    match exec_stage {
        None => Some((
            WORK_RUN_CAUSE_MISSING_RUN,
            "No WorkerRun record exists yet for this open WorkItem; execution has not started or its run record is missing.".to_string(),
        )),
        Some("verified") => None,
        Some("failed") => {
            let cause = classify_worker_run_failure(last_error);
            let detail: String = if last_error.trim().is_empty() {
                "failed with no recorded error".to_string()
            } else {
                last_error.trim().chars().take(160).collect()
            };
            Some((cause, format!("Run failed ({}): {}", cause, detail)))
        }
        Some(stage) if is_stalled => Some((
            WORK_RUN_CAUSE_STALLED_STAGE,
            format!("Run has been stuck in `{}` past the normal aging window without failing or completing.", stage),
        )),
        Some(_) => None,
    }
}

pub fn metrics_summary_json(
    node: &NodeSignal,
    apps: &AppsSignal,
    papercuts: &PapercutSignal,
    pr_counts: &[(&str, usize)],
    ufr_scopes: usize,
) -> Value {
    let pr_map: serde_json::Map<String, Value> = pr_counts
        .iter()
        .map(|(r, c)| ((*r).to_string(), json!(*c)))
        .collect();
    let total_open_prs: usize = pr_counts.iter().map(|(_, c)| *c).sum();

    json!({
        "node_serving": node.serving,
        "node_build": node.build,
        "node_uptime_secs": node.uptime_secs,
        "cloud_sync": node.cloud_sync,
        "total_requests": node.total_requests,
        "refused_requests": node.refused_requests,
        "slowest_ms": (node.slowest_ms * 100.0).round() / 100.0,
        "retired_route_hits": node.retired_route_hits.len(),
        "active_healthy_apps": apps.active_healthy.len(),
        "intentionally_inactive_apps": apps.intentionally_inactive,
        "degraded_apps": apps.degraded,
        "open_papercuts": papercuts.open_total,
        "resolved_papercuts": papercuts.fixed_or_verified,
        "high_sev_papercuts": papercuts.high_sev_items.len(),
        "total_open_prs": total_open_prs,
        "open_prs_by_repo": pr_map,
        "ufr_monitored_scopes": ufr_scopes,
    })
}
