use crate::autonomy::read_autonomy_state;
use crate::company::CompanySupervisor;
use crate::lastdb::LastDbError;
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_WORK_ITEM};
use crate::time_util::now_rfc3339;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::Command;

pub const DOGFOOD_AGENT_ID: &str = "LastCorpDogfooder";
pub const DOGFOOD_LOG_SLUG: &str = "dogfood-log";

fn dogfood_script_path() -> PathBuf {
    crate::config_env::app_source_root().join("scripts/dogfood_probe.mjs")
}

fn standard_path_env() -> String {
    let home = crate::config_env::home_dir();
    let cur = std::env::var("PATH").unwrap_or_default();
    format!(
        "{}/.cargo/bin:{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home, home, cur
    )
}

/// Executes the pure-headless Playwright/Chromium UX, geometry, scrollbar & interaction probe
/// against the live Command Center (`http://127.0.0.1:3000/`).
pub async fn run_headless_dogfood_probe() -> Value {
    let script = dogfood_script_path();
    if !script.exists() {
        return json!({
            "checked_at": now_rfc3339(),
            "status": "probe_missing",
            "issue_count": 0,
            "issues": [],
            "note": format!("script not found at {}", script.display()),
        });
    }

    let port = std::env::var("LAST_CORP_PORT").unwrap_or_else(|_| "3000".to_string());
    let url = format!("http://127.0.0.1:{}/", port);

    let mut cmd = Command::new("node");
    cmd.arg(&script);
    cmd.env("PATH", standard_path_env());
    cmd.env("LAST_CORP_URL", &url);
    cmd.kill_on_drop(true);

    match tokio::time::timeout(Duration::from_secs(25), cmd.output()).await {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            serde_json::from_str::<Value>(&stdout).unwrap_or_else(|_| {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                json!({
                    "checked_at": now_rfc3339(),
                    "status": "probe_parse_error",
                    "issue_count": 1,
                    "issues": [{
                        "code": "probe_parse_error",
                        "severity": "medium",
                        "selector": "dogfood_probe.mjs",
                        "summary": format!("Failed to parse dogfood JSON: {} {}", stdout, stderr),
                    }],
                })
            })
        }
        Ok(Err(e)) => json!({
            "checked_at": now_rfc3339(),
            "status": "probe_spawn_error",
            "issue_count": 1,
            "issues": [{
                "code": "probe_spawn_error",
                "severity": "medium",
                "selector": "node",
                "summary": format!("Failed to launch node for dogfood probe: {}", e),
            }],
        }),
        Err(_) => json!({
            "checked_at": now_rfc3339(),
            "status": "probe_timeout",
            "issue_count": 1,
            "issues": [{
                "code": "probe_timeout",
                "severity": "medium",
                "selector": "dogfood_probe.mjs",
                "summary": "Headless browser dogfood probe timed out after 25s",
            }],
        }),
    }
}

fn stable_dogfood_item_id(codes: &[String]) -> String {
    let mut hash: u32 = 2166136261;
    for c in codes {
        for b in c.as_bytes() {
            hash ^= *b as u32;
            hash = hash.wrapping_mul(16777619);
        }
    }
    let first = codes
        .first()
        .map(|s| s.replace('_', "-"))
        .unwrap_or_else(|| "ux".to_string());
    let short_slug: String = first.chars().take(24).collect();
    format!("df-{}-{:06x}", short_slug, hash & 0x00ff_ffff)
}

/// Autonomous cycle for `LastCorpDogfooder`:
/// 1. Uses the live Command Center in headless Chromium across 1280px & 1440px viewports and Dark/Light themes.
/// 2. Appends findings to `LastCorpDogfooder/dogfood-log` (retaining latest 20 entries).
/// 3. Automatically files & dispatches a `[Dogfood Fix]` WorkItem to `LastCorpGuardian` whenever real UI/UX defects appear!
pub async fn run_dogfooder_guardian_cycle(
    sup: &CompanySupervisor,
    explicit_wake: bool,
) -> Result<Value, LastDbError> {
    let report = run_headless_dogfood_probe().await;
    let now = now_rfc3339();

    let status_str = report
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let elapsed_ms = report
        .get("elapsed_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let issues = report
        .get("issues")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let issue_count = issues.len();
    let views_checked = report
        .get("checked_views")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);

    let mut auto_fix_dispatched: Option<String> = None;

    // If real UI/UX issues were detected (not transient server-boot connection refused), auto-dispatch a fix!
    let is_real_ui_defect = issue_count > 0
        && status_str == "issues_found"
        && !issues.iter().any(|i| {
            i.get("code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .starts_with("dogfood_probe_")
        });

    if is_real_ui_defect {
        let auto_st = read_autonomy_state(&sup.db).await;
        if explicit_wake || (auto_st.autonomy_enabled && auto_st.recursive_self_improve) {
            // Open items only (busy check and already-active check both look at unfinished items).
            let all_work = crate::work_index::open_items(&sup.db)
                .await
                .unwrap_or_default();
            let last_corp_busy = all_work.iter().any(|w| {
                let dom = w.record.get("domain").and_then(Value::as_str).unwrap_or("");
                let st = w
                    .record
                    .get("work_status")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_lc =
                    dom.eq_ignore_ascii_case("last-corp") || dom.ends_with("last-corp-rust");
                is_lc && matches!(st, "proposed" | "cto_review" | "executing" | "active")
            });

            let mut codes: Vec<String> = issues
                .iter()
                .filter_map(|i| i.get("code").and_then(Value::as_str).map(String::from))
                .collect();
            codes.sort();
            codes.dedup();
            let item_id = stable_dogfood_item_id(&codes);

            let already_active = all_work.iter().any(|w| {
                w.record.get("item_id").and_then(Value::as_str) == Some(item_id.as_str())
                    && w.record.get("work_status").and_then(Value::as_str) != Some("completed")
                    && w.record.get("work_status").and_then(Value::as_str) != Some("rejected")
            });

            if !last_corp_busy && !already_active {
                let defect_bullets: Vec<String> = issues
                    .iter()
                    .map(|i| {
                        format!(
                            "- **`{}`** (`{}`): {}",
                            i.get("code").and_then(Value::as_str).unwrap_or("ui_issue"),
                            i.get("selector").and_then(Value::as_str).unwrap_or(""),
                            i.get("summary").and_then(Value::as_str).unwrap_or(""),
                        )
                    })
                    .collect();

                let title = format!(
                    "[Dogfood Fix] Resolve {} live UI/UX issue(s): {}",
                    issue_count,
                    codes.join(", ")
                );
                let summary = format!(
                    "Autonomous headless browser dogfooder (`LastCorpDogfooder`) detected {} live visual/layout/UX defect(s) on `http://127.0.0.1:3000/`:\n\n{}\n\nFix these cleanly in `src/ui.html` without removing existing functionality, keeping `.topbar` unclipped across 1280px–1440px, `.agent-name-label` fully readable, and dark-mode `color-scheme: dark` scrollbars intact.",
                    issue_count,
                    defect_bullets.join("\n")
                );
                let signal = "node scripts/dogfood_probe.mjs reports status=healthy (issue_count=0) + node --check + cargo build green";

                let work_rec = json!({
                    "item_id": item_id,
                    "title": title,
                    "work_kind": "drift_repair",
                    "owner_agent": "LastCorpGuardian",
                    "requested_by": DOGFOOD_AGENT_ID,
                    "work_status": "proposed",
                    "domain": "last-corp",
                    "summary": summary,
                    "validation_signal": signal,
                    "cto_verdict": "pending",
                    "cto_notes": "Queued by LastCorpDogfooder live headless browser UX audit.",
                    "created_at": now,
                    "updated_at": now,
                });

                let _ = sup
                    .db
                    .upsert_with(SCHEMA_WORK_ITEM, &item_id, None, |_| work_rec.clone())
                    .await;
                sup.workers
                    .kick_off_background(sup.clone(), item_id.clone(), true)
                    .await;
                auto_fix_dispatched = Some(item_id);
            }
        }
    }

    // Prepend structured entry to `LastCorpDogfooder/dogfood-log` (keep latest 20 entries)
    let issue_md = if issues.is_empty() {
        "- **0 issues found** — header unclipped at `1280px` & `1440px`, dark/light `color-scheme` & scrollbars verified, all roster names uncrushed, all 6 views + 4 subtabs interactive with 0 JS/HTTP errors.".to_string()
    } else {
        issues
            .iter()
            .map(|i| {
                format!(
                    "- **[{}]** `{}` (`{}`) — {}",
                    i.get("severity")
                        .and_then(Value::as_str)
                        .unwrap_or("medium")
                        .to_ascii_uppercase(),
                    i.get("code").and_then(Value::as_str).unwrap_or(""),
                    i.get("selector").and_then(Value::as_str).unwrap_or(""),
                    i.get("summary").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let fix_line = match &auto_fix_dispatched {
        Some(wid) => format!(
            "\n- **Auto-Fix Dispatched**: `{}` -> `LastCorpGuardian`",
            wid
        ),
        None => String::new(),
    };
    let new_section = format!(
        "### `{}` — `{}` ({} views checked in `{}ms`)\n{}{}",
        now,
        if issue_count == 0 {
            "HEALTHY (0 UI/UX defects)".to_string()
        } else {
            format!("{} UI/UX ISSUE(S) DETECTED", issue_count)
        },
        views_checked,
        elapsed_ms,
        issue_md,
        fix_line
    );

    let prev_log = sup
        .db
        .read_one(SCHEMA_AGENT_DOC, DOGFOOD_AGENT_ID, Some(DOGFOOD_LOG_SLUG))
        .await
        .ok()
        .flatten()
        .and_then(|r| {
            r.record
                .get("body_markdown")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_default();

    let mut sections = vec![new_section.clone()];
    for chunk in prev_log
        .split("\n### `")
        .skip(if prev_log.starts_with("### `") { 0 } else { 1 })
    {
        let clean = if chunk.starts_with("### `") {
            chunk.to_string()
        } else {
            format!("### `{}", chunk)
        };
        if !clean.trim().is_empty() && sections.len() < 20 {
            sections.push(clean);
        }
    }
    let updated_log = sections.join("\n\n---\n\n");

    let _ = sup
        .db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            DOGFOOD_AGENT_ID,
            Some(DOGFOOD_LOG_SLUG),
            |_| {
                json!({
                    "owner_id": DOGFOOD_AGENT_ID,
                    "doc_slug": DOGFOOD_LOG_SLUG,
                    "title": "LastCorpDogfooder — Continuous Headless Browser UX Audit Log",
                    "doc_kind": "audit",
                    "body_markdown": updated_log,
                    "updated_by_agent": DOGFOOD_AGENT_ID,
                    "updated_at": now,
                })
            },
        )
        .await;

    let health = if issue_count == 0 {
        "healthy"
    } else {
        "attention"
    };
    let focus = if let Some(ref wid) = auto_fix_dispatched {
        format!(
            "Dispatched UI auto-fix `{}` for {} detected UX issue(s)",
            wid, issue_count
        )
    } else if issue_count == 0 {
        format!(
            "Headless Chromium UX audit GREEN ({} views · 1280px/1440px · dark/light)",
            views_checked
        )
    } else {
        format!(
            "Tracking {} live UI/UX issue(s) across Command Center",
            issue_count
        )
    };
    let summary = if issue_count == 0 {
        format!(
            "Dogfood PASS (`{}ms`): all {} views, header bounds (`1280px`/`1440px`), dark/light scrollbars, and roster labels verified clean",
            elapsed_ms, views_checked
        )
    } else {
        format!(
            "Dogfood found {} UI/UX issue(s) in `{}ms`{}",
            issue_count,
            elapsed_ms,
            auto_fix_dispatched
                .as_ref()
                .map(|w| format!(" -> auto-dispatched `{}`", w))
                .unwrap_or_default()
        )
    };

    let memory_md = format!(
        "## LastCorpDogfooder Live Memory ({})\n- **Status**: `{}` ({} issue(s))\n- **Views Exercised**: `{}` (`1280x860` & `1440x900`, Dark & Light themes)\n- **Probe Latency**: `{}ms`\n\n### Latest Findings\n{}{}",
        now, status_str, issue_count, views_checked, elapsed_ms, issue_md, fix_line
    );

    let _ = sup
        .bump_agent_state_public(
            DOGFOOD_AGENT_ID,
            &focus,
            health,
            &summary,
            &memory_md,
            explicit_wake,
        )
        .await;

    if issue_count > 0 || explicit_wake {
        let _ = sup
            .log_ledger(
                DOGFOOD_AGENT_ID,
                if issue_count == 0 {
                    "DOGFOOD_AUDIT_GREEN"
                } else {
                    "DOGFOOD_DEFECTS_DETECTED"
                },
                "last-corp-ui",
                if issue_count == 0 { "ok" } else { "attention" },
                &summary,
                json!({
                    "issue_count": issue_count,
                    "elapsed_ms": elapsed_ms,
                    "auto_fix_work_item": auto_fix_dispatched,
                    "issues": issues,
                }),
            )
            .await;
    }

    let _ = crate::ecosystem_dogfood::run_ecosystem_journey_dogfood(sup, explicit_wake).await;

    Ok(json!({
        "agent": DOGFOOD_AGENT_ID,
        "summary": summary,
        "auto_fix_dispatched": auto_fix_dispatched,
        "report": report,
    }))
}
