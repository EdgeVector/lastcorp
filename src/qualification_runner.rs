use crate::company::CompanySupervisor;
use crate::lastdb::LastDbClient;
use crate::probes::{invalidate_papercut_probe_cache, probe_papercut_detail};
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    env,
    path::Path,
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::process::Command;
use uuid::Uuid;

const COOLDOWN: Duration = Duration::from_secs(20 * 60);
const OWNER: &str = "AppEcosystemGuardian";
const DOC_SLUG: &str = "qualification-dossiers";
const APPS: [(&str, &str, &str); 13] = [
    ("brain", "brain", "--version"),
    ("configurations", "configurations", "--help"),
    ("lastcorp", "lastcorp", "--version"),
    ("lastdb-browser", "lastdb-browser", "--version"),
    ("lastsecrets", "lastsecrets", "schema-json"),
    ("lastseek", "lastseek", "--version"),
    ("org", "org", "--help"),
    ("papercuts", "papercut", "--version"),
    ("people", "people", "--help"),
    ("reconciler", "reconciler", "schemas"),
    ("remote", "remote", "--help"),
    ("state-machine", "state-machine", "--help"),
    ("vectorplace", "vectorplace", "--version"),
];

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

/// Runs `prog` with `{home}/.local/bin` on `PATH`; returns `(ok, stdout, summary, unsupported)`.
async fn exec_cmd(
    prog: &str,
    args: &[&str],
    td: Option<&Path>,
    secs: u64,
    lbl: &str,
) -> (bool, String, String, bool) {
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
        cmd.env_remove("LASTDB_SOCKET_PATH")
            .env_remove("FOLDDB_SOCKET_PATH");
    }
    if let Some(d) = td {
        cmd.current_dir(d)
            .env("TMPDIR", d)
            .env("LASTDB_APP_DATA", d.join("app-data"));
    }
    let out = match tokio::time::timeout(Duration::from_secs(secs), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return (
                false,
                String::new(),
                format!("{lbl}=err({})", clean(&e.to_string(), 90)),
                false,
            )
        }
        Err(_) => {
            return (
                false,
                String::new(),
                format!("{lbl}=timeout({secs}s)"),
                false,
            )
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
    let line = so
        .lines()
        .chain(se.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let rc = out
        .status
        .code()
        .map_or_else(|| "sig".into(), |c| c.to_string());
    let sum = if line.is_empty() {
        format!("{lbl}=rc({rc})")
    } else {
        format!("{lbl}=rc({rc}): {}", clean(line, 150))
    };
    (out.status.success(), so, sum, unsup)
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
    let _ = db.upsert_with(SCHEMA_AGENT_DOC, OWNER, Some(DOC_SLUG), |cur| {
        let mut list = parse_dossiers(cur.and_then(|e| e.record.get("body_markdown").and_then(Value::as_str)));
        list.retain(|d| d.papercut_slug != dossier.papercut_slug);
        list.insert(0, dossier.clone());
        list.truncate(50);
        count = list.len();
        json!({ "owner_id": OWNER, "doc_slug": DOC_SLUG, "title": "AppEcosystemGuardian — Isolated Qualification Dossiers",
            "doc_kind": "qualification", "body_markdown": serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()),
            "updated_by_agent": OWNER, "updated_at": now })
    }).await;
    count
}

fn map_app(repo: &str, comp: &str) -> Option<(&'static str, &'static str, &'static str)> {
    if crate::failure_intake::is_retired_or_paused_repo_or_component(repo, comp) {
        return None;
    }
    let (r, c) = (
        repo.trim().to_ascii_lowercase(),
        comp.trim().to_ascii_lowercase(),
    );
    if ["kanban", "situation", "routine"]
        .iter()
        .any(|k| r.contains(k) || c.contains(k))
    {
        return None;
    }
    let resolve = |t: &str| {
        let id = match t {
            "brain-mcp" => "brain",
            "last-corp" => "lastcorp",
            "papercut" => "papercuts",
            "ra" | "rad" => "remote",
            "sm" => "state-machine",
            x => x,
        };
        APPS.iter().copied().find(|(app_id, _, _)| *app_id == id)
    };
    let slug = r.rsplit('/').next().unwrap_or(r.as_str()).trim();
    if !slug.is_empty() && slug != "-" {
        return resolve(slug);
    }
    let base = c.strip_suffix("-ci").unwrap_or(c.as_str()).trim();
    resolve(base).or_else(|| {
        APPS.iter().copied().find(|(id, bin, _)| {
            base.starts_with(&format!("{id}-")) || base.starts_with(&format!("{bin}-"))
        })
    })
}

async fn fetch_release(app_id: &str) -> (String, String, String) {
    for ch in ["next", "stable"] {
        let args = ["app", "list", "--env", "prod", "--channel", ch, "--json"];
        let (ok, so, _, _) = exec_cmd("lastdb", &args, None, 10, "list").await;
        if ok {
            if let (Some(s), Some(e)) = (so.find('{'), so.rfind('}')) {
                if e >= s {
                    if let Ok(obj) = serde_json::from_str::<Value>(&so[s..=e]) {
                        if let Some(v) = obj.get("apps").and_then(Value::as_array).and_then(|a| {
                            a.iter()
                                .find(|x| x.get("app_id").and_then(Value::as_str) == Some(app_id))
                        }) {
                            let ver = v
                                .get("app_version")
                                .or_else(|| v.get("version"))
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            return (
                                ch.into(),
                                ver.into(),
                                v.get("sha")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown")
                                    .into(),
                            );
                        }
                    }
                }
            }
        }
    }
    let (_, so, _, _) = exec_cmd(
        "lastdb",
        &["app", "status", app_id, "--json"],
        None,
        6,
        "st",
    )
    .await;
    if let (Some(s), Some(e)) = (so.find('['), so.rfind(']')) {
        if e >= s {
            if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&so[s..=e]) {
                if let Some(r) = arr.first().and_then(|v| v.get("receipt")) {
                    let ch = r
                        .get("channel")
                        .and_then(Value::as_str)
                        .unwrap_or("next")
                        .into();
                    let ver = r
                        .get("version")
                        .or_else(|| r.pointer("/listing/app_version"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .into();
                    let sha = r
                        .get("sha")
                        .or_else(|| r.pointer("/listing/sha"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .into();
                    return (ch, ver, sha);
                }
            }
        }
    }
    ("next".into(), "unknown".into(), "unknown".into())
}

async fn fetch_fixed_slugs() -> Vec<String> {
    let (_, so, _, _) = exec_cmd(
        "papercut",
        &["list", "--state", "fixed", "--limit", "200"],
        None,
        8,
        "pc",
    )
    .await;
    let mut rows: Vec<(u8, u8, String)> = so
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.trim().split('\t').collect();
            if cols.len() < 7 {
                return None;
            }
            let (slug, comp) = (cols[0].trim(), cols[3].trim());
            if slug.is_empty()
                || crate::failure_intake::is_retired_or_paused_repo_or_component("", comp)
            {
                return None;
            }
            let hint = u8::from(
                !(map_app("", comp).is_some()
                    || comp.contains("sharing")
                    || ["people", "brain", "vectorplace"]
                        .iter()
                        .any(|k| slug.contains(k))),
            );
            let sev = match cols
                .get(2)
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("p0") => 0,
                Some("p1") => 1,
                Some("p2") => 2,
                _ => 3,
            };
            Some((hint, sev, slug.into()))
        })
        .collect();
    rows.sort_by_key(|(h, s, _)| (*h, *s));
    rows.into_iter().map(|(_, _, slug)| slug).collect()
}

async fn run_probe(td: &Path, bin: &str, arg: &str) -> (bool, String, String, String) {
    let bin_path = format!("{}/.local/bin/{bin}", crate::config_env::home_dir());
    let (up_ok, _, up_sum, up_unsup) =
        exec_cmd("lastdb", &["dev", "up"], Some(td), 25, "dev_up").await;
    let mut notes = Vec::new();
    let (dev_sup, dev_ok) = if up_ok {
        let (ex_ok, _, ex_sum, _) = exec_cmd(
            "lastdb",
            &["dev", "exec", "owner", "--", "lastdb", "status"],
            Some(td),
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
    let (app_ok, _, app_sum, _) = exec_cmd(&bin_path, &[arg], Some(td), 10, "app_probe").await;
    notes.push(app_sum);
    let env_lbl = if dev_sup {
        "lastdb-dev+tmpdir"
    } else {
        "isolated-tmpdir (lastdb dev unsupported)"
    }
    .into();
    let cmd_str = if dev_sup {
        format!("lastdb dev up && lastdb dev exec owner -- lastdb status && ~/.local/bin/{bin} {arg} && lastdb dev down")
    } else {
        format!("~/.local/bin/{bin} {arg}")
    };
    (
        dev_ok && app_ok,
        env_lbl,
        cmd_str,
        clean(&notes.join(" | "), 700),
    )
}

/// Runs a bounded clean-room qualification pass for at most 1 `fixed` active-app papercut (`20m`
/// cooldown unless `force_slug` is provided), recording a `QualificationDossier` with an explicit
/// operator `papercut close --state verified` command or filing a live regression sighting.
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
            return json!({ "inspected": 0, "qualified": Value::Null, "total_dossiers": list_qualification_dossiers(&sup.db).await.len() });
        }
    }
    let existing = list_qualification_dossiers(&sup.db).await;
    let slugs = match force_slug {
        Some(s) => vec![s.trim().into()],
        None => fetch_fixed_slugs().await,
    };
    let (now_s, mut inspected, mut chosen) = (now_epoch_secs(), 0usize, None);
    for slug in slugs.into_iter().take(10) {
        inspected += 1;
        let Some(det) = probe_papercut_detail(&slug).await else {
            continue;
        };
        let Some((app_id, bin, arg)) = map_app(&det.repo, &det.component) else {
            continue;
        };
        if force_slug.is_none() {
            let already_handled = existing
                .iter()
                .find(|d| d.papercut_slug == det.slug && d.fixed_by == det.fixed_by)
                .is_some_and(|p| {
                    p.probe_passed
                        || parse_rfc3339_secs(&p.qualified_at)
                            .is_some_and(|ts| now_s.saturating_sub(ts) < 6 * 3600)
                });
            if !det.state.eq_ignore_ascii_case("fixed") || already_handled {
                continue;
            }
        }
        chosen = Some((det, app_id, bin, arg));
        break;
    }
    let Some((det, app_id, bin, arg)) = chosen else {
        return json!({ "inspected": inspected, "qualified": Value::Null, "total_dossiers": existing.len() });
    };
    let (channel, ver, sha) = fetch_release(app_id).await;
    let td = env::temp_dir().join(format!("lastcorp-qual-{}", Uuid::new_v4()));
    let (probe_passed, isolated_env, probe_command, output_excerpt) =
        match tokio::fs::create_dir_all(&td).await {
            Err(e) => (
                false,
                "isolated-tmpdir-error".into(),
                format!("~/.local/bin/{bin} {arg}"),
                format!("mkdir failed: {e}"),
            ),
            Ok(()) => {
                let res = run_probe(&td, bin, arg).await;
                let (ok, _, _, unsup) = exec_cmd(
                    "lastdb",
                    &["dev", "down", "--delete"],
                    Some(&td),
                    10,
                    "down",
                )
                .await;
                if !ok && unsup {
                    let _ = exec_cmd("lastdb", &["dev", "down"], Some(&td), 10, "down").await;
                }
                let _ = tokio::fs::remove_dir_all(&td).await;
                res
            }
        };
    let operator_verify_cmd = if !probe_passed {
        String::new()
    } else {
        let ev = clean(&format!("Isolated {isolated_env} probe passed for {app_id} {ver} ({}, {channel}) — {output_excerpt}", short_sha(&sha)), 260);
        if det.fixed_by.trim().is_empty() {
            format!("papercut close {} --state verified --evidence {ev:?} --verified-by {probe_command:?}", det.slug)
        } else {
            format!("papercut close {} --state verified --fixed-by {:?} --evidence {ev:?} --verified-by {probe_command:?}", det.slug, det.fixed_by)
        }
    };
    let dossier = QualificationDossier {
        papercut_slug: det.slug,
        app_id: app_id.into(),
        repo: det.repo,
        fixed_by: det.fixed_by,
        channel,
        published_version: ver,
        published_sha: sha,
        isolated_env,
        probe_command,
        probe_passed,
        output_excerpt,
        operator_verify_cmd,
        qualified_at: now_rfc3339(),
    };
    let total_dossiers = upsert_dossier(&sup.db, &dossier).await;
    let (act, verd, msg) = if dossier.probe_passed {
        ("QUALIFICATION_DOSSIER_READY", "approved", format!("Isolated clean-room probe passed for `{}` (`{}` {} on `{}`); operator verify command ready, Papercuts state unchanged", dossier.papercut_slug, dossier.app_id, dossier.published_version, dossier.channel))
    } else {
        let d = format!(
            "Isolated clean-room qualification probe failed for {} {} ({} @ {}): {} [cmd: {}]",
            dossier.app_id,
            dossier.published_version,
            dossier.channel,
            short_sha(&dossier.published_sha),
            dossier.output_excerpt,
            dossier.probe_command
        );
        if exec_cmd(
            "papercut",
            &["see", &dossier.papercut_slug, "--text", &d],
            None,
            8,
            "see",
        )
        .await
        .0
        {
            invalidate_papercut_probe_cache();
        }
        (
            "QUALIFICATION_REGRESSION_DETECTED",
            "attention",
            format!(
                "Isolated clean-room probe failed for `{}` (`{}`): {}",
                dossier.papercut_slug, dossier.app_id, dossier.output_excerpt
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
            json!(dossier),
        )
        .await;
    json!({ "inspected": inspected, "qualified": dossier, "total_dossiers": total_dossiers })
}
