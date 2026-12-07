use crate::company::CompanySupervisor;
use crate::lastdb::LastDbClient;
use crate::schemas::SCHEMA_AGENT_DOC;
use crate::time_util::{now_epoch_secs, now_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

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

async fn list_sorted_dir_names(
    dir: &Path,
    max_items: usize,
    ext_filter: Option<&str>,
) -> Vec<String> {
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
            bullets.push(format!(
                "- **Cargo Workspace Members**: `{}`",
                members.join("`, `")
            ));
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
            bullets.push(format!(
                "- **`src/` Modules**: `{}`",
                src_entries.join("`, `")
            ));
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
            extra.push(format!(
                "- **Active Worktree (`{}`) Top-Level**: `{}`",
                repo_slug,
                top.join("`, `")
            ));
        }
        extra.extend(summarize_cargo_layout(wt_path).await);
        extra.extend(summarize_workflows_and_scripts(wt_path).await);
        extra.extend(build_repo_pitfall_rules(repo_slug, wt_path));
        return format!(
            "{}\n\n### Active Repo Snapshot (`{}`)\n{}",
            existing_md,
            repo_slug,
            extra.join("\n")
        );
    }

    let preserved = extract_existing_lessons(&existing_md);
    let synthesized =
        synthesize_repo_map_markdown(guardian_id, repo_slug, wt_path, &preserved).await;
    let now = now_rfc3339();
    let title = format!("{} — Living Codebase & Pitfall Map", guardian_id);
    let body_to_save = synthesized.clone();

    let _ = db
        .upsert_with(
            SCHEMA_AGENT_DOC,
            guardian_id,
            Some(REPO_MAP_DOC_SLUG),
            |_| {
                json!({
                    "owner_id": guardian_id,
                    "doc_slug": REPO_MAP_DOC_SLUG,
                    "title": title,
                    "doc_kind": "repo_map",
                    "body_markdown": body_to_save,
                    "updated_by_agent": guardian_id,
                    "updated_at": now,
                })
            },
        )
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

    let (base_section, mut lessons) =
        if let Some((before, after)) = current_md.split_once(RECENT_LESSONS_HEADER) {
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
        .upsert_with(
            SCHEMA_AGENT_DOC,
            guardian_id,
            Some(REPO_MAP_DOC_SLUG),
            |_| {
                json!({
                    "owner_id": guardian_id,
                    "doc_slug": REPO_MAP_DOC_SLUG,
                    "title": title,
                    "doc_kind": "repo_map",
                    "body_markdown": updated_md,
                    "updated_by_agent": guardian_id,
                    "updated_at": now,
                })
            },
        )
        .await;
}

async fn read_pending_verifications(
    db: &LastDbClient,
    guardian_id: &str,
) -> Vec<PendingVerification> {
    let keys = [(
        SCHEMA_AGENT_DOC,
        guardian_id,
        Some(PENDING_VERIFICATIONS_DOC_SLUG),
    )];
    let Ok(mut res) = db.read_keys(&keys).await else {
        return Vec::new();
    };
    let Some(raw) = res.pop().flatten().and_then(|d| {
        d.record
            .get("body_markdown")
            .and_then(Value::as_str)
            .map(String::from)
    }) else {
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
    let title = format!(
        "{} — Pending Post-Merge Papercut Verifications",
        guardian_id
    );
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

/// Records a newly merged `pc-*` PR in `<Guardian>/pending-verifications` and schedules a
/// one-shot self-wakeup (`20m` for infra/registry repos, `30m` otherwise). CI health is
/// a prerequisite; original-symptom qualification remains an explicit operation.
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
        "Post-merge qualification follow-up for papercut `{pc_slug}` after PR `{gh_repo}#{pr_num}` merged.\n\
         1. Observe current main/deploy CI on `{gh_repo}`. Green CI is a prerequisite and a source fact; it does not verify the papercut's original symptom.\n\
         2. Read the current papercut and its latest sightings. Qualification must run the original app command in the original environment against the exact installed/source version and record its actual result. If that authority or environment is unavailable, report qualification pending. Never replace a reopened or newer report with an old PR/CI observation.\n\
         3. Submit findings as a qualification request. VERIFY_PAPERCUT is advisory only; it does not close records. An authorized operator may use the native papercut CLI explicitly only after performing the original-symptom qualification.\n\
         4. If CI fails, dispatch a follow-up source repair with [[DISPATCH_WORK: domain={gh_repo} | owner={guardian_id} | title=Fix post-merge CI after PR #{pr_num} | signal=GitHub Actions main/deploy workflow green on {gh_repo} | summary=Repair the observed CI failure; original qualification for papercut {pc_slug} remains pending]]."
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

/// Required, deploy, release, and publish workflows gate observed CI health.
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
/// success has been seen. `Some(None)` reports unhealthy CI because a workflow's newest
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
        let url = run
            .get("html_url")
            .or_else(|| run.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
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

async fn check_post_merge_main_workflow(
    gh_repo: &str,
    pulse_opt: Option<&crate::github_budget::RepoMainPulse>,
) -> Option<Option<String>> {
    if let Some(pulse) = pulse_opt {
        if !pulse.workflow_runs.is_empty() {
            let runs: Vec<Value> = pulse
                .workflow_runs
                .iter()
                .map(|r| {
                    json!({
                        "name": r.workflow_name,
                        "status": r.status,
                        "conclusion": r.conclusion,
                        "url": r.url,
                    })
                })
                .collect();
            let classified = classify_main_workflow_runs(&runs, gh_repo);
            let gating_in_progress = pulse.workflow_runs.iter().any(|r| {
                main_workflow_gates(&r.workflow_name.to_ascii_lowercase())
                    && !r.status.eq_ignore_ascii_case("completed")
            });
            if classified.is_some() || pulse.all_terminal_and_green || gating_in_progress {
                return classified;
            }
        }
    }

    if crate::github_budget::rest_budget_low().await {
        return None;
    }

    let endpoint = format!("repos/{}/actions/runs?branch=main&per_page=10", gh_repo);
    let resp = crate::github_budget::gh_rest_get_etag_cached(&endpoint, 12_000).await?;
    let runs = resp
        .get("workflow_runs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .or_else(|| resp.as_array().map(Vec::as_slice))?;
    classify_main_workflow_runs(runs, gh_repo)
}

/// Observe CI for pending follow-ups without changing any Papercuts state, pending
/// qualification document or wakeup. These unpinned main-workflow observations
/// cannot establish the original command/environment/source result, and must not
/// overwrite a reopened, newer or explicitly qualified papercut.
pub async fn observe_post_merge_workflows(
    sup: &CompanySupervisor,
    guardian_id: &str,
    repos: &[String],
) {
    {
        let Ok(mut map) = verifier_cooldowns().lock() else {
            return;
        };
        if map
            .get(guardian_id)
            .is_some_and(|prev| prev.elapsed() < VERIFIER_COOLDOWN)
        {
            return;
        }
        map.insert(guardian_id.to_string(), Instant::now());
    }
    let now_s = now_epoch_secs();
    let eligible: Vec<PendingVerification> = read_pending_verifications(&sup.db, guardian_id)
        .await
        .into_iter()
        .filter(|entry| {
            let age = now_s.saturating_sub(entry.merged_epoch_secs);
            (MIN_POST_MERGE_AGE_SECS..=MAX_POST_MERGE_AGE_SECS).contains(&age)
                && repo_matches_filter(&entry.gh_repo, repos)
        })
        .collect();
    if eligible.is_empty() {
        return;
    }
    let repo_batch: Vec<String> = eligible.iter().map(|e| e.gh_repo.clone()).collect();
    let pulses = crate::github_budget::fetch_repos_main_pulse_batched(&repo_batch).await;

    for entry in eligible {
        let (outcome, workflow_url) = match check_post_merge_main_workflow(
            &entry.gh_repo,
            pulses.get(&entry.gh_repo),
        )
        .await
        {
            Some(Some(url)) => ("green", Some(url)),
            Some(None) => ("failed", None),
            None => ("pending_or_unknown", None),
        };
        let _ = sup
            .log_ledger(
                guardian_id,
                "PAPERCUT_CI_OBSERVED",
                &entry.pc_slug,
                "info",
                &format!(
                    "Observed {outcome} main CI for {}; original-symptom qualification is not established by this CI observation; current papercut state is unchanged",
                    entry.gh_repo
                ),
                json!({
                    "papercut_slug": entry.pc_slug,
                    "item_id": entry.item_id,
                    "repo": entry.gh_repo,
                    "pr_number": entry.pr_num,
                    "workflow_outcome": outcome,
                    "workflow_url": workflow_url,
                    "workflow_scope": "latest observed main workflows; not pinned to the fix",
                    "qualification": "not_established_by_ci_observation",
                    "papercut_state_changed": false,
                }),
            )
            .await;
    }
}
