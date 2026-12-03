use crate::company::CompanySupervisor;
use crate::lastdb::LastDbClient;
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::time_util::{now_epoch_secs, now_rfc3339, parse_rfc3339_secs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

pub const REPO_MAP_DOC_SLUG: &str = "repo-map";
pub const PENDING_VERIFICATIONS_DOC_SLUG: &str = "pending-verifications";

const RECENT_LESSONS_HEADER: &str = "### Recent CI & PR Lessons";
const MAX_SYNTHESIZED_LINES: usize = 75;
const MAX_TOTAL_MAP_LINES: usize = 85;
const MAX_LESSONS: usize = 8;
const MAX_PENDING_VERIFICATIONS: usize = 24;
const VERIFIER_COOLDOWN: Duration = Duration::from_secs(10 * 60);
const MIN_POST_MERGE_AGE_SECS: u64 = 10 * 60;
const MAX_POST_MERGE_AGE_SECS: u64 = 6 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingVerification {
    pub item_id: String,
    pub pc_slug: String,
    pub gh_repo: String,
    pub pr_num: String,
    pub merged_epoch_secs: u64,
    pub merged_at: String,
}

fn verifier_cooldowns() -> &'static Mutex<HashMap<String, Instant>> {
    static COOLDOWNS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn clean_single_line(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}

fn cap_markdown_lines(md: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = md.lines().collect();
    if lines.len() <= max_lines {
        md.trim_end().to_string()
    } else {
        lines[..max_lines].join("\n").trim_end().to_string()
    }
}

async fn list_sorted_dir_names(dir: &Path, max_items: usize, ext_filter: Option<&str>) -> Vec<String> {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return Vec::new();
    };
    let mut names = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "target" || name == "node_modules" || name == "dist" {
            continue;
        }
        if let Some(ext) = ext_filter {
            if !name.ends_with(ext) {
                continue;
            }
        }
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        names.push(if is_dir && ext_filter.is_none() {
            format!("{}/", name)
        } else {
            name
        });
    }
    names.sort();
    names.truncate(max_items);
    names
}

async fn summarize_cargo_layout(wt_path: &Path) -> Vec<String> {
    let mut bullets = Vec::new();
    let cargo_toml = wt_path.join("Cargo.toml");
    if let Ok(txt) = tokio::fs::read_to_string(&cargo_toml).await {
        let mut pkg_name: Option<String> = None;
        let mut in_workspace = false;
        let mut in_members = false;
        let mut members: Vec<String> = Vec::new();

        for line in txt.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                in_workspace = t == "[workspace]";
                if !in_workspace {
                    in_members = false;
                }
            }
            if pkg_name.is_none() && t.starts_with("name") {
                if let Some((_, rhs)) = t.split_once('=') {
                    let v = rhs.trim().trim_matches('"').trim_matches('\'');
                    if !v.is_empty() {
                        pkg_name = Some(v.to_string());
                    }
                }
            }
            if in_workspace && t.starts_with("members") {
                in_members = true;
            }
            if in_members {
                for part in t.split('"').skip(1).step_by(2) {
                    if !part.is_empty() && !part.contains('=') {
                        members.push(part.to_string());
                    }
                }
                if t.contains(']') {
                    in_members = false;
                }
            }
        }

        if !members.is_empty() {
            members.truncate(12);
            bullets.push(format!("- **Cargo Workspace Members**: `{}`", members.join("`, `")));
        } else if let Some(pkg) = pkg_name {
            bullets.push(format!("- **Cargo Crate**: `{}`", pkg));
        }
    }

    let crates_dir = wt_path.join("crates");
    if crates_dir.is_dir() {
        let subcrates = list_sorted_dir_names(&crates_dir, 12, None).await;
        if !subcrates.is_empty() {
            bullets.push(format!("- **`crates/`**: `{}`", subcrates.join("`, `")));
        }
    }

    let src_dir = wt_path.join("src");
    if src_dir.is_dir() {
        let src_entries = list_sorted_dir_names(&src_dir, 14, None).await;
        if !src_entries.is_empty() {
            bullets.push(format!("- **`src/` Modules**: `{}`", src_entries.join("`, `")));
        }
    }
    bullets
}

async fn summarize_workflows_and_scripts(wt_path: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let wf_dir = wt_path.join(".github/workflows");
    if wf_dir.is_dir() {
        let mut wf_files = list_sorted_dir_names(&wf_dir, 8, Some(".yml")).await;
        let yaml_extra = list_sorted_dir_names(&wf_dir, 4, Some(".yaml")).await;
        wf_files.extend(yaml_extra);
        wf_files.sort();
        wf_files.truncate(8);
        if !wf_files.is_empty() {
            lines.push(format!(
                "- **GitHub Workflows (`.github/workflows/`)**: `{}`",
                wf_files.join("`, `")
            ));
        }
    }
    let scripts_dir = wt_path.join("scripts");
    if scripts_dir.is_dir() {
        let scripts = list_sorted_dir_names(&scripts_dir, 10, None).await;
        if !scripts.is_empty() {
            lines.push(format!("- **`scripts/`**: `{}`", scripts.join("`, `")));
        }
    }
    if wt_path.join("lastdb-app.json").exists() {
        lines.push("- **Registry App Manifest**: `lastdb-app.json` present (keep schema & entrypoint declarations aligned).".to_string());
    }
    lines
}

async fn summarize_readme_top(wt_path: &Path) -> Vec<String> {
    let readme_path = wt_path.join("README.md");
    let Ok(txt) = tokio::fs::read_to_string(&readme_path).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in txt.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("![") || t.starts_with("[![") {
            continue;
        }
        out.push(format!("  {}", clean_single_line(t, 120)));
        if out.len() >= 5 {
            break;
        }
    }
    out
}

fn build_repo_pitfall_rules(repo_slug: &str, wt_path: &Path) -> Vec<String> {
    let mut rules = Vec::new();
    let lower = repo_slug.to_ascii_lowercase();
    if lower == "lastdb" {
        rules.push(
            "- **Core `lastdb` Build Rule**: CI-only builds — NEVER run local `cargo build`, `cargo check`, `cargo clippy`, or benchmarks locally; edit source and format touched `.rs` files cleanly."
                .to_string(),
        );
    } else if lower == "lastcorp" || wt_path.join("lastdb-read-allowlist.txt").exists() {
        rules.push(
            "- **`lastcorp` Read Gate**: Add ZERO single-record `read_one` calls (always batch via `db.read_keys`), never edit protected files (`src/lastdb.rs`, `src/change_watch.rs`, `src/read_gate.rs`, `src/work_index.rs`, `lastdb-read-allowlist.txt`), and keep `src/ui.html` <= 3800 lines."
                .to_string(),
        );
    } else if wt_path.join("Cargo.toml").exists() {
        rules.push(
            "- **Rust Build Hygiene**: Keep changes surgical and warning-free under `cargo clippy -- -D warnings`."
                .to_string(),
        );
    }
    if wt_path.join("lastdb-app.json").exists() {
        rules.push(
            "- **Install-Tree Guard**: Never touch or build inside `~/.local/share/lastdb-apps`; ship changes strictly via isolated worktree commits."
                .to_string(),
        );
    }
    rules.push(
        "- **Workspace Policies**: Strictly NO TESTS (`#[test]`, `tests/`, `cargo test`, `npm test` forbidden) and NO raw logs/evidence files committed to Git."
            .to_string(),
    );
    rules
}

async fn synthesize_repo_map_markdown(
    guardian_id: &str,
    repo_slug: &str,
    wt_path: &Path,
    preserved_lessons: &[String],
) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("# {} — Living Codebase & Pitfall Map", guardian_id));
    lines.push(format!("- **Primary Inspected Repo**: `{}`", repo_slug));

    let top_entries = list_sorted_dir_names(wt_path, 16, None).await;
    lines.push(String::new());
    lines.push("### Architecture & Layout".to_string());
    if !top_entries.is_empty() {
        lines.push(format!("- **Top-Level**: `{}`", top_entries.join("`, `")));
    }
    lines.extend(summarize_cargo_layout(wt_path).await);

    let wf_lines = summarize_workflows_and_scripts(wt_path).await;
    if !wf_lines.is_empty() {
        lines.push(String::new());
        lines.push("### CI Workflows & Scripts".to_string());
        lines.extend(wf_lines);
    }

    let readme_lines = summarize_readme_top(wt_path).await;
    if !readme_lines.is_empty() {
        lines.push(String::new());
        lines.push("### README Highlights".to_string());
        lines.extend(readme_lines);
    }

    lines.push(String::new());
    lines.push("### Repo-Specific Build & Gate Rules".to_string());
    lines.extend(build_repo_pitfall_rules(repo_slug, wt_path));

    // Reserve room for the Recent CI & PR Lessons section within <= 75 lines.
    let lesson_count = preserved_lessons.len().clamp(1, MAX_LESSONS);
    let max_prefix_lines = MAX_SYNTHESIZED_LINES.saturating_sub(lesson_count + 2);
    if lines.len() > max_prefix_lines {
        lines.truncate(max_prefix_lines);
    }

    lines.push(String::new());
    lines.push(RECENT_LESSONS_HEADER.to_string());
    if preserved_lessons.is_empty() {
        lines.push("- *(No CI/PR lessons recorded yet — updated automatically on PR merge or CI failure.)*".to_string());
    } else {
        for l in preserved_lessons.iter().take(MAX_LESSONS) {
            lines.push(l.clone());
        }
    }

    cap_markdown_lines(&lines.join("\n"), MAX_SYNTHESIZED_LINES)
}

fn extract_existing_lessons(md: &str) -> Vec<String> {
    let Some((_, after)) = md.split_once(RECENT_LESSONS_HEADER) else {
        return Vec::new();
    };
    after
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("- ["))
        .map(String::from)
        .collect()
}

/// Ensures `<Guardian>/repo-map` exists in `SCHEMA_AGENT_DOC` (synthesizing a `<= 75`-line
/// codebase & pitfall map on first run for `guardian_id`) and returns formatted context for
/// injection into Stage 3 coding worker prompts.
pub async fn ensure_and_format_repo_map(
    db: &LastDbClient,
    guardian_id: &str,
    repo_slug: &str,
    wt_path: &Path,
) -> String {
    let keys = [(SCHEMA_AGENT_DOC, guardian_id, Some(REPO_MAP_DOC_SLUG))];
    let existing_md = db
        .read_keys(&keys)
        .await
        .ok()
        .and_then(|mut v| v.pop().flatten())
        .and_then(|rec| {
            rec.record
                .get("body_markdown")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(String::from)
        })
        .unwrap_or_default();

    if !existing_md.is_empty() && existing_md.contains("### Architecture & Layout") {
        // Multi-repo Guardians may inspect a sibling repo in a later worktree: append a compact
        // transient snapshot for the active worktree when `repo_slug` differs, while keeping the
        // persisted `repo-map` document compact.
        if existing_md.contains(&format!("`{}`", repo_slug)) {
            return existing_md;
        }
        let mut extra = Vec::new();
        let top = list_sorted_dir_names(wt_path, 12, None).await;
        if !top.is_empty() {
            extra.push(format!("- **Active Worktree (`{}`) Top-Level**: `{}`", repo_slug, top.join("`, `")));
        }
        extra.extend(summarize_cargo_layout(wt_path).await);
        extra.extend(summarize_workflows_and_scripts(wt_path).await);
        extra.extend(build_repo_pitfall_rules(repo_slug, wt_path));
        return format!("{}\n\n### Active Repo Snapshot (`{}`)\n{}", existing_md, repo_slug, extra.join("\n"));
    }

    let preserved = extract_existing_lessons(&existing_md);
    let synthesized = synthesize_repo_map_markdown(guardian_id, repo_slug, wt_path, &preserved).await;
    let now = now_rfc3339();
    let title = format!("{} — Living Codebase & Pitfall Map", guardian_id);
    let body_to_save = synthesized.clone();

    let _ = db
        .upsert_with(SCHEMA_AGENT_DOC, guardian_id, Some(REPO_MAP_DOC_SLUG), |_| {
            json!({
                "owner_id": guardian_id,
                "doc_slug": REPO_MAP_DOC_SLUG,
                "title": title,
                "doc_kind": "repo_map",
                "body_markdown": body_to_save,
                "updated_by_agent": guardian_id,
                "updated_at": now,
            })
        })
        .await;

    synthesized
}

/// Appends a 1-line timestamped lesson under `### Recent CI & PR Lessons` in `<Guardian>/repo-map`,
/// capping lessons to the newest 8 lines and keeping the document `<= 85` lines.
pub async fn append_repo_map_lesson(db: &LastDbClient, guardian_id: &str, lesson: &str) {
    let clean = clean_single_line(lesson, 200);
    if clean.is_empty() {
        return;
    }
    let now = now_rfc3339();
    let bullet = format!("- [{}] {}", now, clean);
    let title = format!("{} — Living Codebase & Pitfall Map", guardian_id);

    let keys = [(SCHEMA_AGENT_DOC, guardian_id, Some(REPO_MAP_DOC_SLUG))];
    let current_md = db
        .read_keys(&keys)
        .await
        .ok()
        .and_then(|mut v| v.pop().flatten())
        .and_then(|rec| {
            rec.record
                .get("body_markdown")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_default();

    let (base_section, mut lessons) = if let Some((before, after)) = current_md.split_once(RECENT_LESSONS_HEADER) {
        let parsed: Vec<String> = after
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("- ["))
            .map(String::from)
            .collect();
        (before.trim_end().to_string(), parsed)
    } else if current_md.trim().is_empty() {
        (format!("# {}", title), Vec::new())
    } else {
        (current_md.trim_end().to_string(), Vec::new())
    };

    // Avoid consecutive duplicate lesson text
    if !lessons.iter().any(|existing| existing.ends_with(&clean)) {
        lessons.push(bullet);
    }
    if lessons.len() > MAX_LESSONS {
        let drop_n = lessons.len() - MAX_LESSONS;
        lessons.drain(..drop_n);
    }

    let max_base_lines = MAX_TOTAL_MAP_LINES.saturating_sub(lessons.len() + 2);
    let capped_base = cap_markdown_lines(&base_section, max_base_lines);
    let updated_md = cap_markdown_lines(
        &format!(
            "{}\n\n{}\n{}",
            capped_base,
            RECENT_LESSONS_HEADER,
            lessons.join("\n")
        ),
        MAX_TOTAL_MAP_LINES,
    );

    let _ = db
        .upsert_with(SCHEMA_AGENT_DOC, guardian_id, Some(REPO_MAP_DOC_SLUG), |_| {
            json!({
                "owner_id": guardian_id,
                "doc_slug": REPO_MAP_DOC_SLUG,
                "title": title,
                "doc_kind": "repo_map",
                "body_markdown": updated_md,
                "updated_by_agent": guardian_id,
                "updated_at": now,
            })
        })
        .await;
}

async fn read_pending_verifications(db: &LastDbClient, guardian_id: &str) -> Vec<PendingVerification> {
    let keys = [(SCHEMA_AGENT_DOC, guardian_id, Some(PENDING_VERIFICATIONS_DOC_SLUG))];
    let Ok(mut res) = db.read_keys(&keys).await else {
        return Vec::new();
    };
    let Some(raw) = res
        .pop()
        .flatten()
        .and_then(|d| d.record.get("body_markdown").and_then(Value::as_str).map(String::from))
    else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<PendingVerification>>(raw.trim()).unwrap_or_default()
}

async fn save_pending_verifications(
    db: &LastDbClient,
    guardian_id: &str,
    items: &[PendingVerification],
) {
    let now = now_rfc3339();
    let body = serde_json::to_string_pretty(items).unwrap_or_else(|_| "[]".to_string());
    let title = format!("{} — Pending Post-Merge Papercut Verifications", guardian_id);
    let _ = db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            guardian_id,
            Some(PENDING_VERIFICATIONS_DOC_SLUG),
            |_| {
                json!({
                    "owner_id": guardian_id,
                    "doc_slug": PENDING_VERIFICATIONS_DOC_SLUG,
                    "title": title,
                    "doc_kind": "schedule",
                    "body_markdown": body,
                    "updated_by_agent": guardian_id,
                    "updated_at": now,
                })
            },
        )
        .await;
}

pub async fn remove_pending_verification(db: &LastDbClient, guardian_id: &str, pc_slug: &str) {
    let mut pending = read_pending_verifications(db, guardian_id).await;
    let before = pending.len();
    pending.retain(|p| p.pc_slug != pc_slug);
    if pending.len() != before {
        save_pending_verifications(db, guardian_id, &pending).await;
    }
}

/// Records a newly merged `pc-*` PR in `<Guardian>/pending-verifications` and schedules a
/// one-shot self-wakeup (`20m` for infra/registry repos, `30m` otherwise) so `fixed` papercuts
/// advance to `verified` only after live post-merge proof.
pub async fn schedule_post_merge_verification(
    sup: &CompanySupervisor,
    guardian_id: &str,
    item_id: &str,
    pc_slug: &str,
    gh_repo: &str,
    pr_num: &str,
) {
    let now_s = now_epoch_secs();
    let now_iso = now_rfc3339();

    let mut pending = read_pending_verifications(&sup.db, guardian_id).await;
    pending.retain(|p| p.pc_slug != pc_slug);
    if pending.len() >= MAX_PENDING_VERIFICATIONS {
        pending.remove(0);
    }
    pending.push(PendingVerification {
        item_id: item_id.to_string(),
        pc_slug: pc_slug.to_string(),
        gh_repo: gh_repo.to_string(),
        pr_num: pr_num.to_string(),
        merged_epoch_secs: now_s,
        merged_at: now_iso,
    });
    save_pending_verifications(&sup.db, guardian_id, &pending).await;

    let lower_repo = gh_repo.to_ascii_lowercase();
    let (interval_secs, cadence_label) = if lower_repo == "exemem-infra"
        || lower_repo.ends_with("/exemem-infra")
        || lower_repo == "lastdb-app-registry"
        || lower_repo.ends_with("/lastdb-app-registry")
    {
        (1200_u64, "20m")
    } else {
        (1800_u64, "30m")
    };

    let loop_id = format!("verify-{}", item_id);
    let self_prompt = format!(
        "Post-merge live verification for papercut `{}` after PR `{}#{}` merged to `main`.\n\
         1. Verify post-merge `main` / `deploy` CI health on `{}` and confirm no new regression appeared.\n\
         2. If post-merge `main`/deploy is green, promote `{}` from `fixed` to `verified` by emitting:\n\
            `[[VERIFY_PAPERCUT: slug={} | verified_by=post-merge main/deploy CI green on {} after PR #{} | evidence=PR #{} merged on {} and post-merge live check passed]]`\n\
         3. If post-merge `main` or `deploy` failed, do NOT verify — dispatch an immediate follow-up repair via:\n\
            `[[DISPATCH_WORK: domain={} | owner={} | title=Fix post-merge regression after PR #{} ({}) | signal=GitHub Actions main/deploy workflow green on {} | summary=Repair post-merge main/deploy failure after {}#{} for papercut {}]]`",
        pc_slug,
        gh_repo,
        pr_num,
        gh_repo,
        pc_slug,
        pc_slug,
        gh_repo,
        pr_num,
        pr_num,
        gh_repo,
        gh_repo,
        guardian_id,
        pr_num,
        pc_slug,
        gh_repo,
        gh_repo,
        pr_num,
        pc_slug,
    );

    let _ = crate::schedules::upsert_agent_loop(
        sup,
        guardian_id,
        &loop_id,
        "once",
        interval_secs,
        cadence_label,
        &self_prompt,
        guardian_id,
    )
    .await;
}

fn repo_matches_filter(gh_repo: &str, repos: &[String]) -> bool {
    if repos.is_empty() {
        return true;
    }
    let lower = gh_repo.to_ascii_lowercase();
    repos.iter().any(|r| {
        let rl = r.trim().to_ascii_lowercase();
        if rl == "*" {
            true
        } else if let Some(prefix) = rl.strip_suffix("/*") {
            lower.starts_with(&format!("{}/", prefix))
        } else {
            lower == rl || lower.ends_with(&format!("/{}", rl))
        }
    })
}

/// Required, deploy, release, and publish workflows gate post-merge promotion.
/// Benchmarks and other workflows do not.
fn main_workflow_gates(wf_name: &str) -> bool {
    wf_name.contains("deploy")
        || wf_name.contains("release")
        || wf_name.contains("publish")
        || wf_name.contains("required")
}

fn workflow_run_name(run: &Value) -> String {
    run.get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Classifies `gh run list` rows for `main`, newest first.
///
/// `None` waits: a gating workflow's newest run is still in progress, or no completed
/// success has been seen. `Some(None)` holds promotion because a workflow's newest
/// completed run failed. `Some(Some(url))` is a green result, preferring a gating workflow.
///
/// Every non-ignored run is recorded in `seen_workflows`, completed or not, so an
/// in-progress `CI required` cannot fall through to that workflow's previous success.
/// Skipped, neutral, and cancelled conclusions are not a verdict and stay unseen.
/// In-progress runs of workflows that do not gate (benchmarks) are recorded and skipped.
fn classify_main_workflow_runs(runs: &[Value], gh_repo: &str) -> Option<Option<String>> {
    let mut seen_workflows: HashSet<String> = HashSet::new();
    let mut any_success = false;
    let mut first_success_url = String::new();
    let mut preferred_url = String::new();

    for run in runs {
        let wf_name = workflow_run_name(run);
        let st = run.get("status").and_then(Value::as_str).unwrap_or("");
        let conc = run.get("conclusion").and_then(Value::as_str).unwrap_or("");
        if st.eq_ignore_ascii_case("completed")
            && (conc.eq_ignore_ascii_case("skipped")
                || conc.eq_ignore_ascii_case("neutral")
                || conc.eq_ignore_ascii_case("cancelled"))
        {
            continue;
        }
        if !wf_name.is_empty() && !seen_workflows.insert(wf_name.clone()) {
            continue;
        }
        if !st.eq_ignore_ascii_case("completed") {
            if main_workflow_gates(&wf_name) {
                return None;
            }
            continue;
        }
        if !conc.eq_ignore_ascii_case("success") {
            // A workflow's latest completed run on `main` failed — hold off on promotion.
            return Some(None);
        }

        any_success = true;
        let url = run.get("url").and_then(Value::as_str).unwrap_or("");
        if first_success_url.is_empty() && !url.is_empty() {
            first_success_url = url.to_string();
        }
        if preferred_url.is_empty() && !url.is_empty() && main_workflow_gates(&wf_name) {
            preferred_url = url.to_string();
        }
    }

    if !any_success {
        return None;
    }

    let chosen_url = if !preferred_url.is_empty() {
        preferred_url
    } else if !first_success_url.is_empty() {
        first_success_url
    } else {
        format!("https://github.com/{}/actions", gh_repo)
    };
    Some(Some(chosen_url))
}

async fn check_post_merge_main_workflow(gh_repo: &str) -> Option<Option<String>> {
    let home = crate::config_env::home_dir();
    let mut cmd = Command::new("gh");
    cmd.args([
        "run",
        "list",
        "-R",
        gh_repo,
        "--branch",
        "main",
        "--limit",
        "10",
        "--json",
        "conclusion,status,name,url",
    ]);
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            home
        ),
    );
    cmd.env_remove("GH_TOKEN");
    cmd.env_remove("GITHUB_TOKEN");
    cmd.kill_on_drop(true);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(12), cmd.output()).await else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    let runs: Vec<Value> = serde_json::from_slice(&out.stdout).ok()?;
    classify_main_workflow_runs(&runs, gh_repo)
}

async fn promote_papercut_verified_cli(
    pc_slug: &str,
    verified_by: &str,
    evidence: &str,
) -> bool {
    let home = crate::config_env::home_dir();
    let mut cmd = Command::new("papercut");
    cmd.args([
        "close",
        pc_slug,
        "--state",
        "verified",
        "--verified-by",
        verified_by,
        "--evidence",
        evidence,
    ]);
    cmd.env(
        "PATH",
        format!(
            "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            home
        ),
    );
    cmd.kill_on_drop(true);

    matches!(
        tokio::time::timeout(Duration::from_secs(8), cmd.output()).await,
        Ok(Ok(out)) if out.status.success()
    )
}

/// Deterministic post-merge workflow verifier (with a 10-minute per-Guardian `Instant` cooldown).
/// Inspects `<guardian_id>/pending-verifications` for merged `pc-*` PRs older than 10 minutes;
/// when the newest `main` runs of required, deploy, release, and publish workflows have
/// completed green, promotes the papercut from `fixed` to `verified`
/// (`PAPERCUT_PROMOTED_VERIFIED`). An in-progress run of one of those workflows waits.
pub async fn run_post_merge_workflow_verifier(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repos: &[String],
) {
    {
        let Ok(mut map) = verifier_cooldowns().lock() else {
            return;
        };
        if let Some(prev) = map.get(guardian_id) {
            if prev.elapsed() < VERIFIER_COOLDOWN {
                return;
            }
        }
        map.insert(guardian_id.to_string(), Instant::now());
    }

    let pending = read_pending_verifications(&sup.db, guardian_id).await;
    if pending.is_empty() {
        return;
    }

    let now_s = now_epoch_secs();
    let initial_len = pending.len();
    let mut remaining = Vec::with_capacity(initial_len);
    let mut changed = false;

    for entry in pending {
        let age = now_s.saturating_sub(entry.merged_epoch_secs);
        if age > MAX_POST_MERGE_AGE_SECS {
            changed = true;
            continue;
        }
        if age < MIN_POST_MERGE_AGE_SECS || !repo_matches_filter(&entry.gh_repo, repos) {
            remaining.push(entry);
            continue;
        }

        match check_post_merge_main_workflow(&entry.gh_repo).await {
            Some(Some(run_url)) => {
                let verified_by = format!("post-merge main/deploy workflow green ({})", run_url);
                let evidence = format!(
                    "PR #{} merged and post-merge workflow succeeded",
                    entry.pr_num
                );
                if promote_papercut_verified_cli(&entry.pc_slug, &verified_by, &evidence).await {
                    crate::probes::invalidate_papercut_probe_cache();
                    let _ = sup
                        .log_ledger(
                            guardian_id,
                            "PAPERCUT_PROMOTED_VERIFIED",
                            &entry.pc_slug,
                            "approved",
                            &format!(
                                "Promoted papercut `{}` (`fixed -> verified`) via post-merge workflow {}",
                                entry.pc_slug, run_url
                            ),
                            json!({
                                "papercut_slug": entry.pc_slug,
                                "item_id": entry.item_id,
                                "repo": entry.gh_repo,
                                "pr_number": entry.pr_num,
                                "workflow_url": run_url,
                                "verified_by": verified_by,
                            }),
                        )
                        .await;
                    let loop_slug =
                        crate::schedules::sanitize_loop_slug(&format!("verify-{}", entry.item_id));
                    let _ = crate::schedules::toggle_or_delete_agent_loop(
                        sup,
                        guardian_id,
                        &loop_slug,
                        true,
                        guardian_id,
                    )
                    .await;
                    changed = true;
                } else {
                    remaining.push(entry);
                }
            }
            Some(None) => {
                // Keep in the pending verification queue until MAX_POST_MERGE_AGE_SECS so once a
                // follow-up repair PR merges and `main` turns green, this papercut promotes cleanly.
                remaining.push(entry);
            }
            None => {
                remaining.push(entry);
            }
        }
    }

    if changed || remaining.len() != initial_len {
        save_pending_verifications(&sup.db, guardian_id, &remaining).await;
    }
}

fn fixed_sweep_cooldown() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

fn infer_repo_for_fixed_papercut(repo: &str, fixed_by: &str, component: &str) -> Option<String> {
    let trimmed = repo.trim();
    if trimmed.contains('/') {
        if trimmed.eq_ignore_ascii_case("EdgeVector/last-corp-rust") {
            return Some("EdgeVector/lastcorp".to_string());
        }
        return Some(trimmed.to_string());
    }
    for tok in fixed_by.split_whitespace() {
        let clean = tok.trim_matches(|c: char| matches!(c, '`' | ',' | ';' | '(' | ')'));
        let repo_part = clean.split('#').next().unwrap_or(clean);
        if let Some((owner, name)) = repo_part.split_once('/') {
            if !owner.is_empty() && !name.is_empty() {
                return Some(format!("{}/{}", owner, name));
            }
        }
    }
    let c = component.trim().to_ascii_lowercase();
    if c.starts_with("lastdb-app-registry") {
        Some("EdgeVector/lastdb-app-registry".to_string())
    } else if c.starts_with("lastdb-browser") || c.starts_with("browser-") {
        Some("EdgeVector/lastdb-browser".to_string())
    } else if c.starts_with("lastdb")
        || c == "log_sync"
        || c.starts_with("log-sync")
        || c == "release-nightly"
        || c == "nightly-release"
    {
        Some("EdgeVector/lastdb".to_string())
    } else if c.starts_with("exemem") {
        Some("EdgeVector/exemem-infra".to_string())
    } else if c.starts_with("fold_db_website") || c.starts_with("fold-db-website") {
        Some("EdgeVector/fold_db_website".to_string())
    } else if c.starts_with("people") {
        Some("EdgeVector/people".to_string())
    } else if c.starts_with("brain") || c == "bun-ci" {
        Some("EdgeVector/brain".to_string())
    } else if c.starts_with("lastseek") {
        Some("EdgeVector/lastseek".to_string())
    } else if c.starts_with("lastcorp") || c.starts_with("last-corp") {
        Some("EdgeVector/lastcorp".to_string())
    } else {
        None
    }
}

/// Bounded 10-minute sweep that inspects soaked `fixed` papercuts (`updated_at >= 30m` ago),
/// checks whether the target repository's latest `main` GitHub Actions workflows are completely
/// green (caching one `gh run list` per repo per pass), and promotes verified fixes to `verified`.
pub async fn sweep_fixed_papercuts_to_verified(sup: &CompanySupervisor) {
    {
        let Ok(mut guard) = fixed_sweep_cooldown().lock() else {
            return;
        };
        if let Some(prev) = *guard {
            if prev.elapsed() < VERIFIER_COOLDOWN {
                return;
            }
        }
        *guard = Some(Instant::now());
    }

    let slugs = crate::probes::probe_fixed_papercuts(40).await;
    if slugs.is_empty() {
        return;
    }

    let now_s = now_epoch_secs();
    let mut repo_health_cache: HashMap<String, Option<Option<String>>> = HashMap::new();
    let mut promoted = 0usize;

    for slug in slugs {
        if promoted >= 15 {
            break;
        }
        let Some(detail) = crate::probes::probe_papercut_detail(&slug).await else {
            continue;
        };
        if !detail.state.trim().eq_ignore_ascii_case("fixed") {
            continue;
        }
        if let Some(updated_secs) = parse_rfc3339_secs(&detail.updated_at) {
            if now_s.saturating_sub(updated_secs) < 1800 {
                continue;
            }
        }
        let Some(gh_repo) =
            infer_repo_for_fixed_papercut(&detail.repo, &detail.fixed_by, &detail.component)
        else {
            continue;
        };
        if crate::failure_intake::is_retired_or_paused_repo_or_component(&gh_repo, &detail.component)
        {
            continue;
        }

        let wf_state = if let Some(cached) = repo_health_cache.get(&gh_repo) {
            cached.clone()
        } else {
            let checked = check_post_merge_main_workflow(&gh_repo).await;
            repo_health_cache.insert(gh_repo.clone(), checked.clone());
            checked
        };

        let Some(Some(run_url)) = wf_state else {
            continue;
        };

        let verified_by = format!("post-merge main workflow green ({})", run_url);
        let evidence = if detail.fixed_by.is_empty() {
            format!(
                "Soaked >=30m in fixed state and latest completed main workflows succeeded on {}",
                gh_repo
            )
        } else {
            format!(
                "Fixed by `{}` (soaked >=30m) and latest completed main workflows succeeded on {}",
                detail.fixed_by, gh_repo
            )
        };

        if promote_papercut_verified_cli(&slug, &verified_by, &evidence).await {
            promoted += 1;
            crate::probes::invalidate_papercut_probe_cache();
            let _ = sup
                .log_ledger(
                    "AppEcosystemGuardian",
                    "PAPERCUT_PROMOTED_VERIFIED",
                    &slug,
                    "approved",
                    &format!(
                        "Promoted soaked fixed papercut `{}` (`fixed -> verified`) via green main workflow {}",
                        slug, run_url
                    ),
                    json!({
                        "papercut_slug": slug,
                        "repo": gh_repo,
                        "fixed_by": detail.fixed_by,
                        "workflow_url": run_url,
                        "verified_by": verified_by,
                    }),
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::classify_main_workflow_runs;
    use serde_json::{json, Value};

    fn runs(value: Value) -> Vec<Value> {
        value.as_array().expect("run list").clone()
    }

    #[test]
    fn newest_ci_required_in_progress_returns_none() {
        let listed = runs(json!([
            {
                "name": "CI required",
                "status": "in_progress",
                "conclusion": "",
                "url": "https://github.com/EdgeVector/lastcorp/actions/runs/20"
            },
            {
                "name": "CI required",
                "status": "completed",
                "conclusion": "success",
                "url": "https://github.com/EdgeVector/lastcorp/actions/runs/10"
            }
        ]));
        assert_eq!(
            classify_main_workflow_runs(&listed, "EdgeVector/lastcorp"),
            None
        );
    }

    #[test]
    fn in_progress_benchmark_does_not_hide_completed_ci_required() {
        let listed = runs(json!([
            {
                "name": "Benchmarks",
                "status": "in_progress",
                "conclusion": "",
                "url": "https://github.com/EdgeVector/lastcorp/actions/runs/21"
            },
            {
                "name": "CI required",
                "status": "completed",
                "conclusion": "success",
                "url": "https://github.com/EdgeVector/lastcorp/actions/runs/19"
            }
        ]));
        assert_eq!(
            classify_main_workflow_runs(&listed, "EdgeVector/lastcorp"),
            Some(Some(
                "https://github.com/EdgeVector/lastcorp/actions/runs/19".to_string()
            ))
        );
    }
}
