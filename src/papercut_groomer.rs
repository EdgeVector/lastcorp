use crate::company::CompanySupervisor;
use crate::time_util::{now_epoch_secs, parse_rfc3339_secs};
use serde::Serialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

const GROOMER_COOLDOWN: Duration = Duration::from_secs(30 * 60);
const STALE_P3_MAX_AGE_SECS: u64 = 14 * 86_400;
const MAX_ACTIONS_PER_RULE: usize = 15;

#[derive(Debug, Clone, Default, Serialize)]
pub struct GroomReport {
    pub inspected_open: usize,
    pub retired: Vec<String>,
    pub deduplicated: Vec<(String, String)>,
    pub promoted_p3_to_p2: Vec<String>,
}

#[derive(Debug, Clone)]
struct OpenPapercutRow {
    slug: String,
    sev: String,
    comp: String,
    seen: u64,
    created_at: String,
    title: String,
}

fn groomer_cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

async fn run_papercut_cli(args: &[&str], timeout_secs: u64) -> Option<String> {
    let home = crate::config_env::home_dir();
    let mut cmd = Command::new("papercut");
    cmd.args(args);
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            home
        ),
    );
    cmd.kill_on_drop(true);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await
    else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

fn parse_open_rows(tsv: &str) -> Vec<OpenPapercutRow> {
    let mut out = Vec::new();
    for line in tsv.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split('\t').collect();
        if parts.len() < 7 {
            continue;
        }
        let seen = parts[4]
            .strip_prefix("seen=")
            .unwrap_or(parts[4])
            .parse::<u64>()
            .unwrap_or(1);
        out.push(OpenPapercutRow {
            slug: parts[0].trim().to_string(),
            sev: parts[2].trim().to_ascii_lowercase(),
            comp: parts[3].trim().to_string(),
            seen,
            created_at: parts[5].trim().to_string(),
            title: parts[6].trim().to_string(),
        });
    }
    out
}

fn is_external_or_retired_target(row: &OpenPapercutRow) -> bool {
    if crate::failure_intake::is_retired_or_paused_repo_or_component("", &row.comp) {
        return true;
    }
    let c = row.comp.trim().to_ascii_lowercase();
    let t = row.title.to_ascii_lowercase();
    if matches!(
        c.as_str(),
        "last-stack"
            | "last-stack-instructions"
            | "last-corp-rust"
            | "codex-sandbox"
            | "codex-cua"
            | "claude-in-chrome-autofill"
            | "routines-agent-exec"
    ) {
        return true;
    }
    if c == "unified-computer-use"
        && (t.contains("codex sandbox") || t.contains("symlinked writable root"))
    {
        return true;
    }
    false
}

fn sev_rank(sev: &str) -> u8 {
    match sev {
        "p0" => 0,
        "p1" => 1,
        "p2" => 2,
        _ => 3,
    }
}

fn normalize_title_key(title: &str) -> String {
    let mut tokens = Vec::new();
    for raw in title
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
    {
        if raw.is_empty() {
            continue;
        }
        if raw.chars().all(|c| c.is_ascii_digit()) {
            tokens.push("<n>".to_string());
        } else if raw.len() >= 7 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
            tokens.push("<sha>".to_string());
        } else {
            tokens.push(raw.to_string());
        }
    }
    tokens.join(" ")
}

fn meaningful_tokens(title: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "a", "an", "the", "in", "on", "to", "for", "of", "and", "or", "is", "are", "with", "from",
        "by", "cannot", "fails", "failed", "when", "after", "while",
    ];
    title
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| {
            let is_hex_sha = w.len() >= 7 && w.chars().all(|c| c.is_ascii_hexdigit());
            w.len() > 2
                && !w.chars().all(|c| c.is_ascii_digit())
                && !is_hex_sha
                && !STOP.contains(w)
        })
        .map(String::from)
        .collect()
}

fn comp_family(comp: &str) -> &str {
    comp.split(['-', '_', '/']).next().unwrap_or(comp)
}

fn pick_better_canonical<'a>(
    a: &'a OpenPapercutRow,
    b: &'a OpenPapercutRow,
) -> &'a OpenPapercutRow {
    let key_a = (
        sev_rank(&a.sev),
        std::cmp::Reverse(a.seen),
        a.created_at.as_str(),
    );
    let key_b = (
        sev_rank(&b.sev),
        std::cmp::Reverse(b.seen),
        b.created_at.as_str(),
    );
    if key_b < key_a {
        b
    } else {
        a
    }
}

/// Periodic `AppEcosystemGuardian` backlog hygiene pass (30m cooldown unless `force_now`):
/// 1. Retires open papercuts targeting retired/paused systems or external non-repo sandboxes.
/// 2. Deduplicates overlapping open papercuts into the canonical highest-signal record.
/// 3. Expires stale one-off `P3`s (`seen=1`, `>14d` old) and promotes recurring `P3`s (`seen>=2`) to `P2`.
pub async fn run_papercut_backlog_groomer(sup: &CompanySupervisor, force_now: bool) -> GroomReport {
    if !force_now {
        let Ok(mut guard) = groomer_cooldown().lock() else {
            return GroomReport::default();
        };
        if let Some(prev) = *guard {
            if prev.elapsed() < GROOMER_COOLDOWN {
                return GroomReport::default();
            }
        }
        *guard = Some(Instant::now());
    }

    let Some(tsv) = run_papercut_cli(&["list", "--state", "open", "--limit", "500"], 8).await
    else {
        return GroomReport::default();
    };

    let rows = parse_open_rows(&tsv);
    let mut report = GroomReport {
        inspected_open: rows.len(),
        ..Default::default()
    };
    if rows.is_empty() {
        return report;
    }

    let mut closed_slugs: HashSet<String> = HashSet::new();

    // 1. Retire dead-target & external-harness items.
    for row in &rows {
        if report.retired.len() >= MAX_ACTIONS_PER_RULE {
            break;
        }
        if is_external_or_retired_target(row)
            && run_papercut_cli(
                &[
                    "close",
                    &row.slug,
                    "--state",
                    "retired",
                    "--evidence",
                    "Auto-retired by AppEcosystemGuardian groomer: retired/inactive system or external non-repo sandbox",
                ],
                6,
            )
            .await
            .is_some()
        {
            closed_slugs.insert(row.slug.clone());
            report.retired.push(row.slug.clone());
        }
    }

    // 2. Deduplicate identical normalized titles & high-overlap same-component-family pairs.
    let active_rows: Vec<&OpenPapercutRow> = rows
        .iter()
        .filter(|r| !closed_slugs.contains(&r.slug))
        .collect();

    let mut by_norm: HashMap<String, Vec<&OpenPapercutRow>> = HashMap::new();
    for r in &active_rows {
        by_norm
            .entry(normalize_title_key(&r.title))
            .or_default()
            .push(*r);
    }

    for grp in by_norm.values() {
        if grp.len() < 2 || report.deduplicated.len() >= MAX_ACTIONS_PER_RULE {
            continue;
        }
        let mut canon = grp[0];
        for item in &grp[1..] {
            canon = pick_better_canonical(canon, item);
        }
        for item in grp {
            if item.slug == canon.slug || report.deduplicated.len() >= MAX_ACTIONS_PER_RULE {
                continue;
            }
            if run_papercut_cli(
                &[
                    "close",
                    &item.slug,
                    "--state",
                    "duplicate",
                    "--duplicate-of",
                    &canon.slug,
                    "--evidence",
                    "Auto-deduplicated identical normalized title by AppEcosystemGuardian groomer",
                ],
                6,
            )
            .await
            .is_some()
            {
                closed_slugs.insert(item.slug.clone());
                report
                    .deduplicated
                    .push((item.slug.clone(), canon.slug.clone()));
            }
        }
    }

    let remaining_for_sim: Vec<(&OpenPapercutRow, HashSet<String>)> = active_rows
        .iter()
        .copied()
        .filter(|r| !closed_slugs.contains(&r.slug))
        .map(|r| (r, meaningful_tokens(&r.title)))
        .filter(|(_, toks)| toks.len() >= 4)
        .collect();

    for i in 0..remaining_for_sim.len() {
        if report.deduplicated.len() >= MAX_ACTIONS_PER_RULE {
            break;
        }
        let (r1, ref w1) = remaining_for_sim[i];
        if closed_slugs.contains(&r1.slug) {
            continue;
        }
        for (r2, ref w2) in &remaining_for_sim[(i + 1)..] {
            if report.deduplicated.len() >= MAX_ACTIONS_PER_RULE
                || closed_slugs.contains(&r2.slug)
                || !comp_family(&r1.comp).eq_ignore_ascii_case(comp_family(&r2.comp))
            {
                continue;
            }
            let inter = w1.intersection(w2).count();
            let union = w1.union(w2).count();
            if union > 0 && (inter as f64) / (union as f64) >= 0.72 {
                let canon = pick_better_canonical(r1, r2);
                let dup = if canon.slug == r1.slug { r2 } else { r1 };
                if run_papercut_cli(
                    &[
                        "close",
                        &dup.slug,
                        "--state",
                        "duplicate",
                        "--duplicate-of",
                        &canon.slug,
                        "--evidence",
                        "Auto-deduplicated overlapping component symptom by AppEcosystemGuardian groomer",
                    ],
                    6,
                )
                .await
                .is_some()
                {
                    closed_slugs.insert(dup.slug.clone());
                    report
                        .deduplicated
                        .push((dup.slug.clone(), canon.slug.clone()));
                    if dup.slug == r1.slug {
                        break;
                    }
                }
            }
        }
    }

    // 3. Stale one-off P3 expiry (>14d, seen<=1) & recurring P3 (seen>=2) promotion to P2.
    let now_s = now_epoch_secs();
    for row in &rows {
        if closed_slugs.contains(&row.slug) || row.sev != "p3" {
            continue;
        }
        if row.seen >= 2 && report.promoted_p3_to_p2.len() < MAX_ACTIONS_PER_RULE {
            if run_papercut_cli(
                &[
                    "set",
                    &row.slug,
                    "--severity",
                    "p2",
                    "--note",
                    "Auto-promoted recurring P3 (seen>=2) to P2 by AppEcosystemGuardian groomer",
                ],
                6,
            )
            .await
            .is_some()
            {
                report.promoted_p3_to_p2.push(row.slug.clone());
            }
        } else if row.seen <= 1
            && report.retired.len() < MAX_ACTIONS_PER_RULE
            && parse_rfc3339_secs(&row.created_at)
                .is_some_and(|ts| now_s.saturating_sub(ts) >= STALE_P3_MAX_AGE_SECS)
            && run_papercut_cli(
                &[
                    "close",
                    &row.slug,
                    "--state",
                    "retired",
                    "--evidence",
                    "Auto-retired stale one-off P3 (seen=1, >14d old) by AppEcosystemGuardian groomer",
                ],
                6,
            )
            .await
            .is_some()
        {
            closed_slugs.insert(row.slug.clone());
            report.retired.push(row.slug.clone());
        }
    }

    if !report.retired.is_empty()
        || !report.deduplicated.is_empty()
        || !report.promoted_p3_to_p2.is_empty()
    {
        crate::probes::invalidate_papercut_probe_cache();
        let _ = sup
            .log_ledger(
                "AppEcosystemGuardian",
                "PAPERCUT_BACKLOG_GROOMED",
                "papercut/backlog",
                "ok",
                &format!(
                    "Groomed papercut backlog (inspected={}): {} retired, {} deduplicated, {} recurring P3->P2 promoted",
                    report.inspected_open,
                    report.retired.len(),
                    report.deduplicated.len(),
                    report.promoted_p3_to_p2.len(),
                ),
                json!(report),
            )
            .await;
    }

    report
}
