use crate::company::CompanySupervisor;
use crate::github_budget::{fetch_repos_main_pulse_batched, RepoMainPulse};
use crate::lastdb::LastDbClient;
use crate::probes::{invalidate_papercut_probe_cache, probe_papercut_detail};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_WORK_ITEM};
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    env,
    path::Path,
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

const COOLDOWN: Duration = Duration::from_secs(20 * 60);
const FAILED_RETRY_COOLDOWN_SECS: u64 = 6 * 3600;
const MAX_QUALIFY_PER_PASS: usize = 3;
const MAX_BACKFILL_VERIFY_PER_PASS: usize = 12;
const OWNER: &str = "AppEcosystemGuardian";
const DOC_SLUG: &str = "qualification-dossiers";

struct QualificationDiscovery {
    active_apps: Vec<crate::registry_catalog::InstalledRegistryApp>,
    active_repos: Vec<String>,
    web_url_repos: Vec<(String, String)>,
    local_service_probes: HashMap<String, String>,
    default_org: String,
}

impl QualificationDiscovery {
    fn load() -> Self {
        Self {
            active_apps: crate::registry_catalog::discover_active_installed_apps(),
            active_repos: crate::registry_catalog::discover_active_repo_list(),
            web_url_repos: crate::registry_catalog::discover_web_urls(),
            local_service_probes: crate::registry_catalog::discover_local_service_probes(),
            default_org: crate::registry_catalog::self_repo_org(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualificationDossier {
    pub papercut_slug: String,
    pub app_id: String,
    pub repo: String,
    pub fixed_by: String,
    pub channel: String,
    pub published_version: String,
    pub published_sha: String,
    pub isolated_env: String,
    pub probe_command: String,
    pub probe_passed: bool,
    pub output_excerpt: String,
    pub operator_verify_cmd: String,
    pub qualified_at: String,
}

#[derive(Debug, Clone)]
struct FixedListItem {
    slug: String,
    after_fix_at: String,
}

#[derive(Debug, Clone)]
struct InstalledAppInfo {
    state: String,
    channel: String,
    version: String,
    sha: String,
    published_at: String,
}

#[derive(Debug, Clone)]
struct CatalogEntry {
    version: String,
    sha: String,
    published_at: String,
}

#[derive(Debug, Clone)]
struct PrMergeMeta {
    merged: bool,
    merged_at: String,
    merge_commit_oid: String,
    commit_date: Option<String>,
}

#[derive(Debug, Clone)]
enum SurfaceKind {
    RegistryCatalog,
    WebsitePublic(Vec<String>),
    LocalServiceHttp(String),
}

#[derive(Debug, Clone)]
enum QualTarget {
    InstalledApp {
        app_id: String,
        bin: String,
        probe_args: Vec<String>,
        repo: String,
    },
    LiveSurfaceRepo {
        target_id: String,
        repo: String,
        kind: SurfaceKind,
    },
}

impl QualTarget {
    fn target_id(&self) -> &str {
        match self {
            QualTarget::InstalledApp { app_id, .. } => app_id.as_str(),
            QualTarget::LiveSurfaceRepo { target_id, .. } => target_id.as_str(),
        }
    }

    fn canonical_repo(&self) -> &str {
        match self {
            QualTarget::InstalledApp { repo, .. } => repo.as_str(),
            QualTarget::LiveSurfaceRepo { repo, .. } => repo.as_str(),
        }
    }
}

fn cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

fn clean(s: &str, n: usize) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(n)
        .collect()
}

fn short_sha(s: &str) -> &str {
    let t = s.trim();
    if t.len() > 7 {
        &t[..7]
    } else {
        t
    }
}

/// Parses RFC-3339 UTC timestamps with optional fractional seconds or `+00:00`.
fn parse_iso_secs(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if let Some(secs) = parse_rfc3339_secs(t) {
        return Some(secs);
    }
    if t.len() >= 20 && t.as_bytes().get(10) == Some(&b'T') {
        let rest = &t[19..];
        let valid_utc = (rest == "Z" || rest == "+00:00")
            || (rest.starts_with('.') && (rest.ends_with('Z') || rest.ends_with("+00:00")));
        if valid_utc {
            let norm = format!("{}Z", &t[..19]);
            return parse_rfc3339_secs(&norm);
        }
    }
    None
}

/// Normalizes a failing CLI line by stripping personal home prefixes and versioned app-store paths
/// so `papercut file` deduplicates repeat sightings cleanly without leaking host paths.
pub(crate) fn canonical_bin_error_line(stderr: &str, stdout: &str, home: &str) -> String {
    let raw_line = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if raw_line.is_empty() {
        return String::new();
    }
    let mut normalized = if !home.is_empty() && home != "." {
        raw_line.replace(home, "~")
    } else {
        raw_line.to_string()
    };
    if let Some(app_idx) = normalized.find("/.local/share/lastdb-apps/") {
        let prefix = normalized[..app_idx].trim_end_matches('~');
        if let Some(src_rel) = normalized[app_idx..].find("/source/") {
            let tail = &normalized[app_idx + src_rel + "/source/".len()..];
            normalized = if prefix.is_empty() {
                tail.to_string()
            } else {
                format!("{}{}", prefix, tail)
            };
        }
    }
    clean(&normalized, 240)
}

/// Files a canonical `p1` app-portability papercut against `<repo>` when a clean-room
/// CLI or guest portability probe fails (shared between `qualification_runner` and `ecosystem_dogfood`).
pub(crate) async fn file_app_portability_p1(
    app_id: &str,
    repo: &str,
    exit_label: &str,
    canonical_err: &str,
    detail_context: &str,
) -> Option<String> {
    let err_part = if canonical_err.trim().is_empty() {
        "no stderr output".to_string()
    } else {
        canonical_err.trim().to_string()
    };
    let title = format!("{} clean-room CLI probe fails ({})", app_id, exit_label);
    let symptom = format!(
        "{} clean-room CLI probe exited {} ({})",
        app_id, exit_label, err_part
    );
    let text = format!(
        "Automated clean-room portability failure.\n- App: `{}`\n- Repo: `{}`\n- Exit: `{}`\n- Failing stderr/line: `{}`\n- Detail: {}\n- Suggested fix: ensure `bin/{}` resolves runtime dependencies without assuming user-local shell PATH entries.",
        app_id, repo, exit_label, err_part, detail_context, app_id
    );
    let Some(mut cmd) = crate::registry_catalog::declared_defect_cli_command(&[
        "file",
        "--title",
        &title,
        "--symptom",
        &symptom,
        "--component",
        "app-portability",
        "--repo",
        repo,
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
        let _ = stdin.write_all(text.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let out = tokio::time::timeout(Duration::from_secs(8), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    invalidate_papercut_probe_cache();
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .split_whitespace()
        .find(|t| t.starts_with("papercut-") || (t.contains('-') && !t.ends_with(':')))
        .or_else(|| stdout.lines().next())
        .map(|s| s.trim_matches(|c: char| c == ':' || c.is_whitespace()))
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Runs `prog` with `{home}/.local/bin` on `PATH`; returns `(ok, stdout, stderr, summary, unsupported)`.
async fn exec_cmd(
    prog: &str,
    args: &[&str],
    td: Option<&Path>,
    clear_gh_tokens: bool,
    secs: u64,
    lbl: &str,
) -> (bool, String, String, String, bool) {
    let home = crate::config_env::home_dir();
    let p_env = format!(
        "{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .env("PATH", p_env)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if prog == "lastdb" || td.is_some() {
        crate::config_env::configure_lastdb_subprocess_env(&mut cmd, true);
    } else {
        cmd.env_remove("LASTDB_APP")
            .env_remove("LASTDB_APP_ID")
            .env_remove("LASTDB_SOCKET_PATH")
            .env_remove("FOLDDB_SOCKET_PATH")
            .env_remove("LASTDB_APP_DATA");
    }
    crate::config_env::configure_github_subprocess_env(&mut cmd, clear_gh_tokens);
    if let Some(d) = td {
        cmd.current_dir(d)
            .env("TMPDIR", d)
            .env("LASTDB_APP_DATA", d.join("app-data"));
    }
    let out = match tokio::time::timeout(Duration::from_secs(secs), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            let err = clean(&e.to_string(), 180);
            return (
                false,
                String::new(),
                err.clone(),
                format!("{lbl}=err({err})"),
                false,
            );
        }
        Err(_) => {
            return (
                false,
                String::new(),
                format!("timeout({secs}s)"),
                format!("{lbl}=timeout({secs}s)"),
                false,
            );
        }
    };
    let (so, se) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    let low = format!("{se} {so}").to_ascii_lowercase();
    let unsup = !out.status.success()
        && [
            "unrecognized subcommand",
            "unknown command",
            "invalid choice",
            "unexpected argument",
        ]
        .iter()
        .any(|m| low.contains(m));
    let line = if out.status.success() {
        canonical_bin_error_line(&so, &se, &home)
    } else {
        canonical_bin_error_line(&se, &so, &home)
    };
    let rc = out
        .status
        .code()
        .map_or_else(|| "sig".into(), |c| c.to_string());
    let sum = if line.is_empty() {
        format!("{lbl}=rc({rc})")
    } else {
        format!("{lbl}=rc({rc}): {line}")
    };
    (out.status.success(), so, se, sum, unsup)
}

fn parse_dossiers(raw: Option<&str>) -> Vec<QualificationDossier> {
    raw.and_then(|s| serde_json::from_str(s.trim()).ok())
        .unwrap_or_default()
}

/// Reads stored qualification dossiers from `SCHEMA_AGENT_DOC` at `("AppEcosystemGuardian", "qualification-dossiers")`.
pub async fn list_qualification_dossiers(db: &LastDbClient) -> Vec<QualificationDossier> {
    let keys = [(SCHEMA_AGENT_DOC, OWNER, Some(DOC_SLUG))];
    let Ok(mut rows) = db.read_keys(&keys).await else {
        return Vec::new();
    };
    let body = rows.pop().flatten().and_then(|r| {
        r.record
            .get("body_markdown")
            .and_then(Value::as_str)
            .map(String::from)
    });
    parse_dossiers(body.as_deref())
}

async fn upsert_dossier(db: &LastDbClient, dossier: &QualificationDossier) -> usize {
    let (now, mut count) = (now_rfc3339(), 1usize);
    let _ = db
        .upsert_with(SCHEMA_AGENT_DOC, OWNER, Some(DOC_SLUG), |cur| {
            let mut list = parse_dossiers(
                cur.and_then(|e| e.record.get("body_markdown").and_then(Value::as_str)),
            );
            list.retain(|d| {
                d.papercut_slug != dossier.papercut_slug
                    && !(d.app_id == dossier.app_id
                        && !dossier.published_sha.is_empty()
                        && dossier.published_sha != "unknown"
                        && d.published_sha == dossier.published_sha)
            });
            list.insert(0, dossier.clone());
            list.truncate(50);
            count = list.len();
            json!({
                "owner_id": OWNER,
                "doc_slug": DOC_SLUG,
                "title": "AppEcosystemGuardian — Isolated Qualification Dossiers",
                "doc_kind": "qualification",
                "body_markdown": serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()),
                "updated_by_agent": OWNER,
                "updated_at": now
            })
        })
        .await;
    count
}

fn resolve_app_target(raw_token: &str, disc: &QualificationDiscovery) -> Option<QualTarget> {
    let tok = raw_token.trim().to_ascii_lowercase();
    if tok.is_empty() || tok == "-" {
        return None;
    }
    let tok_slug = tok.rsplit('/').next().unwrap_or(tok.as_str()).trim();
    let app = disc
        .active_apps
        .iter()
        .find(|a| {
            a.app_id.eq_ignore_ascii_case(tok_slug)
                || (!a.repo.is_empty() && a.repo.eq_ignore_ascii_case(&tok))
                || a.cli_commands
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(tok_slug))
                || (crate::registry_catalog::is_self_domain(tok_slug)
                    && a.app_id
                        .eq_ignore_ascii_case(crate::registry_catalog::self_app_id()))
        })
        .or_else(|| {
            let base = tok_slug.strip_suffix("-ci").unwrap_or(tok_slug);
            disc.active_apps.iter().find(|a| {
                a.app_id.eq_ignore_ascii_case(base)
                    || a.cli_commands.iter().any(|c| c.eq_ignore_ascii_case(base))
                    || base.starts_with(&format!("{}-", a.app_id.to_ascii_lowercase()))
                    || a.cli_commands.iter().any(|c| {
                        !c.ends_with("-mcp")
                            && base.starts_with(&format!("{}-", c.to_ascii_lowercase()))
                    })
            })
        })?;

    let bin = crate::registry_catalog::primary_cli_command(app)?;
    let probe_args = crate::registry_catalog::probe_args_for_installed_app(app);
    let repo = if !app.repo.is_empty() {
        app.repo.clone()
    } else if !disc.default_org.is_empty() {
        format!("{}/{}", disc.default_org, app.app_id)
    } else {
        app.app_id.clone()
    };
    Some(QualTarget::InstalledApp {
        app_id: app.app_id.clone(),
        bin,
        probe_args,
        repo,
    })
}

fn map_target(repo: &str, comp: &str, disc: &QualificationDiscovery) -> Option<QualTarget> {
    if crate::failure_intake::is_retired_or_paused_repo_or_component(repo, comp) {
        return None;
    }
    let (r, c) = (
        repo.trim().to_ascii_lowercase(),
        comp.trim().to_ascii_lowercase(),
    );
    let slug = r.rsplit('/').next().unwrap_or(r.as_str()).trim();

    if !slug.is_empty() && slug != "-" {
        let canonical_repo = crate::registry_catalog::normalize_repo_ref(repo)
            .unwrap_or_else(|| repo.trim().to_string());
        if let Some(probe_url) = disc.local_service_probes.get(&r) {
            return Some(QualTarget::LiveSurfaceRepo {
                target_id: slug.to_string(),
                repo: canonical_repo,
                kind: SurfaceKind::LocalServiceHttp(probe_url.clone()),
            });
        }
        let matching_web_urls: Vec<String> = disc
            .web_url_repos
            .iter()
            .filter(|(_, wr)| wr.eq_ignore_ascii_case(&canonical_repo))
            .map(|(u, _)| u.clone())
            .collect();
        if !matching_web_urls.is_empty() || slug.contains("website") {
            return Some(QualTarget::LiveSurfaceRepo {
                target_id: slug.to_string(),
                repo: canonical_repo,
                kind: SurfaceKind::WebsitePublic(matching_web_urls),
            });
        }
        if crate::registry_catalog::is_registry_repo(&canonical_repo) || slug == ".github" {
            return Some(QualTarget::LiveSurfaceRepo {
                target_id: slug.to_string(),
                repo: canonical_repo,
                kind: SurfaceKind::RegistryCatalog,
            });
        }
        if let Some(found) = resolve_app_target(repo, disc) {
            return Some(found);
        }
    }

    if let Some(found) = resolve_app_target(&c, disc) {
        return Some(found);
    }
    if let Some(probe_url) = disc
        .local_service_probes
        .iter()
        .find(|(rk, _)| {
            rk.rsplit('/')
                .next()
                .is_some_and(|s| s == c || c.starts_with(&format!("{s}-")))
        })
        .map(|(rk, url)| (rk.clone(), url.clone()))
    {
        let canonical =
            crate::registry_catalog::normalize_repo_ref(&probe_url.0).unwrap_or(probe_url.0);
        let tid = canonical.rsplit('/').next().unwrap_or(&c).to_string();
        return Some(QualTarget::LiveSurfaceRepo {
            target_id: tid,
            repo: canonical,
            kind: SurfaceKind::LocalServiceHttp(probe_url.1),
        });
    }
    None
}

async fn fetch_installed_app_statuses() -> HashMap<String, InstalledAppInfo> {
    let mut out = HashMap::new();
    let (_, so, _, _, _) = exec_cmd(
        "lastdb",
        &["app", "status", "--json"],
        None,
        false,
        8,
        "app_status",
    )
    .await;
    let Some((s, e)) = so.find('[').zip(so.rfind(']')).filter(|(s, e)| e >= s) else {
        return out;
    };
    let Ok(arr) = serde_json::from_str::<Vec<Value>>(&so[s..=e]) else {
        return out;
    };
    for item in arr {
        let Some(app_id) = item
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let state = item
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let receipt = item.get("receipt");
        let channel = receipt
            .and_then(|r| r.get("channel"))
            .and_then(Value::as_str)
            .unwrap_or("next")
            .trim()
            .to_string();
        let version = receipt
            .and_then(|r| {
                r.get("version")
                    .or_else(|| r.pointer("/listing/app_version"))
            })
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .trim()
            .to_string();
        let sha = receipt
            .and_then(|r| r.get("sha").or_else(|| r.pointer("/listing/sha")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let published_at = receipt
            .and_then(|r| {
                r.pointer("/listing/published_at")
                    .or_else(|| r.get("installed_at"))
            })
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        out.insert(
            app_id.to_string(),
            InstalledAppInfo {
                state,
                channel,
                version,
                sha,
                published_at,
            },
        );
    }
    out
}

async fn fetch_prod_catalog(
    channel: &str,
) -> Result<(usize, HashMap<String, CatalogEntry>), String> {
    let args = [
        "app",
        "list",
        "--env",
        "prod",
        "--channel",
        channel,
        "--json",
    ];
    let (ok, so, se, _, _) = exec_cmd("lastdb", &args, None, true, 12, "app_list").await;
    if !ok {
        let msg = clean(if se.trim().is_empty() { &so } else { &se }, 140);
        return Err(format!(
            "`lastdb app list --channel {channel}` failed: {msg}"
        ));
    }
    let slice = so
        .find('{')
        .zip(so.rfind('}'))
        .filter(|(s, e)| e >= s)
        .map(|(s, e)| &so[s..=e])
        .ok_or_else(|| format!("`--channel {channel}` missing JSON object"))?;
    let val: Value = serde_json::from_str(slice)
        .map_err(|e| format!("`--channel {channel}` invalid JSON: {e}"))?;
    if val.get("list_version").and_then(Value::as_u64) != Some(2) {
        return Err(format!("`--channel {channel}` expected list_version=2"));
    }
    let apps = val
        .get("apps")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| format!("`--channel {channel}` returned empty apps"))?;
    let mut map = HashMap::new();
    for entry in apps {
        let f = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or("").trim();
        let id = f("app_id");
        let ver = if f("app_version").is_empty() {
            f("version")
        } else {
            f("app_version")
        };
        let sha = f("sha");
        let sig = f("publisher_sig");
        if id.is_empty() || ver.is_empty() || sha.is_empty() || sig.is_empty() {
            return Err(format!(
                "`--channel {channel}` entry `{}` missing version/sha/publisher_sig",
                if id.is_empty() { "unknown" } else { id }
            ));
        }
        map.insert(
            id.to_string(),
            CatalogEntry {
                version: ver.to_string(),
                sha: sha.to_string(),
                published_at: f("published_at").to_string(),
            },
        );
    }
    Ok((map.len(), map))
}

async fn fetch_fixed_items(disc: &QualificationDiscovery) -> Vec<FixedListItem> {
    let Some(cli_bin) = crate::registry_catalog::resolve_declared_defect_cli() else {
        return Vec::new();
    };
    let (ok, so, _, _, _) = exec_cmd(
        &cli_bin,
        &["list", "--state", "fixed", "--limit", "100", "--json"],
        None,
        false,
        8,
        "pc_fixed_json",
    )
    .await;

    let mut rows: Vec<(u8, u8, FixedListItem)> = Vec::new();
    if ok {
        if let Ok(val) = serde_json::from_str::<Value>(so.trim()) {
            if let Some(items) = val.get("papercuts").and_then(Value::as_array) {
                for item in items {
                    let slug = item
                        .get("slug")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let comp = item
                        .get("component")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if slug.is_empty()
                        || crate::failure_intake::is_retired_or_paused_repo_or_component("", comp)
                    {
                        continue;
                    }
                    let sev = item
                        .get("severity")
                        .and_then(Value::as_str)
                        .unwrap_or("p2")
                        .trim()
                        .to_ascii_lowercase();
                    let title = item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let after_fix_at = item
                        .get("after_fix_at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let hint = priority_hint_for_item(slug, comp, &title, disc);
                    let sev_rank = severity_rank(&sev);
                    rows.push((
                        hint,
                        sev_rank,
                        FixedListItem {
                            slug: slug.to_string(),
                            after_fix_at,
                        },
                    ));
                }
            }
        }
    }

    if rows.is_empty() {
        let (_, tsv, _, _, _) = exec_cmd(
            &cli_bin,
            &["list", "--state", "fixed", "--limit", "100"],
            None,
            false,
            8,
            "pc_fixed_tsv",
        )
        .await;
        for line in tsv.lines() {
            let cols: Vec<&str> = line.trim().split('\t').collect();
            if cols.len() < 7 {
                continue;
            }
            let (slug, sev, comp, title) = (
                cols[0].trim(),
                cols[2].trim().to_ascii_lowercase(),
                cols[3].trim(),
                cols[6].trim(),
            );
            if slug.is_empty()
                || crate::failure_intake::is_retired_or_paused_repo_or_component("", comp)
            {
                continue;
            }
            let hint = priority_hint_for_item(slug, comp, title, disc);
            rows.push((
                hint,
                severity_rank(&sev),
                FixedListItem {
                    slug: slug.to_string(),
                    after_fix_at: String::new(),
                },
            ));
        }
    }

    rows.sort_by(|a, b| (a.0, a.1, &a.2.slug).cmp(&(b.0, b.1, &b.2.slug)));
    rows.into_iter().map(|(_, _, item)| item).collect()
}

fn severity_rank(sev: &str) -> u8 {
    match sev {
        "p0" => 0,
        "p1" => 1,
        "p2" => 2,
        _ => 3,
    }
}

fn priority_hint_for_item(
    slug: &str,
    comp: &str,
    title: &str,
    disc: &QualificationDiscovery,
) -> u8 {
    if map_target("", comp, disc).is_some() {
        return 0;
    }
    let hay = format!("{slug} {comp} {title}").to_ascii_lowercase();
    let app_hit = disc.active_apps.iter().any(|app| {
        hay.contains(&app.app_id.to_ascii_lowercase())
            || app
                .cli_commands
                .iter()
                .any(|c| !c.ends_with("-mcp") && hay.contains(&c.to_ascii_lowercase()))
    });
    let repo_hit = disc.active_repos.iter().any(|repo| {
        let short = repo.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        let dash = short.replace('_', "-");
        !short.is_empty() && (hay.contains(&short) || hay.contains(&dash))
    });
    if app_hit || repo_hit || hay.contains("app-registry") || hay.contains("dev-sharing") {
        0
    } else {
        1
    }
}

fn parse_fixed_by_pr(fixed_by: &str) -> Option<(String, u64)> {
    let hash_pos = fixed_by.find('#')?;
    let before = fixed_by[..hash_pos].trim_end();
    let repo_raw = before.split_whitespace().last()?.trim();
    let (owner, name) = repo_raw.split_once('/')?;
    let is_safe = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    if !is_safe(owner) || !is_safe(name) {
        return None;
    }
    let digits: String = fixed_by[hash_pos + 1..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let pr_num = digits.parse::<u64>().ok()?;
    if pr_num == 0 {
        return None;
    }
    Some((format!("{owner}/{name}"), pr_num))
}

async fn fetch_pr_and_commit_meta(
    fix_repo: &str,
    pr_num: u64,
    commit_oid_on_fix_repo: Option<&str>,
    cache: &mut HashMap<(String, u64, String), Option<PrMergeMeta>>,
) -> Option<PrMergeMeta> {
    let commit_key = commit_oid_on_fix_repo.unwrap_or("").to_string();
    let cache_key = (fix_repo.to_string(), pr_num, commit_key.clone());
    if let Some(hit) = cache.get(&cache_key) {
        return hit.clone();
    }
    let (owner, name) = fix_repo.split_once('/')?;
    let safe_commit = commit_oid_on_fix_repo
        .map(str::trim)
        .filter(|s| s.len() >= 7 && s.chars().all(|c| c.is_ascii_hexdigit()));
    let commit_sel = match safe_commit {
        Some(oid) => format!("object(oid: \"{oid}\") {{ ... on Commit {{ committedDate }} }}"),
        None => String::new(),
    };
    let query = format!(
        "query=query {{ repository(owner: \"{owner}\", name: \"{name}\") {{ pullRequest(number: {pr_num}) {{ merged mergedAt mergeCommit {{ oid }} }} {commit_sel} }} }}"
    );
    let (ok, so, _, _, _) = exec_cmd(
        "gh",
        &["api", "graphql", "-f", &query],
        None,
        true,
        10,
        "gh_pr_meta",
    )
    .await;
    let parsed = if ok {
        serde_json::from_str::<Value>(so.trim()).ok().and_then(|v| {
            let repo_node = v.pointer("/data/repository")?;
            let pr_node = repo_node.get("pullRequest").filter(|p| !p.is_null())?;
            let merged = pr_node
                .get("merged")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let merged_at = pr_node
                .get("mergedAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let merge_commit_oid = pr_node
                .pointer("/mergeCommit/oid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let commit_date = repo_node
                .pointer("/object/committedDate")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            Some(PrMergeMeta {
                merged,
                merged_at,
                merge_commit_oid,
                commit_date,
            })
        })
    } else {
        None
    };
    cache.insert(cache_key, parsed.clone());
    parsed
}

async fn run_installed_app_probe(
    td: &Path,
    bin: &str,
    probe_args: &[String],
) -> (bool, String, String, String, String) {
    let home = crate::config_env::home_dir();
    let bin_path = format!("{home}/.local/bin/{bin}");
    let (up_ok, _, _, up_sum, up_unsup) =
        exec_cmd("lastdb", &["dev", "up"], Some(td), false, 25, "dev_up").await;
    let mut notes = Vec::new();
    let (dev_sup, dev_ok) = if up_ok {
        let (ex_ok, _, _, ex_sum, _) = exec_cmd(
            "lastdb",
            &["dev", "exec", "owner", "--", "lastdb", "status"],
            Some(td),
            false,
            10,
            "dev_status",
        )
        .await;
        notes.push(ex_sum);
        (true, ex_ok)
    } else if up_unsup {
        notes.push("dev_up=unsupported_in_cli".into());
        (false, true)
    } else {
        notes.push(up_sum);
        (true, false)
    };
    let arg_refs: Vec<&str> = probe_args.iter().map(String::as_str).collect();
    let (mut app_ok, mut app_so, mut app_se, mut app_sum, app_unsup) =
        exec_cmd(&bin_path, &arg_refs, Some(td), false, 10, "app_probe").await;
    let mut used_args = probe_args.to_vec();
    if !app_ok && (app_unsup || probe_args == ["--version"]) {
        let fallback = exec_cmd(&bin_path, &["--help"], Some(td), false, 10, "app_probe").await;
        if fallback.0 {
            app_ok = fallback.0;
            app_so = fallback.1;
            app_se = fallback.2;
            app_sum = fallback.3;
            used_args = vec!["--help".to_string()];
        }
    }
    notes.push(app_sum);
    let canonical_err = if app_ok {
        String::new()
    } else {
        canonical_bin_error_line(&app_se, &app_so, &home)
    };
    let env_lbl = if dev_sup {
        "lastdb-dev+tmpdir"
    } else {
        "isolated-tmpdir (lastdb dev unsupported)"
    }
    .into();
    let used_str = used_args.join(" ");
    let cmd_str = if dev_sup {
        format!("lastdb dev up && lastdb dev exec owner -- lastdb status && ~/.local/bin/{bin} {used_str} && lastdb dev down")
    } else {
        format!("~/.local/bin/{bin} {used_str}")
    };
    (
        dev_ok && app_ok,
        env_lbl,
        cmd_str,
        clean(&notes.join(" | "), 700),
        canonical_err,
    )
}

async fn check_http_html(url: &str) -> Result<String, String> {
    let (ok, so, se, _, _) = exec_cmd(
        "curl",
        &["-fsSL", "--max-time", "8", "-w", "\n%{http_code}", url],
        None,
        false,
        10,
        "curl_web",
    )
    .await;
    if !ok {
        let msg = clean(if se.trim().is_empty() { &so } else { &se }, 120);
        return Err(format!("{url} curl error: {msg}"));
    }
    let (body, status) = so
        .trim_end_matches('\n')
        .rsplit_once('\n')
        .unwrap_or(("", so.trim()));
    let low = body.to_ascii_lowercase();
    if status.trim() != "200" {
        return Err(format!("{url} HTTP {}", status.trim()));
    }
    if body.trim().is_empty() || (!low.contains("<html") && !low.contains("<!doctype")) {
        return Err(format!("{url} empty/non-HTML body"));
    }
    Ok(format!("{url} (200, {}B)", body.len()))
}

async fn check_local_service_health(url: &str) -> Result<String, String> {
    let (ok, so, se, _, _) = exec_cmd(
        "curl",
        &["-fsS", "--max-time", "5", "-w", "\n%{http_code}", url],
        None,
        false,
        8,
        "service_health",
    )
    .await;
    if !ok {
        let msg = clean(if se.trim().is_empty() { &so } else { &se }, 120);
        return Err(format!("{url} failed: {msg}"));
    }
    let (body, status) = so
        .trim_end_matches('\n')
        .rsplit_once('\n')
        .unwrap_or(("", so.trim()));
    if status.trim() != "200" {
        return Err(format!("{url} HTTP {}", status.trim()));
    }
    let val: Value =
        serde_json::from_str(body.trim()).map_err(|e| format!("{url} invalid JSON: {e}"))?;
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("{url} ok!=true"));
    }
    Ok(format!("{url} (200 ok=true)"))
}

async fn run_live_surface_probe(
    kind: &SurfaceKind,
    repo: &str,
    pulse_opt: Option<&RepoMainPulse>,
    next_cat: &Result<(usize, HashMap<String, CatalogEntry>), String>,
    stable_cat: &Result<(usize, HashMap<String, CatalogEntry>), String>,
) -> (bool, String, String, String) {
    let Some(pulse) = pulse_opt else {
        return (
            false,
            "live-surface+github-graphql".into(),
            format!("gh api graphql main pulse ({repo})"),
            format!("main_pulse=unavailable for {repo}"),
        );
    };
    let main_ok = pulse.all_terminal_and_green;
    let main_note = format!(
        "main={} ({}, rollup={}, suites={})",
        short_sha(&pulse.head_oid),
        if main_ok { "green" } else { "not_green" },
        if pulse.status_check_rollup.is_empty() {
            "UNKNOWN"
        } else {
            &pulse.status_check_rollup
        },
        pulse.check_suites_count
    );

    match kind {
        SurfaceKind::RegistryCatalog => {
            let cmd = "lastdb app list --env prod --channel next --json && lastdb app list --env prod --channel stable --json".to_string();
            let (surf_ok, surf_note) = match (next_cat, stable_cat) {
                (Ok((n_len, _)), Ok((s_len, _))) => (
                    true,
                    format!(
                        "prod/next={} apps, prod/stable={} apps (v2 sigs valid)",
                        n_len, s_len
                    ),
                ),
                (Err(e), _) | (_, Err(e)) => (false, e.clone()),
            };
            (
                main_ok && surf_ok,
                "prod-registry+github-graphql".into(),
                cmd,
                clean(&format!("{main_note} | {surf_note}"), 700),
            )
        }
        SurfaceKind::WebsitePublic(urls) => {
            if urls.is_empty() {
                return (
                    main_ok,
                    "github-graphql".into(),
                    format!("gh api graphql main pulse ({repo})"),
                    clean(&format!("{main_note} | no public web_urls configured"), 700),
                );
            }
            let cmd = urls
                .iter()
                .map(|u| format!("curl -fsSL {u}"))
                .collect::<Vec<_>>()
                .join(" && ");
            let mut ok_parts = Vec::new();
            let mut errs = Vec::new();
            for url in urls.iter().take(4) {
                match check_http_html(url).await {
                    Ok(ok_s) => ok_parts.push(ok_s),
                    Err(e) => errs.push(e),
                }
            }
            let (surf_ok, surf_note) = if errs.is_empty() {
                (true, ok_parts.join(", "))
            } else {
                (false, errs.join("; "))
            };
            (
                main_ok && surf_ok,
                "live-http+github-graphql".into(),
                cmd,
                clean(&format!("{main_note} | {surf_note}"), 700),
            )
        }
        SurfaceKind::LocalServiceHttp(url) => {
            let cmd = format!("curl -fsS {url}");
            let (surf_ok, surf_note) = match check_local_service_health(url).await {
                Ok(n) => (true, n),
                Err(e) => (false, e),
            };
            (
                main_ok && surf_ok,
                "local-http+github-graphql".into(),
                cmd,
                clean(&format!("{main_note} | {surf_note}"), 700),
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn is_fix_covered(
    target: &QualTarget,
    fixed_by: &str,
    after_fix_at: &str,
    det_updated_at: &str,
    installed: Option<&InstalledAppInfo>,
    next_cat: Option<&CatalogEntry>,
    target_channel_cat: Option<&CatalogEntry>,
    pulses: &HashMap<String, RepoMainPulse>,
    pr_cache: &mut HashMap<(String, u64, String), Option<PrMergeMeta>>,
) -> (bool, String) {
    match target {
        QualTarget::InstalledApp { app_id, repo, .. } => {
            let Some(inst) = installed else {
                return (false, format!("`{app_id}` is not installed locally"));
            };
            if inst.state != "current" || inst.sha.is_empty() {
                return (
                    false,
                    format!("`{app_id}` installed state is `{}`", inst.state),
                );
            }
            let installed_is_current = target_channel_cat
                .or(next_cat)
                .is_some_and(|c| !c.sha.is_empty() && c.sha == inst.sha);
            let next_pub_same_sha = next_cat
                .filter(|c| c.sha == inst.sha)
                .map(|c| c.published_at.as_str())
                .unwrap_or("");
            let release_pub = if !next_pub_same_sha.is_empty() {
                next_pub_same_sha
            } else {
                inst.published_at.as_str()
            };
            let release_pub_ts = parse_iso_secs(release_pub);

            if let Some(after_ts) = parse_iso_secs(after_fix_at) {
                if release_pub_ts.is_none_or(|rt| rt < after_ts) {
                    return (
                        false,
                        format!(
                            "sighting at `{after_fix_at}` is newer than installed release `{release_pub}`"
                        ),
                    );
                }
            }

            if let Some((fix_repo, pr_num)) = parse_fixed_by_pr(fixed_by) {
                let commit_hint = fix_repo
                    .eq_ignore_ascii_case(repo)
                    .then_some(inst.sha.as_str());
                let Some(meta) =
                    fetch_pr_and_commit_meta(&fix_repo, pr_num, commit_hint, pr_cache).await
                else {
                    return (
                        false,
                        format!("unable to verify PR `{fix_repo}#{pr_num}` via GraphQL"),
                    );
                };
                if !meta.merged {
                    return (false, format!("PR `{fix_repo}#{pr_num}` is not merged"));
                }
                let merged_ts = parse_iso_secs(&meta.merged_at);
                if fix_repo.eq_ignore_ascii_case(repo) {
                    let sha_matches =
                        !meta.merge_commit_oid.is_empty() && meta.merge_commit_oid == inst.sha;
                    let commit_covers = meta
                        .commit_date
                        .as_deref()
                        .and_then(parse_iso_secs)
                        .zip(merged_ts)
                        .is_some_and(|(cd, mt)| cd >= mt);
                    let pub_covers = release_pub_ts
                        .zip(merged_ts)
                        .is_some_and(|(rt, mt)| rt >= mt);
                    let covered = if meta.commit_date.is_some() {
                        sha_matches || commit_covers
                    } else {
                        sha_matches || pub_covers
                    };
                    if !covered {
                        return (
                            false,
                            format!(
                                "installed `{app_id}` ({}) predates `{fix_repo}#{pr_num}` merged at `{}`",
                                short_sha(&inst.sha),
                                meta.merged_at
                            ),
                        );
                    }
                    if !installed_is_current && !pub_covers && !sha_matches {
                        return (
                            false,
                            format!("installed `{app_id}` is behind published channel SHA"),
                        );
                    }
                    return (
                        true,
                        format!(
                            "{fix_repo}#{pr_num} covered in installed `{}`",
                            short_sha(&inst.sha)
                        ),
                    );
                }
                if !installed_is_current {
                    return (false, format!("installed `{app_id}` is not current"));
                }
                if let Some(fix_pulse) = pulses.get(&fix_repo) {
                    let pulse_ts = parse_iso_secs(&fix_pulse.committed_date);
                    let pulse_covers = fix_pulse.all_terminal_and_green
                        && pulse_ts.zip(merged_ts).is_some_and(|(pt, mt)| pt >= mt);
                    if !pulse_covers {
                        return (
                            false,
                            format!("upstream `{fix_repo}` main pulse not green after `{fix_repo}#{pr_num}`"),
                        );
                    }
                }
                return (
                    true,
                    format!("cross-repo `{fix_repo}#{pr_num}` merged and `{app_id}` current"),
                );
            }

            if !installed_is_current {
                return (false, format!("installed `{app_id}` is not current"));
            }
            let upd_ts = parse_iso_secs(det_updated_at);
            if let (Some(rt), Some(ut)) = (release_pub_ts, upd_ts) {
                if rt < ut
                    && !fixed_by
                        .to_ascii_lowercase()
                        .contains("never actually broken")
                {
                    return (
                        false,
                        format!("installed release `{release_pub}` predates fix update `{det_updated_at}`"),
                    );
                }
            }
            (
                true,
                format!("installed `{app_id}` current on `{}`", short_sha(&inst.sha)),
            )
        }
        QualTarget::LiveSurfaceRepo { repo, .. } => {
            let Some(pulse) = pulses.get(repo.as_str()) else {
                return (false, format!("missing main pulse for `{repo}`"));
            };
            if !pulse.all_terminal_and_green {
                return (false, format!("`{repo}` main pulse is not green"));
            }
            let pulse_ts = parse_iso_secs(&pulse.committed_date);
            if let Some(after_ts) = parse_iso_secs(after_fix_at) {
                if pulse_ts.is_none_or(|pt| pt < after_ts) {
                    return (
                        false,
                        format!(
                            "sighting `{after_fix_at}` is newer than main `{}`",
                            pulse.committed_date
                        ),
                    );
                }
            }
            if let Some((fix_repo, pr_num)) = parse_fixed_by_pr(fixed_by) {
                let Some(meta) = fetch_pr_and_commit_meta(&fix_repo, pr_num, None, pr_cache).await
                else {
                    return (
                        false,
                        format!("unable to verify PR `{fix_repo}#{pr_num}` via GraphQL"),
                    );
                };
                if !meta.merged {
                    return (false, format!("PR `{fix_repo}#{pr_num}` is not merged"));
                }
                let merged_ts = parse_iso_secs(&meta.merged_at);
                if fix_repo.eq_ignore_ascii_case(repo) {
                    if pulse_ts.zip(merged_ts).is_none_or(|(pt, mt)| pt < mt) {
                        return (
                            false,
                            format!(
                                "`{repo}` main commit `{}` predates `{fix_repo}#{pr_num}`",
                                pulse.committed_date
                            ),
                        );
                    }
                } else if let Some(fix_pulse) = pulses.get(&fix_repo) {
                    let fp_ts = parse_iso_secs(&fix_pulse.committed_date);
                    if !fix_pulse.all_terminal_and_green
                        || fp_ts.zip(merged_ts).is_none_or(|(pt, mt)| pt < mt)
                    {
                        return (
                            false,
                            format!("upstream `{fix_repo}` main pulse not green after `{fix_repo}#{pr_num}`"),
                        );
                    }
                }
            }
            (
                true,
                format!("`{repo}` main green at `{}`", short_sha(&pulse.head_oid)),
            )
        }
    }
}

fn pulse_is_pending_without_failure(pulse: &RepoMainPulse) -> bool {
    if pulse.all_terminal_and_green {
        return false;
    }
    let any_failed = pulse.workflow_runs.iter().any(|r| {
        matches!(
            r.conclusion.to_ascii_uppercase().as_str(),
            "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
        )
    }) || matches!(
        pulse.status_check_rollup.to_ascii_uppercase().as_str(),
        "FAILURE" | "ERROR"
    );
    if any_failed {
        return false;
    }
    pulse
        .workflow_runs
        .iter()
        .any(|r| !r.status.eq_ignore_ascii_case("COMPLETED"))
        || pulse.status_check_rollup.eq_ignore_ascii_case("PENDING")
        || pulse.workflow_runs.is_empty()
}

/// True when the papercut text records a `QUALIFIED: <command> -> <result>` line whose result
/// is not a failure. A merged PR alone never satisfies this, so the papercut stays `fixed`.
fn original_path_requalified(det: &crate::probes::PapercutDetail) -> bool {
    [
        &det.symptom,
        &det.sightings,
        &det.fixed_by,
        &det.verified_by,
    ]
    .iter()
    .flat_map(|t| t.lines())
    .any(|l| {
        let Some(rest) = l.trim().split("QUALIFIED:").nth(1) else {
            return false;
        };
        let Some((cmd, result)) = rest.split_once("->") else {
            return false;
        };
        let r = result.to_ascii_lowercase();
        !cmd.trim().is_empty()
            && !r.trim().is_empty()
            && !["fail", "error", "unknown", "not run", "pending", "panic"]
                .iter()
                .any(|bad| r.contains(bad))
    })
}

/// Queues original-symptom qualification WorkItems for at most `max` `fixed` papercuts that carry
/// a runnable original command and no recorded `QUALIFIED:` result, oldest fix first. The item id
/// is deterministic per slug and creation is create-only, so an already-queued, in-flight or
/// finished qualification for the same slug is never duplicated. Returns the queued slugs.
pub async fn queue_original_symptom_qualifications(
    sup: &CompanySupervisor,
    max: usize,
) -> Vec<String> {
    let mut queued = Vec::new();
    if max == 0 {
        return queued;
    }
    let disc = QualificationDiscovery::load();
    let mut items = fetch_fixed_items(&disc).await;
    items.sort_by(
        |a, b| match (a.after_fix_at.is_empty(), b.after_fix_at.is_empty()) {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => a.after_fix_at.cmp(&b.after_fix_at),
        },
    );
    let open_work = crate::work_index::open_items(&sup.db)
        .await
        .unwrap_or_default();
    for item in items {
        if queued.len() >= max {
            break;
        }
        let Some(det) = probe_papercut_detail(&item.slug).await else {
            continue;
        };
        if !det.state.eq_ignore_ascii_case("fixed") || original_path_requalified(&det) {
            continue;
        }
        let Some(cmd) = crate::autonomy::original_symptom_command(&det.symptom, &det.sightings)
        else {
            continue;
        };
        let item_id = format!(
            "qual-{}",
            crate::autonomy::stable_papercut_item_id(&det.slug).trim_start_matches("pc-")
        );
        let in_flight = open_work
            .iter()
            .any(|w| w.record.get("item_id").and_then(Value::as_str) == Some(item_id.as_str()));
        if in_flight {
            continue;
        }
        let repo = crate::registry_catalog::normalize_repo_ref(&det.repo)
            .unwrap_or_else(|| det.repo.trim().to_string());
        let now = now_rfc3339();
        let record = json!({
            "item_id": item_id,
            "title": format!("[QUALIFY] {}", det.title),
            "work_kind": "papercut_qualification",
            "owner_agent": OWNER,
            "requested_by": OWNER,
            "work_status": "cto_review",
            "domain": repo,
            "summary": format!(
                "Qualify `{}` against its original symptom.\n{}",
                det.slug,
                crate::autonomy::original_symptom_brief(&det.symptom, &det.sightings)
            ),
            "validation_signal": format!("QUALIFIED: {} -> <result>", cmd),
            "cto_verdict": "pending",
            "cto_notes": "Bounded original-symptom qualification for a fixed-but-unverified papercut.",
            "created_at": now,
            "updated_at": now,
        });
        if sup
            .db
            .create_record(SCHEMA_WORK_ITEM, &item_id, None, record)
            .await
            .is_ok()
        {
            queued.push(det.slug.clone());
        }
    }
    queued
}

async fn close_papercut_verified(
    slug: &str,
    evidence: &str,
    verified_by: &str,
) -> Result<String, String> {
    if let Some(det) = probe_papercut_detail(slug).await {
        if !original_path_requalified(&det) {
            return Err(
                "no successful `QUALIFIED: <command> -> <result>` re-run of the original symptom recorded; keeping `fixed`"
                    .to_string(),
            );
        }
    }
    let cli_bin = crate::registry_catalog::resolve_declared_defect_cli()
        .ok_or_else(|| "declared defect tracker CLI is unavailable".to_string())?;
    let (ok, so, se, _, _) = exec_cmd(
        &cli_bin,
        &[
            "close",
            slug,
            "--state",
            "verified",
            "--evidence",
            evidence,
            "--verified-by",
            verified_by,
        ],
        None,
        false,
        8,
        "pc_close",
    )
    .await;
    if ok {
        invalidate_papercut_probe_cache();
        Ok(clean(&so, 160))
    } else {
        Err(clean(if se.trim().is_empty() { &so } else { &se }, 180))
    }
}

fn build_verify_cmd_string(slug: &str, evidence: &str, verified_by: &str) -> String {
    let cli_name = crate::registry_catalog::resolve_declared_defect_cli_name();
    format!(
        "{} close {} --state verified --evidence {:?} --verified-by {:?}",
        cli_name, slug, evidence, verified_by
    )
}

/// Runs a bounded clean-room qualification pass for up to 3 unverified `fixed` papercuts across
/// installed LastDB apps and live verifiable web/registry/ops surfaces (`20m` cooldown unless
/// `force_slug` is provided), deduplicating passing `(papercut_slug, published_sha)` and
/// `(app_id, published_sha)` pairs, enforcing a 6h cooldown on failing SHAs, closing covered
/// passing papercuts as `verified`, and filing canonical `p1` portability papercuts on failure.
pub async fn run_isolated_qualification_pass(
    sup: &CompanySupervisor,
    force_slug: Option<&str>,
) -> Value {
    if force_slug.is_none() {
        let in_cd = match cooldown().lock() {
            Ok(g) if g.as_ref().is_some_and(|t| t.elapsed() < COOLDOWN) => true,
            Ok(mut g) => {
                *g = Some(Instant::now());
                false
            }
            Err(_) => true,
        };
        if in_cd {
            return json!({
                "inspected": 0,
                "qualified": Value::Null,
                "qualified_dossiers": [],
                "verified_closed": [],
                "total_dossiers": list_qualification_dossiers(&sup.db).await.len()
            });
        }
    }

    let existing = list_qualification_dossiers(&sup.db).await;
    let now_s = now_epoch_secs();

    let mut passed_slug_sha: HashSet<(String, String)> = HashSet::new();
    let mut passed_app_sha: HashMap<(String, String), QualificationDossier> = HashMap::new();
    let mut failed_recent: HashSet<(String, String)> = HashSet::new();

    for d in &existing {
        let sha = d.published_sha.trim().to_string();
        if sha.is_empty() || sha == "unknown" {
            continue;
        }
        if d.probe_passed {
            if !d.papercut_slug.is_empty() {
                passed_slug_sha.insert((d.papercut_slug.clone(), sha.clone()));
            }
            if !d.app_id.is_empty() {
                passed_app_sha
                    .entry((d.app_id.clone(), sha))
                    .or_insert_with(|| d.clone());
            }
        } else if parse_iso_secs(&d.qualified_at)
            .is_some_and(|ts| now_s.saturating_sub(ts) < FAILED_RETRY_COOLDOWN_SECS)
        {
            if !d.papercut_slug.is_empty() {
                failed_recent.insert((d.papercut_slug.clone(), sha.clone()));
            }
            if !d.app_id.is_empty() {
                failed_recent.insert((d.app_id.clone(), sha));
            }
        }
    }

    let disc = QualificationDiscovery::load();
    let fixed_items: Vec<FixedListItem> = match force_slug {
        Some(s) => vec![FixedListItem {
            slug: s.trim().to_string(),
            after_fix_at: String::new(),
        }],
        None => fetch_fixed_items(&disc).await,
    };

    let mut pulse_repos = disc.active_repos.clone();
    if pulse_repos.is_empty() {
        pulse_repos.push(crate::registry_catalog::self_repo());
    }
    let (installed_map, next_cat_res, stable_cat_res, pulses) = tokio::join!(
        fetch_installed_app_statuses(),
        fetch_prod_catalog("next"),
        fetch_prod_catalog("stable"),
        fetch_repos_main_pulse_batched(&pulse_repos),
    );

    let next_catalog = next_cat_res.as_ref().ok().map(|(_, m)| m);
    let stable_catalog = stable_cat_res.as_ref().ok().map(|(_, m)| m);
    let mut pr_cache: HashMap<(String, u64, String), Option<PrMergeMeta>> = HashMap::new();

    let mut inspected = 0usize;
    let mut probed_count = 0usize;
    let mut backfill_closed_count = 0usize;
    let mut skipped_deduped = 0usize;
    let mut total_dossiers = existing.len();
    let mut qualified_dossiers: Vec<QualificationDossier> = Vec::new();
    let mut verified_closed: Vec<String> = Vec::new();
    let mut filed_portability_papercuts: Vec<String> = Vec::new();

    let max_probes = if force_slug.is_some() {
        1
    } else {
        MAX_QUALIFY_PER_PASS
    };

    for item in fixed_items {
        if probed_count >= max_probes
            && (force_slug.is_some() || backfill_closed_count >= MAX_BACKFILL_VERIFY_PER_PASS)
        {
            break;
        }
        inspected += 1;
        let Some(det) = probe_papercut_detail(&item.slug).await else {
            continue;
        };
        if force_slug.is_none() && !det.state.eq_ignore_ascii_case("fixed") {
            continue;
        }
        let Some(target) = map_target(&det.repo, &det.component, &disc) else {
            continue;
        };

        let target_id = target.target_id().to_string();
        let (channel, ver, sha, installed_info, next_entry, target_ch_entry) = match &target {
            QualTarget::InstalledApp { app_id, .. } => {
                let inst = installed_map.get(app_id.as_str());
                let next_e = next_catalog.and_then(|m| m.get(app_id.as_str()));
                let ch = inst
                    .map(|i| i.channel.clone())
                    .filter(|c| !c.is_empty())
                    .unwrap_or_else(|| "next".to_string());
                let ch_cat = if ch == "stable" {
                    stable_catalog
                } else {
                    next_catalog
                };
                let ch_e = ch_cat.and_then(|m| m.get(app_id.as_str()));
                let ver = inst
                    .map(|i| i.version.clone())
                    .filter(|v| !v.is_empty() && v != "unknown")
                    .or_else(|| ch_e.map(|c| c.version.clone()))
                    .unwrap_or_else(|| "unknown".to_string());
                let sha = inst
                    .map(|i| i.sha.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| ch_e.map(|c| c.sha.clone()))
                    .unwrap_or_else(|| "unknown".to_string());
                (ch, ver, sha, inst, next_e, ch_e)
            }
            QualTarget::LiveSurfaceRepo { repo, .. } => {
                let sha = pulses
                    .get(repo.as_str())
                    .map(|p| p.head_oid.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".to_string());
                let ver = short_sha(&sha).to_string();
                ("main".to_string(), ver, sha, None, None, None)
            }
        };

        let (fix_covered, coverage_note) = is_fix_covered(
            &target,
            &det.fixed_by,
            &item.after_fix_at,
            &det.updated_at,
            installed_info,
            next_entry,
            target_ch_entry,
            &pulses,
            &mut pr_cache,
        )
        .await;

        let already_passed = passed_slug_sha.contains(&(det.slug.clone(), sha.clone()))
            || passed_app_sha.contains_key(&(target_id.clone(), sha.clone()));

        if force_slug.is_none() && already_passed {
            skipped_deduped += 1;
            if det.state.eq_ignore_ascii_case("fixed")
                && fix_covered
                && backfill_closed_count < MAX_BACKFILL_VERIFY_PER_PASS
            {
                if let Some(prev) = existing
                    .iter()
                    .find(|d| {
                        d.probe_passed && d.papercut_slug == det.slug && d.published_sha == sha
                    })
                    .or_else(|| passed_app_sha.get(&(target_id.clone(), sha.clone())))
                {
                    let ev = clean(
                        &format!(
                            "Isolated {} probe passed for {} {} ({}, {}) — {} ({})",
                            prev.isolated_env,
                            prev.app_id,
                            prev.published_version,
                            short_sha(&prev.published_sha),
                            prev.channel,
                            prev.output_excerpt,
                            coverage_note
                        ),
                        280,
                    );
                    if close_papercut_verified(&det.slug, &ev, &prev.probe_command)
                        .await
                        .is_ok()
                    {
                        backfill_closed_count += 1;
                        verified_closed.push(det.slug.clone());
                        let _ = sup
                            .log_ledger(
                                OWNER,
                                "QUALIFICATION_PAPERCUT_VERIFIED",
                                &det.slug,
                                "approved",
                                &format!(
                                    "Closed `{}` (`--state verified`) via passing {} ({}) probe",
                                    det.slug,
                                    prev.app_id,
                                    short_sha(&prev.published_sha)
                                ),
                                json!({
                                    "papercut_slug": det.slug,
                                    "app_id": prev.app_id,
                                    "published_sha": prev.published_sha,
                                    "probe_command": prev.probe_command,
                                    "coverage": coverage_note,
                                }),
                            )
                            .await;
                    }
                }
            }
            continue;
        }

        if force_slug.is_none()
            && (failed_recent.contains(&(det.slug.clone(), sha.clone()))
                || failed_recent.contains(&(target_id.clone(), sha.clone())))
        {
            skipped_deduped += 1;
            continue;
        }

        if force_slug.is_none() {
            if let QualTarget::LiveSurfaceRepo { repo, .. } = &target {
                if pulses
                    .get(repo.as_str())
                    .is_some_and(pulse_is_pending_without_failure)
                {
                    continue;
                }
            }
        }

        if probed_count >= max_probes {
            continue;
        }
        probed_count += 1;

        let (probe_passed, isolated_env, probe_command, output_excerpt, canonical_err) =
            match &target {
                QualTarget::InstalledApp {
                    bin, probe_args, ..
                } => {
                    if installed_info.is_none_or(|i| i.state != "current") {
                        (
                            false,
                            "local-install-check".into(),
                            format!("lastdb app status {target_id}"),
                            format!(
                                "installed state is `{}`",
                                installed_info.map_or("not_installed", |i| i.state.as_str())
                            ),
                            String::new(),
                        )
                    } else {
                        let td = env::temp_dir().join(format!("lastcorp-qual-{}", Uuid::new_v4()));
                        match tokio::fs::create_dir_all(&td).await {
                            Err(e) => (
                                false,
                                "isolated-tmpdir-error".into(),
                                format!("~/.local/bin/{bin} {}", probe_args.join(" ")),
                                format!("mkdir failed: {e}"),
                                format!("mkdir failed: {e}"),
                            ),
                            Ok(()) => {
                                let res = run_installed_app_probe(&td, bin, probe_args).await;
                                let (ok, _, _, _, unsup) = exec_cmd(
                                    "lastdb",
                                    &["dev", "down", "--delete"],
                                    Some(&td),
                                    false,
                                    10,
                                    "down",
                                )
                                .await;
                                if !ok && unsup {
                                    let _ = exec_cmd(
                                        "lastdb",
                                        &["dev", "down"],
                                        Some(&td),
                                        false,
                                        10,
                                        "down",
                                    )
                                    .await;
                                }
                                let _ = tokio::fs::remove_dir_all(&td).await;
                                res
                            }
                        }
                    }
                }
                QualTarget::LiveSurfaceRepo { kind, repo, .. } => {
                    let (ok, env_lbl, cmd_str, excerpt) = run_live_surface_probe(
                        kind,
                        repo,
                        pulses.get(repo.as_str()),
                        &next_cat_res,
                        &stable_cat_res,
                    )
                    .await;
                    (ok, env_lbl, cmd_str, excerpt, String::new())
                }
            };

        let ev_text = clean(
            &format!(
                "Isolated {isolated_env} probe passed for {target_id} {ver} ({}, {channel}) — {output_excerpt} ({coverage_note})",
                short_sha(&sha)
            ),
            280,
        );
        let operator_verify_cmd = if probe_passed && fix_covered {
            build_verify_cmd_string(&det.slug, &ev_text, &probe_command)
        } else {
            String::new()
        };

        let dossier = QualificationDossier {
            papercut_slug: det.slug.clone(),
            app_id: target_id.clone(),
            repo: if det.repo.trim().is_empty() {
                target.canonical_repo().to_string()
            } else {
                det.repo.clone()
            },
            fixed_by: det.fixed_by.clone(),
            channel,
            published_version: ver,
            published_sha: sha.clone(),
            isolated_env,
            probe_command,
            probe_passed,
            output_excerpt,
            operator_verify_cmd,
            qualified_at: now_rfc3339(),
        };
        total_dossiers = upsert_dossier(&sup.db, &dossier).await;

        if dossier.probe_passed {
            passed_slug_sha.insert((det.slug.clone(), sha.clone()));
            passed_app_sha.insert((target_id.clone(), sha.clone()), dossier.clone());

            if det.state.eq_ignore_ascii_case("fixed") && fix_covered {
                let closed_ok =
                    close_papercut_verified(&det.slug, &ev_text, &dossier.probe_command)
                        .await
                        .is_ok();
                if closed_ok {
                    verified_closed.push(det.slug.clone());
                }
                let (act, verd, msg) = if closed_ok {
                    (
                        "QUALIFICATION_PAPERCUT_VERIFIED",
                        "approved",
                        format!(
                            "Clean-room probe passed and closed `{}` (`--state verified`) for `{}` {} ({})",
                            det.slug,
                            dossier.app_id,
                            dossier.published_version,
                            short_sha(&dossier.published_sha)
                        ),
                    )
                } else {
                    (
                        "QUALIFICATION_DOSSIER_READY",
                        "approved",
                        format!(
                            "Isolated clean-room probe passed for `{}` (`{}` {} on `{}`); auto-close skipped/failed",
                            dossier.papercut_slug, dossier.app_id, dossier.published_version, dossier.channel
                        ),
                    )
                };
                let _ = sup
                    .log_ledger(
                        OWNER,
                        act,
                        &dossier.papercut_slug,
                        verd,
                        &msg,
                        json!(&dossier),
                    )
                    .await;
            } else {
                let _ = sup
                    .log_ledger(
                        OWNER,
                        "QUALIFICATION_DOSSIER_READY",
                        &dossier.papercut_slug,
                        "info",
                        &format!(
                            "Probe passed for `{}` {} ({}), keeping `{}` in `fixed` ({})",
                            dossier.app_id,
                            dossier.published_version,
                            short_sha(&dossier.published_sha),
                            det.slug,
                            coverage_note
                        ),
                        json!(&dossier),
                    )
                    .await;
            }
        } else {
            failed_recent.insert((det.slug.clone(), sha.clone()));
            failed_recent.insert((target_id.clone(), sha.clone()));
            let d = format!(
                "Isolated clean-room qualification probe failed for {} {} ({} @ {}): {} [cmd: {}]",
                dossier.app_id,
                dossier.published_version,
                dossier.channel,
                short_sha(&dossier.published_sha),
                dossier.output_excerpt,
                dossier.probe_command
            );
            if let Some(cli_bin) = crate::registry_catalog::resolve_declared_defect_cli() {
                if exec_cmd(
                    &cli_bin,
                    &["see", &dossier.papercut_slug, "--text", &d],
                    None,
                    false,
                    8,
                    "see",
                )
                .await
                .0
                {
                    invalidate_papercut_probe_cache();
                }
            }
            if matches!(target, QualTarget::InstalledApp { .. }) && !canonical_err.is_empty() {
                let exit_lbl = dossier
                    .output_excerpt
                    .split("app_probe=")
                    .nth(1)
                    .and_then(|s| s.split(':').next())
                    .map(str::trim)
                    .unwrap_or("failed");
                if let Some(filed_slug) = file_app_portability_p1(
                    &dossier.app_id,
                    target.canonical_repo(),
                    exit_lbl,
                    &canonical_err,
                    &d,
                )
                .await
                {
                    filed_portability_papercuts.push(filed_slug);
                }
            }
            let _ = sup
                .log_ledger(
                    OWNER,
                    "QUALIFICATION_REGRESSION_DETECTED",
                    &dossier.papercut_slug,
                    "attention",
                    &format!(
                        "Isolated clean-room probe failed for `{}` (`{}`): {}",
                        dossier.papercut_slug, dossier.app_id, dossier.output_excerpt
                    ),
                    json!(&dossier),
                )
                .await;
        }

        qualified_dossiers.push(dossier);
    }

    let queued_qualifications = if force_slug.is_none() {
        queue_original_symptom_qualifications(sup, MAX_QUALIFY_PER_PASS).await
    } else {
        Vec::new()
    };
    let first_qualified = qualified_dossiers
        .first()
        .map(|d| json!(d))
        .unwrap_or(Value::Null);
    json!({
        "inspected": inspected,
        "qualified": first_qualified,
        "qualified_dossiers": qualified_dossiers,
        "verified_closed": verified_closed,
        "queued_qualifications": queued_qualifications,
        "skipped_deduped": skipped_deduped,
        "filed_portability_papercuts": filed_portability_papercuts,
        "total_dossiers": total_dossiers,
    })
}
