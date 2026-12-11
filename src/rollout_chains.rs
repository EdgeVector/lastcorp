use crate::company::{CompanySupervisor, NewWorkRequest};
use crate::failure_intake::is_retired_or_paused_repo_or_component;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::probes::{invalidate_papercut_probe_cache, probe_lastdb_apps, probe_lastdb_node};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_WORK_ITEM};
use crate::time_util::now_rfc3339;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const OBS_AGENT: &str = "ObservabilityGuardian";
const MATRIX_MD_SLUG: &str = "live-alert-matrix";
const MATRIX_JSON_SLUG: &str = "live-alert-matrix-json";
const INTAKE_COOLDOWN: Duration = Duration::from_secs(15 * 60);

fn intake_cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainStepSpec {
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub title: String,
    #[serde(default)]
    pub work_kind: String,
    pub domain: String,
    #[serde(default)]
    pub owner_agent: String,
    pub summary: String,
    pub validation_signal: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductionSurfaceStatus {
    pub surface_id: String,
    pub name: String,
    pub owner_agent: String,
    pub repo: String,
    pub healthy: bool,
    pub detail: String,
    pub checked_at: String,
}

fn split_depends_on_line(line: &str) -> Option<&str> {
    let (prefix, rest) = line.trim().split_once(':')?;
    prefix
        .trim_end()
        .eq_ignore_ascii_case("dependson")
        .then_some(rest)
}

pub fn parse_work_dependencies(summary: &str) -> Vec<String> {
    let mut deps = Vec::new();
    let mut seen = HashSet::new();
    for rest in summary.lines().filter_map(split_depends_on_line) {
        for raw in rest.split(|c: char| c == ',' || c.is_whitespace()) {
            let tok = raw.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ';'));
            if !tok.is_empty() && seen.insert(tok.to_string()) {
                deps.push(tok.to_string());
            }
        }
    }
    deps
}

pub fn stamp_work_dependencies(summary: &str, deps: &[String]) -> String {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for tok in parse_work_dependencies(summary)
        .into_iter()
        .chain(deps.iter().map(|s| s.trim().to_string()))
    {
        if !tok.is_empty() && seen.insert(tok.clone()) {
            merged.push(tok);
        }
    }
    if merged.is_empty() {
        return summary.to_string();
    }
    let body = summary
        .lines()
        .filter(|l| split_depends_on_line(l).is_none())
        .collect::<Vec<_>>()
        .join("\n");
    let body = body.trim();
    if body.is_empty() {
        format!("DependsOn: {}", merged.join(", "))
    } else {
        format!("DependsOn: {}\n\n{}", merged.join(", "), body)
    }
}

fn status_map(records: &[StoredRecord]) -> HashMap<&str, &str> {
    records
        .iter()
        .map(|w| {
            (
                crate::work_index::item_id(w),
                w.record
                    .get("work_status")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        })
        .collect()
}

fn blocking_reason(dep_id: &str, status: &str) -> Option<String> {
    match status {
        "completed" => None,
        "rejected" => Some(format!("{} (rejected)", dep_id)),
        _ => Some(dep_id.to_string()),
    }
}

pub fn unresolved_dependencies(
    summary: &str,
    open_work: &[StoredRecord],
    rejected_or_missing_check: &[StoredRecord],
) -> Vec<String> {
    let deps = parse_work_dependencies(summary);
    if deps.is_empty() {
        return Vec::new();
    }
    let (open_map, done_map) = (status_map(open_work), status_map(rejected_or_missing_check));
    deps.into_iter()
        .filter_map(|id| {
            open_map
                .get(id.as_str())
                .or_else(|| done_map.get(id.as_str()))
                .and_then(|&st| blocking_reason(&id, st))
        })
        .collect()
}

pub async fn check_item_dependencies_ready(
    sup: &CompanySupervisor,
    summary: &str,
    open_work: &[StoredRecord],
) -> Result<(), Vec<String>> {
    let deps = parse_work_dependencies(summary);
    if deps.is_empty() {
        return Ok(());
    }
    let open_map = status_map(open_work);
    let (mut blocking, mut to_fetch) = (Vec::new(), Vec::new());
    for dep_id in deps {
        match open_map.get(dep_id.as_str()) {
            Some(&"completed") | None => to_fetch.push(dep_id),
            Some(&st) => {
                if let Some(reason) = blocking_reason(&dep_id, st) {
                    blocking.push(reason);
                }
            }
        }
    }
    if !to_fetch.is_empty() {
        let dep_keys: Vec<(&str, &str, Option<&str>)> = to_fetch
            .iter()
            .map(|id| (SCHEMA_WORK_ITEM, id.as_str(), None))
            .collect();
        match sup.db.read_keys(&dep_keys).await {
            Ok(rows) => {
                for (dep_id, row) in to_fetch.into_iter().zip(rows) {
                    match row {
                        Some(rec) => {
                            let st = rec
                                .record
                                .get("work_status")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if let Some(reason) = blocking_reason(&dep_id, st) {
                                blocking.push(reason);
                            }
                        }
                        None => blocking.push(format!("{} (missing)", dep_id)),
                    }
                }
            }
            Err(_) => blocking.extend(to_fetch),
        }
    }
    if blocking.is_empty() {
        Ok(())
    } else {
        Err(blocking)
    }
}

pub async fn create_rollout_chain(
    sup: &CompanySupervisor,
    steps: Vec<ChainStepSpec>,
    requested_by: &str,
) -> Result<Vec<Value>, LastDbError> {
    if steps.is_empty() {
        return Ok(Vec::new());
    }
    let actor = Some(requested_by.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("FOUNDER");
    let mut aliases: HashMap<String, String> = HashMap::new();
    let (mut created_items, mut ledger_steps) = (
        Vec::with_capacity(steps.len()),
        Vec::with_capacity(steps.len()),
    );

    for (idx, step) in steps.into_iter().enumerate() {
        let inline = parse_work_dependencies(&step.summary);
        let (mut resolved, mut seen) = (Vec::new(), HashSet::new());
        for raw in step
            .depends_on
            .iter()
            .chain(inline.iter())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let mapped = aliases
                .get(raw)
                .or_else(|| aliases.get(&raw.to_ascii_lowercase()))
                .cloned()
                .unwrap_or_else(|| raw.to_string());
            if seen.insert(mapped.clone()) {
                resolved.push(mapped);
            }
        }
        let summary = if resolved.is_empty() {
            step.summary.clone()
        } else {
            let clean = step
                .summary
                .lines()
                .filter(|l| split_depends_on_line(l).is_none())
                .collect::<Vec<_>>()
                .join("\n");
            stamp_work_dependencies(clean.trim(), &resolved)
        };
        let auto_execute = resolved.is_empty();
        let owner_agent =
            (!step.owner_agent.trim().is_empty()).then(|| step.owner_agent.trim().to_string());
        let work_kind = Some(step.work_kind.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("feature")
            .to_string();
        let created = sup
            .create_work_item(NewWorkRequest {
                title: step.title,
                work_kind,
                domain: step.domain.clone(),
                summary,
                validation_signal: step.validation_signal,
                requested_by: actor.to_string(),
                owner_agent,
                auto_execute,
            })
            .await?;

        let item_id = created
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let alias = step.alias.trim().to_string();
        if !alias.is_empty() && !item_id.is_empty() {
            aliases.insert(alias.clone(), item_id.clone());
            aliases.insert(alias.to_ascii_lowercase(), item_id.clone());
        }
        ledger_steps.push(json!({ "step_index": idx + 1, "alias": alias, "item_id": item_id, "domain": step.domain, "depends_on": resolved, "auto_execute": auto_execute }));
        created_items.push(created);
    }

    let step_ids: Vec<&str> = created_items
        .iter()
        .filter_map(|v| v.get("item_id").and_then(Value::as_str))
        .collect();
    let root_id = step_ids.first().copied().unwrap_or("rollout-chain");
    let ledger_msg = format!(
        "Created {}-step rollout chain: {}",
        created_items.len(),
        step_ids.join(" -> ")
    );
    sup.log_ledger(
        actor,
        "ROLLOUT_CHAIN_CREATED",
        root_id,
        "ok",
        &ledger_msg,
        json!({ "requested_by": actor, "step_count": created_items.len(), "steps": ledger_steps }),
    )
    .await?;
    Ok(created_items)
}

fn host_path_env() -> String {
    format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        crate::config_env::home_dir(),
        env::var("PATH").unwrap_or_default()
    )
}

async fn run_cmd(
    program: &str,
    args: &[&str],
    clear_sock: bool,
    timeout_s: u64,
) -> Result<(bool, String, String), String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("PATH", host_path_env())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if clear_sock {
        crate::config_env::configure_lastdb_subprocess_env(&mut cmd, true);
    } else if program == "lastdb" {
        crate::config_env::configure_lastdb_subprocess_env(&mut cmd, false);
    }
    let out = tokio::time::timeout(Duration::from_secs(timeout_s), cmd.output())
        .await
        .map_err(|_| format!("{} timed out after {}s", program, timeout_s))?
        .map_err(|e| format!("failed to spawn {}: {}", program, e))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

async fn probe_repo_deploy_surface(
    repo: &str,
    previous: Option<&ProductionSurfaceStatus>,
) -> (bool, String) {
    let pulses = crate::github_budget::fetch_repos_main_pulse_batched(&[repo.to_string()]).await;
    if let Some(pulse) = pulses.get(repo) {
        if let Some(run) = pulse.workflow_runs.iter().find(|r| {
            let name = r.workflow_name.trim().to_ascii_lowercase();
            let conc = r.conclusion.trim().to_ascii_lowercase();
            (name == "deploy" || name == "deploy.yml")
                && r.status.eq_ignore_ascii_case("completed")
                && !conc.is_empty()
                && conc != "skipped"
                && conc != "cancelled"
        }) {
            let conc = run.conclusion.to_ascii_lowercase();
            let detail = if run.url.is_empty() {
                format!("conclusion={}", conc)
            } else {
                format!("conclusion={} ({})", conc, run.url)
            };
            return (conc == "success", detail);
        }
    }

    if crate::github_budget::rest_budget_low().await {
        if let Some(prev) = previous.filter(|p| {
            !p.detail
                .contains("deploy.yml check skipped: GitHub core REST budget low")
        }) {
            let base = prev
                .detail
                .trim_end_matches(" (cached; GitHub REST budget low)");
            return (
                prev.healthy,
                format!("{} (cached; GitHub REST budget low)", base),
            );
        }
        return (
            true,
            "deploy.yml REST poll deferred: GitHub core REST budget low".to_string(),
        );
    }

    let endpoint = format!(
        "repos/{}/actions/workflows/deploy.yml/runs?branch=main&per_page=3",
        repo
    );
    let Some(resp) = crate::github_budget::gh_rest_get_etag_cached(&endpoint, 10_000).await else {
        return (
            false,
            "gh api deploy.yml runs failed or timed out".to_string(),
        );
    };
    let Some(runs) = resp.get("workflow_runs").and_then(Value::as_array) else {
        return (false, "invalid JSON from deploy.yml REST runs".to_string());
    };
    let Some(run) = runs.iter().find(|r| {
        let st = r.get("status").and_then(Value::as_str).unwrap_or("");
        let c = r.get("conclusion").and_then(Value::as_str).unwrap_or("");
        st.eq_ignore_ascii_case("completed")
            && !c.is_empty()
            && !c.eq_ignore_ascii_case("skipped")
            && !c.eq_ignore_ascii_case("cancelled")
    }) else {
        return (
            false,
            "no completed non-skipped deploy.yml run on main (limit=3)".to_string(),
        );
    };
    let c = run
        .get("conclusion")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let url = run
        .get("html_url")
        .or_else(|| run.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail = if url.is_empty() {
        format!("conclusion={}", c)
    } else {
        format!("conclusion={} ({})", c, url)
    };
    (c.eq_ignore_ascii_case("success"), detail)
}

fn eval_web(res: Result<(bool, String, String), String>) -> (bool, String) {
    let (ok, stdout, err) = match res {
        Ok(v) => v,
        Err(e) => return (false, e),
    };
    let line = stdout
        .lines()
        .map(str::trim)
        .rfind(|l| l.to_ascii_uppercase().starts_with("HTTP/"))
        .unwrap_or("");
    let code = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok());
    if ok && code == Some(200) {
        (true, format!("HTTP 200 ({})", line))
    } else if !line.is_empty() {
        (false, format!("unexpected HTTP status: {}", line))
    } else {
        let msg = if err.is_empty() {
            "curl failed without HTTP 200".to_string()
        } else {
            err
        };
        (false, msg)
    }
}

fn eval_registry(res: Result<(bool, String, String), String>) -> (bool, String) {
    let (ok, stdout, err) = match res {
        Ok(v) => v,
        Err(e) => return (false, e),
    };
    if !ok {
        let msg = if err.is_empty() {
            "non-zero exit"
        } else {
            &err
        };
        return (false, format!("lastdb app list failed: {}", msg));
    }
    let t = stdout.trim();
    let parsed = serde_json::from_str::<Value>(t).ok().or_else(|| {
        let (s, e) = (t.find('{')?, t.rfind('}')?);
        if e >= s {
            serde_json::from_str::<Value>(&t[s..=e]).ok()
        } else {
            None
        }
    });
    let count = parsed.and_then(|v| match v {
        Value::Object(m) => m.get("apps").and_then(Value::as_array).map(Vec::len),
        Value::Array(a) => Some(a.len()),
        _ => None,
    });
    match count {
        Some(n) if n > 0 => (true, format!("prod/stable listed {} app(s)", n)),
        Some(_) => (false, "prod/stable registry returned 0 apps".to_string()),
        None => (
            false,
            "invalid JSON from lastdb app list --env prod".to_string(),
        ),
    }
}

async fn check_all_surfaces(
    checked_at: &str,
    states: Option<&[StoredRecord]>,
    prev_map: &HashMap<String, ProductionSurfaceStatus>,
) -> Vec<ProductionSurfaceStatus> {
    let default_org = crate::registry_catalog::self_repo_org();
    let lastdb_repo = crate::registry_catalog::find_repo_by_slug("lastdb").unwrap_or_else(|| {
        if default_org.is_empty() {
            "lastdb".to_string()
        } else {
            format!("{}/lastdb", default_org)
        }
    });
    let deploy_repos = crate::registry_catalog::discover_deploy_repos();
    let web_targets = crate::registry_catalog::discover_web_urls();
    let registry_repo = crate::registry_catalog::discover_registry_repos()
        .into_iter()
        .next()
        .unwrap_or_else(crate::registry_catalog::self_repo);

    let reg_args: Vec<&str> = "app list --env prod --channel stable --json"
        .split(' ')
        .collect();
    let (node, reg_res, apps) = tokio::join!(
        probe_lastdb_node(),
        run_cmd("lastdb", &reg_args, true, 10),
        probe_lastdb_apps(),
    );

    let node_ok =
        node.serving && node.cloud_sync.contains("connected") && node.retired_route_hits.is_empty();
    let build = Some(node.build.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let sync = Some(node.cloud_sync.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let node_detail = if node_ok {
        format!(
            "serving=true, build={}, cloud_sync={}, {}, uptime={}s",
            build, sync, node.databases, node.uptime_secs
        )
    } else {
        format!(
            "serving={}, build={}, cloud_sync={}, retired_hits={}",
            node.serving,
            build,
            sync,
            node.retired_route_hits.len()
        )
    };
    let apps_ok = apps.degraded.is_empty();
    let apps_detail = if apps_ok {
        format!(
            "{} active current ({} intentionally off, 0 degraded)",
            apps.active_healthy.len(),
            apps.intentionally_inactive.len()
        )
    } else {
        format!(
            "degraded=[{}]; active_current={}",
            apps.degraded.join(", "),
            apps.active_healthy.len()
        )
    };

    let mut out = vec![ProductionSurfaceStatus {
        surface_id: "primary-lastdb-cloud-sync".to_string(),
        name: "Primary LastDB & Cloud Sync".to_string(),
        owner_agent: crate::registry_catalog::resolve_guardian_from_states(
            &lastdb_repo,
            "",
            states,
        ),
        repo: lastdb_repo,
        healthy: node_ok,
        detail: node_detail,
        checked_at: checked_at.to_string(),
    }];

    for repo in deploy_repos.into_iter().take(2) {
        let slug = repo.rsplit('/').next().unwrap_or(repo.as_str());
        let surface_id = format!("{}-deploy", slug);
        let (healthy, detail) = probe_repo_deploy_surface(&repo, prev_map.get(&surface_id)).await;
        out.push(ProductionSurfaceStatus {
            surface_id,
            name: format!("{} Deploy", slug),
            owner_agent: crate::registry_catalog::resolve_guardian_from_states(&repo, "", states),
            repo,
            healthy,
            detail,
            checked_at: checked_at.to_string(),
        });
    }

    if let Some((web_url, web_repo)) = web_targets.first() {
        let web_res = run_cmd(
            "curl",
            &["-fsSIL", "--max-time", "6", web_url.as_str()],
            false,
            8,
        )
        .await;
        let (healthy, detail) = eval_web(web_res);
        out.push(ProductionSurfaceStatus {
            surface_id: "public-web".to_string(),
            name: web_url
                .trim_start_matches("https://")
                .trim_end_matches('/')
                .to_string(),
            owner_agent: crate::registry_catalog::resolve_guardian_from_states(
                web_repo, "website", states,
            ),
            repo: web_repo.clone(),
            healthy,
            detail,
            checked_at: checked_at.to_string(),
        });
    }

    let (reg_healthy, reg_detail) = eval_registry(reg_res);
    out.push(ProductionSurfaceStatus {
        surface_id: "prod-app-registry".to_string(),
        name: "Prod App Registry".to_string(),
        owner_agent: "AppEcosystemGuardian".to_string(),
        repo: registry_repo,
        healthy: reg_healthy,
        detail: reg_detail,
        checked_at: checked_at.to_string(),
    });
    out.push(ProductionSurfaceStatus {
        surface_id: "installed-active-apps".to_string(),
        name: "Installed Active Apps".to_string(),
        owner_agent: "AppEcosystemGuardian".to_string(),
        repo: crate::registry_catalog::self_repo(),
        healthy: apps_ok,
        detail: apps_detail,
        checked_at: checked_at.to_string(),
    });
    out
}

fn sanitize_cell(raw: &str, max_chars: usize) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "/")
        .chars()
        .take(max_chars)
        .collect()
}

fn format_matrix_md(statuses: &[ProductionSurfaceStatus], checked_at: &str) -> String {
    let ok_n = statuses.iter().filter(|s| s.healthy).count();
    let header = format!(
        "- **Last Checked**: `{}` (`{}/{}` healthy · inactive/retired systems excluded)",
        checked_at,
        ok_n,
        statuses.len()
    );
    let mut lines = vec![
        "## Live Production & Cloud Surface Matrix".to_string(),
        header,
        String::new(),
        "| Surface | Owner Guardian | Repository | Health | Live Signal |".to_string(),
        "|---|---|---|---|---|".to_string(),
    ];
    for s in statuses {
        let badge = if s.healthy { "HEALTHY" } else { "UNHEALTHY" };
        let row = format!(
            "| `{}` ({}) | `{}` | `{}` | **{}** | {} |",
            s.surface_id,
            sanitize_cell(&s.name, 48),
            s.owner_agent,
            s.repo,
            badge,
            sanitize_cell(&s.detail, 180)
        );
        lines.push(row);
    }
    lines.join("\n")
}

async fn file_surface_papercut(s: &ProductionSurfaceStatus) -> Option<String> {
    if is_retired_or_paused_repo_or_component(&s.repo, &s.surface_id) {
        return None;
    }
    let title = format!("Production surface {} unhealthy ({})", s.surface_id, s.repo);
    let symptom = format!(
        "Production surface {} ({}) failed live health check",
        s.surface_id, s.repo
    );
    let body = format!("Live anomaly detected by `{}`.\n- Surface: `{}` (`{}`)\n- Repo: `{}`\n- Owner: `{}`\n- Checked: `{}`\n- Detail: {}", OBS_AGENT, s.surface_id, s.name, s.repo, s.owner_agent, s.checked_at, s.detail);
    let Some(mut cmd) = crate::registry_catalog::declared_defect_cli_command(&[
        "file",
        "--title",
        &title,
        "--symptom",
        &symptom,
        "--component",
        &s.surface_id,
        "--repo",
        &s.repo,
        "--severity",
        "p1",
        "--text",
        "-",
    ]) else {
        return None;
    };
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    invalidate_papercut_probe_cache();
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("filed")
        .trim()
        .to_string();
    Some(if line.is_empty() {
        "filed".to_string()
    } else {
        line
    })
}

pub async fn read_live_alert_matrix(db: &LastDbClient) -> Vec<ProductionSurfaceStatus> {
    let keys = [(SCHEMA_AGENT_DOC, OBS_AGENT, Some(MATRIX_JSON_SLUG))];
    let Ok(mut rows) = db.read_keys(&keys).await else {
        return Vec::new();
    };
    rows.pop()
        .flatten()
        .and_then(|rec| {
            let raw = rec.record.get("body_markdown").and_then(Value::as_str)?;
            serde_json::from_str::<Vec<ProductionSurfaceStatus>>(raw.trim()).ok()
        })
        .unwrap_or_default()
}

pub async fn run_live_production_signal_intake(
    sup: &CompanySupervisor,
    force_now: bool,
) -> Vec<ProductionSurfaceStatus> {
    let should_run = match intake_cooldown().lock() {
        Ok(mut guard) => {
            if !force_now && guard.is_some_and(|at| at.elapsed() < INTAKE_COOLDOWN) {
                false
            } else {
                *guard = Some(Instant::now());
                true
            }
        }
        Err(_) => force_now,
    };
    if !should_run {
        return read_live_alert_matrix(&sup.db).await;
    }

    let checked_at = now_rfc3339();
    let (states, prev_matrix) = tokio::join!(
        sup.db
            .read_all_in_schema(crate::schemas::SCHEMA_AGENT_STATE),
        read_live_alert_matrix(&sup.db),
    );
    let prev_map: HashMap<String, ProductionSurfaceStatus> = prev_matrix
        .into_iter()
        .map(|s| (s.surface_id.clone(), s))
        .collect();
    let statuses = check_all_surfaces(&checked_at, states.ok().as_deref(), &prev_map).await;
    let md = format_matrix_md(&statuses, &checked_at);
    let json_body = serde_json::to_string_pretty(&statuses).unwrap_or_else(|_| "[]".to_string());
    let doc = |slug: &str, title: &str, kind: &str, body: &str| {
        json!({
            "owner_id": OBS_AGENT, "doc_slug": slug, "title": title, "doc_kind": kind, "body_markdown": body, "updated_by_agent": OBS_AGENT, "updated_at": checked_at,
        })
    };
    let _ = tokio::join!(
        sup.db
            .upsert_with(SCHEMA_AGENT_DOC, OBS_AGENT, Some(MATRIX_MD_SLUG), |_| doc(
                MATRIX_MD_SLUG,
                "ObservabilityGuardian — Live Production Alert Matrix",
                "audit_report",
                &md
            )),
        sup.db.upsert_with(
            SCHEMA_AGENT_DOC,
            OBS_AGENT,
            Some(MATRIX_JSON_SLUG),
            |_| doc(
                MATRIX_JSON_SLUG,
                "ObservabilityGuardian — Live Production Alert Matrix JSON",
                "config",
                &json_body
            )
        )
    );

    let unhealthy: Vec<&ProductionSurfaceStatus> = statuses.iter().filter(|s| !s.healthy).collect();
    if unhealthy.is_empty() {
        let summary = format!(
            "Verified all {} active production surfaces healthy",
            statuses.len()
        );
        let _ = sup.log_ledger(OBS_AGENT, "PRODUCTION_SURFACES_VERIFIED", "observability/live-surfaces", "ok", &summary, json!({ "checked_at": checked_at, "surface_count": statuses.len(), "surfaces": statuses })).await;
    } else {
        let mut filed = Vec::new();
        for s in &unhealthy {
            let ans = file_surface_papercut(s).await;
            filed.push(json!({ "surface_id": s.surface_id, "repo": s.repo, "owner_agent": s.owner_agent, "papercut_answer": ans }));
        }
        let failed: Vec<String> = unhealthy
            .iter()
            .map(|s| format!("{} ({})", s.surface_id, sanitize_cell(&s.detail, 80)))
            .collect();
        let summary = format!(
            "Detected {}/{} unhealthy production surface(s): {}",
            unhealthy.len(),
            statuses.len(),
            failed.join("; ")
        );
        let _ = sup.log_ledger(OBS_AGENT, "PRODUCTION_ANOMALY_DETECTED", "observability/live-surfaces", "attention", &summary, json!({ "checked_at": checked_at, "unhealthy_count": unhealthy.len(), "surface_count": statuses.len(), "papercuts": filed, "surfaces": statuses })).await;
    }
    statuses
}
