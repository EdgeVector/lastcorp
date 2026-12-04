use crate::company::CompanySupervisor;
use crate::lastdb::StoredRecord;
use crate::time_util::parse_rfc3339_secs;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// Active upstream cloud-incident correlation window (45 minutes).
const UPSTREAM_CLOUD_INCIDENT_WINDOW_SECS: u64 = 45 * 60;

type DeferredLedgerPairSet = HashSet<(String, String)>;

fn logged_deferred_pairs() -> &'static Mutex<DeferredLedgerPairSet> {
    static PAIRS: OnceLock<Mutex<DeferredLedgerPairSet>> = OnceLock::new();
    PAIRS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn normalize_domain_key(domain: &str) -> String {
    let d = domain.trim().to_ascii_lowercase();
    if matches!(
        d.as_str(),
        "lastcorp"
            | "last-corp"
            | "last-corp-rust"
            | "lastcorporation"
            | "edgevector/lastcorp"
            | "edgevector/last-corp"
            | "edgevector/last-corp-rust"
    ) {
        "edgevector/lastcorp".to_string()
    } else {
        d
    }
}

/// Parses RFC-3339 UTC timestamps with or without fractional seconds
/// (`YYYY-MM-DDTHH:MM:SSZ` or `YYYY-MM-DDTHH:MM:SS.mmmZ`).
fn parse_any_rfc3339_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Some(ts) = parse_rfc3339_secs(trimmed) {
        return Some(ts);
    }
    if trimmed.len() > 20 && trimmed.ends_with('Z') && trimmed.as_bytes().get(19) == Some(&b'.') {
        let fixed = format!("{}Z", &trimmed[..19]);
        return parse_rfc3339_secs(&fixed);
    }
    None
}

/// Returns the maximum number of concurrent `pr_open` WorkItems permitted for `domain`.
/// Only the two multi-subsystem monorepos (`EdgeVector/lastdb` and `EdgeVector/exemem-infra`)
/// allow up to `2` concurrent open PRs; every other repository is strict single-flight (`1`).
pub fn max_concurrent_prs_for_domain(domain: &str) -> usize {
    let norm = normalize_domain_key(domain);
    if norm == "edgevector/lastdb" || norm == "edgevector/exemem-infra" {
        2
    } else {
        1
    }
}

/// Returns `true` when `domain` is an upstream shared-cloud root-cause repository
/// (`EdgeVector/exemem-infra` or `EdgeVector/lastdb`).
pub fn is_upstream_cloud_root_repo(domain: &str) -> bool {
    let norm = normalize_domain_key(domain);
    norm == "edgevector/exemem-infra" || norm == "edgevector/lastdb"
}

/// Returns `true` when `domain` is a downstream consumer repository whose DEV qualification
/// workflows depend on the shared DEV cloud (`Exemem DEV relay`, cloud registration, backup reclaim).
pub fn is_downstream_cloud_consumer_repo(domain: &str) -> bool {
    let norm = normalize_domain_key(domain);
    matches!(
        norm.as_str(),
        "edgevector/homebrew-lastdb"
            | "edgevector/fold_db_website"
            | "edgevector/people"
            | "edgevector/lastdb-app-registry"
            | "edgevector/lastdb-browser"
    )
}

/// Triage priority rank for repositories (`0` highest -> `3` lowest) so upstream root-cause
/// repos (`exemem-infra`, `lastdb`) are always triaged and dispatched ahead of downstream
/// consumer repos (`homebrew-lastdb`, `fold_db_website`, `people`, `lastdb-app-registry`, `lastdb-browser`).
pub fn repo_triage_priority(domain: &str) -> u8 {
    let norm = normalize_domain_key(domain);
    if norm == "edgevector/exemem-infra" {
        0
    } else if norm == "edgevector/lastdb" {
        1
    } else if is_downstream_cloud_consumer_repo(&norm) {
        3
    } else {
        2
    }
}

/// Triage priority rank inferred from a `papercut list` TSV line or papercut slug.
pub fn papercut_line_or_slug_triage_rank(raw: &str) -> u8 {
    let lower = raw.trim().to_ascii_lowercase();
    let slug = lower.split_whitespace().next().unwrap_or(lower.as_str());

    if slug.starts_with("papercut-edgevector-exemem-infra-")
        || lower.contains("\texemem-infra-ci\t")
        || lower.contains("edgevector/exemem-infra")
    {
        return 0;
    }

    if slug.starts_with("papercut-edgevector-homebrew-lastdb-")
        || slug.starts_with("papercut-edgevector-fold-db-website-")
        || slug.starts_with("papercut-edgevector-people-")
        || slug.starts_with("papercut-edgevector-lastdb-app-registry-")
        || slug.starts_with("papercut-edgevector-lastdb-browser-")
        || lower.contains("\thomebrew-lastdb-ci\t")
        || lower.contains("\tfold_db_website-ci\t")
        || lower.contains("\tpeople-ci\t")
        || lower.contains("\tlastdb-app-registry-ci\t")
        || lower.contains("\tlastdb-browser-ci\t")
        || lower.contains("edgevector/homebrew-lastdb")
        || lower.contains("edgevector/fold_db_website")
        || lower.contains("edgevector/people")
        || lower.contains("edgevector/lastdb-app-registry")
        || lower.contains("edgevector/lastdb-browser")
    {
        return 3;
    }

    if slug.starts_with("papercut-edgevector-lastdb-")
        || lower.contains("\tlastdb-ci\t")
        || lower.contains("edgevector/lastdb")
    {
        return 1;
    }

    2
}

/// Extracts the normalized CI workflow name from a title shaped like
/// `[P1] <repo> <workflow> failed on main: <job>` (or `<repo> <workflow> failed on main: <job>`).
pub fn extract_ci_workflow_from_title(title: &str) -> Option<String> {
    let mut s = title.trim();
    if s.starts_with('[') {
        if let Some(close) = s.find(']') {
            s = s.get(close + 1..)?.trim_start();
        }
    }
    let lower = s.to_ascii_lowercase();
    let marker_idx = lower
        .find(" failed on main:")
        .or_else(|| lower.find(" failed on main"))?;
    let prefix = s.get(..marker_idx)?.trim();
    let wf_raw = match prefix.split_once(char::is_whitespace) {
        Some((first_tok, rest)) if first_tok.contains('/') => rest.trim(),
        _ => prefix,
    };
    let normalized = wf_raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Enforces per-repo worker execution & open-PR queue limits:
/// - Returns `false` when any open item on `domain` is currently `executing` or running in `sup.workers`.
/// - Returns `false` when `pr_open` items on `domain` reach `max_concurrent_prs_for_domain(domain)`.
/// - Even on monorepos with `cap = 2` (`lastdb`, `exemem-infra`), returns `false` when an existing
///   `pr_open` item on that domain already targets the exact same CI workflow extracted from `title`.
pub async fn can_dispatch_domain_now(
    sup: &CompanySupervisor,
    domain: &str,
    open_work: &[StoredRecord],
    candidate_title: &str,
) -> bool {
    let target = normalize_domain_key(domain);
    if target.is_empty() {
        return false;
    }
    let cap = max_concurrent_prs_for_domain(&target);
    let cand_wf = extract_ci_workflow_from_title(candidate_title);
    let mut pr_open_count = 0usize;

    for w in open_work {
        let w_dom = w
            .record
            .get("domain")
            .and_then(Value::as_str)
            .map(normalize_domain_key)
            .unwrap_or_default();
        if w_dom != target {
            continue;
        }
        let wid = crate::work_index::item_id(w);
        let status = w
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status == "executing" || sup.workers.is_running(wid).await {
            return false;
        }
        if status == "pr_open" {
            pr_open_count += 1;
            if pr_open_count >= cap {
                return false;
            }
            if let Some(ref wf) = cand_wf {
                let existing_title = w
                    .record
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if extract_ci_workflow_from_title(existing_title).as_deref() == Some(wf.as_str()) {
                    return false;
                }
            }
        }
    }

    pr_open_count < cap
}

/// Classifies shared DEV cloud failure symptoms into a canonical incident signature family:
/// - `"dev-relay-sharing"`
/// - `"dev-cloud-reclaim"`
/// - `"dev-cloud-registration"`
pub fn detect_shared_cloud_signature(title: &str, summary: &str) -> Option<&'static str> {
    let combined = format!("{} {}", title, summary).to_ascii_lowercase();

    if combined.contains("prove-dev-sharing")
        || combined.contains("dev sharing")
        || combined.contains("sharing on dev")
        || combined.contains("dev-sharing")
        || combined.contains("exemem dev relay")
        || combined.contains("exemem-dev-relay")
        || combined.contains("prove-dev-relay")
        || combined.contains("relay refused")
    {
        return Some("dev-relay-sharing");
    }

    if combined.contains("backup reclaim")
        || combined.contains("cloud reclaim")
        || combined.contains("grant renewal")
        || combined.contains("grant_renewal")
        || combined.contains("shared dev recovery")
    {
        return Some("dev-cloud-reclaim");
    }

    if combined.contains("cloud registration")
        || combined.contains("post-promotion qualification")
        || combined.contains("post-promotion release qualification")
        || combined.contains("dev-operations / qualify")
        || combined.contains("operations / qualify")
    {
        return Some("dev-cloud-registration");
    }

    None
}

fn is_active_upstream_deploy_or_relay_fix(
    up_domain: &str,
    up_title: &str,
    up_summary: &str,
    up_work_kind: &str,
) -> bool {
    if !is_upstream_cloud_root_repo(up_domain) {
        return false;
    }
    let combined = format!("{} {}", up_title, up_summary).to_ascii_lowercase();
    let is_high_sev = combined.contains("[p0]")
        || combined.contains("[p1]")
        || combined.contains("`p0`")
        || combined.contains("`p1`")
        || up_work_kind == "papercut_fix";
    if !is_high_sev {
        return false;
    }
    detect_shared_cloud_signature(up_title, up_summary).is_some()
        || combined.contains("deploy failed")
        || combined.contains(" exemem-infra deploy ")
        || combined.contains("relay")
        || combined.contains("cloud recovery")
        || combined.contains("prove-dev")
}

/// Checks whether a failure on a downstream consumer repo (`homebrew-lastdb`, `fold_db_website`,
/// `people`, `lastdb-app-registry`, `lastdb-browser`) matches a shared DEV cloud signature while
/// an active (`proposed` | `cto_review` | `active` | `executing` | `pr_open`) upstream root-cause
/// item on `EdgeVector/exemem-infra` or `EdgeVector/lastdb` was updated within the last 45 minutes.
///
/// Returns `Some((upstream_item_id, signature))` when execution should be held in `"active"`.
pub fn should_defer_downstream_cloud_symptom(
    domain: &str,
    title: &str,
    summary: &str,
    open_work: &[StoredRecord],
    now_epoch_secs: u64,
) -> Option<(String, String)> {
    if !is_downstream_cloud_consumer_repo(domain) {
        return None;
    }
    let sig = detect_shared_cloud_signature(title, summary)?;

    let mut best_match: Option<(u8, String)> = None;
    for w in open_work {
        let up_domain = w
            .record
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !is_upstream_cloud_root_repo(up_domain) {
            continue;
        }
        let status = w
            .record
            .get("work_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(
            status,
            "proposed" | "cto_review" | "active" | "executing" | "pr_open"
        ) {
            continue;
        }
        let up_ts = w
            .record
            .get("updated_at")
            .and_then(Value::as_str)
            .and_then(parse_any_rfc3339_secs)
            .or_else(|| {
                w.record
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(parse_any_rfc3339_secs)
            })
            .unwrap_or(0);
        if up_ts == 0 || now_epoch_secs.saturating_sub(up_ts) > UPSTREAM_CLOUD_INCIDENT_WINDOW_SECS {
            continue;
        }

        let up_title = w.record.get("title").and_then(Value::as_str).unwrap_or("");
        let up_summary = w
            .record
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("");
        let up_kind = w
            .record
            .get("work_kind")
            .and_then(Value::as_str)
            .unwrap_or("");

        let same_sig = detect_shared_cloud_signature(up_title, up_summary) == Some(sig);
        let upstream_root_fix =
            same_sig || is_active_upstream_deploy_or_relay_fix(up_domain, up_title, up_summary, up_kind);
        if !upstream_root_fix {
            continue;
        }

        let up_id = crate::work_index::item_id(w).to_string();
        // Prefer exact signature matches and `exemem-infra` root-cause items when multiple exist.
        let rank = match (same_sig, repo_triage_priority(up_domain)) {
            (true, 0) => 0,
            (true, _) => 1,
            (false, 0) => 2,
            (false, _) => 3,
        };
        if best_match.as_ref().is_none_or(|(cur_r, _)| rank < *cur_r) {
            best_match = Some((rank, up_id));
        }
    }

    best_match.map(|(_, up_id)| (up_id, sig.to_string()))
}

/// Secondary correlation check against raw `papercut list --state open --severity p0,p1` lines
/// so an untriaged upstream `exemem-infra` or `lastdb` P0/P1 seen within the last 45 minutes also
/// defers downstream consumer worker execution before its WorkItem finishes materializing.
pub fn should_defer_for_open_high_sev_papercuts(
    domain: &str,
    title: &str,
    summary: &str,
    high_sev_lines: &[String],
    now_epoch_secs: u64,
) -> Option<(String, String)> {
    if !is_downstream_cloud_consumer_repo(domain) {
        return None;
    }
    let sig = detect_shared_cloud_signature(title, summary)?;

    for line in high_sev_lines {
        let rank = papercut_line_or_slug_triage_rank(line);
        if rank > 1 {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let slug = cols
            .first()
            .copied()
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("");
        if slug.is_empty() {
            continue;
        }
        let ts_secs = cols
            .get(5)
            .copied()
            .and_then(parse_any_rfc3339_secs)
            .unwrap_or(0);
        if ts_secs == 0 || now_epoch_secs.saturating_sub(ts_secs) > UPSTREAM_CLOUD_INCIDENT_WINDOW_SECS {
            continue;
        }
        let up_title = cols.get(6).copied().unwrap_or(line.as_str());
        let up_domain = if rank == 0 {
            "EdgeVector/exemem-infra"
        } else {
            "EdgeVector/lastdb"
        };
        let same_sig = detect_shared_cloud_signature(up_title, slug) == Some(sig);
        if same_sig || is_active_upstream_deploy_or_relay_fix(up_domain, up_title, slug, "papercut_fix") {
            return Some((slug.to_string(), sig.to_string()));
        }
    }

    None
}

/// Emits `INCIDENT_CLUSTER_DEFERRED` to `ActionLedger` at most once per `(item_id, upstream_id)`
/// pair in-memory so holding an `"active"` downstream item across Guardian cycles stays noise-free.
pub async fn log_incident_cluster_deferred_once(
    sup: &CompanySupervisor,
    actor_id: &str,
    item_id: &str,
    domain: &str,
    upstream_id: &str,
    signature: &str,
) {
    let should_log = match logged_deferred_pairs().lock() {
        Ok(mut guard) => {
            if guard.len() >= 1024 {
                guard.clear();
            }
            guard.insert((item_id.to_string(), upstream_id.to_string()))
        }
        Err(_) => false,
    };
    if !should_log {
        return;
    }

    let summary = format!(
        "Deferred `{}` (`{}`) behind active upstream cloud incident `{}` (signature `{}`); holding in `active` until upstream settles",
        item_id, domain, upstream_id, signature
    );
    let _ = sup
        .log_ledger(
            actor_id,
            "INCIDENT_CLUSTER_DEFERRED",
            item_id,
            "ok",
            &summary,
            json!({
                "item_id": item_id,
                "domain": domain,
                "upstream_item_id": upstream_id,
                "signature": signature,
            }),
        )
        .await;
}
