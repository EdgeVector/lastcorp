use crate::agent_role::AgentRole;
use crate::lastdb::mutation;
use crate::lastdb::{ChangesReply, LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_ACTION_LEDGER, SCHEMA_PROVIDER_CREDIT, SCHEMA_ROUTE_LOG};
use crate::time_util::{
    format_rfc3339_secs, inv_ts_range_key, now_epoch_ms, now_epoch_secs, now_rfc3339,
    parse_rfc3339_secs,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::OnceCell;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteResult {
    pub route_id: String,
    pub selected_provider: String,
    pub selected_model: String,
    pub outcome: String,
    pub reply: String,
    pub latency_ms: u64,
    pub failover_occurred: bool,
    pub attempts: Vec<Value>,
}

fn provider_is_healthy(provider: &Value) -> bool {
    matches!(
        provider_readiness(provider, &now_rfc3339()),
        OperationalReadiness::Ready
    )
}

/// Add a read-time fallback indicator to each configured provider. A provider
/// has fallback readiness when a different configured provider is currently
/// healthy enough to accept a route. This projection never writes provider
/// state or changes the provider schema.
pub fn with_provider_fallback_readiness(providers: &[Value]) -> Vec<Value> {
    let healthy_count = providers
        .iter()
        .filter(|provider| provider_is_healthy(provider))
        .count();

    providers
        .iter()
        .cloned()
        .map(|mut provider| {
            let fallback_ready = healthy_count > usize::from(provider_is_healthy(&provider));
            if let Some(fields) = provider.as_object_mut() {
                fields.insert("fallback_ready".to_string(), Value::Bool(fallback_ready));
            }
            provider
        })
        .collect()
}

#[derive(Debug, Clone)]
struct ProviderSeed {
    id: &'static str,
    display_name: &'static str,
    rank: u32,
    fast_model: &'static str,
    normal_model: &'static str,
    hard_model: &'static str,
    auth_source: &'static str,
}

const DEFAULT_PROVIDERS: &[ProviderSeed] = &[
    ProviderSeed {
        id: "codex",
        display_name: "Codex CLI (ChatGPT Subscription)",
        rank: 1,
        fast_model: "gpt-5.6-luna",
        normal_model: "gpt-5.6-terra",
        hard_model: "gpt-5.6-sol",
        auth_source: "chatgpt-login",
    },
    ProviderSeed {
        id: "claude",
        display_name: "Claude Code (Subscription OAuth)",
        rank: 2,
        fast_model: "haiku",
        normal_model: "sonnet",
        hard_model: "opus",
        auth_source: "claude-oauth-token",
    },
    ProviderSeed {
        id: "agy",
        display_name: "Antigravity CLI (Gemini 4 Pool)",
        rank: 3,
        fast_model: "gemini-4-carbon-low",
        normal_model: "gemini-4-carbon-medium",
        hard_model: "gemini-4-neon-high",
        auth_source: "antigravity-session",
    },
    ProviderSeed {
        id: "grok",
        display_name: "Grok Build (xAI Usage Balance)",
        rank: 4,
        fast_model: "grok-4.7",
        normal_model: "grok-4.7",
        hard_model: "grok-4.7",
        auth_source: "grok-cli-session",
    },
];

/// Explicit model choice meaning "use the newest model this provider offers".
pub const AUTO_MODEL: &str = "auto";

/// Codex defaults written by releases before 0.5.13. They were seeded, never
/// chosen, and kept codex on the 5.6 generation after newer models shipped, so
/// missing-mode records retain that legacy interpretation. An explicit choice
/// stores a separate pinned mode, even when the plain model name is in this list.
const LEGACY_SEEDED_MODELS: &[(&str, &str)] = &[
    ("codex", "gpt-5.6-luna"),
    ("codex", "gpt-5.6-terra"),
    ("codex", "gpt-5.6-sol"),
    // Seeded before these programs ran acting turns; the programs no longer offer them.
    ("agy", "gemini-3.8-flash-medium"),
    ("grok", "grok-4.7-build-fast"),
];

const CODEX_CATALOG_TTL: Duration = Duration::from_secs(600);
const CODEX_CATALOG_RETRY: Duration = Duration::from_secs(60);

/// One entry of `codex debug models`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexModel {
    pub slug: String,
    /// `visibility == "list"`: offered to the user. Hidden entries are
    /// internal or retired models.
    pub listed: bool,
}

static CODEX_CATALOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CODEX_CATALOG: std::sync::Mutex<Option<(Instant, Vec<CodexModel>)>> =
    std::sync::Mutex::new(None);

/// The page starts the sign-in through the provider host. An agent must not start one: the
/// listener that takes the browser's answer would end with the agent's turn.
const NOT_SIGNED_IN: &str = "Not signed in · the owner signs in on the AI Settings page";

/// How often an open page has every sign-in checked again.
const LIGHTS_CHECK_EVERY: Duration = Duration::from_secs(300);
const AUTH_CHECK_CACHE_TTL: Duration = Duration::from_secs(15);
const UNKNOWN_AUTH_CHECK_CACHE_TTL: Duration = Duration::from_secs(2);
const AGY_QUOTA_CACHE_TTL: Duration = Duration::from_secs(60);
/// How long a turn's own quota refusal outweighs a quota report that still shows some left.
const EXHAUSTED_RECHECK_SECS: u64 = 15 * 60;
const PROVIDER_SLOT_COUNT: usize = 4;

type LocalAuthCacheEntry = (Instant, String, SignIn, String);
type HostAuthCacheEntry = (Instant, String, SignIn, String, Option<Vec<Quota>>);

static LOCAL_AUTH_CHECK_LOCKS: [tokio::sync::Mutex<()>; PROVIDER_SLOT_COUNT] = [
    tokio::sync::Mutex::const_new(()),
    tokio::sync::Mutex::const_new(()),
    tokio::sync::Mutex::const_new(()),
    tokio::sync::Mutex::const_new(()),
];
static LOCAL_AUTH_CHECK_CACHES: [Mutex<Option<LocalAuthCacheEntry>>; PROVIDER_SLOT_COUNT] = [
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
];
static HOST_AUTH_CHECK_LOCKS: [tokio::sync::Mutex<()>; PROVIDER_SLOT_COUNT] = [
    tokio::sync::Mutex::const_new(()),
    tokio::sync::Mutex::const_new(()),
    tokio::sync::Mutex::const_new(()),
    tokio::sync::Mutex::const_new(()),
];
static HOST_AUTH_CHECK_CACHES: [Mutex<Option<HostAuthCacheEntry>>; PROVIDER_SLOT_COUNT] = [
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
    Mutex::new(None),
];
type AgyQuotaCache = Option<(Instant, Option<Vec<Quota>>)>;
/// Held while asking Antigravity for its usage, so simultaneous checks share one subprocess.
static AGY_QUOTA_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static AGY_QUOTA_CACHE: Mutex<AgyQuotaCache> = Mutex::new(None);

fn provider_slot(provider_id: &str) -> Option<usize> {
    match provider_id {
        "codex" => Some(0),
        "claude" => Some(1),
        "agy" => Some(2),
        "grok" => Some(3),
        _ => None,
    }
}

fn auth_cache_ttl(sign_in: SignIn) -> Duration {
    if sign_in == SignIn::Unknown {
        UNKNOWN_AUTH_CHECK_CACHE_TTL
    } else {
        AUTH_CHECK_CACHE_TTL
    }
}

fn cached_local_sign_in(slot: usize, bin: &str) -> Option<(SignIn, String)> {
    LOCAL_AUTH_CHECK_CACHES[slot]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(checked, cached_bin, sign_in, _)| {
            cached_bin == bin && checked.elapsed() < auth_cache_ttl(*sign_in)
        })
        .map(|(_, _, sign_in, note)| (*sign_in, note.clone()))
}

fn clear_local_auth_cache(slot: usize) {
    *LOCAL_AUTH_CHECK_CACHES[slot]
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

fn cached_host_sign_in(slot: usize, bin: &str) -> Option<(SignIn, String, Option<Vec<Quota>>)> {
    HOST_AUTH_CHECK_CACHES[slot]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(checked, cached_bin, sign_in, _, _)| {
            cached_bin == bin && checked.elapsed() < auth_cache_ttl(*sign_in)
        })
        .map(|(_, _, sign_in, note, quota)| (*sign_in, note.clone(), quota.clone()))
}

fn clear_host_auth_cache(slot: usize) {
    *HOST_AUTH_CHECK_CACHES[slot]
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// One limit of an AI program's plan, as the program itself reports it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Quota {
    /// The models that share the limit, for example "Gemini Models".
    group: String,
    /// For example "Five Hour Limit".
    limit: String,
    percent_left: f64,
    resets_at: String,
}

/// `agy usage` prints a line for each limit: models, limit, percent left and reset time,
/// separated by tabs. When 100% remains, the reset time may be empty.
fn parse_agy_usage(raw: &str) -> Vec<Quota> {
    raw.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t').map(str::trim);
            let (group, limit) = (fields.next()?, fields.next()?);
            let percent_left: f64 = fields.next()?.strip_suffix('%')?.trim().parse().ok()?;
            let resets_at = fields.next().unwrap_or("");
            if !resets_at.is_empty() {
                parse_rfc3339_secs(resets_at)?;
            } else if percent_left < 100.0 {
                return None;
            }
            Some(Quota {
                group: group.into(),
                limit: limit.trim_end_matches("Remaining").trim().into(),
                percent_left,
                resets_at: resets_at.into(),
            })
        })
        .collect()
}

/// Last known Antigravity plan limits without starting a process.
fn cached_agy_quota() -> Option<Vec<Quota>> {
    AGY_QUOTA_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|(_, quota)| quota.clone())
}

fn cached_fresh_agy_quota() -> Option<Option<Vec<Quota>>> {
    AGY_QUOTA_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(at, _)| at.elapsed() < AGY_QUOTA_CACHE_TTL)
        .map(|(_, quota)| quota.clone())
}

/// What is left of a signed-in program's plan. This starts no model. Only Antigravity has a
/// command for it. `None`: not known.
pub(crate) async fn quota_here(provider_id: &str) -> Option<Vec<Quota>> {
    if provider_id != "agy" {
        return None;
    }
    let Some(bin) = resolve_binary_path(provider_id) else {
        *AGY_QUOTA_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return None;
    };
    if let Some(quota) = cached_fresh_agy_quota() {
        return quota;
    }
    let _singleflight = AGY_QUOTA_LOCK.lock().await;
    if let Some(quota) = cached_fresh_agy_quota() {
        return quota;
    }
    let mut cmd = Command::new(&bin);
    cmd.arg("usage")
        .env("PATH", standard_path_env())
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let quota = match tokio::time::timeout(Duration::from_millis(8000), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            Some(parse_agy_usage(&String::from_utf8_lossy(&out.stdout))).filter(|q| !q.is_empty())
        }
        _ => None,
    };
    *AGY_QUOTA_CACHE.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((Instant::now(), quota.clone()));
    quota
}

/// The used-up limit that keeps Antigravity from the models this record selects: its name and
/// when it resets. With several, the one that resets last.
fn agy_spent_limit<'a>(record: &Value, quota: &'a [Quota], now: &str) -> Option<&'a Quota> {
    let is_gemini = |name: &str| name.to_ascii_lowercase().starts_with("gemini");
    let families: Vec<bool> = ["fast", "normal", "hard"]
        .iter()
        .map(|tier| {
            if stored_model_is_auto("agy", tier, record) {
                is_gemini(&fallback_model("agy", tier))
            } else {
                is_gemini(record[tier_model_key(tier)].as_str().unwrap_or("").trim())
            }
        })
        .collect();
    quota
        .iter()
        .filter(|q| q.percent_left <= 0.0 && q.resets_at.as_str() > now)
        .filter(|q| families.contains(&is_gemini(&q.group)))
        .max_by(|a, b| a.resets_at.cmp(&b.resets_at))
}

/// Put what the program says about its plan into the provider record.
fn apply_agy_quota(rec: &mut Value, quota: &[Quota], now: &str) {
    let note = match agy_spent_limit(rec, quota, now) {
        Some(spent) => {
            rec["credit_status"] = json!("exhausted");
            rec["cooldown_until"] = json!(spent.resets_at);
            let note = format!("Antigravity {} used up", truncate_clean(&spent.limit, 60));
            rec["last_error"] = json!(note);
            note
        }
        None => {
            // A turn that was just refused knows better than a report from before it.
            let observed = parse_rfc3339_secs(rec["last_checked_at"].as_str().unwrap_or(""));
            let recent = observed.is_some_and(|at| at + EXHAUSTED_RECHECK_SECS > now_epoch_secs());
            if rec["credit_status"] != "exhausted" || recent {
                return;
            }
            rec["credit_status"] = json!("auth_ready");
            rec["cooldown_until"] = json!("");
            rec["last_error"] = json!("");
            "Antigravity has usage left".to_string()
        }
    };
    rec["remaining_note"] = json!(preserve_manual_disabled_tag(rec, &note));
}

/// The owner has just finished a sign-in: the next check must not reuse the answer before it.
/// A check that is still running stores its answer first, so this waits for it.
pub(crate) async fn forget_sign_in_answers() {
    for (slot, lock) in HOST_AUTH_CHECK_LOCKS.iter().enumerate() {
        let _running = lock.lock().await;
        clear_host_auth_cache(slot);
    }
    for (slot, lock) in LOCAL_AUTH_CHECK_LOCKS.iter().enumerate() {
        let _running = lock.lock().await;
        clear_local_auth_cache(slot);
    }
    // The new sign-in may be to another account.
    let _running_quota = AGY_QUOTA_LOCK.lock().await;
    *AGY_QUOTA_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn seed_model(seed: &ProviderSeed, fallback: &'static str) -> &'static str {
    if seed.id == "codex" {
        AUTO_MODEL
    } else {
        fallback
    }
}

fn provider_seed_record(seed: &ProviderSeed, binary_path: &str, now: &str) -> Value {
    let has_binary = !binary_path.is_empty();
    json!({
        "provider_id": seed.id,
        "display_name": seed.display_name,
        "binary_path": binary_path,
        "priority_rank": seed.rank.to_string(),
        "enabled": if seed.id != "agy" || has_binary { "true" } else { "false" },
        "credit_status": if has_binary { "auth_ready" } else { "missing_binary" },
        "fast_model": seed_model(seed, seed.fast_model),
        "normal_model": seed_model(seed, seed.normal_model),
        "hard_model": seed_model(seed, seed.hard_model),
        "auth_source": seed.auth_source,
        "remaining_note": if has_binary {
            "Installed · click Probe Credits to verify live balance"
        } else {
            "CLI binary not found on PATH"
        },
        "cooldown_until": "",
        "total_calls": "0",
        "success_calls": "0",
        "failover_count": "0",
        "last_latency_ms": "0",
        "last_checked_at": now,
        "last_error": "",
    })
}

/// Interpret a new owner input, never a stored migration default. A named model
/// from LEGACY_SEEDED_MODELS is still an explicit pin when chosen again.
pub fn is_auto_model_choice(choice: &str) -> bool {
    choice.trim().eq_ignore_ascii_case(AUTO_MODEL)
}

fn tier_model_key(tier: &str) -> &'static str {
    match tier {
        "fast" => "fast_model",
        "hard" => "hard_model",
        _ => "normal_model",
    }
}

fn seed_for(provider_id: &str) -> Option<&'static ProviderSeed> {
    DEFAULT_PROVIDERS.iter().find(|s| s.id == provider_id)
}

fn fallback_model(provider_id: &str, tier: &str) -> String {
    seed_for(provider_id)
        .map(|s| match tier {
            "fast" => s.fast_model,
            "hard" => s.hard_model,
            _ => s.normal_model,
        })
        .unwrap_or("")
        .to_string()
}

/// An explicit pin governs a named model. Named values with missing/stale auto
/// mode retain the raw-name compatibility rule: older clients can change the
/// name without clearing fields they do not know. New auto writes always store
/// raw `auto`, which remains automatic regardless of an older mode field.
fn stored_model_is_auto(provider_id: &str, tier: &str, record: &Value) -> bool {
    let key = tier_model_key(tier);
    let stored = record[key].as_str().unwrap_or("").trim();
    if stored.is_empty() || is_auto_model_choice(stored) {
        return true;
    }
    match record[format!("{key}_mode")].as_str() {
        Some("pinned") => false,
        _ => LEGACY_SEEDED_MODELS
            .iter()
            .any(|(provider, model)| *provider == provider_id && stored == *model),
    }
}

/// Splits `gpt-6.1-terra` into (`[6, 1]`, `terra`).
fn parse_codex_slug(slug: &str) -> Option<(Vec<u32>, &str)> {
    let rest = slug.strip_prefix("gpt-")?;
    let (version, family) = rest.rsplit_once('-')?;
    let parts: Option<Vec<u32>> = version.split('.').map(|n| n.parse().ok()).collect();
    let parts = parts?;
    if parts.is_empty() || family.is_empty() {
        return None;
    }
    Some((parts, family))
}

fn codex_tier_family(tier: &str) -> &'static str {
    match tier {
        "fast" => "luna",
        "hard" => "sol",
        _ => "terra",
    }
}

/// Newest accessible model of the family that serves `tier`, by numeric version
/// (preferring `visibility == "list"` entries when present for that family, and
/// otherwise selecting the newest accessible `gpt-<version>-<family>` entry in
/// `codex debug models`).
pub fn newest_codex_model(catalog: &[CodexModel], tier: &str) -> Option<String> {
    let family = codex_tier_family(tier);
    let pick = |only_listed: bool| {
        catalog
            .iter()
            .filter(|m| !only_listed || m.listed)
            .filter_map(|m| {
                let (version, fam) = parse_codex_slug(&m.slug)?;
                (fam == family).then(|| (version, m.slug.clone()))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, slug)| slug)
    };
    pick(true).or_else(|| pick(false))
}

fn parse_codex_catalog(raw: &str) -> Vec<CodexModel> {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let models = v
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| v.as_array());
    models
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let slug = m.get("slug").and_then(Value::as_str)?.to_string();
                    let listed = m.get("visibility").and_then(Value::as_str) == Some("list");
                    Some(CodexModel { slug, listed })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The models this Codex login can use, from `codex debug models`. Cached;
/// empty when Codex is missing or the call fails.
pub async fn codex_catalog() -> Vec<CodexModel> {
    let cached = || {
        let guard = CODEX_CATALOG.lock().ok()?;
        let (at, models) = guard.as_ref()?;
        let ttl = if models.is_empty() {
            CODEX_CATALOG_RETRY
        } else {
            CODEX_CATALOG_TTL
        };
        (at.elapsed() < ttl).then(|| models.clone())
    };
    if let Some(models) = cached() {
        return models;
    }
    let _singleflight = CODEX_CATALOG_LOCK.lock().await;
    if let Some(models) = cached() {
        return models;
    }
    let models = fetch_codex_catalog().await;
    if let Ok(mut guard) = CODEX_CATALOG.lock() {
        *guard = Some((Instant::now(), models.clone()));
    }
    models
}

/// The last answer of `codex_catalog`, whatever its age. `None` before the first one.
fn known_codex_catalog() -> Option<Vec<CodexModel>> {
    let guard = CODEX_CATALOG.lock().ok()?;
    guard.as_ref().map(|(_, models)| models.clone())
}

async fn fetch_codex_catalog() -> Vec<CodexModel> {
    let Some(bin) = resolve_binary_path("codex") else {
        return Vec::new();
    };
    let mut cmd = Command::new(bin);
    cmd.args(["debug", "models"])
        .env("PATH", standard_path_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(15), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            parse_codex_catalog(&String::from_utf8_lossy(&out.stdout))
        }
        _ => Vec::new(),
    }
}

/// The model a call will actually use for `tier`: the user's pinned model, or
/// for `auto` the newest one the provider offers.
pub async fn effective_model(provider_id: &str, tier: &str, record: &Value) -> String {
    let catalog = if provider_id == "codex" {
        codex_catalog().await
    } else {
        Vec::new()
    };
    model_from(provider_id, tier, record, &catalog)
}

/// Whether the owner's pinned Codex model is gone from the models this login can use. OpenAI
/// refuses every turn on such a model. An empty list is no answer, so it retires nothing.
fn codex_model_retired(
    provider_id: &str,
    tier: &str,
    record: &Value,
    catalog: &[CodexModel],
) -> bool {
    let pinned = record[tier_model_key(tier)].as_str().unwrap_or("").trim();
    provider_id == "codex"
        && !stored_model_is_auto(provider_id, tier, record)
        && !catalog.is_empty()
        && !catalog.iter().any(|model| model.slug == pinned)
}

/// The owner's pinned model, or the newest one for `auto` and in place of a retired one. The
/// stored choice stays as it is.
fn model_from(provider_id: &str, tier: &str, record: &Value, catalog: &[CodexModel]) -> String {
    if !stored_model_is_auto(provider_id, tier, record)
        && !codex_model_retired(provider_id, tier, record, catalog)
    {
        return record[tier_model_key(tier)]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if provider_id == "codex" {
        if let Some(m) = newest_codex_model(catalog, tier) {
            return m;
        }
    }
    fallback_model(provider_id, tier)
}

/// Only the sidebar uses this snapshot. Admission and conditional writes read
/// authoritative records, even if the change stream has fallen behind.
#[derive(Default)]
struct LightRows {
    caught_up: Option<Instant>,
    rows: Arc<OnceCell<Vec<Option<StoredRecord>>>>,
}

#[derive(Clone)]
pub struct AgentRouter {
    pub db: LastDbClient,
    models: Arc<crate::live::Models>,
    light_rows: Arc<Mutex<LightRows>>,
    /// The last sign-in answer of each provider since this program started.
    sign_ins: Arc<Mutex<HashMap<String, SignIn>>>,
}

/// Provider health observed for admission or an owned failed turn, independently
/// of the agent's allocated turns. A bounded backoff is not a quota claim or
/// permission to replay a started turn on another provider.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OperationalReadiness {
    Ready,
    Cooldown { wake_at: String, reason: String },
    Unavailable { reason: String },
}

impl OperationalReadiness {
    fn refusal(&self) -> LastDbError {
        let message = match self {
            Self::Ready => "Provider admission changed before launch".to_string(),
            Self::Cooldown { reason, .. } | Self::Unavailable { reason } => reason.clone(),
        };
        LastDbError {
            status: 503,
            // This code is emitted exclusively before invoking a provider. The
            // runner may refund its charged turn; started failures use other codes.
            code: "operational_provider_unavailable".into(),
            message,
            index: None,
            reason: serde_json::to_string(self).ok(),
        }
    }
}

fn has_health_backoff(status: &str) -> bool {
    matches!(status, "exhausted" | "rate_limited" | "transient_errors")
}

fn has_active_provider_fence(rec: &Value, now: &str) -> bool {
    !matches!(
        provider_health_readiness(rec, now),
        OperationalReadiness::Ready
    )
}

fn provider_health_readiness(provider: &Value, now: &str) -> OperationalReadiness {
    let status = provider["credit_status"].as_str().unwrap_or("auth_ready");
    let status_label = truncate_clean(status, 80);
    let unavailable = |reason: String| OperationalReadiness::Unavailable { reason };
    if status == "disabled" {
        return unavailable("Provider's last known health state is disabled".into());
    }
    if matches!(status, "missing_binary" | "auth_error") {
        return unavailable(format!("Provider is unavailable ({status_label})"));
    }
    if !matches!(status, "has_credits" | "auth_ready") && !has_health_backoff(status) {
        return unavailable(format!(
            "Provider health state is unsupported ({status_label})"
        ));
    }
    let cooldown = provider["cooldown_until"].as_str().unwrap_or("");
    if !cooldown.is_empty() {
        if parse_rfc3339_secs(cooldown).is_none() {
            return unavailable(format!(
                "Provider has an invalid health backoff ({status_label})"
            ));
        }
        if cooldown > now {
            return OperationalReadiness::Cooldown {
                wake_at: cooldown.to_string(),
                reason: format!("Provider health backoff ({status_label}) until {cooldown}"),
            };
        }
    } else if has_health_backoff(status) {
        return unavailable(format!(
            "Provider requires a new health observation ({status_label})"
        ));
    }
    OperationalReadiness::Ready
}

/// Why the configured agent program cannot run at the owner's current global access level.
/// Dispatch and owner-facing settings must use this same pre-launch constraint.
fn agent_cli_refusal(provider_id: &str) -> Option<&'static str> {
    let full = crate::provider_host::data_dir(&[])
        .is_ok_and(|data| crate::access::read(&data) == crate::access::Access::Full);
    crate::agent_cli::refuses(provider_id, full)
}

/// The state, reason and end time that a provider's light shows.
fn provider_light(id: &str, record: &Value, now: &str) -> (&'static str, String, String) {
    let status = record["credit_status"].as_str().unwrap_or("auth_ready");
    let off = |reason: &str| ("off", reason.to_string(), String::new());
    if status == "missing_binary" {
        return off(status);
    }
    if status == "disabled" || record["enabled"].as_str() == Some("false") {
        return off("off");
    }
    // A sign-in that never worked is not a connection that was lost.
    if status == "auth_error" && parse_u64_field(record, "success_calls") == 0 {
        return off(status);
    }
    if agent_cli_refusal(id).is_some() {
        return off("needs_full_access");
    }
    match provider_readiness(record, now) {
        OperationalReadiness::Ready => ("available", String::new(), String::new()),
        OperationalReadiness::Cooldown { wake_at, .. } => {
            ("down", truncate_clean(status, 80), wake_at)
        }
        OperationalReadiness::Unavailable { .. } => {
            ("down", truncate_clean(status, 80), String::new())
        }
    }
}

fn provider_readiness(provider: &Value, now: &str) -> OperationalReadiness {
    if provider["enabled"].as_str() == Some("false") {
        return OperationalReadiness::Unavailable {
            reason: "Provider is disabled by its owner".into(),
        };
    }
    provider_health_readiness(provider, now)
}

#[derive(Debug)]
pub(crate) enum CallFailureKind {
    Exhausted(String),
    RateLimited(String),
    AuthError(String),
    Transient(String),
}

const MANUAL_DISABLED_TAG: &str = "[manual-disabled]";

fn command_exists(provider_id: &str) -> bool {
    resolve_binary_path(provider_id).is_some()
}

fn is_manually_disabled(rec: &Value) -> bool {
    rec.get("remaining_note")
        .and_then(Value::as_str)
        .is_some_and(|note| note.contains(MANUAL_DISABLED_TAG))
}

fn strip_manual_disabled_tag(note: &str) -> String {
    note.replace(MANUAL_DISABLED_TAG, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn stamp_manual_disabled_tag(existing_note: &str, custom_note: Option<&str>) -> String {
    let base = custom_note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| existing_note.trim());
    let clean = strip_manual_disabled_tag(base);
    if clean.is_empty() {
        format!("{} Disabled by Founder", MANUAL_DISABLED_TAG)
    } else {
        format!("{} {}", MANUAL_DISABLED_TAG, clean)
    }
}

fn preserve_manual_disabled_tag(prev_rec: &Value, next_note: &str) -> String {
    if is_manually_disabled(prev_rec) {
        stamp_manual_disabled_tag("", Some(next_note))
    } else {
        next_note.to_string()
    }
}

fn should_auto_enable_agy(rec: &Value, agy_installed: bool) -> bool {
    if rec.get("provider_id").and_then(Value::as_str) != Some("agy") {
        return false;
    }
    if rec.get("enabled").and_then(Value::as_str) != Some("false") {
        return false;
    }
    if is_manually_disabled(rec) {
        return false;
    }
    let status = rec
        .get("credit_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    agy_installed || matches!(status, "has_credits" | "auth_ready")
}

/// How long a turn waits for the provider host before it gives up its place. One slow answer
/// is common on a busy computer, and the host is away for about ten seconds when it changes
/// to a new version.
const HOST_PATIENCE: Duration = Duration::from_secs(15);
const HOST_PROBLEM_TTL: Duration = Duration::from_secs(35);

#[derive(Clone, Debug)]
struct HostProblem {
    observed_at: Instant,
    wake_at: String,
    reason: String,
}

static HOST_PROBLEM: Mutex<Option<HostProblem>> = Mutex::new(None);

fn clear_host_problem() {
    *HOST_PROBLEM.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn plain_host_error(why: &str) -> String {
    match why {
        "Provider host status timed out" => "it did not answer in time".into(),
        "Provider host is unavailable" => "it is not answering right now".into(),
        "Provider host is not running" => "it is starting or not running right now".into(),
        "Provider host is not installed" => "it is not installed".into(),
        "Provider host status is unknown" => "its status could not be read".into(),
        other => truncate_clean(other, 140),
    }
}

fn record_host_problem(reason: String) {
    let mut slot = HOST_PROBLEM.lock().unwrap_or_else(|e| e.into_inner());
    if crate::provider_host::configured() {
        *slot = Some(HostProblem {
            observed_at: Instant::now(),
            wake_at: format_rfc3339_secs(now_epoch_secs() + 30),
            reason,
        });
    } else {
        *slot = None;
    }
}

fn active_host_problem() -> Option<HostProblem> {
    if !crate::provider_host::configured() {
        return None;
    }
    let mut slot = HOST_PROBLEM.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_ref() {
        Some(problem) if problem.observed_at.elapsed() < HOST_PROBLEM_TTL => Some(problem.clone()),
        Some(_) => {
            *slot = None;
            None
        }
        None => None,
    }
}

/// Why a running turn waits on the configured native provider host right now, in plain words.
pub(crate) fn current_host_delay() -> Option<String> {
    active_host_problem().map(|problem| problem.reason)
}

/// Ask the provider host whether it takes turns, again until it does or `patience` is over.
/// This runs before any provider starts, so asking again repeats no work.
async fn host_readiness(patience: Duration) -> Result<Value, String> {
    let started = Instant::now();
    loop {
        let answer = crate::provider_host::readiness().await;
        let (problem, owner_reason) = match &answer {
            Ok(host)
                if host["matching_binary"].as_bool() == Some(true)
                    && host["accepting"].as_bool() == Some(true) =>
            {
                clear_host_problem();
                return answer;
            }
            Ok(host) => {
                let why = crate::provider_host::refusal_reason(host);
                (why.clone(), why)
            }
            Err(why) => (why.clone(), plain_host_error(why)),
        };
        record_host_problem(owner_reason);
        if patience.is_zero() || !crate::provider_host::configured() {
            return answer;
        }
        eprintln!(
            "lastcorp: provider host: not ready after {} ms: {problem}",
            started.elapsed().as_millis()
        );
        if started.elapsed() >= patience {
            return answer;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

impl AgentRouter {
    pub fn new(db: LastDbClient) -> Self {
        Self {
            db,
            models: Default::default(),
            light_rows: Default::default(),
            sign_ins: Default::default(),
        }
    }

    /// Active provider/model selections only. When no call owns a selection, identity is unknown.
    pub fn models_view(&self) -> Value {
        self.models.view()
    }

    /// Replace the cell so a slow read cannot repopulate an invalidated cache.
    fn invalidate_lights(&self) {
        self.light_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rows = Arc::default();
    }

    /// The company's existing change reader checks every two seconds. Only
    /// reuse a snapshot while it has recently reached the head of that stream.
    pub(crate) fn observe_providers(&self, page: Option<&ChangesReply>) {
        let mut cache = self.light_rows.lock().unwrap_or_else(|e| e.into_inner());
        let Some(page) = page.filter(|p| !p.gap && p.through == p.head) else {
            *cache = LightRows::default();
            return;
        };
        if page
            .changes
            .iter()
            .any(|c| c.schema == SCHEMA_PROVIDER_CREDIT)
        {
            cache.rows = Arc::default();
        }
        cache.caught_up = Some(Instant::now());
    }

    /// Lights and settings only show the named providers. Read those exact
    /// keys together, including on a cold start and after a change.
    async fn configured_rows(&self) -> Result<Vec<Option<StoredRecord>>, LastDbError> {
        let keys: Vec<_> = DEFAULT_PROVIDERS
            .iter()
            .map(|seed| (SCHEMA_PROVIDER_CREDIT, seed.id, None))
            .collect();
        self.db.read_keys(&keys).await
    }

    /// One light for each provider, in the order employees use them, from the last known state.
    /// `available` can take a turn, `down` worked before or is expected to and cannot now, and
    /// `off` is not connected. The first available provider is the active one: new work goes
    /// there. This starts no program, so a page may ask often.
    pub async fn lights(&self) -> Result<Value, LastDbError> {
        let snapshot = {
            let cache = self.light_rows.lock().unwrap_or_else(|e| e.into_inner());
            if cache
                .caught_up
                .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
            {
                cache.rows.clone()
            } else {
                Arc::default()
            }
        };
        let rows = snapshot.get_or_try_init(|| self.configured_rows()).await?;
        // Derive the lights again even on a cache hit. Time and access level
        // can change without a ProviderCredit write.
        let now = now_rfc3339();
        let host_problem = active_host_problem();
        let mut lights: Vec<(u32, Value)> = DEFAULT_PROVIDERS
            .iter()
            .enumerate()
            .map(|(index, seed)| {
                let record = rows
                    .get(index)
                    .and_then(Option::as_ref)
                    .map(|row| &row.record)
                    .filter(|record| record["provider_id"].as_str() == Some(seed.id));
                let (mut state, mut reason, mut until) = record
                    .map_or(("off", "not_set_up".to_string(), String::new()), |record| {
                        provider_light(seed.id, record, &now)
                    });
                if state == "available" && crate::agent_cli::runs_turns(seed.id) {
                    if let Some(problem) = &host_problem {
                        state = "down";
                        reason = "transient_errors".to_string();
                        until = problem.wake_at.clone();
                    }
                }
                let rank = record
                    .and_then(|record| record["priority_rank"].as_str())
                    .and_then(|rank| rank.parse().ok())
                    .unwrap_or(99);
                (
                    rank,
                    json!({
                        "provider_id": seed.id,
                        "display_name": seed.display_name,
                        "state": state,
                        "reason": reason,
                        "until": until,
                        "active": false,
                    }),
                )
            })
            .collect();
        lights.sort_by_key(|(rank, _)| *rank);
        let mut providers: Vec<Value> = lights.into_iter().map(|(_, light)| light).collect();
        if let Some(first) = providers.iter_mut().find(|p| p["state"] == "available") {
            first["active"] = json!(true);
        }
        Ok(json!({ "providers": providers }))
    }

    /// Whether an active provider-host delay is old enough to re-check behind `/api/ai/status`.
    pub fn host_recheck_due(&self) -> bool {
        active_host_problem().is_some_and(|p| p.observed_at.elapsed() >= Duration::from_secs(5))
    }

    /// Ping a configured native provider host once so `/api/ai/status` recovers when an
    /// overloaded host answers again while turns wait on backoff.
    pub async fn refresh_host_health(&self) {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        static FINISHED_AT: Mutex<Option<Instant>> = Mutex::new(None);
        if !crate::provider_host::configured() {
            clear_host_problem();
            return;
        }
        let entered = Instant::now();
        let _singleflight = LOCK.lock().await;
        if FINISHED_AT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|done| done >= entered)
        {
            return;
        }
        let _ = host_readiness(Duration::ZERO).await;
        *FINISHED_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// Whether the sign-ins are due for a new check for the lights. A turn checks only the
    /// providers up to the first ready one, so a backup would otherwise keep an old answer.
    pub fn lights_check_due(&self) -> bool {
        static CHECKED: Mutex<Option<Instant>> = Mutex::new(None);
        let mut checked = CHECKED.lock().unwrap_or_else(|e| e.into_inner());
        let due = checked.is_none_or(|at| at.elapsed() >= LIGHTS_CHECK_EVERY);
        if due {
            *checked = Some(Instant::now());
        }
        due
    }

    /// Owner-facing configuration. This is deliberately separate from `/api/models`, whose
    /// answer is only the identity selected by calls that are active right now.
    ///
    /// This reads what is already known and starts no program, so the page opens at once.
    /// `settings_checked` asks the programs. ProviderCredit does not prove where an
    /// executable came from, so that is reported as unknown instead of being inferred from
    /// `binary_path`.
    pub async fn settings_view(&self) -> Result<Value, LastDbError> {
        let sign_ins = self
            .sign_ins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let rows = self.configured_rows().await?;
        let agy_quota = cached_agy_quota();
        let known_catalog = known_codex_catalog();
        let catalog = known_catalog.clone().unwrap_or_default();
        let catalog_choices: Vec<String> = catalog
            .iter()
            .filter(|model| model.listed)
            .map(|model| model.slug.clone())
            .collect();
        let mut providers = Vec::with_capacity(DEFAULT_PROVIDERS.len() + 1);

        for (index, seed) in DEFAULT_PROVIDERS.iter().enumerate() {
            let Some(row) = rows
                .get(index)
                .and_then(Option::as_ref)
                .filter(|row| row.record["provider_id"].as_str() == Some(seed.id))
            else {
                providers.push(json!({
                    "provider_id": seed.id,
                    "display_name": seed.display_name,
                    "configured": false,
                    "installed": "unknown",
                    "authenticated": "unknown",
                    "adapter_supported": true,
                    "healthy": "unknown",
                    "enabled": false,
                    "selected": Value::Null,
                    "effective": Value::Null,
                    "dispatch_eligible": Value::Null,
                    "last_known_pre_host_eligible": Value::Null,
                    "unavailable": "Configuration record is missing",
                    "configurable": false,
                    "model_editable": false,
                    "catalog": [],
                }));
                continue;
            };

            let record = &row.record;
            let enabled = record["enabled"].as_str() != Some("false");
            let health = provider_health_readiness(record, &now_rfc3339());
            let mut until = String::new();
            let (healthy, health_unavailable, health_allows_dispatch) = match health {
                OperationalReadiness::Ready => ("last_known_ready", String::new(), true),
                OperationalReadiness::Cooldown { reason, wake_at } => {
                    until = wake_at;
                    ("last_known_cooldown", reason, false)
                }
                OperationalReadiness::Unavailable { reason } => {
                    ("last_known_unavailable", reason, false)
                }
            };
            let adapter_supported = crate::agent_cli::runs_turns(seed.id);
            let admission_refusal = agent_cli_refusal(seed.id);
            let last_known_pre_host_eligible = enabled
                && adapter_supported
                && health_allows_dispatch
                && admission_refusal.is_none();
            let unavailable = admission_refusal.or_else(|| {
                (!health_unavailable.is_empty()).then_some(health_unavailable.as_str())
            });
            let mut selected = serde_json::Map::new();
            let mut effective = serde_json::Map::new();
            for tier in ["fast", "normal", "hard"] {
                let key = tier_model_key(tier);
                let automatic = stored_model_is_auto(seed.id, tier, record);
                let value = if automatic {
                    AUTO_MODEL.to_owned()
                } else {
                    record[key].as_str().unwrap_or("").to_owned()
                };
                selected.insert(
                    tier.to_owned(),
                    json!({
                        "value": value,
                        "mode": if automatic { "auto" } else { "pinned" },
                        "retired": codex_model_retired(seed.id, tier, record, &catalog),
                    }),
                );
                effective.insert(
                    tier.to_owned(),
                    // Before the first list of Codex's models, the newest one is not known.
                    if automatic && seed.id == "codex" && known_catalog.is_none() {
                        Value::Null
                    } else {
                        json!(model_from(seed.id, tier, record, &catalog))
                    },
                );
            }
            let model_editable = seed.id == "codex" && !catalog_choices.is_empty();
            providers.push(json!({
                "provider_id": seed.id,
                "display_name": seed.display_name,
                "configured": true,
                "installed": "unknown",
                "authenticated": sign_ins.get(seed.id).map_or("unknown", |answer| answer.word()),
                "adapter_supported": adapter_supported,
                "healthy": healthy,
                "health_basis": "last_known_dispatch_state",
                "status": record["credit_status"],
                "until": until,
                "enabled": enabled,
                "selected": Value::Object(selected),
                "effective": Value::Object(effective),
                // Final dispatch eligibility also depends on a fresh provider-host observation,
                // which this settings projection deliberately does not perform.
                "dispatch_eligible": Value::Null,
                "last_known_pre_host_eligible": last_known_pre_host_eligible,
                "unavailable": unavailable,
                "configurable": true,
                "model_editable": model_editable,
                "catalog": if seed.id == "codex" { json!(catalog_choices.clone()) } else { json!([]) },
                "quota": if seed.id == "agy" { json!(agy_quota.clone().unwrap_or_default()) } else { json!([]) },
                "priority_rank": record["priority_rank"],
                "revision": row.revision.clone(),
            }));
        }

        providers.sort_by_key(|provider| {
            provider["priority_rank"]
                .as_str()
                .and_then(|rank| rank.parse::<u32>().ok())
                .unwrap_or(99)
        });

        providers.push(json!({
            "provider_id": "ollama",
            "display_name": "Ollama",
            "configured": false,
            "installed": "unknown",
            "authenticated": "unknown",
            "adapter_supported": false,
            "healthy": "unknown",
            "enabled": false,
            "selected": Value::Null,
            "effective": Value::Null,
            "dispatch_eligible": Value::Null,
            "last_known_pre_host_eligible": Value::Null,
            "unavailable": "Planned support; LastCorp cannot run Ollama yet",
            "configurable": false,
            "model_editable": false,
            "catalog": [],
            "planned": true,
        }));

        Ok(json!({
            "providers": providers,
            "authentication_fresh": false,
            "installation_provenance_available": false,
        }))
    }

    /// The same view after every program was asked for its sign-in. This can take seconds.
    pub async fn settings_checked(&self) -> Result<Value, LastDbError> {
        let (checked, _) = tokio::join!(self.refresh_zero_token_auth(), codex_catalog());
        checked?;
        let mut view = self.settings_view().await?;
        view["authentication_fresh"] = json!(true);
        Ok(view)
    }

    /// Change only owner intent in one ProviderCredit record at the revision the settings page
    /// read. Runtime counters, health, cooldowns, paths and active model leases are preserved.
    pub async fn update_provider_settings(
        &self,
        provider_id: &str,
        revision: &str,
        enabled: Option<bool>,
        models: &[(&str, &str)],
    ) -> Result<Value, LastDbError> {
        let invalid = |message: String| LastDbError {
            status: 400,
            code: "provider_settings_invalid".into(),
            message,
            index: None,
            reason: None,
        };
        if !DEFAULT_PROVIDERS.iter().any(|seed| seed.id == provider_id) {
            return Err(invalid(format!(
                "{provider_id} is not a configurable AI provider"
            )));
        }
        if enabled.is_none() && models.is_empty() {
            return Err(invalid("Choose at least one setting to change".into()));
        }
        let mut seen = Vec::new();
        for (tier, _) in models {
            if !matches!(*tier, "fast" | "normal" | "hard") {
                return Err(invalid(format!("{tier} is not a model tier")));
            }
            if seen.contains(tier) {
                return Err(invalid(format!("{tier} is named twice")));
            }
            seen.push(*tier);
        }
        if !models.is_empty() && provider_id != "codex" {
            return Err(invalid(format!(
                "LastCorp has no authoritative model catalog for {provider_id}; its saved choices are read-only"
            )));
        }
        let catalog = if models.is_empty() {
            Vec::new()
        } else {
            codex_catalog().await
        };
        if !models.is_empty() && !catalog.iter().any(|model| model.listed) {
            return Err(invalid(
                "The current Codex model catalog is unavailable; saved choices are read-only"
                    .into(),
            ));
        }
        for (_, choice) in models {
            if *choice != AUTO_MODEL
                && !catalog
                    .iter()
                    .any(|model| model.listed && model.slug == *choice)
            {
                return Err(invalid(format!(
                    "{choice} is not in the current Codex model catalog"
                )));
            }
        }

        let Some(current) = self
            .db
            .read_one(SCHEMA_PROVIDER_CREDIT, provider_id, None)
            .await?
        else {
            return Err(LastDbError {
                status: 404,
                code: "provider_not_configured".into(),
                message: format!("{provider_id} has no configuration record"),
                index: None,
                reason: None,
            });
        };
        if current.revision != revision {
            return Err(LastDbError {
                status: 409,
                code: "provider_settings_changed".into(),
                message: "These settings changed elsewhere. Reload before saving.".into(),
                index: None,
                reason: Some("revision".into()),
            });
        }
        let mut record = current.record;
        if let Some(enabled) = enabled {
            record["enabled"] = json!(if enabled { "true" } else { "false" });
            let note = record["remaining_note"].as_str().unwrap_or("");
            record["remaining_note"] = json!(if enabled {
                strip_manual_disabled_tag(note)
            } else {
                stamp_manual_disabled_tag(note, None)
            });
        }
        for (tier, choice) in models {
            let key = tier_model_key(tier);
            record[key] = json!(choice);
            record[format!("{key}_mode")] = json!(if *choice == AUTO_MODEL {
                "auto"
            } else {
                "pinned"
            });
        }
        self.db
            .write_list(vec![mutation::replace(
                SCHEMA_PROVIDER_CREDIT,
                mutation::key(provider_id),
                mutation::object(record)?,
                revision,
            )])
            .await
            .map_err(|error| {
                if error.is_conflict() {
                    LastDbError {
                        status: 409,
                        code: "provider_settings_changed".into(),
                        message: "These settings changed elsewhere. Reload before saving.".into(),
                        index: error.index,
                        reason: error.reason,
                    }
                } else {
                    error
                }
            })?;
        self.invalidate_lights();
        self.settings_view().await
    }

    /// Reorder every operational provider in one conditional write. A single stale revision
    /// rejects the whole request, so the owner never gets a partial order.
    pub async fn update_provider_order(
        &self,
        requested: &[(&str, &str)],
    ) -> Result<Value, LastDbError> {
        let invalid = |message: String| LastDbError {
            status: 400,
            code: "provider_order_invalid".into(),
            message,
            index: None,
            reason: None,
        };
        if requested.len() != DEFAULT_PROVIDERS.len() {
            return Err(invalid(
                "Name every configurable provider exactly once".into(),
            ));
        }
        for seed in DEFAULT_PROVIDERS {
            if requested.iter().filter(|(id, _)| *id == seed.id).count() != 1 {
                return Err(invalid(format!("Name {} exactly once", seed.id)));
            }
        }
        if let Some((id, _)) = requested
            .iter()
            .find(|(id, _)| !DEFAULT_PROVIDERS.iter().any(|seed| seed.id == *id))
        {
            return Err(invalid(format!("{id} is not an orderable provider")));
        }

        let keys: Vec<_> = requested
            .iter()
            .map(|(id, _)| (SCHEMA_PROVIDER_CREDIT, *id, None))
            .collect();
        let current = self.db.read_keys(&keys).await?;
        let mut writes = Vec::with_capacity(requested.len());
        for (place, ((id, revision), row)) in requested.iter().zip(current).enumerate() {
            let Some(row) = row else {
                return Err(invalid(format!("{id} has no configuration record")));
            };
            if row.revision != *revision {
                return Err(LastDbError {
                    status: 409,
                    code: "provider_order_changed".into(),
                    message: "The provider order changed elsewhere. Reload before saving.".into(),
                    index: None,
                    reason: Some("revision".into()),
                });
            }
            let mut record = row.record;
            record["priority_rank"] = json!((place + 1).to_string());
            writes.push(mutation::replace(
                SCHEMA_PROVIDER_CREDIT,
                mutation::key(id),
                mutation::object(record)?,
                revision,
            ));
        }
        self.db.write_list(writes).await.map_err(|error| {
            if error.is_conflict() {
                LastDbError {
                    status: 409,
                    code: "provider_order_changed".into(),
                    message: "The provider order changed elsewhere. Reload before saving.".into(),
                    index: error.index,
                    reason: error.reason,
                }
            } else {
                error
            }
        })?;
        self.invalidate_lights();
        self.settings_view().await
    }

    pub async fn bootstrap(&self) -> Result<(), LastDbError> {
        let now = now_rfc3339();
        for p in DEFAULT_PROVIDERS {
            let bin_path = resolve_binary_path(p.id).unwrap_or_default();
            let has_bin = !bin_path.is_empty();
            self.db
                .upsert_with(SCHEMA_PROVIDER_CREDIT, p.id, None, |existing| {
                    if let Some(cur) = existing {
                        let mut rec = cur.record.clone();
                        if has_bin {
                            rec["binary_path"] = json!(bin_path);
                        }
                        if p.id == "agy" && should_auto_enable_agy(&rec, has_bin) {
                            rec["enabled"] = json!("true");
                        }
                        return rec;
                    }
                    provider_seed_record(p, &bin_path, &now)
                })
                .await?;
        }

        // Zero-token auth verification pass on startup (preserves existing has_credits / active cooldowns).
        self.refresh_zero_token_auth().await?;
        Ok(())
    }

    /// Operational sessions do not bootstrap the legacy company. Seed only the
    /// providers that have no record, preserving every existing user choice unchanged.
    async fn ensure_operational_providers(&self) -> Result<(), LastDbError> {
        let found = self.configured_rows().await?;
        if found.len() != DEFAULT_PROVIDERS.len() {
            return Ok(());
        }
        for (seed, record) in DEFAULT_PROVIDERS.iter().zip(found) {
            if record.is_some() {
                continue;
            }
            let binary_path = resolve_binary_path(seed.id).unwrap_or_default();
            let record = provider_seed_record(seed, &binary_path, &now_rfc3339());
            match self
                .db
                .write_list(vec![mutation::create(
                    SCHEMA_PROVIDER_CREDIT,
                    mutation::key(seed.id),
                    mutation::object(record)?,
                )])
                .await
            {
                Ok(_) => self.invalidate_lights(),
                // Another session won the conditional create. Never replace its model,
                // enabled flag, or health state with defaults.
                Err(error) if error.is_conflict() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    async fn refresh_zero_token_auth_inner(
        &self,
        stop_after_first_ready: bool,
    ) -> Result<HashMap<String, SignIn>, LastDbError> {
        let rows = self.list_providers().await?;
        let now = now_rfc3339();
        let mut answers = HashMap::new();
        // A check of every provider asks them side by side; the page waits for this.
        let mut checks = tokio::task::JoinSet::new();
        let mut checked = HashMap::new();
        let mut current = HashMap::new();
        if !stop_after_first_ready {
            for row in &rows {
                if let Some(id) = row["provider_id"].as_str().map(str::to_string) {
                    checks.spawn(async move {
                        let answer = check_provider_auth_zero_token(&id).await;
                        (id, answer)
                    });
                }
            }
            while let Some(done) = checks.join_next().await {
                if let Ok((id, answer)) = done {
                    checked.insert(id, answer);
                }
            }
            // Sign-in checks may have taken seconds. Compare their results with
            // one fresh batch, leaving the write path to recheck any changed row.
            let keys: Vec<_> = rows
                .iter()
                .filter_map(|row| row["provider_id"].as_str())
                .map(|id| (SCHEMA_PROVIDER_CREDIT, id, None))
                .collect();
            for record in self.db.read_keys(&keys).await?.into_iter().flatten() {
                current.insert(record.key.hash.clone(), record.record);
            }
        }

        for row in rows {
            let pid = row
                .get("provider_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if pid.is_empty() {
                continue;
            }
            let (bin_path, sign_in, auth_note, quota) = match checked.remove(&pid) {
                Some(answer) => answer,
                None => check_provider_auth_zero_token(&pid).await,
            };
            answers.insert(pid.clone(), sign_in);
            if sign_in == SignIn::Unknown {
                // Keep the last known state. A turn that then starts without a sign-in fails
                // with the program's own answer, and that is what gets recorded.
                eprintln!("lastcorp: router: {auth_note}; its last known state stays");
                continue;
            }
            self.remember_sign_in(&pid, sign_in);
            let auth_ok = sign_in == SignIn::Yes;
            let has_bin = !bin_path.is_empty();

            let observed = |existing: Option<&Value>| {
                let mut rec = existing.cloned().unwrap_or_else(|| json!({}));
                let cur_status = rec["credit_status"]
                    .as_str()
                    .unwrap_or("auth_ready")
                    .to_string();
                let cooldown = rec["cooldown_until"].as_str().unwrap_or("");
                let cooldown_expired =
                    parse_rfc3339_secs(cooldown).is_some() && cooldown <= now.as_str();
                let manual_disabled = is_manually_disabled(&rec);
                let preserved_note = |msg: &str| {
                    if manual_disabled {
                        stamp_manual_disabled_tag("", Some(msg))
                    } else {
                        msg.to_string()
                    }
                };
                rec["binary_path"] = json!(bin_path);
                if !has_bin {
                    rec["credit_status"] = json!("missing_binary");
                    rec["remaining_note"] = json!(preserved_note("Binary not found"));
                } else if !auth_ok {
                    rec["credit_status"] = json!("auth_error");
                    rec["last_error"] = json!(auth_note);
                    rec["remaining_note"] = json!(preserved_note(&auth_note));
                } else if (has_health_backoff(&cur_status) && cooldown_expired)
                    || cur_status == "missing_binary"
                    || cur_status == "auth_error"
                {
                    rec["credit_status"] = json!("auth_ready");
                    rec["last_error"] = json!("");
                    rec["remaining_note"] = json!(preserved_note(&auth_note));
                }
                // Signing back in does not end an outstanding provider cooldown.
                if has_bin && auth_ok && cooldown_expired {
                    rec["cooldown_until"] = json!("");
                }
                if let (true, true, Some(quota)) = (has_bin, auth_ok, &quota) {
                    apply_agy_quota(&mut rec, quota, &now);
                }
                if pid == "agy" && should_auto_enable_agy(&rec, has_bin && auth_ok) {
                    rec["enabled"] = json!("true");
                }
                rec
            };
            // Write only a change. A rewrite of the same record gives it a new revision, and
            // the settings page then cannot save what the owner chose.
            let stored = if stop_after_first_ready {
                // Admission checks a single candidate at a time in owner order.
                self.db
                    .read_one(SCHEMA_PROVIDER_CREDIT, &pid, None)
                    .await?
                    .map(|row| row.record)
            } else {
                current.remove(&pid)
            };
            let Some(mut refreshed) = stored else {
                // The provider disappeared during its check.
                continue;
            };
            if observed(Some(&refreshed)) != refreshed {
                refreshed = self
                    .db
                    .upsert_with(SCHEMA_PROVIDER_CREDIT, &pid, None, |existing| {
                        observed(existing.map(|row| &row.record))
                    })
                    .await?
                    .0
                    .record;
                self.invalidate_lights();
            }
            if stop_after_first_ready
                && agent_cli_refusal(&pid).is_none()
                && matches!(
                    provider_readiness(&refreshed, &now),
                    OperationalReadiness::Ready
                )
            {
                return Ok(answers);
            }
        }
        Ok(answers)
    }

    pub async fn refresh_zero_token_auth(&self) -> Result<(), LastDbError> {
        self.refresh_zero_token_auth_inner(false).await.map(|_| ())
    }

    fn remember_sign_in(&self, provider_id: &str, sign_in: SignIn) {
        self.sign_ins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.to_string(), sign_in);
    }

    /// Put one provider first, whatever else changes its record at the same time.
    pub async fn use_first(&self, provider_id: &str) -> Result<Value, LastDbError> {
        let first = [provider_id.to_string()];
        let mut tries = 0;
        loop {
            match self.set_order(&first).await {
                Ok(_) => return self.settings_view().await,
                // A turn that ends writes its provider's counters. Read again and repeat.
                Err(error) if error.code == "provider_order_changed" && tries < 4 => tries += 1,
                Err(error) => return Err(error),
            }
        }
    }

    /// Start the owner's sign-in to a provider, or read how it goes.
    pub async fn sign_in(&self, action: &str, provider_id: &str) -> Result<Value, LastDbError> {
        let refuse = |status, code: &str, message: String| LastDbError {
            status,
            code: code.into(),
            message,
            index: None,
            reason: None,
        };
        if !DEFAULT_PROVIDERS.iter().any(|seed| seed.id == provider_id) {
            return Err(refuse(
                404,
                "provider_not_configured",
                format!("{provider_id} is not an AI provider that LastCorp knows"),
            ));
        }
        let answer = crate::provider_host::sign_in(action, provider_id)
            .await
            .map_err(|why| refuse(503, "provider_sign_in_unavailable", why))?;
        if action == "start" || answer["open"].as_bool() != Some(true) {
            forget_sign_in_answers().await;
        }
        match answer["sign_in"].as_str() {
            Some("yes") => self.remember_sign_in(provider_id, SignIn::Yes),
            Some("no") => self.remember_sign_in(provider_id, SignIn::No),
            _ => {}
        }
        Ok(answer)
    }

    pub async fn sync_from_db(&self) -> Result<Vec<Value>, LastDbError> {
        let now = now_rfc3339();
        let agy_installed = command_exists("agy");
        let records = self.db.read_all_in_schema(SCHEMA_PROVIDER_CREDIT).await?;
        let mut out: Vec<Value> = Vec::with_capacity(records.len());
        for r in records {
            let mut obj = r.record;
            let mut revision = r.revision;
            // Surface live cooldown expiry cleanly on read as well.
            let cd = obj
                .get("cooldown_until")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let status = obj
                .get("credit_status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !cd.is_empty()
                && parse_rfc3339_secs(&cd).is_some()
                && cd.as_str() <= now.as_str()
                && (has_health_backoff(&status)
                    || matches!(status.as_str(), "auth_ready" | "has_credits"))
            {
                if has_health_backoff(&status) {
                    obj["credit_status"] = json!("auth_ready");
                    obj["remaining_note"] = json!(preserve_manual_disabled_tag(
                        &obj,
                        "Cooldown elapsed · ready to retry"
                    ));
                }
                obj["cooldown_until"] = json!("");
            }
            if should_auto_enable_agy(&obj, agy_installed) {
                if let Ok((healed, _)) = self
                    .db
                    .upsert_with(SCHEMA_PROVIDER_CREDIT, "agy", None, |existing| {
                        let mut rec = existing
                            .map(|e| e.record.clone())
                            .unwrap_or_else(|| obj.clone());
                        if should_auto_enable_agy(&rec, agy_installed) {
                            rec["enabled"] = json!("true");
                        }
                        rec
                    })
                    .await
                {
                    self.invalidate_lights();
                    revision = healed.revision;
                    obj["enabled"] = healed
                        .record
                        .get("enabled")
                        .cloned()
                        .unwrap_or_else(|| json!("true"));
                } else {
                    obj["enabled"] = json!("true");
                }
            }
            obj["revision"] = json!(revision);
            out.push(obj);
        }

        out.sort_by(|a, b| {
            let ra = a
                .get("priority_rank")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(99);
            let rb = b
                .get("priority_rank")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(99);
            ra.cmp(&rb)
        });
        Ok(with_provider_fallback_readiness(&out))
    }

    pub async fn list_providers(&self) -> Result<Vec<Value>, LastDbError> {
        self.sync_from_db().await
    }

    /// Put these providers first, in this order. The others keep their order after them.
    /// Returns the whole new order.
    pub async fn set_order(&self, first: &[String]) -> Result<Vec<String>, LastDbError> {
        let refuse = |message: String| LastDbError {
            status: 400,
            code: "provider_order_invalid".into(),
            message,
            index: None,
            reason: None,
        };
        let mut order: Vec<String> = Vec::new();
        for id in first {
            if !DEFAULT_PROVIDERS.iter().any(|seed| seed.id == id) {
                let known: Vec<&str> = DEFAULT_PROVIDERS.iter().map(|seed| seed.id).collect();
                return Err(refuse(format!(
                    "`{id}` is not an AI program that LastCorp knows; use {}",
                    known.join(", ")
                )));
            }
            if order.contains(id) {
                return Err(refuse(format!("`{id}` is named twice")));
            }
            order.push(id.clone());
        }
        self.ensure_operational_providers().await?;
        for provider in self.list_providers().await? {
            let id = provider["provider_id"].as_str().unwrap_or("").to_string();
            if !id.is_empty() && !order.contains(&id) {
                order.push(id);
            }
        }
        let keys: Vec<_> = order
            .iter()
            .map(|id| (SCHEMA_PROVIDER_CREDIT, id.as_str(), None))
            .collect();
        let records = self.db.read_keys(&keys).await?;
        let mut writes = Vec::with_capacity(order.len());
        for (place, (id, record)) in order.iter().zip(records).enumerate() {
            let Some(record) = record else {
                return Err(LastDbError {
                    status: 409,
                    code: "provider_order_changed".into(),
                    message: format!("{id} disappeared while its order was changing"),
                    index: None,
                    reason: Some("absent".into()),
                });
            };
            let mut value = record.record;
            value["priority_rank"] = json!((place + 1).to_string());
            writes.push(mutation::replace(
                SCHEMA_PROVIDER_CREDIT,
                mutation::key(id),
                mutation::object(value)?,
                &record.revision,
            ));
        }
        self.db.write_list(writes).await.map_err(|error| {
            if error.is_conflict() {
                LastDbError {
                    status: 409,
                    code: "provider_order_changed".into(),
                    message: "The provider order changed concurrently; run the command again"
                        .into(),
                    index: error.index,
                    reason: error.reason,
                }
            } else {
                error
            }
        })?;
        self.invalidate_lights();
        Ok(order)
    }

    /// Status reports every provider, including those after the first ready one.
    /// Use the same refreshed rows for the list and the admission decision.
    pub async fn status(&self) -> Result<(Vec<Value>, OperationalReadiness), LastDbError> {
        self.ensure_operational_providers().await?;
        self.refresh_zero_token_auth().await?;
        let mut providers = self.list_providers().await?;
        let (_, readiness) = Self::admission_for(&providers, Duration::ZERO).await;
        // Effective models and automatic selection are display fields only.
        for p in providers.iter_mut() {
            let id = p
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            for tier in ["fast", "normal", "hard"] {
                let key = tier_model_key(tier);
                let automatic = stored_model_is_auto(&id, tier, p);
                let model = effective_model(&id, tier, p).await;
                p[format!("{}_effective", key)] = json!(model);
                p[format!("{}_auto", key)] = json!(automatic);
            }
        }
        Ok((providers, readiness))
    }

    /// Live 1-word canary probe for a single provider (`codex`, `claude`, `agy`, `grok`).
    pub async fn probe_provider(&self, provider_id: &str) -> Result<Value, LastDbError> {
        let Some(cur) = self
            .db
            .read_one(SCHEMA_PROVIDER_CREDIT, provider_id, None)
            .await?
        else {
            return Err(LastDbError {
                status: 404,
                code: "not_found".to_string(),
                message: format!("provider '{}' not registered", provider_id),
                index: None,
                reason: None,
            });
        };

        let now_before = now_rfc3339();
        let probe_tier = if has_active_provider_fence(&cur.record, &now_before) {
            "normal"
        } else {
            "fast"
        };
        let probe_model = effective_model(provider_id, probe_tier, &cur.record).await;
        let prompt = "Reply with the exact single word READY and nothing else.";

        let t0 = Instant::now();
        let exec_res = invoke_provider_cli(provider_id, &probe_model, prompt, 35_000).await;
        let elapsed_ms = t0.elapsed().as_millis() as u64;

        let updated = match exec_res {
            Ok(reply) => {
                self.record_provider_success(
                    provider_id,
                    elapsed_ms,
                    &format!(
                        "Live credit probe OK via `{}` ({}ms)",
                        probe_model, elapsed_ms
                    ),
                    Some(&cur.revision),
                )
                .await?;
                self.write_route_log(
                    "ROUTER_PROBE",
                    probe_tier,
                    provider_id,
                    &probe_model,
                    "ok",
                    elapsed_ms,
                    &[json!({
                        "provider": provider_id,
                        "model": probe_model,
                        "outcome": "ok",
                        "latency_ms": elapsed_ms,
                    })],
                    prompt,
                    &reply,
                )
                .await?;
                self.db
                    .read_one(SCHEMA_PROVIDER_CREDIT, provider_id, None)
                    .await?
                    .map(|r| r.record)
                    .unwrap_or_default()
            }
            Err(fail) => {
                let (err_summary, _) = self
                    .record_provider_failure(provider_id, elapsed_ms, &fail)
                    .await?;
                self.write_route_log(
                    "ROUTER_PROBE",
                    probe_tier,
                    provider_id,
                    &probe_model,
                    "probe_failed",
                    elapsed_ms,
                    &[json!({
                        "provider": provider_id,
                        "model": probe_model,
                        "outcome": failure_kind_tag(&fail),
                        "reason": err_summary,
                        "latency_ms": elapsed_ms,
                    })],
                    prompt,
                    &err_summary,
                )
                .await?;
                self.db
                    .read_one(SCHEMA_PROVIDER_CREDIT, provider_id, None)
                    .await?
                    .map(|r| r.record)
                    .unwrap_or_default()
            }
        };

        Ok(updated)
    }

    /// Probe all enabled providers concurrently so the user sees live credit availability across all subscriptions at once.
    pub async fn probe_all(&self) -> Result<Vec<Value>, LastDbError> {
        let providers = self.list_providers().await?;
        let ids: Vec<String> = providers
            .into_iter()
            .filter(|p| p.get("enabled").and_then(|v| v.as_str()) != Some("false"))
            .filter_map(|p| {
                p.get("provider_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .collect();

        let mut handles = Vec::new();
        for id in ids {
            let r = self.clone();
            handles.push(tokio::spawn(async move { r.probe_provider(&id).await }));
        }
        for h in handles {
            let _ = h.await;
        }
        self.list_providers().await
    }

    /// The provider that takes the next acting turn: the first one in the owner's order
    /// that is enabled, signed in and healthy. A turn that has started never moves to
    /// another provider; this choice is made only before a start.
    async fn operational_provider_admission(
        &self,
        patience: Duration,
    ) -> Result<(Option<Value>, OperationalReadiness), LastDbError> {
        self.ensure_operational_providers().await?;
        // A stored ready state is not authentication. Reconfirm every program's
        // zero-token sign-in before deterministic selection, so a program that says it is
        // signed out never starts an acting turn. No answer keeps the last known state.
        // Admission needs only the first ready provider in the owner's order. Do not
        // launch every provider's sign-in command for every simultaneous employee wake.
        self.refresh_zero_token_auth_inner(true).await?;
        let providers = self.list_providers().await?;
        let (provider, readiness) = Self::admission_for(&providers, patience).await;
        Ok((provider.cloned(), readiness))
    }

    async fn admission_for(
        providers: &[Value],
        patience: Duration,
    ) -> (Option<&Value>, OperationalReadiness) {
        let (provider, mut readiness) = Self::first_ready_provider(providers);
        if matches!(&readiness, OperationalReadiness::Ready) {
            readiness = match host_readiness(patience).await {
                Ok(host)
                    if host["matching_binary"].as_bool() == Some(true)
                        && host["accepting"].as_bool() == Some(true) =>
                {
                    OperationalReadiness::Ready
                }
                Ok(host) => OperationalReadiness::Cooldown {
                    wake_at: format_rfc3339_secs(now_epoch_secs() + 30),
                    reason: format!(
                        "The native provider host takes no turns right now: {}",
                        crate::provider_host::refusal_reason(&host)
                    ),
                },
                Err(why) if crate::provider_host::configured() => OperationalReadiness::Cooldown {
                    wake_at: format_rfc3339_secs(now_epoch_secs() + 30),
                    reason: format!(
                        "The configured native provider host is temporarily unavailable ({})",
                        truncate_clean(&why, 200)
                    ),
                },
                Err(_) => OperationalReadiness::Unavailable {
                    reason: "Install the native provider host before running an acting agent"
                        .into(),
                },
            };
        }
        (provider, readiness)
    }

    /// Without a ready provider, the answer is the soonest cooldown, else why the first
    /// provider in the order cannot be used.
    fn first_ready_provider(providers: &[Value]) -> (Option<&Value>, OperationalReadiness) {
        let now = now_rfc3339();
        let mut waits: Option<OperationalReadiness> = None;
        let mut refused: Option<OperationalReadiness> = None;
        for provider in providers {
            let id = provider["provider_id"].as_str().unwrap_or("");
            if !crate::agent_cli::runs_turns(id) {
                continue;
            }
            let readiness = match agent_cli_refusal(id) {
                Some(why) if provider["enabled"].as_str() != Some("false") => {
                    OperationalReadiness::Unavailable { reason: why.into() }
                }
                _ => provider_readiness(provider, &now),
            };
            match readiness {
                OperationalReadiness::Ready => {
                    return (Some(provider), OperationalReadiness::Ready)
                }
                OperationalReadiness::Cooldown { wake_at, reason } => {
                    let sooner = match &waits {
                        Some(OperationalReadiness::Cooldown { wake_at: known, .. }) => {
                            wake_at < *known
                        }
                        _ => true,
                    };
                    if sooner {
                        waits = Some(OperationalReadiness::Cooldown { wake_at, reason });
                    }
                }
                OperationalReadiness::Unavailable { reason } => {
                    let name = provider["display_name"].as_str().unwrap_or(id);
                    refused.get_or_insert(OperationalReadiness::Unavailable {
                        reason: format!("{}: {reason}", truncate_clean(name, 80)),
                    });
                }
            }
        }
        (
            None,
            waits
                .or(refused)
                .unwrap_or(OperationalReadiness::Unavailable {
                    reason: "No AI program is set up to run an acting agent".into(),
                }),
        )
    }

    /// Run one role-scoped management or worker shell/file turn. A started turn is
    /// never replayed on another provider and its workspace is never reset on failure.
    /// The runtime owns logical checkpoints and interprets cancellation as stop or yield.
    pub async fn dispatch_operational(
        &self,
        caller_agent: &str,
        execution_role: AgentRole,
        prompt: &str,
        cwd: &str,
        extra_env: &[(String, String)],
        cancel: tokio::sync::watch::Receiver<bool>,
        timeout_ms: u64,
        tier: &str,
        report: Option<crate::live::Report>,
    ) -> Result<RouteResult, LastDbError> {
        let (provider, readiness) = self
            .operational_provider_admission(HOST_PATIENCE)
            .await
            .map_err(|error| {
                OperationalReadiness::Unavailable {
                    reason: format!(
                        "Provider admission could not be confirmed ({}): {}",
                        truncate_clean(&error.code, 80),
                        truncate_clean(&error.message, 512)
                    ),
                }
                .refusal()
            })?;
        if !matches!(&readiness, OperationalReadiness::Ready) {
            return Err(readiness.refusal());
        }
        let provider = provider.ok_or_else(|| {
            OperationalReadiness::Unavailable {
                reason: "The operational provider is no longer configured".into(),
            }
            .refusal()
        })?;
        let provider_id = provider["provider_id"]
            .as_str()
            .unwrap_or("codex")
            .to_string();
        let provider_id = provider_id.as_str();
        let model = effective_model(provider_id, tier, &provider).await;
        // This is the first point at which both identities are authoritative. Keep them visible
        // only while this exact provider call is active; configured defaults and completed logs
        // cannot truthfully answer what is running now.
        let current_model = self.models.activate(caller_agent, provider_id, &model);
        let started = Instant::now();
        let result = invoke_operational(
            provider_id,
            execution_role,
            &model,
            prompt,
            cwd,
            extra_env,
            cancel,
            timeout_ms,
            report,
        )
        .await;
        drop(current_model);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let (outcome, reply, failure) = match result {
            Ok(OperationalReply::Completed(reply)) => ("ok", reply, None),
            Ok(OperationalReply::Cancelled) => ("cancelled", String::new(), None),
            Err(OperationalFailure::Provider(failure)) => ("failed", String::new(), Some(failure)),
            Err(OperationalFailure::Runtime { code, message }) => {
                // Runtime deadlines and process ownership failures say nothing about
                // the provider's health. Keep them out of availability samples and
                // preserve the distinct code so the owner can reconcile safely.
                self.log_router_ledger(
                    "OPERATIONAL_RUNTIME_FAILED",
                    caller_agent,
                    "warn",
                    &message,
                    json!({ "model": model, "latency_ms": elapsed_ms, "code": code }),
                )
                .await;
                return Err(LastDbError {
                    status: if code == "operational_turn_timeout" {
                        504
                    } else {
                        502
                    },
                    code: code.into(),
                    message,
                    index: None,
                    reason: Some("progress_preserved_no_replay".into()),
                });
            }
        };
        if outcome == "cancelled" {
            // A deliberate yield/stop is neutral for provider availability. Existing
            // Router SLOs treat non-ok route samples as failures, so retain this event
            // in the ledger instead of poisoning the provider's health samples.
            self.log_router_ledger(
                "OPERATIONAL_TURN_CANCELLED",
                caller_agent,
                "info",
                "Operational turn stopped by its owning runtime",
                json!({ "model": model, "latency_ms": elapsed_ms }),
            )
            .await;
            return Ok(RouteResult {
                route_id: String::new(),
                selected_provider: provider_id.into(),
                selected_model: model,
                outcome: "cancelled".into(),
                reply,
                latency_ms: elapsed_ms,
                failover_occurred: false,
                attempts: Vec::new(),
            });
        }
        let attempts = vec![json!({
            "provider": provider_id,
            "model": model,
            "outcome": outcome,
            "failure_kind": failure.as_ref().map(failure_kind_tag),
            "latency_ms": elapsed_ms,
        })];
        // Operational tool output may contain private context. Route telemetry records
        // the actual outcome, not the prompt, environment, or shell transcript.
        let route_id = self
            .write_route_log(
                caller_agent,
                "normal",
                provider_id,
                &model,
                outcome,
                elapsed_ms,
                &attempts,
                "Operational agent turn (context omitted)",
                outcome,
            )
            .await
            .unwrap_or_default();
        if let Some(failure) = failure {
            let (summary, readiness) = match self
                .record_provider_failure(provider_id, elapsed_ms, &failure)
                .await
            {
                Ok(observation) => observation,
                Err(error) => (
                    "Operational provider failed; progress was preserved".into(),
                    OperationalReadiness::Unavailable {
                        reason: format!(
                            "Provider failure health could not be recorded ({}); confirm availability before resuming",
                            truncate_clean(&error.code, 80)
                        ),
                    },
                ),
            };
            return Err(LastDbError {
                status: 502,
                code: "operational_provider_failed".into(),
                message: summary,
                index: None,
                // This is postlaunch health evidence, not the prelaunch code
                // that authorizes a refund. Keep the exact failure observation
                // even if an unrelated success clears global health meanwhile.
                reason: serde_json::to_string(&readiness).ok(),
            });
        }
        if outcome == "ok" {
            let _ = self
                .record_provider_success(
                    provider_id,
                    elapsed_ms,
                    "Operational turn completed",
                    None,
                )
                .await;
        }
        Ok(RouteResult {
            route_id,
            selected_provider: provider_id.into(),
            selected_model: model,
            outcome: outcome.into(),
            reply,
            latency_ms: elapsed_ms,
            failover_occurred: false,
            attempts,
        })
    }

    async fn record_provider_success(
        &self,
        provider_id: &str,
        latency_ms: u64,
        note: &str,
        probe_heal_revision: Option<&str>,
    ) -> Result<(), LastDbError> {
        let now = now_rfc3339();
        self.db
            .upsert_with(SCHEMA_PROVIDER_CREDIT, provider_id, None, |existing| {
                let mut rec = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({}));
                let total = parse_u64_field(&rec, "total_calls") + 1;
                let succ = parse_u64_field(&rec, "success_calls") + 1;
                let active_fence = has_active_provider_fence(&rec, &now);
                let allow_clear_fence = probe_heal_revision.is_some_and(|expected_rev| {
                    existing.is_none_or(|e| e.revision == expected_rev)
                        && !matches!(
                            rec["credit_status"].as_str().unwrap_or(""),
                            "disabled" | "missing_binary"
                        )
                });
                if !active_fence || allow_clear_fence {
                    rec["credit_status"] = json!("has_credits");
                    rec["cooldown_until"] = json!("");
                    rec["last_error"] = json!("");
                    if provider_id == "agy" && !is_manually_disabled(&rec) {
                        rec["enabled"] = json!("true");
                    }
                    rec["remaining_note"] = json!(preserve_manual_disabled_tag(&rec, note));
                    rec["last_checked_at"] = json!(now);
                }
                rec["total_calls"] = json!(total.to_string());
                rec["success_calls"] = json!(succ.to_string());
                rec["last_latency_ms"] = json!(latency_ms.to_string());
                rec
            })
            .await?;
        self.invalidate_lights();
        Ok(())
    }

    async fn record_provider_failure(
        &self,
        provider_id: &str,
        latency_ms: u64,
        fail: &CallFailureKind,
    ) -> Result<(String, OperationalReadiness), LastDbError> {
        let now = now_rfc3339();
        let now_s = now_epoch_secs();
        // Antigravity says when its limit resets. Without that, try again in six hours.
        let quota = if provider_id == "agy" && matches!(fail, CallFailureKind::Exhausted(_)) {
            check_provider_auth_zero_token(provider_id).await.3
        } else {
            None
        };
        let (new_status, cooldown, summary) = match fail {
            CallFailureKind::Exhausted(msg) => (
                "exhausted",
                format_rfc3339_secs(now_s + 6 * 3600),
                format!("Credits/quota exhausted: {}", msg),
            ),
            CallFailureKind::RateLimited(msg) => (
                "rate_limited",
                format_rfc3339_secs(now_s + 15 * 60),
                format!("Rate-limited / at capacity (15m cooldown): {}", msg),
            ),
            CallFailureKind::AuthError(msg) => {
                ("auth_error", String::new(), format!("Auth error: {}", msg))
            }
            CallFailureKind::Transient(msg) => (
                "transient_errors",
                format_rfc3339_secs(now_s + 5 * 60),
                format!("Transient CLI failure (5m cooldown): {}", msg),
            ),
        };

        let (stored, _) = self
            .db
            .upsert_with(SCHEMA_PROVIDER_CREDIT, provider_id, None, |existing| {
                let mut rec = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({}));
                let total = parse_u64_field(&rec, "total_calls") + 1;
                let fails = parse_u64_field(&rec, "failover_count") + 1;
                let status = rec["credit_status"].as_str().unwrap_or("");
                let previous_cooldown = rec["cooldown_until"].as_str().unwrap_or("");
                let previous_cooldown_valid_future = parse_rfc3339_secs(previous_cooldown)
                    .is_some()
                    && previous_cooldown > now.as_str();
                let unexpired_previous_backoff = has_health_backoff(status)
                    && (previous_cooldown.is_empty()
                        || parse_rfc3339_secs(previous_cooldown).is_none()
                        || previous_cooldown > now.as_str());
                // A concurrent failure must not erase manual/binary fences or downgrade
                // a stronger authentication or unexpired quota/rate-limit fence.
                let preserve_fence = matches!(status, "disabled" | "missing_binary")
                    || match fail {
                        CallFailureKind::Transient(_) => {
                            status == "auth_error"
                                || (unexpired_previous_backoff
                                    && matches!(status, "exhausted" | "rate_limited"))
                        }
                        CallFailureKind::RateLimited(_) => {
                            status == "auth_error"
                                || (unexpired_previous_backoff && status == "exhausted")
                        }
                        CallFailureKind::Exhausted(_) | CallFailureKind::AuthError(_) => false,
                    };
                if !preserve_fence {
                    let mut next_cooldown = quota
                        .as_deref()
                        .and_then(|q| agy_spent_limit(&rec, q, &now))
                        .map(|spent| spent.resets_at.clone())
                        .unwrap_or_else(|| cooldown.clone());
                    if previous_cooldown_valid_future
                        && (next_cooldown.is_empty() || previous_cooldown > next_cooldown.as_str())
                    {
                        next_cooldown = previous_cooldown.to_string();
                    }
                    rec["credit_status"] = json!(new_status);
                    rec["cooldown_until"] = json!(next_cooldown);
                    rec["last_error"] = json!(summary);
                    rec["remaining_note"] = json!(preserve_manual_disabled_tag(&rec, &summary));
                    rec["last_checked_at"] = json!(now);
                }
                rec["total_calls"] = json!(total.to_string());
                rec["failover_count"] = json!(fails.to_string());
                rec["last_latency_ms"] = json!(latency_ms.to_string());
                rec
            })
            .await?;
        self.invalidate_lights();

        // Use the winning conditional write's returned record, not a fresh
        // read: concurrent calls or an explicit probe may update the record meanwhile.
        let readiness = provider_readiness(&stored.record, &now);
        Ok((summary, readiness))
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_route_log(
        &self,
        caller_agent: &str,
        tier: &str,
        selected_provider: &str,
        selected_model: &str,
        outcome: &str,
        latency_ms: u64,
        attempts: &[Value],
        prompt: &str,
        reply: &str,
    ) -> Result<String, LastDbError> {
        let epoch_ms = now_epoch_ms();
        let short = Uuid::new_v4().to_string()[..8].to_string();
        let route_id = format!("rt-{}-{}", epoch_ms, short);
        let range_key = inv_ts_range_key(epoch_ms, &short);
        let now = now_rfc3339();

        let rec = json!({
            "route_id": route_id,
            "caller_agent": caller_agent,
            "tier": tier,
            "selected_provider": selected_provider,
            "selected_model": selected_model,
            "outcome": outcome,
            "latency_ms": latency_ms.to_string(),
            "attempts_json": serde_json::to_string(attempts).unwrap_or_else(|_| "[]".to_string()),
            "prompt_preview": truncate_clean(prompt, 140),
            "reply_preview": truncate_clean(reply, 180),
            "created_at": now,
        });

        self.db
            .create_record(SCHEMA_ROUTE_LOG, "ROUTES", Some(&range_key), rec)
            .await?;
        Ok(route_id)
    }

    async fn log_router_ledger(
        &self,
        action_type: &str,
        target_id: &str,
        verdict: &str,
        summary: &str,
        payload: Value,
    ) {
        let epoch_ms = now_epoch_ms();
        let short = Uuid::new_v4().to_string()[..8].to_string();
        let entry_id = format!("{}-{}", epoch_ms, short);
        let range_key = inv_ts_range_key(epoch_ms, &format!("COO#{}", short));
        let now = now_rfc3339();

        let record = json!({
            "entry_id": entry_id,
            "actor_id": "COO",
            "action_type": action_type,
            "target_id": target_id,
            "verdict": verdict,
            "summary": summary,
            "payload_json": serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string()),
            "created_at": now,
        });
        let _ = self
            .db
            .create_record(SCHEMA_ACTION_LEDGER, "GLOBAL", Some(&range_key), record)
            .await;
    }
}

fn parse_u64_field(rec: &Value, key: &str) -> u64 {
    rec.get(key)
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

fn failure_kind_tag(f: &CallFailureKind) -> &'static str {
    match f {
        CallFailureKind::Exhausted(_) => "exhausted",
        CallFailureKind::RateLimited(_) => "rate_limited",
        CallFailureKind::AuthError(_) => "auth_error",
        CallFailureKind::Transient(_) => "transient_error",
    }
}

pub(crate) fn standard_path_env() -> String {
    let home = crate::config_env::home_dir();
    let cur = env::var("PATH").unwrap_or_default();
    format!(
        "{}/.cargo/bin:{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home, home, cur
    )
}

pub(crate) fn resolve_binary_path(provider_id: &str) -> Option<String> {
    let home = crate::config_env::home_dir();
    let mut candidates: Vec<String> = match provider_id {
        "codex" => vec![
            "/opt/homebrew/bin/codex".to_string(),
            format!("{}/.local/bin/codex", home),
        ],
        "claude" => vec![
            format!("{}/.local/bin/claude", home),
            "/opt/homebrew/bin/claude".to_string(),
        ],
        "agy" => vec![
            format!("{}/.local/bin/agy", home),
            "/opt/homebrew/bin/agy".to_string(),
            "/usr/local/bin/agy".to_string(),
            format!("{}/.antigravity/antigravity/bin/agy", home),
        ],
        "grok" => vec![
            format!("{}/.local/bin/grok", home),
            format!("{}/.grok/bin/grok", home),
            "/opt/homebrew/bin/grok".to_string(),
        ],
        _ => return None,
    };
    for dir in standard_path_env().split(':').filter(|d| !d.is_empty()) {
        let p = format!("{}/{}", dir.trim_end_matches('/'), provider_id);
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    }
    candidates.into_iter().find(|p| Path::new(p).exists())
}

/// Resolve Claude subscription OAuth token from env, topology command, or a discovered secret
/// provider CLI at point of use. Never logs or persists the token value.
pub(crate) async fn resolve_claude_oauth_token() -> Option<String> {
    if let Ok(tok) = env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        if !tok.trim().is_empty() {
            return Some(tok.trim().to_string());
        }
    }
    let (prog, extra_args): (String, Vec<String>) =
        if let Ok(raw_cmd) = env::var("LASTCORP_OAUTH_TOKEN_CMD") {
            let mut parts: Vec<String> = raw_cmd.split_whitespace().map(String::from).collect();
            if parts.is_empty() {
                return None;
            }
            let bin = parts.remove(0);
            (bin, parts)
        } else {
            return None;
        };

    let mut cmd = Command::new(prog);
    cmd.args(&extra_args);
    cmd.env("PATH", standard_path_env());
    // Scrub OBS_SENTRY_DSN per claude-auth.ts lesson so stdout is never suppressed.
    cmd.env_remove("OBS_SENTRY_DSN");
    cmd.kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_millis(3000), cmd.output()).await else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

/// What a program says about its sign-in. A check that gives no answer in time says nothing
/// about the account: a busy computer is enough to cause it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignIn {
    Yes,
    No,
    Unknown,
}

impl SignIn {
    pub(crate) fn word(self) -> &'static str {
        match self {
            SignIn::Yes => "yes",
            SignIn::No => "no",
            SignIn::Unknown => "unknown",
        }
    }
}

/// Whether a provider has a sign-in, asked where its turns run.
///
/// Antigravity and Claude Code keep their sign-in in the keychain, which LastDB's app sandbox
/// does not let this process or its children read. Asked from inside the sandbox, a signed-in
/// program answers "not signed in". So the provider host, which starts the turns outside the
/// sandbox, asks. Without its answer the state is unknown, never "not signed in".
///
/// The last part is what is left of the plan, where the program reports it.
async fn check_provider_auth_zero_token(
    provider_id: &str,
) -> (String, SignIn, String, Option<Vec<Quota>>) {
    let slot = provider_slot(provider_id);
    let Some(bin) = resolve_binary_path(provider_id) else {
        if let Some(slot) = slot {
            clear_local_auth_cache(slot);
            clear_host_auth_cache(slot);
        }
        let note = "CLI binary missing".to_string();
        return (String::new(), SignIn::No, note, None);
    };
    if !crate::provider_host::actually_sandboxed().unwrap_or(false) {
        let (bin, sign_in, note) = check_sign_in_here(provider_id).await;
        let quota = if sign_in == SignIn::Yes {
            quota_here(provider_id).await
        } else {
            None
        };
        return (bin, sign_in, note, quota);
    }
    if let Some(slot) = slot {
        if let Some((sign_in, note, quota)) = cached_host_sign_in(slot, &bin) {
            return (bin, sign_in, note, quota);
        }
        let _singleflight = HOST_AUTH_CHECK_LOCKS[slot].lock().await;
        let Some(bin) = resolve_binary_path(provider_id) else {
            clear_host_auth_cache(slot);
            return (
                String::new(),
                SignIn::No,
                "CLI binary missing".to_string(),
                None,
            );
        };
        if let Some((sign_in, note, quota)) = cached_host_sign_in(slot, &bin) {
            return (bin, sign_in, note, quota);
        }
        let (sign_in, note, quota) = check_sign_in_via_host(provider_id).await;
        if provider_id == "agy" && sign_in == SignIn::Yes && quota.is_some() {
            *AGY_QUOTA_CACHE.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((Instant::now(), quota.clone()));
        }
        *HOST_AUTH_CHECK_CACHES[slot]
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((
            Instant::now(),
            bin.clone(),
            sign_in,
            note.clone(),
            quota.clone(),
        ));
        return (bin, sign_in, note, quota);
    }
    let (sign_in, note, quota) = check_sign_in_via_host(provider_id).await;
    (bin, sign_in, note, quota)
}

async fn check_sign_in_via_host(provider_id: &str) -> (SignIn, String, Option<Vec<Quota>>) {
    match crate::provider_host::sign_in("check", provider_id).await {
        Ok(answer) => {
            let sign_in = match answer["sign_in"].as_str() {
                Some("yes") => SignIn::Yes,
                Some("no") => SignIn::No,
                _ => SignIn::Unknown,
            };
            let note = answer["note"].as_str().unwrap_or("").to_string();
            // A host of an earlier version sends no quota.
            let quota = serde_json::from_value(answer["quota"].clone()).ok();
            (sign_in, note, quota)
        }
        Err(why) => (
            SignIn::Unknown,
            format!("The provider host did not check the sign-in of {provider_id}: {why}"),
            None,
        ),
    }
}

/// Ask the program itself, in this process's own surroundings.
pub(crate) async fn check_sign_in_here(provider_id: &str) -> (String, SignIn, String) {
    let slot = provider_slot(provider_id);
    let Some(bin) = resolve_binary_path(provider_id) else {
        if let Some(slot) = slot {
            clear_local_auth_cache(slot);
        }
        return (String::new(), SignIn::No, "CLI binary missing".to_string());
    };
    let Some(slot) = slot else {
        return (bin, SignIn::Yes, "Ready".to_string());
    };
    if let Some((sign_in, note)) = cached_local_sign_in(slot, &bin) {
        return (bin, sign_in, note);
    }
    let _singleflight = LOCAL_AUTH_CHECK_LOCKS[slot].lock().await;
    let Some(bin) = resolve_binary_path(provider_id) else {
        clear_local_auth_cache(slot);
        return (String::new(), SignIn::No, "CLI binary missing".to_string());
    };
    if let Some((sign_in, note)) = cached_local_sign_in(slot, &bin) {
        return (bin, sign_in, note);
    }
    let (sign_in, note) = probe_sign_in_here(provider_id, &bin).await;
    *LOCAL_AUTH_CHECK_CACHES[slot]
        .lock()
        .unwrap_or_else(|e| e.into_inner()) =
        Some((Instant::now(), bin.clone(), sign_in, note.clone()));
    (bin, sign_in, note)
}

async fn probe_sign_in_here(provider_id: &str, bin: &str) -> (SignIn, String) {
    match provider_id {
        "codex" => {
            let mut cmd = Command::new(bin);
            cmd.args(["login", "status"]);
            cmd.env("PATH", standard_path_env());
            cmd.kill_on_drop(true);
            if let Ok(Ok(out)) =
                tokio::time::timeout(Duration::from_millis(3500), cmd.output()).await
            {
                let combined = format!(
                    "{} {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let said = combined.to_ascii_lowercase();
                if out.status.success()
                    && said.contains("logged in")
                    && !said.contains("not logged in")
                {
                    return (
                        SignIn::Yes,
                        "ChatGPT login verified · click Probe Credits to test live quota"
                            .to_string(),
                    );
                }
                return (SignIn::No, truncate_clean(&combined, 120));
            }
            (
                SignIn::Unknown,
                "Codex did not answer its sign-in check".to_string(),
            )
        }
        "claude" => {
            let tok = resolve_claude_oauth_token().await;
            let mut cmd = Command::new(bin);
            cmd.args(["auth", "status"]);
            cmd.env("PATH", standard_path_env());
            cmd.env_remove("ANTHROPIC_API_KEY");
            if let Some(t) = &tok {
                cmd.env("CLAUDE_CODE_OAUTH_TOKEN", t);
            }
            cmd.kill_on_drop(true);
            if let Ok(Ok(out)) =
                tokio::time::timeout(Duration::from_millis(4000), cmd.output()).await
            {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if stdout.contains("\"loggedIn\":true") || stdout.contains("\"loggedIn\": true") {
                    let src = if tok.is_some() {
                        "OAuth via configured secret provider verified"
                    } else {
                        "Keychain OAuth verified"
                    };
                    return (
                        SignIn::Yes,
                        format!("{} · click Probe Credits to test live quota", src),
                    );
                }
                return (
                    SignIn::No,
                    "Claude OAuth not logged in (check CLAUDE_CODE_OAUTH_TOKEN or local secret provider)"
                        .to_string(),
                );
            }
            (
                SignIn::Unknown,
                "Claude did not answer its sign-in check".to_string(),
            )
        }
        "agy" => {
            let mut cmd = Command::new(bin);
            cmd.args(["login", "--status"]);
            cmd.env("PATH", standard_path_env());
            cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "1");
            cmd.stdin(Stdio::null());
            cmd.kill_on_drop(true);
            match tokio::time::timeout(Duration::from_millis(8000), cmd.output()).await {
                Ok(Ok(out)) if out.status.success() => {
                    (SignIn::Yes, "Antigravity sign-in found".to_string())
                }
                Ok(Ok(_)) => (SignIn::No, NOT_SIGNED_IN.to_string()),
                _ => (
                    SignIn::Unknown,
                    "Antigravity did not answer its sign-in check".to_string(),
                ),
            }
        }
        "grok" => {
            let mut cmd = Command::new(bin);
            cmd.args(["whoami", "--format", "json"]);
            cmd.env("PATH", standard_path_env());
            cmd.env("GROK_DISABLE_AUTOUPDATER", "1");
            cmd.kill_on_drop(true);
            match tokio::time::timeout(Duration::from_millis(8000), cmd.output()).await {
                Ok(Ok(out)) => {
                    // The exit code is 0 either way; the answer is in the JSON.
                    let said = serde_json::from_slice::<Value>(&out.stdout).unwrap_or(Value::Null);
                    if said["isAuthenticated"] == true {
                        (SignIn::Yes, "Grok Build sign-in found".to_string())
                    } else {
                        (SignIn::No, NOT_SIGNED_IN.to_string())
                    }
                }
                _ => (
                    SignIn::Unknown,
                    "Grok Build did not answer its sign-in check".to_string(),
                ),
            }
        }
        _ => (SignIn::Yes, "Ready".to_string()),
    }
}

pub(crate) enum OperationalReply {
    Completed(String),
    Cancelled,
}

pub(crate) enum OperationalFailure {
    Provider(CallFailureKind),
    Runtime { code: &'static str, message: String },
}

impl OperationalFailure {
    pub(crate) fn runtime(code: &'static str, message: impl Into<String>) -> Self {
        Self::Runtime {
            code,
            message: message.into(),
        }
    }
}

struct OperationalOutput {
    directory: std::path::PathBuf,
    reply: std::path::PathBuf,
}

impl OperationalOutput {
    fn create() -> Result<Self, OperationalFailure> {
        let directory = env::temp_dir().join(format!("lastcorp-turn-{}", Uuid::new_v4()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory).map_err(|_| {
            OperationalFailure::runtime(
                "operational_turn_failed",
                "Cannot create private operational output directory",
            )
        })?;
        Ok(Self {
            reply: directory.join("reply.txt"),
            directory,
        })
    }
}

impl Drop for OperationalOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.reply);
        let _ = std::fs::remove_dir(&self.directory);
    }
}

async fn operational_cancelled(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(unix)]
fn signal_operational_group(group: u32, signal: libc::c_int) -> Result<bool, OperationalFailure> {
    let group = i32::try_from(group)
        .ok()
        .filter(|group| *group > 0)
        .ok_or_else(|| {
            OperationalFailure::runtime(
                "operational_stop_unconfirmed",
                "Operational provider process group is invalid; preserve work and reconcile",
            )
        })?;
    // SAFETY: kill takes scalar values and retains no references. The negative,
    // positive-owned PGID targets only the provider's separately created group.
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }
    Err(OperationalFailure::runtime(
        "operational_stop_unconfirmed",
        format!(
            "Operational provider group signal failed (pgid={group}, signal={signal}, errno={}): {error}; preserve work and reconcile",
            error.raw_os_error().map(|value| value.to_string()).unwrap_or_else(|| "unknown".into()),
        ),
    ))
}

/// Stop the provider's own process group and reap its leader, then confirm the
/// group disappeared. Independently detached sessions are not tracked here.
async fn stop_operational_process(
    child: &mut tokio::process::Child,
    process_group: Option<u32>,
) -> Result<(), OperationalFailure> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut group_failure = None;
    #[cfg(unix)]
    if let Some(group) = process_group {
        if let Err(error) = signal_operational_group(group, libc::SIGTERM) {
            group_failure = Some(error);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Err(error) = signal_operational_group(group, libc::SIGKILL) {
            group_failure = Some(error);
        }
    }
    let _ = child.start_kill();
    if !matches!(
        tokio::time::timeout_at(deadline, child.wait()).await,
        Ok(Ok(_))
    ) {
        return Err(OperationalFailure::runtime(
            "operational_stop_unconfirmed",
            "Operational provider stop could not be confirmed; preserve work and reconcile",
        ));
    }
    #[cfg(unix)]
    {
        let group = process_group.ok_or_else(|| {
            OperationalFailure::runtime(
                "operational_stop_unconfirmed",
                "Operational provider process group is unknown; preserve work and reconcile",
            )
        })?;
        loop {
            if !signal_operational_group(group, 0)? {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(group_failure.unwrap_or_else(|| {
                    OperationalFailure::runtime(
                        "operational_stop_unconfirmed",
                        "Operational provider group is still present; preserve work and reconcile",
                    )
                }));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(())
}

pub(crate) async fn stop_owned_command(
    child: &mut tokio::process::Child,
    group: Option<u32>,
) -> Result<(), String> {
    stop_operational_process(child, group)
        .await
        .map_err(|_| "Native command stop could not be confirmed".to_string())
}

fn redact_operational_credentials(reply: &str, extra_env: &[(String, String)]) -> String {
    let mut clean = reply.to_string();
    for (key, value) in extra_env {
        let key = key.to_ascii_uppercase();
        if !value.is_empty()
            && (key.contains("TOKEN")
                || key.contains("SECRET")
                || key.contains("CREDENTIAL")
                || key.ends_with("_KEY"))
        {
            clean = clean.replace(value, "[redacted]");
        }
    }
    clean
}

/// What a provider's event stream came to.
#[derive(Default)]
struct Events {
    /// What the provider said about its own failure.
    failure: String,
    /// The final reply, for a provider that gives it in the stream.
    reply: Option<String>,
    /// The action at which the provider ended the turn because no person could approve it.
    refused: Option<String>,
    /// The last thing the agent said while it worked.
    said: Option<String>,
}

/// Reads the event stream to its end: passes each step on without waiting for a slow reader.
/// Command output is never kept.
async fn read_events(
    provider: String,
    stdout: tokio::process::ChildStdout,
    steps: tokio::sync::mpsc::Sender<crate::live::Step>,
    extra_env: Vec<(String, String)>,
) -> Events {
    const LINE: usize = 4 * 1024 * 1024;
    let mut stdout = stdout;
    let (mut line, mut buf, mut failure) = (Vec::new(), vec![0u8; 64 * 1024], String::new());
    let mut other = (provider != "codex").then(|| crate::agent_cli::Reader::new(&provider));
    let (mut too_long, mut said) = (false, None);
    while let Ok(n) = stdout.read(&mut buf).await {
        if n == 0 {
            break;
        }
        for part in buf[..n].split_inclusive(|b| *b == b'\n') {
            if line.len() + part.len() > LINE {
                too_long = true;
                line.clear();
            }
            if !too_long {
                line.extend_from_slice(part);
            }
            if !part.ends_with(b"\n") {
                continue;
            }
            let event = serde_json::from_slice::<Value>(&line);
            line.clear();
            if std::mem::take(&mut too_long) {
                continue;
            }
            let Ok(event) = event else { continue };
            let found = match &mut other {
                Some(reader) => reader.event(&event),
                None => {
                    if let Some(said) = crate::live::failure(&event) {
                        failure.extend(said.chars().take(2000));
                        failure.push('\n');
                    }
                    crate::live::from_event(&event).into_iter().collect()
                }
            };
            for mut step in found {
                step.text = redact_operational_credentials(&step.text, &extra_env);
                if step.kind == "says" && step.state == "done" {
                    said = Some(step.text.clone());
                }
                let _ = steps.try_send(step);
            }
        }
    }
    match other {
        Some(reader) => Events {
            failure: reader.failure,
            reply: reader.reply,
            refused: reader.refused,
            said,
        },
        None => Events {
            failure,
            said,
            ..Events::default()
        },
    }
}

fn disable_codex_connected_authority(command: &mut Command) {
    // Hosted app/plugin tools are separate from shell sandbox/network grants.
    // Disable their feature gates explicitly; ignoring user config and clearing
    // local MCP servers does not disable capabilities enabled by default.
    for feature in ["apps", "plugins", "remote_plugin"] {
        command.arg("--disable").arg(feature);
    }
}

#[allow(clippy::too_many_arguments)]
async fn invoke_operational(
    provider_id: &str,
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    cancel: tokio::sync::watch::Receiver<bool>,
    timeout_ms: u64,
    report: Option<crate::live::Report>,
) -> Result<OperationalReply, OperationalFailure> {
    crate::provider_host::invoke(
        provider_id,
        execution_role,
        model,
        prompt,
        cwd,
        extra_env,
        cancel,
        timeout_ms,
        report,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn invoke_local_operational(
    provider: &str,
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    cancel: tokio::sync::watch::Receiver<bool>,
    timeout_ms: u64,
    outcome: &mut crate::provider_outcome::ProviderOutcome,
    steps: tokio::sync::mpsc::Sender<crate::live::Step>,
) -> Result<OperationalReply, OperationalFailure> {
    let result = invoke_tracked_operational(
        provider,
        execution_role,
        model,
        prompt,
        cwd,
        extra_env,
        cancel,
        timeout_ms,
        outcome,
        steps,
    )
    .await;
    if !outcome.has_spawned()
        && !matches!(
            &result,
            Err(OperationalFailure::Runtime {
                code: "operational_stop_unconfirmed",
                ..
            })
        )
    {
        outcome.no_spawn().map_err(|_| {
            OperationalFailure::runtime(
                "operational_turn_failed",
                "Provider was not started but its native no-start receipt could not be saved",
            )
        })?;
    }
    result
}

/// The Codex launch of one acting turn: its command and where it writes the final reply.
fn codex_command(
    execution_role: AgentRole,
    model: &str,
    cwd: &str,
    extra_env: &[(String, String)],
) -> Result<(Command, OperationalOutput), OperationalFailure> {
    let bin = resolve_binary_path("codex").ok_or_else(|| {
        OperationalFailure::runtime("operational_turn_failed", "Codex CLI binary is missing")
    })?;
    let output = OperationalOutput::create()?;
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .current_dir(cwd)
        .env("PATH", standard_path_env())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // OpenAI authorization remains in the native Codex process. Its tools get
    // an OS-enforced profile that cannot read host credentials or app control,
    // unless the owner gave the agents full access (`lastcorp access full`).
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "LC_ALL",
        "CODEX_HOME",
        "TMPDIR",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.envs(extra_env.iter().map(|(key, value)| (key, value)));
    // No native app binding, GitHub token, SSH agent, launcher session or helper
    // authentication is inherited. Only the actor's scoped bridge is forwarded.
    for key in [
        "LASTDB_APP",
        "LASTDB_APP_ID",
        "LASTDB_SOCKET_PATH",
        "FOLDDB_SOCKET_PATH",
        "LASTDB_APP_DATA",
        "LASTDB_BOUND_APP_SOCKETS",
    ] {
        cmd.env_remove(key);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    // The secretary only reads and answers, so the owner's choice is not about it.
    let secretary = extra_env
        .iter()
        .any(|(key, value)| key == "LASTCORP_RUN_TOKEN" && value.starts_with("secretary-"));
    let full = !secretary
        && !execution_role.is_orchestrator()
        && crate::provider_host::private_app_data()
            .is_some_and(|data| crate::access::read(data) == crate::access::Access::Full);
    if full {
        for key in ["SHELL", "SSH_AUTH_SOCK"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
    }
    // The root CLI parses -a for interactive sessions. Give exec the
    // noninteractive policy directly. The agent profile below still limits
    // each command, and an operation outside it cannot request escalation.
    cmd.args([
        "exec",
        // One event per line on stdout: what the agent does while it works.
        "--json",
        "-c",
        r#"approval_policy="never""#,
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
        "--model",
        model,
        "--skip-git-repo-check",
        "--disable",
        "multi_agent",
        "--disable",
        "multi_agent_v2",
        "--disable",
        "browser_use",
        "--disable",
        "computer_use",
        "-c",
        "mcp_servers={}",
        "-c",
        "notify=[]",
        "-c",
        "shell_environment_policy.inherit=\"all\"",
        "-c",
        r#"shell_environment_policy.exclude=["LASTCORP_*"]"#,
        "-c",
        // With full access, git signs in and commits the way the owner's terminal does.
        if full {
            r#"shell_environment_policy.set={GIT_TERMINAL_PROMPT="0"}"#
        } else {
            r#"shell_environment_policy.set={GIT_CONFIG_GLOBAL="/dev/null",GIT_CONFIG_NOSYSTEM="1",GIT_TERMINAL_PROMPT="0"}"#
        },
        "-c",
        "model_reasoning_effort=\"medium\"",
    ]);
    disable_codex_connected_authority(&mut cmd);
    if execution_role.is_orchestrator() {
        for feature in [
            "shell_tool",
            "unified_exec",
            "code_mode",
            "code_mode_buffered_exec",
            "code_mode_only",
            "view_image",
            "image_generation",
            "browser_use_external",
            "browser_use_full_cdp_access",
            "in_app_browser",
        ] {
            cmd.arg("--disable").arg(feature);
        }
        cmd.arg("-c").arg("web_search=\"disabled\"");
    } else {
        cmd.args(["--enable", "shell_tool", "--enable", "unified_exec"]);
    }
    // Native calls travel over stdio. The shell has neither the turn token
    // nor a socket grant. The secretary has no company authority.
    if !secretary {
        cmd.args(["--enable", "code_mode_host"]);
        let tool = crate::provider_host::scoped_mcp_executable(extra_env)
            .map_err(|message| OperationalFailure::runtime("provider_bridge_tool", message))?;
        let tool = serde_json::to_string(&tool.to_string_lossy()).map_err(|_| {
            OperationalFailure::runtime("provider_bridge_tool", "Invalid native tool path")
        })?;
        // Only this native adapter gets the two scoped bridge variables. Their
        // values never enter argv or config, and no app/helper auth is passed.
        // Codex may call this approved bridge without prompting; native caller
        // scope and action policy still decide each actual operation.
        cmd.arg("-c").arg(format!(
            "mcp_servers={{lastcorp={{command={tool},args=[\"tool-mcp\"],env_vars=[\"LASTCORP_RUN_TOKEN\",\"LASTCORP_CONTROL_SOCKET\"],enabled_tools=[\"manage\"],default_tools_approval_mode=\"approve\",required=true,startup_readiness=\"connection\",tool_timeout_sec=600}}}}"
        ));
    }
    let quoted = |value: &str| serde_json::to_string(value).expect("string");
    let workspace_access = if execution_role.is_orchestrator() {
        "read"
    } else {
        "write"
    };
    let mut filesystem = vec![
        "\":root\"=\"deny\"".to_string(),
        "\":minimal\"=\"read\"".to_string(),
        format!("{}=\"{workspace_access}\"", quoted(cwd)),
    ];
    // Read-only toolchains are separate from user homes and mutable app state.
    for path in [
        "/bin",
        "/usr",
        "/System",
        "/Library/Developer/CommandLineTools",
        "/opt/homebrew",
    ] {
        filesystem.push(format!("{}=\"read\"", quoted(path)));
    }
    // The workspace's .git pointer is model-writable input, not authority to
    // grant another host path on the following turn. Git roots come only from
    // the immutable native owner policy supplied by the coordinator.
    let git_roots: Vec<String> = extra_env
        .iter()
        .find(|(key, _)| key == "LASTCORP_GIT_DIRS_JSON")
        .map(|(_, value)| serde_json::from_str(value))
        .transpose()
        .map_err(|_| {
            OperationalFailure::runtime("provider_git_scope", "Invalid native Git directory scope")
        })?
        .unwrap_or_default();
    if git_roots.len() > 8 {
        return Err(OperationalFailure::runtime(
            "provider_git_scope",
            "Too many native Git directory grants",
        ));
    }
    for git_dir in git_roots {
        if !Path::new(&git_dir).is_absolute() {
            return Err(OperationalFailure::runtime(
                "provider_git_scope",
                "Native Git paths must be absolute",
            ));
        }
        filesystem.push(format!("{}=\"{workspace_access}\"", quoted(&git_dir)));
        for protected in [
            "config",
            "config.worktree",
            "commondir",
            "gitdir",
            "hooks",
            "info",
            "objects/info",
        ] {
            filesystem.push(format!(
                "{}=\"read\"",
                quoted(&Path::new(&git_dir).join(protected).display().to_string())
            ));
        }
    }
    let pointer = Path::new(cwd).join(".git");
    if pointer.is_file() {
        filesystem.push(format!(
            "{}=\"read\"",
            quoted(&pointer.display().to_string())
        ));
    } else if pointer.is_dir() {
        for protected in [
            "config",
            "config.worktree",
            "commondir",
            "gitdir",
            "hooks",
            "info",
            "objects/info",
        ] {
            filesystem.push(format!(
                "{}=\"read\"",
                quoted(&pointer.join(protected).display().to_string())
            ));
        }
    }
    if let Some(data) = crate::provider_host::private_app_data() {
        filesystem.push(format!("{}=\"deny\"", quoted(&data.display().to_string())));
    }
    // A whole inline table preserves literal path keys; dotted CLI overrides
    // would incorrectly retain quote characters in paths on current Codex.
    let mut configurations = vec![format!(
        "projects={{{}={{trust_level=\"untrusted\"}}}}",
        quoted(cwd)
    )];
    if full {
        configurations.push("sandbox_mode=\"danger-full-access\"".to_string());
    } else {
        configurations.extend([
            "default_permissions=\"lastcorp-agent\"".to_string(),
            format!("permissions.lastcorp-agent.filesystem={{{}}}", filesystem.join(",")),
            "permissions.lastcorp-agent.network.enabled=true".to_string(),
            "features.network_proxy=true".to_string(),
            "permissions.lastcorp-agent.network.domains={\"*\"=\"allow\",\"localhost\"=\"deny\",\"127.0.0.1\"=\"deny\",\"::1\"=\"deny\",\"*.local\"=\"deny\"}".to_string(),
        ]);
    }
    for configuration in configurations {
        cmd.arg("-c").arg(configuration);
    }
    cmd.arg("-o").arg(&output.reply).arg("-");
    Ok((cmd, output))
}

#[allow(clippy::too_many_arguments)]
async fn invoke_tracked_operational(
    provider: &str,
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    mut cancel: tokio::sync::watch::Receiver<bool>,
    timeout_ms: u64,
    outcome: &mut crate::provider_outcome::ProviderOutcome,
    steps: tokio::sync::mpsc::Sender<crate::live::Step>,
) -> Result<OperationalReply, OperationalFailure> {
    if *cancel.borrow() {
        return Ok(OperationalReply::Cancelled);
    }
    crate::config_env::refuse_install_tree(Path::new(cwd), "operational agent run")
        .map_err(|message| OperationalFailure::runtime("operational_turn_failed", message))?;
    if !Path::new(cwd).is_dir() {
        return Err(OperationalFailure::runtime(
            "operational_turn_failed",
            "Operational workspace is not a directory",
        ));
    }
    if crate::provider_host::actually_sandboxed().unwrap_or(true) {
        return Err(OperationalFailure::runtime(
            "provider_host_required",
            "The trusted provider launcher must run outside the app sandbox",
        ));
    }
    let name = crate::agent_cli::name(provider);
    let (mut cmd, input, output, _scratch) = if provider == "codex" {
        let (cmd, output) = codex_command(execution_role, model, cwd, extra_env)?;
        (cmd, prompt.as_bytes().to_vec(), Some(output), None)
    } else {
        let mut launch =
            crate::agent_cli::launch(provider, execution_role, model, prompt, cwd, extra_env)
                .await?;
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            launch.command.as_std_mut().process_group(0);
        }
        (launch.command, launch.stdin, None, Some(launch._scratch))
    };
    // The provider host itself runs at normal priority, so that it answers the owner's page on
    // a busy Mac. A turn and all it starts stay in the background.
    #[cfg(target_os = "macos")]
    unsafe {
        cmd.pre_exec(|| {
            // Advisory: a turn at normal priority is better than none.
            libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, libc::PRIO_DARWIN_BG);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|_| {
        OperationalFailure::runtime(
            "operational_turn_failed",
            format!("Cannot start the operational {name} process"),
        )
    })?;
    let process_group = child.id();
    // Persist the actual owned PID/birth/group immediately after spawn. Any
    // journal failure still drains this exact child before returning; dropping
    // an audit future must never abandon a provider process group.
    let spawn_receipt = match process_group {
        Some(pid) => outcome.spawned(pid).await,
        None => Err("Provider process group is missing".into()),
    };
    if spawn_receipt.is_err() {
        let stopped = stop_operational_process(&mut child, process_group).await;
        let saved = outcome.cleanup(stopped.is_ok());
        stopped?;
        saved.map_err(|_| {
            OperationalFailure::runtime(
                "operational_turn_failed",
                "Provider cleanup was confirmed but its native receipt could not be saved",
            )
        })?;
        return Err(OperationalFailure::runtime("operational_turn_failed", "Provider was stopped after its spawn receipt could not be confirmed; progress was preserved"));
    }
    let stdin = child.stdin.take();
    let writer = tokio::spawn(async move {
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(&input).await;
            let _ = stdin.shutdown().await;
        }
    });
    let stderr = child.stderr.take();
    let mut reader = tokio::spawn(async move {
        let mut captured = Vec::new();
        if let Some(mut stderr) = stderr {
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let keep = n.min(64 * 1024usize - captured.len());
                        captured.extend_from_slice(&buf[..keep]);
                    }
                }
            }
        }
        captured
    });
    let events = child.stdout.take().map(|stdout| {
        tokio::spawn(read_events(
            provider.to_string(),
            stdout,
            steps,
            extra_env.to_vec(),
        ))
    });
    enum Wait {
        Exited(std::io::Result<std::process::ExitStatus>),
        Cancelled,
        TimedOut,
    }
    let wait = tokio::select! {
        biased;
        _ = operational_cancelled(&mut cancel) => Wait::Cancelled,
        status = child.wait() => Wait::Exited(status),
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms.max(1))) => Wait::TimedOut,
    };
    // A completed leader can leave native background shells in its group. Drain
    // and confirm that group on every exit before the runtime releases its slot
    // or resumes the shared workspace. Retain `wait` so normal route outcomes
    // still reflect the provider's original exit status, not cleanup signals.
    let stop = stop_operational_process(&mut child, process_group).await;
    let cleanup_receipt = outcome.cleanup(stop.is_ok());
    writer.abort();
    let stderr = match tokio::time::timeout(Duration::from_secs(1), &mut reader).await {
        Ok(Ok(stderr)) => stderr,
        _ => {
            reader.abort();
            Vec::new()
        }
    };
    let events = match events {
        Some(mut events) => match tokio::time::timeout(Duration::from_secs(1), &mut events).await {
            Ok(Ok(events)) => events,
            _ => {
                events.abort();
                Events::default()
            }
        },
        None => Events::default(),
    };
    let failure = events.failure;
    stop?;
    cleanup_receipt.map_err(|_| {
        OperationalFailure::runtime(
            "operational_turn_failed",
            "Provider cleanup was confirmed but its native receipt could not be saved",
        )
    })?;
    let status = match wait {
        Wait::Cancelled => return Ok(OperationalReply::Cancelled),
        Wait::TimedOut => {
            return Err(OperationalFailure::runtime(
                "operational_turn_timeout",
                format!("Operational {name} turn timed out; progress preserved without replay"),
            ));
        }
        Wait::Exited(Ok(status)) => status,
        Wait::Exited(Err(_)) => {
            return Err(OperationalFailure::runtime(
                "operational_turn_failed",
                format!("Cannot read the operational {name} exit status; progress preserved"),
            ));
        }
    };
    let said = format!("{failure}\n{}", String::from_utf8_lossy(&stderr));
    // Classify provider health without storing an arbitrary shell transcript.
    let unhealthy = |otherwise: String| {
        OperationalFailure::Provider(match classify_cli_failure(&said, false) {
            Some(CallFailureKind::Exhausted(_)) => {
                CallFailureKind::Exhausted(format!("Operational {name} reports exhausted usage"))
            }
            Some(CallFailureKind::RateLimited(_)) => {
                CallFailureKind::RateLimited(format!("Operational {name} reports a rate limit"))
            }
            Some(CallFailureKind::AuthError(_)) => {
                CallFailureKind::AuthError(format!("Operational {name} authentication failed"))
            }
            _ if model_refused(&said) => CallFailureKind::Transient(format!(
                "Operational {name} does not offer the model {}",
                truncate_clean(model, 80)
            )),
            _ => CallFailureKind::Transient(otherwise),
        })
    };
    if !status.success() {
        return Err(unhealthy(format!(
            "Operational {name} exited unsuccessfully ({status}); progress preserved"
        )));
    }
    let mut reply = String::new();
    if let Some(output) = &output {
        let file = tokio::fs::File::open(&output.reply).await.map_err(|_| {
            OperationalFailure::runtime(
                "operational_turn_failed",
                "Operational Codex did not produce a final reply",
            )
        })?;
        file.take(1024 * 1024 + 1)
            .read_to_string(&mut reply)
            .await
            .map_err(|_| {
                OperationalFailure::runtime(
                    "operational_turn_failed",
                    "Cannot read the operational final reply",
                )
            })?;
    } else if let Some(said) = events.reply {
        reply = match events.refused {
            Some(action) => crate::agent_cli::cut_short(&said, &action),
            None => said,
        };
    } else if let Some(action) = events.refused {
        // The work so far stays; the same program would stop at the same place again.
        return Err(OperationalFailure::runtime(
            "operational_turn_failed",
            format!(
                "{name} ended the turn at an action it may not take without a person ({}); progress preserved",
                redact_operational_credentials(&action, extra_env)
            ),
        ));
    } else {
        return Err(unhealthy(format!(
            "Operational {name} ended without a final reply; progress preserved"
        )));
    }
    if reply.trim().is_empty() {
        // The turn ended well and the agent said nothing at its end, as after a rest. That
        // is a finished turn: running it again would repeat what it did.
        reply = events
            .said
            .unwrap_or_else(|| "The turn ended without closing words.".into());
    }
    if reply.len() > 1024 * 1024 {
        return Err(OperationalFailure::runtime(
            "operational_turn_failed",
            format!("Operational {name} returned an oversized final reply"),
        ));
    }
    Ok(OperationalReply::Completed(redact_operational_credentials(
        &strip_spinner_noise(reply.trim()),
        extra_env,
    )))
}

async fn invoke_provider_cli(
    provider_id: &str,
    model: &str,
    prompt: &str,
    timeout_ms: u64,
) -> Result<String, CallFailureKind> {
    if !matches!(provider_id, "codex" | "claude") {
        return Err(CallFailureKind::Transient("This provider has no verified tool-less legacy mode; use the scoped common agent runner".into()));
    }
    let Some(bin) = resolve_binary_path(provider_id) else {
        return Err(CallFailureKind::Transient(format!(
            "binary for '{}' not found",
            provider_id
        )));
    };

    let mut cmd = Command::new(&bin);
    cmd.env_clear().env("PATH", standard_path_env());
    // Pure synthesis still needs the provider's own login and locale. It must
    // never inherit LastDB app/bind capabilities, GitHub/SSH credentials, native
    // helper authentication or another acting agent's scoped bridge.
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "LC_ALL",
        "CODEX_HOME",
        "TMPDIR",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    // Never default to $HOME (avoids macOS TCC protected-folder scans on ~/Documents or ~/Desktop).
    cmd.current_dir("/tmp");
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    let mut codex_out_file: Option<std::path::PathBuf> = None;
    let mut feed_stdin = false;

    match provider_id {
        "codex" => {
            let tmp = std::env::temp_dir().join(format!("last-corp-codex-{}.txt", Uuid::new_v4()));
            // Override ~/.codex/config.toml's global `ultra` reasoning effort AND disable desktop MCP / Computer Use
            // notification hooks (`mcp_servers={}`, `notify=[]`, `-a never`) so zero GUI or permission popups ever fire!
            cmd.args([
                "-a",
                "never",
                "exec",
                "--ephemeral",
                "--ignore-user-config",
                "--ignore-rules",
                "--sandbox",
                "read-only",
                "--model",
                model,
                "--skip-git-repo-check",
                "--disable",
                "browser_use",
                "--disable",
                "computer_use",
                "-c",
                "sandbox_workspace_write.network_access=true",
                "-c",
                "mcp_servers={}",
                "-c",
                "notify=[]",
                "-c",
                "model_reasoning_effort=\"low\"",
            ]);
            disable_codex_connected_authority(&mut cmd);
            // Grounded reasoning gets telemetry in its prompt and has no tools
            // or filesystem grants beyond Codex's native read-only baseline.
            cmd.args([
                "--disable",
                "shell_tool",
                "--disable",
                "unified_exec",
                "--disable",
                "multi_agent",
                "--disable",
                "multi_agent_v2",
                "-o",
            ]);
            cmd.arg(&tmp);
            cmd.arg("-");
            codex_out_file = Some(tmp);
            feed_stdin = true;
        }
        "claude" => {
            cmd.env_remove("ANTHROPIC_API_KEY");
            if let Some(tok) = resolve_claude_oauth_token().await {
                cmd.env("CLAUDE_CODE_OAUTH_TOKEN", tok);
            }
            // Pure reasoning receives no host tools, project settings or MCP.
            cmd.args([
                "-p",
                "--no-chrome",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--permission-prompts",
                "none",
                "--tools",
                "",
                "--setting-sources",
                "",
            ]);
            cmd.args(["--model", model, "--", prompt]);
        }
        _ => {
            return Err(CallFailureKind::Transient(format!(
                "unsupported provider '{}'",
                provider_id
            )));
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| CallFailureKind::Transient(format!("spawn failed: {}", e)))?;

    if feed_stdin {
        if let Some(mut sin) = child.stdin.take() {
            let _ = sin.write_all(prompt.as_bytes()).await;
            let _ = sin.shutdown().await;
        }
    } else {
        drop(child.stdin.take());
    }

    let wait_res =
        tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output()).await;

    let out = match wait_res {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            if let Some(f) = &codex_out_file {
                let _ = tokio::fs::remove_file(f).await;
            }
            return Err(CallFailureKind::Transient(format!("wait error: {}", e)));
        }
        Err(_) => {
            if let Some(f) = &codex_out_file {
                let _ = tokio::fs::remove_file(f).await;
            }
            return Err(CallFailureKind::Transient(format!(
                "timed out after {}ms",
                timeout_ms
            )));
        }
    };

    let stdout_str = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr_str = String::from_utf8_lossy(&out.stderr).to_string();
    let combined = format!("{}\n{}", stdout_str, stderr_str);

    // Read clean Codex final message file when present.
    let mut final_reply = stdout_str.trim().to_string();
    if let Some(f) = &codex_out_file {
        if let Ok(contents) = tokio::fs::read_to_string(f).await {
            if !contents.trim().is_empty() {
                final_reply = contents.trim().to_string();
            }
        }
        let _ = tokio::fs::remove_file(f).await;
    }

    // Only scan full stdout/stderr when the CLI failed (!exit_ok); when exit_ok is true, only inspect short replies
    // so tool transcripts reading source code (e.g. UI badge text "OUT OF CREDITS") never trigger false quota fences!
    let check_surface = if out.status.success() {
        if final_reply.len() <= 240 {
            final_reply.as_str()
        } else {
            ""
        }
    } else {
        combined.as_str()
    };
    if !check_surface.is_empty() {
        if let Some(classified) = classify_cli_failure(check_surface, out.status.success()) {
            return Err(classified);
        }
    }

    if !out.status.success() {
        return Err(CallFailureKind::Transient(truncate_clean(&combined, 180)));
    }

    if final_reply.is_empty() {
        return Err(CallFailureKind::Transient(
            "CLI exited 0 with empty response".to_string(),
        ));
    }

    Ok(strip_spinner_noise(&final_reply))
}

/// Whether the program says that the account cannot use the chosen model.
fn model_refused(said: &str) -> bool {
    let said = said.to_ascii_lowercase();
    said.contains("model is not supported") || said.contains("model_not_found")
}

fn classify_cli_failure(combined: &str, exit_ok: bool) -> Option<CallFailureKind> {
    let lower = combined.to_ascii_lowercase();

    let usage_limit_phrases = [
        "you've hit your usage limit",
        "youve hit your usage limit",
        "usage limit reached",
        "you've hit your weekly limit",
        "hit your weekly limit",
        "hit your monthly limit",
        "purchase more credits",
        "out of credits",
        "insufficient_quota",
        "insufficient quota",
        "exceeded your current quota",
        "credit balance is too low",
        "usage balance exhausted",
        "quota limit reached",
        "model quota reached",
        "third-party quota reached",
        "exhausted your quota",
        "status 402 payment required",
        "402 payment required",
    ];
    for pat in usage_limit_phrases {
        if lower.contains(pat) {
            return Some(CallFailureKind::Exhausted(extract_relevant_line(
                combined, pat,
            )));
        }
    }

    let auth_phrases = [
        "authentication_failed",
        "failed to authenticate",
        "oauth session expired",
        "invalid api key",
        "401 unauthorized",
        "you are not logged into antigravity",
        "ineligibletiererror",
        "not logged in",
    ];
    for pat in auth_phrases {
        if lower.contains(pat) {
            return Some(CallFailureKind::AuthError(extract_relevant_line(
                combined, pat,
            )));
        }
    }

    let capacity_phrases = [
        "selected model is at capacity",
        "model is currently at capacity",
        "model is at capacity",
        "rate_limit",
        "rate limit",
        "too many requests",
        "status 429",
    ];
    for pat in capacity_phrases {
        if lower.contains(pat) && !exit_ok {
            return Some(CallFailureKind::RateLimited(extract_relevant_line(
                combined, pat,
            )));
        }
    }

    None
}

fn extract_relevant_line(text: &str, needle_lower: &str) -> String {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.to_ascii_lowercase().contains(needle_lower) {
            return truncate_clean(trimmed, 180);
        }
    }
    truncate_clean(text, 180)
}

fn strip_spinner_noise(s: &str) -> String {
    s.lines()
        .filter(|l| !l.contains("Fetching available models"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn truncate_clean(s: &str, max_chars: usize) -> String {
    let single_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}
