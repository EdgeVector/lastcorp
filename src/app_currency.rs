use crate::company::CompanySupervisor;
use crate::time_util::now_rfc3339;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

const CURRENCY_PASS_COOLDOWN: Duration = Duration::from_secs(30 * 60);
const PRIVATE_INDEX_COOLDOWN: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_UPGRADES_PER_PASS: usize = 2;

#[derive(Debug, Clone, Default, Serialize)]
pub struct AppCurrencyReport {
    pub checked_apps: usize,
    pub already_current: Vec<String>,
    pub upgraded: Vec<(String, String, String)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_upgrades: Vec<(String, String, String)>,
    pub skipped_excluded: Vec<String>,
    pub needs_consent_or_attention: Vec<(String, String)>,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
struct InstalledAppEntry {
    app_id: String,
    version: String,
    sha: String,
    index: String,
    channel: String,
    publisher: String,
    access: Option<Value>,
}

enum UpgradeOutcome {
    Upgraded { old_desc: String, new_desc: String },
    AlreadyCurrent,
    NeedsAttention(String),
}

fn currency_pass_cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

fn private_index_cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

fn currency_markdown_slot() -> &'static Mutex<String> {
    static SLOT: OnceLock<Mutex<String>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(String::new()))
}

pub fn latest_currency_markdown() -> String {
    currency_markdown_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// Safety exclusions for autonomous installed-app upgrades:
/// - Skip platform binaries (`lastdb` / `lastdbd` / `folddb`), self (`lastcorp`),
///   inactive apps, or any app excluded by runtime registry/safety configuration.
pub fn is_excluded_from_auto_upgrade(app_id: &str) -> bool {
    let norm = app_id.trim().to_ascii_lowercase();
    if matches!(norm.as_str(), "lastdb" | "lastdbd" | "folddb")
        || crate::registry_catalog::is_self_domain(&norm)
    {
        return true;
    }
    crate::registry_catalog::is_app_excluded(&norm, None)
}

fn host_command_path() -> String {
    let home = crate::config_env::home_dir();
    let base_path = env::var("PATH").unwrap_or_default();
    format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home, base_path
    )
}

fn configure_lastdb_cli(cmd: &mut Command, clear_gh_tokens: bool) {
    crate::config_env::configure_lastdb_subprocess_env(cmd, true);
    cmd.env_remove("OBS_SENTRY_DSN");
    if clear_gh_tokens {
        cmd.env_remove("GH_TOKEN");
        cmd.env_remove("GITHUB_TOKEN");
    }
    cmd.env("PATH", host_command_path());
    cmd.stdin(Stdio::null());
    cmd.kill_on_drop(true);
}

fn short_sha(sha: &str) -> &str {
    let s = sha.trim();
    if s.len() > 7 {
        &s[..7]
    } else {
        s
    }
}

fn format_ver_sha(version: &str, sha: &str) -> String {
    let v = version.trim();
    let s = short_sha(sha);
    match (!v.is_empty(), !s.is_empty()) {
        (true, true) => format!("{} ({})", v, s),
        (true, false) => v.to_string(),
        (false, true) => s.to_string(),
        (false, false) => "unknown".to_string(),
    }
}

fn parse_json_array_slice(raw: &str) -> Option<Vec<Value>> {
    let (s, e) = match (raw.find('['), raw.rfind(']')) {
        (Some(s), Some(e)) if e >= s => (s, e),
        _ => return None,
    };
    match serde_json::from_str::<Value>(&raw[s..=e]).ok()? {
        Value::Array(arr) => Some(arr),
        _ => None,
    }
}

fn parse_json_object_slice(raw: &str) -> Option<Value> {
    let (s, e) = match (raw.find('{'), raw.rfind('}')) {
        (Some(s), Some(e)) if e >= s => (s, e),
        _ => return None,
    };
    let val = serde_json::from_str::<Value>(&raw[s..=e]).ok()?;
    if val.is_object() {
        Some(val)
    } else {
        None
    }
}

async fn fetch_app_status_array(single_app: Option<&str>) -> Option<Vec<Value>> {
    let mut cmd = Command::new("lastdb");
    cmd.arg("app").arg("status");
    if let Some(app_id) = single_app {
        cmd.arg(app_id);
    }
    cmd.arg("--json");
    configure_lastdb_cli(&mut cmd, false);

    // Note: `lastdb app status` can exit non-zero when an installed app is inactive,
    // while still emitting the complete JSON array on stdout.
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await else {
        return None;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_json_array_slice(&stdout)
}

async fn fetch_channel_listings(index: &str, channel: &str) -> Option<HashMap<String, Value>> {
    let mut cmd = Command::new("lastdb");
    cmd.args([
        "app",
        "list",
        "--index",
        index,
        "--channel",
        channel,
        "--json",
    ]);
    configure_lastdb_cli(&mut cmd, true);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let obj = parse_json_object_slice(&stdout)?;
    let apps = obj.get("apps")?.as_array()?;
    let mut by_id = HashMap::new();
    for entry in apps {
        if let Some(id) = entry.get("app_id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), entry.clone());
        }
    }
    Some(by_id)
}

async fn fetch_direct_public_listing_fallback(
    index: &str,
    channel: &str,
    app_id: &str,
) -> Option<Value> {
    if !index.starts_with("https://") {
        return None;
    }
    let url = format!(
        "{}/{}/{}.json",
        index.trim_end_matches('/'),
        channel,
        app_id
    );
    let mut cmd = Command::new("curl");
    cmd.args(["-sf", "--max-time", "5", &url]);
    cmd.stdin(Stdio::null());
    cmd.kill_on_drop(true);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(6), cmd.output()).await else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let obj = parse_json_object_slice(&stdout)?;
    if obj.get("sha").is_some() || obj.get("app_version").is_some() {
        Some(obj)
    } else {
        None
    }
}

fn scope_requests_new_permission(
    local_scope: Option<&Value>,
    remote_scope: Option<&Value>,
) -> bool {
    let Some(rem) = remote_scope else {
        return false;
    };
    if rem.is_null() {
        return false;
    }
    if rem.as_str() == Some("*") {
        return local_scope.and_then(Value::as_str) != Some("*");
    }
    let Some(rem_map) = rem.as_object() else {
        return true;
    };
    if rem_map.is_empty() {
        return false;
    }
    if local_scope.and_then(Value::as_str) == Some("*") {
        return false;
    }
    let Some(loc_map) = local_scope.and_then(Value::as_object) else {
        return true;
    };
    rem_map
        .keys()
        .any(|schema_key| !loc_map.contains_key(schema_key))
}

fn requires_new_install_consent(
    local_access: Option<&Value>,
    remote_access: Option<&Value>,
) -> bool {
    let Some(rem) = remote_access else {
        return false;
    };
    if rem.is_null() {
        return false;
    }
    let local_exts: HashSet<&str> = local_access
        .and_then(|a| a.get("extensions"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if let Some(rem_exts) = rem.get("extensions").and_then(Value::as_array) {
        for ext in rem_exts.iter().filter_map(Value::as_str) {
            if !local_exts.contains(ext) {
                return true;
            }
        }
    }
    if scope_requests_new_permission(local_access.and_then(|a| a.get("read")), rem.get("read")) {
        return true;
    }
    if scope_requests_new_permission(local_access.and_then(|a| a.get("write")), rem.get("write")) {
        return true;
    }
    false
}

fn extract_ver_sha_from_upgrade_json(stdout: &str, app_id: &str) -> (String, String) {
    if let Some(arr) = parse_json_array_slice(stdout) {
        for item in &arr {
            let matches_id = item
                .get("app")
                .or_else(|| item.get("app_id"))
                .and_then(Value::as_str)
                .map(|id| id == app_id)
                .unwrap_or(arr.len() == 1);
            if matches_id {
                let ver = item
                    .pointer("/receipt/version")
                    .or_else(|| item.get("version"))
                    .or_else(|| item.get("app_version"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let sha = item
                    .pointer("/receipt/sha")
                    .or_else(|| item.get("sha"))
                    .or_else(|| item.get("installed_release"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !ver.is_empty() || !sha.is_empty() {
                    return (ver, sha);
                }
            }
        }
    }
    if let Some(obj) = parse_json_object_slice(stdout) {
        let ver = obj
            .pointer("/receipt/version")
            .or_else(|| obj.get("version"))
            .or_else(|| obj.get("app_version"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let sha = obj
            .pointer("/receipt/sha")
            .or_else(|| obj.get("sha"))
            .or_else(|| obj.get("installed_release"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return (ver, sha);
    }
    (String::new(), String::new())
}

fn concise_cli_error(stderr: &str, stdout: &str) -> String {
    let line = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("non-zero exit status");
    line.chars().take(160).collect()
}

async fn upgrade_single_app(
    app_id: &str,
    local_ver: &str,
    local_sha: &str,
    remote_label: &str,
    excluded_apps: &[String],
) -> UpgradeOutcome {
    if is_excluded_from_auto_upgrade(app_id) {
        return UpgradeOutcome::NeedsAttention("excluded from auto-upgrade".to_string());
    }

    let mut cmd = Command::new("lastdb");
    cmd.args(["app", "upgrade", app_id]);
    for ex in excluded_apps {
        if !ex.eq_ignore_ascii_case(app_id) {
            cmd.args(["--exclude-app", ex.as_str()]);
        }
    }
    cmd.arg("--json");
    configure_lastdb_cli(&mut cmd, true);

    let out = match tokio::time::timeout(Duration::from_secs(180), cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return UpgradeOutcome::NeedsAttention(format!(
                "failed to spawn lastdb app upgrade: {}",
                e
            ));
        }
        Err(_) => {
            return UpgradeOutcome::NeedsAttention(format!(
                "upgrade to {} timed out after 180s",
                remote_label
            ));
        }
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        let detail = concise_cli_error(&stderr, &stdout);
        let lower = detail.to_ascii_lowercase();
        if lower.contains("consent")
            || lower.contains("accept-install")
            || lower.contains("accept-publisher")
            || lower.contains("accept-dependency-plan")
        {
            return UpgradeOutcome::NeedsAttention(format!(
                "new version {} requires install consent ({})",
                remote_label, detail
            ));
        }
        return UpgradeOutcome::NeedsAttention(format!(
            "upgrade to {} failed: {}",
            remote_label, detail
        ));
    }

    let (out_ver, out_sha) = extract_ver_sha_from_upgrade_json(&stdout, app_id);
    let mut final_ver = out_ver;
    let mut final_sha = out_sha;

    if let Some(arr) = fetch_app_status_array(Some(app_id)).await {
        if let Some(first) = arr.first() {
            let st = first.get("state").and_then(Value::as_str).unwrap_or("");
            if !st.is_empty() && st != "current" {
                return UpgradeOutcome::NeedsAttention(format!("post-upgrade state is '{}'", st));
            }
            if let Some(v) = first.pointer("/receipt/version").and_then(Value::as_str) {
                if !v.is_empty() {
                    final_ver = v.to_string();
                }
            }
            if let Some(s) = first.pointer("/receipt/sha").and_then(Value::as_str) {
                if !s.is_empty() {
                    final_sha = s.to_string();
                }
            }
        }
    }

    let sha_changed = !final_sha.is_empty() && final_sha != local_sha;
    let ver_changed = !final_ver.is_empty() && final_ver != local_ver;
    if sha_changed || ver_changed {
        UpgradeOutcome::Upgraded {
            old_desc: format_ver_sha(local_ver, local_sha),
            new_desc: format_ver_sha(&final_ver, &final_sha),
        }
    } else {
        UpgradeOutcome::AlreadyCurrent
    }
}

fn format_currency_markdown(report: &AppCurrencyReport, checked_at: &str) -> String {
    let upgraded_line = if report.upgraded.is_empty() {
        "none".to_string()
    } else {
        report
            .upgraded
            .iter()
            .map(|(app, old_v, new_v)| format!("`{}` (`{}` -> `{}`)", app, old_v, new_v))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let pending_section = if report.pending_upgrades.is_empty() {
        String::new()
    } else {
        let items = report
            .pending_upgrades
            .iter()
            .map(|(app, old_v, new_v)| format!("`{}` (`{}` -> `{}`)", app, old_v, new_v))
            .collect::<Vec<_>>()
            .join(", ");
        format!("\n- **Pending / Queued Upgrades**: {}", items)
    };

    let attention_line = if report.needs_consent_or_attention.is_empty() {
        "none".to_string()
    } else {
        report
            .needs_consent_or_attention
            .iter()
            .map(|(app, note)| format!("`{}` ({})", app, note))
            .collect::<Vec<_>>()
            .join("; ")
    };

    let excluded_line = if report.skipped_excluded.is_empty() {
        "none".to_string()
    } else {
        report
            .skipped_excluded
            .iter()
            .map(|s| format!("`{}`", s))
            .collect::<Vec<_>>()
            .join(", ")
    };

    format!(
        "### Installed App Version Currency (Last-Mile Registry Sync)\n\
         - **Last Checked**: `{}` (`{}` eligible checked · `{}` current)\n\
         - **Auto-Upgraded**: {}{}\n\
         - **Needs Consent / Attention**: {}\n\
         - **Safety Exclusions**: {}",
        checked_at,
        report.checked_apps,
        report.already_current.len(),
        upgraded_line,
        pending_section,
        attention_line,
        excluded_line,
    )
}

/// Periodic `AppEcosystemGuardian` last-mile currency check & safe auto-upgrade pass:
/// - 30-minute cooldown when `!force_now` (and 2-hour cooldown for `private:` indices when `!force_now`).
/// - Pre-checks channel listing `sha` and `access` permissions before running `lastdb app upgrade`
///   so current apps incur zero builds and new permission requirements never block on interactive consent.
/// - Caps auto-upgrades at 2 apps per pass with a 180s timeout and `Stdio::null()` stdin.
pub async fn run_installed_app_currency_pass(
    sup: &CompanySupervisor,
    force_now: bool,
    dry_run: bool,
) -> AppCurrencyReport {
    if !force_now {
        let Ok(mut guard) = currency_pass_cooldown().lock() else {
            return AppCurrencyReport {
                dry_run,
                ..Default::default()
            };
        };
        if let Some(prev) = *guard {
            if prev.elapsed() < CURRENCY_PASS_COOLDOWN {
                return AppCurrencyReport {
                    dry_run,
                    ..Default::default()
                };
            }
        }
        *guard = Some(Instant::now());
    }

    let mut report = AppCurrencyReport {
        dry_run,
        ..Default::default()
    };

    let Some(mut raw_apps) = fetch_app_status_array(None).await else {
        return report;
    };
    raw_apps.sort_by(|a, b| {
        let na = a.get("app").and_then(Value::as_str).unwrap_or("");
        let nb = b.get("app").and_then(Value::as_str).unwrap_or("");
        na.cmp(nb)
    });

    let check_private_this_pass = if force_now {
        true
    } else if let Ok(mut pguard) = private_index_cooldown().lock() {
        match *pguard {
            Some(prev) if prev.elapsed() < PRIVATE_INDEX_COOLDOWN => false,
            _ => {
                *pguard = Some(Instant::now());
                true
            }
        }
    } else {
        false
    };

    let mut inactive_seen: Vec<String> = Vec::new();
    for item in &raw_apps {
        let Some(aid) = item
            .get("app")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let st = item.get("state").and_then(Value::as_str).unwrap_or("");
        let inact = item
            .pointer("/receipt/inactive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if inact || st == "inactive" || crate::registry_catalog::is_app_excluded(aid, None) {
            inactive_seen.push(aid.to_string());
        }
    }
    let upgrade_exclusions = crate::registry_catalog::excluded_app_ids_for_upgrade(&inactive_seen);

    let mut eligible: Vec<InstalledAppEntry> = Vec::new();
    for item in raw_apps {
        let Some(app_id) = item
            .get("app")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
        else {
            continue;
        };
        let state = item
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let receipt = item.get("receipt");
        let inactive = receipt
            .and_then(|r| r.get("inactive"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if is_excluded_from_auto_upgrade(&app_id) {
            report.skipped_excluded.push(app_id);
            continue;
        }
        if inactive || state == "inactive" {
            report
                .skipped_excluded
                .push(format!("{} (inactive)", app_id));
            continue;
        }
        if state != "current" {
            report.needs_consent_or_attention.push((
                app_id,
                format!("installed state is '{}' (not current)", state),
            ));
            continue;
        }

        let index = receipt
            .and_then(|r| r.get("index"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let channel = receipt
            .and_then(|r| r.get("channel"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if index.is_empty() || channel.is_empty() {
            report
                .skipped_excluded
                .push(format!("{} (unlisted)", app_id));
            continue;
        }

        if index.starts_with("private:") && !check_private_this_pass {
            report
                .skipped_excluded
                .push(format!("{} (private-2h-cooldown)", app_id));
            continue;
        }

        let version = receipt
            .and_then(|r| {
                r.get("version")
                    .or_else(|| r.pointer("/listing/app_version"))
            })
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let sha = receipt
            .and_then(|r| r.get("sha").or_else(|| r.pointer("/listing/sha")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let publisher = receipt
            .and_then(|r| {
                r.get("publisher")
                    .or_else(|| r.pointer("/listing/publisher_key"))
            })
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let access = receipt.and_then(|r| r.pointer("/listing/access")).cloned();

        eligible.push(InstalledAppEntry {
            app_id,
            version,
            sha,
            index,
            channel,
            publisher,
            access,
        });
    }

    report.checked_apps = eligible.len();

    // Prefetch signed channel catalogs once per unique (index, channel) pair so up-to-date apps
    // cost zero builds and <100ms per app.
    let mut channel_cache: HashMap<(String, String), Option<HashMap<String, Value>>> =
        HashMap::new();
    for app in &eligible {
        let key = (app.index.clone(), app.channel.clone());
        if let std::collections::hash_map::Entry::Vacant(e) = channel_cache.entry(key) {
            let fetched = fetch_channel_listings(&app.index, &app.channel).await;
            e.insert(fetched);
        }
    }

    let mut upgrades_attempted = 0usize;

    for app in eligible {
        let key = (app.index.clone(), app.channel.clone());
        let mut remote_entry = channel_cache
            .get(&key)
            .and_then(|opt| opt.as_ref())
            .and_then(|m| m.get(&app.app_id))
            .cloned();

        if remote_entry.is_none() && app.index.starts_with("https://") {
            remote_entry =
                fetch_direct_public_listing_fallback(&app.index, &app.channel, &app.app_id).await;
        }

        if let Some(remote) = remote_entry {
            let remote_status = remote
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("listed");
            if remote_status != "listed" {
                report.needs_consent_or_attention.push((
                    app.app_id,
                    format!(
                        "registry listing status on '{}' is '{}'",
                        app.channel, remote_status
                    ),
                ));
                continue;
            }

            let remote_ver = remote
                .get("app_version")
                .or_else(|| remote.get("version"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote_sha = remote.get("sha").and_then(Value::as_str).unwrap_or("");
            let remote_pub = remote
                .get("publisher_key")
                .and_then(Value::as_str)
                .unwrap_or("");

            let is_same = if !remote_sha.is_empty() && !app.sha.is_empty() {
                remote_sha == app.sha
            } else {
                !remote_ver.is_empty() && remote_ver == app.version
            };
            if is_same {
                report.already_current.push(app.app_id);
                continue;
            }

            let remote_label = if !remote_ver.is_empty() {
                remote_ver.to_string()
            } else {
                short_sha(remote_sha).to_string()
            };

            if let Some(deps) = remote.get("dependencies").and_then(Value::as_object) {
                if let Some(bad_dep) = deps.keys().find(|d| is_excluded_from_auto_upgrade(d)) {
                    report.needs_consent_or_attention.push((
                        app.app_id,
                        format!(
                            "new version {} depends on excluded app '{}'",
                            remote_label, bad_dep
                        ),
                    ));
                    continue;
                }
            }

            if !app.publisher.is_empty() && !remote_pub.is_empty() && app.publisher != remote_pub {
                report.needs_consent_or_attention.push((
                    app.app_id,
                    format!(
                        "new version {} changed publisher key; manual approval required",
                        remote_label
                    ),
                ));
                continue;
            }

            if requires_new_install_consent(app.access.as_ref(), remote.get("access")) {
                report.needs_consent_or_attention.push((
                    app.app_id,
                    format!("new version {} requires install consent", remote_label),
                ));
                continue;
            }

            let old_desc = format_ver_sha(&app.version, &app.sha);
            let target_desc = format_ver_sha(remote_ver, remote_sha);

            if dry_run || upgrades_attempted >= MAX_UPGRADES_PER_PASS {
                report
                    .pending_upgrades
                    .push((app.app_id, old_desc, target_desc));
                continue;
            }

            upgrades_attempted += 1;
            match upgrade_single_app(
                &app.app_id,
                &app.version,
                &app.sha,
                &remote_label,
                &upgrade_exclusions,
            )
            .await
            {
                UpgradeOutcome::Upgraded { old_desc, new_desc } => {
                    if crate::registry_catalog::is_declared_dependency(&app.app_id) {
                        crate::probes::invalidate_papercut_probe_cache();
                    }
                    report.upgraded.push((app.app_id, old_desc, new_desc));
                }
                UpgradeOutcome::AlreadyCurrent => {
                    report.already_current.push(app.app_id);
                }
                UpgradeOutcome::NeedsAttention(reason) => {
                    report.needs_consent_or_attention.push((app.app_id, reason));
                }
            }
        } else if app.index.starts_with("private:") {
            if dry_run {
                report.needs_consent_or_attention.push((
                    app.app_id,
                    format!(
                        "unable to prefetch private index '{}' ({}) in dry-run",
                        app.index, app.channel
                    ),
                ));
            } else if upgrades_attempted < MAX_UPGRADES_PER_PASS {
                upgrades_attempted += 1;
                match upgrade_single_app(
                    &app.app_id,
                    &app.version,
                    &app.sha,
                    "latest",
                    &upgrade_exclusions,
                )
                .await
                {
                    UpgradeOutcome::Upgraded { old_desc, new_desc } => {
                        report.upgraded.push((app.app_id, old_desc, new_desc));
                    }
                    UpgradeOutcome::AlreadyCurrent => {
                        report.already_current.push(app.app_id);
                    }
                    UpgradeOutcome::NeedsAttention(reason) => {
                        report.needs_consent_or_attention.push((app.app_id, reason));
                    }
                }
            }
        } else {
            report.needs_consent_or_attention.push((
                app.app_id,
                format!(
                    "failed to query registry listing on {} ({})",
                    app.index, app.channel
                ),
            ));
        }
    }

    let checked_at = now_rfc3339();
    let md = format_currency_markdown(&report, &checked_at);
    if let Ok(mut slot) = currency_markdown_slot().lock() {
        if !dry_run || slot.is_empty() {
            *slot = md;
        }
    }

    if !dry_run && (!report.upgraded.is_empty() || !report.needs_consent_or_attention.is_empty()) {
        let verdict = if report.needs_consent_or_attention.is_empty() {
            "ok"
        } else {
            "attention"
        };
        let upgraded_part = if report.upgraded.is_empty() {
            "0 upgraded".to_string()
        } else {
            let list: Vec<String> = report
                .upgraded
                .iter()
                .map(|(id, old_v, new_v)| format!("{} ({} -> {})", id, old_v, new_v))
                .collect();
            format!("{} upgraded: {}", report.upgraded.len(), list.join(", "))
        };
        let summary = format!(
            "Installed app currency sync (checked={}): {}; {} current; {} needing consent/attention",
            report.checked_apps,
            upgraded_part,
            report.already_current.len(),
            report.needs_consent_or_attention.len(),
        );
        let _ = sup
            .log_ledger(
                "AppEcosystemGuardian",
                "APP_CURRENCY_SYNC",
                "lastdb/apps",
                verdict,
                &summary,
                json!(report),
            )
            .await;
    }

    report
}
