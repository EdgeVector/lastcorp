use crate::company::CompanySupervisor;
use crate::lastdb::LastDbClient;
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::time_util::now_rfc3339;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

const DOGFOOD_OWNER: &str = "LastCorpDogfooder";
const ECOSYSTEM_DOC_SLUG: &str = "ecosystem-journeys";
const ECOSYSTEM_JSON_SLUG: &str = "ecosystem-journeys-json";
const ECOSYSTEM_COOLDOWN: Duration = Duration::from_secs(2 * 3600);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JourneyCheckResult {
    pub journey_id: String,
    pub title: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EcosystemDogfoodReport {
    pub executed_at: String,
    pub all_passed: bool,
    pub checks: Vec<JourneyCheckResult>,
    pub filed_papercuts: Vec<String>,
}

#[derive(Debug, Clone)]
struct GuestCliFailure {
    app_id: String,
    repo: String,
    exit_label: String,
    canonical_err: String,
    display: String,
}

fn claim_cooldown_slot(force_now: bool) -> bool {
    static LAST_RUN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let Ok(mut guard) = LAST_RUN.get_or_init(|| Mutex::new(None)).lock() else {
        return force_now;
    };
    let now = Instant::now();
    if !force_now && guard.is_some_and(|prev| now.duration_since(prev) < ECOSYSTEM_COOLDOWN) {
        return false;
    }
    *guard = Some(now);
    true
}

fn make_result(
    id: &str,
    title: &str,
    started: Instant,
    res: Result<String, String>,
) -> JourneyCheckResult {
    let (passed, detail) = match res {
        Ok(msg) => (true, msg),
        Err(err) => (false, err),
    };
    JourneyCheckResult {
        journey_id: id.into(),
        title: title.into(),
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        detail,
    }
}

fn parse_report_body(body: &str) -> Option<EcosystemDogfoodReport> {
    let trimmed = body.trim();
    if let Ok(parsed) = serde_json::from_str::<EcosystemDogfoodReport>(trimmed) {
        return Some(parsed);
    }
    let marker = "<!-- JSON:";
    let start = trimmed.find(marker)? + marker.len();
    let end = trimmed[start..].find("-->")?;
    serde_json::from_str::<EcosystemDogfoodReport>(trimmed[start..start + end].trim()).ok()
}

/// Reads the latest ecosystem dogfood report from `SCHEMA_AGENT_DOC` via batched keyed reads.
pub async fn read_latest_ecosystem_dogfood(db: &LastDbClient) -> Option<EcosystemDogfoodReport> {
    let keyed = db
        .read_keys(&[
            (SCHEMA_AGENT_DOC, DOGFOOD_OWNER, Some(ECOSYSTEM_JSON_SLUG)),
            (SCHEMA_AGENT_DOC, DOGFOOD_OWNER, Some(ECOSYSTEM_DOC_SLUG)),
        ])
        .await
        .ok()?;
    keyed.into_iter().flatten().find_map(|r| {
        r.record
            .get("body_markdown")
            .and_then(Value::as_str)
            .and_then(parse_report_body)
    })
}

async fn exec_cmd(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
    timeout_secs: u64,
) -> Result<(Option<i32>, String, String), String> {
    let home = crate::config_env::home_dir();
    let path_env = format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home,
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_remove("OBS_SENTRY_DSN")
        .env("PATH", path_env)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let is_lastdb = Path::new(program).file_name().and_then(|n| n.to_str()) == Some("lastdb");
    if is_lastdb {
        crate::config_env::configure_lastdb_subprocess_env(&mut cmd, true);
    } else {
        cmd.env_remove("LASTDB_APP")
            .env_remove("LASTDB_APP_ID")
            .env_remove("LASTDB_SOCKET_PATH")
            .env_remove("FOLDDB_SOCKET_PATH")
            .env_remove("LASTDB_SOCKET")
            .env_remove("LASTDB_APP_DATA")
            .env_remove("LASTDB_APP_CAPABILITY_ID");
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn `{}` failed: {}", program, e))?;
    if let (Some(payload), Some(mut stdin)) = (stdin_bytes, child.stdin.take()) {
        let _ = stdin.write_all(payload).await;
        let _ = stdin.shutdown().await;
    }
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "`{} {}` timed out ({}s)",
                program,
                args.join(" "),
                timeout_secs
            )
        })?
        .map_err(|e| format!("`{}` wait failed: {}", program, e))?;
    Ok((
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

async fn run_cmd(
    program: &str,
    args: &[&str],
    timeout_secs: u64,
) -> Result<(Option<i32>, String, String), String> {
    exec_cmd(program, args, None, &[], None, timeout_secs).await
}

fn runtime_user_markers(home: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in [
        std::env::var("USER").ok(),
        std::env::var("LOGNAME").ok(),
        Path::new(home)
            .file_name()
            .and_then(|s| s.to_str())
            .map(String::from),
    ]
    .into_iter()
    .flatten()
    {
        let t = raw.trim();
        if t.len() >= 3
            && !matches!(
                t.to_ascii_lowercase().as_str(),
                "root" | "runner" | "ubuntu" | "admin" | "guest" | "external_guest" | "user"
            )
            && !out.iter().any(|m: &String| m.eq_ignore_ascii_case(t))
        {
            out.push(t.to_string());
        }
    }
    out
}

fn detect_leak_or_crash(text: &str, home: &str, markers: &[String]) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if [
        "panicked at",
        "rust_backtrace",
        "traceback (most recent call last)",
        "segmentation fault",
        "sigsegv",
        "sigabrt",
    ]
    .iter()
    .any(|m| lower.contains(m))
    {
        return Some("crash/traceback output");
    }
    if (home.len() > 1 && home != "." && text.contains(home))
        || [
            "welcome back,",
            "good morning,",
            "good afternoon,",
            "good evening,",
        ]
        .iter()
        .any(|p| lower.contains(p))
    {
        return Some("leaked personal greeting or home path");
    }
    if lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| markers.iter().any(|m| m.eq_ignore_ascii_case(w)))
    {
        return Some("leaked runtime host username");
    }
    None
}

async fn check_single_guest_cli(
    name: &str,
    app_id: &str,
    repo: &str,
    bin: &Path,
    home: &str,
    guest_env: &[(&str, &str)],
    markers: &[String],
) -> Result<(), GuestCliFailure> {
    let mk_fail = |exit_label: String, canonical_err: String| {
        let display = if canonical_err.is_empty() {
            format!("{name}({exit_label})")
        } else {
            format!("{name}({exit_label}: {canonical_err})")
        };
        GuestCliFailure {
            app_id: app_id.to_string(),
            repo: repo.to_string(),
            exit_label,
            canonical_err,
            display,
        }
    };

    let bin_str = bin.to_string_lossy();
    let ver = exec_cmd(&bin_str, &["--version"], None, guest_env, None, 5)
        .await
        .map_err(|e| mk_fail("spawn_err".into(), e))?;
    let ver_text = format!("{}\n{}", ver.1, ver.2);
    let ver_low = ver_text.to_ascii_lowercase();
    let (used_help, code, std_out, std_err) = if ver.0 == Some(0)
        && !ver_text.trim().is_empty()
        && !ver_low.contains("unknown command")
        && !ver_low.contains("usage:")
        && !ver_low.contains("error:")
    {
        (false, ver.0, ver.1, ver.2)
    } else if detect_leak_or_crash(&ver_text, home, markers) == Some("crash/traceback output") {
        let err_line = crate::qualification_runner::canonical_bin_error_line(&ver.2, &ver.1, home);
        return Err(mk_fail("crash".into(), err_line));
    } else {
        let h = exec_cmd(&bin_str, &["--help"], None, guest_env, None, 5)
            .await
            .map_err(|e| mk_fail("spawn_err".into(), e))?;
        (true, h.0, h.1, h.2)
    };
    let text = format!("{std_out}\n{std_err}");
    let clean_exit = code == Some(0)
        || (used_help && code == Some(2) && text.to_ascii_lowercase().contains("usage:"));
    if !clean_exit || text.trim().is_empty() {
        let exit_label = code.map_or_else(|| "rc(sig)".into(), |c| format!("rc({c})"));
        let canonical_err =
            crate::qualification_runner::canonical_bin_error_line(&std_err, &std_out, home);
        return Err(mk_fail(exit_label, canonical_err));
    }
    if let Some(problem) = detect_leak_or_crash(&text, home, markers) {
        return Err(mk_fail("portability_leak".into(), problem.into()));
    }
    Ok(())
}

async fn journey_cli_guest_portability(
    home: &str,
    temp_dir: &Path,
) -> (JourneyCheckResult, Vec<GuestCliFailure>) {
    let started = Instant::now();
    let bin_dir = Path::new(home).join(".local/bin");
    let tmp_str = temp_dir.to_string_lossy();
    let guest_env = [
        ("USER", "external_guest"),
        ("LOGNAME", "external_guest"),
        ("TMPDIR", tmp_str.as_ref()),
    ];
    let markers = runtime_user_markers(home);
    let (mut tested, mut skipped, mut failures) = (Vec::new(), 0usize, Vec::new());

    let default_org = crate::registry_catalog::self_repo_org();
    let lastdb_repo = crate::registry_catalog::find_repo_by_slug("lastdb").unwrap_or_else(|| {
        if default_org.is_empty() {
            "lastdb".to_string()
        } else {
            format!("{}/lastdb", default_org)
        }
    });
    let mut cli_targets: Vec<(String, String, String)> =
        vec![("lastdb".to_string(), "lastdb".to_string(), lastdb_repo)];
    let mut seen_cmds: std::collections::HashSet<String> =
        ["lastdb".to_string()].into_iter().collect();

    for app in crate::registry_catalog::discover_active_installed_apps() {
        let Some(cmd_name) = crate::registry_catalog::primary_cli_command(&app) else {
            continue;
        };
        if !seen_cmds.insert(cmd_name.clone()) {
            continue;
        }
        let repo = if !app.repo.is_empty() {
            app.repo.clone()
        } else if !default_org.is_empty() {
            format!("{}/{}", default_org, app.app_id)
        } else {
            app.app_id.clone()
        };
        cli_targets.push((cmd_name, app.app_id, repo));
    }

    for (name, app_id, repo) in &cli_targets {
        let bin_path = bin_dir.join(name);
        if !bin_path.exists() {
            skipped += 1;
            continue;
        }
        match check_single_guest_cli(name, app_id, repo, &bin_path, home, &guest_env, &markers)
            .await
        {
            Ok(()) => tested.push(name.clone()),
            Err(fail) => failures.push(fail),
        }
    }
    let res = if !tested.is_empty() && failures.is_empty() {
        Ok(format!(
            "Checked {} active registry CLIs cleanly ({} not linked): {}",
            tested.len(),
            skipped,
            tested.join(", ")
        ))
    } else {
        let fail_labels: Vec<&str> = failures.iter().map(|f| f.display.as_str()).collect();
        Err(format!(
            "Checked {} OK, {} failed: {}",
            tested.len(),
            failures.len(),
            fail_labels.join("; ")
        ))
    };
    (
        make_result(
            "cli-guest-portability",
            "Clean-room guest CLI portability (--version/--help)",
            started,
            res,
        ),
        failures,
    )
}

async fn check_channel_catalog(channel: &str, required: &[&str]) -> Result<usize, String> {
    let (code, stdout, stderr) = run_cmd(
        "lastdb",
        &[
            "app",
            "list",
            "--env",
            "prod",
            "--channel",
            channel,
            "--json",
        ],
        12,
    )
    .await?;
    if code != Some(0) {
        return Err(format!("`--channel {}` failed: {}", channel, stderr.trim()));
    }
    let val: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("`--channel {}` invalid JSON: {}", channel, e))?;
    if val.get("list_version").and_then(Value::as_u64) != Some(2) {
        return Err(format!("`--channel {}` expected list_version=2", channel));
    }
    let apps = val
        .get("apps")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| format!("`--channel {}` empty apps", channel))?;
    let mut by_id = HashMap::new();
    for app in apps {
        let f = |k: &str| app.get(k).and_then(Value::as_str).unwrap_or("").trim();
        let (id, ver, sha, sig) = (f("app_id"), f("app_version"), f("sha"), f("publisher_sig"));
        if id.is_empty() || ver.is_empty() || sha.is_empty() || sig.is_empty() {
            return Err(format!(
                "`--channel {}` entry `{}` missing version/sha/publisher_sig",
                channel,
                if id.is_empty() { "unknown" } else { id }
            ));
        }
        by_id.insert(id.to_string(), ());
    }
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|id| !by_id.contains_key(*id))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "`--channel {}` missing: {}",
            channel,
            missing.join(", ")
        ));
    }
    Ok(by_id.len())
}

async fn journey_registry_catalog() -> JourneyCheckResult {
    let started = Instant::now();
    let active_apps = crate::registry_catalog::discover_active_installed_apps();
    let base_required = {
        let mut list = vec![crate::registry_catalog::self_app_id().to_string()];
        for dep in crate::registry_catalog::self_declared_dependencies() {
            if !list.contains(&dep) {
                list.push(dep);
            }
        }
        list
    };
    let required_for = |channel: &str| -> Vec<String> {
        let mut req = base_required.clone();
        for app in &active_apps {
            if !app.index.starts_with("private:")
                && app.channel.eq_ignore_ascii_case(channel)
                && !req.contains(&app.app_id)
            {
                req.push(app.app_id.clone());
            }
        }
        req
    };
    let next_req = required_for("next");
    let stable_req = required_for("stable");
    let next_refs: Vec<&str> = next_req.iter().map(String::as_str).collect();
    let stable_refs: Vec<&str> = stable_req.iter().map(String::as_str).collect();
    let (next_res, stable_res) = tokio::join!(
        check_channel_catalog("next", &next_refs),
        check_channel_catalog("stable", &stable_refs),
    );
    let mut issues = Vec::new();
    let next_n = next_res.unwrap_or_else(|e| {
        issues.push(e);
        0
    });
    let stable_n = stable_res.unwrap_or_else(|e| {
        issues.push(e);
        0
    });
    let res = if issues.is_empty() {
        Ok(format!(
            "Signed v2 catalogs valid (next={} apps, stable={} apps): version/sha/sig verified",
            next_n, stable_n
        ))
    } else {
        Err(issues.join("; "))
    };
    make_result(
        "registry-v2-catalog-integrity",
        "Signed registry v2 catalog integrity (next & stable)",
        started,
        res,
    )
}

async fn journey_public_web_surfaces() -> JourneyCheckResult {
    let started = Instant::now();
    let urls: Vec<String> = crate::registry_catalog::discover_web_urls()
        .into_iter()
        .map(|(u, _)| u)
        .take(4)
        .collect();
    if urls.is_empty() {
        return make_result(
            "public-web-surfaces",
            "Public web surfaces",
            started,
            Ok("Skipped (no public web_urls configured)".to_string()),
        );
    }
    let (mut ok_parts, mut errs) = (Vec::new(), Vec::new());
    for url in &urls {
        match run_cmd(
            "curl",
            &[
                "-fsSL",
                "--max-time",
                "6",
                "-w",
                "\n%{http_code}",
                url.as_str(),
            ],
            8,
        )
        .await
        {
            Ok((Some(0), stdout, _)) => {
                let (body, status) = stdout
                    .trim_end_matches('\n')
                    .rsplit_once('\n')
                    .unwrap_or(("", stdout.trim()));
                let low = body.to_ascii_lowercase();
                if status.trim() != "200" {
                    errs.push(format!("{} HTTP {}", url, status.trim()));
                } else if body.trim().is_empty()
                    || (!low.contains("<html") && !low.contains("<!doctype"))
                {
                    errs.push(format!("{} empty/non-HTML body", url));
                } else {
                    ok_parts.push(format!("{} (200, {}B)", url, body.len()));
                }
            }
            Ok((_, _, err)) => errs.push(format!("{} curl error: {}", url, err.trim())),
            Err(e) => errs.push(format!("{}: {}", url, e)),
        }
    }
    let res = if errs.is_empty() {
        Ok(format!("Verified HTTP 200 HTML: {}", ok_parts.join(", ")))
    } else {
        Err(errs.join("; "))
    };
    make_result("public-web-surfaces", "Public web surfaces", started, res)
}

async fn journey_clean_room_dev_node(temp_dir: &Path) -> JourneyCheckResult {
    let started = Instant::now();
    let state_dir = temp_dir.join("s");
    let _ = tokio::fs::create_dir_all(&state_dir).await;
    let tmp_str = temp_dir.to_string_lossy();
    let state_str = state_dir.to_string_lossy();
    let env_kv = [
        ("TMPDIR", tmp_str.as_ref()),
        ("XDG_STATE_HOME", state_str.as_ref()),
    ];
    let (mut notes, mut errs) = (Vec::new(), Vec::new());

    match exec_cmd(
        "lastdb",
        &["dev", "up", "--json"],
        Some(temp_dir),
        &env_kv,
        None,
        25,
    )
    .await
    {
        Ok((Some(0), stdout, _)) => {
            let ready = serde_json::from_str::<Value>(stdout.trim())
                .ok()
                .and_then(|v| v.get("nodes").and_then(Value::as_array).cloned())
                .is_some_and(|nodes| {
                    nodes.iter().any(|n| {
                        n.get("running").and_then(Value::as_bool) == Some(true)
                            && n.get("ready").and_then(Value::as_bool) == Some(true)
                    })
                });
            if !ready {
                errs.push("`lastdb dev up` missing running/ready node".into());
            } else {
                notes.push("dev up ready");
                match exec_cmd(
                    "lastdb",
                    &["dev", "exec", "owner", "--", "lastdb", "status"],
                    Some(temp_dir),
                    &env_kv,
                    None,
                    10,
                )
                .await
                {
                    Ok((Some(0), st, _)) if st.to_ascii_lowercase().contains("serving") => {
                        notes.push("exec owner serving")
                    }
                    Ok((code, st, err)) => {
                        let msg = if err.trim().is_empty() {
                            st.trim()
                        } else {
                            err.trim()
                        };
                        errs.push(format!("`lastdb dev exec owner` exit {:?}: {}", code, msg))
                    }
                    Err(e) => errs.push(e),
                }
            }
        }
        Ok((code, _, err)) => errs.push(format!("`lastdb dev up` exit {:?}: {}", code, err.trim())),
        Err(e) => errs.push(e),
    }

    let down_ok = matches!(
        exec_cmd(
            "lastdb",
            &["dev", "down", "--delete"],
            Some(temp_dir),
            &env_kv,
            None,
            10
        )
        .await,
        Ok((Some(0), _, _))
    ) || matches!(
        exec_cmd(
            "lastdb",
            &["dev", "down"],
            Some(temp_dir),
            &env_kv,
            None,
            10
        )
        .await,
        Ok((Some(0), _, _))
    );
    if down_ok {
        notes.push("dev down clean");
    } else {
        errs.push("`lastdb dev down` failed".into());
    }

    let res = if errs.is_empty() {
        Ok(format!("Isolated session verified ({})", notes.join(", ")))
    } else {
        Err(errs.join("; "))
    };
    make_result(
        "clean-room-lastdb-dev-node",
        "Isolated clean-room `lastdb dev` session lifecycle",
        started,
        res,
    )
}

async fn file_journey_papercut(check: &JourneyCheckResult, executed_at: &str) -> Option<String> {
    let title = format!("[Ecosystem Dogfood] {} failed", check.journey_id);
    let snippet: String = check.detail.chars().take(180).collect();
    let symptom = format!(
        "ecosystem-dogfood journey {} failed: {}",
        check.journey_id, snippet
    );
    let text = format!(
        "Automated clean-room Ecosystem Dogfood failure.\n- Journey: `{}` ({})\n- Executed at: `{}`\n- Latency: `{}ms`\n- Detail: {}",
        check.journey_id, check.title, executed_at, check.duration_ms, check.detail
    );
    let self_repo = crate::registry_catalog::self_repo();
    let args = [
        "file",
        "--title",
        &title,
        "--symptom",
        &symptom,
        "--component",
        "ecosystem-dogfood",
        "--repo",
        &self_repo,
        "--severity",
        "p2",
        "--text",
        "-",
    ];
    let cli_bin = crate::registry_catalog::resolve_declared_defect_cli()?;
    let (code, stdout, _) = exec_cmd(&cli_bin, &args, None, &[], Some(text.as_bytes()), 8)
        .await
        .ok()?;
    if code != Some(0) {
        return None;
    }
    crate::probes::invalidate_papercut_probe_cache();
    stdout
        .split_whitespace()
        .find(|t| t.starts_with("papercut-") || (t.contains('-') && !t.ends_with(':')))
        .or_else(|| stdout.lines().next())
        .map(|s| s.trim_matches(|c: char| c == ':' || c.is_whitespace()))
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn render_markdown(report: &EcosystemDogfoodReport) -> String {
    let passed_count = report.checks.iter().filter(|c| c.passed).count();
    let pcs = if report.filed_papercuts.is_empty() {
        "none".into()
    } else {
        report.filed_papercuts.join(", ")
    };
    let mut lines = vec![
        format!(
            "## Ecosystem User-Journey Dogfood (`{}`)",
            if report.all_passed { "GREEN" } else { "ATTENTION" }
        ),
        format!(
            "- **Executed at**: `{}`\n- **Pass rate**: `{}/{}` journeys\n- **Filed papercuts**: `{}`",
            report.executed_at,
            passed_count,
            report.checks.len(),
            pcs
        ),
        String::new(),
        "| Journey | Status | Latency | Detail |".into(),
        "| --- | --- | --- | --- |".into(),
    ];
    for c in &report.checks {
        lines.push(format!(
            "| `{}` | {} | {}ms | {} |",
            c.journey_id,
            if c.passed { "PASS" } else { "FAIL" },
            c.duration_ms,
            c.detail.replace('|', "/").replace('\n', " ")
        ));
    }
    lines.join("\n")
}

/// Runs the clean-room ecosystem user-journey checks, files deduped canonical `p1` portability
/// papercuts against the app's registered repository when a guest CLI fails (and `p2` journey
/// papercuts for other journey failures), persists Markdown + JSON docs to `SCHEMA_AGENT_DOC`,
/// and logs `ECOSYSTEM_DOGFOOD_COMPLETED`.
pub async fn run_ecosystem_journey_dogfood(
    sup: &CompanySupervisor,
    force_now: bool,
) -> Option<EcosystemDogfoodReport> {
    if !claim_cooldown_slot(force_now) {
        return None;
    }
    let home = crate::config_env::home_dir();
    let base_tmp = if Path::new("/tmp").is_dir() {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let short_id = Uuid::new_v4().simple().to_string();
    let temp_dir = base_tmp.join(format!("lc-df-{}", &short_id[..8]));
    let _ = tokio::fs::create_dir_all(&temp_dir).await;

    let ((cli_res, cli_failures), reg_res, web_res) = tokio::join!(
        journey_cli_guest_portability(&home, &temp_dir),
        journey_registry_catalog(),
        journey_public_web_surfaces(),
    );
    let dev_res = journey_clean_room_dev_node(&temp_dir).await;
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;

    let checks = vec![cli_res, reg_res, web_res, dev_res];
    let executed_at = now_rfc3339();
    let all_passed = checks.iter().all(|c| c.passed);
    let mut filed_papercuts = Vec::new();
    for fail in &cli_failures {
        let context = format!(
            "Ecosystem dogfood clean-room guest portability check at `{}`: {}",
            executed_at, fail.display
        );
        if let Some(slug) = crate::qualification_runner::file_app_portability_p1(
            &fail.app_id,
            &fail.repo,
            &fail.exit_label,
            &fail.canonical_err,
            &context,
        )
        .await
        {
            if !filed_papercuts.contains(&slug) {
                filed_papercuts.push(slug);
            }
        }
    }
    for check in checks.iter().filter(|c| !c.passed) {
        if check.journey_id == "cli-guest-portability" && !cli_failures.is_empty() {
            continue;
        }
        if let Some(slug) = file_journey_papercut(check, &executed_at).await {
            if !filed_papercuts.contains(&slug) {
                filed_papercuts.push(slug);
            }
        }
    }

    let report = EcosystemDogfoodReport {
        executed_at: executed_at.clone(),
        all_passed,
        checks,
        filed_papercuts,
    };
    let md_body = render_markdown(&report);
    let json_body = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into());
    for (slug, title, kind, body) in [
        (
            ECOSYSTEM_DOC_SLUG,
            "LastCorpDogfooder — Ecosystem User-Journey Audit",
            "audit",
            md_body.as_str(),
        ),
        (
            ECOSYSTEM_JSON_SLUG,
            "LastCorpDogfooder — Ecosystem User-Journey Report JSON",
            "json",
            json_body.as_str(),
        ),
    ] {
        let _ = sup
            .db
            .upsert_with(SCHEMA_AGENT_DOC, DOGFOOD_OWNER, Some(slug), |_| {
                json!({
                    "owner_id": DOGFOOD_OWNER,
                    "doc_slug": slug,
                    "title": title,
                    "doc_kind": kind,
                    "body_markdown": body,
                    "updated_by_agent": DOGFOOD_OWNER,
                    "updated_at": executed_at.as_str(),
                })
            })
            .await;
    }

    let passed_count = report.checks.iter().filter(|c| c.passed).count();
    let summary = format!(
        "Ecosystem dogfood {}: {}/{} journeys passed ({} papercut(s) filed)",
        if all_passed { "GREEN" } else { "ATTENTION" },
        passed_count,
        report.checks.len(),
        report.filed_papercuts.len()
    );
    let _ = sup
        .log_ledger(
            DOGFOOD_OWNER,
            "ECOSYSTEM_DOGFOOD_COMPLETED",
            ECOSYSTEM_DOC_SLUG,
            if all_passed { "ok" } else { "attention" },
            &summary,
            serde_json::to_value(&report).unwrap_or_else(|_| json!({ "all_passed": all_passed })),
        )
        .await;
    Some(report)
}
