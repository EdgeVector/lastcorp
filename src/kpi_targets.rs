use crate::company::CompanySupervisor;
use crate::company::WORK_ATTENTION_STALE_AFTER_SECS;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::probes::{probe_lastdb_apps, probe_papercuts, AppsSignal, PapercutSignal};
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const KPI_TARGETS_OWNER: &str = "CEO";
pub const KPI_TARGETS_DOC_SLUG: &str = "kpi-targets";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KpiTargets {
    pub max_open_p0_p1_papercuts: u64,
    pub max_unverified_fixed_papercuts: u64,
    pub max_open_p2_papercuts: u64,
    pub max_stalled_work_items: u64,
    pub max_synthetic_rsi_queue: u64,
    pub min_healthy_apps: u64,
}

impl Default for KpiTargets {
    fn default() -> Self {
        Self {
            max_open_p0_p1_papercuts: 0,
            max_unverified_fixed_papercuts: 25,
            max_open_p2_papercuts: 200,
            max_stalled_work_items: 0,
            max_synthetic_rsi_queue: 0,
            min_healthy_apps: 10,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct KpiTargetsUpdateReq {
    pub max_open_p0_p1_papercuts: Option<u64>,
    pub max_unverified_fixed_papercuts: Option<u64>,
    pub max_open_p2_papercuts: Option<u64>,
    pub max_stalled_work_items: Option<u64>,
    pub max_synthetic_rsi_queue: Option<u64>,
    pub min_healthy_apps: Option<u64>,
    pub actor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KpiRow {
    pub metric: String,
    pub actual: u64,
    pub target_desc: String,
    pub met: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KpiScorecard {
    pub evaluated_at: String,
    pub met_count: usize,
    pub total_count: usize,
    pub targets: KpiTargets,
    pub rows: Vec<KpiRow>,
    pub markdown_table: String,
}

pub fn parse_kpi_targets_doc(raw: Option<&str>) -> KpiTargets {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return KpiTargets::default();
    };
    if let Ok(parsed) = serde_json::from_str::<KpiTargets>(text) {
        return parsed;
    }
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end >= start {
            if let Ok(parsed) = serde_json::from_str::<KpiTargets>(&text[start..=end]) {
                return parsed;
            }
        }
    }
    KpiTargets::default()
}

pub async fn read_kpi_targets(db: &LastDbClient) -> Result<KpiTargets, LastDbError> {
    let keyed = db
        .read_keys(&[(
            SCHEMA_AGENT_DOC,
            KPI_TARGETS_OWNER,
            Some(KPI_TARGETS_DOC_SLUG),
        )])
        .await?;
    let raw = keyed
        .first()
        .and_then(|opt| opt.as_ref())
        .and_then(|rec| rec.record.get("body_markdown"))
        .and_then(Value::as_str);
    Ok(parse_kpi_targets_doc(raw))
}

pub fn evaluate_kpi_scorecard(
    targets: &KpiTargets,
    open_items: &[StoredRecord],
    papercuts: &PapercutSignal,
    apps: &AppsSignal,
) -> KpiScorecard {
    let now_secs = now_epoch_secs();
    let mut stalled_work_items = 0u64;
    let mut synthetic_rsi_queue = 0u64;

    for w in open_items {
        let iid = crate::work_index::item_id(w);
        let status = w
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if iid.starts_with("rsi-") && !matches!(status, "pr_open" | "executing") {
            synthetic_rsi_queue += 1;
        }
        let activity_at = w
            .record
            .get("updated_at")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| w.record.get("created_at").and_then(Value::as_str));
        let is_aging = activity_at
            .and_then(parse_rfc3339_secs)
            .is_some_and(|ts| now_secs.saturating_sub(ts) >= WORK_ATTENTION_STALE_AFTER_SECS);
        if status == "needs_attention"
            || status == "waiting_on_founder"
            || (status != "agent_paused" && is_aging)
        {
            stalled_work_items += 1;
        }
    }

    let papercut_ok = papercuts.probe_error.is_none();
    let open_p0_p1 = papercuts
        .open_p0_p1_total
        .max(papercuts.high_sev_items.len() as u64);
    let fixed_unverified = papercuts.fixed_unverified;
    let open_p2 = papercuts.open_p2_estimate;
    let healthy_apps = apps.active_healthy.len() as u64;
    let in_app_sandbox = std::env::var("LASTDB_IN_APP_SANDBOX").ok().as_deref() == Some("1");
    let sandbox_visible_target =
        (1 + crate::registry_catalog::self_declared_dependencies().len()) as u64;
    let effective_min_healthy_apps = if in_app_sandbox {
        targets.min_healthy_apps.min(sandbox_visible_target.max(1))
    } else {
        targets.min_healthy_apps
    };

    let rows = vec![
        KpiRow {
            metric: "Open P0/P1 Papercuts".to_string(),
            actual: open_p0_p1,
            target_desc: format!("<= {}", targets.max_open_p0_p1_papercuts),
            met: papercut_ok && open_p0_p1 <= targets.max_open_p0_p1_papercuts,
        },
        KpiRow {
            metric: "Unverified Fixed Papercuts".to_string(),
            actual: fixed_unverified,
            target_desc: format!("<= {}", targets.max_unverified_fixed_papercuts),
            met: papercut_ok && fixed_unverified <= targets.max_unverified_fixed_papercuts,
        },
        KpiRow {
            metric: "Open P2 Papercuts".to_string(),
            actual: open_p2,
            target_desc: format!("<= {}", targets.max_open_p2_papercuts),
            met: papercut_ok && open_p2 <= targets.max_open_p2_papercuts,
        },
        KpiRow {
            metric: "Stalled Work Items".to_string(),
            actual: stalled_work_items,
            target_desc: format!("<= {}", targets.max_stalled_work_items),
            met: stalled_work_items <= targets.max_stalled_work_items,
        },
        KpiRow {
            metric: "Synthetic RSI Queue".to_string(),
            actual: synthetic_rsi_queue,
            target_desc: format!("<= {}", targets.max_synthetic_rsi_queue),
            met: synthetic_rsi_queue <= targets.max_synthetic_rsi_queue,
        },
        KpiRow {
            metric: "Healthy LastDB Apps".to_string(),
            actual: healthy_apps,
            target_desc: format!(">= {}", effective_min_healthy_apps),
            met: apps.degraded.is_empty() && healthy_apps >= effective_min_healthy_apps,
        },
    ];

    let met_count = rows.iter().filter(|r| r.met).count();
    let total_count = rows.len();

    let mut table_lines = Vec::with_capacity(rows.len() + 2);
    table_lines.push("| KPI | Live Actual | Target | Status |".to_string());
    table_lines.push("| --- | ---: | --- | --- |".to_string());
    for row in &rows {
        let status_badge = if row.met { "PASS" } else { "GAP" };
        table_lines.push(format!(
            "| {} | {} | {} | {} |",
            row.metric, row.actual, row.target_desc, status_badge
        ));
    }

    KpiScorecard {
        evaluated_at: now_rfc3339(),
        met_count,
        total_count,
        targets: targets.clone(),
        rows,
        markdown_table: table_lines.join("\n"),
    }
}

pub async fn compute_kpi_scorecard(db: &LastDbClient) -> Result<KpiScorecard, LastDbError> {
    let (targets_res, open_items_res, papercuts, apps) = tokio::join!(
        read_kpi_targets(db),
        crate::work_index::open_items(db),
        probe_papercuts(),
        probe_lastdb_apps(),
    );
    let targets = targets_res?;
    let open_items = open_items_res?;
    Ok(evaluate_kpi_scorecard(
        &targets,
        &open_items,
        &papercuts,
        &apps,
    ))
}

pub async fn update_kpi_targets(
    sup: &CompanySupervisor,
    req: KpiTargetsUpdateReq,
) -> Result<KpiScorecard, LastDbError> {
    let mut targets = read_kpi_targets(&sup.db).await?;
    if let Some(v) = req.max_open_p0_p1_papercuts {
        targets.max_open_p0_p1_papercuts = v;
    }
    if let Some(v) = req.max_unverified_fixed_papercuts {
        targets.max_unverified_fixed_papercuts = v;
    }
    if let Some(v) = req.max_open_p2_papercuts {
        targets.max_open_p2_papercuts = v;
    }
    if let Some(v) = req.max_stalled_work_items {
        targets.max_stalled_work_items = v;
    }
    if let Some(v) = req.max_synthetic_rsi_queue {
        targets.max_synthetic_rsi_queue = v;
    }
    if let Some(v) = req.min_healthy_apps {
        targets.min_healthy_apps = v;
    }
    let actor = req
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("FOUNDER");
    let body = serde_json::to_string_pretty(&targets).unwrap_or_else(|_| "{}".to_string());
    sup.upsert_doc(
        KPI_TARGETS_OWNER,
        KPI_TARGETS_DOC_SLUG,
        "CEO — Company KPI Targets",
        "config",
        &body,
        actor,
    )
    .await?;

    compute_kpi_scorecard(&sup.db).await
}
