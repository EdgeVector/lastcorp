use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

const RATE_LIMIT_TTL: Duration = Duration::from_secs(90);
const MAIN_PULSE_TTL: Duration = Duration::from_secs(60);
const GRAPHQL_BATCH_CHUNK_SIZE: usize = 12;
const MAX_ETAG_CACHE_ENTRIES: usize = 256;
const MAX_GREEN_OID_MEMO_ENTRIES: usize = 512;
const REST_BUDGET_LOW_THRESHOLD: u64 = 600;

static CACHED_ETAG_HITS: AtomicU64 = AtomicU64::new(0);
static GRAPHQL_BATCH_CALLS: AtomicU64 = AtomicU64::new(0);
static REST_CALLS_AVOIDED: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default)]
struct RateLimitBase {
    core_limit: u64,
    core_remaining: u64,
    core_used: u64,
    core_reset_epoch: u64,
    graphql_limit: u64,
    graphql_remaining: u64,
    graphql_used: u64,
    graphql_reset_epoch: u64,
}

impl RateLimitBase {
    fn to_snapshot(&self) -> RateLimitSnapshot {
        RateLimitSnapshot {
            core_limit: self.core_limit,
            core_remaining: self.core_remaining,
            core_used: self.core_used,
            core_reset_epoch: self.core_reset_epoch,
            graphql_limit: self.graphql_limit,
            graphql_remaining: self.graphql_remaining,
            graphql_used: self.graphql_used,
            graphql_reset_epoch: self.graphql_reset_epoch,
            cached_etag_hits: CACHED_ETAG_HITS.load(Ordering::Relaxed),
            graphql_batch_calls: GRAPHQL_BATCH_CALLS.load(Ordering::Relaxed),
            rest_calls_avoided: REST_CALLS_AVOIDED.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    pub core_limit: u64,
    pub core_remaining: u64,
    pub core_used: u64,
    pub core_reset_epoch: u64,
    pub graphql_limit: u64,
    pub graphql_remaining: u64,
    pub graphql_used: u64,
    pub graphql_reset_epoch: u64,
    pub cached_etag_hits: u64,
    pub graphql_batch_calls: u64,
    pub rest_calls_avoided: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkflowRunPulse {
    pub database_id: u64,
    pub workflow_name: String,
    pub event: String,
    pub run_number: u64,
    pub status: String,
    pub conclusion: String,
    pub created_at: String,
    pub updated_at: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RepoMainPulse {
    pub repo: String,
    pub default_branch: String,
    pub head_oid: String,
    pub committed_date: String,
    pub status_check_rollup: String,
    pub workflow_runs: Vec<WorkflowRunPulse>,
    pub check_suites_count: usize,
    pub all_terminal_and_green: bool,
    pub unchanged_green: bool,
}

#[derive(Debug, Clone)]
struct EtagCacheEntry {
    etag: String,
    body: Value,
    last_used_seq: u64,
}

#[derive(Default)]
struct EtagCacheState {
    seq: u64,
    entries: HashMap<String, EtagCacheEntry>,
}

fn rate_limit_cache() -> &'static StdMutex<Option<(Instant, RateLimitBase)>> {
    static CACHE: OnceLock<StdMutex<Option<(Instant, RateLimitBase)>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(None))
}

fn pulse_cache() -> &'static StdMutex<HashMap<String, (Instant, RepoMainPulse)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (Instant, RepoMainPulse)>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn green_oid_memo() -> &'static StdMutex<HashMap<String, (String, bool)>> {
    static MEMO: OnceLock<StdMutex<HashMap<String, (String, bool)>>> = OnceLock::new();
    MEMO.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn etag_cache() -> &'static StdMutex<EtagCacheState> {
    static CACHE: OnceLock<StdMutex<EtagCacheState>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(EtagCacheState::default()))
}

fn build_gh_command(args: &[&str]) -> Command {
    let home = crate::config_env::home_dir();
    let base_path = env::var("PATH").unwrap_or_default();
    let mut cmd = Command::new("gh");
    cmd.args(args);
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
            home, base_path
        ),
    );
    crate::config_env::configure_github_subprocess_env(&mut cmd, true);
    cmd.kill_on_drop(true);
    cmd
}

async fn run_gh_output(args: &[&str], timeout_ms: u64) -> Option<std::process::Output> {
    let mut cmd = build_gh_command(args);
    tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .ok()?
        .ok()
}

fn parse_rate_limit_json(root: &Value) -> Option<RateLimitBase> {
    let resources = root.get("resources")?;
    let core = resources.get("core")?;
    let graphql = resources.get("graphql")?;
    Some(RateLimitBase {
        core_limit: core.get("limit").and_then(Value::as_u64).unwrap_or(0),
        core_remaining: core.get("remaining").and_then(Value::as_u64).unwrap_or(0),
        core_used: core.get("used").and_then(Value::as_u64).unwrap_or(0),
        core_reset_epoch: core.get("reset").and_then(Value::as_u64).unwrap_or(0),
        graphql_limit: graphql.get("limit").and_then(Value::as_u64).unwrap_or(0),
        graphql_remaining: graphql
            .get("remaining")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        graphql_used: graphql.get("used").and_then(Value::as_u64).unwrap_or(0),
        graphql_reset_epoch: graphql.get("reset").and_then(Value::as_u64).unwrap_or(0),
    })
}

fn update_core_rate_limit_from_headers(headers: &HashMap<String, String>) {
    if headers
        .get("x-ratelimit-resource")
        .map(|s| s.eq_ignore_ascii_case("core"))
        != Some(true)
    {
        return;
    }
    let limit = headers
        .get("x-ratelimit-limit")
        .and_then(|s| s.parse::<u64>().ok());
    let remaining = headers
        .get("x-ratelimit-remaining")
        .and_then(|s| s.parse::<u64>().ok());
    let used = headers
        .get("x-ratelimit-used")
        .and_then(|s| s.parse::<u64>().ok());
    let reset = headers
        .get("x-ratelimit-reset")
        .and_then(|s| s.parse::<u64>().ok());
    if let Ok(mut guard) = rate_limit_cache().lock() {
        if let Some((_, ref mut base)) = *guard {
            if let Some(v) = limit {
                base.core_limit = v;
            }
            if let Some(v) = remaining {
                base.core_remaining = v;
            }
            if let Some(v) = used {
                base.core_used = v;
            }
            if let Some(v) = reset {
                base.core_reset_epoch = v;
            }
        }
    }
}

/// Fetches GitHub rate-limit telemetry via `gh api rate_limit` (free on GitHub; consumes 0 `core`
/// REST quota) and caches the quota window in memory for 90 seconds.
pub async fn get_rate_limit_snapshot() -> RateLimitSnapshot {
    let stale_fallback = if let Ok(guard) = rate_limit_cache().lock() {
        if let Some((at, ref base)) = *guard {
            if at.elapsed() < RATE_LIMIT_TTL {
                return base.to_snapshot();
            }
            Some(base.clone())
        } else {
            None
        }
    } else {
        None
    };

    if let Some(out) = run_gh_output(&["api", "rate_limit"], 6_000).await {
        if out.status.success() {
            if let Ok(root) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(base) = parse_rate_limit_json(&root) {
                    let snap = base.to_snapshot();
                    if let Ok(mut guard) = rate_limit_cache().lock() {
                        *guard = Some((Instant::now(), base));
                    }
                    return snap;
                }
            }
        }
    }

    stale_fallback.unwrap_or_default().to_snapshot()
}

/// Returns `true` when GitHub's `core` REST quota is confirmed below 600 remaining calls.
pub async fn rest_budget_low() -> bool {
    let snap = get_rate_limit_snapshot().await;
    snap.core_limit > 0 && snap.core_remaining < REST_BUDGET_LOW_THRESHOLD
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

fn update_green_oid_memo(repo_lower: &str, head_oid: &str, all_terminal_and_green: bool) -> bool {
    if head_oid.is_empty() {
        return false;
    }
    let Ok(mut memo) = green_oid_memo().lock() else {
        return false;
    };
    let unchanged_green = match memo.get(repo_lower) {
        Some((prev_oid, prev_green)) => {
            all_terminal_and_green && *prev_green && prev_oid == head_oid
        }
        None => false,
    };
    if !memo.contains_key(repo_lower) && memo.len() >= MAX_GREEN_OID_MEMO_ENTRIES {
        memo.clear();
    }
    memo.insert(
        repo_lower.to_string(),
        (head_oid.to_string(), all_terminal_and_green),
    );
    unchanged_green
}

fn parse_repo_main_pulse(repo_name: &str, repo_lower: &str, node: &Value) -> Option<RepoMainPulse> {
    let branch_ref = node.get("defaultBranchRef").filter(|v| !v.is_null())?;
    let default_branch = branch_ref
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("main")
        .to_string();
    let target = branch_ref.get("target").filter(|v| !v.is_null())?;
    let head_oid = target
        .get("oid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let committed_date = target
        .get("committedDate")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let status_check_rollup = target
        .pointer("/statusCheckRollup/state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let suite_nodes = target
        .pointer("/checkSuites/nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let check_suites_count = suite_nodes.len();

    let mut workflow_runs: Vec<WorkflowRunPulse> = Vec::new();
    let mut non_workflow_failure = false;

    for cs in suite_nodes {
        let status = cs
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let conclusion = cs
            .get("conclusion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let created_at = cs
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let updated_at = cs
            .get("updatedAt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        if let Some(wr) = cs.get("workflowRun").filter(|v| v.is_object()) {
            let database_id = wr.get("databaseId").and_then(Value::as_u64).unwrap_or(0);
            let event = wr
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let run_number = wr.get("runNumber").and_then(Value::as_u64).unwrap_or(0);
            let url = wr
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let workflow_name = wr
                .pointer("/workflow/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            workflow_runs.push(WorkflowRunPulse {
                database_id,
                workflow_name,
                event,
                run_number,
                status,
                conclusion,
                created_at,
                updated_at,
                url,
            });
        } else if matches!(
            conclusion.to_ascii_uppercase().as_str(),
            "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" | "STALE"
        ) || status.eq_ignore_ascii_case("IN_PROGRESS")
        {
            non_workflow_failure = true;
        }
    }

    workflow_runs.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.database_id.cmp(&a.database_id))
    });

    let all_runs_completed = !workflow_runs.is_empty()
        && workflow_runs
            .iter()
            .all(|r| r.status.eq_ignore_ascii_case("COMPLETED"));

    let mut seen_wf: HashSet<String> = HashSet::new();
    let mut latest_wf_green = true;
    for r in &workflow_runs {
        let wf_key = r.workflow_name.to_ascii_lowercase();
        let conc_upper = r.conclusion.to_ascii_uppercase();
        if matches!(conc_upper.as_str(), "SKIPPED" | "NEUTRAL") {
            continue;
        }
        if !wf_key.is_empty() && !seen_wf.insert(wf_key) {
            continue;
        }
        if conc_upper != "SUCCESS" {
            latest_wf_green = false;
            break;
        }
    }

    let rollup_ok = status_check_rollup.eq_ignore_ascii_case("SUCCESS");
    let all_terminal_and_green = !head_oid.is_empty()
        && all_runs_completed
        && latest_wf_green
        && !non_workflow_failure
        && rollup_ok;

    let unchanged_green = update_green_oid_memo(repo_lower, &head_oid, all_terminal_and_green);

    Some(RepoMainPulse {
        repo: repo_name.to_string(),
        default_branch,
        head_oid,
        committed_date,
        status_check_rollup,
        workflow_runs,
        check_suites_count,
        all_terminal_and_green,
        unchanged_green,
    })
}

/// Fetches `defaultBranchRef` commit OID, `statusCheckRollup`, and the newest 15 `checkSuites` with
/// nested `workflowRun` metadata across multiple repositories using batched `gh api graphql`
/// queries (chunked at 12 repositories per query, cached 60 seconds in-memory per repo).
pub async fn fetch_repos_main_pulse_batched(repos: &[String]) -> HashMap<String, RepoMainPulse> {
    let mut result: HashMap<String, RepoMainPulse> = HashMap::new();
    let mut aliases_by_lower: HashMap<String, Vec<String>> = HashMap::new();
    let mut unique_repos: Vec<(String, String, String, String)> = Vec::new();

    for raw in repos {
        let Some((trimmed, owner, name)) = parse_concrete_github_repo(raw) else {
            continue;
        };
        let lower = trimmed.to_ascii_lowercase();
        let entry = aliases_by_lower.entry(lower.clone()).or_default();
        if entry.is_empty() {
            unique_repos.push((lower, trimmed.clone(), owner, name));
        }
        if !entry.iter().any(|existing| existing == &trimmed) {
            entry.push(trimmed);
        }
    }

    if unique_repos.is_empty() {
        return result;
    }

    let mut missing: Vec<(String, String, String, String)> = Vec::new();
    if let Ok(guard) = pulse_cache().lock() {
        for item in unique_repos {
            if let Some((at, cached)) = guard.get(&item.0) {
                if at.elapsed() < MAIN_PULSE_TTL {
                    if let Some(names) = aliases_by_lower.get(&item.0) {
                        for name in names {
                            let mut clone = cached.clone();
                            clone.repo = name.clone();
                            result.insert(name.clone(), clone);
                            REST_CALLS_AVOIDED.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    continue;
                }
            }
            missing.push(item);
        }
    } else {
        missing = unique_repos;
    }

    if missing.is_empty() {
        return result;
    }

    for chunk in missing.chunks(GRAPHQL_BATCH_CHUNK_SIZE) {
        let mut fragments = Vec::with_capacity(chunk.len());
        for (idx, (_, _, owner, name)) in chunk.iter().enumerate() {
            fragments.push(format!(
                "r{}: repository(owner: \"{}\", name: \"{}\") {{ defaultBranchRef {{ name target {{ ... on Commit {{ oid committedDate checkSuites(last: 15) {{ nodes {{ status conclusion createdAt updatedAt workflowRun {{ databaseId event runNumber url workflow {{ name }} }} }} }} statusCheckRollup {{ state }} }} }} }} }}",
                idx, owner, name
            ));
        }
        let query_arg = format!("query=query {{ {} }}", fragments.join(" "));
        let Some(out) = run_gh_output(&["api", "graphql", "-f", &query_arg], 10_000).await else {
            continue;
        };
        GRAPHQL_BATCH_CALLS.fetch_add(1, Ordering::Relaxed);

        let Ok(parsed_root) = serde_json::from_slice::<Value>(&out.stdout) else {
            continue;
        };
        let Some(data_obj) = parsed_root.get("data").and_then(Value::as_object) else {
            continue;
        };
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
        if all_null_with_non_not_found_err {
            continue;
        }

        let now = Instant::now();
        let mut parsed_entries: Vec<(String, RepoMainPulse)> = Vec::with_capacity(chunk.len());
        for (idx, (lower, canonical, _, _)) in chunk.iter().enumerate() {
            let alias = format!("r{}", idx);
            let Some(repo_node) = data_obj.get(&alias).filter(|v| !v.is_null()) else {
                continue;
            };
            if let Some(pulse) = parse_repo_main_pulse(canonical, lower, repo_node) {
                parsed_entries.push((lower.clone(), pulse));
            }
        }

        if let Ok(mut guard) = pulse_cache().lock() {
            for (lower, pulse) in &parsed_entries {
                guard.insert(lower.clone(), (now, pulse.clone()));
            }
        }

        for (lower, pulse) in parsed_entries {
            REST_CALLS_AVOIDED.fetch_add(1, Ordering::Relaxed);
            if let Some(names) = aliases_by_lower.get(&lower) {
                for name in names {
                    let mut clone = pulse.clone();
                    clone.repo = name.clone();
                    result.insert(name.clone(), clone);
                }
            }
        }
    }

    result
}

fn split_http_response(raw: &str) -> Option<(u16, HashMap<String, String>, &str)> {
    let mut rem = raw;
    loop {
        if !rem.starts_with("HTTP/") {
            return None;
        }
        let crlf_pos = rem.find("\r\n\r\n");
        let lf_pos = rem.find("\n\n");
        let (header_block, body) = match (crlf_pos, lf_pos) {
            (Some(c), Some(l)) if c <= l => (&rem[..c], &rem[c + 4..]),
            (Some(_), Some(l)) => (&rem[..l], &rem[l + 2..]),
            (Some(c), None) => (&rem[..c], &rem[c + 4..]),
            (None, Some(l)) => (&rem[..l], &rem[l + 2..]),
            (None, None) => (rem, ""),
        };

        let mut lines = header_block.lines();
        let status_line = lines.next()?.trim();
        let status_code = status_line.split_whitespace().nth(1)?.parse::<u16>().ok()?;

        let mut headers = HashMap::new();
        for line in lines {
            let clean = line.trim_end_matches('\r');
            if let Some((k, v)) = clean.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if !key.is_empty() {
                    headers.insert(key, val);
                }
            }
        }

        if matches!(status_code, 301 | 302 | 307 | 308) && body.trim_start().starts_with("HTTP/") {
            rem = body.trim_start();
            continue;
        }
        return Some((status_code, headers, body));
    }
}

/// Conditional GitHub REST GET via `gh api -i` with `If-None-Match` ETag caching (bounded to 256
/// entries). A `304 Not Modified` response consumes 0 `core` rate-limit quota and returns the
/// cached JSON body.
pub async fn gh_rest_get_etag_cached(endpoint: &str, timeout_ms: u64) -> Option<Value> {
    let clean_ep = endpoint.trim().trim_start_matches('/');
    if clean_ep.is_empty() || clean_ep.chars().any(char::is_whitespace) {
        return None;
    }

    let cached_etag: Option<String> = etag_cache()
        .lock()
        .ok()
        .and_then(|guard| guard.entries.get(clean_ep).map(|e| e.etag.clone()));

    let mut owned_args: Vec<String> =
        vec!["api".to_string(), "-i".to_string(), clean_ep.to_string()];
    if let Some(ref etag) = cached_etag {
        owned_args.push("-H".to_string());
        owned_args.push(format!("If-None-Match: {}", etag));
    }
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    let out = run_gh_output(&arg_refs, timeout_ms).await?;

    let raw_stdout = String::from_utf8_lossy(&out.stdout);
    let Some((status_code, headers, body)) = split_http_response(&raw_stdout) else {
        if out.status.success() {
            return serde_json::from_str::<Value>(raw_stdout.trim()).ok();
        }
        return None;
    };

    update_core_rate_limit_from_headers(&headers);

    if status_code == 304 {
        if let Ok(mut guard) = etag_cache().lock() {
            guard.seq = guard.seq.saturating_add(1);
            let next_seq = guard.seq;
            if let Some(entry) = guard.entries.get_mut(clean_ep) {
                entry.last_used_seq = next_seq;
                CACHED_ETAG_HITS.fetch_add(1, Ordering::Relaxed);
                REST_CALLS_AVOIDED.fetch_add(1, Ordering::Relaxed);
                return Some(entry.body.clone());
            }
        }
        return None;
    }

    if !(200..300).contains(&status_code) || !out.status.success() {
        return None;
    }

    let parsed = serde_json::from_str::<Value>(body.trim()).ok()?;
    if let Some(new_etag) = headers.get("etag").filter(|s| !s.is_empty()) {
        if let Ok(mut guard) = etag_cache().lock() {
            guard.seq = guard.seq.saturating_add(1);
            let next_seq = guard.seq;
            if !guard.entries.contains_key(clean_ep)
                && guard.entries.len() >= MAX_ETAG_CACHE_ENTRIES
            {
                if let Some(evict_key) = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used_seq)
                    .map(|(k, _)| k.clone())
                {
                    guard.entries.remove(&evict_key);
                }
            }
            guard.entries.insert(
                clean_ep.to_string(),
                EtagCacheEntry {
                    etag: new_etag.clone(),
                    body: parsed.clone(),
                    last_used_seq: next_seq,
                },
            );
        }
    }

    Some(parsed)
}
