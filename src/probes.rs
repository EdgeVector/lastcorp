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
const GRAPHQL_PR_ROLLUP_SELECTION: &str = "commits(last: 1) { nodes { commit { oid statusCheckRollup { state contexts(first: 25) { nodes { ... on CheckRun { name status conclusion detailsUrl databaseId } ... on StatusContext { context state targetUrl } } } } } } }";
const GRAPHQL_PR_LIST_FIELDS: &str = "number title headRefName headRefOid baseRefOid isDraft updatedAt reviewDecision mergeable mergeStateStatus autoMergeRequest { enabledAt }";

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
}

type PrDiffCache = Mutex<BoundedLru<(String, u64, String), String>>;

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
