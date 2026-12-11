use crate::agent_role::AgentRole;
use crate::lastdb::{LastDbClient, LastDbError};
use crate::schemas::{
    SCHEMA_ACTION_LEDGER, SCHEMA_AGENT_REGISTRY, SCHEMA_AGENT_STATE, SCHEMA_PROVIDER_CREDIT,
    SCHEMA_ROUTE_LOG,
};
use crate::time_util::{
    format_rfc3339_secs, inv_ts_range_key, now_epoch_ms, now_epoch_secs, now_rfc3339,
    parse_rfc3339_secs,
};
use lastdb_app_client::{Key, Write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;

/// A provider's most recent observed route latency must stay at or below this
/// budget for the Router to consider it within the normal response envelope.
pub const ROUTER_LATENCY_BUDGET_MS: u64 = 30_000;
/// A provider's recent success rate must stay at or above this budget for the
/// Router to consider it within its availability SLO. This mirrors the
/// existing "healthy" threshold `route_caller_health` already uses.
pub const ROUTER_SUCCESS_RATE_BUDGET_PCT: f64 = 90.0;
/// The Router view keeps this many recent fallback choices. The source route
/// log remains authoritative; this projection is deliberately compact.
pub const ROUTER_RECENT_FAILOVER_DECISION_LIMIT: usize = 12;
/// Compare each provider's latest real attempts with the older attempts in the
/// same bounded route-log window. This remains a read-time view only.
pub const ROUTER_QUALITY_RECENT_SAMPLE_SIZE: usize = 5;
/// Ignore small latency changes when deriving the recent direction. This keeps
/// normal timing jitter from presenting as a provider regression.
pub const ROUTER_LATENCY_TREND_MIN_DELTA_MS: u64 = 100;
/// Route telemetry older than this is no longer current enough to guide a
/// routing decision. This is a read-time threshold over the existing route
/// history, not a persisted provider state change.
pub const ROUTER_TELEMETRY_STALE_AFTER_SECS: u64 = 60 * 60;
/// Limit the reported age from the bounded route-history view so a provider
/// with very old history cannot produce an unbounded response value.
pub const ROUTER_TELEMETRY_AGE_CAP_SECS: u64 = 24 * 60 * 60;
/// Fewer than this many real route attempts is useful context, but not enough
/// evidence to present a provider's health metrics as high confidence.
pub const ROUTER_TELEMETRY_MIN_CONFIDENT_SAMPLES: u64 = 3;
/// A provider receiving at least this share of actual route attempts in the
/// bounded Router history represents an operational concentration risk.
pub const ROUTER_TRAFFIC_CONCENTRATION_WARNING_PCT: f64 = 80.0;
/// A provider's current traffic share rising by at least this many percentage
/// points above its own recent-history baseline share is a meaningful shift in
/// concentration, not routine request-mix noise.
pub const ROUTER_TRAFFIC_SHARE_SHIFT_WARNING_PCT_POINTS: f64 = 15.0;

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

/// A caller-level view of completed route decisions. This is calculated from
/// route history at read time, so the RouteDecisionLog schema stays unchanged.
#[derive(Debug, Clone, Serialize)]
pub struct RouteCallerSummary {
    pub caller: String,
    /// This caller's most recently observed route tier (e.g. `fast`, `normal`,
    /// `hard`). Route logs are newest first, so this is the tier of the
    /// caller's latest route decision, not a persisted caller setting.
    pub tier: String,
    pub request_count: u64,
    /// The provider selected by this caller's newest route decision. This is
    /// the caller's current dependency for the Router filter; older selected
    /// providers remain in `selected_providers` for route-history context.
    pub current_provider: Option<String>,
    /// The provider that the caller's newest route decision recommends. This
    /// is exposed separately from the historical provider list so clients can
    /// filter callers by the provider used for their best current route.
    pub recommended_provider_id: Option<String>,
    pub selected_providers: Vec<String>,
    /// Whether at least one provider used by this caller in the bounded route
    /// history can currently accept a route. This is a read-time projection
    /// over the existing provider state and adds no Router state.
    pub healthy_route_available: bool,
    /// The number of this caller's selected routes that currently resolve to
    /// healthy providers. This makes missing failover coverage visible without
    /// changing the persisted route log schema.
    pub healthy_provider_count: u64,
    /// Whether the caller currently has exactly one healthy selected route.
    pub single_provider: bool,
    /// The sole healthy selected provider when `single_provider` is true.
    pub sole_provider: Option<String>,
    /// The best currently healthy provider not already selected by this caller.
    /// This is ranked from the bounded route telemetry by success rate
    /// descending, average latency ascending, then provider ID ascending.
    pub preferred_fallback_provider: Option<String>,
    /// Recent route success rate for `preferred_fallback_provider`, when the
    /// bounded telemetry includes an actual request to that provider.
    pub preferred_fallback_success_rate_pct: Option<f64>,
    /// Recent average route latency for `preferred_fallback_provider`, when
    /// the bounded telemetry includes an actual request to that provider.
    pub preferred_fallback_avg_latency_ms: Option<u64>,
    pub success_rate_pct: f64,
    /// The number of recent route decisions for this caller that did not
    /// complete successfully. Derived from the existing route-log outcome.
    pub failed_request_count: u64,
    /// The recent share of route decisions that failed for this caller.
    pub error_rate_pct: f64,
    /// A compact error-budget classification derived from the recent failures:
    /// `healthy`, `at_risk`, `exhausted`, or `unknown` without route history.
    pub error_budget_state: String,
    pub avg_latency_ms: u64,
    /// Whether this caller's newest observed route exceeded the shared Router
    /// latency budget. This comes directly from the existing bounded route-log
    /// telemetry and adds no persisted state or read.
    pub latency_budget_exceeded: bool,
    /// The newest observed latency when it exceeded the Router budget.
    pub latest_over_budget_latency_ms: Option<u64>,
    /// A compact health classification for the Router overview. This keeps
    /// caller presentation consistent without adding Router state.
    pub health: String,
    /// The overview assigns this cached route-risk classification from the
    /// provider and route-log records the caller already read (no extra read).
    pub route_risk: String,
}

/// Request volume and failed-request impact for one caller in the bounded
/// Router history. This projection uses only route logs already loaded for
/// the Router response.
#[derive(Debug, Clone, Serialize)]
pub struct RouterCallerImpact {
    pub caller: String,
    pub request_volume: u64,
    pub failed_request_impact: u64,
    pub error_rate_pct: f64,
}

/// A compact Router-wide caller impact summary. `callers` starts in descending
/// failed-request impact order so the API has a useful deterministic default;
/// the UI can sort this same bounded result without another read.
#[derive(Debug, Clone, Serialize)]
pub struct RouterCallerImpactSummary {
    pub total_request_volume: u64,
    pub total_failed_request_impact: u64,
    pub callers: Vec<RouterCallerImpact>,
}

fn route_caller_health(request_count: u64, success_rate_pct: f64) -> &'static str {
    if request_count == 0 {
        "unknown"
    } else if success_rate_pct >= 90.0 {
        "healthy"
    } else if success_rate_pct >= 60.0 {
        "degraded"
    } else {
        "failing"
    }
}

fn route_caller_error_budget_state(request_count: u64, error_rate_pct: f64) -> &'static str {
    if request_count == 0 {
        "unknown"
    } else if error_rate_pct == 0.0 {
        "healthy"
    } else if error_rate_pct < 10.0 {
        "at_risk"
    } else {
        "exhausted"
    }
}

/// Aggregate request volume and failed-request impact by caller from the route
/// logs already read for the Router overview. No Router or LastDB read occurs
/// here.
pub fn summarize_router_caller_impact(route_logs: &[Value]) -> RouterCallerImpactSummary {
    let mut stats: std::collections::HashMap<String, (u64, u64)> = std::collections::HashMap::new();

    for log in route_logs {
        let caller = log
            .get("caller_agent")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let entry = stats.entry(caller.to_string()).or_insert((0, 0));
        entry.0 += 1;
        if !matches!(
            log.get("outcome").and_then(Value::as_str),
            Some("ok" | "failover_ok")
        ) {
            entry.1 += 1;
        }
    }

    let total_request_volume = stats.values().map(|(requests, _)| requests).sum();
    let total_failed_request_impact = stats.values().map(|(_, failed)| failed).sum();
    let mut callers: Vec<RouterCallerImpact> = stats
        .into_iter()
        .map(
            |(caller, (request_volume, failed_request_impact))| RouterCallerImpact {
                caller,
                request_volume,
                failed_request_impact,
                error_rate_pct: if request_volume > 0 {
                    ((failed_request_impact as f64 / request_volume as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                },
            },
        )
        .collect();
    callers.sort_by(|left, right| {
        right
            .failed_request_impact
            .cmp(&left.failed_request_impact)
            .then_with(|| right.request_volume.cmp(&left.request_volume))
            .then_with(|| left.caller.cmp(&right.caller))
    });

    RouterCallerImpactSummary {
        total_request_volume,
        total_failed_request_impact,
        callers,
    }
}

/// One provider fallback selected by the Router. This is derived from the
/// bounded route-log read, so it adds no persisted Router state.
#[derive(Debug, Clone, Serialize)]
pub struct FailoverDecision {
    pub caller: String,
    pub failed_provider: String,
    pub selected_provider: String,
    pub reason: String,
    pub timestamp: String,
}

/// Project the newest actionable fallback choices from route history. A route
/// can contribute more than one decision when several providers fail before a
/// later provider succeeds. The output remains bounded for the REST/UI view.
pub fn summarize_recent_failover_decisions(route_logs: &[Value]) -> Vec<FailoverDecision> {
    let mut decisions = Vec::new();

    for log in route_logs {
        if log.get("outcome").and_then(Value::as_str) != Some("failover_ok") {
            continue;
        }
        let selected_provider = log
            .get("selected_provider")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && *value != "none");
        let Some(selected_provider) = selected_provider else {
            continue;
        };
        let caller = log
            .get("caller_agent")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let timestamp = log
            .get("created_at")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let attempts_json = log
            .get("attempts_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();

        for attempt in attempts {
            let failed_provider = attempt
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = attempt.get("outcome").and_then(Value::as_str).unwrap_or("");
            if failed_provider.is_empty() || failed_provider == selected_provider || outcome == "ok"
            {
                continue;
            }
            let reason = attempt
                .get("reason")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(outcome);
            decisions.push(FailoverDecision {
                caller: caller.to_string(),
                failed_provider: failed_provider.to_string(),
                selected_provider: selected_provider.to_string(),
                reason: reason.to_string(),
                timestamp: timestamp.to_string(),
            });
            if decisions.len() == ROUTER_RECENT_FAILOVER_DECISION_LIMIT {
                return decisions;
            }
        }
    }

    decisions
}

/// A provider-level view of recent route attempts. This is calculated from the
/// same bounded route-log window as the Router overview, with skipped legs
/// excluded because they never sent a request to the provider.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderRouteSummary {
    pub provider: String,
    pub request_count: u64,
    pub success_count: u64,
    pub success_rate_pct: f64,
    pub latency_sample_count: u64,
    pub latency_total_ms: u64,
    pub avg_latency_ms: u64,
    /// Timestamp of the newest real request to this provider in the bounded
    /// route-log window. This is derived from existing RouteDecisionLog data.
    pub last_request_at: Option<String>,
}

/// Freshness and confidence for one provider's bounded route-history sample.
/// This remains a read-time projection; the Router stores no telemetry copy.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderTelemetrySummary {
    pub provider: String,
    pub sample_count: u64,
    /// Age in seconds of the newest real attempt, capped to keep the API
    /// value bounded. `None` means no valid observation is available.
    pub last_observed_age: Option<u64>,
    /// `high`, `low_sample`, `stale`, or `no_samples`.
    pub confidence: String,
}

/// Derive bounded provider telemetry freshness from the route logs already
/// loaded for Router responses. Skipped attempts do not count as samples.
pub fn summarize_provider_telemetry(
    route_logs: &[Value],
    now_secs: u64,
) -> Vec<ProviderTelemetrySummary> {
    summarize_provider_routes(route_logs)
        .into_iter()
        .map(|metrics| {
            let last_observed_age = metrics
                .last_request_at
                .as_deref()
                .and_then(parse_rfc3339_secs)
                .map(|observed_secs| {
                    now_secs
                        .saturating_sub(observed_secs)
                        .min(ROUTER_TELEMETRY_AGE_CAP_SECS)
                });
            let confidence = match last_observed_age {
                None => "no_samples",
                Some(age) if age >= ROUTER_TELEMETRY_STALE_AFTER_SECS => "stale",
                Some(_) if metrics.request_count < ROUTER_TELEMETRY_MIN_CONFIDENT_SAMPLES => {
                    "low_sample"
                }
                Some(_) => "high",
            };
            ProviderTelemetrySummary {
                provider: metrics.provider,
                sample_count: metrics.request_count,
                last_observed_age,
                confidence: confidence.to_string(),
            }
        })
        .collect()
}

/// A provider whose newest real route observation is older than the Router's
/// telemetry freshness window. Caller IDs include every caller that actually
/// attempted the provider, including attempts that later failed over.
#[derive(Debug, Clone, Serialize)]
pub struct StaleProviderTelemetry {
    pub provider: String,
    pub last_observed_at: String,
    pub telemetry_age_secs: u64,
    pub affected_caller_count: u64,
    pub affected_caller_ids: Vec<String>,
}

/// Surface stale provider telemetry from the bounded route-log window already
/// loaded for the Router view. No schema change or additional LastDB read is
/// needed: route logs are newest first, so each provider's first real attempt
/// supplies its newest observation and callers retain that same stable order.
pub fn summarize_stale_provider_telemetry(
    route_logs: &[Value],
    now_secs: u64,
) -> Vec<StaleProviderTelemetry> {
    struct Telemetry {
        last_observed_at: String,
        affected_callers: Vec<String>,
    }

    let mut order = Vec::new();
    let mut telemetry: std::collections::HashMap<String, Telemetry> =
        std::collections::HashMap::new();

    for log in route_logs {
        let Some(observed_at) = log
            .get("created_at")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let caller = log
            .get("caller_agent")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let attempts_json = log
            .get("attempts_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();

        for attempt in attempts {
            let provider = attempt
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = attempt.get("outcome").and_then(Value::as_str).unwrap_or("");
            if provider.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            let entry = telemetry.entry(provider.to_string()).or_insert_with(|| {
                order.push(provider.to_string());
                Telemetry {
                    last_observed_at: observed_at.to_string(),
                    affected_callers: Vec::new(),
                }
            });
            if !entry.affected_callers.iter().any(|known| known == caller) {
                entry.affected_callers.push(caller.to_string());
            }
        }
    }

    order
        .into_iter()
        .filter_map(|provider| {
            let telemetry = telemetry.remove(&provider)?;
            let observed_secs = parse_rfc3339_secs(&telemetry.last_observed_at)?;
            let telemetry_age_secs = now_secs.saturating_sub(observed_secs);
            (telemetry_age_secs >= ROUTER_TELEMETRY_STALE_AFTER_SECS).then(|| {
                StaleProviderTelemetry {
                    provider,
                    last_observed_at: telemetry.last_observed_at,
                    telemetry_age_secs,
                    affected_caller_count: telemetry.affected_callers.len() as u64,
                    affected_caller_ids: telemetry.affected_callers,
                }
            })
        })
        .collect()
}

/// Recent provider quality compared with its older route-history baseline.
/// A missing baseline means the current bounded history cannot make a useful
/// comparison yet; no extra Router state is persisted for this projection.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderQualityDelta {
    pub provider: String,
    pub recent_sample_size: u64,
    pub baseline_sample_size: u64,
    pub recent_success_rate_pct: f64,
    pub baseline_success_rate_pct: f64,
    pub success_rate_delta_pct_points: f64,
    pub recent_avg_latency_ms: Option<u64>,
    pub baseline_avg_latency_ms: Option<u64>,
    pub latency_delta_ms: Option<i64>,
    pub is_regressing: bool,
}

/// Compare the latest attempts for each provider against the older attempts
/// already present in the bounded route-log read. The input is newest first.
pub fn summarize_provider_quality_deltas(route_logs: &[Value]) -> Vec<ProviderQualityDelta> {
    #[derive(Default)]
    struct Sample {
        count: u64,
        successes: u64,
        latency_sum: u64,
        latency_count: u64,
    }

    #[derive(Default)]
    struct ProviderSamples {
        recent: Sample,
        baseline: Sample,
    }

    let mut order = Vec::new();
    let mut stats: std::collections::HashMap<String, ProviderSamples> =
        std::collections::HashMap::new();

    for log in route_logs {
        let attempts_json = log
            .get("attempts_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        for attempt in attempts {
            let provider = attempt
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = attempt.get("outcome").and_then(Value::as_str).unwrap_or("");
            if provider.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            if !stats.contains_key(provider) {
                order.push(provider.to_string());
            }
            let samples = stats.entry(provider.to_string()).or_default();
            let sample = if samples.recent.count < ROUTER_QUALITY_RECENT_SAMPLE_SIZE as u64 {
                &mut samples.recent
            } else {
                &mut samples.baseline
            };
            sample.count += 1;
            if outcome == "ok" {
                sample.successes += 1;
            }
            if let Some(latency_ms) = attempt.get("latency_ms").and_then(Value::as_u64) {
                sample.latency_sum += latency_ms;
                sample.latency_count += 1;
            }
        }
    }

    order
        .into_iter()
        .filter_map(|provider| {
            let samples = stats.remove(&provider)?;
            if samples.baseline.count == 0 {
                return None;
            }
            let success_rate = |sample: &Sample| {
                ((sample.successes as f64 / sample.count as f64) * 1000.0).round() / 10.0
            };
            let average_latency = |sample: &Sample| {
                (sample.latency_count > 0).then(|| sample.latency_sum / sample.latency_count)
            };
            let recent_success_rate_pct = success_rate(&samples.recent);
            let baseline_success_rate_pct = success_rate(&samples.baseline);
            let recent_avg_latency_ms = average_latency(&samples.recent);
            let baseline_avg_latency_ms = average_latency(&samples.baseline);
            let success_rate_delta_pct_points =
                ((recent_success_rate_pct - baseline_success_rate_pct) * 10.0).round() / 10.0;
            let latency_delta_ms = recent_avg_latency_ms
                .zip(baseline_avg_latency_ms)
                .map(|(recent, baseline)| recent as i64 - baseline as i64);
            Some(ProviderQualityDelta {
                provider,
                recent_sample_size: samples.recent.count,
                baseline_sample_size: samples.baseline.count,
                recent_success_rate_pct,
                baseline_success_rate_pct,
                success_rate_delta_pct_points,
                recent_avg_latency_ms,
                baseline_avg_latency_ms,
                latency_delta_ms,
                is_regressing: success_rate_delta_pct_points < 0.0
                    || latency_delta_ms.is_some_and(|delta| delta > 0),
            })
        })
        .collect()
}

/// A provider's current traffic share next to its recent-history baseline
/// share, so a shift toward (or away from) one provider is visible before it
/// reaches the absolute `ROUTER_TRAFFIC_CONCENTRATION_WARNING_PCT` threshold.
/// Calculated from the same bounded, newest-first route-log window as the
/// other Router provider summaries; no extra read or persisted state.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderTrafficShareTrend {
    pub provider: String,
    pub current_share_pct: f64,
    pub baseline_share_pct: f64,
    pub share_delta_pct_points: f64,
    pub recent_sample_size: u64,
    pub baseline_sample_size: u64,
    /// The provider's current share grew by at least
    /// `ROUTER_TRAFFIC_SHARE_SHIFT_WARNING_PCT_POINTS` over its own baseline
    /// share, i.e. traffic is concentrating onto this provider.
    pub concentration_increasing: bool,
}

/// Split each provider's real route attempts into the same latest-N-per-provider
/// "recent" sample and older "baseline" sample used for quality and latency
/// trends, then compare each provider's share of the fleet-wide recent total
/// against its share of the fleet-wide baseline total.
pub fn summarize_provider_traffic_share_trends(
    route_logs: &[Value],
) -> Vec<ProviderTrafficShareTrend> {
    #[derive(Default)]
    struct Counts {
        recent: u64,
        baseline: u64,
    }

    let mut order = Vec::new();
    let mut counts_by_provider: std::collections::HashMap<String, Counts> =
        std::collections::HashMap::new();

    for log in route_logs {
        let attempts_json = log
            .get("attempts_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        for attempt in attempts {
            let provider = attempt
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = attempt.get("outcome").and_then(Value::as_str).unwrap_or("");
            if provider.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            if !counts_by_provider.contains_key(provider) {
                order.push(provider.to_string());
            }
            let counts = counts_by_provider.entry(provider.to_string()).or_default();
            if counts.recent < ROUTER_QUALITY_RECENT_SAMPLE_SIZE as u64 {
                counts.recent += 1;
            } else {
                counts.baseline += 1;
            }
        }
    }

    let total_recent: u64 = counts_by_provider
        .values()
        .map(|counts| counts.recent)
        .sum();
    let total_baseline: u64 = counts_by_provider
        .values()
        .map(|counts| counts.baseline)
        .sum();

    order
        .into_iter()
        .filter_map(|provider| {
            let counts = counts_by_provider.remove(&provider)?;
            if counts.baseline == 0 {
                return None;
            }
            let share_pct = |sample: u64, total: u64| {
                if total > 0 {
                    ((sample as f64 / total as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                }
            };
            let current_share_pct = share_pct(counts.recent, total_recent);
            let baseline_share_pct = share_pct(counts.baseline, total_baseline);
            let share_delta_pct_points =
                ((current_share_pct - baseline_share_pct) * 10.0).round() / 10.0;
            Some(ProviderTrafficShareTrend {
                provider,
                current_share_pct,
                baseline_share_pct,
                share_delta_pct_points,
                recent_sample_size: counts.recent,
                baseline_sample_size: counts.baseline,
                concentration_increasing: share_delta_pct_points
                    >= ROUTER_TRAFFIC_SHARE_SHIFT_WARNING_PCT_POINTS,
            })
        })
        .collect()
}

/// Compact current-versus-previous error-rate trend per provider, derived
/// from the recent/baseline split already computed for quality deltas so no
/// extra route-log pass or persisted state is needed. Providers without a
/// baseline sample yet (too little history) are simply absent here; callers
/// treat that as "flat" with no previous data, rather than guessing a trend.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderErrorRateTrend {
    pub provider: String,
    pub current_error_rate_pct: f64,
    pub previous_error_rate_pct: f64,
    pub error_rate_delta_pct_points: f64,
    pub direction: &'static str,
}

pub fn summarize_provider_error_rate_trends(
    quality_deltas: &[ProviderQualityDelta],
) -> Vec<ProviderErrorRateTrend> {
    quality_deltas
        .iter()
        .map(|delta| {
            let current_error_rate_pct =
                ((100.0 - delta.recent_success_rate_pct) * 10.0).round() / 10.0;
            let previous_error_rate_pct =
                ((100.0 - delta.baseline_success_rate_pct) * 10.0).round() / 10.0;
            let error_rate_delta_pct_points = -delta.success_rate_delta_pct_points;
            let direction = if error_rate_delta_pct_points > 0.05 {
                "up"
            } else if error_rate_delta_pct_points < -0.05 {
                "down"
            } else {
                "flat"
            };
            ProviderErrorRateTrend {
                provider: delta.provider.clone(),
                current_error_rate_pct,
                previous_error_rate_pct,
                error_rate_delta_pct_points,
                direction,
            }
        })
        .collect()
}

/// A bounded recent latency direction for one provider. The latest latency
/// attempts form the recent sample; older attempts in the same route-log read
/// form its comparison baseline. No Router state is persisted for this view.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderLatencyTrend {
    pub provider: String,
    /// `improving`, `stable`, or `degrading`.
    pub state: &'static str,
    pub recent_avg_latency_ms: Option<u64>,
    pub baseline_avg_latency_ms: Option<u64>,
    pub latency_delta_ms: Option<i64>,
    pub recent_sample_size: u64,
    pub baseline_sample_size: u64,
}

/// Derive each provider's latency direction from the bounded, newest-first
/// route telemetry already loaded for the Router response. Providers without
/// a prior latency sample stay stable instead of guessing a direction.
pub fn summarize_provider_latency_trends(route_logs: &[Value]) -> Vec<ProviderLatencyTrend> {
    #[derive(Default)]
    struct Samples {
        recent_sum: u64,
        recent_count: u64,
        baseline_sum: u64,
        baseline_count: u64,
    }

    let mut order = Vec::new();
    let mut samples_by_provider: std::collections::HashMap<String, Samples> =
        std::collections::HashMap::new();

    for log in route_logs {
        let attempts_json = log
            .get("attempts_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        for attempt in attempts {
            let provider = attempt
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = attempt.get("outcome").and_then(Value::as_str).unwrap_or("");
            let Some(latency_ms) = attempt.get("latency_ms").and_then(Value::as_u64) else {
                continue;
            };
            if provider.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            if !samples_by_provider.contains_key(provider) {
                order.push(provider.to_string());
            }
            let samples = samples_by_provider.entry(provider.to_string()).or_default();
            if samples.recent_count < ROUTER_QUALITY_RECENT_SAMPLE_SIZE as u64 {
                samples.recent_sum += latency_ms;
                samples.recent_count += 1;
            } else {
                samples.baseline_sum += latency_ms;
                samples.baseline_count += 1;
            }
        }
    }

    order
        .into_iter()
        .filter_map(|provider| {
            let samples = samples_by_provider.remove(&provider)?;
            let recent_avg_latency_ms =
                (samples.recent_count > 0).then(|| samples.recent_sum / samples.recent_count);
            let baseline_avg_latency_ms =
                (samples.baseline_count > 0).then(|| samples.baseline_sum / samples.baseline_count);
            let latency_delta_ms = recent_avg_latency_ms
                .zip(baseline_avg_latency_ms)
                .map(|(recent, baseline)| recent as i64 - baseline as i64);
            let state = match latency_delta_ms {
                Some(delta) if delta <= -(ROUTER_LATENCY_TREND_MIN_DELTA_MS as i64) => "improving",
                Some(delta) if delta >= ROUTER_LATENCY_TREND_MIN_DELTA_MS as i64 => "degrading",
                _ => "stable",
            };
            Some(ProviderLatencyTrend {
                provider,
                state,
                recent_avg_latency_ms,
                baseline_avg_latency_ms,
                latency_delta_ms,
                recent_sample_size: samples.recent_count,
                baseline_sample_size: samples.baseline_count,
            })
        })
        .collect()
}

/// Aggregate recent request volume and existing success and latency metrics for
/// each provider. Providers retain their first-seen (newest-log) order.
pub fn summarize_provider_routes(route_logs: &[Value]) -> Vec<ProviderRouteSummary> {
    struct ProviderStat {
        request_count: u64,
        success_count: u64,
        latency_sum: u64,
        latency_count: u64,
        last_request_at: Option<String>,
    }

    let mut order = Vec::new();
    let mut stats: std::collections::HashMap<String, ProviderStat> =
        std::collections::HashMap::new();

    for log in route_logs {
        let created_at = log
            .get("created_at")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty());
        let attempts_json = log
            .get("attempts_json")
            .and_then(|value| value.as_str())
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        for attempt in attempts {
            let provider = attempt
                .get("provider")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let outcome = attempt
                .get("outcome")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            if provider.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            if !stats.contains_key(provider) {
                order.push(provider.to_string());
            }
            let stat = stats
                .entry(provider.to_string())
                .or_insert_with(|| ProviderStat {
                    request_count: 0,
                    success_count: 0,
                    latency_sum: 0,
                    latency_count: 0,
                    last_request_at: None,
                });
            stat.request_count += 1;
            // Route logs are newest first, so the first actual attempt gives
            // this provider's latest observed request time.
            if stat.last_request_at.is_none() {
                stat.last_request_at = created_at.map(str::to_owned);
            }
            if outcome == "ok" {
                stat.success_count += 1;
            }
            if let Some(latency_ms) = attempt.get("latency_ms").and_then(|value| value.as_u64()) {
                stat.latency_sum += latency_ms;
                stat.latency_count += 1;
            }
        }
    }

    order
        .into_iter()
        .filter_map(|provider| {
            stats.remove(&provider).map(|stat| ProviderRouteSummary {
                provider,
                request_count: stat.request_count,
                success_count: stat.success_count,
                success_rate_pct: if stat.request_count > 0 {
                    ((stat.success_count as f64 / stat.request_count as f64) * 1000.0).round()
                        / 10.0
                } else {
                    0.0
                },
                latency_sample_count: stat.latency_count,
                latency_total_ms: stat.latency_sum,
                avg_latency_ms: if stat.latency_count > 0 {
                    stat.latency_sum / stat.latency_count
                } else {
                    0
                },
                last_request_at: stat.last_request_at,
            })
        })
        .collect()
}

/// Aggregate caller-to-provider routing facts from the existing route log.
/// Callers and providers retain their first-seen (newest-log) order.
pub fn summarize_route_callers(
    route_logs: &[Value],
    providers: &[Value],
) -> Vec<RouteCallerSummary> {
    struct CallerStat {
        request_count: u64,
        current_provider: Option<String>,
        selected_providers: Vec<String>,
        success_count: u64,
        latency_sum: u64,
        latency_count: u64,
        latest_latency_ms: Option<u64>,
        latest_tier: Option<String>,
    }

    let mut order = Vec::new();
    let mut stats: std::collections::HashMap<String, CallerStat> = std::collections::HashMap::new();

    for log in route_logs {
        let caller = log
            .get("caller_agent")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown")
            .to_string();
        if !stats.contains_key(&caller) {
            order.push(caller.clone());
        }
        let stat = stats.entry(caller).or_insert_with(|| CallerStat {
            request_count: 0,
            current_provider: None,
            selected_providers: Vec::new(),
            success_count: 0,
            latency_sum: 0,
            latency_count: 0,
            latest_latency_ms: None,
            latest_tier: None,
        });

        stat.request_count += 1;
        // Route logs are newest first, so the first observed tier is this
        // caller's current tier.
        if stat.latest_tier.is_none() {
            if let Some(tier) = log
                .get("tier")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
            {
                stat.latest_tier = Some(tier.to_string());
            }
        }
        let provider = log
            .get("selected_provider")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty() && *value != "none");
        if let Some(provider) = provider {
            // Route logs are newest first, so the first selected provider is
            // this caller's current dependency.
            if stat.current_provider.is_none() {
                stat.current_provider = Some(provider.to_string());
            }
            if !stat
                .selected_providers
                .iter()
                .any(|known| known == provider)
            {
                stat.selected_providers.push(provider.to_string());
            }
        }
        if matches!(
            log.get("outcome").and_then(|value| value.as_str()),
            Some("ok" | "failover_ok")
        ) {
            stat.success_count += 1;
        }
        if let Some(latency_ms) = log.get("latency_ms").and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        }) {
            // Route logs are newest first, so the first observed value is the
            // caller's current latency-budget state.
            if stat.latest_latency_ms.is_none() {
                stat.latest_latency_ms = Some(latency_ms);
            }
            stat.latency_sum += latency_ms;
            stat.latency_count += 1;
        }
    }

    let healthy_provider_ids: std::collections::HashSet<&str> = providers
        .iter()
        .filter(|provider| provider_is_healthy(provider))
        .filter_map(|provider| provider.get("provider_id").and_then(Value::as_str))
        .collect();
    let provider_metrics: std::collections::HashMap<String, ProviderHealthSummary> =
        summarize_provider_health(route_logs)
            .into_iter()
            .map(|summary| (summary.provider.clone(), summary))
            .collect();

    order
        .into_iter()
        .filter_map(|caller| {
            stats.remove(&caller).map(|stat| {
                let healthy_providers: Vec<String> = stat
                    .selected_providers
                    .iter()
                    .filter(|provider| healthy_provider_ids.contains(provider.as_str()))
                    .cloned()
                    .collect();
                let healthy_provider_count = healthy_providers.len() as u64;
                let preferred_fallback = providers
                    .iter()
                    .filter(|provider| provider_is_healthy(provider))
                    .filter_map(|provider| {
                        let provider_id = provider.get("provider_id").and_then(Value::as_str)?;
                        (!provider_id.is_empty()
                            && !stat
                                .selected_providers
                                .iter()
                                .any(|selected| selected == provider_id))
                        .then(|| (provider_id, provider_metrics.get(provider_id)))
                    })
                    .min_by(|(left_id, left_metrics), (right_id, right_metrics)| {
                        let left_success = left_metrics
                            .map(|metrics| metrics.success_rate_pct)
                            .unwrap_or(0.0);
                        let right_success = right_metrics
                            .map(|metrics| metrics.success_rate_pct)
                            .unwrap_or(0.0);
                        let left_latency = left_metrics
                            .filter(|metrics| metrics.request_count > 0)
                            .map(|metrics| metrics.avg_latency_ms)
                            .unwrap_or(u64::MAX);
                        let right_latency = right_metrics
                            .filter(|metrics| metrics.request_count > 0)
                            .map(|metrics| metrics.avg_latency_ms)
                            .unwrap_or(u64::MAX);

                        right_success
                            .total_cmp(&left_success)
                            .then_with(|| left_latency.cmp(&right_latency))
                            .then_with(|| left_id.cmp(right_id))
                    });
                let success_rate_pct = if stat.request_count > 0 {
                    ((stat.success_count as f64 / stat.request_count as f64) * 1000.0).round()
                        / 10.0
                } else {
                    0.0
                };
                let failed_request_count = stat.request_count.saturating_sub(stat.success_count);
                let error_rate_pct = if stat.request_count > 0 {
                    ((failed_request_count as f64 / stat.request_count as f64) * 1000.0).round()
                        / 10.0
                } else {
                    0.0
                };
                let latency_budget_exceeded = stat
                    .latest_latency_ms
                    .is_some_and(|latency_ms| latency_ms > ROUTER_LATENCY_BUDGET_MS);
                RouteCallerSummary {
                    caller,
                    tier: stat
                        .latest_tier
                        .clone()
                        .unwrap_or_else(|| "unknown".to_string()),
                    request_count: stat.request_count,
                    current_provider: stat.current_provider.clone(),
                    recommended_provider_id: stat.current_provider,
                    healthy_route_available: healthy_provider_count > 0,
                    healthy_provider_count,
                    single_provider: healthy_provider_count == 1,
                    sole_provider: (healthy_provider_count == 1)
                        .then(|| healthy_providers[0].clone()),
                    selected_providers: stat.selected_providers,
                    preferred_fallback_provider: preferred_fallback
                        .map(|(provider_id, _)| provider_id.to_string()),
                    preferred_fallback_success_rate_pct: preferred_fallback
                        .and_then(|(_, metrics)| metrics.map(|metrics| metrics.success_rate_pct)),
                    preferred_fallback_avg_latency_ms: preferred_fallback.and_then(
                        |(_, metrics)| {
                            metrics
                                .filter(|metrics| metrics.request_count > 0)
                                .map(|metrics| metrics.avg_latency_ms)
                        },
                    ),
                    success_rate_pct,
                    failed_request_count,
                    error_rate_pct,
                    error_budget_state: route_caller_error_budget_state(
                        stat.request_count,
                        error_rate_pct,
                    )
                    .to_string(),
                    avg_latency_ms: if stat.latency_count > 0 {
                        stat.latency_sum / stat.latency_count
                    } else {
                        0
                    },
                    latency_budget_exceeded,
                    latest_over_budget_latency_ms: latency_budget_exceeded
                        .then_some(stat.latest_latency_ms)
                        .flatten(),
                    health: route_caller_health(stat.request_count, success_rate_pct).to_string(),
                    route_risk: String::new(),
                }
            })
        })
        .collect()
}

/// The caller IDs currently dependent on each provider, derived from the
/// newest `selected_provider` for every caller in the bounded route log. This
/// adds no new persisted state or LastDB read. Callers within each provider's
/// list retain first-seen (newest-log) order.
pub fn summarize_provider_dependents(
    route_logs: &[Value],
) -> std::collections::HashMap<String, Vec<String>> {
    let mut dependents: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut observed_callers = std::collections::HashSet::new();

    for log in route_logs {
        let caller = log
            .get("caller_agent")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        if !observed_callers.insert(caller.to_string()) {
            continue;
        }
        let provider = log
            .get("selected_provider")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && *value != "none");
        let Some(provider) = provider else { continue };

        let callers = dependents.entry(provider.to_string()).or_default();
        if !callers.iter().any(|known| known == caller) {
            callers.push(caller.to_string());
        }
    }

    dependents
}

/// A compact read-time view of callers exposed when one provider has no
/// currently healthy alternate. The caller IDs come from existing selected
/// provider route telemetry; no Router state or telemetry contract changes.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderFallbackCoverageGap {
    pub provider: String,
    pub affected_callers: Vec<String>,
}

/// Return only providers whose current fallback coverage is insufficient and
/// which have callers in the bounded route-log window. Provider and caller
/// order remains the configured/newest-log order used elsewhere in Router.
pub fn summarize_provider_fallback_coverage_gaps(
    providers: &[Value],
    route_logs: &[Value],
) -> Vec<ProviderFallbackCoverageGap> {
    let dependents = summarize_provider_dependents(route_logs);
    let healthy_count = providers
        .iter()
        .filter(|provider| provider_is_healthy(provider))
        .count();

    providers
        .iter()
        .filter_map(|provider| {
            let provider_id = provider
                .get("provider_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            let fallback_ready = provider
                .get("fallback_ready")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| healthy_count > usize::from(provider_is_healthy(provider)));
            let affected_callers = dependents.get(provider_id)?.clone();

            (!fallback_ready).then_some(ProviderFallbackCoverageGap {
                provider: provider_id.to_string(),
                affected_callers,
            })
        })
        .collect()
}

/// A bounded recent-failure view for a single provider endpoint, calculated at read
/// time from the same route-log window other router summaries use (no new schema).
#[derive(Debug, Clone, Serialize)]
pub struct ProviderFailureSummary {
    pub provider: String,
    pub recent_failure_count: u64,
    pub recent_failure_reason: Option<String>,
    pub consecutive_failure_streak: u64,
    pub recovery_state: String,
}

/// The complete health detail the Router view needs for one provider. It is
/// calculated from the bounded route-log window, so it requires no schema
/// change or extra database read.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderHealthSummary {
    pub provider: String,
    pub request_count: u64,
    pub success_count: u64,
    pub success_rate_pct: f64,
    pub latency_sample_count: u64,
    pub latency_total_ms: u64,
    pub avg_latency_ms: u64,
    pub last_request_at: Option<String>,
    pub recent_failure_count: u64,
    pub recent_failure_reason: Option<String>,
    pub consecutive_failure_streak: u64,
    pub recovery_state: String,
    /// The minimum recent success rate the Router SLO expects this provider to
    /// sustain. Fixed at `ROUTER_SUCCESS_RATE_BUDGET_PCT`, surfaced per-provider
    /// so the view never has to re-derive it.
    pub success_rate_slo_budget_pct: f64,
    /// Percentage points of `success_rate_pct` above `success_rate_slo_budget_pct`;
    /// negative when the provider is breaching its success-rate SLO.
    pub success_rate_headroom_pct_points: f64,
    pub success_rate_slo_breached: bool,
    /// The latency budget this provider's average latency is held to. Fixed at
    /// `ROUTER_LATENCY_BUDGET_MS`.
    pub latency_slo_budget_ms: u64,
    /// Milliseconds of `avg_latency_ms` below `latency_slo_budget_ms`; negative
    /// when the provider's average latency breaches the budget.
    pub latency_headroom_ms: i64,
    pub latency_slo_breached: bool,
    /// A concrete, human-readable description of which SLO(s) this provider is
    /// breaching and by how much, or `None` when both are within budget.
    pub slo_breach_cause: Option<String>,
}

/// The most frequent concrete cause behind a provider's current SLA breach.
/// This stays compact for the Router detail view while retaining the affected
/// request volume from the bounded route-log window.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderSlaBreachSummary {
    pub provider: String,
    /// `latency` or `error`.
    pub breach_kind: String,
    pub cause: String,
    pub affected_request_volume: u64,
}

/// Keep an attempt-supplied error reason useful in the compact Router view
/// without letting an unexpected provider response dominate the API payload.
fn compact_sla_breach_cause(cause: &str) -> String {
    const MAX_CHARS: usize = 120;
    let cause = cause.trim();
    let mut chars = cause.chars();
    let compact: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{compact}…")
    } else {
        compact
    }
}

/// Derive one dominant latency or error cause for every provider currently
/// outside an SLA budget. The result uses only attempts in the route-log batch
/// already loaded for the Router response; it does not persist telemetry or
/// issue additional reads.
pub fn summarize_provider_sla_breaches(route_logs: &[Value]) -> Vec<ProviderSlaBreachSummary> {
    #[derive(Default)]
    struct ProviderStats {
        request_count: u64,
        success_count: u64,
        latency_total_ms: u64,
        latency_sample_count: u64,
        causes: std::collections::HashMap<(String, String), u64>,
    }

    let mut order = Vec::new();
    let mut stats: std::collections::HashMap<String, ProviderStats> =
        std::collections::HashMap::new();

    for log in route_logs {
        let attempts_json = log
            .get("attempts_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        for attempt in attempts {
            let provider = attempt
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = attempt.get("outcome").and_then(Value::as_str).unwrap_or("");
            if provider.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            if !stats.contains_key(provider) {
                order.push(provider.to_string());
            }
            let stat = stats.entry(provider.to_string()).or_default();
            stat.request_count += 1;
            if outcome == "ok" {
                stat.success_count += 1;
            } else {
                let cause = attempt
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.trim().is_empty())
                    .unwrap_or(outcome);
                *stat
                    .causes
                    .entry(("error".to_string(), compact_sla_breach_cause(cause)))
                    .or_insert(0) += 1;
            }
            if let Some(latency_ms) = attempt.get("latency_ms").and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
            }) {
                stat.latency_total_ms += latency_ms;
                stat.latency_sample_count += 1;
                if latency_ms > ROUTER_LATENCY_BUDGET_MS {
                    *stat
                        .causes
                        .entry((
                            "latency".to_string(),
                            format!("Latency exceeded the {ROUTER_LATENCY_BUDGET_MS}ms budget"),
                        ))
                        .or_insert(0) += 1;
                }
            }
        }
    }

    order
        .into_iter()
        .filter_map(|provider| {
            let stat = stats.remove(&provider)?;
            let success_rate_breached = stat.request_count > 0
                && (stat.success_count as f64 / stat.request_count as f64) * 100.0
                    < ROUTER_SUCCESS_RATE_BUDGET_PCT;
            let latency_breached = stat.latency_sample_count > 0
                && stat.latency_total_ms / stat.latency_sample_count > ROUTER_LATENCY_BUDGET_MS;
            if !success_rate_breached && !latency_breached {
                return None;
            }

            stat.causes
                .into_iter()
                .filter(|((kind, _), _)| {
                    (kind == "error" && success_rate_breached)
                        || (kind == "latency" && latency_breached)
                })
                .max_by(
                    |((left_kind, left_cause), left_count),
                     ((right_kind, right_cause), right_count)| {
                        left_count
                            .cmp(right_count)
                            .then_with(|| right_kind.cmp(left_kind))
                            .then_with(|| right_cause.cmp(left_cause))
                    },
                )
                .map(
                    |((breach_kind, cause), affected_request_volume)| ProviderSlaBreachSummary {
                        provider,
                        breach_kind,
                        cause,
                        affected_request_volume,
                    },
                )
        })
        .collect()
}

/// Traffic-weighted Router metrics from the bounded route-log window. Skipped
/// attempts do not count because they never reached a provider.
#[derive(Debug, Clone, Serialize)]
pub struct RouterTrafficSummary {
    pub request_count: u64,
    pub success_rate_pct: f64,
    pub avg_latency_ms: u64,
    /// Every configured provider, followed by any provider still present only
    /// in route history. Missing providers therefore remain visible at zero.
    pub providers: Vec<RouterProviderTraffic>,
    pub concentration_threshold_pct: f64,
    /// The provider carrying the largest share of real attempts in the
    /// bounded route-log window. This remains present below the warning
    /// threshold so API consumers can show concentration before it is risky.
    pub dominant_provider: Option<RouterProviderConcentration>,
    pub concentration_warning: bool,
    /// Kept for API compatibility with consumers that only need the provider
    /// identifier when concentration becomes risky.
    pub concentrated_provider: Option<String>,
}

/// The dominant provider's recent utilization and concentration-risk state.
/// It is calculated from existing route attempts; skipped attempts do not
/// count because they never reached a provider.
#[derive(Debug, Clone, Serialize)]
pub struct RouterProviderConcentration {
    pub provider: String,
    pub request_count: u64,
    pub traffic_share_pct: f64,
    pub risk_threshold_pct: f64,
    pub concentration_risk: bool,
}

/// Fleet-wide provider telemetry from the bounded Router route-history window.
/// This is traffic-weighted across real provider attempts, so providers with no
/// telemetry do not turn an otherwise healthy fleet into an artificial zero.
#[derive(Debug, Clone, Serialize)]
pub struct RouterProviderAggregates {
    /// The configured providers represented by the Router fleet.
    pub provider_count: u64,
    /// Providers with at least one real request in the bounded history window.
    pub observed_provider_count: u64,
    /// Configured providers currently able to route and within the recent
    /// Router health budget.
    pub healthy_provider_count: u64,
    /// Configured providers that can route but need operator attention because
    /// they have no recent telemetry or are outside a Router health budget.
    pub degraded_provider_count: u64,
    /// Configured providers that cannot currently accept a route because they
    /// are disabled, exhausted, rate-limited, or otherwise unavailable.
    pub unavailable_provider_count: u64,
    pub request_count: u64,
    pub success_count: u64,
    pub success_rate_pct: f64,
    pub latency_sample_count: u64,
    pub avg_latency_ms: u64,
}

/// Summarize fleet-wide provider quality from existing provider health
/// telemetry. Empty telemetry reports zero counts and zero-valued metrics.
pub fn summarize_provider_aggregates(
    configured_providers: &[Value],
    provider_health: &[ProviderHealthSummary],
) -> RouterProviderAggregates {
    let health_by_provider: std::collections::HashMap<&str, &ProviderHealthSummary> =
        provider_health
            .iter()
            .map(|health| (health.provider.as_str(), health))
            .collect();
    let mut healthy_provider_count = 0;
    let mut degraded_provider_count = 0;
    let mut unavailable_provider_count = 0;
    for provider in configured_providers {
        if provider
            .get("provider_id")
            .and_then(Value::as_str)
            .map_or(true, str::is_empty)
        {
            continue;
        }
        match provider_health_state(
            provider,
            provider
                .get("provider_id")
                .and_then(Value::as_str)
                .and_then(|provider_id| health_by_provider.get(provider_id).copied()),
        ) {
            "healthy" => healthy_provider_count += 1,
            "degraded" => degraded_provider_count += 1,
            _ => unavailable_provider_count += 1,
        }
    }
    let request_count = provider_health
        .iter()
        .map(|provider| provider.request_count)
        .sum::<u64>();
    let success_count = provider_health
        .iter()
        .map(|provider| provider.success_count)
        .sum::<u64>();
    let latency_sample_count = provider_health
        .iter()
        .map(|provider| provider.latency_sample_count)
        .sum::<u64>();
    let latency_total_ms = provider_health
        .iter()
        .map(|provider| provider.latency_total_ms)
        .sum::<u64>();

    RouterProviderAggregates {
        provider_count: configured_providers
            .iter()
            .filter_map(|provider| provider.get("provider_id").and_then(Value::as_str))
            .filter(|provider_id| !provider_id.is_empty())
            .count() as u64,
        observed_provider_count: provider_health
            .iter()
            .filter(|provider| provider.request_count > 0)
            .count() as u64,
        healthy_provider_count,
        degraded_provider_count,
        unavailable_provider_count,
        request_count,
        success_count,
        success_rate_pct: if request_count > 0 {
            ((success_count as f64 / request_count as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        },
        latency_sample_count,
        avg_latency_ms: if latency_sample_count > 0 {
            latency_total_ms / latency_sample_count
        } else {
            0
        },
    }
}

/// The request volume and share for one provider in the Router history window.
#[derive(Debug, Clone, Serialize)]
pub struct RouterProviderTraffic {
    pub provider: String,
    pub request_count: u64,
    pub traffic_share_pct: f64,
    /// Callers whose newest route in the bounded history depends on this
    /// provider. These values are separate from provider attempts above: they
    /// weight fallback coverage by the callers' completed route volume.
    pub caller_count: u64,
    pub caller_request_count: u64,
    pub callers_with_healthy_fallback: u64,
    pub caller_requests_with_healthy_fallback: u64,
    pub callers_without_healthy_fallback: u64,
    pub caller_requests_without_healthy_fallback: u64,
    pub healthy_fallback_coverage_pct: f64,
}

/// The portion of one provider's real route attempts originating from a caller
/// tier. This derives from the bounded route history already used for provider
/// health, so it adds no Router state or LastDB read.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderCallerTierTraffic {
    pub provider: String,
    pub tier: String,
    pub request_count: u64,
    /// Share of this provider's real route attempts, not fleet-wide traffic.
    pub traffic_share_pct: f64,
}

/// Split each provider's real attempts across the caller tiers that generated
/// them. Failed attempts remain traffic because they consumed provider
/// capacity; skipped attempts do not represent a provider call.
pub fn summarize_provider_caller_tier_traffic(
    route_logs: &[Value],
) -> Vec<ProviderCallerTierTraffic> {
    let mut provider_order = Vec::new();
    let mut tier_order: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut tier_counts: std::collections::HashMap<String, std::collections::HashMap<String, u64>> =
        std::collections::HashMap::new();

    for log in route_logs {
        let tier = log
            .get("tier")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let attempts_json = log
            .get("attempts_json")
            .and_then(Value::as_str)
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        for attempt in attempts {
            let provider = attempt
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let outcome = attempt.get("outcome").and_then(Value::as_str).unwrap_or("");
            if provider.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            if !tier_counts.contains_key(provider) {
                provider_order.push(provider.to_string());
            }
            let counts = tier_counts.entry(provider.to_string()).or_default();
            let tiers = tier_order.entry(provider.to_string()).or_default();
            if !counts.contains_key(tier) {
                tiers.push(tier.to_string());
            }
            *counts.entry(tier.to_string()).or_default() += 1;
        }
    }

    let mut traffic = Vec::new();
    for provider in provider_order {
        let counts = tier_counts.remove(&provider).unwrap_or_default();
        let total = counts.values().sum::<u64>();
        for tier in tier_order.remove(&provider).unwrap_or_default() {
            let request_count = counts.get(&tier).copied().unwrap_or(0);
            if request_count > 0 {
                traffic.push(ProviderCallerTierTraffic {
                    provider: provider.clone(),
                    tier,
                    request_count,
                    traffic_share_pct: if total > 0 {
                        ((request_count as f64 / total as f64) * 1000.0).round() / 10.0
                    } else {
                        0.0
                    },
                });
            }
        }
    }
    traffic
}

/// Aggregate provider metrics by request volume instead of averaging rounded
/// provider rates. Configured providers with no route history get a stable zero
/// count and zero share; route-history-only providers remain represented.
pub fn summarize_router_traffic(
    configured_providers: &[Value],
    provider_health: &[ProviderHealthSummary],
    route_logs: &[Value],
) -> RouterTrafficSummary {
    let request_count = provider_health
        .iter()
        .map(|provider| provider.request_count)
        .sum::<u64>();
    let success_count = provider_health
        .iter()
        .map(|provider| provider.success_count)
        .sum::<u64>();
    let latency_sample_count = provider_health
        .iter()
        .map(|provider| provider.latency_sample_count)
        .sum::<u64>();
    let latency_total_ms = provider_health
        .iter()
        .map(|provider| provider.latency_total_ms)
        .sum::<u64>();
    let health_by_provider: std::collections::HashMap<&str, &ProviderHealthSummary> =
        provider_health
            .iter()
            .map(|provider| (provider.provider.as_str(), provider))
            .collect();
    let mut provider_order = Vec::new();

    for provider in configured_providers {
        let provider_id = provider
            .get("provider_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !provider_id.is_empty() && !provider_order.iter().any(|known| known == provider_id) {
            provider_order.push(provider_id.to_string());
        }
    }
    for provider in provider_health {
        if !provider_order
            .iter()
            .any(|known| known == &provider.provider)
        {
            provider_order.push(provider.provider.clone());
        }
    }

    // A caller is covered only when a different configured provider can
    // currently accept traffic. This keeps the current provider from being
    // counted as its own fallback and weights the result by each caller's
    // observed request volume rather than by an unweighted caller average.
    #[derive(Default)]
    struct FallbackCoverage {
        caller_count: u64,
        caller_request_count: u64,
        callers_with_healthy_fallback: u64,
        caller_requests_with_healthy_fallback: u64,
    }
    let healthy_provider_ids: std::collections::HashSet<&str> = configured_providers
        .iter()
        .filter(|provider| provider_is_healthy(provider))
        .filter_map(|provider| provider.get("provider_id").and_then(Value::as_str))
        .collect();
    let mut fallback_coverage: std::collections::HashMap<String, FallbackCoverage> =
        std::collections::HashMap::new();
    for caller in summarize_route_callers(route_logs, configured_providers) {
        let Some(provider) = caller.current_provider else {
            continue;
        };
        if !provider_order.iter().any(|known| known == &provider) {
            provider_order.push(provider.clone());
        }
        let coverage = fallback_coverage.entry(provider.clone()).or_default();
        coverage.caller_count += 1;
        coverage.caller_request_count += caller.request_count;
        if healthy_provider_ids
            .iter()
            .any(|candidate| *candidate != provider.as_str())
        {
            coverage.callers_with_healthy_fallback += 1;
            coverage.caller_requests_with_healthy_fallback += caller.request_count;
        }
    }

    let providers: Vec<RouterProviderTraffic> = provider_order
        .into_iter()
        .map(|provider| {
            let provider_request_count = health_by_provider
                .get(provider.as_str())
                .map(|summary| summary.request_count)
                .unwrap_or(0);
            let traffic_share_pct = if request_count > 0 {
                ((provider_request_count as f64 / request_count as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            let coverage = fallback_coverage.remove(&provider).unwrap_or_default();
            let callers_without_healthy_fallback = coverage
                .caller_count
                .saturating_sub(coverage.callers_with_healthy_fallback);
            let caller_requests_without_healthy_fallback = coverage
                .caller_request_count
                .saturating_sub(coverage.caller_requests_with_healthy_fallback);
            RouterProviderTraffic {
                provider,
                request_count: provider_request_count,
                traffic_share_pct,
                caller_count: coverage.caller_count,
                caller_request_count: coverage.caller_request_count,
                callers_with_healthy_fallback: coverage.callers_with_healthy_fallback,
                caller_requests_with_healthy_fallback: coverage
                    .caller_requests_with_healthy_fallback,
                callers_without_healthy_fallback,
                caller_requests_without_healthy_fallback,
                healthy_fallback_coverage_pct: if coverage.caller_request_count > 0 {
                    ((coverage.caller_requests_with_healthy_fallback as f64
                        / coverage.caller_request_count as f64)
                        * 1000.0)
                        .round()
                        / 10.0
                } else {
                    0.0
                },
            }
        })
        .collect();
    let dominant_provider = providers
        .iter()
        .max_by_key(|provider| provider.request_count)
        .filter(|_| request_count > 0)
        .map(|provider| RouterProviderConcentration {
            provider: provider.provider.clone(),
            request_count: provider.request_count,
            traffic_share_pct: provider.traffic_share_pct,
            risk_threshold_pct: ROUTER_TRAFFIC_CONCENTRATION_WARNING_PCT,
            concentration_risk: provider.traffic_share_pct
                >= ROUTER_TRAFFIC_CONCENTRATION_WARNING_PCT,
        });
    let concentrated_provider = dominant_provider
        .as_ref()
        .filter(|provider| provider.concentration_risk)
        .map(|provider| provider.provider.clone());

    RouterTrafficSummary {
        request_count,
        success_rate_pct: if request_count > 0 {
            ((success_count as f64 / request_count as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        },
        avg_latency_ms: if latency_sample_count > 0 {
            latency_total_ms / latency_sample_count
        } else {
            0
        },
        providers,
        concentration_threshold_pct: ROUTER_TRAFFIC_CONCENTRATION_WARNING_PCT,
        concentration_warning: dominant_provider
            .as_ref()
            .is_some_and(|provider| provider.concentration_risk),
        dominant_provider,
        concentrated_provider,
    }
}

/// A provider whose most recent actual route attempt exceeded the Router
/// latency budget. Skipped attempts never enter this summary because no route
/// request reached that provider.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderLatencyBudgetBreach {
    pub provider: String,
    /// The shared Router threshold that this latest observation exceeded. Keep
    /// it on the provider record so provider projections can render without
    /// separately interpreting the enclosing summary.
    pub budget_ms: u64,
    pub observed_latency_ms: u64,
}

/// The Router latency-budget state, calculated from the same bounded route-log
/// window used by the other Router summaries.
#[derive(Debug, Clone, Serialize)]
pub struct RouterLatencyBudgetSummary {
    pub budget_ms: u64,
    pub breach_count: u64,
    pub affected_providers: Vec<ProviderLatencyBudgetBreach>,
}

/// The compact live availability state for the configured Router providers.
/// A provider is healthy when it is enabled and can currently accept a route.
#[derive(Debug, Clone, Serialize)]
pub struct RouterAvailabilitySummary {
    pub total_providers: u64,
    pub healthy_providers: u64,
    pub unhealthy_providers: u64,
}

/// The best currently usable provider from the existing provider and route-log
/// telemetry. This is a read-time projection; it adds no Router schema state.
#[derive(Debug, Clone, Serialize)]
pub struct RouterRecommendation {
    pub provider_id: Option<String>,
    pub display_name: Option<String>,
    pub health: String,
    pub success_rate_pct: Option<f64>,
    pub avg_latency_ms: Option<u64>,
    pub sample_size: u64,
    pub rationale: String,
}

fn provider_is_healthy(provider: &Value) -> bool {
    matches!(
        provider_readiness(provider, &now_rfc3339()),
        OperationalReadiness::Ready
    )
}

/// Classify one configured provider using its current availability and the
/// already-loaded bounded Router telemetry. This read-time projection is the
/// shared API contract for provider rows, fleet totals, and UI filters.
pub fn provider_health_state(
    provider: &Value,
    telemetry: Option<&ProviderHealthSummary>,
) -> &'static str {
    if !provider_is_healthy(provider) {
        return "unavailable";
    }
    let Some(telemetry) = telemetry else {
        return "degraded";
    };
    if telemetry.request_count == 0
        || telemetry.recovery_state == "at_risk"
        || telemetry.consecutive_failure_streak > 0
        || telemetry.success_rate_slo_breached
        || telemetry.latency_slo_breached
    {
        "degraded"
    } else {
        "healthy"
    }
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

/// Summarize the current Router eligibility from the provider records already
/// loaded for an overview response. This intentionally follows dispatch: only
/// enabled providers with usable auth or credits are healthy.
pub fn summarize_router_availability(providers: &[Value]) -> RouterAvailabilitySummary {
    let total_providers = providers.len() as u64;
    let healthy_providers = providers
        .iter()
        .filter(|provider| provider_is_healthy(provider))
        .count() as u64;

    RouterAvailabilitySummary {
        total_providers,
        healthy_providers,
        unhealthy_providers: total_providers.saturating_sub(healthy_providers),
    }
}

/// Recommend the healthiest configured provider using the telemetry already
/// read for the Router overview. Healthy providers rank by success rate
/// descending, average latency ascending, then provider ID ascending so equal
/// telemetry always produces the same recommendation.
pub fn recommend_healthiest_provider(
    providers: &[Value],
    route_logs: &[Value],
) -> RouterRecommendation {
    let metrics: std::collections::HashMap<String, ProviderHealthSummary> =
        summarize_provider_health(route_logs)
            .into_iter()
            .map(|summary| (summary.provider.clone(), summary))
            .collect();

    let mut candidates: Vec<(&Value, Option<&ProviderHealthSummary>)> = providers
        .iter()
        .filter(|provider| provider_is_healthy(provider))
        .map(|provider| {
            let provider_id = provider
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            (provider, metrics.get(provider_id))
        })
        .filter(|(provider, _)| {
            provider
                .get("provider_id")
                .and_then(Value::as_str)
                .is_some_and(|provider_id| !provider_id.is_empty())
        })
        .collect();

    candidates.sort_by(
        |(left_provider, left_metrics), (right_provider, right_metrics)| {
            let left_success = left_metrics
                .map(|value| value.success_rate_pct)
                .unwrap_or(0.0);
            let right_success = right_metrics
                .map(|value| value.success_rate_pct)
                .unwrap_or(0.0);
            let left_latency = left_metrics
                .filter(|value| value.request_count > 0)
                .map(|value| value.avg_latency_ms)
                .unwrap_or(u64::MAX);
            let right_latency = right_metrics
                .filter(|value| value.request_count > 0)
                .map(|value| value.avg_latency_ms)
                .unwrap_or(u64::MAX);
            let left_id = left_provider
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let right_id = right_provider
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");

            right_success
                .total_cmp(&left_success)
                .then_with(|| left_latency.cmp(&right_latency))
                .then_with(|| left_id.cmp(right_id))
        },
    );

    let Some((provider, metric)) = candidates.into_iter().next() else {
        return RouterRecommendation {
            provider_id: None,
            display_name: None,
            health: "no_healthy_provider".to_string(),
            success_rate_pct: None,
            avg_latency_ms: None,
            sample_size: 0,
            rationale: "No enabled provider currently has usable auth or credits.".to_string(),
        };
    };

    let provider_id = provider
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let display_name = provider
        .get("display_name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&provider_id)
        .to_string();
    let sample_size = metric.map(|value| value.request_count).unwrap_or(0);
    let success_rate_pct = metric.map(|value| value.success_rate_pct);
    let avg_latency_ms = metric
        .filter(|value| value.request_count > 0)
        .map(|value| value.avg_latency_ms);
    let rationale = if sample_size == 0 {
        "Healthy now; no recent route samples. Healthy providers rank by success rate, latency, then provider ID."
            .to_string()
    } else {
        format!(
            "Healthy now; ranked by {:.1}% success rate, {}ms average latency, then provider ID.",
            success_rate_pct.unwrap_or(0.0),
            avg_latency_ms.unwrap_or(0),
        )
    };

    RouterRecommendation {
        provider_id: Some(provider_id),
        display_name: Some(display_name),
        health: "healthy".to_string(),
        success_rate_pct,
        avg_latency_ms,
        sample_size,
        rationale,
    }
}

/// Return providers whose newest observed route latency exceeds the Router
/// budget. Route logs are newest first, and attempts are oldest first within a
/// route, so reversing attempts yields each provider's latest observation.
pub fn summarize_latency_budget_breaches(route_logs: &[Value]) -> RouterLatencyBudgetSummary {
    let mut observed = std::collections::HashSet::new();
    let mut affected_providers = Vec::new();

    for log in route_logs {
        let attempts_json = log
            .get("attempts_json")
            .and_then(|value| value.as_str())
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        for attempt in attempts.iter().rev() {
            let provider = attempt
                .get("provider")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let outcome = attempt
                .get("outcome")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            if provider.is_empty() || outcome.starts_with("skipped_") || observed.contains(provider)
            {
                continue;
            }
            let Some(observed_latency_ms) = attempt.get("latency_ms").and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
            }) else {
                continue;
            };
            observed.insert(provider.to_string());
            if observed_latency_ms > ROUTER_LATENCY_BUDGET_MS {
                affected_providers.push(ProviderLatencyBudgetBreach {
                    provider: provider.to_string(),
                    budget_ms: ROUTER_LATENCY_BUDGET_MS,
                    observed_latency_ms,
                });
            }
        }
    }

    RouterLatencyBudgetSummary {
        budget_ms: ROUTER_LATENCY_BUDGET_MS,
        breach_count: affected_providers.len() as u64,
        affected_providers,
    }
}

/// Collect bounded provider failure and recovery state from the route-log window
/// already read for the Router view. Only genuine dial results count: skipped legs
/// never dialed the provider, and the newest successful result clears its streak.
pub fn summarize_provider_failures(route_logs: &[Value]) -> Vec<ProviderFailureSummary> {
    struct Stat {
        failure_count: u64,
        latest_reason: Option<String>,
        consecutive_failure_streak: u64,
        recovery_state: String,
        recovery_determined: bool,
    }

    let mut order = Vec::new();
    let mut stats: std::collections::HashMap<String, Stat> = std::collections::HashMap::new();

    for log in route_logs {
        let attempts_json = log
            .get("attempts_json")
            .and_then(|v| v.as_str())
            .unwrap_or("[]");
        let attempts: Vec<Value> = serde_json::from_str(attempts_json).unwrap_or_default();
        // Route logs are newest-first, while attempts within a route are recorded
        // oldest-first. Reverse the attempts so the derived state starts from the
        // latest real provider result.
        for a in attempts.iter().rev() {
            let pid = a.get("provider").and_then(|v| v.as_str()).unwrap_or("");
            if pid.is_empty() {
                continue;
            }
            let outcome = a.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
            if outcome.is_empty() || outcome.starts_with("skipped_") {
                continue;
            }
            if !stats.contains_key(pid) {
                order.push(pid.to_string());
            }
            let entry = stats.entry(pid.to_string()).or_insert_with(|| Stat {
                failure_count: 0,
                latest_reason: None,
                consecutive_failure_streak: 0,
                recovery_state: "recovered".to_string(),
                recovery_determined: false,
            });
            if outcome == "ok" {
                // The newest success ends any older run of failures. Once this
                // boundary is found, older attempts cannot change live state.
                entry.recovery_determined = true;
                continue;
            }
            entry.failure_count += 1;
            if entry.latest_reason.is_none() {
                let reason = a
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .filter(|r| !r.is_empty())
                    .unwrap_or(outcome)
                    .to_string();
                entry.latest_reason = Some(reason);
            }
            if !entry.recovery_determined {
                entry.consecutive_failure_streak += 1;
                entry.recovery_state = "at_risk".to_string();
            }
        }
    }

    order
        .into_iter()
        .filter_map(|pid| {
            stats.remove(&pid).map(|s| ProviderFailureSummary {
                provider: pid,
                recent_failure_count: s.failure_count,
                recent_failure_reason: s.latest_reason,
                consecutive_failure_streak: s.consecutive_failure_streak,
                recovery_state: s.recovery_state,
            })
        })
        .collect()
}

/// Combine the existing route and failure summaries into the Router API's
/// provider-health detail. The returned order follows recent route activity.
pub fn summarize_provider_health(route_logs: &[Value]) -> Vec<ProviderHealthSummary> {
    let failures: std::collections::HashMap<String, ProviderFailureSummary> =
        summarize_provider_failures(route_logs)
            .into_iter()
            .map(|summary| (summary.provider.clone(), summary))
            .collect();

    summarize_provider_routes(route_logs)
        .into_iter()
        .map(|metrics| {
            let failure = failures.get(&metrics.provider);
            let success_rate_headroom_pct_points =
                ((metrics.success_rate_pct - ROUTER_SUCCESS_RATE_BUDGET_PCT) * 10.0).round() / 10.0;
            let success_rate_slo_breached =
                metrics.request_count > 0 && metrics.success_rate_pct < ROUTER_SUCCESS_RATE_BUDGET_PCT;
            let latency_headroom_ms = ROUTER_LATENCY_BUDGET_MS as i64 - metrics.avg_latency_ms as i64;
            let latency_slo_breached =
                metrics.latency_sample_count > 0 && metrics.avg_latency_ms > ROUTER_LATENCY_BUDGET_MS;
            let slo_breach_cause = match (success_rate_slo_breached, latency_slo_breached) {
                (true, true) => Some(format!(
                    "Success rate {:.1}% is below the {:.0}% budget and average latency {}ms exceeds the {}ms budget",
                    metrics.success_rate_pct,
                    ROUTER_SUCCESS_RATE_BUDGET_PCT,
                    metrics.avg_latency_ms,
                    ROUTER_LATENCY_BUDGET_MS,
                )),
                (true, false) => Some(format!(
                    "Success rate {:.1}% is below the {:.0}% budget",
                    metrics.success_rate_pct, ROUTER_SUCCESS_RATE_BUDGET_PCT,
                )),
                (false, true) => Some(format!(
                    "Average latency {}ms exceeds the {}ms budget",
                    metrics.avg_latency_ms, ROUTER_LATENCY_BUDGET_MS,
                )),
                (false, false) => None,
            };
            ProviderHealthSummary {
                provider: metrics.provider,
                request_count: metrics.request_count,
                success_count: metrics.success_count,
                success_rate_pct: metrics.success_rate_pct,
                latency_sample_count: metrics.latency_sample_count,
                latency_total_ms: metrics.latency_total_ms,
                avg_latency_ms: metrics.avg_latency_ms,
                last_request_at: metrics.last_request_at,
                recent_failure_count: failure.map(|value| value.recent_failure_count).unwrap_or(0),
                recent_failure_reason: failure.and_then(|value| value.recent_failure_reason.clone()),
                consecutive_failure_streak: failure
                    .map(|value| value.consecutive_failure_streak)
                    .unwrap_or(0),
                recovery_state: failure
                    .map(|value| value.recovery_state.clone())
                    .unwrap_or_else(|| "recovered".to_string()),
                success_rate_slo_budget_pct: ROUTER_SUCCESS_RATE_BUDGET_PCT,
                success_rate_headroom_pct_points,
                success_rate_slo_breached,
                latency_slo_budget_ms: ROUTER_LATENCY_BUDGET_MS,
                latency_headroom_ms,
                latency_slo_breached,
                slo_breach_cause,
            }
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
        fast_model: "gemini-3.8-flash-medium",
        normal_model: "gemini-4-carbon-medium",
        hard_model: "gemini-4-neon-high",
        auth_source: "antigravity-session",
    },
    ProviderSeed {
        id: "grok",
        display_name: "Grok Build (xAI Usage Balance)",
        rank: 4,
        fast_model: "grok-4.7-build-fast",
        normal_model: "grok-4.6",
        hard_model: "grok-4.6",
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

static CODEX_CATALOG: std::sync::Mutex<Option<(Instant, Vec<CodexModel>)>> =
    std::sync::Mutex::new(None);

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

fn normalize_model_choice(choice: &str) -> String {
    let v = choice.trim();
    if v.eq_ignore_ascii_case(AUTO_MODEL) {
        AUTO_MODEL.to_string()
    } else {
        v.to_string()
    }
}

/// Interpret a new owner input, never a stored migration default. A named model
/// from LEGACY_SEEDED_MODELS is still an explicit pin when chosen again.
pub fn is_auto_model_choice(choice: &str) -> bool {
    choice.trim().eq_ignore_ascii_case(AUTO_MODEL)
}

fn store_model_choice(record: &mut Value, tier: &str, choice: &str) {
    if choice.trim().is_empty() {
        return;
    }
    let key = tier_model_key(tier);
    record[key] = json!(normalize_model_choice(choice));
    record[format!("{key}_mode")] = json!(if is_auto_model_choice(choice) {
        "auto"
    } else {
        "pinned"
    });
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

/// True when a `codex debug models` entry is a user-selectable model: either
/// `visibility == "list"` or a tiered `gpt-<version>-{luna,terra,sol}` model
/// in the account's accessible catalog (`codex debug models` marks `terra` and
/// `sol` hidden from the TUI picker while serving them on CLI/API).
pub fn codex_model_selectable(m: &CodexModel) -> bool {
    m.listed
        || matches!(
            parse_codex_slug(&m.slug),
            Some((_, "luna" | "terra" | "sol"))
        )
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
    if let Ok(guard) = CODEX_CATALOG.lock() {
        if let Some((at, models)) = guard.as_ref() {
            let ttl = if models.is_empty() {
                CODEX_CATALOG_RETRY
            } else {
                CODEX_CATALOG_TTL
            };
            if at.elapsed() < ttl {
                return models.clone();
            }
        }
    }
    let models = fetch_codex_catalog().await;
    if let Ok(mut guard) = CODEX_CATALOG.lock() {
        *guard = Some((Instant::now(), models.clone()));
    }
    models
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
    if !stored_model_is_auto(provider_id, tier, record) {
        return record[tier_model_key(tier)]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if provider_id == "codex" {
        if let Some(m) = newest_codex_model(&codex_catalog().await, tier) {
            return m;
        }
    }
    fallback_model(provider_id, tier)
}

#[derive(Clone)]
pub struct AgentRouter {
    pub db: LastDbClient,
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

fn provider_readiness(provider: &Value, now: &str) -> OperationalReadiness {
    let status = provider["credit_status"].as_str().unwrap_or("auth_ready");
    let status_label = truncate_clean(status, 80);
    let unavailable = |reason: String| OperationalReadiness::Unavailable { reason };
    if provider["enabled"].as_str() == Some("false") || status == "disabled" {
        return unavailable("Provider is disabled by its owner".into());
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

fn apply_enabled_override(rec: &mut Value, enabled: bool, custom_note: Option<&str>) {
    let prev_note = rec
        .get("remaining_note")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if enabled {
        rec["enabled"] = json!("true");
        if rec.get("credit_status").and_then(Value::as_str) == Some("disabled") {
            rec["credit_status"] = json!("auth_ready");
        }
        let next_note = match custom_note.map(str::trim).filter(|s| !s.is_empty()) {
            Some(custom) => {
                let clean = strip_manual_disabled_tag(custom);
                if clean.is_empty() {
                    "Enabled by Founder".to_string()
                } else {
                    clean
                }
            }
            None => {
                let clean = strip_manual_disabled_tag(&prev_note);
                if clean.is_empty() || clean == "Disabled by Founder" {
                    "Enabled by Founder".to_string()
                } else {
                    clean
                }
            }
        };
        rec["remaining_note"] = json!(next_note);
    } else {
        rec["enabled"] = json!("false");
        rec["remaining_note"] = json!(stamp_manual_disabled_tag(&prev_note, custom_note));
    }
}

impl AgentRouter {
    pub fn new(db: LastDbClient) -> Self {
        Self { db }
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
    /// provider they need, preserving every existing user choice unchanged.
    async fn ensure_operational_codex(&self) -> Result<(), LastDbError> {
        if self
            .db
            .read_keys(&[(SCHEMA_PROVIDER_CREDIT, "codex", None)])
            .await?
            .into_iter()
            .any(|record| record.is_some())
        {
            return Ok(());
        }
        let seed = seed_for("codex").expect("Codex provider seed");
        let binary_path = resolve_binary_path(seed.id).unwrap_or_default();
        let record = provider_seed_record(seed, &binary_path, &now_rfc3339());
        match self
            .db
            .write_list(vec![Write::create(
                SCHEMA_PROVIDER_CREDIT,
                Key::hash(seed.id),
                record,
            )])
            .await
        {
            Ok(_) => Ok(()),
            // Another session won the conditional create. Never replace its model,
            // enabled flag, or health state with defaults.
            Err(error) if error.is_conflict() => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn refresh_zero_token_auth(&self) -> Result<(), LastDbError> {
        let rows = self.list_providers().await?;
        let now = now_rfc3339();

        for row in rows {
            let pid = row
                .get("provider_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if pid.is_empty() {
                continue;
            }
            let (bin_path, auth_ok, auth_note) = check_provider_auth_zero_token(&pid).await;
            let has_bin = !bin_path.is_empty();

            self.db
                .upsert_with(SCHEMA_PROVIDER_CREDIT, &pid, None, |existing| {
                    let mut rec = existing
                        .map(|e| e.record.clone())
                        .unwrap_or_else(|| json!({}));
                    let cur_status = rec["credit_status"]
                        .as_str()
                        .unwrap_or("auth_ready")
                        .to_string();
                    let cooldown = rec["cooldown_until"].as_str().unwrap_or("");
                    let cooldown_expired = has_health_backoff(&cur_status)
                        && parse_rfc3339_secs(cooldown).is_some()
                        && cooldown <= now.as_str();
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
                    } else if cooldown_expired
                        || cur_status == "missing_binary"
                        || cur_status == "auth_error"
                    {
                        rec["credit_status"] = json!("auth_ready");
                        rec["cooldown_until"] = json!("");
                        rec["remaining_note"] = json!(preserved_note(&auth_note));
                    }
                    if pid == "agy" && should_auto_enable_agy(&rec, has_bin && auth_ok) {
                        rec["enabled"] = json!("true");
                    }
                    rec
                })
                .await?;
        }
        Ok(())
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
                && has_health_backoff(&status)
            {
                obj["credit_status"] = json!("auth_ready");
                obj["cooldown_until"] = json!("");
                obj["remaining_note"] = json!(preserve_manual_disabled_tag(
                    &obj,
                    "Cooldown elapsed · ready to retry"
                ));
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

    /// `list_providers` plus `<tier>_model_effective` (the model a call would
    /// use now) and `<tier>_model_auto` for each tier. Read-only: these extra
    /// fields are not stored.
    pub async fn list_providers_detailed(&self) -> Result<Vec<Value>, LastDbError> {
        let mut providers = self.list_providers().await?;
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
        Ok(providers)
    }

    /// Returns `true` when the `#1` ranked enabled provider is unavailable or
    /// cooling down, or when fewer than 2 enabled providers are currently ready
    /// (`has_credits` / `auth_ready` and not in cooldown).
    pub async fn is_under_quota_pressure(&self) -> bool {
        let Ok(providers) = self.list_providers().await else {
            return true;
        };
        let enabled: Vec<&Value> = providers
            .iter()
            .filter(|p| p.get("enabled").and_then(Value::as_str).unwrap_or("true") == "true")
            .collect();

        let Some(primary) = enabled.first() else {
            return true;
        };

        if !provider_is_healthy(primary) {
            return true;
        }

        let ready_enabled_count = enabled.iter().filter(|p| provider_is_healthy(p)).count();

        ready_enabled_count < 2
    }

    pub async fn list_route_logs(&self, limit: usize) -> Result<Vec<Value>, LastDbError> {
        let recs = self
            .db
            .read_range(SCHEMA_ROUTE_LOG, "ROUTES", None, None, limit)
            .await?;
        Ok(recs.into_iter().map(|r| r.record).collect())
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

        let fast_model = effective_model(provider_id, "fast", &cur.record).await;
        let prompt = "Reply with the exact single word READY and nothing else.";

        let t0 = Instant::now();
        let exec_res =
            invoke_provider_cli(provider_id, &fast_model, prompt, None, false, 35_000).await;
        let elapsed_ms = t0.elapsed().as_millis() as u64;

        let updated = match exec_res {
            Ok(reply) => {
                self.record_provider_success(
                    provider_id,
                    elapsed_ms,
                    &format!(
                        "Live credit probe OK via `{}` ({}ms)",
                        fast_model, elapsed_ms
                    ),
                )
                .await?;
                self.write_route_log(
                    "ROUTER_PROBE",
                    "fast",
                    provider_id,
                    &fast_model,
                    "ok",
                    elapsed_ms,
                    &[json!({
                        "provider": provider_id,
                        "model": fast_model,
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
                    "fast",
                    provider_id,
                    &fast_model,
                    "probe_failed",
                    elapsed_ms,
                    &[json!({
                        "provider": provider_id,
                        "model": fast_model,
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

    /// Route an LLM request through the priority-ordered providers that currently have credits.
    /// Automatically fails over mid-request if a provider hits quota/rate-limit/auth failure!
    pub async fn dispatch(
        &self,
        caller_agent: &str,
        tier: &str,
        prompt: &str,
        timeout_ms: u64,
    ) -> Result<RouteResult, LastDbError> {
        let caller_records = self
            .db
            .read_keys(&[
                (SCHEMA_AGENT_STATE, caller_agent, None),
                (SCHEMA_AGENT_REGISTRY, caller_agent, None),
            ])
            .await?;
        if caller_records
            .iter()
            .flatten()
            .any(|row| crate::agent_tools::is_managed_agent(&row.record))
        {
            return Err(LastDbError {
                status: 409,
                code: "managed_agent_route".into(),
                message: "Managed agents require their scoped operational runner".into(),
                index: None,
                reason: None,
            });
        }
        self.dispatch_in_dir(caller_agent, tier, prompt, None, false, timeout_ms)
            .await
    }

    async fn operational_provider_admission(
        &self,
    ) -> Result<(Option<Value>, OperationalReadiness), LastDbError> {
        self.ensure_operational_codex().await?;
        let provider = self
            .list_providers()
            .await?
            .into_iter()
            .find(|provider| provider["provider_id"].as_str() == Some("codex"));
        let mut readiness = provider.as_ref().map_or_else(
            || OperationalReadiness::Unavailable {
                reason: "The operational runner requires a configured Codex provider".into(),
            },
            |provider| provider_readiness(provider, &now_rfc3339()),
        );
        if matches!(&readiness, OperationalReadiness::Ready) {
            readiness = match crate::provider_host::readiness().await {
                Ok(host)
                    if host["matching_binary"].as_bool() == Some(true)
                        && host["accepting"].as_bool() == Some(true) =>
                {
                    OperationalReadiness::Ready
                }
                Ok(_) => OperationalReadiness::Cooldown {
                    wake_at: format_rfc3339_secs(now_epoch_secs() + 30),
                    reason: "The native provider host is draining or changing versions".into(),
                },
                Err(_) if crate::provider_host::configured() => OperationalReadiness::Cooldown {
                    wake_at: format_rfc3339_secs(now_epoch_secs() + 30),
                    reason: "The configured native provider host is temporarily unavailable".into(),
                },
                Err(_) => OperationalReadiness::Unavailable {
                    reason: "Install the native provider host before running an acting agent"
                        .into(),
                },
            };
        }
        Ok((provider, readiness))
    }

    /// Inspect admission before claiming a provider turn. Dispatch rechecks the
    /// same policy, so a racing health update is a definitive not-started refusal.
    pub async fn operational_readiness(&self) -> Result<OperationalReadiness, LastDbError> {
        self.operational_provider_admission()
            .await
            .map(|(_, readiness)| readiness)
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
    ) -> Result<RouteResult, LastDbError> {
        let (provider, readiness) =
            self.operational_provider_admission()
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
        let model = effective_model("codex", "normal", &provider).await;
        let started = Instant::now();
        let result = invoke_operational_codex(
            execution_role,
            &model,
            prompt,
            cwd,
            extra_env,
            cancel,
            timeout_ms,
        )
        .await;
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
                selected_provider: "codex".into(),
                selected_model: model,
                outcome: "cancelled".into(),
                reply,
                latency_ms: elapsed_ms,
                failover_occurred: false,
                attempts: Vec::new(),
            });
        }
        let attempts = vec![json!({
            "provider": "codex",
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
                "codex",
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
                .record_provider_failure("codex", elapsed_ms, &failure)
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
                .record_provider_success("codex", elapsed_ms, "Operational turn completed")
                .await;
        }
        Ok(RouteResult {
            route_id,
            selected_provider: "codex".into(),
            selected_model: model,
            outcome: outcome.into(),
            reply,
            latency_ms: elapsed_ms,
            failover_occurred: false,
            attempts,
        })
    }

    pub async fn dispatch_in_dir(
        &self,
        caller_agent: &str,
        tier: &str,
        prompt: &str,
        cwd: Option<&str>,
        write_access: bool,
        timeout_ms: u64,
    ) -> Result<RouteResult, LastDbError> {
        // Refuse before provider accounting or the legacy failover/reset path.
        // Existing provider processes keep running; future repairs must use the
        // scoped common runner and its native action policy.
        if write_access {
            return Err(LastDbError {
                status: 409,
                code: "legacy_execution_retired".into(),
                message: "New legacy acting turns are disabled; use the common agent runner with an explicit native project policy".into(),
                index: None,
                reason: None,
            });
        }
        let providers = self.list_providers().await?;
        let now = now_rfc3339();
        let start_all = Instant::now();

        let mut attempts: Vec<Value> = Vec::new();
        let mut failover_occurred = false;

        for p in &providers {
            let pid = p.get("provider_id").and_then(|v| v.as_str()).unwrap_or("");
            let enabled = p.get("enabled").and_then(|v| v.as_str()).unwrap_or("true") == "true";
            let status = p
                .get("credit_status")
                .and_then(|v| v.as_str())
                .unwrap_or("auth_ready");
            if !enabled {
                attempts.push(json!({
                    "provider": pid,
                    "outcome": "skipped_disabled",
                    "reason": "manually paused by operator",
                }));
                continue;
            }
            if status == "missing_binary" {
                attempts.push(json!({
                    "provider": pid,
                    "outcome": "skipped_missing",
                    "reason": "CLI binary missing",
                }));
                continue;
            }
            if status == "auth_error" {
                failover_occurred = true;
                attempts.push(json!({
                    "provider": pid,
                    "outcome": "skipped_auth_error",
                    "reason": p.get("last_error").and_then(|v| v.as_str()).unwrap_or("auth error"),
                }));
                continue;
            }
            match provider_readiness(p, &now) {
                OperationalReadiness::Ready => {}
                OperationalReadiness::Cooldown { reason, .. }
                | OperationalReadiness::Unavailable { reason } => {
                    failover_occurred = true;
                    attempts.push(json!({
                        "provider":pid,"outcome":format!("skipped_{status}"),"reason":reason,
                    }));
                    continue;
                }
            }

            let model = effective_model(pid, tier, p).await;

            let leg_t0 = Instant::now();
            match invoke_provider_cli(pid, &model, prompt, cwd, write_access, timeout_ms).await {
                Ok(reply) => {
                    let leg_ms = leg_t0.elapsed().as_millis() as u64;
                    let total_ms = start_all.elapsed().as_millis() as u64;
                    self.record_provider_success(
                        pid,
                        leg_ms,
                        &format!("Active · last call `{}` ({}ms)", model, leg_ms),
                    )
                    .await?;

                    attempts.push(json!({
                        "provider": pid,
                        "model": model,
                        "outcome": "ok",
                        "latency_ms": leg_ms,
                    }));

                    let outcome = if failover_occurred {
                        "failover_ok"
                    } else {
                        "ok"
                    };
                    let route_id = self
                        .write_route_log(
                            caller_agent,
                            tier,
                            pid,
                            &model,
                            outcome,
                            total_ms,
                            &attempts,
                            prompt,
                            &reply,
                        )
                        .await?;

                    if failover_occurred {
                        self.log_router_ledger(
                            "ROUTER_FAILOVER",
                            pid,
                            "attention",
                            &format!(
                                "Routed {} ({}) -> {}/{} in {}ms after credit/health failover",
                                caller_agent, tier, pid, model, total_ms
                            ),
                            json!({ "route_id": route_id, "attempts": attempts }),
                        )
                        .await;
                    }

                    return Ok(RouteResult {
                        route_id,
                        selected_provider: pid.to_string(),
                        selected_model: model,
                        outcome: outcome.to_string(),
                        reply,
                        latency_ms: total_ms,
                        failover_occurred,
                        attempts,
                    });
                }
                Err(fail) => {
                    let leg_ms = leg_t0.elapsed().as_millis() as u64;
                    let (reason, _) = self.record_provider_failure(pid, leg_ms, &fail).await?;
                    // If a writer leg failed mid-turn inside an isolated git worktree, clean partial dirty files before failing over!
                    if write_access {
                        if let Some(dir) = cwd {
                            reset_dirty_worktree(dir).await;
                        }
                    }
                    failover_occurred = true;
                    attempts.push(json!({
                        "provider": pid,
                        "model": model,
                        "outcome": failure_kind_tag(&fail),
                        "reason": reason,
                        "latency_ms": leg_ms,
                    }));
                }
            }
        }

        let total_ms = start_all.elapsed().as_millis() as u64;
        let route_id = self
            .write_route_log(
                caller_agent,
                tier,
                "none",
                "none",
                "all_exhausted",
                total_ms,
                &attempts,
                prompt,
                "All configured LLM providers are currently out of credits, rate-limited, or disabled.",
            )
            .await?;

        self.log_router_ledger(
            "ALL_PROVIDERS_EXHAUSTED",
            caller_agent,
            "rejected",
            "Every enabled LLM provider in the routing sequence failed or is out of credits",
            json!({ "route_id": route_id, "attempts": attempts }),
        )
        .await;

        Err(LastDbError {
            status: 503,
            code: "all_providers_exhausted".to_string(),
            message: "No enabled LLM provider currently has available credits/auth".to_string(),
            index: None,
            reason: None,
        })
    }

    pub async fn reorder(&self, ordered_ids: &[String]) -> Result<Vec<Value>, LastDbError> {
        let current = self.list_providers().await?;
        let mut final_order: Vec<String> = Vec::new();
        for id in ordered_ids {
            let trimmed = id.trim().to_string();
            if current
                .iter()
                .any(|p| p.get("provider_id").and_then(|v| v.as_str()) == Some(trimmed.as_str()))
                && !final_order.contains(&trimmed)
            {
                final_order.push(trimmed);
            }
        }
        for p in &current {
            if let Some(id) = p.get("provider_id").and_then(|v| v.as_str()) {
                let s = id.to_string();
                if !final_order.contains(&s) {
                    final_order.push(s);
                }
            }
        }

        for (idx, id) in final_order.iter().enumerate() {
            let rank = (idx + 1).to_string();
            self.db
                .upsert_with(SCHEMA_PROVIDER_CREDIT, id, None, |existing| {
                    let mut rec = existing
                        .map(|e| e.record.clone())
                        .unwrap_or_else(|| json!({}));
                    rec["priority_rank"] = json!(rank);
                    rec
                })
                .await?;
        }

        self.log_router_ledger(
            "ROUTER_ORDER_UPDATED",
            "ProviderCredit",
            "info",
            &format!("Updated LLM failover order: {}", final_order.join(" -> ")),
            json!({ "order": final_order }),
        )
        .await;

        self.list_providers().await
    }

    pub async fn update_provider(
        &self,
        provider_id: &str,
        action: &str,
        note: Option<String>,
        fast_model: Option<String>,
        normal_model: Option<String>,
        hard_model: Option<String>,
    ) -> Result<Value, LastDbError> {
        let now = now_rfc3339();
        let six_hours_later = format_rfc3339_secs(now_epoch_secs() + 6 * 3600);

        let (stored, _) = self
            .db
            .upsert_with(SCHEMA_PROVIDER_CREDIT, provider_id, None, |existing| {
                let mut rec = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({}));
                match action {
                    "enable" => {
                        apply_enabled_override(&mut rec, true, note.as_deref());
                    }
                    "disable" => {
                        apply_enabled_override(&mut rec, false, note.as_deref());
                    }
                    "mark_exhausted" => {
                        rec["credit_status"] = json!("exhausted");
                        rec["cooldown_until"] = json!(six_hours_later);
                        let base_note = note.clone().unwrap_or_else(|| {
                            "Marked out of credits by Founder (6h cooldown)".to_string()
                        });
                        rec["remaining_note"] =
                            json!(preserve_manual_disabled_tag(&rec, &base_note));
                    }
                    "mark_has_credits" => {
                        rec["enabled"] = json!("true");
                        rec["credit_status"] = json!("has_credits");
                        rec["cooldown_until"] = json!("");
                        rec["last_error"] = json!("");
                        let clean_note = strip_manual_disabled_tag(
                            note.as_deref().unwrap_or("Marked has credits by Founder"),
                        );
                        rec["remaining_note"] = json!(if clean_note.is_empty() {
                            "Marked has credits by Founder".to_string()
                        } else {
                            clean_note
                        });
                    }
                    "update_models" => {}
                    _ => {}
                }
                for (tier, choice) in [
                    ("fast", &fast_model),
                    ("normal", &normal_model),
                    ("hard", &hard_model),
                ] {
                    if let Some(choice) = choice {
                        store_model_choice(&mut rec, tier, choice);
                    }
                }
                rec["last_checked_at"] = json!(now);
                rec
            })
            .await?;

        self.log_router_ledger(
            "PROVIDER_STATE_UPDATED",
            provider_id,
            "info",
            &format!("Updated provider `{}` via action `{}`", provider_id, action),
            stored.record.clone(),
        )
        .await;

        Ok(stored.record)
    }

    async fn record_provider_success(
        &self,
        provider_id: &str,
        latency_ms: u64,
        note: &str,
    ) -> Result<(), LastDbError> {
        let now = now_rfc3339();
        self.db
            .upsert_with(SCHEMA_PROVIDER_CREDIT, provider_id, None, |existing| {
                let mut rec = existing
                    .map(|e| e.record.clone())
                    .unwrap_or_else(|| json!({}));
                let total = parse_u64_field(&rec, "total_calls") + 1;
                let succ = parse_u64_field(&rec, "success_calls") + 1;
                rec["credit_status"] = json!("has_credits");
                rec["cooldown_until"] = json!("");
                rec["last_error"] = json!("");
                if provider_id == "agy" && !is_manually_disabled(&rec) {
                    rec["enabled"] = json!("true");
                }
                rec["remaining_note"] = json!(preserve_manual_disabled_tag(&rec, note));
                rec["total_calls"] = json!(total.to_string());
                rec["success_calls"] = json!(succ.to_string());
                rec["last_latency_ms"] = json!(latency_ms.to_string());
                rec["last_checked_at"] = json!(now);
                rec
            })
            .await?;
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
                // A concurrent transient observation must not erase an actual
                // authentication or quota fence established by another call.
                let preserve_fence = matches!(fail, CallFailureKind::Transient(_))
                    && (matches!(status, "auth_error" | "missing_binary" | "disabled")
                        || (matches!(status, "exhausted" | "rate_limited")
                            && (parse_rfc3339_secs(previous_cooldown).is_none()
                                || previous_cooldown > now.as_str())));
                if !preserve_fence {
                    rec["credit_status"] = json!(new_status);
                    rec["cooldown_until"] = json!(cooldown);
                    rec["last_error"] = json!(summary);
                    rec["remaining_note"] = json!(preserve_manual_disabled_tag(&rec, &summary));
                }
                rec["total_calls"] = json!(total.to_string());
                rec["failover_count"] = json!(fails.to_string());
                rec["last_latency_ms"] = json!(latency_ms.to_string());
                rec["last_checked_at"] = json!(now);
                rec
            })
            .await?;

        // Use the winning conditional write's returned record, not a fresh
        // read: another model's success may immediately clear its cooldown.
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

/// Return the persisted lifetime request volume for one configured provider.
/// Route-health summaries intentionally use the bounded route-log window;
/// this total instead comes from the provider's existing `total_calls` field.
pub fn provider_request_total(provider: &Value) -> u64 {
    parse_u64_field(provider, "total_calls")
}

fn failure_kind_tag(f: &CallFailureKind) -> &'static str {
    match f {
        CallFailureKind::Exhausted(_) => "exhausted",
        CallFailureKind::RateLimited(_) => "rate_limited",
        CallFailureKind::AuthError(_) => "auth_error",
        CallFailureKind::Transient(_) => "transient_error",
    }
}

fn standard_path_env() -> String {
    let home = crate::config_env::home_dir();
    let cur = env::var("PATH").unwrap_or_default();
    format!(
        "{}/.cargo/bin:{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home, home, cur
    )
}

fn resolve_binary_path(provider_id: &str) -> Option<String> {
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
async fn resolve_claude_oauth_token() -> Option<String> {
    if let Ok(tok) = env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        if !tok.trim().is_empty() {
            return Some(tok.trim().to_string());
        }
    }
    let topo = crate::registry_catalog::local_topology();
    let (prog, extra_args): (String, Vec<String>) =
        if let Ok(raw_cmd) = env::var("LASTCORP_OAUTH_TOKEN_CMD") {
            let mut parts: Vec<String> = raw_cmd.split_whitespace().map(String::from).collect();
            if parts.is_empty() {
                return None;
            }
            let bin = parts.remove(0);
            (bin, parts)
        } else if !topo.oauth_token_cmd.is_empty() {
            let mut parts = topo.oauth_token_cmd;
            let bin = parts.remove(0);
            (bin, parts)
        } else if let Some(bin) = crate::registry_catalog::discover_secret_provider_cli() {
            (
                bin,
                vec!["get".to_string(), "claude-code-oauth-token".to_string()],
            )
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

async fn check_provider_auth_zero_token(provider_id: &str) -> (String, bool, String) {
    let Some(bin) = resolve_binary_path(provider_id) else {
        return (String::new(), false, "CLI binary missing".to_string());
    };

    match provider_id {
        "codex" => {
            let mut cmd = Command::new(&bin);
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
                if combined.to_ascii_lowercase().contains("logged in") {
                    return (
                        bin,
                        true,
                        "ChatGPT login verified · click Probe Credits to test live quota"
                            .to_string(),
                    );
                }
                return (bin, false, truncate_clean(&combined, 120));
            }
            (bin, true, "Installed".to_string())
        }
        "claude" => {
            let tok = resolve_claude_oauth_token().await;
            let mut cmd = Command::new(&bin);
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
                        bin,
                        true,
                        format!("{} · click Probe Credits to test live quota", src),
                    );
                }
                return (
                    bin,
                    false,
                    "Claude OAuth not logged in (check CLAUDE_CODE_OAUTH_TOKEN or local secret provider)"
                        .to_string(),
                );
            }
            (bin, tok.is_some(), "Claude CLI installed".to_string())
        }
        "agy" => (
            bin,
            true,
            "Antigravity CLI ready · click Probe Credits to test live quota".to_string(),
        ),
        "grok" => (
            bin,
            true,
            "Grok Build CLI ready · click Probe Credits to test live balance".to_string(),
        ),
        _ => (bin, true, "Ready".to_string()),
    }
}

async fn reset_dirty_worktree(dir: &str) {
    if let Err(e) =
        crate::config_env::refuse_install_tree(Path::new(dir), "git reset --hard / clean")
    {
        eprintln!("{}", e);
        return;
    }
    let mut r1 = Command::new("/usr/bin/git");
    r1.args(["-C", dir, "reset", "--hard", "HEAD"]);
    let _ = r1.output().await;
    let mut r2 = Command::new("/usr/bin/git");
    r2.args(["-C", dir, "clean", "-fd"]);
    let _ = r2.output().await;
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

fn disable_codex_connected_authority(command: &mut Command) {
    // Hosted app/plugin tools are separate from shell sandbox/network grants.
    // Disable their feature gates explicitly; ignoring user config and clearing
    // local MCP servers does not disable capabilities enabled by default.
    for feature in ["apps", "plugins", "remote_plugin"] {
        command.arg("--disable").arg(feature);
    }
}

async fn invoke_operational_codex(
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    cancel: tokio::sync::watch::Receiver<bool>,
    timeout_ms: u64,
) -> Result<OperationalReply, OperationalFailure> {
    crate::provider_host::invoke(
        execution_role,
        model,
        prompt,
        cwd,
        extra_env,
        cancel,
        timeout_ms,
    )
    .await
}

pub(crate) async fn invoke_local_operational_codex(
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    cancel: tokio::sync::watch::Receiver<bool>,
    timeout_ms: u64,
    outcome: &mut crate::provider_outcome::ProviderOutcome,
) -> Result<OperationalReply, OperationalFailure> {
    let result = invoke_tracked_operational_codex(
        execution_role,
        model,
        prompt,
        cwd,
        extra_env,
        cancel,
        timeout_ms,
        outcome,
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

async fn invoke_tracked_operational_codex(
    execution_role: AgentRole,
    model: &str,
    prompt: &str,
    cwd: &str,
    extra_env: &[(String, String)],
    mut cancel: tokio::sync::watch::Receiver<bool>,
    timeout_ms: u64,
    outcome: &mut crate::provider_outcome::ProviderOutcome,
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
    let bin = resolve_binary_path("codex").ok_or_else(|| {
        OperationalFailure::runtime("operational_turn_failed", "Codex CLI binary is missing")
    })?;
    let output = OperationalOutput::create()?;
    if crate::provider_host::actually_sandboxed().unwrap_or(true) {
        return Err(OperationalFailure::runtime(
            "provider_host_required",
            "The trusted provider launcher must run outside the app sandbox",
        ));
    }
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .current_dir(cwd)
        .env("PATH", standard_path_env())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // OpenAI authorization remains in the native Codex process. Its tools get
    // an OS-enforced profile that cannot read host credentials or app control.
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
    cmd.args([
        "-a",
        "never",
        "exec",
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
        "shell_environment_policy.ignore_default_excludes=true",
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
        // MCP calls use Codex's tool-routing host. This grants no registered
        // shell handler or filesystem write permission to the orchestrator.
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
        cmd.arg("-c").arg("web_search=\"disabled\"");
    } else {
        cmd.args(["--enable", "shell_tool", "--enable", "unified_exec"]);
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
    if let Some((_, tool)) = extra_env.iter().find(|(key, _)| key == "LASTCORP_TOOL_BIN") {
        filesystem.push(format!("{}=\"read\"", quoted(tool)));
    }
    if let Some(socket_parent) = extra_env
        .iter()
        .find(|(key, _)| key == "LASTCORP_CONTROL_SOCKET")
        .and_then(|(_, path)| Path::new(path).parent())
    {
        filesystem.push(format!(
            "{}=\"read\"",
            quoted(&socket_parent.display().to_string())
        ));
    }
    if let Some(data) = crate::provider_host::private_app_data() {
        filesystem.push(format!("{}=\"deny\"", quoted(&data.display().to_string())));
    }
    let control_socket = extra_env
        .iter()
        .find(|(key, _)| key == "LASTCORP_CONTROL_SOCKET")
        .ok_or_else(|| {
            OperationalFailure::runtime("provider_bridge_missing", "Scoped tool socket is required")
        })?;
    // A whole inline table preserves literal path keys; dotted CLI overrides
    // would incorrectly retain quote characters in paths on current Codex.
    for configuration in [
        "default_permissions=\"lastcorp-agent\"".to_string(),
        format!("permissions.lastcorp-agent.filesystem={{{}}}", filesystem.join(",")),
        "permissions.lastcorp-agent.network.enabled=true".to_string(),
        "features.network_proxy=true".to_string(),
        "permissions.lastcorp-agent.network.domains={\"*\"=\"allow\",\"localhost\"=\"deny\",\"127.0.0.1\"=\"deny\",\"::1\"=\"deny\",\"*.local\"=\"deny\"}".to_string(),
        format!("permissions.lastcorp-agent.network.unix_sockets={{{}=\"allow\"}}", quoted(&control_socket.1)),
        format!("projects={{{}={{trust_level=\"untrusted\"}}}}", quoted(cwd)),
    ] {
        cmd.arg("-c").arg(configuration);
    }
    cmd.arg("-o").arg(&output.reply).arg("-");
    let mut child = cmd.spawn().map_err(|_| {
        OperationalFailure::runtime(
            "operational_turn_failed",
            "Cannot start the operational Codex process",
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
    let input = prompt.as_bytes().to_vec();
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
                "Operational Codex turn timed out; progress preserved without replay",
            ));
        }
        Wait::Exited(Ok(status)) => status,
        Wait::Exited(Err(_)) => {
            return Err(OperationalFailure::runtime(
                "operational_turn_failed",
                "Cannot read the operational Codex exit status; progress preserved",
            ));
        }
    };
    if !status.success() {
        // Classify provider health without storing an arbitrary shell transcript.
        return Err(OperationalFailure::Provider(
            match classify_cli_failure(&String::from_utf8_lossy(&stderr), false) {
                Some(CallFailureKind::Exhausted(_)) => {
                    CallFailureKind::Exhausted("Operational Codex reports exhausted usage".into())
                }
                Some(CallFailureKind::RateLimited(_)) => {
                    CallFailureKind::RateLimited("Operational Codex reports a rate limit".into())
                }
                Some(CallFailureKind::AuthError(_)) => {
                    CallFailureKind::AuthError("Operational Codex authentication failed".into())
                }
                _ => CallFailureKind::Transient(format!(
                    "Operational Codex exited unsuccessfully ({status}); progress preserved"
                )),
            },
        ));
    }
    let file = tokio::fs::File::open(&output.reply).await.map_err(|_| {
        OperationalFailure::runtime(
            "operational_turn_failed",
            "Operational Codex did not produce a final reply",
        )
    })?;
    let mut reply = String::new();
    file.take(1024 * 1024 + 1)
        .read_to_string(&mut reply)
        .await
        .map_err(|_| {
            OperationalFailure::runtime(
                "operational_turn_failed",
                "Cannot read the operational final reply",
            )
        })?;
    if reply.len() > 1024 * 1024 || reply.trim().is_empty() {
        return Err(OperationalFailure::runtime(
            "operational_turn_failed",
            "Operational Codex returned an empty or oversized final reply",
        ));
    }
    Ok(OperationalReply::Completed(redact_operational_credentials(
        &strip_spinner_noise(reply.trim()),
        extra_env,
    )))
}

pub(crate) fn legacy_acting_admission() -> Result<(), LastDbError> {
    Err(LastDbError {
        status: 409,
        code: "legacy_execution_retired".into(),
        message: "New legacy acting turns are disabled; use the scoped common agent runner".into(),
        index: None,
        reason: None,
    })
}

async fn invoke_provider_cli(
    provider_id: &str,
    model: &str,
    prompt: &str,
    cwd: Option<&str>,
    write_access: bool,
    timeout_ms: u64,
) -> Result<String, CallFailureKind> {
    if write_access {
        return Err(CallFailureKind::Transient(
            "Legacy acting launches are disabled; use the scoped common agent runner".into(),
        ));
    }
    if !matches!(provider_id, "codex" | "claude") {
        return Err(CallFailureKind::Transient("This provider has no verified tool-less legacy mode; use the scoped common agent runner".into()));
    }
    let Some(bin) = resolve_binary_path(provider_id) else {
        return Err(CallFailureKind::Transient(format!(
            "binary for '{}' not found",
            provider_id
        )));
    };

    // A coding agent gets write access to its working directory: never an installed app tree.
    if let Some(dir) = cwd {
        if let Err(e) = crate::config_env::refuse_install_tree(Path::new(dir), "coding agent run") {
            return Err(CallFailureKind::Transient(e));
        }
    }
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
    cmd.current_dir(cwd.unwrap_or("/tmp"));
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
