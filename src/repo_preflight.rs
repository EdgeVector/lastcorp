//! Repository existence and reachability preflight.
//!
//! Work routed to a repo that does not exist (or is not reachable) used to be discovered only
//! after a worker started. `preflight_repo` answers that question up front with a precise,
//! prefixed error so callers can refuse, prune, or pause instead of queueing doomed work.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const POSITIVE_TTL: Duration = Duration::from_secs(600);
const NEGATIVE_TTL: Duration = Duration::from_secs(60);
const GH_TIMEOUT_MS: u64 = 8_000;
const CACHE_CAP: usize = 256;

const ERR_MISSING: &str = "repo_missing:";
const ERR_UNREACHABLE: &str = "repo_unreachable:";
const ERR_AUTH: &str = "repo_auth:";

type Verdicts = HashMap<String, (Result<(), String>, Instant)>;

/// Cached verdict per lowercase slug: plain `Result<(), String>` plus the time it was learned.
fn cache() -> &'static Mutex<Verdicts> {
    static CACHE: OnceLock<Mutex<Verdicts>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn ttl_for(verdict: &Result<(), String>) -> Duration {
    if verdict.is_ok() {
        POSITIVE_TTL
    } else {
        NEGATIVE_TTL
    }
}

fn cache_get(slug: &str) -> Option<Result<(), String>> {
    let map = cache().lock().ok()?;
    let (verdict, at) = map.get(slug)?;
    (at.elapsed() < ttl_for(verdict)).then(|| verdict.clone())
}

fn cache_put(slug: &str, verdict: &Result<(), String>) {
    let Ok(mut map) = cache().lock() else {
        return;
    };
    if map.len() >= CACHE_CAP {
        // Bounded: drop expired entries first, then the oldest one if still full.
        map.retain(|_, (v, at)| at.elapsed() < ttl_for(v));
        if map.len() >= CACHE_CAP {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
    }
    map.insert(slug.to_string(), (verdict.clone(), Instant::now()));
}

/// Returns `(owner, repo)` only for a concrete `owner/repo` slug (no wildcard, no extra parts).
fn concrete_slug(domain: &str) -> Option<(String, String)> {
    let d = domain.trim();
    if d.is_empty() || d.contains('*') || d.chars().any(char::is_whitespace) {
        return None;
    }
    let (owner, repo) = d.split_once('/')?;
    let ok = |t: &str| {
        !t.is_empty()
            && t != "."
            && t != ".."
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (ok(owner) && ok(repo)).then(|| (owner.to_string(), repo.to_string()))
}

fn classify_gh_failure(slug: &str, stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    let first = stderr.lines().next().unwrap_or("").trim();
    if lower.contains("404") || lower.contains("not found") {
        format!("{ERR_MISSING} {slug} does not exist")
    } else if lower.contains("401")
        || lower.contains("403")
        || lower.contains("auth")
        || lower.contains("login")
        || lower.contains("credential")
    {
        format!("{ERR_AUTH} cannot verify {slug}: {first}")
    } else {
        format!("{ERR_UNREACHABLE} cannot verify {slug}: {first}")
    }
}

/// Confirms `domain` exists and is reachable before work starts. Wildcard or non-concrete
/// domains (no `owner/repo` shape) are accepted. A local checkout short-circuits the remote
/// check; otherwise `gh api repos/<slug>` decides, with results cached (positive ~10 min,
/// negative ~60 s).
pub async fn preflight_repo(domain: &str) -> Result<(), String> {
    let Some((owner, repo)) = concrete_slug(domain) else {
        return Ok(());
    };
    let slug = format!("{owner}/{repo}");
    let key = slug.to_ascii_lowercase();

    if let Some(hit) = cache_get(&key) {
        return hit;
    }
    if crate::config_env::find_local_repo_checkout(Some(&owner), &repo).is_some() {
        let ok = Ok(());
        cache_put(&key, &ok);
        return ok;
    }

    let endpoint = format!("repos/{slug}");
    let verdict = match crate::worker::run_shell_cmd(
        "gh",
        &["api", &endpoint, "--silent"],
        None,
        false,
        GH_TIMEOUT_MS,
    )
    .await
    {
        Ok((true, _, _)) => Ok(()),
        Ok((false, _, stderr)) => Err(classify_gh_failure(&slug, &stderr)),
        Err(e) => Err(format!("{ERR_UNREACHABLE} cannot verify {slug}: {e}")),
    };
    cache_put(&key, &verdict);
    verdict
}

/// True when `err` came from `preflight_repo` (any of the three precise failure kinds).
pub fn is_preflight_failure(err: &str) -> bool {
    let e = err.trim_start();
    e.starts_with(ERR_MISSING) || e.starts_with(ERR_UNREACHABLE) || e.starts_with(ERR_AUTH)
}

/// True only for a confirmed 404. Pruning must use this, never mere unreachability/auth errors.
pub fn is_confirmed_missing(err: &str) -> bool {
    err.trim_start().starts_with(ERR_MISSING)
}
